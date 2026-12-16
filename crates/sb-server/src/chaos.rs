//! Fault injection: the transport failures a bot meets on mainnet, on demand.
//!
//! Real clients break on dropped websockets (SDK managers that die silently or lose their
//! subscriptions) and on transient `429`/`5xx` answers (connectors that mark a live order lost and
//! place it again). Testnet cannot produce these at will; Shadowbook can:
//!
//! - `http_error_rate`: that share of `/info` and `/exchange` requests is answered with `429`
//!   (mainnet's rate-limit body `null`) or `502`, alternately, without being processed.
//! - `lost_reply_rate`: that share of `/exchange` requests is processed (the order is placed, the
//!   cancel happens) but answered with `502`, the case where a bot cannot tell whether its action
//!   went through.
//! - `ws_drop_secs`: every websocket connection is dropped, without a close frame, after a
//!   random 0.5x to 1.5x of this many seconds. `POST /shadowbook/chaos/drop-websockets` drops all
//!   of them at once.
//! - `ws_error_frame_rate`: before answering that share of websocket `post` requests, the
//!   connection sends an unsolicited `{"channel":"error","data":"Error parsing JSON into valid
//!   websocket request: …"}` frame, mainnet's answer to a malformed request. An error frame
//!   carries no request id; a client that fails every pending request on one (ccxt issue 31549)
//!   reports an order as rejected although it was placed.
//!
//! Faults are transport-level: the engine never sees them, so recordings and replays are
//! unaffected. Everything is off by default.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// What to inject. Rates are probabilities from 0 to 1.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ChaosSettings {
    /// Share of `/info` and `/exchange` requests refused with `429` or `502` unprocessed.
    #[serde(alias = "http_error_rate")]
    pub http_error_rate: f64,
    /// Share of `/exchange` requests processed but answered with `502`.
    #[serde(alias = "lost_reply_rate")]
    pub lost_reply_rate: f64,
    /// Mean lifetime of a websocket connection before it is dropped, in seconds.
    #[serde(alias = "ws_drop_secs")]
    pub ws_drop_secs: Option<f64>,
    /// Share of websocket `post` requests preceded by a stray `error` frame.
    #[serde(alias = "ws_error_frame_rate")]
    pub ws_error_frame_rate: f64,
}

impl ChaosSettings {
    /// Rates clamped to 0..=1 and a positive drop interval, or the reason they cannot be.
    pub fn validated(mut self) -> Result<Self, String> {
        for (name, r) in [
            ("httpErrorRate", self.http_error_rate),
            ("lostReplyRate", self.lost_reply_rate),
            ("wsErrorFrameRate", self.ws_error_frame_rate),
        ] {
            if !(0.0..=1.0).contains(&r) {
                return Err(format!("{name} must be between 0 and 1, got {r}"));
            }
        }
        if let Some(s) = self.ws_drop_secs {
            if !(s.is_finite() && s > 0.0) {
                return Err(format!("wsDropSecs must be positive, got {s}"));
            }
        } else {
            self.ws_drop_secs = None;
        }
        Ok(self)
    }

    /// True when nothing is injected.
    pub fn is_off(&self) -> bool {
        self.http_error_rate == 0.0
            && self.lost_reply_rate == 0.0
            && self.ws_drop_secs.is_none()
            && self.ws_error_frame_rate == 0.0
    }
}

/// How many faults were injected since the server started.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChaosCounts {
    /// Requests refused with `429` or `502`.
    pub http_errors: u64,
    /// `/exchange` requests processed but answered with `502`.
    pub lost_replies: u64,
    /// Websocket connections dropped.
    pub ws_drops: u64,
    /// Stray websocket `error` frames sent.
    pub ws_error_frames: u64,
}

/// The injected error for a refused request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `429` with mainnet's body `null`.
    RateLimited,
    /// `502`, as a proxy in front of the API answers when it cannot reach it.
    BadGateway,
}

/// Fault injection state shared by the HTTP and websocket handlers.
pub struct Chaos {
    settings: Mutex<ChaosSettings>,
    rng: Mutex<u64>,
    http_errors: AtomicU64,
    lost_replies: AtomicU64,
    ws_drops: AtomicU64,
    ws_error_frames: AtomicU64,
    drop_all: broadcast::Sender<()>,
}

impl Chaos {
    /// Starts with `settings` (already validated).
    pub fn new(settings: ChaosSettings) -> Self {
        let (drop_all, _) = broadcast::channel(4);
        Self {
            settings: Mutex::new(settings),
            rng: Mutex::new(0x9E37_79B9_7F4A_7C15 ^ sb_feed::live::now_ms()),
            http_errors: AtomicU64::new(0),
            lost_replies: AtomicU64::new(0),
            ws_drops: AtomicU64::new(0),
            ws_error_frames: AtomicU64::new(0),
            drop_all,
        }
    }

    /// The settings in effect.
    pub fn settings(&self) -> ChaosSettings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Replaces the settings. New drop intervals apply to connections opened from now on.
    pub fn set(&self, settings: ChaosSettings) {
        if !settings.is_off() {
            tracing::warn!(?settings, "fault injection on");
        }
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = settings;
    }

    /// Counters since start.
    pub fn counts(&self) -> ChaosCounts {
        ChaosCounts {
            http_errors: self.http_errors.load(Ordering::Relaxed),
            lost_replies: self.lost_replies.load(Ordering::Relaxed),
            ws_drops: self.ws_drops.load(Ordering::Relaxed),
            ws_error_frames: self.ws_error_frames.load(Ordering::Relaxed),
        }
    }

    /// A uniform number in `[0, 1)` (xorshift64*).
    fn uniform(&self) -> f64 {
        let mut s = self.rng.lock().unwrap_or_else(|e| e.into_inner());
        *s ^= *s >> 12;
        *s ^= *s << 25;
        *s ^= *s >> 27;
        let x = s.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (x >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Whether to refuse this request, and how.
    pub fn refuse(&self) -> Option<Refusal> {
        let rate = self.settings().http_error_rate;
        if rate <= 0.0 || self.uniform() >= rate {
            return None;
        }
        let n = self.http_errors.fetch_add(1, Ordering::Relaxed);
        let r = if n.is_multiple_of(2) {
            Refusal::RateLimited
        } else {
            Refusal::BadGateway
        };
        tracing::info!(?r, "fault injection: request refused");
        Some(r)
    }

    /// Whether to replace the reply of a processed `/exchange` request with `502`.
    pub fn lose_reply(&self) -> bool {
        let rate = self.settings().lost_reply_rate;
        if rate <= 0.0 || self.uniform() >= rate {
            return false;
        }
        self.lost_replies.fetch_add(1, Ordering::Relaxed);
        tracing::info!("fault injection: exchange reply lost after processing");
        true
    }

    /// Whether to send a stray `error` frame ahead of this websocket `post`'s answer.
    pub fn stray_error_frame(&self) -> bool {
        let rate = self.settings().ws_error_frame_rate;
        if rate <= 0.0 || self.uniform() >= rate {
            return false;
        }
        self.ws_error_frames.fetch_add(1, Ordering::Relaxed);
        tracing::info!("fault injection: stray websocket error frame");
        true
    }

    /// How long a websocket connection opened now lives, if it is to be dropped.
    pub fn ws_lifetime(&self) -> Option<std::time::Duration> {
        let mean = self.settings().ws_drop_secs?;
        Some(std::time::Duration::from_secs_f64(
            mean * (0.5 + self.uniform()),
        ))
    }

    /// Notified when every websocket is to be dropped now.
    pub fn drops(&self) -> broadcast::Receiver<()> {
        self.drop_all.subscribe()
    }

    /// Drops every open websocket. Returns how many connections were listening.
    pub fn drop_websockets(&self) -> usize {
        self.drop_all.send(()).unwrap_or(0)
    }

    /// Counts one dropped connection.
    pub fn note_ws_drop(&self) {
        self.ws_drops.fetch_add(1, Ordering::Relaxed);
        tracing::info!("fault injection: websocket dropped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_are_honoured_and_validated() {
        let c = Chaos::new(ChaosSettings::default());
        assert!((0..1000).all(|_| c.refuse().is_none() && !c.lose_reply()));
        assert!(c.ws_lifetime().is_none());
        c.set(ChaosSettings {
            http_error_rate: 1.0,
            lost_reply_rate: 1.0,
            ws_drop_secs: Some(10.0),
            ws_error_frame_rate: 1.0,
        });
        assert_eq!(c.refuse(), Some(Refusal::RateLimited));
        assert_eq!(c.refuse(), Some(Refusal::BadGateway));
        assert!(c.lose_reply());
        assert!(c.stray_error_frame());
        let life = c.ws_lifetime().unwrap().as_secs_f64();
        assert!((5.0..15.0).contains(&life), "{life}");
        assert_eq!(
            c.counts(),
            ChaosCounts {
                http_errors: 2,
                lost_replies: 1,
                ws_drops: 0,
                ws_error_frames: 1,
            }
        );
        c.set(ChaosSettings {
            http_error_rate: 0.25,
            ..ChaosSettings::default()
        });
        let hits = (0..4000).filter(|_| c.refuse().is_some()).count();
        assert!((800..1200).contains(&hits), "{hits}");
        assert!(
            ChaosSettings {
                http_error_rate: 1.5,
                ..Default::default()
            }
            .validated()
            .is_err()
        );
        assert!(
            ChaosSettings {
                ws_drop_secs: Some(0.0),
                ..Default::default()
            }
            .validated()
            .is_err()
        );
    }
}
