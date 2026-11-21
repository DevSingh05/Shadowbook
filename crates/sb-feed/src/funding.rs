//! Mirroring mainnet's hourly funding settlements.
//!
//! `fundingHistory` gives the rate mainnet applied but not the oracle price it multiplied by,
//! and no public endpoint does. The feed therefore pairs the rate with the oracle price from the
//! asset context it holds just after the top of the hour. That pairing is UNVERIFIED and lives
//! in this module so it is easy to change.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rust_decimal::Decimal;
use sb_types::info::FundingHistoryEntry;
use tokio::sync::mpsc;

use crate::cache::MarketCache;
use crate::config::FeedConfig;
use crate::rest::RestClient;

/// Milliseconds in one funding interval.
pub const HOUR_MS: u64 = 3_600_000;
/// A settlement row is accepted when its time is no earlier than this before the hour…
const EARLY_MS: u64 = 5_000;
/// …and no later than this after it (`time` is normally a few ms past the hour).
const LATE_MS: u64 = 300_000;

/// One settlement ready to be emitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    /// Coin.
    pub coin: String,
    /// Settlement time from `fundingHistory`, ms.
    pub time_ms: u64,
    /// Hourly rate mainnet applied.
    pub rate: Decimal,
    /// Oracle price captured from the asset context at the hour.
    pub oracle_px: Decimal,
}

/// Whether funding exists for the coin. Spot pairs (`@107`, `PURR/USDC`) have none.
pub fn has_funding(coin: &str) -> bool {
    !coin.starts_with('@') && !coin.contains('/') && !coin.starts_with('#')
}

/// The row of `rows` that settles the hour starting at `hour_ms`, if it is there yet.
pub fn pick_settlement(rows: &[FundingHistoryEntry], hour_ms: u64) -> Option<&FundingHistoryEntry> {
    rows.iter().rev().find(|r| {
        r.time.saturating_add(EARLY_MS) >= hour_ms && r.time < hour_ms.saturating_add(LATE_MS)
    })
}

/// Time until the next top of the hour, and that hour's timestamp.
pub fn next_hour(now_ms: u64) -> (Duration, u64) {
    let hour = (now_ms / HOUR_MS + 1) * HOUR_MS;
    (Duration::from_millis(hour - now_ms), hour)
}

/// Sleeps for `d`; returns false if the receiver went away meanwhile.
async fn pause(out: &mpsc::UnboundedSender<Settlement>, d: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(d) => true,
        _ = out.closed() => false,
    }
}

/// Runs until `out` is closed: after every hour, captures oracle prices for the subscribed
/// coins and polls `fundingHistory` for each until the settlement row appears.
pub(crate) async fn run(
    cfg: FeedConfig,
    rest: RestClient,
    cache: MarketCache,
    subscribed: Arc<Mutex<BTreeSet<String>>>,
    out: mpsc::UnboundedSender<Settlement>,
) {
    loop {
        let (wait, hour_ms) = next_hour(crate::live::now_ms());
        if !pause(&out, wait + cfg.funding_oracle_capture_delay).await {
            return;
        }
        let coins: Vec<String> = {
            let guard = subscribed.lock().unwrap_or_else(|e| e.into_inner());
            guard.iter().filter(|c| has_funding(c)).cloned().collect()
        };
        let oracles: HashMap<String, Decimal> = coins
            .iter()
            .filter_map(|c| cache.ctx(c).map(|ctx| (c.clone(), ctx.oracle_px.get())))
            .collect();
        if !pause(&out, cfg.funding_poll_delay).await {
            return;
        }
        let mut pending: Vec<String> = coins
            .into_iter()
            .filter(|c| oracles.contains_key(c))
            .collect();
        for _ in 0..cfg.funding_attempts {
            let mut missing = Vec::new();
            for coin in pending {
                if out.is_closed() {
                    return;
                }
                let row = match rest
                    .funding_history(&coin, hour_ms.saturating_sub(EARLY_MS), None)
                    .await
                {
                    Ok(rows) => pick_settlement(&rows, hour_ms).cloned(),
                    Err(e) => {
                        tracing::warn!(coin = %coin, error = %e, "fundingHistory failed");
                        None
                    }
                };
                match (row, oracles.get(&coin)) {
                    (Some(row), Some(oracle)) => {
                        let s = Settlement {
                            coin: coin.clone(),
                            time_ms: row.time,
                            rate: row.funding_rate.get(),
                            oracle_px: *oracle,
                        };
                        if out.send(s).is_err() {
                            return;
                        }
                    }
                    _ => missing.push(coin),
                }
                if !pause(&out, cfg.funding_request_spacing).await {
                    return;
                }
            }
            pending = missing;
            if pending.is_empty() {
                break;
            }
            if !pause(&out, cfg.funding_poll_delay).await {
                return;
            }
        }
        if !pending.is_empty() {
            tracing::warn!(hour_ms, coins = ?pending, "no funding settlement found");
        }
    }
}
