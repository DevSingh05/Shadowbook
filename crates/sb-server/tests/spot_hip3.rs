//! Spot and HIP-3 trading through the HTTP API (issue #21): `usdClassTransfer`, `sendAsset`,
//! spot orders by asset id `10000 + index`, `spotClearinghouseState`, builder-dex orders by
//! asset id `110000 + index` and `clearinghouseState` per dex.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::*;
use rust_decimal::Decimal;
use sb_server::{ReplayConfig, ReplayPace, ServerConfig};
use sb_signing::Source;
use serde_json::{Value, json};

/// A server replaying `recording` with the repository's `/info` captures, once `coin`'s book is
/// in and the recording has run out.
async fn start_on(recording: PathBuf, coin: &str) -> TestServer {
    let cfg = ServerConfig {
        replay: Some(ReplayConfig {
            recording,
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: Some(repo().join("fixtures/info")),
        }),
        ..config()
    };
    let server = sb_server::Server::start(cfg).await.expect("server starts");
    let t = TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    for _ in 0..3000 {
        if t.server.state().rt.feed_ended() && t.server.state().market.cache().book(coin).is_some()
        {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the replay did not finish");
}

/// A two-frame recording of the HYPE/USDC spot book (`@107`): best bid 71.8, best ask 71.844.
fn spot_recording() -> PathBuf {
    // One directory per call: tests run at once, and one could read the file while another
    // is rewriting it.
    static RUN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sb-spot-{}-{run}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("HYPE.jsonl");
    let levels = json!([
        [{"px": "71.8", "sz": "100.0", "n": 3}, {"px": "71.79", "sz": "50.0", "n": 1}],
        [{"px": "71.844", "sz": "100.0", "n": 2}, {"px": "71.85", "sz": "100.0", "n": 4}]
    ]);
    let lines = [
        json!({"recv_ms": 1795215807884.0, "msg": {"channel": "subscriptionResponse", "data": {
            "method": "subscribe", "subscription": {"type": "l2", "c": "@107"}}}}),
        json!({"recv_ms": 1795215807885.0, "msg": {"channel": "l2", "data": {"s": {
            "coin": "@107", "time": 1795215807265_u64, "levels": levels}}}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(&path, text).expect("write recording");
    path
}

fn user_signed(w: &Wallet, mut action: Value) -> Value {
    let n = nonce();
    action["hyperliquidChain"] = json!("Testnet");
    action["signatureChainId"] = json!("0x66eee");
    action["nonce"] = json!(n);
    w.user_signed(action, n)
}

fn balance<'a>(state: &'a Value, coin: &str) -> &'a Value {
    state["balances"]
        .as_array()
        .and_then(|b| b.iter().find(|r| r["coin"] == coin))
        .unwrap_or_else(|| panic!("no {coin} row in {state}"))
}

fn dec(v: &Value) -> Decimal {
    v.as_str().expect("string").parse().expect("decimal")
}

#[tokio::test]
async fn spot_buy_and_sell_against_the_mirrored_book() {
    let t = start_on(spot_recording(), "@107").await;
    let w = Wallet::new(71, Source::Testnet);
    let spot = json!({"type": "spotClearinghouseState", "user": w.address});
    assert_eq!(t.info(spot.clone()).await, json!({"balances": []}));

    // No spot USDC yet.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(10107, true, "72", "10", "Ioc")])))
        .await;
    assert_eq!(
        statuses(&r)[0]["error"],
        "Order has insufficient spot balance to trade",
        "{r}"
    );

    let r = t
        .exchange(&user_signed(
            &w,
            json!({"type": "usdClassTransfer", "amount": "1000", "toPerp": false}),
        ))
        .await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    let s = t.info(spot.clone()).await;
    assert_eq!(balance(&s, "USDC")["token"], 0);
    assert_eq!(dec(&balance(&s, "USDC")["total"]), Decimal::from(1000));
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "9000.0");

    // Digits past perp's 6 decimals are cut off, so both views still add up (issue #46).
    let r = t
        .exchange(&user_signed(
            &w,
            json!({"type": "usdClassTransfer", "amount": "1.23456789", "toPerp": false}),
        ))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    let s = t.info(spot.clone()).await;
    assert_eq!(
        dec(&balance(&s, "USDC")["total"]),
        "1001.234567".parse::<Decimal>().unwrap()
    );
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "8998.765433");
    // Nothing left after truncation: rejected, nothing moves.
    let r = t
        .exchange(&user_signed(
            &w,
            json!({"type": "usdClassTransfer", "amount": "0.0000001", "toPerp": false}),
        ))
        .await;
    assert_eq!(r["status"], "err", "{r}");
    let r = t
        .exchange(&user_signed(
            &w,
            json!({"type": "usdClassTransfer", "amount": "1.234567", "toPerp": true}),
        ))
        .await;
    assert_eq!(r["status"], "ok", "{r}");

    // The spot book is served from the mirror.
    let book = t.info(json!({"type": "l2Book", "coin": "@107"})).await;
    assert_eq!(book["levels"][1][0]["px"], "71.844", "{book}");

    // Buy 10 HYPE: 718.44 USDC, fee 0.007 HYPE.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(10107, true, "72", "10", "Ioc")])))
        .await;
    let filled = &statuses(&r)[0]["filled"];
    assert_eq!(
        (&filled["totalSz"], &filled["avgPx"]),
        (&json!("10.0"), &json!("71.844")),
        "{r}"
    );
    let s = t.info(spot.clone()).await;
    assert_eq!(
        dec(&balance(&s, "USDC")["total"]),
        "281.56".parse::<Decimal>().unwrap()
    );
    let hype = balance(&s, "HYPE");
    assert_eq!(hype["token"], 150);
    assert_eq!(dec(&hype["total"]), "9.993".parse::<Decimal>().unwrap());
    assert_eq!(dec(&hype["entryNtl"]), "718.44".parse::<Decimal>().unwrap());
    assert_eq!(dec(&hype["hold"]), Decimal::ZERO);

    // Sell 5 at 71.8: fee 0.2513 USDC.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(10107, false, "71", "5", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let fills = t
        .info(json!({"type": "userFills", "user": w.address}))
        .await;
    let fills = fills.as_array().expect("fills");
    assert_eq!(fills.len(), 2);
    let (sell, buy) = (&fills[0], &fills[1]);
    assert_eq!(
        (&buy["coin"], &buy["dir"], &buy["feeToken"], &buy["side"]),
        (&json!("@107"), &json!("Buy"), &json!("HYPE"), &json!("B"))
    );
    assert_eq!(dec(&buy["fee"]), "0.007".parse::<Decimal>().unwrap());
    assert_eq!(dec(&buy["startPosition"]), Decimal::ZERO);
    assert_eq!(
        (&sell["dir"], &sell["feeToken"], &sell["px"]),
        (&json!("Sell"), &json!("USDC"), &json!("71.8"))
    );
    assert_eq!(dec(&sell["fee"]), "0.2513".parse::<Decimal>().unwrap());
    assert_eq!(
        dec(&sell["closedPnl"]),
        "-0.47163014".parse::<Decimal>().unwrap()
    );
    assert_eq!(
        dec(&sell["startPosition"]),
        "9.993".parse::<Decimal>().unwrap()
    );
    let s = t.info(spot.clone()).await;
    assert_eq!(
        dec(&balance(&s, "USDC")["total"]),
        "640.3087".parse::<Decimal>().unwrap()
    );

    // A resting ask holds its size of HYPE; spot orders are listed with the first dex.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(10107, false, "80", "4", "Gtc")])))
        .await;
    assert!(statuses(&r)[0]["resting"].is_object(), "{r}");
    let s = t.info(spot.clone()).await;
    assert_eq!(dec(&balance(&s, "HYPE")["hold"]), Decimal::from(4));
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(open[0]["coin"], "@107", "{open}");

    // Spot validation: 10 USDC minimum, 2 size decimals for HYPE.
    let r = t
        .exchange(&w.l1(order_action(vec![
            limit(10107, true, "71", "0.1", "Gtc"),
            limit(10107, true, "71", "1.001", "Gtc"),
        ])))
        .await;
    let st = statuses(&r);
    assert_eq!(st[0]["error"], "Order must have minimum value of 10 USDC.");
    assert!(st[1]["error"].is_string(), "{r}");

    // Back to perp: what is not held.
    let r = t
        .exchange(&user_signed(
            &w,
            json!({"type": "usdClassTransfer", "amount": "640.3087", "toPerp": true}),
        ))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    let r = t
        .exchange(&user_signed(
            &w,
            json!({"type": "usdClassTransfer", "amount": "1", "toPerp": true}),
        ))
        .await;
    assert_eq!(r["status"], "err", "{r}");
}

#[tokio::test]
async fn a_hip3_order_trades_on_its_own_dex() {
    let t = start_on(
        repo().join("fixtures/ws/xyz_XYZ100.all.jsonl"),
        "xyz:XYZ100",
    )
    .await;
    let w = Wallet::new(72, Source::Testnet);
    let xyz = json!({"type": "clearinghouseState", "user": w.address, "dex": "xyz"});
    let empty = t.info(xyz.clone()).await;
    assert_eq!(empty["marginSummary"]["accountValue"], "0.0", "{empty}");

    // Without collateral on the dex the order is refused for margin.
    let order = order_action(vec![limit(110000, true, "26000", "0.01", "Ioc")]);
    let r = t.exchange(&w.l1(order.clone())).await;
    assert_eq!(
        statuses(&r)[0]["error"],
        "Insufficient margin to place order. asset=110000",
        "{r}"
    );

    let send = |dest: &str, token: &str, amount: &str| {
        json!({"type": "sendAsset", "destination": w.address, "sourceDex": "",
            "destinationDex": dest, "token": token, "amount": amount, "fromSubAccount": ""})
    };
    // xyz takes USDC (collateralToken 0); an unknown dex or another token is refused.
    let r = t
        .exchange(&user_signed(&w, send("nodex", "USDC", "10")))
        .await;
    assert_eq!(r["status"], "err", "{r}");
    let r = t
        .exchange(&user_signed(&w, send("xyz", "HYPE", "10")))
        .await;
    assert_eq!(r["status"], "err", "{r}");
    let r = t
        .exchange(&user_signed(
            &w,
            send("xyz", "USDC:0x6d1e7cde53ba9467b783cb7c530ce054", "1000"),
        ))
        .await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    let main = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(main["marginSummary"]["accountValue"], "9000.0");
    assert_eq!(
        t.info(xyz.clone()).await["marginSummary"]["accountValue"],
        "1000.0"
    );

    let r = t.exchange(&w.l1(order)).await;
    let filled = &statuses(&r)[0]["filled"];
    let avg: Decimal = filled["avgPx"].as_str().expect("avgPx").parse().unwrap();
    let fills = t
        .info(json!({"type": "userFills", "user": w.address}))
        .await;
    let f = &fills[0];
    assert_eq!(
        (&f["coin"], &f["dir"], &f["feeToken"]),
        (&json!("xyz:XYZ100"), &json!("Open Long"), &json!("USDC"))
    );
    // Taker 0.00045 × 2 (deployerFeeScale 1.0) × 0.1 (growthMode enabled) = 0.00009.
    let ntl = avg * "0.01".parse::<Decimal>().unwrap();
    let fee = (ntl * "0.00009".parse::<Decimal>().unwrap())
        .round_dp_with_strategy(6, rust_decimal::RoundingStrategy::ToZero);
    assert_eq!(dec(&f["fee"]), fee, "{f}");

    // The position and its margin live on the xyz dex only.
    let s = t.info(xyz).await;
    assert_eq!(
        s["assetPositions"][0]["position"]["coin"], "xyz:XYZ100",
        "{s}"
    );
    assert_eq!(
        dec(&s["marginSummary"]["totalRawUsd"]),
        Decimal::from(1000) - ntl - fee
    );
    let main = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(main["assetPositions"], json!([]));
    assert_eq!(main["marginSummary"]["accountValue"], "9000.0");
    let open = t
        .info(json!({"type": "openOrders", "user": w.address, "dex": "xyz"}))
        .await;
    assert_eq!(open, json!([]));
}

#[tokio::test]
async fn replay_answers_metaandassetctxs_for_every_builder_dex() {
    // Issue #42: ccxt's default `load_markets` asks for every dex `perpDexs` lists and Hummingbot
    // for every dex of `allPerpMetas`; a missing capture made the replay answer 500.
    let t = start().await;
    let all = fixture("allPerpMetas.response.json");
    let dexes: Vec<String> = all
        .as_array()
        .expect("array")
        .iter()
        .skip(1)
        .map(|m| {
            let name = m["universe"][0]["name"].as_str().expect("name");
            name.split_once(':').expect("dex prefix").0.to_string()
        })
        .collect();
    assert_eq!(dexes.len(), 10);
    for dex in dexes {
        let (status, body) = t
            .post("/info", &json!({"type": "metaAndAssetCtxs", "dex": dex}))
            .await;
        assert_eq!(status, 200, "{dex}: {body}");
        let universe = body[0]["universe"].as_array().expect("universe");
        assert!(!universe.is_empty(), "{dex}");
        assert!(
            universe
                .iter()
                .all(|a| a["name"].as_str().unwrap().starts_with(&format!("{dex}:")))
        );
        assert_eq!(
            universe.len(),
            body[1].as_array().expect("ctxs").len(),
            "{dex}"
        );
    }
    // An unknown dex is still mainnet's 500.
    let (status, _) = t
        .post(
            "/info",
            &json!({"type": "metaAndAssetCtxs", "dex": "nodex"}),
        )
        .await;
    assert_eq!(status, 500);
}

// ---------------------------------------------------------------------------------------------
// Unified account (`userSetAbstraction`)
// ---------------------------------------------------------------------------------------------

fn set_mode(w: &Wallet, mode: &str) -> Value {
    user_signed(
        w,
        json!({"type": "userSetAbstraction", "user": w.address, "abstraction": mode}),
    )
}

#[tokio::test]
async fn unified_account_spends_one_usdc_balance_on_spot_and_perps() {
    let t = start_on(spot_recording(), "@107").await;
    let w = Wallet::new(81, Source::Testnet);
    let mode = json!({"type": "userAbstraction", "user": w.address});
    let spot = json!({"type": "spotClearinghouseState", "user": w.address});
    let perp = json!({"type": "clearinghouseState", "user": w.address});
    assert_eq!(t.info(mode.clone()).await, "default");

    let r = t.exchange(&set_mode(&w, "unifiedAccount")).await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    assert_eq!(t.info(mode.clone()).await, "unifiedAccount");
    // The spot view is the source of truth: all 10000 USDC show there.
    let s = t.info(spot.clone()).await;
    assert_eq!(
        dec(&balance(&s, "USDC")["total"]),
        Decimal::from(10_000),
        "{s}"
    );
    assert_eq!(dec(&balance(&s, "USDC")["hold"]), Decimal::ZERO);

    // A spot buy needs no transfer first (in standard mode it is refused, see above).
    let r = t
        .exchange(&w.l1(order_action(vec![limit(10107, true, "72", "10", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let s = t.info(spot.clone()).await;
    let usdc = dec(&balance(&s, "USDC")["total"]);
    assert_eq!(usdc, Decimal::from(10_000) - dec(&json!("718.44")), "{s}");
    assert!(dec(&balance(&s, "HYPE")["total"]) > Decimal::ZERO, "{s}");
    // ...and the perp side shrank by the same amount: one pool.
    let cs = t.info(perp.clone()).await;
    assert_eq!(dec(&cs["marginSummary"]["accountValue"]), usdc, "{cs}");

    // A resting spot bid holds its USDC; cancelling releases it back to the pool.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(10107, true, "70", "10", "Gtc")])))
        .await;
    let oid = statuses(&r)[0]["resting"]["oid"].as_u64().expect("rests");
    let s = t.info(spot.clone()).await;
    assert_eq!(dec(&balance(&s, "USDC")["hold"]), Decimal::from(700), "{s}");
    assert_eq!(
        dec(&balance(&s, "USDC")["total"]),
        usdc,
        "hold is inside total: {s}"
    );
    let r = t
        .exchange(&w.l1(json!({"type": "cancel", "cancels": [{"a": 10107, "o": oid}]})))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    let cs = t.info(perp.clone()).await;
    assert_eq!(dec(&cs["marginSummary"]["accountValue"]), usdc, "{cs}");

    // Selling the HYPE puts the proceeds back in the same balance.
    // HYPE sizes have 2 decimals; the fee left more.
    let hype = dec(&balance(&t.info(spot.clone()).await, "HYPE")["total"])
        .round_dp_with_strategy(2, rust_decimal::RoundingStrategy::ToZero)
        .to_string();
    let r = t
        .exchange(&w.l1(order_action(vec![limit(10107, false, "71", &hype, "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let s = t.info(spot.clone()).await;
    assert!(
        dec(&balance(&s, "USDC")["total"]) > usdc + Decimal::from(700),
        "{s}"
    );
    // The same balance, give or take spot's sub-micro dust (perp keeps 6 decimals).
    let cs = t.info(perp).await;
    let gap = dec(&balance(&s, "USDC")["total"]) - dec(&cs["marginSummary"]["accountValue"]);
    assert!(
        gap >= Decimal::ZERO && gap < Decimal::new(1, 6),
        "{gap} {s} {cs}"
    );

    // Back to standard mode; portfolio margin is refused.
    let r = t.exchange(&set_mode(&w, "disabled")).await;
    assert_eq!(r["status"], "ok", "{r}");
    assert_eq!(t.info(mode).await, "disabled");
    let r = t.exchange(&set_mode(&w, "portfolioMargin")).await;
    assert_eq!(r["status"], "err", "{r}");
    let r = t.exchange(&set_mode(&w, "bogus")).await;
    assert_eq!(r["status"], "err", "{r}");
}

#[tokio::test]
async fn unified_accounts_flag_makes_new_accounts_unified() {
    let t = start_with(ServerConfig {
        unified_accounts: true,
        ..config()
    })
    .await;
    let w = Wallet::new(85, Source::Testnet);
    // nofx's first read: the account is created unified and its USDC shows on the spot side.
    let s = t
        .info(json!({"type": "spotClearinghouseState", "user": w.address}))
        .await;
    assert_eq!(
        dec(&balance(&s, "USDC")["total"]),
        Decimal::from(10_000),
        "{s}"
    );
    assert_eq!(
        t.info(json!({"type": "userAbstraction", "user": w.address}))
            .await,
        "unifiedAccount"
    );
}

#[tokio::test]
async fn unified_account_reports_perp_margin_as_spot_hold() {
    let t = start().await;
    let w = Wallet::new(82, Source::Testnet);
    let r = t.exchange(&set_mode(&w, "unifiedAccount")).await;
    assert_eq!(r["status"], "ok", "{r}");
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.01", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    let s = t
        .info(json!({"type": "spotClearinghouseState", "user": w.address}))
        .await;
    let usdc = balance(&s, "USDC");
    // What the position keeps back from a transfer: at 20x the 10% floor, 590.895 / 10, not its
    // 29.54475 of margin, as live unified accounts at 20x show.
    assert_eq!(
        dec(&usdc["hold"]),
        dec(&cs["marginSummary"]["totalNtlPos"]) / Decimal::from(10),
        "{s} {cs}"
    );
    assert_eq!(
        dec(&usdc["hold"]),
        dec(&cs["marginSummary"]["accountValue"]) - dec(&cs["withdrawable"]),
        "{s} {cs}"
    );
    // Mark to market: the total moves with unrealized PnL.
    assert_eq!(
        dec(&usdc["total"]),
        dec(&cs["marginSummary"]["accountValue"]),
        "{s} {cs}"
    );
    let fresh = Wallet::new(84, Source::Testnet);
    let mode = json!({"type": "userAbstraction", "user": fresh.address});
    assert_eq!(
        t.info(mode).await,
        "default",
        "unified only on request or with the flag"
    );
    // Someone else's account cannot be switched.
    let other = Wallet::new(83, Source::Testnet);
    let action = json!({"type": "userSetAbstraction", "user": other.address, "abstraction": "unifiedAccount"});
    let r = t.exchange(&user_signed(&w, action)).await;
    assert_eq!(r["status"], "err", "{r}");
}

/// The agent-signed forms of `userSetAbstraction` and `sendAsset` (TypeScript SDK
/// `agentSetAbstraction`, `agentSendAsset`) act for the master; actions Shadowbook does not
/// model say so instead of answering 422.
#[tokio::test]
async fn agents_set_abstraction_and_send_assets_for_their_master() {
    let t = start_on(
        repo().join("fixtures/ws/xyz_XYZ100.all.jsonl"),
        "xyz:XYZ100",
    )
    .await;
    let master = Wallet::new(90, Source::Testnet);
    let agent = Wallet::new(91, Source::Testnet);
    let approve =
        json!({"type": "approveAgent", "agentAddress": agent.address, "agentName": "bot"});
    assert_eq!(
        t.exchange(&user_signed(&master, approve)).await,
        json!({"status": "ok", "response": {"type": "default"}})
    );
    let ok = json!({"status": "ok", "response": {"type": "default"}});

    let r = t
        .exchange(&agent.l1(json!({"type": "agentSetAbstraction", "abstraction": "u"})))
        .await;
    assert_eq!(r, ok);
    let mode = t
        .info(json!({"type": "userAbstraction", "user": master.address}))
        .await;
    assert_eq!(mode, "unifiedAccount");
    let r = t
        .exchange(&agent.l1(json!({"type": "agentSetAbstraction", "abstraction": "i"})))
        .await;
    assert_eq!(r, ok);
    let mode = t
        .info(json!({"type": "userAbstraction", "user": master.address}))
        .await;
    assert_eq!(mode, "disabled");
    let r = t
        .exchange(&agent.l1(json!({"type": "agentSetAbstraction", "abstraction": "p"})))
        .await;
    assert_eq!(r["status"], "err", "{r}");

    let n = nonce();
    let send = json!({"type": "agentSendAsset", "destination": master.address, "sourceDex": "",
        "destinationDex": "xyz", "token": "USDC:0x6d1e7cde53ba9467b783cb7c530ce054",
        "amount": "250", "nonce": n});
    let r = t.exchange(&agent.l1_with(send, n, None)).await;
    assert_eq!(r, ok);
    let xyz = t
        .info(json!({"type": "clearinghouseState", "user": master.address, "dex": "xyz"}))
        .await;
    assert_eq!(xyz["marginSummary"]["accountValue"], "250.0", "{xyz}");

    let r = t
        .exchange(&master.l1(json!({"type": "setDisplayName", "displayName": "paper bot"})))
        .await;
    assert_eq!(r, ok);
    for (ty, what) in [
        ("tokenDelegate", "Staking (tokenDelegate)"),
        ("borrowLend", "Borrow and lend (borrowLend)"),
        ("userPortfolioMargin", "Portfolio margin"),
        (
            "agentEnableDexAbstraction",
            "Dex abstraction (agentEnableDexAbstraction)",
        ),
        ("perpDeploy", "perpDeploy"),
    ] {
        let r = t.exchange(&master.l1(json!({"type": ty}))).await;
        assert_eq!(
            r,
            json!({"status": "err", "response": format!("{what} is not supported by Shadowbook yet.")})
        );
    }
    // A type mainnet does not know is still the 422 class.
    let (s, _) = t
        .post("/exchange", &master.l1(json!({"type": "notAnAction"})))
        .await;
    assert_eq!(s, 422);
}

/// Builder-dex coins at their open-interest cap are mirrored too: `perpsAtOpenInterestCap` is
/// asked for every dex (trading-rules 4.3), and an order that would grow a position in a capped
/// `xyz` coin is refused with the first dex's text.
#[tokio::test]
async fn a_builder_dex_coin_at_its_oi_cap_refuses_position_increases() {
    static RUN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sb-oicap-{}-{run}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    for entry in std::fs::read_dir(repo().join("fixtures/info")).expect("fixtures") {
        let path = entry.expect("entry").path();
        std::fs::copy(&path, dir.join(path.file_name().expect("name"))).expect("copy");
    }
    let pair = |name: &str, request: Value, response: Value| {
        std::fs::write(
            dir.join(format!("{name}.request.json")),
            request.to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join(format!("{name}.response.json")),
            response.to_string(),
        )
        .unwrap();
    };
    pair(
        "perpsAtOpenInterestCap",
        json!({"type": "perpsAtOpenInterestCap"}),
        json!(["CANTO"]),
    );
    pair(
        "perpsAtOpenInterestCap__dex_xyz",
        json!({"type": "perpsAtOpenInterestCap", "dex": "xyz"}),
        json!(["xyz:XYZ100"]),
    );
    let cfg = ServerConfig {
        replay: Some(ReplayConfig {
            recording: repo().join("fixtures/ws/xyz_XYZ100.all.jsonl"),
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: Some(dir),
        }),
        ..config()
    };
    let server = sb_server::Server::start(cfg).await.expect("server starts");
    let t = TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    for _ in 0..3000 {
        let state = t.server.state();
        if state.rt.feed_ended() && state.market.cache().book("xyz:XYZ100").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let w = Wallet::new(74, Source::Testnet);
    let r = t
        .exchange(&user_signed(
            &w,
            json!({"type": "sendAsset", "destination": w.address, "sourceDex": "",
                "destinationDex": "xyz", "token": "USDC:0x6d1e7cde53ba9467b783cb7c530ce054",
                "amount": "1000", "fromSubAccount": ""}),
        ))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    let order = order_action(vec![limit(110000, true, "26000", "0.01", "Ioc")]);
    let mut last = Value::Null;
    for _ in 0..200 {
        let r = t.exchange(&w.l1(order.clone())).await;
        last = statuses(&r)[0].clone();
        if last["error"] == "Order would increase open interest while open interest is capped" {
            return;
        }
        assert!(last.get("filled").is_none(), "the order filled: {last}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never refused: {last}");
}
