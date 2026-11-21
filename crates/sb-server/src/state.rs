//! Shared server state: configuration, the engine runtime, market data and the registry of
//! things the engine does not model (nonces, agent names, builder approvals, referrers).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::config::ServerConfig;
use crate::market::Market;
use crate::runtime::Runtime;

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
    pub async fn note_user(&self, user: &str) {
        let first = self.registry().seen.insert(user.to_string());
        if !first || !self.cfg.fund_on_read {
            return;
        }
        let u = user.to_string();
        let known = self
            .rt
            .view(move |e| e.resolve_signer(&u).is_some())
            .await
            .unwrap_or(true);
        if known {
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
