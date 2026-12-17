//! Issue #37 (signer resolution without phantom accounts), #38 (seeded trades snapshot) and
//! the server follow-ups of #31: IP rate limit, agent lifecycle, websocket channels and the
//! restart gap.

mod common;

use common::*;
use sb_server::{ReplayConfig, ReplayPace, ServerConfig};
use sb_signing::Source;
use serde_json::{Value, json};

const OK: fn() -> Value = || json!({"status": "ok", "response": {"type": "default"}});

async fn accounts(t: &TestServer) -> Vec<String> {
    t.get("/shadowbook/accounts")
        .await
        .as_array()
        .expect("account list")
        .iter()
        .map(|r| r["address"].as_str().unwrap().to_string())
        .collect()
}

fn ccxt_builder_approval(n: u64) -> Value {
    json!({"type": "approveBuilderFee", "hyperliquidChain": "Mainnet",
        "signatureChainId": "0x66eee", "maxFeeRate": "0.01%",
        "builder": "0x6530512a6c89c7cfcebc3ba7fcd9ada5f30827a6", "nonce": n})
}

#[tokio::test]
async fn ccxt_startup_on_the_testnet_default_creates_no_phantom_account() {
    // docs/compat/ccxt.md: ccxt signs as mainnet; Shadowbook defaults to testnet. Its startup
    // sends approveBuilderFee and setReferrer before any user-scoped read.
    let t = start().await;
    let w = Wallet::new(90, Source::Mainnet);

    let n = nonce();
    let r = t
        .exchange(&w.user_signed(ccxt_builder_approval(n), n))
        .await;
    assert_eq!(
        r,
        json!({"status": "err", "response": "Mainnet and testnet require different signature."})
    );
    let r = t
        .exchange(&w.l1(json!({"type": "setReferrer", "code": "CCXT1"})))
        .await;
    assert_eq!(r, OK());
    assert!(
        accounts(&t).await.is_empty(),
        "setReferrer from an unknown signer funds nobody"
    );

    // load_markets, then fetch_balance: the read names the real address and binds it.
    assert_eq!(
        t.info(json!({"type": "userAbstraction", "user": w.address}))
            .await,
        "default"
    );
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "10000.0");
    let referral = t.info(json!({"type": "referral", "user": w.address})).await;
    assert_eq!(referral["referredBy"]["code"], "CCXT1", "{referral}");

    t.exchange(
        &w.l1(json!({"type": "updateLeverage", "asset": 0, "isCross": true, "leverage": 5})),
    )
    .await;
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    assert_eq!(accounts(&t).await, vec![w.address.clone()]);
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.001");
    assert_eq!(cs["assetPositions"][0]["position"]["leverage"]["value"], 5);
}

#[tokio::test]
async fn a_first_order_from_an_unknown_mainnet_signer_moves_to_the_address_a_read_names() {
    let t = start().await;
    let w = Wallet::new(91, Source::Mainnet);
    let r = t
        .exchange(&w.l1(order_action(vec![
            limit(0, true, "60000", "0.001", "Ioc"),
            limit(0, true, "50000", "0.001", "Gtc"),
        ])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let resting = statuses(&r)[1]["resting"]["oid"].as_u64().unwrap();
    // Nothing named the address yet: the default (testnet) candidate holds it for now.
    let provisional = accounts(&t).await;
    assert_eq!(provisional.len(), 1);
    assert_ne!(provisional[0], w.address);

    // The bot reads its own address: the account, position and order move there.
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.001", "{cs}");
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(open[0]["oid"], resting);
    assert_eq!(accounts(&t).await, vec![w.address.clone()]);

    // Later actions keep trading on it, and the resting order can be canceled.
    let r = t
        .exchange(&w.l1(json!({"type": "cancel", "cancels": [{"a": 0, "o": resting}]})))
        .await;
    assert_eq!(r["response"]["data"]["statuses"][0], "success", "{r}");
    assert_eq!(accounts(&t).await, vec![w.address.clone()]);
}

#[tokio::test]
async fn a_second_action_without_a_read_also_finds_the_real_signer() {
    // The wrong candidate is a different random address for every signature, so the address
    // two signatures share is the signer.
    let t = start().await;
    let w = Wallet::new(92, Source::Mainnet);
    t.exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    assert_eq!(accounts(&t).await, vec![w.address.clone()]);
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.002");
}

#[tokio::test]
async fn set_referrer_then_an_order_opens_the_real_account_directly() {
    let t = start().await;
    let w = Wallet::new(93, Source::Mainnet);
    assert_eq!(
        t.exchange(&w.l1(json!({"type": "setReferrer", "code": "X"})))
            .await,
        OK()
    );
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    assert_eq!(accounts(&t).await, vec![w.address.clone()]);
    let referral = t.info(json!({"type": "referral", "user": w.address})).await;
    assert_eq!(referral["referredBy"]["code"], "X");
}

#[tokio::test]
async fn a_testnet_signer_is_unaffected() {
    // The official SDKs sign as testnet against a custom URL; their first action is often
    // updateLeverage, and its account must be theirs from the start.
    let t = start().await;
    let w = Wallet::new(94, Source::Testnet);
    t.exchange(
        &w.l1(json!({"type": "updateLeverage", "asset": 0, "isCross": true, "leverage": 3})),
    )
    .await;
    assert_eq!(accounts(&t).await, vec![w.address.clone()]);
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    t.info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(accounts(&t).await, vec![w.address.clone()]);
}

fn approve_agent(agent: &str, name: &str, n: u64) -> Value {
    json!({"type": "approveAgent", "hyperliquidChain": "Testnet", "signatureChainId": "0x66eee",
        "agentAddress": agent, "agentName": name, "nonce": n})
}

fn does_not_exist(address: &str) -> Value {
    json!({"status": "err", "response": format!("User or API Wallet {address} does not exist.")})
}

#[tokio::test]
async fn approving_an_agent_replaces_the_previous_one_of_the_same_name() {
    let t = start().await;
    let master = Wallet::new(95, Source::Testnet);
    let first = Wallet::new(96, Source::Testnet);
    let second = Wallet::new(97, Source::Testnet);
    let named = Wallet::new(98, Source::Testnet);
    for (agent, name) in [(&first, ""), (&named, "bot"), (&second, "")] {
        let n = nonce();
        let r = t
            .exchange(&master.user_signed(approve_agent(&agent.address, name, n), n))
            .await;
        assert_eq!(r, OK());
    }
    let noop = || json!({"type": "noop"});
    assert_eq!(
        t.exchange(&first.l1(noop())).await,
        does_not_exist(&first.address)
    );
    assert_eq!(t.exchange(&second.l1(noop())).await, OK());
    assert_eq!(t.exchange(&named.l1(noop())).await, OK());
    let agents = t
        .info(json!({"type": "extraAgents", "user": master.address}))
        .await;
    let listed: Vec<&str> = agents
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["address"].as_str().unwrap())
        .collect();
    assert!(!listed.contains(&first.address.as_str()), "{agents}");
    assert_eq!(listed.len(), 2);

    // Approving the zero address under a name deregisters that agent.
    let n = nonce();
    let zero = "0x0000000000000000000000000000000000000000";
    let r = t
        .exchange(&master.user_signed(approve_agent(zero, "bot", n), n))
        .await;
    assert_eq!(r, OK());
    assert_eq!(
        t.exchange(&named.l1(noop())).await,
        does_not_exist(&named.address)
    );
    let role = t
        .info(json!({"type": "userRole", "user": named.address}))
        .await;
    assert_eq!(role, json!({"role": "missing"}));

    // And the admin API deregisters too.
    let r = t
        .http
        .delete(format!("{}/shadowbook/agents/{}", t.base, second.address))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        t.exchange(&second.l1(noop())).await,
        does_not_exist(&second.address)
    );
}

#[tokio::test]
async fn an_expired_agent_cannot_sign() {
    let t = start().await;
    let master = Wallet::new(99, Source::Testnet);
    let agent = Wallet::new(100, Source::Testnet);
    let (status, _) = t
        .post(
            "/shadowbook/agents",
            &json!({"master": master.address, "agent": agent.address, "validUntil": 1000}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        t.exchange(&agent.l1(json!({"type": "noop"}))).await,
        does_not_exist(&agent.address)
    );
    let agents = t
        .info(json!({"type": "extraAgents", "user": master.address}))
        .await;
    assert_eq!(agents, json!([]));
}

#[tokio::test]
async fn the_ip_rate_limit_answers_429_with_a_null_body() {
    let t = start_with(ServerConfig {
        ip_rate_limit: true,
        ..config()
    })
    .await;
    let w = Wallet::new(101, Source::Testnet);
    // userRole weighs 60: twenty of them spend the 1200 budget (plus a little refill).
    let mut limited = None;
    for i in 0..30 {
        let r = t
            .http
            .post(format!("{}/info", t.base))
            .json(&json!({"type": "userRole", "user": w.address}))
            .send()
            .await
            .unwrap();
        if r.status() == 429 {
            let ct = r.headers()["content-type"].to_str().unwrap().to_string();
            assert!(r.headers().get("retry-after").is_none());
            limited = Some((i, ct, r.text().await.unwrap()));
            break;
        }
    }
    let (i, ct, body) = limited.expect("a 429 within 30 requests");
    assert!(i >= 20, "the budget is 1200 weight, got 429 after {i}");
    assert_eq!(ct, "application/json");
    assert_eq!(body, "null");
    // The admin API is not rate limited.
    t.get("/shadowbook/health").await;
}

#[tokio::test]
async fn admin_token_is_required_when_configured() {
    let t = start_with(ServerConfig {
        admin_token: Some("s3cret".into()),
        ..config()
    })
    .await;
    let r = t
        .http
        .get(format!("{}/shadowbook/health", t.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = t
        .http
        .get(format!("{}/shadowbook/config", t.base))
        .bearer_auth("s3cret")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let cfg: Value = r.json().await.unwrap();
    assert_eq!(cfg["admin_token"], "<redacted>");
}

async fn in_gap(t: &TestServer, account: &str, oid: u64) -> Option<bool> {
    let a = account.to_string();
    t.server
        .state()
        .rt
        .view(move |e| {
            e.order_status(&a, &sb_engine::OrderRef::Oid(oid))
                .and_then(|o| o.queue)
                .map(|q| q.in_gap)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn resting_orders_are_marked_across_a_restart() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "snapshot-gap-{}-{}",
        std::process::id(),
        nonce()
    ));
    let mut cfg = config();
    cfg.data_dir = Some(dir.clone());
    let w = Wallet::new(102, Source::Testnet);
    let t = start_with(cfg.clone()).await;
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    let oid = statuses(&r)[0]["resting"]["oid"].as_u64().unwrap();
    assert_eq!(in_gap(&t, &w.address, oid).await, Some(false));
    t.server.shutdown().await.unwrap();
    assert!(dir.join("snapshot.json").exists());
    assert!(
        !dir.join("snapshot.json.tmp").exists(),
        "written then renamed"
    );
    // Restart on a recording with no BTC book, so no new sample clears the mark.
    if let Some(r) = cfg.replay.as_mut() {
        r.recording = repo().join("fixtures/ws/ETH.all.jsonl");
    }
    let server = sb_server::Server::start(cfg).await.unwrap();
    for _ in 0..3000 {
        if server.state().rt.feed_ended() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let t = TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    assert_eq!(
        in_gap(&t, &w.address, oid).await,
        Some(true),
        "queue estimate carries a gap"
    );
}

#[tokio::test]
async fn websocket_l2_channels_and_active_asset_data() {
    let t = start().await;
    let mut ws = t.ws().await;

    // Aggregated l2Book: served from upstream's aggregated book (the fixture in a replay).
    ws.send(json!({"method": "subscribe", "subscription":
        {"type": "l2Book", "coin": "BTC", "nSigFigs": 2}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    let book = ws.next_on("l2Book").await;
    let expected = fixture("l2Book__nSigFigs_2.response.json");
    assert_eq!(book["data"]["levels"], expected["levels"]);
    ws.send(json!({"method": "subscribe", "subscription":
        {"type": "l2Book", "coin": "BTC", "nSigFigs": 5, "mantissa": 5}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    let book = ws.next_on("l2Book").await;
    let expected = fixture("l2Book__nSigFigs_5_mantissa_5.response.json");
    assert_eq!(book["data"]["levels"], expected["levels"]);
    // mantissa without nSigFigs 5 is refused.
    ws.send(json!({"method": "subscribe", "subscription":
        {"type": "l2Book", "coin": "BTC", "nSigFigs": 3, "mantissa": 2}}))
        .await;
    let e = ws.next_on("error").await;
    assert!(
        e["data"]
            .as_str()
            .unwrap()
            .starts_with("Invalid subscription"),
        "{e}"
    );

    // l2 at full precision: a snapshot under "s" with order counts.
    ws.send(json!({"method": "subscribe", "subscription": {"type": "l2", "c": "BTC"}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    let l2 = ws.next_on("l2").await;
    let s = &l2["data"]["s"];
    assert_eq!(s["coin"], "BTC");
    assert!(s["levels"][0].as_array().unwrap().len() > 1, "{l2}");
    assert!(s["levels"][0][0]["n"].as_u64().unwrap() >= 1);

    // activeAssetData: leverage and tradable size of a funded account.
    let w = Wallet::new(103, Source::Testnet);
    ws.send(json!({"method": "subscribe", "subscription":
        {"type": "activeAssetData", "user": w.address, "coin": "BTC"}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    let d = ws.next_on("activeAssetData").await;
    let data = &d["data"];
    let keys: Vec<&String> = data.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "user",
            "coin",
            "leverage",
            "maxTradeSzs",
            "availableToTrade",
            "markPx"
        ]
    );
    assert_eq!(data["user"], w.address);
    assert_eq!(data["leverage"], json!({"type": "cross", "value": 20}));
    assert_eq!(data["availableToTrade"], json!(["10000.0", "10000.0"]));
    let mark: f64 = data["markPx"].as_str().unwrap().parse().unwrap();
    let max: f64 = data["maxTradeSzs"][0].as_str().unwrap().parse().unwrap();
    assert!((max - 200_000.0 / mark).abs() < 0.001, "{data}");
    // A spot coin is refused, as on mainnet.
    ws.send(json!({"method": "subscribe", "subscription":
        {"type": "activeAssetData", "user": w.address, "coin": "PURR/USDC"}}))
        .await;
    let e = ws.next_on("error").await;
    assert!(
        e["data"]
            .as_str()
            .unwrap()
            .starts_with("Invalid subscription"),
        "{e}"
    );
}

#[tokio::test]
async fn the_trades_snapshot_is_seeded_from_upstream_when_nothing_printed_yet() {
    // A recording without trades and a captured recentTrades answer standing in for upstream.
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "no-trades-{}-{}",
        std::process::id(),
        nonce()
    ));
    let info = dir.join("info");
    std::fs::create_dir_all(&info).unwrap();
    for entry in std::fs::read_dir(repo().join("fixtures/info")).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), info.join(entry.file_name())).unwrap();
    }
    let recording: String = std::fs::read_to_string(repo().join("fixtures/ws/BTC.all.jsonl"))
        .unwrap()
        .lines()
        .filter(|l| !l.contains(r#""channel":"trades""#))
        .map(|l| format!("{l}\n"))
        .collect();
    let rec = dir.join("BTC.notrades.jsonl");
    std::fs::write(&rec, recording).unwrap();
    let trade = |tid: u64, time: u64| {
        json!({"coin": "BTC", "side": "B", "px": "59234.0", "sz": "0.01", "time": time,
            "hash": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "tid": tid, "users": ["0x0000000000000000000000000000000000000001",
            "0x0000000000000000000000000000000000000002"]})
    };
    // recentTrades answers newest first; the snapshot is oldest first.
    std::fs::write(
        info.join("recentTrades.request.json"),
        json!({"type": "recentTrades", "coin": "BTC"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        info.join("recentTrades.response.json"),
        json!([
            trade(3, 1795215800300u64),
            trade(2, 1795215800200u64),
            trade(1, 1795215800100u64)
        ])
        .to_string(),
    )
    .unwrap();
    let t = start_with(ServerConfig {
        replay: Some(ReplayConfig {
            recording: rec,
            pace: ReplayPace::Fast,
            speed: 1.0,
            info_fixtures: Some(info),
        }),
        ..config()
    })
    .await;
    let mut ws = t.ws().await;
    ws.send(json!({"method": "subscribe", "subscription": {"type": "trades", "coin": "BTC"}}))
        .await;
    ws.next_on("subscriptionResponse").await;
    let frame = ws.next_on("trades").await;
    let tids: Vec<u64> = frame["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["tid"].as_u64().unwrap())
        .collect();
    assert_eq!(tids, vec![1, 2, 3], "{frame}");
    let keys: Vec<&String> = frame["data"][0].as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["coin", "side", "px", "sz", "time", "hash", "tid", "users"]
    );
}

#[test]
fn trimmed_fixtures_are_internally_consistent() {
    // Issue #33: every token a spot pair names is in the token list, and allPerpMetas is
    // trimmed like meta and meta__dex_xyz.
    for (name, meta) in [
        ("spotMeta", fixture("spotMeta.response.json")),
        (
            "spotMetaAndAssetCtxs",
            fixture("spotMetaAndAssetCtxs.response.json")[0].clone(),
        ),
    ] {
        let tokens: Vec<u64> = meta["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["index"].as_u64().unwrap())
            .collect();
        for pair in meta["universe"].as_array().unwrap() {
            for t in pair["tokens"].as_array().unwrap() {
                assert!(
                    tokens.contains(&t.as_u64().unwrap()),
                    "{name}: {} names token {t}",
                    pair["name"]
                );
            }
        }
    }
    let all = fixture("allPerpMetas.response.json");
    assert_eq!(
        all[0]["universe"],
        fixture("meta.response.json")["universe"]
    );
    assert_eq!(
        all[1]["universe"],
        fixture("meta__dex_xyz.response.json")["universe"]
    );
    for dex in all.as_array().unwrap() {
        let tables: Vec<u64> = dex["marginTables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t[0].as_u64().unwrap())
            .collect();
        for a in dex["universe"].as_array().unwrap() {
            let id = a["marginTableId"].as_u64().unwrap();
            // Ids below 50 have no table in the live capture either.
            assert!(id < 50 || tables.contains(&id), "{a}");
        }
    }
}
