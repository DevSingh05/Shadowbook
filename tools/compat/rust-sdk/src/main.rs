//! Rust SDK 0.6.0 against Shadowbook: info, orders, cloid cancel, modify, a market order (the
//! SDK's market_open refuses non-production URLs, rust-sdk#202), leverage, websocket.
use ethers::signers::{LocalWallet, Signer};
use hyperliquid_rust_sdk::*;
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;

fn round_px(px: f64) -> f64 {
    // BTC: integer prices are always valid.
    px.round()
}

#[tokio::main]
async fn main() {
    let url = std::env::args().nth(1).unwrap_or("http://localhost:3001".into());
    let base = if url == LOCAL_API_URL { BaseUrl::Localhost } else { panic!("pass {LOCAL_API_URL}") };
    let mut ok = 0;
    let mut fail = Vec::new();
    macro_rules! step {
        ($name:expr, $cond:expr, $dbg:expr) => {{
            if $cond { ok += 1; println!("OK   {}", $name) } else { println!("FAIL {} {:?}", $name, $dbg); fail.push($name) }
        }};
    }
    let wallet = LocalWallet::new(&mut ethers::core::rand::thread_rng());
    let user = wallet.address();
    let mut info = InfoClient::new(None, Some(base)).await.expect("info client");
    let meta = info.meta().await.expect("meta");
    step!("meta", meta.universe.iter().any(|a| a.name == "BTC"), meta.universe.len());
    let mids = info.all_mids().await.expect("allMids");
    let mid: f64 = mids["BTC"].parse().unwrap();
    step!("all_mids", mid > 0.0, mid);
    let book = info.l2_snapshot("BTC".into()).await.expect("l2");
    step!("l2_snapshot", book.levels.len() == 2 && !book.levels[0].is_empty(), book.levels.len());

    let (tx, mut rx) = unbounded_channel();
    info.subscribe(Subscription::OrderUpdates { user }, tx.clone()).await.expect("sub orderUpdates");
    info.subscribe(Subscription::UserEvents { user }, tx.clone()).await.expect("sub userEvents");
    info.subscribe(Subscription::L2Book { coin: "BTC".into() }, tx.clone()).await.expect("sub l2Book");

    let ex = ExchangeClient::new(None, wallet.clone(), Some(base), None, None).await.expect("exchange client");
    let st = info.user_state(user).await.expect("user_state");
    step!("user_state funded", st.margin_summary.account_value.parse::<f64>().unwrap() > 0.0, st.margin_summary.account_value);

    let limit = |px: f64, sz: f64, buy: bool, tif: &str, ro: bool, cloid| ClientOrderRequest {
        asset: "BTC".into(), is_buy: buy, reduce_only: ro, limit_px: px, sz, cloid,
        order_type: ClientOrder::Limit(ClientLimit { tif: tif.into() }),
    };
    let oid_of = |r: &ExchangeResponseStatus| match r {
        ExchangeResponseStatus::Ok(r) => match r.data.as_ref().map(|d| d.statuses[0].clone()) {
            Some(ExchangeDataStatus::Resting(o)) => Some(o.oid),
            Some(ExchangeDataStatus::Filled(o)) => Some(o.oid),
            _ => None,
        },
        _ => None,
    };
    let r = ex.order(limit(round_px(mid * 0.95), 0.001, true, "Gtc", false, None), None).await.expect("order");
    let oid = oid_of(&r);
    step!("order GTC rests", oid.is_some(), r);
    let open = info.open_orders(user).await.expect("open_orders");
    step!("open_orders", open.len() == 1, open.len());
    let m = ex.modify(ClientModifyRequest { oid: oid.unwrap_or(0), order: limit(round_px(mid * 0.94), 0.002, true, "Gtc", false, None) }, None).await.expect("modify");
    step!("modify", matches!(m, ExchangeResponseStatus::Ok(_)), m);
    let open = info.open_orders(user).await.expect("open_orders");
    step!("modify took effect", open.len() == 1 && open[0].sz == "0.002", open);
    let c = ex.cancel(ClientCancelRequest { asset: "BTC".into(), oid: open.first().map_or(0, |o| o.oid) }, None).await.expect("cancel");
    step!("cancel", matches!(&c, ExchangeResponseStatus::Ok(r) if matches!(r.data.as_ref().map(|d| d.statuses[0].clone()), Some(ExchangeDataStatus::Success))), c);
    let cloid = uuid::Uuid::new_v4();
    let r = ex.order(limit(round_px(mid * 0.95), 0.001, true, "Gtc", false, Some(cloid)), None).await.expect("order cloid");
    step!("order with cloid", oid_of(&r).is_some(), r);
    let c = ex.cancel_by_cloid(ClientCancelRequestCloid { asset: "BTC".into(), cloid }, None).await.expect("cancel cloid");
    step!("cancel_by_cloid", matches!(&c, ExchangeResponseStatus::Ok(r) if matches!(r.data.as_ref().map(|d| d.statuses[0].clone()), Some(ExchangeDataStatus::Success))), c);
    let l = ex.update_leverage(5, "BTC", true, None).await.expect("leverage");
    step!("update_leverage", matches!(l, ExchangeResponseStatus::Ok(_)), l);
    let mo = ex.market_open(MarketOrderParams { asset: "BTC", is_buy: true, sz: 0.001, px: None, slippage: None, cloid: None, wallet: None }).await;
    step!("market_open refuses localhost (rust-sdk#202)", matches!(&mo, Err(e) if e.to_string().contains("Invalid base URL")), mo);
    // Workaround: an IOC limit 5% through the mid.
    let r = ex.order(limit(round_px(mid * 1.05), 0.001, true, "Ioc", false, None), None).await.expect("ioc");
    step!("IOC buy fills (market order workaround)", matches!(&r, ExchangeResponseStatus::Ok(x) if matches!(x.data.as_ref().map(|d| d.statuses[0].clone()), Some(ExchangeDataStatus::Filled(_)))), r);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let st = info.user_state(user).await.expect("user_state");
    step!("position open", st.asset_positions.len() == 1 && st.asset_positions[0].position.szi == "0.001", st.asset_positions);
    let r = ex.order(limit(round_px(mid * 0.95), 0.0, false, "Ioc", true, None), None).await;
    step!("reduce-only IOC size 0 closes all (mainnet behaviour)", matches!(&r, Ok(ExchangeResponseStatus::Ok(x)) if matches!(x.data.as_ref().map(|d| d.statuses[0].clone()), Some(ExchangeDataStatus::Filled(_)))), r);
    let fills = info.user_fills(user).await.expect("user_fills");
    step!("user_fills", fills.len() == 2, fills.len());
    let hist = info.historical_orders(user).await.expect("historical_orders");
    step!("historical_orders", hist.len() >= 4, hist.len());
    let q = info.query_order_by_oid(user, oid.unwrap_or(0)).await.expect("orderStatus");
    step!("query_order_by_oid", q.status == "order", q.status);

    let mut seen = std::collections::BTreeSet::new();
    let t0 = std::time::Instant::now();
    while t0.elapsed() < Duration::from_secs(6) && seen.len() < 3 {
        if let Ok(Some(m)) = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
            seen.insert(match m { Message::OrderUpdates(_) => "orderUpdates", Message::User(_) => "user", Message::L2Book(_) => "l2Book", _ => "other" });
        }
    }
    step!("websocket orderUpdates, user, l2Book parse", seen.contains("orderUpdates") && seen.contains("user") && seen.contains("l2Book"), seen);
    println!("\n{ok}/{} steps OK", ok + fail.len());
    if !fail.is_empty() { std::process::exit(1) }
}
