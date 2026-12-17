//! Vaults through the HTTP API: `createVault` (micro-USD, the SDK's answer shape), deposits and
//! withdrawals with `vaultTransfer`, the leader trading with `vaultAddress`, `vaultModify`,
//! `vaultDistribute`, and the `vaultDetails`, `userVaultEquities`, `leadingVaults` and `userRole`
//! reads.

mod common;

use common::*;
use rust_decimal::Decimal;
use sb_signing::Source;
use serde_json::{Value, json};

fn ok() -> Value {
    json!({"status": "ok", "response": {"type": "default"}})
}

fn dec(v: &Value) -> Decimal {
    v.as_str()
        .unwrap_or_else(|| panic!("not a string: {v}"))
        .parse()
        .unwrap()
}

async fn account_value(t: &TestServer, user: &str) -> Decimal {
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": user}))
        .await;
    dec(&cs["marginSummary"]["accountValue"])
}

#[tokio::test]
async fn create_deposit_trade_and_read_a_vault() {
    let t = start().await;
    let leader = Wallet::new(150, Source::Testnet);
    let follower = Wallet::new(151, Source::Testnet);
    let stranger = Wallet::new(152, Source::Testnet);

    // Open the accounts (each first action funds 10000 USDC).
    for w in [&leader, &follower, &stranger] {
        let r = t
            .exchange(&w.l1(json!({"type": "scheduleCancel", "time": null})))
            .await;
        assert_eq!(r["status"], "ok", "{r}");
    }
    assert_eq!(
        t.info(json!({"type": "leadingVaults", "user": leader.address}))
            .await,
        json!([])
    );

    let n = nonce();
    let create = json!({"type": "createVault", "name": "Paper momentum",
        "description": "Trend following on BTC", "initialUsd": 1_000_000_000u64, "nonce": n});
    let r = t.exchange(&leader.l1_with(create, n, None)).await;
    assert_eq!(r["status"], "ok", "{r}");
    assert_eq!(r["response"]["type"], "createVault", "{r}");
    let vault = r["response"]["data"].as_str().unwrap().to_string();
    assert_eq!(
        Some(vault.clone()),
        sb_server::exchange::vault_address(&leader.address, n)
    );
    assert_eq!(account_value(&t, &vault).await, Decimal::from(1000));
    assert_eq!(
        t.info(json!({"type": "userRole", "user": vault})).await,
        json!({"role": "vault"})
    );
    assert_eq!(
        t.info(json!({"type": "leadingVaults", "user": leader.address}))
            .await,
        json!([{"address": vault, "name": "Paper momentum"}])
    );

    // 250 USD from the follower, in micro-USD.
    let deposit = json!({"type": "vaultTransfer", "vaultAddress": vault, "isDeposit": true, "usd": 250_000_000u64});
    assert_eq!(t.exchange(&follower.l1(deposit)).await, ok());
    let eq = t
        .info(json!({"type": "userVaultEquities", "user": follower.address}))
        .await;
    assert_eq!(eq[0]["vaultAddress"], json!(vault), "{eq}");
    assert_eq!(dec(&eq[0]["equity"]), Decimal::from(250));
    assert!(eq[0]["lockedUntilTimestamp"].as_u64().unwrap() > 0, "{eq}");
    // Locked for a day.
    let withdraw = json!({"type": "vaultTransfer", "vaultAddress": vault, "isDeposit": false, "usd": 10_000_000u64});
    let r = t.exchange(&follower.l1(withdraw)).await;
    assert_eq!(r["status"], "err", "{r}");

    // The leader trades the vault; a stranger cannot.
    let order = || order_action(vec![limit(0, true, "50000", "0.001", "Gtc")]);
    let r = t.exchange(&leader.l1_vault(order(), &vault)).await;
    assert!(statuses(&r)[0]["resting"]["oid"].is_u64(), "{r}");
    let open = t.info(json!({"type": "openOrders", "user": vault})).await;
    assert_eq!(open.as_array().unwrap().len(), 1, "{open}");
    let r = t.exchange(&stranger.l1_vault(order(), &vault)).await;
    assert_eq!(r["status"], "err", "{r}");

    // vaultDetails in the live shape.
    let d = t
        .info(json!({"type": "vaultDetails", "vaultAddress": vault, "user": follower.address}))
        .await;
    assert_eq!(d["leader"], json!(leader.address));
    assert_eq!(d["leaderCommission"], json!(0.1));
    assert_eq!(d["relationship"], json!({"type": "normal"}));
    assert_eq!(d["followers"][0]["user"], "Leader", "{d}");
    assert_eq!(d["followers"].as_array().unwrap().len(), 2, "{d}");
    assert_eq!(dec(&d["followerState"]["vaultEquity"]), Decimal::from(250));
    assert_eq!(d["leaderFraction"], json!(0.8));
    for key in [
        "name",
        "vaultAddress",
        "description",
        "portfolio",
        "apr",
        "maxDistributable",
        "maxWithdrawable",
        "isClosed",
        "allowDeposits",
        "alwaysCloseOnWithdraw",
    ] {
        assert!(d.get(key).is_some(), "{key} missing: {d}");
    }

    // vaultModify and vaultDistribute are the leader's.
    let modify = json!({"type": "vaultModify", "vaultAddress": vault, "allowDeposits": false, "alwaysCloseOnWithdraw": null});
    let r = t.exchange(&follower.l1(modify.clone())).await;
    assert_eq!(
        r,
        json!({"status": "err", "response": "Only leader can perform this vault action."})
    );
    assert_eq!(t.exchange(&leader.l1(modify)).await, ok());
    let late = json!({"type": "vaultTransfer", "vaultAddress": vault, "isDeposit": true, "usd": 1_000_000u64});
    assert_eq!(t.exchange(&stranger.l1(late)).await["status"], "err");

    let before = account_value(&t, &follower.address).await;
    let distribute =
        json!({"type": "vaultDistribute", "vaultAddress": vault, "usd": 100_000_000u64});
    assert_eq!(t.exchange(&leader.l1(distribute)).await, ok());
    // 250 of 1250: a fifth of 100.
    assert_eq!(
        account_value(&t, &follower.address).await - before,
        Decimal::from(20)
    );

    // Any other address goes upstream (unreachable in tests), never to a paper answer.
    let (_, real) = t
        .post(
            "/info",
            &json!({"type": "vaultDetails",
                "vaultAddress": "0xdfc24b077bc1425ad1dea75bcb6f8158e10df303", "user": follower.address}),
        )
        .await;
    assert!(real.get("leaderCommission").is_none(), "{real}");

    // Last, since it opens an extra paper account: signed over a mixed-case vault address,
    // the hash the node checks (lowercase) is not the one signed, so the follower's own account
    // is not touched (hyperliquid-python-sdk 339). Mainnet refuses the unknown wallet the
    // signature recovers to; Shadowbook opens it as a fresh paper account.
    let reopen = json!({"type": "vaultModify", "vaultAddress": vault, "allowDeposits": true, "alwaysCloseOnWithdraw": null});
    assert_eq!(t.exchange(&leader.l1(reopen)).await, ok());
    let mixed = format!("0x{}", vault[2..].to_uppercase());
    let before = account_value(&t, &follower.address).await;
    let deposit = json!({"type": "vaultTransfer", "vaultAddress": mixed, "isDeposit": true, "usd": 1_000_000u64});
    t.exchange(&follower.l1(deposit)).await;
    assert_eq!(account_value(&t, &follower.address).await, before);
    let eq = t
        .info(json!({"type": "userVaultEquities", "user": follower.address}))
        .await;
    assert_eq!(dec(&eq[0]["equity"]), Decimal::from(230), "{eq}"); // 250 less its 20 of the distribution
}
