//! Shared server state: configuration, the engine runtime, market data and the registry of
//! things the engine does not model (nonces, agent names, builder approvals, referrers).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::config::ServerConfig;
use crate::market::Market;
use crate::runtime::Runtime;

/// Account named on engine commands that belong to no account (the open-interest cap list).
pub const OI_CAP_ACCOUNT: &str = "0x0000000000000000000000000000000000000000";
/// How often mainnet's `perpsAtOpenInterestCap` is mirrored (trading-rules 4.3).
pub const OI_CAP_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

/// Nonces kept per signer (`exchange.md` section 8).
pub const NONCES_KEPT: usize = 100;
/// Default lifetime of an agent approved without `valid_until`: the documented maximum.
pub const AGENT_DEFAULT_LIFETIME_MS: u64 = 180 * 24 * 3600 * 1000;

/// What is recorded about an agent wallet beyond the engine's agent -> master mapping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// The account the agent signs for.
    pub master: String,
    /// The agent's name; empty for the unnamed agent.
    pub name: String,
    /// Expiry in wall-clock milliseconds.
    pub valid_until: u64,
}

/// Server-side records that are part of the snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Registry {
    /// The highest nonces seen per signer.
    pub nonces: BTreeMap<String, BTreeSet<u64>>,
    /// Addresses that appeared as the subject of a user-scoped `/info` request.
    pub seen: BTreeSet<String>,
    /// Agent wallets by agent address.
    pub agents: BTreeMap<String, AgentInfo>,
    /// Approved builder fees in tenths of a basis point, keyed `user|builder`.
    pub builder_fees: BTreeMap<String, u64>,
    /// Referral code set per user.
    pub referrers: BTreeMap<String, String>,
    /// `setDisplayName` per user, shown on the leaderboard.
    pub display_names: BTreeMap<String, String>,
    /// Referral codes made with `registerReferrer`: code to its owner.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub referral_codes: BTreeMap<String, String>,
    /// Agents that were deregistered (replaced or removed). A signature from one is refused
    /// instead of opening a fresh account for it.
    pub retired_agents: BTreeSet<String>,
    /// Unknown L1 signers that have only sent actions which need no account (`setReferrer`,
    /// `noop`), oldest first: both recovered candidates and what they asked for. Nothing is funded
    /// until a read or a later action shows which candidate is real (ARCHITECTURE, Signer
    /// resolution).
    pub pending: Vec<PendingSigner>,
    /// Accounts opened for an unknown L1 signer on the configured default source, mapped to the
    /// other candidate. A read naming that other candidate, or a later action recovering to it,
    /// moves the account there.
    pub provisional: BTreeMap<String, String>,
    /// Multi-sig users (`convertToMultiSigUser`) by address.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub multi_sig: BTreeMap<String, MultiSigConfig>,
}

/// A multi-sig user's signers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiSigConfig {
    /// Authorized users, lower case and sorted.
    pub authorized_users: Vec<String>,
    /// Signatures needed.
    pub threshold: u32,
}

/// Most [`PendingSigner`] entries kept.
pub const PENDING_KEPT: usize = 1000;

/// An unknown L1 signer that has not yet needed an account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PendingSigner {
    /// The two recovered candidates (mainnet, testnet).
    pub candidates: Vec<String>,
    /// The referral code a `setReferrer` asked for.
    pub referrer: Option<String>,
}

/// How a pending signer or provisional account was settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Binding {
    /// Nothing matched.
    None,
    /// A pending signer was bound to this address; its recorded effects were applied.
    Pending,
    /// The provisional account `from` must move to the address.
    Move {
        /// The account opened on the wrong candidate.
        from: String,
    },
}

impl Registry {
    /// Checks and records a nonce for `signer` at wall-clock time `now_ms`. The rules are those
    /// of `exchange.md` section 8; the error strings are Shadowbook's own (mainnet's are
    /// unverified).
    pub fn use_nonce(&mut self, signer: &str, nonce: u64, now_ms: u64) -> Result<(), String> {
        const DAY: u64 = 24 * 3600 * 1000;
        if nonce <= now_ms.saturating_sub(2 * DAY) || nonce >= now_ms.saturating_add(DAY) {
            return Err(format!(
                "Invalid nonce: {nonce} is outside the window (T - 2 days, T + 1 day) around the current time {now_ms}"
            ));
        }
        let set = self.nonces.entry(signer.to_string()).or_default();
        if set.contains(&nonce) {
            return Err(format!("Invalid nonce: {nonce} was already used"));
        }
        if set.len() >= NONCES_KEPT && set.first().is_some_and(|min| nonce < *min) {
            return Err(format!(
                "Invalid nonce: {nonce} is lower than the {NONCES_KEPT} highest nonces already used"
            ));
        }
        set.insert(nonce);
        while set.len() > NONCES_KEPT {
            set.pop_first();
        }
        Ok(())
    }

    /// Approves `agent` for `info.master`. Like Hyperliquid (`exchange.md` 7.3) approving an
    /// unnamed agent deregisters the master's existing unnamed one, and a named agent replaces
    /// the master's agent of the same name. Returns the agents that were deregistered.
    pub fn approve_agent(&mut self, agent: &str, info: AgentInfo) -> Vec<String> {
        let replaced: Vec<String> = self
            .agents
            .iter()
            .filter(|(a, i)| a.as_str() != agent && i.master == info.master && i.name == info.name)
            .map(|(a, _)| a.clone())
            .collect();
        for a in &replaced {
            self.agents.remove(a);
            self.retired_agents.insert(a.clone());
        }
        self.retired_agents.remove(agent);
        self.agents.insert(agent.to_string(), info);
        replaced
    }

    /// Deregisters `agent`. Returns false when it was not registered.
    pub fn remove_agent(&mut self, agent: &str) -> bool {
        if self.agents.remove(agent).is_some() {
            self.retired_agents.insert(agent.to_string());
            true
        } else {
            false
        }
    }

    /// The master `agent` signs for at wall-clock time `now_ms`: `Ok(Some)` for a live agent,
    /// `Err(())` for an agent that expired or was deregistered, `Ok(None)` when the address was
    /// never an agent.
    #[allow(clippy::result_unit_err)]
    pub fn agent_master(&self, agent: &str, now_ms: u64) -> Result<Option<&str>, ()> {
        match self.agents.get(agent) {
            Some(i) if i.valid_until >= now_ms => Ok(Some(i.master.as_str())),
            Some(_) => Err(()),
            None if self.retired_agents.contains(agent) => Err(()),
            None => Ok(None),
        }
    }

    /// Records an unknown signer whose action needed no account.
    pub fn add_pending(&mut self, candidates: &[String], referrer: Option<String>) {
        if let Some(p) = self.pending.iter_mut().find(|p| p.candidates == candidates) {
            if referrer.is_some() {
                p.referrer = referrer;
            }
            return;
        }
        self.pending.push(PendingSigner {
            candidates: candidates.to_vec(),
            referrer,
        });
        if self.pending.len() > PENDING_KEPT {
            self.pending.remove(0);
        }
    }

    /// Settles what is known about `address`, the real signer as shown by a read naming it or
    /// by an action that recovered to it. Every pending signer naming it is bound to it (its
    /// referral code applied, the entry dropped), and a provisional account whose other
    /// candidate is `address` is reported for moving. A read of a provisional account itself
    /// confirms it.
    pub fn bind(&mut self, address: &str) -> Binding {
        self.provisional.remove(address);
        let mut bound = false;
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].candidates.iter().any(|c| c == address) {
                let p = self.pending.remove(i);
                if let Some(code) = p.referrer {
                    self.referrers.entry(address.to_string()).or_insert(code);
                }
                bound = true;
            } else {
                i += 1;
            }
        }
        let from = self
            .provisional
            .iter()
            .find(|(_, alt)| alt.as_str() == address)
            .map(|(from, _)| from.clone());
        match from {
            Some(from) => {
                self.provisional.remove(&from);
                Binding::Move { from }
            }
            None if bound => Binding::Pending,
            None => Binding::None,
        }
    }

    /// True when `address` is a candidate of a pending signer or the other candidate of a
    /// provisional account.
    pub fn is_unbound_candidate(&self, address: &str) -> bool {
        self.pending
            .iter()
            .any(|p| p.candidates.iter().any(|c| c == address))
            || self.provisional.values().any(|alt| alt == address)
    }

    /// The approved builder fee of `user` for `builder`, in tenths of a basis point.
    pub fn builder_fee(&self, user: &str, builder: &str) -> u64 {
        self.builder_fees
            .get(&format!("{user}|{builder}"))
            .copied()
            .unwrap_or(0)
    }
}

/// Everything a request handler needs.
pub struct AppState {
    /// The configuration the server was started with.
    pub cfg: ServerConfig,
    /// The engine task.
    pub rt: Runtime,
    /// Market data.
    pub market: Market,
    /// Server-side records.
    pub registry: Mutex<Registry>,
    /// When the server started.
    pub started: Instant,
    /// The REST IP rate limit.
    pub limiter: crate::ratelimit::IpLimiter,
    /// Fault injection (off unless configured).
    pub chaos: crate::chaos::Chaos,
    /// Held while an action from a signer with no account yet is resolved and its account is
    /// opened, so that concurrent first actions of one wallet (a bot firing its startup orders
    /// in parallel) agree on one account instead of each opening one on a different candidate.
    pub(crate) signup: SignupLocks,
    /// Held while a `createSubAccount` picks its address and opens it, so two concurrent
    /// creations of one master do not derive the same index.
    pub(crate) sub_account_create: tokio::sync::Mutex<()>,
}

/// Only overlapping candidate sets must wait for each other. Keep weak references
/// so canceled requests release their locks too. Prune stale entries in batches.
#[derive(Default)]
pub(crate) struct SignupLocks(Mutex<BTreeMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>);

impl SignupLocks {
    pub async fn lock<'a>(
        &self,
        candidates: impl IntoIterator<Item = &'a str>,
    ) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
        // Lock both possible signing sources in canonical order to avoid AB/BA deadlocks.
        let keys: BTreeSet<_> = candidates.into_iter().collect();
        let locks = {
            let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if map.len() >= 1024 {
                map.retain(|_, lock| lock.strong_count() > 0);
            }
            keys.into_iter()
                .map(|key| {
                    let slot = map.entry(key.to_owned()).or_default();
                    slot.upgrade().unwrap_or_else(|| {
                        let lock = Arc::new(tokio::sync::Mutex::new(()));
                        *slot = Arc::downgrade(&lock);
                        lock
                    })
                })
                .collect::<Vec<_>>()
        };
        let mut guards = Vec::with_capacity(locks.len());
        for lock in locks {
            guards.push(lock.lock_owned().await);
        }
        guards
    }
}

/// The state as handlers hold it.
pub type Shared = Arc<AppState>;

impl AppState {
    /// Locks the registry (a poisoned lock is recovered: the data is plain values).
    pub fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wall-clock milliseconds since the Unix epoch.
    pub fn wall_ms(&self) -> u64 {
        sb_feed::live::now_ms()
    }

    /// Records that a user-scoped `/info` request or user websocket subscription named `user`,
    /// and with `fund_on_read` gives a paper account to an address the first time it is named
    /// (issue #34). The account is made by an explicit `CreateAccount` command, which the engine
    /// applies at its own exchange time like any other submission, so a replay of the command
    /// log reproduces it. A registered agent is never funded: it signs for its master. Only the
    /// first sighting creates an account; an address that was seen while `fund_on_read` was off
    /// stays unfunded until it signs or is funded through the admin API.
    ///
    /// A read also settles signer resolution (issue #37): a pending signer naming `user` is bound
    /// to it, and a provisional account opened on the other candidate is moved to `user`.
    pub async fn note_user(&self, user: &str) {
        {
            // Nothing to settle or fund: skip the lock (the common case, every later read).
            let reg = self.registry();
            if reg.seen.contains(user)
                && !reg.provisional.contains_key(user)
                && !reg.is_unbound_candidate(user)
            {
                return;
            }
        }
        // Funding and moving race the account opening of a concurrent first action otherwise.
        let _signup = self.signup.lock([user]).await;
        let binding = self.registry().bind(user);
        if let Binding::Move { from } = binding {
            self.move_account(&from, user).await;
        }
        let first = self.registry().seen.insert(user.to_string());
        if !first {
            return;
        }
        let u = user.to_string();
        let resolved = self
            .rt
            .view(move |e| e.resolve_signer(&u).map(str::to_string))
            .await
            .unwrap_or(Some(String::new()));
        if let Some(master) = resolved.as_deref().filter(|m| !m.is_empty() && *m != user) {
            // A common bot mistake: reading the API wallet's own state. On Hyperliquid, as here,
            // an agent holds nothing; balances, positions and orders live on the master.
            tracing::warn!(
                agent = %user,
                %master,
                "a read named an agent (API wallet) address; it holds nothing, its master's \
                 account has the balances, positions and orders"
            );
        }
        if resolved.is_some() || !self.cfg.fund_on_read {
            return;
        }
        match self
            .rt
            .execute(user, sb_engine::Command::CreateAccount { balance: None })
            .await
        {
            Ok(sb_engine::CommandOutcome::Default) => {
                tracing::info!(account = %user, "funded paper account on first read");
            }
            Ok(other) => tracing::warn!(account = %user, ?other, "funding on read failed"),
            Err(e) => tracing::warn!(account = %user, error = %e, "funding on read failed"),
        }
    }

    /// Moves the paper account `from` (positions, orders, fills, agents, nonces, referral code
    /// and builder approvals) to the address `to`. Used when an account was opened on the wrong
    /// candidate of an unknown signer. Refused (false) when `to` already has an account.
    pub async fn move_account(&self, from: &str, to: &str) -> bool {
        let moved = self
            .rt
            .apply(sb_recorder::Input::MoveAccount {
                from: from.to_string(),
                to: to.to_string(),
            })
            .await
            .unwrap_or(false);
        if !moved {
            return false;
        }
        let mut reg = self.registry();
        if let Some(n) = reg.nonces.remove(from) {
            let set = reg.nonces.entry(to.to_string()).or_default();
            set.extend(n);
            while set.len() > NONCES_KEPT {
                set.pop_first();
            }
        }
        if let Some(code) = reg.referrers.remove(from) {
            reg.referrers.entry(to.to_string()).or_insert(code);
        }
        let prefix = format!("{from}|");
        let fees: Vec<(String, u64)> = reg
            .builder_fees
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (k, v) in fees {
            reg.builder_fees.remove(&k);
            reg.builder_fees
                .insert(format!("{to}|{}", &k[prefix.len()..]), v);
        }
        for info in reg.agents.values_mut() {
            if info.master == from {
                info.master = to.to_string();
            }
        }
        tracing::info!(%from, %to, "moved provisional paper account to the real signer");
        true
    }

    /// How long a request may wait for market data or the engine.
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.cfg.request_timeout_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_795_215_000_000;
    const DAY: u64 = 24 * 3600 * 1000;

    #[test]
    fn nonce_must_be_new_and_inside_the_window() {
        let mut r = Registry::default();
        assert!(r.use_nonce("a", NOW, NOW).is_ok());
        assert!(r.use_nonce("a", NOW, NOW).is_err(), "reuse");
        assert!(r.use_nonce("b", NOW, NOW).is_ok(), "nonces are per signer");
        assert!(r.use_nonce("a", NOW - 2 * DAY, NOW).is_err(), "too old");
        assert!(r.use_nonce("a", NOW - 2 * DAY + 1, NOW).is_ok());
        assert!(r.use_nonce("a", NOW + DAY, NOW).is_err(), "too far ahead");
        assert!(r.use_nonce("a", NOW + DAY - 1, NOW).is_ok());
    }

    #[test]
    fn only_the_highest_hundred_nonces_are_kept() {
        let mut r = Registry::default();
        for n in 0..150u64 {
            assert!(r.use_nonce("a", NOW + n, NOW).is_ok());
        }
        assert_eq!(r.nonces["a"].len(), NONCES_KEPT);
        // Below the smallest kept nonce: rejected even though it was never used.
        assert!(r.use_nonce("a", NOW - 5, NOW).is_err());
        // Not increasing is fine as long as it is above the minimum and unused.
        assert!(r.use_nonce("a", NOW + 1000, NOW).is_ok());
        assert!(r.use_nonce("a", NOW + 999, NOW).is_ok());
    }

    #[test]
    fn builder_fee_defaults_to_zero() {
        let mut r = Registry::default();
        assert_eq!(r.builder_fee("u", "b"), 0);
        r.builder_fees.insert("u|b".into(), 10);
        assert_eq!(r.builder_fee("u", "b"), 10);
    }
}
