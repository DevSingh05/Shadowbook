//! In-process integration tests: the server runs on a random port in replay mode (no network)
//! and is driven over real HTTP and websocket.

mod common;

use std::time::Duration;

use common::*;
use sb_engine as eng;
use sb_server::ServerConfig;
use sb_signing::Source;
use serde_json::{Value, json};

const FF: &str = "0x00000000000000000000000000000000000000ff";

// ---------------------------------------------------------------------------------------------
// /info: errors
// ---------------------------------------------------------------------------------------------

/// Cases of `_errors.json` that are not reproduced, with the reason.
const SKIPPED_ERROR_CASES: &[(&str, &str)] = &[
    (
        "bad_type_number",
        "a numeric `type` selects a variant by position on mainnet; info.md 1.5 says answer 422",
    ),
    ("probe_type0", "same quirk"),
];

#[tokio::test]
async fn info_errors_match_mainnet_statuses_and_bodies() {
    let t = start().await;
    let cases = fixture("_errors.json");
    let mut checked = 0;
    for case in cases.as_array().unwrap() {
        let name = case["case"].as_str().unwrap();
        if SKIPPED_ERROR_CASES.iter().any(|(n, _)| *n == name) {
            continue;
        }
        let method =
            reqwest::Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap();
        let url = format!("{}{}", t.base, case["path"].as_str().unwrap());
        let mut req = t.http.request(method, url);
        if let Some(ct) = case["requestContentType"].as_str() {
            req = req.header("content-type", ct);
        }
        if let Some(body) = case["requestBody"].as_str() {
            req = req.body(body.to_string());
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap().to_string());
        let allow = resp
            .headers()
            .get("allow")
            .map(|v| v.to_str().unwrap().to_string());
        let body = resp.text().await.unwrap();

        let want_status = case["status"].as_u64().unwrap() as u16;
        assert_eq!(status, want_status, "{name}: status (body {body:?})");
        let want_body = case["responseBody"].as_str().unwrap_or("");
        if want_status != 200 || want_body.len() <= 4 {
            assert_eq!(body, want_body, "{name}: body");
        }
        if let Some(want_ct) = case["responseContentType"].as_str() {
            assert_eq!(
                content_type.as_deref(),
                Some(want_ct),
                "{name}: content type"
            );
        }
        if want_status == 405 {
            assert_eq!(allow.as_deref(), Some("POST"), "{name}: allow header");
        }
        checked += 1;
    }
    assert!(checked >= 80, "only {checked} cases ran");
}

#[tokio::test]
async fn doubled_leading_slash_is_tolerated() {
    let t = start().await;
    let r = t
        .http
        .post(format!("{}//info", t.base))
        .json(&json!({"type": "exchangeStatus"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(r.headers().get("content-type").unwrap(), "application/json");
}

// ---------------------------------------------------------------------------------------------
// /info: shapes
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn empty_account_bodies_equal_the_captured_ones() {
    // The captures are of addresses that never deposited, so reading must not fund them here.
    let t = start_with(ServerConfig {
        fund_on_read: false,
        ..config()
    })
    .await;
    // (fixture, keys whose values legitimately differ from the capture)
    let exact: &[&str] = &[
        "spotClearinghouseState__empty",
        "openOrders__empty",
        "openOrders__dex_xyz_empty",
        "frontendOpenOrders__empty",
        "historicalOrders__empty",
        "userFills__empty",
        "userFillsByTime__empty",
        "userFunding__empty",
        "userFees__empty",
        "userRateLimit__empty",
        "extraAgents__empty",
        "userRole__empty",
        "maxBuilderFee__empty",
        "referral__empty",
        "subAccounts__empty",
        "orderStatus__empty",
        "orderStatus__unknownOid",
        "orderStatus__unknownCloid",
    ];
    for name in exact {
        let request = fixture(&format!("{name}.request.json"));
        let ours = t.info(request).await;
        let theirs = fixture(&format!("{name}.response.json"));
        assert_eq!(ours.to_string(), theirs.to_string(), "{name}");
    }
    // Same body except for the snapshot time.
    for name in [
        "clearinghouseState__empty",
        "clearinghouseState__dex_xyz_empty",
    ] {
        let mut ours = t.info(fixture(&format!("{name}.request.json"))).await;
        let mut theirs = fixture(&format!("{name}.response.json"));
        assert!(ours["time"].as_u64().unwrap() > 0);
        ours["time"] = json!(0);
        theirs["time"] = json!(0);
        assert_eq!(ours.to_string(), theirs.to_string(), "{name}");
    }
    // Same shape; the history is a single sample instead of mainnet's eleven.
    let ours = t.info(fixture("portfolio__empty.request.json")).await;
    assert_shape(&ours, "portfolio__empty.response.json");
    assert_eq!(ours.as_array().unwrap().len(), 8);
    assert_eq!(
        t.info(json!({"type": "userAbstraction", "user": FF})).await,
        "default"
    );
}

#[tokio::test]
async fn market_data_is_passed_through() {
    let t = start().await;
    for name in [
        "meta",
        "spotMeta__skip",
        "perpDexs",
        "allPerpMetas",
        "metaAndAssetCtxs",
        "predictedFundings",
    ] {
        if name.ends_with("__skip") {
            continue;
        }
        let ours = t.info(fixture(&format!("{name}.request.json"))).await;
        let theirs = fixture(&format!("{name}.response.json"));
        assert_eq!(ours.to_string(), theirs.to_string(), "{name}");
    }
    // meta keeps marginTables (go-hyperliquid fails without it).
    let meta = t.info(json!({"type": "meta", "dex": ""})).await;
    assert!(
        meta["marginTables"]
            .as_array()
            .is_some_and(|m| !m.is_empty())
    );
    // Every markPx has a decimal point (Hummingbot splits on it).
    let ctxs = t.info(json!({"type": "metaAndAssetCtxs"})).await;
    for ctx in ctxs[1].as_array().unwrap() {
        assert!(ctx["markPx"].as_str().unwrap().contains('.'));
    }
    // The spot universe only names tokens that are listed (the Python SDK indexes them).
    let spot = t.info(json!({"type": "spotMeta"})).await;
    let tokens: Vec<u64> = spot["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["index"].as_u64().unwrap())
        .collect();
    for pair in spot["universe"].as_array().unwrap() {
        for token in pair["tokens"].as_array().unwrap() {
            assert!(tokens.contains(&token.as_u64().unwrap()));
        }
    }
    // l2Book comes from the replayed book and has the captured shape.
    let book = t.info(json!({"type": "l2Book", "coin": "BTC"})).await;
    assert_shape(&book, "l2Book.response.json");
    assert_eq!(book["levels"][0].as_array().unwrap().len(), 20);
    // allMids carries the replay's own BTC mid, between the best bid and ask.
    let mids = t.info(json!({"type": "allMids"})).await;
    let mid: f64 = mids["BTC"].as_str().unwrap().parse().unwrap();
    let bid: f64 = book["levels"][0][0]["px"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let ask: f64 = book["levels"][1][0]["px"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(bid <= mid && mid <= ask, "{bid} <= {mid} <= {ask}");
    let status = t.info(json!({"type": "exchangeStatus"})).await;
    assert_shape(&status, "exchangeStatus.response.json");
}

/// One account with a position, a resting order, fills and history.
async fn active_account(t: &TestServer) -> (Wallet, u64, u64) {
    let w = Wallet::new(1, Source::Testnet);
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.002", "Ioc")])))
        .await;
    let filled = statuses(&r)[0]["filled"]["oid"].as_u64().expect("filled");
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    let resting = statuses(&r)[0]["resting"]["oid"].as_u64().expect("resting");
    (w, filled, resting)
}

#[tokio::test]
async fn active_account_bodies_have_the_captured_shapes() {
    let t = start().await;
    let (w, filled, resting) = active_account(&t).await;
    let user = w.address.as_str();

    let cs = t
        .info(json!({"type": "clearinghouseState", "user": user}))
        .await;
    assert_shape(&cs, "clearinghouseState.response.json");
    let pos = &cs["assetPositions"][0]["position"];
    assert_eq!(pos["coin"], "BTC");
    assert_eq!(pos["szi"], "0.002");
    assert_eq!(pos["leverage"], json!({"type": "cross", "value": 20}));
    assert!(pos["entryPx"].as_str().unwrap().contains('.'));

    let open = t.info(json!({"type": "openOrders", "user": user})).await;
    assert_shape(&open, "openOrders.response.json");
    assert_eq!(open[0]["oid"], resting);
    assert_eq!(open[0]["limitPx"], "50000.0");
    assert_eq!(open.as_array().unwrap().len(), 1);

    let frontend = t
        .info(json!({"type": "frontendOpenOrders", "user": user}))
        .await;
    assert_shape(&frontend, "frontendOpenOrders.response.json");
    assert_eq!(frontend[0]["tif"], "Gtc");
    assert_eq!(frontend[0]["cloid"], Value::Null);

    let fills = t.info(json!({"type": "userFills", "user": user})).await;
    assert_shape(&fills, "userFills.response.json");
    assert_eq!(fills[0]["oid"], filled);
    assert_eq!(fills[0]["dir"], "Open Long");
    assert_eq!(fills[0]["crossed"], true);
    assert_eq!(fills[0]["feeToken"], "USDC");
    assert!(fills[0]["hash"].as_str().unwrap().len() == 66);

    let by_time = t
        .info(json!({"type": "userFillsByTime", "user": user, "startTime": 0}))
        .await;
    assert_shape(&by_time, "userFillsByTime.response.json");
    assert_eq!(
        by_time.as_array().unwrap().len(),
        fills.as_array().unwrap().len()
    );

    let history = t
        .info(json!({"type": "historicalOrders", "user": user}))
        .await;
    assert_shape(&history, "historicalOrders.response.json");
    // One row per status change: the IOC order appears as open and as filled.
    let rows_of_filled = history
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["order"]["oid"] == filled)
        .count();
    assert_eq!(rows_of_filled, 2, "{history}");

    let status = t
        .info(json!({"type": "orderStatus", "user": user, "oid": filled}))
        .await;
    assert_shape(&status, "orderStatus.response.json");
    assert_eq!(status["order"]["status"], "filled");
    assert_eq!(status["order"]["order"]["sz"], "0.0");
    assert_eq!(status["order"]["order"]["origSz"], "0.002");
    // Scoped to the user: the same oid under another address is unknown.
    let other = t
        .info(json!({"type": "orderStatus", "user": FF, "oid": filled}))
        .await;
    assert_eq!(other, json!({"status": "unknownOid"}));

    let fees = t.info(json!({"type": "userFees", "user": user})).await;
    assert_shape(&fees, "userFees.response.json");
    assert_eq!(fees["userCrossRate"], "0.00045");
    let limit = t.info(json!({"type": "userRateLimit", "user": user})).await;
    assert_shape(&limit, "userRateLimit.response.json");
    assert!(limit["nRequestsUsed"].as_u64().unwrap() >= 2);
    assert_eq!(
        t.info(json!({"type": "userRole", "user": user})).await,
        json!({"role": "user"})
    );
    let portfolio = t.info(json!({"type": "portfolio", "user": user})).await;
    assert_shape(&portfolio, "portfolio.response.json");
}

// ---------------------------------------------------------------------------------------------
// /exchange
// ---------------------------------------------------------------------------------------------

async fn round_trip(source: Source, seed: u8, seen_first: bool, fund_on_read: bool) {
    let t = start_with(ServerConfig {
        fund_on_read,
        ..config()
    })
    .await;
    let w = Wallet::new(seed, source);
    let user = w.address.as_str();
    if seen_first {
        // What every client does before trading: read its own state. That is how the server
        // learns which of the two candidate signers is the real one.
        let cs = t
            .info(json!({"type": "clearinghouseState", "user": user}))
            .await;
        // With `fund_on_read` the read itself creates the paper account (issue #34); without
        // it the address is only remembered as seen.
        let expected = if fund_on_read { "10000.0" } else { "0.0" };
        assert_eq!(cs["marginSummary"]["accountValue"], expected);
    }

    // updateLeverage
    let r = t
        .exchange(
            &w.l1(json!({"type": "updateLeverage", "asset": 0, "isCross": true, "leverage": 7})),
        )
        .await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    // The account was created for the address that signed, funded with the default balance.
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": user}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "10000.0");
    // An asset id nothing is listed under: mainnet's whole-request text (ccxt issue 28004).
    for action in [
        json!({"type": "updateLeverage", "asset": 91000000, "isCross": true, "leverage": 5}),
        json!({"type": "updateIsolatedMargin", "asset": 91000000, "isBuy": true, "ntli": 1000000}),
    ] {
        let r = t.exchange(&w.l1(action)).await;
        assert_eq!(
            r,
            json!({"status": "err", "response": "Asset 91000000 is out of range."})
        );
    }

    // Market-style IOC: fills against the replayed book.
    let book = t.info(json!({"type": "l2Book", "coin": "BTC"})).await;
    let ask = book["levels"][1][0]["px"].as_str().unwrap().to_string();
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    let filled = &statuses(&r)[0]["filled"];
    assert_eq!(r["response"]["type"], "order");
    assert_eq!(filled["totalSz"], "0.001");
    assert_eq!(
        filled["avgPx"], ask,
        "a small taker buy fills at the best ask"
    );
    assert!(filled["oid"].is_u64());
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": user}))
        .await;
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.001");
    assert_eq!(cs["assetPositions"][0]["position"]["leverage"]["value"], 7);

    // Resting GTC with a cloid.
    let cloid = "0x000000000000000000000000000000ab";
    let mut order = limit(0, true, "50000", "0.001", "Gtc");
    order["c"] = json!(cloid);
    let r = t.exchange(&w.l1(order_action(vec![order]))).await;
    let oid_a = statuses(&r)[0]["resting"]["oid"].as_u64().expect("resting");
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50001", "0.001", "Gtc")])))
        .await;
    let oid_b = statuses(&r)[0]["resting"]["oid"].as_u64().expect("resting");
    let by_cloid = t
        .info(json!({"type": "orderStatus", "user": user, "oid": cloid}))
        .await;
    assert_eq!(by_cloid["order"]["order"]["oid"], oid_a);
    assert_eq!(by_cloid["order"]["order"]["cloid"], cloid);
    assert_eq!(by_cloid["order"]["status"], "open");

    // batchModify (what the Python SDK's modify_order sends): a new oid at the new price.
    let r = t
        .exchange(&w.l1(json!({"type": "batchModify", "modifies": [
            {"oid": oid_b, "order": limit(0, true, "50002", "0.002", "Gtc")}]})))
        .await;
    let oid_c = statuses(&r)[0]["resting"]["oid"].as_u64().expect("resting");
    assert_ne!(oid_c, oid_b);
    // modify (single): `default` on success.
    let r = t
        .exchange(&w.l1(json!({"type": "modify", "oid": oid_c,
            "order": limit(0, true, "50003", "0.002", "Gtc")})))
        .await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    let open = t.info(json!({"type": "openOrders", "user": user})).await;
    let open = open.as_array().unwrap();
    assert_eq!(open.len(), 2, "{open:?}");
    let moved = open
        .iter()
        .find(|o| o["limitPx"] == "50003.0")
        .expect("modified order");
    let oid_d = moved["oid"].as_u64().unwrap();
    assert_eq!(moved["sz"], "0.002");

    // cancel by oid, then again: the documented error, as an object.
    let cancel = json!({"type": "cancel", "cancels": [{"a": 0, "o": oid_d}]});
    let r = t.exchange(&w.l1(cancel.clone())).await;
    assert_eq!(
        r,
        json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}})
    );
    let r = t.exchange(&w.l1(cancel)).await;
    assert_eq!(
        statuses(&r)[0],
        json!({"error": "Order was never placed, already canceled, or filled. asset=0"})
    );
    // cancelByCloid
    let r = t
        .exchange(
            &w.l1(json!({"type": "cancelByCloid", "cancels": [{"asset": 0, "cloid": cloid}]})),
        )
        .await;
    assert_eq!(statuses(&r), &vec![json!("success")]);
    assert_eq!(
        t.info(json!({"type": "openOrders", "user": user})).await,
        json!([])
    );
    let canceled = t
        .info(json!({"type": "orderStatus", "user": user, "oid": oid_a}))
        .await;
    assert_eq!(canceled["order"]["status"], "canceled");

    // Nonce replay: the identical signed request a second time.
    let body = w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")]));
    assert_eq!(t.exchange(&body).await["status"], "ok");
    let replayed = t.exchange(&body).await;
    assert_eq!(replayed["status"], "err", "{replayed}");
    assert!(replayed["response"].as_str().unwrap().contains("nonce"));
    assert_eq!(
        t.info(json!({"type": "openOrders", "user": user}))
            .await
            .as_array()
            .unwrap()
            .len(),
        1,
        "the replayed order was not placed twice"
    );
}

#[tokio::test]
async fn signed_round_trip_testnet_source() {
    // The official Python SDK pointed at a custom URL: source "b", account created on first use.
    round_trip(Source::Testnet, 2, false, true).await;
}

#[tokio::test]
async fn signed_round_trip_mainnet_source() {
    // ccxt / nktkas: source "a". The address is known from its own /info request, which funds
    // it.
    round_trip(Source::Mainnet, 3, true, true).await;
}

#[tokio::test]
async fn signed_round_trip_mainnet_source_seen_without_funding() {
    // As above with `fund_on_read` off: the read only marks the address as seen, and that is
    // what picks the mainnet candidate when the account is created on first use.
    round_trip(Source::Mainnet, 4, true, false).await;
}

#[tokio::test]
async fn default_latency_delays_the_reply() {
    let mut cfg = config();
    cfg.latency_ms = Some(200);
    let t = start_with(cfg).await;
    let w = Wallet::new(4, Source::Testnet);
    let started = std::time::Instant::now();
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object());
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn agent_wallet_trades_for_its_master() {
    let t = start().await;
    let master = Wallet::new(5, Source::Testnet);
    let agent = Wallet::new(6, Source::Testnet);

    // The master approves the agent with a user-signed action, as the SDK's approve_agent does.
    let n = nonce();
    let approve = json!({
        "type": "approveAgent",
        "hyperliquidChain": "Testnet",
        "signatureChainId": "0x66eee",
        "agentAddress": agent.address,
        "agentName": "bot",
        "nonce": n,
    });
    let r = t.exchange(&master.user_signed(approve, n)).await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));

    let agents = t
        .info(json!({"type": "extraAgents", "user": master.address}))
        .await;
    assert_shape(&agents, "extraAgents.response.json");
    assert_eq!(agents[0]["address"], agent.address);
    assert_eq!(agents[0]["name"], "bot");
    let now_ms = nonce();
    assert!(
        agents[0]["validUntil"].as_u64().unwrap() > now_ms,
        "validUntil is in ms, in the future"
    );
    let role = t
        .info(json!({"type": "userRole", "user": agent.address}))
        .await;
    assert_shape(&role, "userRole__agent.response.json");
    assert_eq!(role["data"]["user"], master.address);

    // The agent signs; the master's account trades.
    let r = t
        .exchange(&agent.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": master.address}))
        .await;
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.001");
    // The agent's own address stays an empty account (nofx requires <= 100 there).
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": agent.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "0.0");

    // An agent cannot sign user-signed actions.
    let n = nonce();
    let approve = json!({
        "type": "approveAgent", "hyperliquidChain": "Testnet", "signatureChainId": "0x66eee",
        "agentAddress": Wallet::new(7, Source::Testnet).address, "nonce": n,
    });
    let r = t.exchange(&agent.user_signed(approve, n)).await;
    assert_eq!(r["status"], "err");

    // The node's refusals for a 17-character name and for the master itself.
    for (address, name, want) in [
        (
            Wallet::new(9, Source::Testnet).address,
            "seventeen-chars-x",
            "Extra agent name must be between 1 and 16 characters long.",
        ),
        (
            master.address.clone(),
            "self",
            "Cannot use existing user address as agent",
        ),
    ] {
        let n = nonce();
        let approve = json!({
            "type": "approveAgent", "hyperliquidChain": "Testnet", "signatureChainId": "0x66eee",
            "agentAddress": address, "agentName": name, "nonce": n,
        });
        let r = t.exchange(&master.user_signed(approve, n)).await;
        assert_eq!(r, json!({"status": "err", "response": want}));
    }

    // An agent registered through the admin API works the same way.
    let other = Wallet::new(8, Source::Mainnet);
    let r = t
        .post(
            "/shadowbook/agents",
            &json!({"master": master.address, "agent": other.address, "name": "ops"}),
        )
        .await;
    assert_eq!(r.0, 200, "{}", r.1);
    let r = t
        .exchange(&other.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": master.address}))
        .await;
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.002");
}

#[tokio::test]
async fn canonical_key_order_is_tried_after_the_received_one() {
    let t = start().await;
    let w = Wallet::new(9, Source::Testnet);
    // Make the account known.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    assert!(statuses(&r)[0]["resting"].is_object());
    // Signed over the canonical key order but posted with another one.
    let canonical = order_action(vec![limit(0, true, "50010", "0.001", "Gtc")]);
    let mut body = w.l1(canonical);
    body["action"] = json!({
        "grouping": "na",
        "orders": [{"t": {"limit": {"tif": "Gtc"}}, "r": false, "s": "0.001", "p": "50010", "b": true, "a": 0}],
        "type": "order",
    });
    let r = t.exchange(&body).await;
    assert!(statuses(&r)[0]["resting"].is_object(), "{r}");
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(
        open.as_array().unwrap().len(),
        2,
        "both orders belong to the same account"
    );
}

#[tokio::test]
async fn exchange_rejections_and_paper_mode_answers() {
    let t = start().await;
    let w = Wallet::new(10, Source::Testnet);

    // Malformed envelopes: mainnet's extractor statuses.
    let (status, body) = t
        .post("/exchange", &json!({"action": {"type": "order"}}))
        .await;
    assert_eq!((status, body.as_str()), (422, Some(sb_server::info::E422)));
    let r = t
        .http
        .post(format!("{}/exchange", t.base))
        .header("content-type", "application/json")
        .body("{bad")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    // A known action type with a missing field is a 422 too.
    let (status, _) = t
        .post(
            "/exchange",
            &w.l1(json!({"type": "updateLeverage", "asset": 0})),
        )
        .await;
    assert_eq!(status, 422);

    // Per-order errors are objects, one per order, in order.
    let trigger = json!({"a": 0, "b": false, "p": "50000", "s": "0.001", "r": true,
        "t": {"trigger": {"isMarket": true, "triggerPx": "50000", "tpsl": "sl"}}});
    let r = t
        .exchange(&w.l1(order_action(vec![
            limit(0, true, "50000", "0.0001", "Gtc"),
            limit(0, true, "50000.5", "0.001", "Gtc"),
            limit(0, true, "50000", "0.001", "Gtc"),
            trigger,
            limit(4242, true, "50000", "0.001", "Gtc"),
        ])))
        .await;
    let st = statuses(&r);
    assert_eq!(st.len(), 5);
    assert_eq!(
        st[0],
        json!({"error": "Order must have minimum value of $10. asset=0"})
    );
    assert_eq!(
        st[1],
        json!({"error": "Price must be divisible by tick size."})
    );
    assert!(st[2]["resting"]["oid"].is_u64());
    assert!(
        st[3]["error"].is_string(),
        "a reduce-only stop with no position is an object error: {}",
        st[3]
    );
    assert!(st[4]["error"].is_string(), "unknown asset: {}", st[4]);

    // A coin the recording has no book for: refused, not filled on nothing.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(1, true, "2000", "0.01", "Ioc")])))
        .await;
    assert_eq!(r["status"], "err");
    assert!(
        r["response"]
            .as_str()
            .unwrap()
            .contains("no live market data for ETH"),
        "{r}"
    );

    // Paper mode and unsupported actions answer with a displayable error.
    let n = nonce();
    let transfer = json!({"type": "usdSend", "hyperliquidChain": "Testnet",
        "signatureChainId": "0x66eee", "destination": "0x0000000000000000000000000000000000000001",
        "amount": "10", "time": n});
    let r = t.exchange(&w.user_signed(transfer, n)).await;
    assert_eq!(r["status"], "err");
    assert!(
        r["response"].as_str().unwrap().contains("paper exchange"),
        "{r}"
    );
    // An unknown action type is a wire-type error on Hyperliquid (testnet capture 25).
    let (status, r) = t
        .post(
            "/exchange",
            &w.l1(json!({"type": "someFutureAction", "x": 1})),
        )
        .await;
    assert_eq!((status, r), (422, json!(sb_server::info::E422)));
    let r = t
        .exchange(
            &w.l1(json!({"type": "updateIsolatedMargin", "asset": 0, "isBuy": true, "ntli": 1})),
        )
        .await;
    assert_eq!(r["status"], "err");

    // expiresAfter in the past.
    let n = nonce();
    let body = w.l1_with(
        order_action(vec![limit(0, true, "50000", "0.001", "Gtc")]),
        n,
        Some(n - 60_000),
    );
    let r = t.exchange(&body).await;
    assert_eq!(r["status"], "err");
    assert!(r["response"].as_str().unwrap().contains("expire"), "{r}");
    // ... and in the future: accepted, and part of the hash.
    let n = nonce();
    let body = w.l1_with(
        order_action(vec![limit(0, true, "50000", "0.001", "Gtc")]),
        n,
        Some(n + 60_000),
    );
    assert!(statuses(&t.exchange(&body).await)[0]["resting"].is_object());

    // scheduleCancel, setReferrer, noop.
    for action in [
        json!({"type": "setReferrer", "code": "CCXT1"}),
        json!({"type": "noop"}),
        json!({"type": "scheduleCancel", "time": nonce() + 60_000}),
        json!({"type": "scheduleCancel"}),
    ] {
        let r = t.exchange(&w.l1(action.clone())).await;
        assert_eq!(
            r,
            json!({"status": "ok", "response": {"type": "default"}}),
            "{action}"
        );
    }
    let referral = t.info(json!({"type": "referral", "user": w.address})).await;
    assert_eq!(referral["referredBy"]["code"], "CCXT1");
}

/// Referral codes, referrers, rewards and display names answer with the node's texts
/// (`exchange.md` 11.13).
#[tokio::test]
async fn referral_codes_need_volume_and_refuse_repeats() {
    let t = start().await;
    let w = Wallet::new(81, Source::Testnet);
    let friend = Wallet::new(82, Source::Testnet);
    let e = |s: &str| json!({"status": "err", "response": s});
    let ok = json!({"status": "ok", "response": {"type": "default"}});
    let register = |code: &str| json!({"type": "registerReferrer", "code": code});

    assert_eq!(
        t.exchange(&w.l1(register("PAPERW"))).await,
        e("Cannot generate referral code until enough volume traded")
    );
    let referral = t.info(json!({"type": "referral", "user": w.address})).await;
    assert_eq!(referral["referrerState"]["stage"], "needToTrade");
    // $11,800 of volume: 0.1 BTC bought and sold at about 59,000.
    for buy in [true, false] {
        let px = if buy { "65000" } else { "53000" };
        let r = t
            .exchange(&w.l1(order_action(vec![limit(0, buy, px, "0.1", "Ioc")])))
            .await;
        assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    }
    let referral = t.info(json!({"type": "referral", "user": w.address})).await;
    assert_eq!(
        referral["referrerState"],
        json!({"stage": "needToCreateCode"})
    );
    assert_ne!(referral["cumVlm"], "0.0");
    assert_eq!(
        t.exchange(&w.l1(register("ABCDEFGHIJKLMNOPQRSTU"))).await,
        e("Referral code too long")
    );
    assert_eq!(t.exchange(&w.l1(register("PAPERW"))).await, ok);
    assert_eq!(
        t.exchange(&w.l1(register("PAPERW2"))).await,
        e("Referral code already registered for this user")
    );
    assert_eq!(
        t.exchange(&w.l1(json!({"type": "setReferrer", "code": "PAPERW"})))
            .await,
        e("Cannot self-refer")
    );
    let r = t
        .exchange(&friend.l1(json!({"type": "setReferrer", "code": "PAPERW"})))
        .await;
    assert_eq!(r, ok);
    assert_eq!(
        t.exchange(&friend.l1(json!({"type": "setReferrer", "code": "OTHER"})))
            .await,
        e("Referrer already set")
    );
    let referral = t
        .info(json!({"type": "referral", "user": friend.address}))
        .await;
    assert_eq!(referral["referredBy"]["referrer"], w.address);
    let referral = t.info(json!({"type": "referral", "user": w.address})).await;
    assert_eq!(referral["referrerState"]["stage"], "ready");
    assert_eq!(referral["referrerState"]["data"]["code"], "PAPERW");
    assert_eq!(referral["referrerState"]["data"]["nReferrals"], 1);

    assert_eq!(
        t.exchange(&w.l1(json!({"type": "claimRewards"}))).await,
        e("No rewards to claim")
    );
    assert_eq!(
        t.exchange(&w.l1(json!({"type": "setDisplayName", "displayName": "a".repeat(21)})))
            .await,
        e("User display name too long")
    );
}

#[tokio::test]
async fn builder_fields_are_accepted_unless_strict() {
    let builder = "0x891dc6f05ad47a3c1a05da55e7a7517971faaf0d";
    let with_builder = || {
        let mut a = order_action(vec![limit(0, true, "60000", "0.001", "Ioc")]);
        a["builder"] = json!({"b": builder, "f": 50});
        a
    };

    // Default: nofx's unapproved builder is accepted and its fee charged.
    let t = start().await;
    let w = Wallet::new(11, Source::Testnet);
    let r = t.exchange(&w.l1(with_builder())).await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let fills = t
        .info(json!({"type": "userFills", "user": w.address}))
        .await;
    assert!(fills[0]["builderFee"].is_string(), "{fills}");
    // As on mainnet, `fee` is the whole charge: the 4.5 bp taker fee plus the builder's 5 bp
    // (f is in tenths of a basis point), with `builderFee` repeating the builder's share.
    let d = |v: &Value| {
        v.as_str()
            .unwrap()
            .parse::<rust_decimal::Decimal>()
            .unwrap()
    };
    let ntl = d(&fills[0]["px"]) * d(&fills[0]["sz"]);
    let builder_fee = d(&fills[0]["builderFee"]);
    assert_eq!(
        builder_fee,
        (ntl * "0.0005".parse::<rust_decimal::Decimal>().unwrap()).trunc_with_scale(6)
    );
    assert_eq!(
        d(&fills[0]["fee"]),
        (ntl * "0.00045".parse::<rust_decimal::Decimal>().unwrap()).trunc_with_scale(6)
            + builder_fee,
        "{fills}"
    );
    // Key order as on mainnet: `builderFee` right after `fee`.
    let raw = t
        .http
        .post(format!("{}/info", t.base))
        .json(&json!({"type": "userFills", "user": w.address}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        raw.contains(r#"","builderFee":""#)
            && raw.contains(r#"","tid":"#)
            && raw.find("\"builderFee\"") < raw.find("\"tid\""),
        "{raw}"
    );
    // The account paid exactly that.
    let ch = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    let upnl = d(&ch["assetPositions"][0]["position"]["unrealizedPnl"]);
    assert_eq!(
        d(&ch["marginSummary"]["accountValue"]),
        rust_decimal::Decimal::from(10_000) + upnl - d(&fills[0]["fee"]),
        "{ch}"
    );
    assert_eq!(
        t.info(json!({"type": "maxBuilderFee", "user": w.address, "builder": builder}))
            .await,
        json!(0)
    );

    // Strict: rejected until approved.
    let mut cfg = config();
    cfg.strict_builder = true;
    let t = start_with(cfg).await;
    let r = t.exchange(&w.l1(with_builder())).await;
    assert_eq!(r["status"], "err");
    assert!(
        r["response"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("builder fee has not been approved"),
        "{r}"
    );
    let n = nonce();
    let approve = json!({"type": "approveBuilderFee", "hyperliquidChain": "Testnet",
        "signatureChainId": "0x66eee", "maxFeeRate": "0.05%", "builder": builder, "nonce": n});
    let r = t.exchange(&w.user_signed(approve, n)).await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    assert_eq!(
        t.info(json!({"type": "maxBuilderFee", "user": w.address, "builder": builder}))
            .await,
        json!(50)
    );
    assert_eq!(
        t.info(json!({"type": "approvedBuilders", "user": w.address}))
            .await,
        json!([builder.to_lowercase()])
    );
    let r = t.exchange(&w.l1(with_builder())).await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");

    // Above the 1% spot cap, and an eleventh active builder (docs: "a maximum of 10 active
    // builder code approvals"); a max fee of 0 removes one (the node's texts).
    let approve = |rate: &str, b: String| {
        let n = nonce();
        let a = json!({"type": "approveBuilderFee", "hyperliquidChain": "Testnet",
            "signatureChainId": "0x66eee", "maxFeeRate": rate, "builder": b, "nonce": n});
        w.user_signed(a, n)
    };
    let e = |s: &str| json!({"status": "err", "response": s});
    let ok = json!({"status": "ok", "response": {"type": "default"}});
    assert_eq!(
        t.exchange(&approve("1.001%", builder.into())).await,
        e("Builder fee is too high.")
    );
    let others: Vec<String> = (1..=10).map(|i| format!("0x{i:040x}")).collect();
    for b in &others[..9] {
        assert_eq!(t.exchange(&approve("0.01%", b.clone())).await, ok);
    }
    assert_eq!(
        t.exchange(&approve("0.01%", others[9].clone())).await,
        e("Too many builders approved. Remove a builder by calling approve with max fee of 0.")
    );
    assert_eq!(t.exchange(&approve("0%", others[0].clone())).await, ok);
    assert_eq!(t.exchange(&approve("0.01%", others[9].clone())).await, ok);
    // An order's fee above the 0.1% perp cap, though the user approved 1% (the spot cap).
    assert_eq!(t.exchange(&approve("1%", builder.into())).await, ok);
    let mut a = with_builder();
    a["builder"]["f"] = json!(101);
    let r = t.exchange(&w.l1(a)).await;
    assert_eq!(statuses(&r)[0]["error"], "Builder fee is too high.", "{r}");
}

#[tokio::test]
async fn auto_create_can_be_turned_off() {
    let mut cfg = config();
    cfg.auto_create = false;
    let t = start_with(cfg).await;
    let w = Wallet::new(12, Source::Testnet);
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert_eq!(
        r,
        json!({"status": "err", "response": format!("User or API Wallet {} does not exist.", w.address)})
    );
    // Created by the operator, with a chosen balance: now it trades.
    let (status, row) = t
        .post(
            "/shadowbook/accounts",
            &json!({"address": w.address, "balance": "2500"}),
        )
        .await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["accountValue"], "2500.0");
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
}

// ---------------------------------------------------------------------------------------------
// websocket
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn websocket_acks_heartbeat_and_errors() {
    let t = start().await;
    let mut ws = t.ws().await;

    // Normalised echo, byte for byte, then the snapshot.
    ws.send(json!({"method": "subscribe", "subscription": {"type": "l2Book", "coin": "BTC"}}))
        .await;
    assert_eq!(
        ws.next_text().await,
        r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"l2Book","coin":"BTC","nSigFigs":null,"mantissa":null,"fast":false}}}"#
    );
    let book = ws.next().await;
    assert_eq!(book["channel"], "l2Book");
    assert_eq!(book["data"]["coin"], "BTC");
    assert!(book["data"].get("fast").is_none());
    assert!(book["data"]["levels"][0][0]["n"].as_u64().unwrap() >= 1);

    // Address lower-cased, defaults added; the snapshot has isSnapshot first.
    let upper = format!("0x{}", "AB".repeat(20));
    ws.send(json!({"method": "subscribe", "subscription": {"type": "userFills", "user": upper}}))
        .await;
    assert_eq!(
        ws.next_text().await,
        format!(
            r#"{{"channel":"subscriptionResponse","data":{{"method":"subscribe","subscription":{{"type":"userFills","user":"0x{}","aggregateByTime":false}}}}}}"#,
            "ab".repeat(20)
        )
    );
    assert_eq!(
        ws.next_text().await,
        format!(
            r#"{{"channel":"userFills","data":{{"isSnapshot":true,"user":"0x{}","fills":[]}}}}"#,
            "ab".repeat(20)
        )
    );

    // `user` is an alias of `userEvents`; subscribing to both is a duplicate.
    ws.send(json!({"method": "subscribe", "subscription": {"type": "user", "user": FF}}))
        .await;
    assert_eq!(
        ws.next_text().await,
        format!(
            r#"{{"channel":"subscriptionResponse","data":{{"method":"subscribe","subscription":{{"type":"userEvents","user":"{FF}"}}}}}}"#
        )
    );
    ws.send(json!({"method": "subscribe", "subscription": {"type": "userEvents", "user": FF}}))
        .await;
    assert_eq!(
        ws.next_text().await,
        format!(
            r#"{{"channel":"error","data":"Already subscribed: {{\"type\":\"userEvents\",\"user\":\"{FF}\"}}"}}"#
        )
    );

    // Key order of the echo is the server's, unknown keys are dropped, no dex key is added.
    ws.send(json!({"method": "subscribe", "subscription": {"type": "candle", "coin": "BTC", "interval": "1m"}})).await;
    assert_eq!(
        ws.next_on("subscriptionResponse").await["data"]["subscription"].to_string(),
        r#"{"type":"candle","interval":"1m","coin":"BTC"}"#
    );
    ws.send(json!({"method": "subscribe", "subscription": {"type": "allMids", "extra": true}}))
        .await;
    assert_eq!(
        ws.next_on("subscriptionResponse").await["data"]["subscription"].to_string(),
        r#"{"type":"allMids"}"#
    );
    ws.send(
        json!({"method": "subscribe", "subscription": {"type": "clearinghouseState", "user": FF}}),
    )
    .await;
    assert_eq!(
        ws.next_on("subscriptionResponse").await["data"]["subscription"].to_string(),
        format!(r#"{{"type":"clearinghouseState","dex":"","user":"{FF}"}}"#)
    );
    let cs = ws.next_on("clearinghouseState").await;
    assert_eq!(cs["data"]["user"], FF);
    // The subscription funded the address (`fund_on_read`, issue #34).
    assert_eq!(cs["data"]["clearinghouseState"]["withdrawable"], "10000.0");

    // Heartbeat: extra keys are ignored, the pong has no data key.
    ws.send_text(r#"{"method":"ping","id":5}"#).await;
    assert_eq!(
        ws.next_on("pong").await.to_string(),
        r#"{"channel":"pong"}"#
    );

    // Unsubscribe: ack, then the documented error for a second one.
    let unsub = json!({"method": "unsubscribe", "subscription": {"type": "user", "user": FF}});
    ws.send(unsub.clone()).await;
    let ack = ws.next_on("subscriptionResponse").await;
    assert_eq!(ack["data"]["method"], "unsubscribe");
    assert_eq!(ack["data"]["subscription"]["type"], "userEvents");
    ws.send(unsub).await;
    assert_eq!(
        ws.next_on("error").await["data"],
        format!(r#"Already unsubscribed: {{"type":"userEvents","user":"{FF}"}}"#)
    );

    // Parse errors echo the client's bytes verbatim.
    ws.send_text("not json at all").await;
    assert_eq!(
        ws.next_on("error").await["data"],
        "Error parsing JSON into valid websocket request: not json at all"
    );
    let bad = r#"{"method":"subscribe","subscription":{"type":"notAChannel"}}"#;
    ws.send_text(bad).await;
    assert_eq!(
        ws.next_on("error").await["data"],
        format!("Error parsing JSON into valid websocket request: {bad}")
    );
    // A bad market subscription gets an error frame by default (mainnet drops the connection).
    ws.send(json!({"method": "subscribe", "subscription": {"type": "trades", "coin": "NOTACOIN"}}))
        .await;
    assert_eq!(
        ws.next_on("error").await["data"],
        r#"Invalid subscription {"type":"trades","coin":"NOTACOIN"}"#
    );
    // The connection is still usable.
    ws.send_text(r#"{"method":"ping"}"#).await;
    ws.next_on("pong").await;
}

#[tokio::test]
async fn websocket_can_drop_on_bad_subscription_like_mainnet() {
    let mut cfg = config();
    cfg.ws_drop_on_bad_subscription = true;
    let t = start_with(cfg).await;
    let mut ws = t.ws().await;
    ws.send(json!({"method": "subscribe", "subscription": {"type": "bbo", "coin": "NOTACOIN"}}))
        .await;
    use futures_util::StreamExt;
    let next = tokio::time::timeout(Duration::from_secs(10), ws.socket.next())
        .await
        .unwrap();
    assert!(
        !matches!(
            next,
            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(_)))
        ),
        "no frame is sent before the drop: {next:?}"
    );
}

#[tokio::test]
async fn websocket_user_channels_follow_a_fill() {
    let t = start().await;
    let w = Wallet::new(13, Source::Testnet);
    let user = w.address.clone();
    let mut ws = t.ws().await;
    for ty in ["orderUpdates", "userFills", "user", "openOrders"] {
        ws.send(json!({"method": "subscribe", "subscription": {"type": ty, "user": user}}))
            .await;
    }
    // Acks and snapshots: userFills snapshot, openOrders snapshot (empty).
    let snapshot = ws.next_on("userFills").await;
    assert_eq!(snapshot["data"]["isSnapshot"], true);
    let open = ws.next_on("openOrders").await;
    assert_eq!(open["data"], json!({"dex": "", "user": user, "orders": []}));

    let mut order = limit(0, true, "60000", "0.001", "Ioc");
    order["c"] = json!("0x000000000000000000000000000000cd");
    let r = t.exchange(&w.l1(order_action(vec![order]))).await;
    let oid = statuses(&r)[0]["filled"]["oid"].as_u64().unwrap();

    let mut updates = Vec::new();
    let mut fills = None;
    let mut user_event = None;
    while updates.len() < 2 || fills.is_none() || user_event.is_none() {
        let frame = ws.next().await;
        match frame["channel"].as_str().unwrap() {
            "orderUpdates" => updates.extend(frame["data"].as_array().unwrap().clone()),
            "userFills" => fills = Some(frame),
            "user" => user_event = Some(frame),
            _ => {}
        }
    }
    // orderUpdates: open then filled, basic order shape with the cloid last.
    assert_eq!(updates[0]["status"], "open");
    assert_eq!(updates[1]["status"], "filled");
    assert_eq!(updates[1]["order"]["oid"], oid);
    assert_eq!(updates[1]["order"]["sz"], "0.0");
    let keys: Vec<&String> = updates[0]["order"].as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "coin",
            "side",
            "limitPx",
            "sz",
            "oid",
            "timestamp",
            "origSz",
            "cloid"
        ]
    );
    let keys: Vec<&String> = updates[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["order", "status", "statusTimestamp"]);

    // userFills: a streamed frame has no isSnapshot key at all.
    let fills = fills.unwrap();
    assert!(fills["data"].get("isSnapshot").is_none(), "{fills}");
    assert_eq!(fills["data"]["user"], user);
    let fill = &fills["data"]["fills"][0];
    let keys: Vec<&String> = fill.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "coin",
            "px",
            "sz",
            "side",
            "time",
            "startPosition",
            "dir",
            "closedPnl",
            "hash",
            "oid",
            "crossed",
            "fee",
            "tid",
            "cloid",
            "feeToken",
            "twapId"
        ]
    );
    assert_eq!(fill["oid"], oid);
    assert_eq!(fill["dir"], "Open Long");
    assert_eq!(fill["twapId"], Value::Null);
    // The `user` channel carries the same fill under a single `fills` key.
    let event = user_event.unwrap();
    assert_eq!(event["data"]["fills"][0], *fill);
    assert_eq!(event["data"].as_object().unwrap().len(), 1);

    // A resting order shows up on the openOrders stream in the frontend shape.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    let resting = statuses(&r)[0]["resting"]["oid"].as_u64().unwrap();
    loop {
        let frame = ws.next_on("openOrders").await;
        let orders = frame["data"]["orders"].as_array().unwrap();
        if let Some(o) = orders.iter().find(|o| o["oid"] == resting) {
            assert_eq!(o.as_object().unwrap().len(), 16);
            assert_eq!(o["cloid"], Value::Null);
            break;
        }
    }
}

#[tokio::test]
async fn websocket_market_channels_and_post() {
    let mut cfg = config();
    cfg.ws_all_mids_interval_ms = 300;
    let t = start_with(cfg).await;
    let mut ws = t.ws().await;

    // trades: the snapshot holds the most recent trades, oldest first, with both users.
    ws.send(json!({"method": "subscribe", "subscription": {"type": "trades", "coin": "BTC"}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    let trades = ws.next_on("trades").await;
    let rows = trades["data"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.len() <= 30);
    let keys: Vec<&String> = rows[0].as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["coin", "side", "px", "sz", "time", "hash", "tid", "users"]
    );
    assert!(
        rows.windows(2)
            .all(|w| w[0]["time"].as_u64() <= w[1]["time"].as_u64())
    );

    // fast l2Book: five levels and the fast key, echoed with fast:true.
    ws.send(json!({"method": "subscribe", "subscription": {"type": "l2Book", "coin": "BTC", "fast": true}})).await;
    assert_eq!(
        ws.next_on("subscriptionResponse").await["data"]["subscription"]["fast"],
        true
    );
    let book = ws.next_on("l2Book").await;
    assert_eq!(book["data"]["levels"][0].as_array().unwrap().len(), 5);
    assert_eq!(book["data"]["fast"], true);

    // activeAssetCtx: snapshot at once, then about once a second.
    ws.send(
        json!({"method": "subscribe", "subscription": {"type": "activeAssetCtx", "coin": "BTC"}}),
    )
    .await;
    let ctx = ws.next_on("activeAssetCtx").await;
    assert_eq!(ctx["data"]["coin"], "BTC");
    assert!(ctx["data"]["ctx"]["markPx"].as_str().unwrap().contains('.'));
    let again = ws.next_on("activeAssetCtx").await;
    assert_eq!(again["data"]["coin"], "BTC");
    // An unknown coin gets mainnet's own error frame for this channel.
    ws.send(
        json!({"method": "subscribe", "subscription": {"type": "activeAssetCtx", "coin": "btc"}}),
    )
    .await;
    assert_eq!(
        ws.next_on("error").await["data"],
        r#"Invalid subscription {"type":"activeAssetCtx","coin":"btc"}"#
    );

    // allMids: no snapshot, pushed on its interval; no dex key without a dex.
    ws.send(json!({"method": "subscribe", "subscription": {"type": "allMids"}}))
        .await;
    let mids = ws.next_on("allMids").await;
    assert!(mids["data"]["mids"]["BTC"].is_string());
    assert!(mids["data"].get("dex").is_none());

    // post info: the HTTP body wrapped with the request's type.
    ws.send(json!({"method": "post", "id": 7, "request": {"type": "info", "payload": {"type": "openOrders", "user": FF}}})).await;
    assert_eq!(
        ws.next_on("post").await.to_string(),
        r#"{"channel":"post","data":{"id":7,"response":{"type":"info","payload":{"type":"openOrders","data":[]}}}}"#
    );
    // A server-side failure mirrors the HTTP status line.
    ws.send(json!({"method": "post", "id": 8, "request": {"type": "info", "payload": {"type": "l2Book", "coin": "NOPE"}}})).await;
    assert_eq!(
        ws.next_on("post").await["data"],
        json!({"id": 8, "response": {"type": "error", "payload": "500 Internal Server Error"}})
    );
    // A malformed post is a parse error with no post response.
    let bad = r#"{"method":"post","id":"x","request":{"type":"info","payload":{"type":"meta"}}}"#;
    ws.send_text(bad).await;
    assert_eq!(
        ws.next_on("error").await["data"],
        format!("Error parsing JSON into valid websocket request: {bad}")
    );
    // post action: the same handler as HTTP, so the order really is placed.
    let w = Wallet::new(14, Source::Mainnet);
    t.info(json!({"type": "openOrders", "user": w.address}))
        .await;
    let body = w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")]));
    ws.send(json!({"method": "post", "id": 9, "request": {"type": "action", "payload": body}}))
        .await;
    let reply = ws.next_on("post").await;
    assert_eq!(reply["data"]["id"], 9);
    assert_eq!(reply["data"]["response"]["type"], "action");
    let payload = &reply["data"]["response"]["payload"];
    assert!(statuses(payload)[0]["resting"]["oid"].is_u64(), "{reply}");
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(open.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn websocket_idle_rule() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let mut cfg = config();
    cfg.ws_idle_timeout_ms = 800;
    let t = start_with(cfg).await;

    // Nothing sent: closed with 1000 / Inactive after the timeout.
    let mut ws = t.ws().await;
    let started = std::time::Instant::now();
    let close = tokio::time::timeout(Duration::from_secs(5), ws.socket.next())
        .await
        .unwrap();
    let elapsed = started.elapsed();
    match close {
        Some(Ok(Message::Close(Some(frame)))) => {
            assert_eq!(u16::from(frame.code), 1000);
            assert_eq!(frame.reason.as_str(), "Inactive");
        }
        other => panic!("expected a close frame, got {other:?}"),
    }
    assert!(elapsed >= Duration::from_millis(750), "{elapsed:?}");

    // A subscribe ack and an empty snapshot do not count as activity; a pong does.
    let mut ws = t.ws().await;
    let started = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(400)).await;
    ws.send(json!({"method": "subscribe", "subscription": {"type": "userFills", "user": FF}}))
        .await;
    ws.next_on("userFills").await;
    ws.send_text(r#"{"method":"ping"}"#).await;
    ws.next_on("pong").await;
    let pong_at = started.elapsed();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.socket.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Close(_))) | None => break,
            Some(Ok(_)) => {}
            Some(Err(e)) => panic!("{e}"),
        }
    }
    let closed_after_pong = started.elapsed() - pong_at;
    assert!(
        closed_after_pong >= Duration::from_millis(750),
        "the pong restarted the timer: {closed_after_pong:?}"
    );
    assert!(
        closed_after_pong < Duration::from_millis(2500),
        "{closed_after_pong:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// admin and persistence
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn admin_api() {
    let t = start().await;
    let health = t.get("/shadowbook/health").await;
    assert_eq!(health["status"], "ok");
    assert_eq!(health["feed"]["mode"], "replay");
    assert!(health["engine"]["timeMs"].as_u64().unwrap() > 0);
    let cfg = t.get("/shadowbook/config").await;
    assert_eq!(cfg["latency_ms"], 20);
    assert_eq!(cfg["auto_create"], true);

    let addr = format!("0x{}", "12".repeat(20));
    let (status, row) = t
        .post(
            "/shadowbook/accounts",
            &json!({"address": addr, "balance": 500}),
        )
        .await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["accountValue"], "500.0");
    let (status, row) = t
        .post(
            &format!("/shadowbook/accounts/{addr}/fund"),
            &json!({"amount": "250.5"}),
        )
        .await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["accountValue"], "750.5");
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": addr}))
        .await;
    assert_eq!(cs["withdrawable"], "750.5");
    let list = t.get("/shadowbook/accounts").await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|a| a["address"] == addr)
    );

    let (status, body) = t
        .post("/shadowbook/accounts", &json!({"address": "0x12"}))
        .await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = t
        .post(
            &format!("/shadowbook/accounts/{addr}/fund"),
            &json!({"amount": "-5"}),
        )
        .await;
    assert_eq!(status, 400);

    // The event stream reports what the engine does, as JSON lines.
    let mut events = t
        .http
        .get(format!("{}/shadowbook/events", t.base))
        .send()
        .await
        .unwrap();
    assert_eq!(
        events.headers().get("content-type").unwrap(),
        "application/x-ndjson"
    );
    let w = Wallet::new(15, Source::Testnet);
    let r = t
        .exchange(&w.l1(order_action(vec![
            limit(0, true, "60000", "0.001", "Ioc"),
            limit(0, true, "50000", "0.001", "Gtc"),
        ])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object());
    let mut text = String::new();
    while !text.contains("\"Fill\"") {
        let chunk = tokio::time::timeout(Duration::from_secs(5), events.chunk())
            .await
            .expect("an event within 5 s")
            .unwrap()
            .expect("stream open");
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    for line in text.lines() {
        let v: Value = serde_json::from_str(line).expect("each line is JSON");
        assert!(v["timeMs"].is_u64() && v["effect"].is_object(), "{line}");
    }

    // Reset: open orders canceled, position and history gone, balance as asked.
    let (status, row) = t
        .post(
            &format!("/shadowbook/accounts/{}/reset", w.address),
            &json!({"balance": "1000"}),
        )
        .await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["accountValue"], "1000.0");
    assert_eq!(row["positions"], 0);
    assert_eq!(row["openOrders"], 0);
    assert_eq!(
        t.info(json!({"type": "userFills", "user": w.address}))
            .await,
        json!([])
    );
    assert_eq!(
        t.info(json!({"type": "openOrders", "user": w.address}))
            .await,
        json!([])
    );
}

#[tokio::test]
async fn state_survives_a_restart() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "snapshot-{}-{}",
        std::process::id(),
        nonce()
    ));
    let mut cfg = config();
    cfg.data_dir = Some(dir.clone());
    let w = Wallet::new(16, Source::Testnet);
    let agent = Wallet::new(17, Source::Testnet);

    let t = start_with(cfg.clone()).await;
    let r = t
        .exchange(&w.l1(order_action(vec![
            limit(0, true, "60000", "0.001", "Ioc"),
            limit(0, true, "50000", "0.001", "Gtc"),
        ])))
        .await;
    let resting = statuses(&r)[1]["resting"]["oid"].as_u64().unwrap();
    let (status, _) = t
        .post(
            "/shadowbook/agents",
            &json!({"master": w.address, "agent": agent.address, "name": "bot"}),
        )
        .await;
    assert_eq!(status, 200);
    let used = w.l1(json!({"type": "noop"}));
    assert_eq!(t.exchange(&used).await["status"], "ok");
    let before = t
        .info(json!({"type": "userFills", "user": w.address}))
        .await;
    t.server
        .shutdown()
        .await
        .expect("shutdown writes the snapshot");
    assert!(dir.join("snapshot.json").exists());

    // A different starting balance on restart applies to new accounts, not to restored ones.
    cfg.starting_balance = rust_decimal::Decimal::from(777);
    let t = start_with(cfg).await;
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(open[0]["oid"], resting);
    assert_eq!(
        t.info(json!({"type": "userFills", "user": w.address}))
            .await,
        before
    );
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.001");
    let agents = t
        .info(json!({"type": "extraAgents", "user": w.address}))
        .await;
    assert_eq!(agents[0]["address"], agent.address);
    // Nonces are part of the snapshot: the old request cannot be replayed after a restart.
    assert_eq!(t.exchange(&used).await["status"], "err");
    // The agent still resolves to its master and new oids do not collide.
    let r = t
        .exchange(&agent.l1(order_action(vec![limit(0, true, "50001", "0.001", "Gtc")])))
        .await;
    let next = statuses(&r)[0]["resting"]["oid"].as_u64().unwrap();
    assert!(next > resting);
    let fresh = Wallet::new(18, Source::Testnet);
    t.exchange(&fresh.l1(json!({"type": "noop"}))).await;
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": fresh.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "777.0");
}

// ---------------------------------------------------------------------------------------------
// Trigger orders, normalTpsl, isolated margin, liquidation
// ---------------------------------------------------------------------------------------------

fn trigger(asset: u32, buy: bool, px: &str, sz: &str, tpsl: &str) -> Value {
    json!({"a": asset, "b": buy, "p": px, "s": sz, "r": true,
        "t": {"trigger": {"isMarket": true, "triggerPx": px, "tpsl": tpsl}}})
}

#[tokio::test]
async fn trigger_orders_brackets_isolated_margin_and_liquidation() {
    let t = start().await;
    let w = Wallet::new(21, Source::Testnet);
    let user = w.address.as_str();
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.002", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");

    // A stop loss and a take profit on the position: object statuses.
    let r = t
        .exchange(&w.l1(order_action(vec![
            trigger(0, false, "45000", "0.002", "sl"),
            trigger(0, false, "80000", "0.002", "tp"),
        ])))
        .await;
    let st = statuses(&r);
    let sl = st[0]["resting"]["oid"].as_u64().expect("sl resting");
    let tp = st[1]["resting"]["oid"].as_u64().expect("tp resting");
    // Already through the mark: the mainnet error.
    let r = t
        .exchange(&w.l1(order_action(vec![trigger(
            0, false, "80000", "0.002", "sl",
        )])))
        .await;
    assert_eq!(
        statuses(&r)[0],
        json!({"error": "Invalid TP/SL price. asset=0"})
    );

    // A normalTpsl bracket: parent limit buy with both legs.
    let mut bracket = order_action(vec![
        limit(0, true, "50000", "0.001", "Gtc"),
        trigger(0, false, "81000", "0.001", "tp"),
        trigger(0, false, "44000", "0.001", "sl"),
    ]);
    bracket["grouping"] = json!("normalTpsl");
    let r = t.exchange(&w.l1(bracket)).await;
    let st = statuses(&r);
    assert_eq!(st.len(), 3);
    assert!(st.iter().all(|s| s["resting"]["oid"].is_u64()), "{r}");
    let parent = st[0]["resting"]["oid"].as_u64().unwrap();
    let kid = st[2]["resting"]["oid"].as_u64().unwrap();

    let open = t
        .info(json!({"type": "frontendOpenOrders", "user": user}))
        .await;
    let rows = open.as_array().unwrap();
    assert_eq!(
        rows.len(),
        3,
        "waiting children are nested, not listed: {open}"
    );
    let row = |oid: u64| rows.iter().find(|o| o["oid"] == oid).unwrap().clone();
    let s = row(sl);
    assert_eq!(s["orderType"], "Stop Market");
    assert_eq!(s["isTrigger"], true);
    assert_eq!(s["triggerCondition"], "Price below 45000");
    assert_eq!(s["triggerPx"], "45000.0");
    assert_eq!(s["tif"], Value::Null);
    assert_eq!(s["reduceOnly"], true);
    assert_eq!(row(tp)["orderType"], "Take Profit Market");
    assert_eq!(row(tp)["triggerCondition"], "Price above 80000");
    let p = row(parent);
    assert_eq!(p["orderType"], "Limit");
    let kids = p["children"].as_array().unwrap();
    assert_eq!(kids.len(), 2);
    assert_eq!(kids[0]["orderType"], "Take Profit Market");
    assert_eq!(kids[1]["triggerCondition"], "Price below 44000");
    // Waiting children show the parent's oid, like the fixture's BIGTIME row.
    assert!(kids.iter().all(|k| k["oid"] == parent), "{p}");
    assert_ne!(kid, parent);
    // Every row and child against the captured historicalOrders rows, which hold mainnet's
    // trigger and bracket shapes (the frontendOpenOrders capture has plain limits only).
    let history = fixture("historicalOrders.response.json");
    let shapes: Vec<Value> = history
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["order"].clone())
        .collect();
    for o in rows.iter().chain(kids) {
        assert!(
            shapes.iter().any(|f| same_shape(o, f, "").is_ok()),
            "no fixture row has this shape: {o}"
        );
    }

    // Cancel the parent: its children go with it. Cancel the stop.
    let cancel = json!({"type": "cancel", "cancels": [{"a": 0, "o": parent}, {"a": 0, "o": sl}]});
    let r = t.exchange(&w.l1(cancel)).await;
    assert_eq!(statuses(&r), &vec![json!("success"), json!("success")]);
    let open = t
        .info(json!({"type": "frontendOpenOrders", "user": user}))
        .await;
    assert_eq!(open.as_array().unwrap().len(), 1, "{open}");
    assert_eq!(open[0]["oid"], tp);
    let status = t
        .info(json!({"type": "orderStatus", "user": user, "oid": kid}))
        .await;
    assert_eq!(status["order"]["status"], "canceled");
    // A fast cancel may not name a trigger order.
    let r = t
        .exchange(&w.l1(json!({"type": "cancel", "cancels": [{"a": 0, "o": tp}], "f": true})))
        .await;
    assert!(statuses(&r)[0]["error"].is_string(), "{r}");
    // Nor by cloid; the plain order beside it is canceled.
    let cloid_sl = "0x000000000000000000000000000000aa";
    let cloid_lim = "0x000000000000000000000000000000bb";
    let mut sl2 = trigger(0, false, "46000", "0.001", "sl");
    sl2["c"] = json!(cloid_sl);
    let mut lim = limit(0, true, "40000", "0.001", "Gtc");
    lim["c"] = json!(cloid_lim);
    let r = t.exchange(&w.l1(order_action(vec![sl2, lim]))).await;
    assert!(statuses(&r).iter().all(|s| s["resting"].is_object()), "{r}");
    let r = t
        .exchange(&w.l1(json!({"type": "cancelByCloid", "cancels": [
            {"asset": 0, "cloid": cloid_sl}, {"asset": 0, "cloid": cloid_lim}], "f": true})))
        .await;
    assert_eq!(
        statuses(&r),
        &vec![
            json!({"error": eng::policy::ERR_FAST_CANCEL_TRIGGER}),
            json!("success")
        ],
        "{r}"
    );
    let r = t
        .exchange(
            &w.l1(json!({"type": "cancelByCloid", "cancels": [{"asset": 0, "cloid": cloid_sl}]})),
        )
        .await;
    assert_eq!(statuses(&r), &vec![json!("success")], "{r}");

    // Isolated margin on a second account.
    let v = Wallet::new(22, Source::Testnet);
    let r = t
        .exchange(
            &v.l1(json!({"type": "updateLeverage", "asset": 0, "isCross": false, "leverage": 10})),
        )
        .await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    let r = t
        .exchange(&v.l1(order_action(vec![limit(0, true, "60000", "0.002", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let r = t
        .exchange(&v.l1(
            json!({"type": "updateIsolatedMargin", "asset": 0, "isBuy": true, "ntli": 1_000_000}),
        ))
        .await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    let r = t
        .exchange(
            &v.l1(json!({"type": "updateLeverage", "asset": 0, "isCross": true, "leverage": 10})),
        )
        .await;
    assert_eq!(r["status"], "err", "{r}");
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": v.address}))
        .await;
    let pos = &cs["assetPositions"][0]["position"];
    assert_eq!(pos["leverage"]["type"], "isolated");
    assert_eq!(pos["leverage"]["value"], 10);
    let raw: f64 = pos["leverage"]["rawUsd"].as_str().unwrap().parse().unwrap();
    let ntl: f64 = pos["positionValue"].as_str().unwrap().parse().unwrap();
    assert!(raw < 0.0 && raw > -ntl, "rawUsd {raw} for notional {ntl}");
    assert_eq!(cs["crossMarginSummary"]["totalMarginUsed"], "0.0");
    let liq: f64 = pos["liquidationPx"].as_str().unwrap().parse().unwrap();
    assert!(liq > 45000.0, "{liq}");
    // topUpIsolatedOnlyMargin: a bad leverage; BTC is not strict isolated, so the node refuses
    // it (the engine's leverage tests cover a top-up on a strict-isolated asset).
    let r = t
        .exchange(&v.l1(json!({"type": "topUpIsolatedOnlyMargin", "asset": 0, "leverage": "x"})))
        .await;
    assert_eq!(
        r,
        json!({"status": "err", "response": eng::policy::ERR_INVALID_LEVERAGE})
    );
    let r = t
        .exchange(&v.l1(json!({"type": "topUpIsolatedOnlyMargin", "asset": 0, "leverage": 5})))
        .await;
    assert_eq!(
        r,
        json!({"status": "err", "response": eng::policy::ERR_NOT_STRICT_ISOLATED})
    );
    // The liquidation below cancels this resting order: a `nonUserCancel` on `userEvents`.
    let mut ws = t.ws().await;
    ws.send(
        json!({"method": "subscribe", "subscription": {"type": "userEvents", "user": v.address}}),
    )
    .await;
    ws.next_on("subscriptionResponse").await;
    let r = t
        .exchange(&v.l1(order_action(vec![limit(0, true, "30000", "0.001", "Gtc")])))
        .await;
    let doomed = statuses(&r)[0]["resting"]["oid"].as_u64().expect("resting");

    // The mark falls through the stop and the isolated liquidation price.
    let (status, body) = t
        .post(
            "/shadowbook/mark",
            &json!({"coin": "BTC", "markPx": "44999"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, _) = t
        .post("/shadowbook/mark", &json!({"coin": "NOPE", "markPx": "1"}))
        .await;
    assert_eq!(status, 400);
    // The first account's stop was canceled above, so its position is still open and its take
    // profit still rests: a cross account with 10000 USDC survives the move.
    let status = t
        .info(json!({"type": "orderStatus", "user": user, "oid": tp}))
        .await;
    assert_eq!(status["order"]["status"], "open");
    let fills = t
        .info(json!({"type": "userFills", "user": v.address}))
        .await;
    let f = &fills[0];
    assert_eq!(f["dir"], "Liquidated Isolated Long", "{fills}");
    assert_eq!(f["liquidation"]["liquidatedUser"], v.address.as_str());
    assert_eq!(f["liquidation"]["markPx"], "44999.0");
    // Isolated equity at 44999 is negative: the backstop takes the long at its bankruptcy price,
    // above the mark, as mainnet's vault does (trading-rules 11.3).
    assert_eq!(f["liquidation"]["method"], "backstop");
    assert_eq!(f["px"], "52681.0");
    assert_eq!(f["fee"], "0.0");
    let ev = ws.next_on("user").await;
    let ev = if ev["data"]["fills"].is_array() {
        ws.next_on("user").await
    } else {
        ev
    };
    assert_eq!(
        ev["data"],
        json!({"nonUserCancel": [{"coin": "BTC", "oid": doomed}]}),
        "{ev}"
    );
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": v.address}))
        .await;
    assert!(cs["assetPositions"].as_array().unwrap().is_empty());
    let value: f64 = cs["marginSummary"]["accountValue"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(value > 0.0);
}

/// Account types mainnet answers that a paper account answers from its own state or with the
/// fresh-address constant (each probed on mainnet, 2026-12-16).
#[tokio::test]
async fn newer_account_info_types_have_paper_answers() {
    let t = start().await;
    let w = Wallet::new(160, Source::Testnet);
    let fresh = "0x00000000000000000000000000000000000000aa";
    let check = t
        .info(json!({"type": "preTransferCheck", "user": fresh, "source": w.address}))
        .await;
    assert_eq!(
        check,
        json!({"isSanctioned": false, "userExists": false, "fee": "1.0", "userHasSentTx": false})
    );
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let check = t
        .info(json!({"type": "preTransferCheck", "user": w.address, "source": fresh}))
        .await;
    assert_eq!(check["fee"], "0.0", "{check}");
    assert_eq!(check["userExists"], true);

    let data = t
        .info(json!({"type": "activeAssetData", "user": w.address, "coin": "BTC"}))
        .await;
    assert_eq!(data["coin"], "BTC", "{data}");
    assert_eq!(data["user"], json!(w.address));
    assert!(data["leverage"]["type"].is_string(), "{data}");
    assert_eq!(
        data["maxTradeSzs"].as_array().map(Vec::len),
        Some(2),
        "{data}"
    );
    let (s, body) = t
        .post(
            "/info",
            &json!({"type": "activeAssetData", "user": w.address, "coin": "NOPE"}),
        )
        .await;
    assert_eq!((s, body), (500, json!(null)));

    for (ty, want) in [
        ("isVip", json!(false)),
        ("subAccounts2", json!(null)),
        ("approvedBuilders", json!([])),
        ("userBorrowLendInterest", json!([])),
        (
            "borrowLendUserState",
            json!({"tokenToState": [], "health": "healthy", "healthFactor": null}),
        ),
        (
            "delegatorSummary",
            json!({"delegated": "0.0", "undelegated": "0.0", "totalPendingWithdrawal": "0.0",
                "nPendingWithdrawals": 0}),
        ),
    ] {
        assert_eq!(
            t.info(json!({"type": ty, "user": w.address})).await,
            want,
            "{ty}"
        );
    }
    let slices = t
        .info(json!({"type": "userTwapSliceFillsByTime", "user": w.address, "startTime": 0}))
        .await;
    assert_eq!(slices, json!([]));
    let (s, _) = t
        .post(
            "/info",
            &json!({"type": "userTwapSliceFillsByTime", "user": w.address}),
        )
        .await;
    assert_eq!(s, 422);
}

/// `webData2` in mainnet's key order (compared live, 2026-12-16), from paper state and the
/// upstream contexts.
#[tokio::test]
async fn web_data2_composes_paper_state_and_contexts() {
    let t = start().await;
    let w = Wallet::new(161, Source::Testnet);
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    assert!(statuses(&r)[0]["resting"]["oid"].is_u64(), "{r}");
    let (s, d) = t
        .post("/info", &json!({"type": "webData2", "user": w.address}))
        .await;
    assert_eq!(s, 200, "{d}");
    let keys: Vec<&str> = d.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "clearinghouseState",
            "leadingVaults",
            "totalVaultEquity",
            "openOrders",
            "agentAddress",
            "agentValidUntil",
            "cumLedger",
            "meta",
            "assetCtxs",
            "serverTime",
            "isVault",
            "user",
            "twapStates",
            "spotAssetCtxs",
            "perpsAtOpenInterestCap",
        ]
    );
    assert_eq!(d["openOrders"].as_array().map(Vec::len), Some(1), "{d}");
    assert_eq!(d["openOrders"][0]["coin"], "BTC");
    assert_eq!(d["user"], json!(w.address));
    assert_eq!(d["isVault"], false);
    assert_eq!(
        d["meta"]["universe"].as_array().map(Vec::len),
        d["assetCtxs"].as_array().map(Vec::len)
    );
}

#[tokio::test]
async fn admin_post_only_window() {
    let t = start().await;
    let w = Wallet::new(83, Source::Testnet);
    let (status, body) = t.post("/shadowbook/post-only", &json!({"secs": 30})).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["untilMs"].is_u64(), "{body}");
    let r = t
        .exchange(&w.l1(order_action(vec![
            limit(0, true, "50000", "0.001", "Gtc"),
            limit(0, true, "50000", "0.001", "Alo"),
        ])))
        .await;
    let st = statuses(&r);
    assert_eq!(
        st[0]["error"],
        "Only post-only orders allowed immediately after a network upgrade"
    );
    assert!(st[1]["resting"].is_object(), "{r}");
    let (status, body) = t.post("/shadowbook/post-only", &json!({"secs": 0})).await;
    assert_eq!((status, body), (200, json!({"untilMs": null})));
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    assert!(statuses(&r)[0]["resting"].is_object(), "{r}");
}
