//! Issue #34 (fund an address the first time a read names it) and the parts of issue #35 that
//! the testnet captures do not pin down byte for byte: canonical hashing of hex values, the
//! `hyperliquidChain` check on a mainnet-signing mirror and `FrontendMarket`.

mod common;

use common::*;
use sb_server::{DefaultSource, ServerConfig};
use sb_signing::Source;
use serde_json::json;

fn no_auto_create() -> ServerConfig {
    ServerConfig {
        auto_create: false,
        ..config()
    }
}

#[tokio::test]
async fn a_read_funds_the_address_and_makes_it_a_known_signer() {
    // nofx's case: it reads its balance before it signs anything. With `auto_create` off the
    // read is the only thing that can create the account.
    let t = start_with(no_auto_create()).await;
    let w = Wallet::new(40, Source::Mainnet);
    let spot = t
        .info(json!({"type": "spotClearinghouseState", "user": w.address}))
        .await;
    assert!(spot["balances"].is_array(), "{spot}");
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "10000.0");
    assert_eq!(cs["withdrawable"], "10000.0");
    // Signed with source "a" although the default is testnet: the funded address is a known
    // account, so it is the candidate picked.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    // A second read does not fund it again.
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_ne!(cs["marginSummary"]["accountValue"], "10000.0");
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.001");
    let (_, row) = t
        .post("/shadowbook/accounts", &json!({"address": w.address}))
        .await;
    assert_eq!(row["address"], w.address, "{row}");
}

#[tokio::test]
async fn every_user_scoped_read_funds() {
    let t = start_with(no_auto_create()).await;
    for (i, request) in [
        json!({"type": "openOrders"}),
        json!({"type": "frontendOpenOrders"}),
        json!({"type": "userFills"}),
        json!({"type": "portfolio"}),
        json!({"type": "userRole"}),
        json!({"type": "userNonFundingLedgerUpdates"}),
    ]
    .into_iter()
    .enumerate()
    {
        let w = Wallet::new(50 + u8::try_from(i).unwrap(), Source::Testnet);
        let mut request = request;
        request["user"] = json!(w.address);
        t.info(request.clone()).await;
        // Only the first sighting funds, so this read shows what the first request did.
        let cs = t
            .info(json!({"type": "clearinghouseState", "user": w.address}))
            .await;
        assert_eq!(cs["marginSummary"]["accountValue"], "10000.0", "{request}");
    }
}

#[tokio::test]
async fn a_user_subscription_funds() {
    let t = start_with(no_auto_create()).await;
    let w = Wallet::new(60, Source::Testnet);
    let mut ws = t.ws().await;
    ws.send(
        json!({"method": "subscribe", "subscription": {"type": "orderUpdates", "user": w.address}}),
    )
    .await;
    ws.next_on("subscriptionResponse").await;
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "10000.0");
}

#[tokio::test]
async fn reads_do_not_fund_when_turned_off() {
    let t = start_with(ServerConfig {
        fund_on_read: false,
        ..no_auto_create()
    })
    .await;
    let w = Wallet::new(61, Source::Testnet);
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": w.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "0.0");
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert_eq!(
        r,
        json!({"status": "err", "response": format!("User or API Wallet {} does not exist.", w.address)})
    );
}

#[tokio::test]
async fn a_registered_agent_is_not_funded_and_an_agent_funded_by_a_read_signs_for_its_master() {
    let t = start().await;
    let master = Wallet::new(62, Source::Testnet);
    let agent = Wallet::new(63, Source::Testnet);
    let late = Wallet::new(64, Source::Testnet);
    let (status, _) = t
        .post(
            "/shadowbook/agents",
            &json!({"master": master.address, "agent": agent.address}),
        )
        .await;
    assert_eq!(status, 200);
    // nofx checks that the agent itself holds nothing.
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": agent.address}))
        .await;
    assert_eq!(cs["marginSummary"]["accountValue"], "0.0");

    // Read first (funded), approved as an agent afterwards: it trades for the master.
    t.info(json!({"type": "clearinghouseState", "user": late.address}))
        .await;
    let n = nonce();
    let approve = json!({"type": "approveAgent", "hyperliquidChain": "Testnet",
        "signatureChainId": "0x66eee", "agentAddress": late.address, "agentName": "late",
        "nonce": n});
    let r = t.exchange(&master.user_signed(approve, n)).await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    let r = t
        .exchange(&late.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": master.address}))
        .await;
    assert_eq!(cs["assetPositions"][0]["position"]["szi"], "0.001");
    assert_eq!(
        t.info(json!({"type": "userRole", "user": late.address}))
            .await,
        json!({"role": "agent", "data": {"user": master.address}})
    );
}

/// The hash covers the parsed action: a cloid signed in upper case recovers someone else,
/// while the same order signed in the canonical lower case trades.
#[tokio::test]
async fn hex_values_are_hashed_in_lower_case() {
    let t = start_with(no_auto_create()).await;
    let w = Wallet::new(65, Source::Testnet);
    t.post("/shadowbook/accounts", &json!({"address": w.address}))
        .await;
    let order = |cloid: &str| {
        let mut o = limit(0, true, "60000", "0.001", "Ioc");
        o["c"] = json!(cloid);
        order_action(vec![o])
    };
    let r = t
        .exchange(&w.l1(order("0x000000000000000000000000000000AB")))
        .await;
    let text = r["response"].as_str().unwrap_or_default();
    assert!(
        text.starts_with("User or API Wallet 0x") && !text.contains(&w.address),
        "{r}"
    );
    let r = t
        .exchange(&w.l1(order("0x000000000000000000000000000000ab")))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
}

#[tokio::test]
async fn a_mainnet_signing_mirror_refuses_testnet_user_signed_actions() {
    let t = start_with(ServerConfig {
        default_source: DefaultSource::Mainnet,
        ..config()
    })
    .await;
    let w = Wallet::new(66, Source::Mainnet);
    let n = nonce();
    let action = |chain: &str| {
        json!({"type": "approveBuilderFee", "hyperliquidChain": chain,
            "signatureChainId": "0xa4b1", "maxFeeRate": "0.01%",
            "builder": "0x000000000000000000000000000000000000dead", "nonce": n})
    };
    let r = t.exchange(&w.user_signed(action("Testnet"), n)).await;
    assert_eq!(
        r,
        json!({"status": "err", "response": "Mainnet and testnet require different signature."})
    );
    let r = t.exchange(&w.user_signed(action("Mainnet"), n)).await;
    assert_eq!(r, json!({"status": "ok", "response": {"type": "default"}}));
    // Anything else is not a chain at all.
    let (status, _) = t
        .post("/exchange", &w.user_signed(action("Devnet"), nonce()))
        .await;
    assert_eq!(status, 422);
}

#[tokio::test]
async fn frontend_market_executes_as_ioc() {
    let t = start().await;
    let w = Wallet::new(67, Source::Testnet);
    // Marketable: fills at the book.
    let r = t
        .exchange(&w.l1(order_action(vec![limit(
            0,
            true,
            "60000",
            "0.001",
            "FrontendMarket",
        )])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    // Not marketable: the remainder is cancelled instead of resting. (Inside the 80% price band
    // of trading-rules 4.1, which would otherwise reject the whole request.)
    let r = t
        .exchange(&w.l1(order_action(vec![limit(
            0,
            true,
            "50000",
            "0.001",
            "FrontendMarket",
        )])))
        .await;
    assert!(statuses(&r)[0]["error"].is_string(), "{r}");
    let open = t
        .info(json!({"type": "openOrders", "user": w.address}))
        .await;
    assert_eq!(open, json!([]));
}

#[tokio::test]
async fn dashboard_pnl_survives_funding_and_restarts_on_reset() {
    let t = start().await;
    let w = Wallet::new(49, Source::Testnet);
    let path = format!("/shadowbook/accounts/{}", w.address);
    let r = t
        .exchange(&w.l1(order_action(vec![limit(0, true, "60000", "0.001", "Ioc")])))
        .await;
    assert!(statuses(&r)[0]["filled"].is_object());
    let before = t.get("/shadowbook/accounts").await;
    let pnl = &before[0]["pnl"];
    assert!(pnl.as_str().unwrap().parse::<f64>().unwrap() < 0.0);
    let (_, row) = t
        .post(&format!("{path}/fund"), &json!({"amount":"80000"}))
        .await;
    assert_eq!(row["pnl"], *pnl);
    assert_eq!(row["netDeposits"], "80000.0");
    let (_, row) = t
        .post(&format!("{path}/reset"), &json!({"balance":"7200"}))
        .await;
    assert_eq!(row["startEquity"], "7200.0");
    assert_eq!(row["pnl"], "0.0");
    assert_eq!(row["netDeposits"], "0.0");
}
