//! Resource subscriptions: the client subscribes to `shadowbook://account`, `journal`, `orders`
//! or `fills`, and gets `notifications/resources/updated` when a fill lands or an order changes
//! state, instead of polling.
//!
//! Two ways in, one websocket:
//! - handshake revisions (2025-11-25 and earlier): `resources/subscribe` adds a URI to the
//!   session's set, and updates go to the session's sink untagged;
//! - 2026-07-28: each `subscriptions/listen` stream names its URIs and has its own sink, and
//!   every update on it carries the stream's id in `_meta` (`io.modelcontextprotocol/subscriptionId`).
//!
//! One websocket per session follows the active account's `orderUpdates` and `userFills`
//! channels on the server while anything is subscribed. A burst of frames (an order and its
//! fills arrive as separate frames) becomes one notification per subscribed resource.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio_tungstenite::tungstenite::Message;

use crate::{ACCOUNT_URI, FILLS_URI, JOURNAL_URI, META_SUBSCRIPTION, ORDERS_URI};

/// Frames closer together than this are one change.
const SETTLE: Duration = Duration::from_millis(60);
/// The server closes a websocket that has been quiet for a minute.
const PING_EVERY: Duration = Duration::from_secs(20);

/// One `subscriptions/listen` stream.
struct Listener {
    token: u64,
    /// The listen request's JSON-RPC id, stamped on every update.
    tag: Value,
    uris: BTreeSet<String>,
    sink: UnboundedSender<Value>,
}

#[derive(Default)]
struct State {
    /// Handshake-era subscriptions and where their updates go.
    subs: BTreeSet<String>,
    sink: Option<UnboundedSender<Value>>,
    listeners: Vec<Listener>,
    next_token: u64,
}

impl State {
    fn active(&self) -> bool {
        (!self.subs.is_empty() && self.sink.is_some())
            || self
                .listeners
                .iter()
                .any(|l| !l.uris.is_empty() && !l.sink.is_closed())
    }

    /// Tells every subscriber of a changed resource; forgets streams whose reader is gone.
    fn notify(&mut self, changed: &BTreeSet<&str>) {
        if let Some(sink) = &self.sink {
            for uri in changed.iter().filter(|u| self.subs.contains(**u)) {
                let _ = sink.send(json!({"jsonrpc": "2.0",
                                         "method": "notifications/resources/updated",
                                         "params": {"uri": uri}}));
            }
        }
        self.listeners.retain(|l| !l.sink.is_closed());
        for l in &self.listeners {
            for uri in changed.iter().filter(|u| l.uris.contains(**u)) {
                let _ = l.sink.send(json!({"jsonrpc": "2.0",
                                           "method": "notifications/resources/updated",
                                           "params": {"_meta": {META_SUBSCRIPTION: l.tag},
                                                      "uri": uri}}));
            }
        }
    }
}

#[derive(Default)]
pub struct Watch {
    state: Arc<Mutex<State>>,
    /// The account followed and the task following it.
    task: Mutex<Option<(String, tokio::task::JoinHandle<()>)>>,
}

impl Watch {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("watch state")
    }

    /// Where handshake-era notifications go (the stdio writer, or an HTTP session's stream).
    pub fn set_sink(&self, sink: UnboundedSender<Value>) {
        self.state().sink = Some(sink);
    }

    pub fn subscribe(&self, uri: &str) {
        self.state().subs.insert(uri.to_string());
    }

    pub fn unsubscribe(&self, uri: &str) {
        let active = {
            let mut state = self.state();
            state.subs.remove(uri);
            state.active()
        };
        if !active {
            self.stop();
        }
    }

    /// Adds a listen stream. The caller has already sent its acknowledgment to `sink`.
    pub fn listen(&self, tag: Value, uris: BTreeSet<String>, sink: UnboundedSender<Value>) -> u64 {
        let mut state = self.state();
        state.next_token += 1;
        let token = state.next_token;
        state.listeners.push(Listener {
            token,
            tag,
            uris,
            sink,
        });
        token
    }

    #[cfg(test)]
    pub fn listeners(&self) -> usize {
        self.state().listeners.len()
    }

    /// Ends a listen stream (its HTTP response closed).
    pub fn unlisten(&self, token: u64) {
        self.drop_listeners(|l| l.token == token);
    }

    /// Ends the listen stream a `notifications/cancelled` names (stdio).
    pub fn cancel(&self, request_id: &Value) {
        self.drop_listeners(|l| l.tag == *request_id);
    }

    fn drop_listeners(&self, which: impl Fn(&Listener) -> bool) {
        let active = {
            let mut state = self.state();
            state.listeners.retain(|l| !which(l));
            state.active()
        };
        if !active {
            self.stop();
        }
    }

    pub fn stop(&self) {
        if let Some((_, task)) = self.task.lock().expect("task").take() {
            task.abort();
        }
    }

    /// Follows `user` when anything is subscribed. Switching accounts tells every subscriber
    /// that its resource now shows another account.
    pub fn follow(&self, ws_url: &str, user: &str) {
        if !self.state().active() {
            return;
        }
        let mut task = self.task.lock().expect("task");
        if let Some((followed, handle)) = task.as_ref() {
            if followed == user && !handle.is_finished() {
                return;
            }
            let switched = followed != user;
            handle.abort();
            if switched {
                let all: BTreeSet<&str> = [ACCOUNT_URI, JOURNAL_URI, ORDERS_URI, FILLS_URI].into();
                self.state().notify(&all);
            }
        }
        let (url, who, state) = (ws_url.to_string(), user.to_string(), self.state.clone());
        let handle = tokio::spawn(async move { run(url, who, state).await });
        *task = Some((user.to_string(), handle));
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Which resources a websocket frame changes.
pub fn changed_by(frame: &Value) -> &'static [&'static str] {
    match frame["channel"].as_str() {
        Some("orderUpdates") => &[ORDERS_URI],
        Some("userFills") if frame["data"]["isSnapshot"] != true => {
            &[FILLS_URI, ACCOUNT_URI, JOURNAL_URI, ORDERS_URI]
        }
        _ => &[],
    }
}

async fn run(url: String, user: String, state: Arc<Mutex<State>>) {
    loop {
        if let Ok((mut ws, _)) = tokio_tungstenite::connect_async(url.as_str()).await {
            let mut ok = true;
            for channel in ["orderUpdates", "userFills"] {
                let sub = json!({"method": "subscribe",
                                 "subscription": {"type": channel, "user": user}});
                ok &= ws.send(Message::Text(sub.to_string().into())).await.is_ok();
            }
            let mut ping = tokio::time::interval(PING_EVERY);
            ping.tick().await;
            let mut pending: BTreeSet<&str> = BTreeSet::new();
            while ok {
                let next = tokio::select! {
                    msg = ws.next() => msg,
                    _ = ping.tick() => {
                        let p = json!({"method": "ping"}).to_string();
                        ok = ws.send(Message::Text(p.into())).await.is_ok();
                        continue;
                    }
                    // A quiet moment after a burst: tell the client once.
                    _ = tokio::time::sleep(SETTLE), if !pending.is_empty() => {
                        state.lock().expect("watch state").notify(&pending);
                        pending.clear();
                        continue;
                    }
                };
                match next {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(frame) = serde_json::from_str::<Value>(&text) {
                            pending.extend(changed_by(&frame));
                        }
                    }
                    Some(Ok(_)) => {}
                    _ => ok = false,
                }
            }
            if !pending.is_empty() {
                state.lock().expect("watch state").notify(&pending);
            }
        }
        if !state.lock().expect("watch state").active() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
