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
//! A command lands at `engine.now() + base_ms + jitter`, where `engine.now()` is the latest
//! exchange time the feed has delivered and `jitter` is drawn from `[0, jitter_ms]` by hashing
//! the request ([`Latency::delay_ms`]): the signed action's hash when there is one, else the
//! account and the command. No clock and no random source are involved, so the same request
//! always lands after the same delay. Orders, cancels, modifies and every other signed action go
//! through the same model, so a cancel can lose a race against a fill exactly as on mainnet.
//!
//! The engine applies a command when the feed moves past its arrival time, so it sees every
//! book update stamped at or before that time (the first book state at or after its arrival),
//! and only then is the caller answered. Nothing is ever decided on a book older than the
//! command. The `apply_at` chosen here is part of the recorded input, so replays need no model.
//!
//! # Recording
//!
//! With a [`Recorder`] the task logs every engine input it applies, in order, with the effects
//! it returned (the Flight Recorder, `sb-recorder`). Every way into the engine goes through
//! the task as a typed [`Input`], so the log replays to the same state; views get read-only
//! access. Clock ticks that change nothing are coalesced by the recorder
//! ([`Recorder::clock`]): an idle server writes one line a second, not twenty. An annotation
//! is answered only once its line has been handed to the operating system.
//!
//! Outside strategy mode, when the feed's stream ends (a replay ran out of recording) the task keeps exchange time
//! moving with a synthetic clock that follows the wall clock, so commands still land, against
//! the last book of the recording.

use std::collections::HashMap;
use std::sync::Arc;

use crate::fanout::EffectRouter;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use std::path::PathBuf;

use crate::candles::Tape;
use crate::config::Latency;
use sb_core::MarketEvent;
use sb_engine::{Command, CommandOutcome, Effect, Engine, Submission};
use sb_feed::replay::SteppedReplay;
use sb_recorder::{Annotation, AnnotationRequest, Input, Recorder, SessionCapital, SessionMeta};

use crate::portfolio::PortfolioHistory;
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
    /// Invalid strategy-clock operation or unreadable recording.
    #[error("strategy clock: {0}")]
    Clock(String),
    /// The engine task has stopped.
    #[error("the engine task has stopped")]
    Closed,
    /// The feed did not move past the command's arrival time in time.
    #[error("timed out waiting for market data to pass the order's arrival time")]
    Timeout,
    /// Annotations need a recording.
    #[error("recording is off: start the server with --record <dir> or a data directory")]
    NotRecording,
    /// The recorder could not write.
    #[error("recorder: {0}")]
    Recorder(String),
}

type ViewFn = Box<dyn FnOnce(&Engine, &SessionCapital, &PortfolioHistory) + Send>;

/// The session being recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingInfo {
    /// Session name.
    pub session: String,
    /// Session directory.
    pub dir: PathBuf,
}

enum Msg {
    Advance {
        to_ms: Option<u64>,
        reply: oneshot::Sender<Result<u64, RuntimeError>>,
    },
    Submit {
        account: String,
        command: Command,
        tx_hash: Option<String>,
        immediate: bool,
        reply: oneshot::Sender<CommandOutcome>,
    },
    View(ViewFn),
    Apply {
        input: Input,
        reply: oneshot::Sender<bool>,
    },
    Annotate {
        request: AnnotationRequest,
        reply: oneshot::Sender<Result<Annotation, RuntimeError>>,
    },
    Finish {
        reply: oneshot::Sender<Option<SessionMeta>>,
    },
}

/// A cheap handle on the engine task.
#[derive(Clone)]
pub struct Runtime {
    tx: mpsc::Sender<Msg>,
    effects: broadcast::Sender<Arc<EffectBatch>>,
    router: Arc<EffectRouter>,
    notes: broadcast::Sender<MarketNote>,
    feed_ended: Arc<AtomicBool>,
    recording: Option<RecordingInfo>,
    next_id: Arc<AtomicU64>,
}

impl Runtime {
    /// Starts the engine task. `events` is the feed's stream; `latency` the modelled delay;
    /// `recorder` logs every input when given.
    pub fn spawn(
        engine: Engine,
        events: mpsc::Receiver<MarketEvent>,
        latency: Latency,
        recorder: Option<Recorder>,
    ) -> Self {
        Self::spawn_with_strategy(
            engine,
            events,
            latency,
            recorder,
            None,
            None,
            crate::Restored::default(),
        )
    }

    pub(crate) fn spawn_with_strategy(
        engine: Engine,
        events: mpsc::Receiver<MarketEvent>,
        latency: Latency,
        recorder: Option<Recorder>,
        strategy: Option<SteppedReplay>,
        tape: Option<Arc<Tape>>,
        restored: crate::Restored,
    ) -> Self {
        let (tx, rx) = mpsc::channel(1024);
        let (effects, _) = broadcast::channel(4096);
        let router = Arc::new(EffectRouter::default());
        let (notes, _) = broadcast::channel(8192);
        let feed_ended = Arc::new(AtomicBool::new(false));
        let recording = recorder.as_ref().map(|r| RecordingInfo {
            session: r.session_id().to_string(),
            dir: r.dir().to_path_buf(),
        });
        // A snapshot's ledger and history continue; otherwise both start from the engine as it
        // is (accounts restored from an older snapshot count from their value now).
        let (capital, portfolio) = match restored.portfolio {
            Some(s) => (s.capital, s.history),
            None => (SessionCapital::new(&engine), PortfolioHistory::default()),
        };
        // Request ids never repeat: above the saved counter and above every command still in
        // flight in the engine or the ledger (a snapshot from before the counter was saved).
        let first_id = [
            Some(restored.next_request_id),
            engine.max_pending_request_id().map(|i| i + 1),
            capital.max_pending_request_id().map(|i| i + 1),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(1)
        .max(1);
        let next_id = Arc::new(AtomicU64::new(first_id));
        let task = Task {
            strategy,
            tape,
            capital,
            portfolio,
            recorder,
            feed_ended: feed_ended.clone(),
            synthetic_since: None,
            engine,
            latency,
            pending: HashMap::new(),
            next_id: next_id.clone(),
            effects: effects.clone(),
            router: router.clone(),
            notes: notes.clone(),
        };
        tokio::spawn(task.run(events, rx));
        Self {
            tx,
            effects,
            router,
            notes,
            feed_ended,
            recording,
            next_id,
        }
    }

    /// The request id the next command will get. Every id handed out so far is lower, so a
    /// snapshot that saves this after reading the engine never lets an id repeat.
    pub fn next_request_id(&self) -> u64 {
        self.next_id.load(Ordering::SeqCst)
    }

    /// Advance a strategy replay to an absolute exchange time or to the next book.
    pub async fn advance(&self, to_ms: Option<u64>) -> Result<u64, RuntimeError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Advance { to_ms, reply })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)?
    }

    /// The session being recorded, if any.
    pub fn recording(&self) -> Option<&RecordingInfo> {
        self.recording.as_ref()
    }

    /// True once the recording runs out. Strategy replays stay paused at EOF.
    pub fn feed_ended(&self) -> bool {
        self.feed_ended.load(Ordering::Relaxed)
    }

    /// Subscribes to every batch of engine effects.
    pub fn effects(&self) -> broadcast::Receiver<Arc<EffectBatch>> {
        self.effects.subscribe()
    }

    /// The batches of engine effects by account, for websocket connections.
    pub fn router(&self) -> &Arc<EffectRouter> {
        &self.router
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
        self.view_capital(move |e, _| f(e)).await
    }

    /// Runs `f` on the engine, the session capital ledger and the `portfolio` samples.
    pub(crate) async fn view_capital_portfolio<T, F>(&self, f: F) -> Result<T, RuntimeError>
    where
        T: Send + 'static,
        F: FnOnce(&Engine, &SessionCapital, &PortfolioHistory) -> T + Send + 'static,
    {
        let (reply, rx) = oneshot::channel();
        let boxed: ViewFn = Box::new(move |e, c, p| {
            let _ = reply.send(f(e, c, p));
        });
        self.tx
            .send(Msg::View(boxed))
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)
    }

    pub(crate) async fn view_capital<T, F>(&self, f: F) -> Result<T, RuntimeError>
    where
        T: Send + 'static,
        F: FnOnce(&Engine, &SessionCapital) -> T + Send + 'static,
    {
        let (reply, rx) = oneshot::channel();
        let boxed: ViewFn = Box::new(move |e, capital, _| {
            let _ = reply.send(f(e, capital));
        });
        self.tx
            .send(Msg::View(boxed))
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)
    }

    /// Applies an input at once (admin changes) and records it. Returns whether it changed
    /// anything; its effects are published like any others.
    pub async fn apply(&self, input: Input) -> Result<bool, RuntimeError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Apply { input, reply })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)
    }

    /// Stores an annotation in the recording, at the engine's current position in the log.
    pub async fn annotate(&self, request: AnnotationRequest) -> Result<Annotation, RuntimeError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Annotate { request, reply })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)?
    }

    /// Closes the recording: writes the final state and the session summary. Later inputs are
    /// not recorded. `None` when nothing was being recorded.
    pub async fn finish_recording(&self) -> Result<Option<SessionMeta>, RuntimeError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Finish { reply })
            .await
            .map_err(|_| RuntimeError::Closed)?;
        rx.await.map_err(|_| RuntimeError::Closed)
    }
}

struct Task {
    strategy: Option<SteppedReplay>,
    /// A replay's record of released trades and funding settlements (`candleSnapshot`,
    /// `fundingHistory`). `None` live.
    tape: Option<Arc<Tape>>,
    capital: SessionCapital,
    portfolio: PortfolioHistory,
    recorder: Option<Recorder>,
    feed_ended: Arc<AtomicBool>,
    /// Set when the feed's stream has ended: the instant exchange time was last advanced to.
    synthetic_since: Option<Instant>,
    engine: Engine,
    latency: Latency,
    pending: HashMap<u64, oneshot::Sender<CommandOutcome>>,
    next_id: Arc<AtomicU64>,
    effects: broadcast::Sender<Arc<EffectBatch>>,
    router: Arc<EffectRouter>,
    notes: broadcast::Sender<MarketNote>,
}

impl Task {
    async fn run(mut self, mut events: mpsc::Receiver<MarketEvent>, mut rx: mpsc::Receiver<Msg>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let feed_open = self.strategy.is_none() && self.synthetic_since.is_none();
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
                _ = ticker.tick(), if self.synthetic_since.is_some() => self.synthetic_tick(),
            }
            if let Some(r) = self.recorder.as_mut()
                && let Err(e) = r.flush()
            {
                tracing::error!(error = %e, "recording stopped: flushing failed");
                self.recorder = None;
            }
        }
    }

    /// Logs one applied input. A recorder that cannot write is dropped (the engine goes on).
    fn record(&mut self, input: &Input, fx: &[Effect]) {
        self.capital.input(input, &self.engine);
        let Some(r) = self.recorder.as_mut() else {
            return;
        };
        let written = match input {
            Input::Event(MarketEvent::Clock { .. }) => r.clock(input, fx, &self.engine),
            _ => r.step(input, fx, &self.engine),
        };
        if let Err(e) = written {
            tracing::error!(error = %e, "recording stopped: writing failed");
            self.recorder = None;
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
        if let Some(tape) = &self.tape {
            tape.record(ev);
        }
        if self.recorder.is_some() {
            self.record(&Input::Event(ev.clone()), &fx);
        }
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

    // A blocking SDK call cannot send another advance while waiting for a reply.
    // Drain exactly through its arrival (including all prints at that time) and
    // issue a Clock to release the pending command. Never sleep or skip a print.
    fn advance(&mut self, mut target: Option<u64>) -> Result<u64, RuntimeError> {
        if self.strategy.is_none() {
            return Err(RuntimeError::Clock(
                "requires --replay-pace strategy".into(),
            ));
        }
        if target.is_some_and(|t| t < self.engine.now()) {
            return Err(RuntimeError::Clock(
                "cannot rewind a running session".into(),
            ));
        }
        loop {
            let source = self.strategy.as_mut().expect("checked above");
            let Some(at) = source.next_time() else {
                // Only an outstanding action can take the clock beyond the final
                // frame. An explicit seek past EOF stops at the recording boundary.
                if self.engine.pending_commands() == 0 {
                    target = None;
                }
                self.feed_ended.store(true, Ordering::Relaxed);
                break;
            };
            if target.is_some_and(|t| at > t) {
                break;
            }
            let event = source
                .release()
                .map_err(|err| RuntimeError::Clock(err.to_string()))?
                .expect("next_time is present");
            if target.is_none() && matches!(event, MarketEvent::Book { .. }) {
                target = Some(at.max(self.engine.now()));
            }
            self.on_event(&event);
        }
        if let Some(time_ms) = target
            && (time_ms > self.engine.now() || self.engine.pending_commands() > 0)
        {
            self.on_event(&MarketEvent::Clock { time_ms });
        }
        Ok(self.engine.now())
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Advance { to_ms, reply } => {
                let _ = reply.send(self.advance(to_ms));
            }
            Msg::View(f) => f(&self.engine, &self.capital, &self.portfolio),
            Msg::Apply { input, reply } => {
                let (changed, fx) = input.apply(&mut self.engine);
                self.record(&input, &fx);
                let _ = reply.send(changed);
                self.publish(fx);
            }
            Msg::Annotate { request, reply } => {
                let result = match self.recorder.as_mut() {
                    None => Err(RuntimeError::NotRecording),
                    // Answered only once the note is out of our buffer: a bot told "stored"
                    // must find it in the session even if the server dies right after.
                    Some(r) => r
                        .annotate(request, &self.engine)
                        .and_then(|a| r.flush().map(|()| a))
                        .map_err(|e| RuntimeError::Recorder(e.to_string())),
                };
                let _ = reply.send(result);
            }
            Msg::Finish { reply } => {
                let meta = self.recorder.take().and_then(|r| {
                    r.finish(&self.engine)
                        .map_err(|e| tracing::error!(error = %e, "closing the recording failed"))
                        .ok()
                });
                let _ = reply.send(meta);
            }
            Msg::Submit {
                account,
                command,
                tx_hash,
                immediate,
                reply,
            } => {
                let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
                self.pending.insert(request_id, reply);
                let now = self.engine.now();
                let apply_at = if immediate {
                    now
                } else {
                    now.saturating_add(delay(self.latency, &account, &command, tx_hash.as_deref()))
                };
                let submission = Submission {
                    request_id,
                    account,
                    apply_at,
                    command,
                    tx_hash,
                };
                if immediate {
                    let input = Input::Execute(submission);
                    let (_, fx) = input.apply(&mut self.engine);
                    self.record(&input, &fx);
                    self.publish(fx);
                } else {
                    let input = Input::Submit(submission);
                    input.apply(&mut self.engine);
                    self.record(&input, &[]);
                    if self.strategy.is_some()
                        && let Err(e) = self.advance(Some(apply_at))
                    {
                        tracing::error!(%e, "strategy replay failed");
                        self.pending.remove(&request_id);
                    }
                }
            }
        }
    }

    fn publish(&mut self, fx: Vec<Effect>) {
        self.capital.results(&fx, &self.engine);
        self.portfolio.observe(&self.engine, &self.capital);
        if fx.is_empty() {
            return;
        }
        for effect in &fx {
            if let Effect::Warning {
                account: Some(account),
                warning,
            } = effect
            {
                tracing::warn!(%account, ?warning, "order warning");
            }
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
        let batch = Arc::new(EffectBatch {
            time_ms: self.engine.now(),
            effects: fx,
        });
        self.router.send(&batch);
        let _ = self.effects.send(batch);
    }
}

/// The modelled delay of one request, seeded by the request itself: the signed action's hash
/// (which covers the nonce, so two otherwise equal orders differ) or, for actions without one,
/// the account and the command.
fn delay(latency: Latency, account: &str, command: &Command, tx_hash: Option<&str>) -> u64 {
    match tx_hash {
        Some(h) => latency.delay_ms(h.as_bytes()),
        None => {
            let mut seed = account.as_bytes().to_vec();
            seed.extend(serde_json::to_vec(command).unwrap_or_default());
            latency.delay_ms(&seed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leverage(n: u32) -> Command {
        Command::UpdateLeverage {
            coin: "BTC".into(),
            is_cross: true,
            leverage: n,
        }
    }

    #[test]
    fn jitter_is_seeded_by_the_request_not_the_clock() {
        let l = Latency {
            base_ms: 530,
            jitter_ms: 120,
        };
        let h1 = "0x1111111111111111111111111111111111111111111111111111111111111111";
        let h2 = "0x1111111111111111111111111111111111111111111111111111111111111112";
        // The same request always gets the same delay...
        let d = delay(l, "0xa", &leverage(5), Some(h1));
        for _ in 0..100 {
            assert_eq!(delay(l, "0xa", &leverage(5), Some(h1)), d);
        }
        // ...the action hash decides it, not the account or the command...
        assert_eq!(delay(l, "0xb", &leverage(7), Some(h1)), d);
        // ...and without a hash the account and command do.
        let e = delay(l, "0xa", &leverage(5), None);
        assert_eq!(delay(l, "0xa", &leverage(5), None), e);
        // Every delay is inside [base, base + jitter], and different requests spread over it.
        let ds: Vec<u64> = (0..2000u32)
            .map(|i| delay(l, "0xa", &leverage(i), None))
            .chain(std::iter::once(delay(l, "0xa", &leverage(1), Some(h2))))
            .collect();
        assert!(ds.iter().all(|d| (530..=650).contains(d)));
        let lo = ds.iter().filter(|d| **d < 590).count();
        assert!((800..1200).contains(&lo), "{lo} of 2001 in the lower half");
        assert_eq!(ds.iter().min(), Some(&530));
        assert_eq!(ds.iter().max(), Some(&650));
        // No jitter: exactly the base.
        assert_eq!(
            Latency {
                base_ms: 20,
                jitter_ms: 0
            }
            .delay_ms(b"x"),
            20
        );
        // Pinned: the same request must get the same delay in every build, not just every run.
        assert_eq!(l.delay_ms(b"shadowbook"), 627);
    }
}
