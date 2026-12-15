//! `sb-calibrate`: measures how well Shadowbook's queue estimator
//! (`docs/spec/market-data-measurements.md` section 8) predicts real makers' fills.
//!
//! - `record` reads Hyperliquid's public websocket only: book, bbo and trades for one coin, plus
//!   the public `orderUpdates` and `userFills` of a few maker wallets found in `trades.users`.
//!   Nothing is signed and nothing is sent on anyone's behalf.
//! - `evaluate` replays a recording, runs the estimator on every maker order as if it were a paper
//!   order placed at the same time and price, and compares with what really happened.

mod evaluate;
mod l4;
mod metrics;
mod record;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "sb-calibrate",
    about = "Calibrate the queue model against real makers"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Record market data and maker wallets' orders and fills to a JSONL file.
    Record {
        /// Coin to record, e.g. BTC.
        #[arg(long)]
        coin: String,
        /// Output JSONL file.
        #[arg(long)]
        out: PathBuf,
        /// Total recording time in seconds.
        #[arg(long, default_value_t = 1800)]
        duration_secs: u64,
        /// Seconds of trades used to pick maker wallets before subscribing to them.
        #[arg(long, default_value_t = 60)]
        warmup_secs: u64,
        /// Maker wallets to follow. Hyperliquid allows 10 unique users across user
        /// subscriptions per IP, shared by every recorder running on the machine.
        #[arg(long, default_value_t = 5)]
        max_users: usize,
        /// Skip this many of the busiest makers before picking. The busiest BTC makers pay
        /// Hyperliquid's priority fee and jump the queue (docs/accuracy.md), so a fee-less
        /// target needs wallets further down the ranking.
        #[arg(long, default_value_t = 0)]
        skip_top: usize,
        /// Websocket URL (public, read-only).
        #[arg(long, default_value = "wss://api.hyperliquid.xyz/ws")]
        ws_url: String,
    },
    /// Replay one or more recordings and score the estimator over a cancel_share sweep.
    Evaluate {
        /// Recording files (one coin each).
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Seconds after a real fill a late paper fill still counts for time-to-fill error.
        #[arg(long, default_value_t = 60)]
        late_secs: u64,
        /// Write the full results as JSON here.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Score the estimator and the counted (order-level) queue side by side on `l4Book`
    /// captures, e.g. made by tools/l4/convert_open_book.py.
    EvaluateL4 {
        /// Capture files (`.jsonl` or `.jsonl.gz`, one coin each).
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Seconds after a real fill a late paper fill still counts for time-to-fill error.
        #[arg(long, default_value_t = 60)]
        late_secs: u64,
        /// Leave out orders that lived less than this, ms (mostly quotes cancelled at once).
        #[arg(long, default_value_t = 1000)]
        min_life_ms: u64,
        /// Score at most this many orders, spread evenly over the capture (0 = all).
        #[arg(long, default_value_t = 20000)]
        max_orders: usize,
        /// Also run the estimator over the whole cancel_share x churn_share grid.
        #[arg(long)]
        sweep: bool,
        /// Write the results as JSON here.
        #[arg(long)]
        json: Option<PathBuf>,
    },
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().cmd {
        Cmd::Record {
            coin,
            out,
            duration_secs,
            warmup_secs,
            max_users,
            skip_top,
            ws_url,
        } => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(record::run(record::RecordConfig {
                coin,
                out,
                duration_secs,
                warmup_secs,
                max_users: max_users.min(10),
                skip_top,
                ws_url,
            }))
        }
        Cmd::Evaluate {
            files,
            late_secs,
            json,
        } => evaluate::run(&files, late_secs * 1000, json.as_deref()),
        Cmd::EvaluateL4 {
            files,
            late_secs,
            min_life_ms,
            max_orders,
            sweep,
            json,
        } => l4::run(
            &files,
            late_secs * 1000,
            min_life_ms,
            max_orders,
            sweep,
            json.as_deref(),
        ),
    }
}
