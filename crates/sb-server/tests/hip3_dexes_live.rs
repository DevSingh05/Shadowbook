//! Every builder (HIP-3) perp dex against the live mainnet feed: fund the dex in its own
//! collateral token (USDC sent over, or a stablecoin bought on spot first), open a position on
//! its most traded market, close it. nofx issue 1554 found clients that stop at `xyz`; this
//! checks that the paper venue does not. Needs the network, so it is opt-in:
//! `cargo test -p shadowbook-server --test hip3_dexes_live -- --ignored --nocapture`.

mod common;

use common::*;
use rust_decimal::Decimal;
use rust_decimal::prelude::*;
use sb_server::{Server, ServerConfig};
use sb_signing::Source;
use serde_json::{Value, json};

fn live() -> ServerConfig {
    ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        replay: None,
        ..ServerConfig::default()
    }
}

fn dec(v: &Value) -> Option<Decimal> {
    v.as_str()?.parse().ok()
}

/// At most 5 significant figures and `max_dp` decimals.
fn px(p: Decimal, max_dp: u32) -> String {
    p.round_sf(5)
        .unwrap_or(p)
        .round_dp(max_dp)
        .normalize()
        .to_string()
}

/// `notional` worth of `price`, rounded up to `sz_decimals`.
fn size(notional: Decimal, price: Decimal, sz_decimals: u32) -> String {
    (notional / price)
        .round_dp_with_strategy(sz_decimals, RoundingStrategy::AwayFromZero)
        .normalize()
        .to_string()
}

fn user_signed(w: &Wallet, mut action: Value) -> Value {
    let n = nonce();
    action["hyperliquidChain"] = json!("Testnet");
    action["signatureChainId"] = json!("0x66eee");
    action["nonce"] = json!(n);
    w.user_signed(action, n)
}

fn ioc(asset: u32, buy: bool, px: &str, sz: &str, reduce_only: bool) -> Value {
    json!({"type": "order", "orders": [{"a": asset, "b": buy, "p": px, "s": sz, "r": reduce_only,
        "t": {"limit": {"tif": "Ioc"}}}], "grouping": "na"})
}

fn best(book: &Value, side: usize) -> Option<Decimal> {
    dec(&book["levels"][side][0]["px"])
}

/// Puts `amount` of spot token `index` on `dex`: USDC is sent from the first dex, any other
/// collateral is bought on its `TOKEN/USDC` spot pair and sent from spot.
async fn fund(
    t: &TestServer,
    w: &Wallet,
    spot: &Value,
    dex: &str,
    index: u64,
    amount: Decimal,
) -> Result<(), String> {
    let token = spot["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tk| tk["index"] == index)
        .ok_or(format!("token {index} not in spotMeta"))?;
    let wire = format!(
        "{}:{}",
        token["name"].as_str().unwrap(),
        token["tokenId"].as_str().unwrap()
    );
    let send = |source: &str| {
        json!({"type": "sendAsset", "destination": w.address, "sourceDex": source,
            "destinationDex": dex, "token": wire, "amount": amount.to_string(), "fromSubAccount": ""})
    };
    if index == 0 {
        let r = t.exchange(&user_signed(w, send(""))).await;
        return (r["status"] == "ok")
            .then_some(())
            .ok_or(format!("sendAsset: {r}"));
    }
    let pair = spot["universe"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["tokens"] == json!([index, 0]))
        .ok_or(format!("no {}/USDC spot pair", token["name"]))?;
    let pair_index = pair["index"].as_u64().unwrap() as u32;
    let coin = pair["name"].as_str().unwrap().to_string();
    let r = t
        .exchange(&user_signed(
            w,
            json!({"type": "usdClassTransfer", "amount": "500", "toPerp": false}),
        ))
        .await;
    if r["status"] != "ok" {
        return Err(format!("usdClassTransfer: {r}"));
    }
    let book = t.info(json!({"type": "l2Book", "coin": coin})).await;
    let ask = best(&book, 1).ok_or(format!("no ask on {coin}: {book}"))?;
    let sz_decimals = token["szDecimals"].as_u64().unwrap() as u32;
    let buy = ioc(
        10_000 + pair_index,
        true,
        &px(ask * Decimal::new(102, 2), 8 - sz_decimals),
        &size(amount * Decimal::new(11, 1), Decimal::ONE, sz_decimals),
        false,
    );
    let r = t.exchange(&w.l1(buy)).await;
    if !statuses(&r)[0]["filled"].is_object() {
        return Err(format!("spot buy on {coin}: {r}"));
    }
    let r = t.exchange(&user_signed(w, send("spot"))).await;
    (r["status"] == "ok")
        .then_some(())
        .ok_or(format!("sendAsset from spot: {r}"))
}

async fn round_trip(t: &TestServer, spot: &Value, n: usize, dex: &str) -> Result<String, String> {
    let w = Wallet::new(200 + n as u8, Source::Testnet);
    let mc = t
        .info(json!({"type": "metaAndAssetCtxs", "dex": dex}))
        .await;
    let meta = &mc[0];
    let collateral = meta["collateralToken"].as_u64().unwrap_or(0);
    fund(t, &w, spot, dex, collateral, Decimal::from(100)).await?;
    let state = json!({"type": "clearinghouseState", "user": w.address, "dex": dex});
    let funded = t.info(state.clone()).await;
    if dec(&funded["marginSummary"]["accountValue"]) != Some(Decimal::from(100)) {
        return Err(format!("{dex} account after funding: {funded}"));
    }

    // The most traded market that is listed and has a mid.
    let Some((idx, asset)) = meta["universe"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(i, a)| a["isDelisted"] != true && !mc[1][*i]["midPx"].is_null())
        .max_by_key(|(i, _)| {
            dec(&mc[1][*i]["dayNtlVlm"])
                .unwrap_or_default()
                .to_u64()
                .unwrap_or(0)
        })
    else {
        // Every market of the dex is delisted (flx, vntl, hyna, km, abcd and cash on
        // 2026-12-16): funding it is all there is to check.
        return Ok(format!(
            "funded with token {collateral}; no listed market to trade"
        ));
    };
    let coin = asset["name"].as_str().unwrap().to_string();
    let sz_decimals = asset["szDecimals"].as_u64().unwrap() as u32;
    let id = 100_000 + n as u32 * 10_000 + idx as u32;

    let book = t.info(json!({"type": "l2Book", "coin": coin})).await;
    let ask = best(&book, 1).ok_or(format!("no ask on {coin}"))?;
    let sz = size(Decimal::from(15), ask, sz_decimals);
    let open = ioc(
        id,
        true,
        &px(ask * Decimal::new(102, 2), 6 - sz_decimals),
        &sz,
        false,
    );
    let r = t.exchange(&w.l1(open)).await;
    if !statuses(&r)[0]["filled"].is_object() {
        return Err(format!("open {coin} (asset {id}): {r}"));
    }
    let s = t.info(state.clone()).await;
    if s["assetPositions"][0]["position"]["coin"] != json!(coin) {
        return Err(format!("position not on {dex}: {s}"));
    }
    let main = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    if main["assetPositions"] != json!([]) {
        return Err(format!("position leaked to the first dex: {main}"));
    }

    let book = t.info(json!({"type": "l2Book", "coin": coin})).await;
    let bid = best(&book, 0).ok_or(format!("no bid on {coin}"))?;
    let close = ioc(
        id,
        false,
        &px(bid * Decimal::new(98, 2), 6 - sz_decimals),
        &sz,
        true,
    );
    let r = t.exchange(&w.l1(close)).await;
    if !statuses(&r)[0]["filled"].is_object() {
        return Err(format!("close {coin}: {r}"));
    }
    let s = t.info(state).await;
    if s["assetPositions"] != json!([]) {
        return Err(format!("still open after the close: {s}"));
    }
    let left = dec(&s["marginSummary"]["accountValue"]).unwrap_or_default();
    Ok(format!(
        "{coin} (asset {id}, collateral token {collateral}): {sz} round trip, 100 -> {left}"
    ))
}

#[tokio::test]
#[ignore = "live mainnet data; run with --ignored"]
async fn every_builder_dex_opens_and_closes_a_position() {
    let server = Server::start(live()).await.expect("server starts");
    let t = TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    let spot = t.info(json!({"type": "spotMeta"})).await;
    let dexes = t.info(json!({"type": "perpDexs"})).await;
    let mut failures = Vec::new();
    for (n, d) in dexes.as_array().unwrap().iter().enumerate().skip(1) {
        let dex = d["name"].as_str().unwrap();
        match round_trip(&t, &spot, n, dex).await {
            Ok(line) => eprintln!("ok   {dex}: {line}"),
            Err(e) => {
                eprintln!("FAIL {dex}: {e}");
                failures.push(format!("{dex}: {e}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
