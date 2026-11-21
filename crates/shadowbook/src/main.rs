//! The `shadowbook` command line.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use rust_decimal::Decimal;
use sb_server::{DefaultSource, ReplayConfig, ReplayPace, Server, ServerConfig};

/// Shadowbook: a paper-trading exchange that answers like Hyperliquid's API.
///
/// Point a bot's base URL at Shadowbook and it trades fake money against the live mainnet
/// order book. Market data is mirrored from Hyperliquid; accounts, orders and fills are
/// simulated locally. Nothing is ever sent to Hyperliquid on your behalf.
#[derive(Parser)]
#[command(name = "shadowbook", version, propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server.
    ///
    /// Serves POST /info, POST /exchange and GET /ws like api.hyperliquid.xyz, plus an admin
    /// API under /shadowbook/ (health, accounts, agents, config, event stream).
    ///
    /// Settings come from built-in defaults, then the config file, then flags.
    #[command(after_long_help = EXAMPLES)]
    Serve(Box<ServeArgs>),
}

const EXAMPLES: &str = "\
Examples:
  shadowbook serve
      Live mainnet data on 127.0.0.1:3001, the local URL the official SDKs already know
      (Python: constants.LOCAL_API_URL, Rust: BaseUrl::Localhost).

  shadowbook serve --replay fixtures/ws/BTC.all.jsonl --replay-pace fast
      Offline: run against a recording. No network is used.

  shadowbook serve --config shadowbook.toml --starting-balance 50000 -v

Config file (TOML), every key optional:
  listen = \"127.0.0.1:3001\"
  starting_balance = \"10000\"
  latency_ms = 200
  cancel_share = \"0.5\"
  auto_create = true
  fund_on_read = true              # fund an address the first time a user-scoped read names it
  strict_builder = false
  default_source = \"testnet\"      # chain clients sign for: testnet | mainnet (also the
                                   # hyperliquidChain user-signed actions must carry)
  data_dir = \"data\"
  liquidations = true              # liquidate below maintenance margin on mark updates
  liquidation_partial_threshold = \"100000\"   # notional above which 20% goes at a time
  ip_rate_limit = true             # mainnet's 1200 weight/min per IP, 429 + null past it
  admin_token = \"...\"            # admin API from any address with Authorization: Bearer
  [replay]
  recording = \"fixtures/ws/BTC.all.jsonl\"
  pace = \"recorded\"               # recorded | fast

Admin API (loopback callers only, unless admin_token is set; then the token is required):
  GET  /shadowbook/health                      POST /shadowbook/accounts {address, balance?}
  GET  /shadowbook/accounts                    POST /shadowbook/accounts/<addr>/fund {amount}
  GET  /shadowbook/config                      POST /shadowbook/accounts/<addr>/reset {balance?}
  GET  /shadowbook/events (NDJSON stream)      POST /shadowbook/agents {master, agent, name?}
  DELETE /shadowbook/agents/<addr>             POST /shadowbook/mark {coin, markPx}";

#[derive(Clone, Copy, ValueEnum)]
enum PaceArg {
    /// Paced by recorded time.
    Recorded,
    /// As fast as possible; the book then stays at the end of the recording.
    Fast,
}

#[derive(Clone, Copy, ValueEnum)]
enum SourceArg {
    /// `source: "a"` (ccxt, nktkas).
    Mainnet,
    /// `source: "b"` (official Python, Rust and Go SDKs pointed at a custom URL).
    Testnet,
}

#[derive(Args)]
struct ServeArgs {
    /// TOML config file. Flags override it.
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Address to listen on [default: 127.0.0.1:3001]. The admin API answers only loopback
    /// callers unless --admin-token is set.
    #[arg(short, long, value_name = "ADDR")]
    listen: Option<SocketAddr>,

    /// Upstream HTTP base URL [default: https://api.hyperliquid.xyz].
    #[arg(long, value_name = "URL")]
    upstream_http: Option<String>,

    /// Upstream websocket URL [default: wss://api.hyperliquid.xyz/ws].
    #[arg(long, value_name = "URL")]
    upstream_ws: Option<String>,

    /// USDC a new paper account starts with [default: 10000].
    #[arg(long, value_name = "USDC")]
    starting_balance: Option<Decimal>,

    /// Modelled order latency in milliseconds [default: 200]. An order lands this long after
    /// the latest exchange time seen on the feed.
    #[arg(long, value_name = "MS")]
    latency_ms: Option<u64>,

    /// Share of unexplained queue shrinkage assumed to be ahead of a resting order, 0 to 1
    /// [default: 0.5]. The main accuracy setting of resting fills.
    #[arg(long, value_name = "SHARE")]
    cancel_share: Option<Decimal>,

    /// Never liquidate: positions survive any mark price (trigger orders still fire).
    #[arg(long, action = ArgAction::SetTrue)]
    no_liquidations: bool,

    /// Do not create accounts for unknown signers; create them through the admin API instead.
    #[arg(long, action = ArgAction::SetTrue)]
    no_auto_create: bool,

    /// Do not fund an address the first time a user-scoped /info request or websocket
    /// subscription names it; such an address then reads as an empty account until it signs.
    #[arg(long, action = ArgAction::SetTrue)]
    no_fund_on_read: bool,

    /// Reject orders whose builder fee was not approved, as mainnet does. Off by default
    /// because several clients attach a builder without asking.
    #[arg(long, action = ArgAction::SetTrue)]
    strict_builder: bool,

    /// Chain assumed for an L1 signature from a signer seen for the first time, and the
    /// `hyperliquidChain` user-signed actions must name [default: testnet].
    #[arg(long, value_enum, value_name = "CHAIN")]
    default_source: Option<SourceArg>,

    /// Directory for engine snapshots (written periodically and on shutdown, loaded on start).
    /// [default: ./data when live; none when replaying]
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// Keep nothing on disk.
    #[arg(long, action = ArgAction::SetTrue, conflicts_with = "data_dir")]
    no_persist: bool,

    /// Run against a recording (fixtures/ws/*.all.jsonl format) instead of mainnet.
    #[arg(long, value_name = "RECORDING")]
    replay: Option<PathBuf>,

    /// How a replay is paced [default: recorded].
    #[arg(long, value_enum, value_name = "PACE", requires = "replay")]
    replay_pace: Option<PaceArg>,

    /// Playback rate of a recorded-pace replay [default: 1.0].
    #[arg(long, value_name = "RATE", requires = "replay")]
    replay_speed: Option<f64>,

    /// Directory of captured /info responses that stand in for upstream during a replay
    /// [default: the `info` directory next to the recording's directory].
    #[arg(long, value_name = "DIR", requires = "replay")]
    replay_info: Option<PathBuf>,

    /// Token for the admin API (`Authorization: Bearer <token>`); lets non-loopback callers in.
    /// Also read from SHADOWBOOK_ADMIN_TOKEN.
    #[arg(
        long,
        value_name = "TOKEN",
        env = "SHADOWBOOK_ADMIN_TOKEN",
        hide_env_values = true
    )]
    admin_token: Option<String>,

    /// Do not apply mainnet's REST IP rate limit.
    #[arg(long, action = ArgAction::SetTrue)]
    no_rate_limit: bool,

    /// More logging: -v info, -vv debug, -vvv trace. The default prints warnings only.
    #[arg(short, long, action = ArgAction::Count)]
    verbose: u8,

    /// Log as JSON lines.
    #[arg(long, action = ArgAction::SetTrue)]
    log_json: bool,
}

fn init_logging(verbose: u8, json: bool) {
    use tracing_subscriber::EnvFilter;
    let level = match verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    // SHADOWBOOK_LOG takes a full filter, e.g. `sb_feed=debug,sb_server=info`.
    let filter = std::env::var("SHADOWBOOK_LOG")
        .ok()
        .and_then(|f| EnvFilter::try_new(f).ok())
        .unwrap_or_else(|| EnvFilter::new(level));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    if json {
        builder.json().init();
    } else {
        builder.init();
    }
}

fn build_config(args: &ServeArgs) -> anyhow::Result<ServerConfig> {
    let mut cfg = match &args.config {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            toml::from_str::<ServerConfig>(&text)
                .with_context(|| format!("parsing {}", path.display()))?
        }
        None => ServerConfig::default(),
    };
    if let Some(v) = args.listen {
        cfg.listen = v;
    }
    if let Some(v) = &args.upstream_http {
        cfg.upstream_http.clone_from(v);
    }
    if let Some(v) = &args.upstream_ws {
        cfg.upstream_ws.clone_from(v);
    }
    if let Some(v) = args.starting_balance {
        cfg.starting_balance = v;
    }
    if let Some(v) = args.latency_ms {
        cfg.latency_ms = v;
    }
    if let Some(v) = args.cancel_share {
        cfg.cancel_share = v;
    }
    if args.no_liquidations {
        cfg.liquidations = false;
    }
    if args.no_auto_create {
        cfg.auto_create = false;
    }
    if args.no_fund_on_read {
        cfg.fund_on_read = false;
    }
    if args.strict_builder {
        cfg.strict_builder = true;
    }
    if let Some(t) = &args.admin_token {
        cfg.admin_token = Some(t.clone());
    }
    if args.no_rate_limit {
        cfg.ip_rate_limit = false;
    }
    if let Some(v) = args.default_source {
        cfg.default_source = match v {
            SourceArg::Mainnet => DefaultSource::Mainnet,
            SourceArg::Testnet => DefaultSource::Testnet,
        };
    }
    if let Some(recording) = &args.replay {
        let base = cfg.replay.take();
        cfg.replay = Some(ReplayConfig {
            recording: recording.clone(),
            pace: base.as_ref().map_or(ReplayPace::Recorded, |r| r.pace),
            speed: base.as_ref().map_or(1.0, |r| r.speed),
            info_fixtures: base.and_then(|r| r.info_fixtures),
        });
    }
    if let Some(replay) = &mut cfg.replay {
        if let Some(p) = args.replay_pace {
            replay.pace = match p {
                PaceArg::Recorded => ReplayPace::Recorded,
                PaceArg::Fast => ReplayPace::Fast,
            };
        }
        if let Some(s) = args.replay_speed {
            replay.speed = s;
        }
        if let Some(d) = &args.replay_info {
            replay.info_fixtures = Some(d.clone());
        }
    }
    if let Some(dir) = &args.data_dir {
        cfg.data_dir = Some(dir.clone());
    } else if args.no_persist {
        cfg.data_dir = None;
    } else if cfg.data_dir.is_none() && cfg.replay.is_none() {
        // A replay starts from the recording's time every run, so its state is not kept
        // unless asked for.
        cfg.data_dir = Some(PathBuf::from("data"));
    }
    anyhow::ensure!(
        cfg.cancel_share >= Decimal::ZERO && cfg.cancel_share <= Decimal::ONE,
        "cancel_share must be between 0 and 1"
    );
    anyhow::ensure!(
        !cfg.starting_balance.is_sign_negative(),
        "starting_balance must not be negative"
    );
    Ok(cfg)
}

async fn serve(args: ServeArgs) -> anyhow::Result<()> {
    init_logging(args.verbose, args.log_json);
    let cfg = build_config(&args)?;
    let server = Server::start(cfg.clone()).await?;
    let addr = server.local_addr();
    let source = match &cfg.replay {
        Some(r) => format!("replay of {}", r.recording.display()),
        None => format!("live data from {}", cfg.upstream_http),
    };
    eprintln!("shadowbook listening on http://{addr} ({source})");
    eprintln!(
        "  paper accounts start with {} USDC; admin API at http://{addr}/shadowbook/health",
        cfg.starting_balance
    );
    if !addr.ip().is_loopback() && cfg.admin_token.is_none() {
        eprintln!(
            "  note: listening on {addr}; the admin API refuses non-loopback callers (set --admin-token to allow them)"
        );
    }

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("installing the SIGTERM handler")?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    eprintln!("shutting down");
    server.shutdown().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Cmd::Serve(args) => serve(*args).await,
    }
}
