//! Resource subscriptions: the client subscribes to `shadowbook://account`, `journal`, `orders`
//! or `fills`, and gets `notifications/resources/updated` when a fill lands or an order changes
//! state, instead of polling.
//!
//! One websocket per session follows the active account's `orderUpdates` and `userFills`
//! channels on the server. A burst of frames (an order and its fills arrive as separate frames)
//! becomes one notification per subscribed resource.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio_tungstenite::tungstenite::Message;

use crate::{ACCOUNT_URI, FILLS_URI, JOURNAL_URI, ORDERS_URI};

/// Frames closer together than this are one change.
const SETTLE: Duration = Duration::from_millis(60);
/// The server closes a websocket that has been quiet for a minute.
const PING_EVERY: Duration = Duration::from_secs(20);

#[derive(Default)]
pub struct Watch {
    subs: Arc<Mutex<BTreeSet<String>>>,
    sink: Mutex<Option<UnboundedSender<Value>>>,
    /// The account followed and the task following it.
    task: Mutex<Option<(String, tokio::task::JoinHandle<()>)>>,
}

impl Watch {
    /// Where notifications go (the stdio writer).
    pub fn set_sink(&self, sink: UnboundedSender<Value>) {
        *self.sink.lock().expect("sink") = Some(sink);
    }

    pub fn subscribe(&self, uri: &str) {
        self.subs.lock().expect("subs").insert(uri.to_string());
    }

    pub fn unsubscribe(&self, uri: &str) {
        let empty = {
            let mut subs = self.subs.lock().expect("subs");
            subs.remove(uri);
            subs.is_empty()
        };
        if empty {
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
        if self.subs.lock().expect("subs").is_empty() {
            return;
        }
        let Some(sink) = self.sink.lock().expect("sink").clone() else {
            return;
        };
        let mut task = self.task.lock().expect("task");
        if let Some((followed, handle)) = task.as_ref() {
            if followed == user && !handle.is_finished() {
                return;
            }
            let switched = followed != user;
            handle.abort();
            if switched {
                let all: BTreeSet<&str> = [ACCOUNT_URI, JOURNAL_URI, ORDERS_URI, FILLS_URI].into();
                send(&sink, &self.subs, &all);
            }
        }
        let (url, who, subs) = (ws_url.to_string(), user.to_string(), self.subs.clone());
        let handle = tokio::spawn(async move { run(url, who, subs, sink).await });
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

fn send(sink: &UnboundedSender<Value>, subs: &Mutex<BTreeSet<String>>, changed: &BTreeSet<&str>) {
    let subs = subs.lock().expect("subs").clone();
    for uri in changed.iter().filter(|u| subs.contains(**u)) {
        let _ = sink.send(
            json!({"jsonrpc": "2.0", "method": "notifications/resources/updated",
                                 "params": {"uri": uri}}),
        );
    }
}

async fn run(
    url: String,
    user: String,
    subs: Arc<Mutex<BTreeSet<String>>>,
    sink: UnboundedSender<Value>,
) {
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
                        send(&sink, &subs, &pending);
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
                send(&sink, &subs, &pending);
            }
        }
        if sink.is_closed() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
