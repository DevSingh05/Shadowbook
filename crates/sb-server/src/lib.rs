//! `sb-server`: Shadowbook's HTTP and websocket server.
//!
//! It answers like Hyperliquid's public API (`POST /info`, `POST /exchange`, `GET /ws`) but
//! trades paper money: market data comes from the live mainnet feed (`sb-feed`), accounts,
//! orders and fills live in the deterministic simulator (`sb-engine`), and nothing is ever sent
//! to Hyperliquid on a user's behalf.
//!
//! # Pieces
//!
//! - [`runtime`]: the one task that owns the engine, with the latency model.
//! - [`market`]: market data, live or replayed, and the raw passthrough of market-data requests.
//! - [`candles`]: candles built from trades, and the replay tape behind `candleSnapshot` and
//!   `fundingHistory` in a replay.
//! - [`info`], [`exchange`], [`ws`]: the three Hyperliquid surfaces.
//! - [`fanout`]: engine effects to the websocket connections that follow their accounts.
//! - [`admin`]: Shadowbook's own API under `/shadowbook/`.
//! - [`Server`]: starts all of it, snapshots engine state, shuts down cleanly.
//!
#![warn(missing_docs)]

pub mod admin;
pub mod candles;
pub mod chaos;
pub mod config;
pub mod exchange;
pub mod fanout;
pub mod format;
pub mod http;
pub mod info;
pub mod market;
pub mod portfolio;
pub mod ratelimit;
pub mod runtime;
pub mod state;
pub mod ws;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sb_core::MarketEvent;
use sb_engine::{Engine, EngineConfig};
use sb_feed::replay::SteppedReplay;
use sb_feed::{CoreConfig, Feed, FeedConfig, Pace};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

pub use config::{DefaultSource, Latency, LatencyProfile, ReplayConfig, ReplayPace, ServerConfig};
use market::{Fixtures, Market};
use runtime::Runtime;
use state::{AppState, Registry, Shared};

/// Why the server could not start or save its state.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// A file or socket operation failed.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// The underlying error.
        source: std::io::Error,
    },
    /// The feed could not be started.
    #[error("feed: {0}")]
    Feed(#[from] sb_feed::FeedError),
    /// A snapshot or fixture did not parse.
    #[error("{context}: {source}")]
    Json {
        /// What was being read.
        context: String,
        /// The underlying error.
        source: serde_json::Error,
    },
    /// The engine task is gone.
    #[error("runtime: {0}")]
    Runtime(#[from] runtime::RuntimeError),
    /// The Flight Recorder could not start.
    #[error("recorder: {0}")]
    Recorder(String),
}

fn io(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> ServerError {
    let context = context.into();
    move |source| ServerError::Io { context, source }
}

/// The on-disk snapshot: the whole engine plus the server's registry and, since the portfolio
/// history was persisted, the session ledger and `portfolio` samples. A snapshot written before
/// that has none: the ledger then starts again from the restored accounts.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    engine: Engine,
    registry: Registry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    portfolio: Option<PortfolioState>,
    /// The request id the next command gets, so ids never repeat across a restart (a command
    /// still in flight keeps its id). Older snapshots have none: the runtime then starts above
    /// the highest id still in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_request_id: Option<u64>,
}

/// What a snapshot hands the engine task besides the engine.
#[derive(Default)]
pub(crate) struct Restored {
    /// The ledger and history, when the snapshot has them.
    pub portfolio: Option<PortfolioState>,
    /// The saved request-id counter (0 when there is none).
    pub next_request_id: u64,
}

/// What `portfolio` and the leaderboard are computed from, outside the engine (recordings and
/// their replay never see it).
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PortfolioState {
    /// Each account's opening value, net flows and volume.
    pub capital: sb_recorder::SessionCapital,
    /// The sampled history.
    pub history: portfolio::PortfolioHistory,
}

const SNAPSHOT_VERSION: u32 = 1;
const SNAPSHOT_FILE: &str = "snapshot.json";
/// Reason of the gap marked on resting orders when a snapshot is loaded.
pub const RESTART_GAP: &str = "server restarted from a snapshot";

fn engine_config(cfg: &ServerConfig, base: EngineConfig) -> EngineConfig {
    EngineConfig {
        starting_balance: cfg.starting_balance,
        auto_create_accounts: cfg.auto_create,
        new_account_mode: if cfg.unified_accounts {
            sb_engine::Abstraction::Unified
        } else {
            sb_engine::Abstraction::Default
        },
        cancel_share: cfg.cancel_share,
        carry_consumption: true,
        impact_share: cfg.impact_share,
        liquidations: cfg.liquidations,
        liquidation_partial_threshold: cfg.liquidation_partial_threshold,
        address_rate_limit: cfg.address_rate_limit,
        sub_account_min_volume: if cfg.sub_account_volume_requirement {
            sb_engine::policy::SUB_ACCOUNT_VOLUME
        } else {
            rust_decimal::Decimal::ZERO
        },
        schedule_cancel_min_volume: if cfg.schedule_cancel_volume_requirement {
            sb_engine::policy::SCHEDULE_CANCEL_VOLUME
        } else {
            rust_decimal::Decimal::ZERO
        },
        synthetic_funding: cfg.replay.is_some() && cfg.replay_funding,
        auto_deleverage: cfg.auto_deleverage,
        vault_create_fee: if cfg.vault_create_fee {
            sb_engine::policy::VAULT_CREATE_FEE
        } else {
            rust_decimal::Decimal::ZERO
        },
        ..base
    }
}

fn load_snapshot(dir: &Path) -> Result<Option<Snapshot>, ServerError> {
    let path = dir.join(SNAPSHOT_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io(format!("reading {}", path.display()))(e)),
    };
    let snapshot: Snapshot =
        serde_json::from_slice(&bytes).map_err(|source| ServerError::Json {
            context: format!("parsing {}", path.display()),
            source,
        })?;
    Ok(Some(snapshot))
}

/// A running server.
pub struct Server {
    addr: SocketAddr,
    state: Shared,
    stop: watch::Sender<bool>,
    http: tokio::task::JoinHandle<()>,
    snapshots: Option<tokio::task::JoinHandle<()>>,
    data_dir: Option<PathBuf>,
}

impl Server {
    /// Starts the feed (or the replay), the engine task and the HTTP listener, and waits up to
    /// `request_timeout_ms` for market metadata (orders name assets by index, so none can be
    /// placed before it). Logs a warning when it did not arrive in time.
    pub async fn start(cfg: ServerConfig) -> Result<Self, ServerError> {
        let server = Self::launch(cfg).await?;
        if !server.wait_for_metadata().await {
            tracing::warn!("market metadata not loaded yet; orders are refused until it is");
        }
        Ok(server)
    }

    /// Like [`Server::start`] without the metadata wait: binds the listen address first, so a
    /// port clash fails before anything is created on disk, then starts the recorder, the feed
    /// and the HTTP server, which refuses orders until metadata arrives. Follow with
    /// [`Server::wait_for_metadata`]; a caller that can be interrupted (Ctrl-C) races it and
    /// calls [`Server::shutdown`], which closes the recording cleanly.
    pub async fn launch(cfg: ServerConfig) -> Result<Self, ServerError> {
        if cfg.strategy_clock() && cfg.data_dir.is_some() {
            return Err(ServerError::Runtime(runtime::RuntimeError::Clock(
                "strategy replay requires a fresh engine. Use --no-persist and --record DIR".into(),
            )));
        }
        let listener = tokio::net::TcpListener::bind(cfg.listen)
            .await
            .map_err(io(format!("binding {}", cfg.listen)))?;
        let addr = listener
            .local_addr()
            .map_err(io("reading the bound address"))?;

        // State from the last run, with the current settings applied on top.
        let snapshot = match &cfg.data_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir).map_err(io(format!("creating {}", dir.display())))?;
                load_snapshot(dir)?
            }
            None => None,
        };
        let (engine, registry, saved_portfolio, next_request_id) = match snapshot {
            Some(s) => {
                let mut engine = s.engine;
                let base = engine.config().clone();
                engine.set_config(engine_config(&cfg, base));
                // The market kept moving while the server was down: the queue estimates of
                // resting orders carry across a gap, like after a feed reconnect.
                let gap = MarketEvent::Gap {
                    coin: None,
                    time_ms: engine.now(),
                    reason: RESTART_GAP.to_string(),
                };
                engine.apply_event(&gap);
                tracing::info!(
                    accounts = engine.account_addresses().len(),
                    "loaded snapshot"
                );
                (
                    engine,
                    s.registry,
                    s.portfolio,
                    s.next_request_id.unwrap_or(0),
                )
            }
            None => (
                Engine::new(engine_config(&cfg, EngineConfig::default())),
                Registry::default(),
                None,
                0,
            ),
        };

        let timeout = Duration::from_millis(cfg.request_timeout_ms);
        let (events, market, strategy) = match &cfg.replay {
            Some(replay) => start_replay(replay, timeout, cfg.replay_from_ms, cfg.replay_to_ms)?,
            None => {
                let feed_cfg = FeedConfig {
                    http_url: cfg.upstream_http.clone(),
                    ws_url: cfg.upstream_ws.clone(),
                    user_agent: "shadowbook".to_string(),
                    standby: cfg.feed_standby,
                    order_level_url: cfg.feed_order_level_url.clone(),
                    known_outcomes: engine.open_outcomes().into_iter().collect(),
                    ..FeedConfig::default()
                };
                let (handle, events) = Feed::spawn(feed_cfg)?;
                let market = Market::live(
                    handle,
                    Duration::from_millis(cfg.stale_after_ms),
                    timeout,
                    cfg.max_coins,
                );
                (events, market, None)
            }
        };

        let stepped = strategy.is_some();
        let start_ms = strategy
            .as_ref()
            .and_then(SteppedReplay::next_time)
            .unwrap_or_else(sb_feed::live::now_ms);
        let recorder = match cfg.recording_dir() {
            Some(dir) => {
                let rcfg = sb_recorder::RecorderConfig {
                    segment_bytes: cfg.record_segment_mb.max(1) * 1024 * 1024,
                    checkpoint_every_ms: cfg.record_checkpoint_secs.max(1) * 1000,
                    // Closed segments are gzipped; the one being written stays plain.
                    compress_closed: true,
                    ..sb_recorder::RecorderConfig::new(dir)
                };
                let r = sb_recorder::Recorder::create(rcfg, &engine, start_ms)
                    .map_err(|e| ServerError::Recorder(e.to_string()))?;
                tracing::info!(session = %r.dir().display(), "recording");
                Some(r)
            }
            None => None,
        };
        let rt = Runtime::spawn_with_strategy(
            engine,
            events,
            cfg.latency(),
            recorder,
            strategy,
            market.tape().cloned(),
            Restored {
                portfolio: saved_portfolio,
                next_request_id,
            },
        );
        if stepped {
            rt.apply(sb_recorder::Input::Event(MarketEvent::Meta {
                time_ms: 0,
                assets: market.cache().assets().to_vec(),
            }))
            .await?;
            rt.advance(None).await?;
        }
        let state: Shared = Arc::new(AppState {
            rt,
            market,
            registry: Mutex::new(registry),
            started: Instant::now(),
            limiter: ratelimit::IpLimiter::default(),
            chaos: chaos::Chaos::new(cfg.chaos.clone()),
            signup: Default::default(),
            sub_account_create: Default::default(),
            cfg: cfg.clone(),
        });

        if stepped {
            // No wall-time refresh task can race the first client action.
            refresh_oi_cap(&state, &mut None).await;
        }
        let (stop, stopped) = watch::channel(false);
        let app = http::router(state.clone());
        let mut http_stop = stopped.clone();
        let http = tokio::spawn(async move {
            let shutdown = async move {
                let _ = http_stop.wait_for(|s| *s).await;
            };
            let app = app.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(e) = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
            {
                tracing::error!(error = %e, "http server stopped");
            }
        });

        let snapshots = cfg.data_dir.clone().map(|dir| {
            let state = state.clone();
            let mut stopped = stopped.clone();
            let every = Duration::from_secs(cfg.snapshot_interval_secs.max(1));
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(every) => {
                            if let Err(e) = save_snapshot(&state, &dir).await {
                                tracing::warn!(error = %e, "periodic snapshot failed");
                            }
                        }
                        _ = stopped.changed() => break,
                    }
                }
            })
        });

        // Mirror mainnet's open-interest cap list (trading-rules 4.3); in a replay the fixture's.
        if !stepped {
            let state = state.clone();
            let mut stopped = stopped.clone();
            tokio::spawn(async move {
                let mut last: Option<Vec<String>> = None;
                loop {
                    refresh_oi_cap(&state, &mut last).await;
                    tokio::select! {
                        _ = tokio::time::sleep(state::OI_CAP_REFRESH) => {}
                        _ = stopped.changed() => break,
                    }
                }
            });
        }

        tracing::info!(%addr, replay = state.market.is_replay(), "shadowbook listening");
        Ok(Self {
            addr,
            state,
            stop,
            http,
            snapshots,
            data_dir: cfg.data_dir,
        })
    }

    /// Waits up to `request_timeout_ms` for market metadata; true once it is loaded. Logs
    /// nothing, so the caller decides how to tell the user.
    pub async fn wait_for_metadata(&self) -> bool {
        let deadline = Instant::now() + Duration::from_millis(self.state.cfg.request_timeout_ms);
        loop {
            if !self.state.market.cache().assets().is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The address the server is listening on (useful with port 0).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The shared state, for embedding and tests.
    pub fn state(&self) -> &Shared {
        &self.state
    }

    /// Writes a snapshot now, when a data directory is configured.
    pub async fn snapshot(&self) -> Result<(), ServerError> {
        match &self.data_dir {
            Some(dir) => save_snapshot(&self.state, dir).await,
            None => Ok(()),
        }
    }

    /// Stops accepting requests, writes a final snapshot and stops the feed. Open websocket
    /// connections are not waited for.
    pub async fn shutdown(self) -> Result<(), ServerError> {
        let _ = self.stop.send(true);
        if let Some(task) = self.snapshots {
            let _ = task.await;
        }
        match self.state.rt.finish_recording().await {
            Ok(Some(meta)) => {
                tracing::info!(session = %meta.session, steps = meta.steps, "recording closed")
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "closing the recording failed"),
        }
        let saved = match &self.data_dir {
            Some(dir) => save_snapshot(&self.state, dir).await,
            None => Ok(()),
        };
        self.state.market.shutdown().await;
        // Idle keep-alive and websocket connections would hold a graceful shutdown open.
        if tokio::time::timeout(Duration::from_secs(2), self.http)
            .await
            .is_err()
        {
            tracing::debug!("open connections did not close in time");
        }
        saved
    }
}

async fn save_snapshot(state: &Shared, dir: &Path) -> Result<(), ServerError> {
    // One view, so the engine and the ledger are of the same instant.
    let (engine, capital, history) = state
        .rt
        .view_capital_portfolio(|e, c, h| (e.clone(), c.clone(), h.clone()))
        .await?;
    // Read after the engine: every id the snapshot holds is below it.
    let next_request_id = state.rt.next_request_id();
    let snapshot = Snapshot {
        version: SNAPSHOT_VERSION,
        engine,
        registry: state.registry().clone(),
        portfolio: Some(PortfolioState { capital, history }),
        next_request_id: Some(next_request_id),
    };
    let bytes = serde_json::to_vec(&snapshot).map_err(|source| ServerError::Json {
        context: "serializing the snapshot".to_string(),
        source,
    })?;
    let path = dir.join(SNAPSHOT_FILE);
    let tmp = dir.join(format!("{SNAPSHOT_FILE}.tmp"));
    // Write the whole file and flush it to disk before it replaces the old snapshot, so a crash
    // leaves either the old snapshot or the new one, never a torn file.
    {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(io(format!("creating {}", tmp.display())))?;
        file.write_all(&bytes)
            .await
            .map_err(io(format!("writing {}", tmp.display())))?;
        file.sync_all()
            .await
            .map_err(io(format!("flushing {}", tmp.display())))?;
    }
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(io(format!("replacing {}", path.display())))?;
    tracing::debug!(path = %path.display(), "snapshot written");
    Ok(())
}

/// Starts a replay: the recording drives the engine and the cache, captured `/info` responses
/// stand in for upstream, and market metadata comes from those captures (a recording holds
/// websocket frames only).
fn start_replay(
    replay: &ReplayConfig,
    timeout: Duration,
    from: Option<u64>,
    until: Option<u64>,
) -> Result<(mpsc::Receiver<MarketEvent>, Market, Option<SteppedReplay>), ServerError> {
    let dir = replay.info_fixtures.clone().unwrap_or_else(|| {
        if replay.recording.is_dir() {
            replay.recording.join("info")
        } else {
            market::default_fixtures_dir(&replay.recording)
        }
    });
    let fixtures =
        Fixtures::load(&dir).map_err(io(format!("reading info fixtures in {}", dir.display())))?;
    let parse = |name: &str| -> Result<Option<serde_json::Value>, ServerError> {
        fixtures
            .named(name)
            .map(|b| {
                serde_json::from_slice(&b).map_err(|source| ServerError::Json {
                    context: format!("parsing fixture {name}"),
                    source,
                })
            })
            .transpose()
    };
    // `allPerpMetas` lists every dex. Its first entry has the same universe as the `meta`
    // capture (issue #33), which clients read asset indexes from and which keeps every margin
    // table, so `meta` stands for dex 0.
    let mut metas: Vec<sb_types::info::Meta> = match parse("allPerpMetas")? {
        Some(v) => serde_json::from_value(v).unwrap_or_default(),
        None => Vec::new(),
    };
    if let Some(v) = parse("meta")?
        && let Ok(first) = serde_json::from_value::<sb_types::info::Meta>(v)
    {
        if metas.is_empty() {
            metas.push(first);
        } else {
            metas[0] = first;
        }
    }
    if metas.is_empty() {
        tracing::warn!(dir = %dir.display(), "no meta fixture found; no asset will be tradable");
    }
    let mut assets = sb_feed::meta::assets_from_all_metas(&metas);
    if let Some(v) = parse("spotMeta")?
        && let Ok(spot) = serde_json::from_value::<sb_types::info::SpotMeta>(v)
    {
        assets.extend(sb_feed::meta::assets_from_spot_meta(&spot));
    }

    let pace = match replay.pace {
        ReplayPace::Strategy => {
            let strategy = SteppedReplay::window(&replay.recording, from, until)?;
            let cache = strategy.visible().clone();
            cache.set_meta(metas, assets);
            return Ok((
                mpsc::channel(1).1,
                Market::replay(cache, fixtures, Duration::ZERO),
                Some(strategy),
            ));
        }
        ReplayPace::Fast => Pace::AsFast,
        ReplayPace::Recorded => Pace::Recorded {
            speed: replay.speed,
        },
    };
    let (mut recorded, cache) = if replay.recording.is_dir() || from.is_some() || until.is_some() {
        let source = SteppedReplay::window(&replay.recording, from, until)?;
        let cache = source.visible().clone();
        (sb_feed::replay::spawn_archive(source, pace), cache)
    } else {
        sb_feed::spawn_replay(&replay.recording, CoreConfig::default(), pace)?
    };
    cache.set_meta(metas, assets.clone());
    let (tx, rx) = mpsc::channel(1024);
    tokio::spawn(async move {
        if tx
            .send(MarketEvent::Meta { time_ms: 0, assets })
            .await
            .is_err()
        {
            return;
        }
        while let Some(event) = recorded.recv().await {
            if tx.send(event).await.is_err() {
                return;
            }
        }
    });
    Ok((rx, Market::replay(cache, fixtures, timeout), None))
}

/// Fetch `perpsAtOpenInterestCap` of the first dex and of every builder dex, and hand the union
/// to the engine when it changed. A builder dex's list reflects its per-asset streaming caps
/// (`perpDexs.assetToStreamingOiCap`) and its `perpDexLimits` (trading-rules 4.3). A dex that
/// does not answer adds nothing; when none answers the engine's list is left as it is.
async fn refresh_oi_cap(state: &Shared, last: &mut Option<Vec<String>>) {
    let mut requests = vec![serde_json::json!({"type": "perpsAtOpenInterestCap"})];
    requests.extend(
        state
            .market
            .dex_names()
            .into_iter()
            .map(|dex| serde_json::json!({"type": "perpsAtOpenInterestCap", "dex": dex})),
    );
    let mut coins: Vec<String> = Vec::new();
    let mut answered = false;
    for request in requests {
        let up = state.market.upstream(&request, Duration::ZERO).await;
        if up.status != 200 {
            continue;
        }
        if let Ok(more) = serde_json::from_slice::<Vec<String>>(&up.body) {
            coins.extend(more);
            answered = true;
        }
    }
    if !answered {
        return;
    }
    coins.sort();
    coins.dedup();
    if last.as_ref() == Some(&coins) {
        return;
    }
    let command = sb_engine::Command::SetOpenInterestCapped {
        coins: coins.clone(),
    };
    if state
        .rt
        .execute(state::OI_CAP_ACCOUNT, command)
        .await
        .is_ok()
    {
        *last = Some(coins);
    }
}
