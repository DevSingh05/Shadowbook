//! Subscribes to the given coins on mainnet and prints one line per event.
//!
//! ```text
//! cargo run -p shadowbook-feed --example tail -- BTC ENA            # until Ctrl-C
//! cargo run -p shadowbook-feed --example tail -- --secs 30 BTC ENA  # stop after 30 s and print totals
//! ```
//! `SB_HTTP_URL` and `SB_WS_URL` override the upstream URLs.

use std::collections::BTreeMap;
use std::time::Duration;

use sb_core::MarketEvent;
use sb_feed::{Feed, FeedConfig};

fn line(e: &MarketEvent) -> String {
    match e {
        MarketEvent::Meta { time_ms, assets } => {
            format!("{time_ms} META    {} assets", assets.len())
        }
        MarketEvent::OutcomeSettled {
            time_ms,
            outcome,
            settle_fraction,
        } => format!("{time_ms} SETTLED outcome {outcome} at {settle_fraction}"),
        MarketEvent::Book {
            coin,
            time_ms,
            bids,
            asks,
        } => {
            let top = |v: &[sb_core::Level]| {
                v.first()
                    .map(|l| format!("{}x{}", l.px, l.sz))
                    .unwrap_or_else(|| "-".into())
            };
            format!(
                "{time_ms} BOOK    {coin} {} | {} ({}x{} levels)",
                top(bids),
                top(asks),
                bids.len(),
                asks.len()
            )
        }
        MarketEvent::Bbo {
            coin,
            time_ms,
            bid,
            ask,
        } => {
            let side = |l: &Option<sb_core::Level>| {
                l.as_ref()
                    .map(|l| format!("{}x{}", l.px, l.sz))
                    .unwrap_or_else(|| "-".into())
            };
            format!("{time_ms} BBO     {coin} {} | {}", side(bid), side(ask))
        }
        MarketEvent::Trade {
            coin,
            time_ms,
            px,
            sz,
            aggressor,
            tid,
            ..
        } => {
            format!(
                "{time_ms} TRADE   {coin} {} {sz} @ {px} tid {tid}",
                if aggressor.is_buy() { "buy " } else { "sell" }
            )
        }
        MarketEvent::AssetCtx {
            coin,
            time_ms,
            mark_px,
            oracle_px,
            mid_px,
            funding,
            open_interest,
        } => format!(
            "{time_ms} CTX     {coin} mark {mark_px} oracle {oracle_px} mid {} funding {funding} oi {open_interest}",
            mid_px.map(|m| m.to_string()).unwrap_or_else(|| "-".into())
        ),
        MarketEvent::FundingSettlement {
            coin,
            time_ms,
            rate,
            oracle_px,
        } => {
            format!("{time_ms} FUNDING {coin} rate {rate} oracle {oracle_px}")
        }
        MarketEvent::Gap {
            coin,
            time_ms,
            reason,
        } => {
            format!(
                "{time_ms} GAP     {} {reason}",
                coin.as_deref().unwrap_or("*")
            )
        }
        MarketEvent::Clock { time_ms } => format!("{time_ms} CLOCK"),
        MarketEvent::OrderBook {
            coin,
            time_ms,
            bids,
            asks,
        } => format!(
            "{time_ms} ORDERS  {coin} {} bids, {} asks",
            bids.len(),
            asks.len()
        ),
        MarketEvent::OrderDiffs {
            coin,
            time_ms,
            diffs,
        } => format!("{time_ms} DIFFS   {coin} {} order changes", diffs.len()),
    }
}

fn kind(e: &MarketEvent) -> &'static str {
    match e {
        MarketEvent::Meta { .. } => "meta",
        MarketEvent::Book { .. } => "book",
        MarketEvent::Bbo { .. } => "bbo",
        MarketEvent::Trade { .. } => "trade",
        MarketEvent::AssetCtx { .. } => "ctx",
        MarketEvent::FundingSettlement { .. } => "funding",
        MarketEvent::Gap { .. } => "gap",
        MarketEvent::Clock { .. } => "clock",
        MarketEvent::OrderBook { .. } => "orders",
        MarketEvent::OrderDiffs { .. } => "diffs",
        MarketEvent::OutcomeSettled { .. } => "settled",
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut secs: Option<u64> = None;
    let mut coins = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--secs" {
            secs = args.next().and_then(|s| s.parse().ok());
        } else {
            coins.push(arg);
        }
    }
    if coins.is_empty() {
        eprintln!("usage: tail [--secs N] COIN [COIN ...]");
        return Ok(());
    }
    let mut cfg = FeedConfig::default();
    if let Ok(url) = std::env::var("SB_HTTP_URL") {
        cfg.http_url = url;
    }
    if let Ok(url) = std::env::var("SB_WS_URL") {
        cfg.ws_url = url;
    }
    let (feed, mut events) = Feed::spawn(cfg)?;
    for coin in &coins {
        let (feed, coin) = (feed.clone(), coin.clone());
        tokio::spawn(async move {
            match feed.subscribe(&coin).await {
                Ok(()) => eprintln!("# {coin}: live"),
                Err(e) => eprintln!("# {coin}: {e}"),
            }
        });
    }
    let deadline = async {
        match secs {
            Some(s) => tokio::time::sleep(Duration::from_secs(s)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    let mut counts: BTreeMap<(String, &'static str), u64> = BTreeMap::new();
    let mut last: BTreeMap<String, u64> = BTreeMap::new();
    let mut out_of_order = 0u64;
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            event = events.recv() => {
                let Some(event) = event else { break };
                println!("{}", line(&event));
                let coin = event.coin().unwrap_or("*").to_string();
                if let Some(c) = event.coin() {
                    let prev = last.insert(c.to_string(), event.time_ms()).unwrap_or(0);
                    out_of_order += u64::from(event.time_ms() < prev);
                }
                *counts.entry((coin, kind(&event))).or_default() += 1;
            }
        }
    }
    eprintln!("# events per coin and kind:");
    for ((coin, kind), n) in &counts {
        eprintln!("#   {coin:<12} {kind:<8} {n}");
    }
    eprintln!("# out-of-order events: {out_of_order}");
    eprintln!("# stats: {:#?}", feed.stats());
    feed.shutdown().await;
    Ok(())
}
