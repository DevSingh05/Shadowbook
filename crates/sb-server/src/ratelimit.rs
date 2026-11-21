//! Mainnet's IP rate limit for REST (`trading-rules.md` 13.1): every request from one IP draws
//! on a shared budget of 1200 weight, modelled as a token bucket refilled at 20 per second. A
//! request the bucket cannot pay for gets `429` with the 4-byte JSON body `null` and no
//! `Retry-After`, exactly as mainnet answers.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Instant;

use serde_json::Value;

/// Bucket capacity: the documented 1200 weight per minute.
pub const CAPACITY: f64 = 1200.0;
/// Refill rate per second (1200 per minute).
pub const REFILL_PER_SEC: f64 = 20.0;

struct Bucket {
    tokens: f64,
    at: Instant,
}

/// Token buckets per client IP.
#[derive(Default)]
pub struct IpLimiter {
    buckets: Mutex<HashMap<IpAddr, Bucket>>,
}

impl IpLimiter {
    fn with_bucket<T>(&self, ip: IpAddr, now: Instant, f: impl FnOnce(&mut Bucket) -> T) -> T {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 10_000 {
            // Forget clients whose bucket has refilled completely.
            map.retain(|_, b| {
                b.tokens + now.duration_since(b.at).as_secs_f64() * REFILL_PER_SEC < CAPACITY
            });
        }
        let b = map.entry(ip).or_insert(Bucket {
            tokens: CAPACITY,
            at: now,
        });
        let refill = now.duration_since(b.at).as_secs_f64() * REFILL_PER_SEC;
        b.tokens = (b.tokens + refill).min(CAPACITY);
        b.at = now;
        f(b)
    }

    /// Takes `weight` from `ip`'s bucket at `now`; false (and nothing taken) when it cannot pay.
    pub fn take_at(&self, ip: IpAddr, weight: u64, now: Instant) -> bool {
        let w = weight as f64;
        self.with_bucket(ip, now, |b| {
            if b.tokens >= w {
                b.tokens -= w;
                true
            } else {
                false
            }
        })
    }

    /// [`IpLimiter::take_at`] now.
    pub fn take(&self, ip: IpAddr, weight: u64) -> bool {
        self.take_at(ip, weight, Instant::now())
    }

    /// Charges weight that is only known after answering (per-item surcharges). The bucket
    /// does not go below zero.
    pub fn charge(&self, ip: IpAddr, weight: u64) {
        if weight == 0 {
            return;
        }
        self.with_bucket(ip, Instant::now(), |b| {
            b.tokens = (b.tokens - weight as f64).max(0.0);
        });
    }
}

/// The weight of an `/info` request before its answer is known.
pub fn info_weight(body: &Value) -> u64 {
    match body.get("type").and_then(Value::as_str) {
        Some(
            "l2Book"
            | "allMids"
            | "clearinghouseState"
            | "orderStatus"
            | "spotClearinghouseState"
            | "exchangeStatus",
        ) => 2,
        Some("userRole") => 60,
        _ => 20,
    }
}

/// The per-item surcharge of an `/info` answer: one per 20 items for the listed types, one per
/// 60 candles for `candleSnapshot`.
pub fn info_surcharge(body: &Value, response: &[u8]) -> u64 {
    let per = match body.get("type").and_then(Value::as_str) {
        Some(
            "recentTrades"
            | "historicalOrders"
            | "userFills"
            | "userFillsByTime"
            | "fundingHistory"
            | "userFunding"
            | "nonUserFundingUpdates"
            | "twapHistory"
            | "userTwapSliceFills"
            | "userTwapSliceFillsByTime"
            | "delegatorHistory"
            | "delegatorRewards"
            | "validatorStats",
        ) => 20,
        Some("candleSnapshot") => 60,
        _ => return 0,
    };
    let items = serde_json::from_slice::<Value>(response)
        .ok()
        .and_then(|v| v.as_array().map(Vec::len))
        .unwrap_or(0) as u64;
    items / per
}

/// The weight of an `/exchange` request: `1 + floor(batch_length / 40)`.
pub fn exchange_weight(body: &Value) -> u64 {
    let action = body.get("action");
    let batch = ["orders", "cancels", "modifies"]
        .iter()
        .find_map(|k| action.and_then(|a| a.get(*k)).and_then(Value::as_array))
        .map_or(1, Vec::len) as u64;
    1 + batch / 40
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    #[test]
    fn bucket_refills_at_twenty_per_second() {
        let l = IpLimiter::default();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let t0 = Instant::now();
        for _ in 0..20 {
            assert!(l.take_at(ip, 60, t0));
        }
        assert!(!l.take_at(ip, 2, t0), "1200 spent");
        assert!(!l.take_at(ip, 60, t0 + Duration::from_secs(2)), "40 back");
        assert!(l.take_at(ip, 60, t0 + Duration::from_secs(3)), "60 back");
        let other: IpAddr = "10.0.0.2".parse().unwrap();
        assert!(l.take_at(other, 60, t0), "budgets are per IP");
    }

    #[test]
    fn weights_follow_the_documented_table() {
        assert_eq!(info_weight(&json!({"type": "l2Book", "coin": "BTC"})), 2);
        assert_eq!(info_weight(&json!({"type": "userRole"})), 60);
        assert_eq!(info_weight(&json!({"type": "meta"})), 20);
        let fills: Vec<u32> = (0..45).collect();
        let body = serde_json::to_vec(&fills).unwrap();
        assert_eq!(info_surcharge(&json!({"type": "userFills"}), &body), 2);
        assert_eq!(info_surcharge(&json!({"type": "candleSnapshot"}), &body), 0);
        assert_eq!(info_surcharge(&json!({"type": "meta"}), &body), 0);
        let orders: Vec<u32> = (0..79).collect();
        assert_eq!(
            exchange_weight(&json!({"action": {"type": "order", "orders": orders}})),
            2
        );
        assert_eq!(
            exchange_weight(&json!({"action": {"type": "updateLeverage"}})),
            1
        );
    }
}
