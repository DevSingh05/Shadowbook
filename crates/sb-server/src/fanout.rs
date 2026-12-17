//! Engine effects to websocket connections, by account.
//!
//! Every effect a websocket pushes belongs to one account (`orderUpdates`, `userFills`, the
//! state channels' change triggers, ...). A broadcast woke every connection for every batch of
//! every account, and every connection then re-registered on the channel's one lock: with
//! thousands of connections that lock set the server's pace (docs/performance.md). Here each
//! connection has its own queue and follows the accounts its subscriptions name; the engine
//! task hands a batch only to the connections following an account in it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sb_engine::Effect;
use tokio::sync::mpsc;

use crate::runtime::EffectBatch;

/// Batches one connection may have queued before newer ones are dropped for it (the effects
/// broadcast held as many).
const QUEUE: usize = 4096;

/// What the engine side sends one connection.
pub enum ConnEvent {
    /// A batch with an effect of an account the connection follows.
    Effects(Arc<EffectBatch>),
    /// Fault injection: drop the connection now.
    Drop,
}

#[derive(Default)]
struct Routes {
    conns: HashMap<u64, mpsc::Sender<ConnEvent>>,
    followers: HashMap<String, Vec<u64>>,
    /// Connections whose queue was full, warned about once until they catch up.
    lagging: HashSet<u64>,
}

/// Routes effect batches to the connections that follow the accounts in them.
#[derive(Default)]
pub struct EffectRouter {
    next_id: AtomicU64,
    routes: Mutex<Routes>,
}

/// The account an effect is pushed to, for the effects websockets push.
fn effect_account(effect: &Effect) -> Option<&str> {
    match effect {
        Effect::OrderUpdate { order } => Some(order.account.as_str()),
        Effect::Fill { account, .. }
        | Effect::Funding { account, .. }
        | Effect::Liquidation { account, .. }
        | Effect::TwapUpdate { account, .. } => Some(account.as_str()),
        _ => None,
    }
}

impl EffectRouter {
    fn routes(&self) -> std::sync::MutexGuard<'_, Routes> {
        self.routes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new connection's queue, following no account yet.
    pub fn connect(self: &Arc<Self>) -> Route {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(QUEUE);
        self.routes().conns.insert(id, tx);
        Route {
            id,
            router: self.clone(),
            rx,
            following: BTreeSet::new(),
        }
    }

    /// Hands a batch to every connection following an account it touches, once each.
    pub fn send(&self, batch: &Arc<EffectBatch>) {
        let accounts: BTreeSet<&str> = batch.effects.iter().filter_map(effect_account).collect();
        if accounts.is_empty() {
            return;
        }
        let mut routes = self.routes();
        let ids: BTreeSet<u64> = accounts
            .iter()
            .filter_map(|a| routes.followers.get(*a))
            .flatten()
            .copied()
            .collect();
        for id in ids {
            let Some(tx) = routes.conns.get(&id) else {
                continue;
            };
            match tx.try_send(ConnEvent::Effects(batch.clone())) {
                Ok(()) => {
                    routes.lagging.remove(&id);
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    if routes.lagging.insert(id) {
                        tracing::warn!(
                            connection = id,
                            "websocket client lagged behind engine effects"
                        );
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
    }

    /// Asks every open connection to drop. Returns how many were asked.
    pub fn drop_all(&self) -> usize {
        self.routes()
            .conns
            .values()
            .filter(|tx| tx.try_send(ConnEvent::Drop).is_ok())
            .count()
    }
}

/// One connection's end: its queue and the accounts it follows. Leaves the router on drop.
pub struct Route {
    id: u64,
    router: Arc<EffectRouter>,
    /// What the router sends this connection.
    pub rx: mpsc::Receiver<ConnEvent>,
    following: BTreeSet<String>,
}

impl Route {
    /// Follows exactly these accounts from now on.
    pub fn follow(&mut self, accounts: BTreeSet<String>) {
        if accounts == self.following {
            return;
        }
        let mut routes = self.router.routes();
        for gone in self.following.difference(&accounts) {
            if let Some(ids) = routes.followers.get_mut(gone) {
                ids.retain(|&i| i != self.id);
                if ids.is_empty() {
                    routes.followers.remove(gone);
                }
            }
        }
        for new in accounts.difference(&self.following) {
            routes
                .followers
                .entry(new.clone())
                .or_default()
                .push(self.id);
        }
        drop(routes);
        self.following = accounts;
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        self.follow(BTreeSet::new());
        let mut routes = self.router.routes();
        routes.conns.remove(&self.id);
        routes.lagging.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(accounts: &[&str]) -> Arc<EffectBatch> {
        Arc::new(EffectBatch {
            time_ms: 1,
            effects: accounts
                .iter()
                .map(|a| Effect::Funding {
                    account: (*a).to_string(),
                    payment: sb_engine::FundingPayment {
                        time: 1,
                        coin: "BTC".to_string(),
                        usdc: Default::default(),
                        szi: Default::default(),
                        funding_rate: Default::default(),
                    },
                })
                .collect(),
        })
    }

    #[test]
    fn a_batch_reaches_only_the_followers_of_its_accounts_once_each() {
        let router = Arc::new(EffectRouter::default());
        let (mut a, mut b, mut c) = (router.connect(), router.connect(), router.connect());
        a.follow(["0xa".to_string()].into());
        b.follow(["0xa".to_string(), "0xb".to_string()].into());
        router.send(&batch(&["0xa", "0xb"]));
        router.send(&batch(&["0xc"]));
        assert!(matches!(a.rx.try_recv(), Ok(ConnEvent::Effects(_))));
        assert!(a.rx.try_recv().is_err());
        assert!(matches!(b.rx.try_recv(), Ok(ConnEvent::Effects(_))));
        assert!(b.rx.try_recv().is_err(), "once, though it follows both");
        assert!(c.rx.try_recv().is_err(), "follows nothing");

        b.follow(BTreeSet::new());
        router.send(&batch(&["0xb"]));
        assert!(b.rx.try_recv().is_err(), "unfollowed");
        drop(a);
        assert!(!router.routes().followers.contains_key("0xa"));
        assert_eq!(router.drop_all(), 2);
        assert!(matches!(c.rx.try_recv(), Ok(ConnEvent::Drop)));
    }
}
