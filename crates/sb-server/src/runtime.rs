//! The task that owns the [`Engine`].
//!
//! It is the only code that touches the engine. It consumes [`MarketEvent`]s from the feed,
//! command submissions and view closures from request handlers, and publishes what the engine
//! reports: each command result goes to the request that is waiting for it (matched by request
//! id) and every batch of effects goes to a broadcast bus for the websocket user channels and
//! the admin event stream.
//!
//! # Latency model
//!
//! A command lands at `engine.now() + latency_ms`, where `engine.now()` is the latest exchange
//! time the feed has delivered. The engine applies it when the feed moves past that time, so it
//! sees the book as of its modelled arrival, and only then is the caller answered. Nothing is
//! ever decided on a book older than the command.
//!
//! When the feed's stream ends (a replay ran out of recording) the task keeps exchange time
//! moving with a synthetic clock that follows the wall clock, so commands still land, against
//! the last book of the recording.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sb_core::MarketEvent;
use sb_engine::{Command, CommandOutcome, Effect, Engine, Submission};
use tokio::sync::{broadcast, mpsc, oneshot};

/// Effects of one engine step, with the exchange time they happened at.
#[derive(Debug)]
pub struct EffectBatch {
    /// Exchange time after the step.
    pub time_ms: u64,
    /// What the engine reported, in order.
    pub effects: Vec<Effect>,
}

/// A hint that the feed cache changed for a coin, for websocket market channels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarketNote {
    /// A new full book.
    Book(String),
    /// A new best bid/ask.
    Bbo(String),
    /// One or more trades.
    Trade(String),
    /// A new asset context.
    Ctx(String),
}

/// Why the runtime could not answer.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// The engine task has stopped.
    #[error("the engine task has stopped")]
    Closed,
    /// The feed did not move past the command's arrival time in time.
    #[error("timed out waiting for market data to pass the order's arrival time")]
    Timeout,
}

type EngineFn = Box<dyn FnOnce(&mut Engine) -> Vec<Effect> + Send>;

enum Msg {
    Submit {
        account: String,
        command: Command,
        tx_hash: Option<String>,
        immediate: bool,
        reply: oneshot::Sender<CommandOutcome>,
    },
    With(EngineFn),
}

/// A cheap handle on the engine task.
#[derive(Clone)]
pub struct Runtime {
    tx: mpsc::Sender<Msg>,
    effects: broadcast::Sender<Arc<EffectBatch>>,
    notes: broadcast::Sender<MarketNote>,
    feed_ended: Arc<AtomicBool>,
}

impl Runtime {
    /// Starts the engine task. `events` is the feed's stream; `latency_ms` the modelled delay.
    pub fn spawn(engine: Engine, events: mpsc::Receiver<MarketEvent>, latency_ms: u64) -> Self {
        let (tx, rx) = mpsc::channel(1024);
        let (effects, _) = broadcast::channel(4096);
        let (notes, _) = broadcast::channel(8192);
        let feed_ended = Arc::new(AtomicBool::new(false));
        let task = Task {
            feed_ended: feed_ended.clone(),
            synthetic_since: None,
            engine,
            latency_ms,
            pending: HashMap::new(),
            next_id: AtomicU64::new(1),
            effects: effects.clone(),
            notes: notes.clone(),
        };
        tokio::spawn(task.run(events, rx));
        Self {
            tx,
            effects,
            notes,
            feed_ended,
        }
    }

    /// True once the market event stream has ended (a replay ran out of recording) and exchange
    /// time follows the wall clock.
    pub fn feed_ended(&self) -> bool {
        self.feed_ended.load(Ordering::Relaxed)
    }

    /// Subscribes to every batch of engine effects.
    pub fn effects(&self) -> broadcast::Receiver<Arc<EffectBatch>> {
        self.effects.subscribe()
    }

    /// Subscribes to cache-change hints.
    pub fn notes(&self) -> broadcast::Receiver<MarketNote> {
        self.notes.subscribe()
    }

    /// Submits a command through the latency model and waits for the engine's answer.
    pub async fn submit(
        &self,
        account: &str,
        command: Command,
        tx_hash: Option<String>,
        timeout: Duration,
    ) -> Result<CommandOutcome, RuntimeError> {
        self.send(account, command, tx_hash, false, timeout).await
    }

    /// Applies a command at once, with no modelled latency (admin operations and registry
    /// changes that do not touch the market).
    pub async fn execute(
        &self,
        account: &str,
        command: Command,
    ) -> Result<CommandOutcome, RuntimeError> {
        self.send(account, command, None, true, Duration::from_secs(30))
            .await
    }

    async fn send(
        &self,
        account: &str,
        command: Command,
        tx_hash: Option<String>,
        immediate: bool,
        timeout: Duration,
    ) -> Result<CommandOutcome, RuntimeError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Submit {
                account: account.to_string(),
                command,
                tx_hash,
                immediate,
                reply,
            })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        match tokio::time::timeout(timeout, rx).await {
            Err(_) => Err(RuntimeError::Timeout),
            Ok(Err(_)) => Err(RuntimeError::Closed),
            Ok(Ok(outcome)) => Ok(outcome),
        }
    }

    /// Runs `f` on the engine and returns its result. Use for views.
    pub async fn view<T, F>(&self, f: F) -> Result<T, RuntimeError>
    where
        T: Send + 'static,
        F: FnOnce(&Engine) -> T + Send + 'static,
    {
        self.mutate(move |e| (f(e), Vec::new())).await
    }

    /// Runs `f` with mutable access; the effects it returns are published like any others.
    pub async fn mutate<T, F>(&self, f: F) -> Result<T, RuntimeError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Engine) -> (T, Vec<Effect>) + Send + 'static,
    {
        let (reply, rx) = oneshot::channel();
        let boxed: EngineFn = Box::new(move |e| {
            let (value, fx) = f(e);
            let _ = reply.send(value);
            fx
        });
        self.tx
            .send(Msg::With(boxed))
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)
    }
}

struct Task {
    feed_ended: Arc<AtomicBool>,
    /// Set when the feed's stream has ended: the instant exchange time was last advanced to.
    synthetic_since: Option<Instant>,
    engine: Engine,
    latency_ms: u64,
    pending: HashMap<u64, oneshot::Sender<CommandOutcome>>,
    next_id: AtomicU64,
    effects: broadcast::Sender<Arc<EffectBatch>>,
    notes: broadcast::Sender<MarketNote>,
}

impl Task {
    async fn run(mut self, mut events: mpsc::Receiver<MarketEvent>, mut rx: mpsc::Receiver<Msg>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let feed_open = self.synthetic_since.is_none();
            tokio::select! {
                ev = events.recv(), if feed_open => match ev {
                    Some(ev) => {
                        self.on_event(&ev);
                        // Drain what is already queued so a fast replay is not slowed by
                        // interleaving, but stay responsive to requests.
                        for _ in 0..256 {
                            match events.try_recv() {
                                Ok(ev) => self.on_event(&ev),
                                Err(_) => break,
                            }
                        }
                    }
                    None => {
                        tracing::info!("market event stream ended; exchange time now follows the wall clock");
                        self.synthetic_since = Some(Instant::now());
                        self.feed_ended.store(true, Ordering::Relaxed);
                    }
                },
                msg = rx.recv() => match msg {
                    Some(msg) => {
                        // With the synthetic clock, "the latest exchange time" is now.
                        self.synthetic_tick();
                        self.on_msg(msg);
                    }
                    None => break,
                },
                _ = ticker.tick(), if !feed_open => self.synthetic_tick(),
            }
        }
    }

    /// After the feed's stream has ended: moves exchange time forward by the wall-clock time
    /// that passed since the last such step.
    fn synthetic_tick(&mut self) {
        let Some(since) = self.synthetic_since else {
            return;
        };
        let elapsed = since.elapsed().as_millis() as u64;
        if elapsed > 0 {
            self.synthetic_since = Some(since + Duration::from_millis(elapsed));
            let time_ms = self.engine.now().saturating_add(elapsed);
            self.on_event(&MarketEvent::Clock { time_ms });
        }
    }

    fn on_event(&mut self, ev: &MarketEvent) {
        let fx = self.engine.apply_event(ev);
        self.publish(fx);
        let note = match ev {
            MarketEvent::Book { coin, .. } => Some(MarketNote::Book(coin.clone())),
            MarketEvent::Bbo { coin, .. } => Some(MarketNote::Bbo(coin.clone())),
            MarketEvent::Trade { coin, .. } => Some(MarketNote::Trade(coin.clone())),
            MarketEvent::AssetCtx { coin, .. } => Some(MarketNote::Ctx(coin.clone())),
            _ => None,
        };
        if let Some(note) = note {
            let _ = self.notes.send(note);
        }
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::With(f) => {
                let fx = f(&mut self.engine);
                self.publish(fx);
            }
            Msg::Submit {
                account,
                command,
                tx_hash,
                immediate,
                reply,
            } => {
                let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                self.pending.insert(request_id, reply);
                let now = self.engine.now();
                let submission = Submission {
                    request_id,
                    account,
                    apply_at: if immediate {
                        now
                    } else {
                        now.saturating_add(self.latency_ms)
                    },
                    command,
                    tx_hash,
                };
                if immediate {
                    let fx = self.engine.execute(submission);
                    self.publish(fx);
                } else {
                    self.engine.submit(submission);
                }
            }
        }
    }

    fn publish(&mut self, fx: Vec<Effect>) {
        if fx.is_empty() {
            return;
        }
        for effect in &fx {
            if let Effect::CommandResult {
                request_id,
                outcome,
                ..
            } = effect
                && let Some(reply) = self.pending.remove(request_id)
            {
                let _ = reply.send(outcome.clone());
            }
        }
        let _ = self.effects.send(Arc::new(EffectBatch {
            time_ms: self.engine.now(),
            effects: fx,
        }));
    }
}
