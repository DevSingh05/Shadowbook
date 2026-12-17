//! Sub-accounts through the HTTP API: `createSubAccount`, `subAccountModify`,
//! `subAccountTransfer` (micro-USD), `subAccountSpotTransfer`, `usdClassTransfer` with the
//! ` subaccount:` suffix, trading for a sub-account with `vaultAddress`, the `subAccounts` and
//! `userRole` reads, and persistence across a restart.

mod common;

use common::*;
use rust_decimal::Decimal;
use sb_signing::Source;
use serde_json::{Value, json};

const USDC: &str = "USDC:0x6d1e7cde53ba9467b783cb7c530ce054";

fn ok() -> Value {
    json!({"status": "ok", "response": {"type": "default"}})
}

fn user_signed(w: &Wallet, mut action: Value) -> Value {
    let n = nonce();
    action["hyperliquidChain"] = json!("Testnet");
    action["signatureChainId"] = json!("0x66eee");
    action["nonce"] = json!(n);
    w.user_signed(action, n)
}

fn dec(v: &Value) -> Decimal {
    v.as_str()
        .unwrap_or_else(|| panic!("not a string: {v}"))
        .parse()
        .unwrap()
}

/// Perp account value and spot USDC total of `user`.
async fn balances(t: &TestServer, user: &str) -> (Decimal, Decimal) {
    let cs = t
        .info(json!({"type": "clearinghouseState", "user": user}))
        .await;
    let spot = t
        .info(json!({"type": "spotClearinghouseState", "user": user}))
        .await;
    let usdc = spot["balances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["coin"] == "USDC")
        .map_or(Decimal::ZERO, |b| dec(&b["total"]));
    (dec(&cs["marginSummary"]["accountValue"]), usdc)
}

/// Opens `master` (10000 USDC) with `to_spot` USDC moved to spot, then creates a sub-account.
async fn master_with_sub(t: &TestServer, master: &Wallet, to_spot: &str, name: &str) -> String {
    let r = t
        .exchange(&user_signed(
            master,
            json!({"type": "usdClassTransfer", "amount": to_spot, "toPerp": false}),
        ))
        .await;
    assert_eq!(r, ok());
    let r = t
        .exchange(&master.l1(json!({"type": "createSubAccount", "name": name})))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    assert_eq!(r["response"]["type"], "createSubAccount", "{r}");
    let sub = r["response"]["data"].as_str().unwrap().to_string();
    assert!(
        sub.len() == 42 && sub.starts_with("0x") && sub[2..].bytes().all(|b| b.is_ascii_hexdigit()),
        "{sub}"
    );
    assert_eq!(sub, sub.to_ascii_lowercase());
    sub
}

#[tokio::test]
async fn create_list_transfer_and_role() {
    let t = start().await;
    let master = Wallet::new(140, Source::Testnet);
    let other = Wallet::new(141, Source::Testnet);

    let none = t
        .info(json!({"type": "subAccounts", "user": master.address}))
        .await;
    assert_eq!(none, Value::Null);

    let sub = master_with_sub(&t, &master, "100", "bot").await;
    // Deterministic: the first sub-account of a master always gets the same address.
    assert_eq!(
        Some(sub.clone()),
        sb_server::exchange::sub_account_address(&master.address, 0)
    );
    let r = t
        .exchange(&master.l1(json!({"type": "createSubAccount", "name": "bot"})))
        .await;
    assert_eq!(
        r,
        json!({"status": "err", "response": "Sub-account name already taken."})
    );

    let listed = t
        .info(json!({"type": "subAccounts", "user": master.address}))
        .await;
    let rows = listed.as_array().expect("an array");
    assert_eq!(rows.len(), 1);
    let row = rows[0].as_object().unwrap();
    let keys: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "name",
            "subAccountUser",
            "master",
            "clearinghouseState",
            "spotState"
        ]
    );
    assert_eq!(row["name"], "bot");
    assert_eq!(row["subAccountUser"], sub);
    assert_eq!(row["master"], master.address);
    assert_eq!(
        dec(&row["clearinghouseState"]["withdrawable"]),
        Decimal::ZERO
    );
    assert_eq!(row["spotState"]["balances"], json!([]));
    // A sub-account has no sub-accounts of its own.
    assert_eq!(
        t.info(json!({"type": "subAccounts", "user": sub})).await,
        Value::Null
    );

    assert_eq!(
        t.info(json!({"type": "userRole", "user": sub})).await,
        json!({"role": "subAccount", "data": {"master": master.address}})
    );
    assert_eq!(
        t.info(json!({"type": "userRole", "user": master.address}))
            .await,
        json!({"role": "user"})
    );

    // `usd` is micro-USD: 1_500_000 is 1.5 USDC.
    let transfer = |deposit: bool, usd: u64| json!({"type": "subAccountTransfer", "subAccountUser": sub, "isDeposit": deposit, "usd": usd});
    assert_eq!(
        t.exchange(&master.l1(transfer(true, 1_500_000))).await,
        ok()
    );
    assert_eq!(
        balances(&t, &sub).await,
        ("1.5".parse().unwrap(), Decimal::ZERO)
    );
    assert_eq!(
        balances(&t, &master.address).await,
        ("9898.5".parse().unwrap(), Decimal::from(100))
    );
    assert_eq!(t.exchange(&master.l1(transfer(false, 500_000))).await, ok());
    assert_eq!(balances(&t, &sub).await.0, Decimal::ONE);
    assert_eq!(
        balances(&t, &master.address).await.0,
        "9899".parse().unwrap()
    );
    let r = t.exchange(&master.l1(transfer(false, 1_000_001))).await;
    assert_eq!(
        r,
        json!({"status": "err", "response": "Insufficient balance for transfer."})
    );

    // Spot tokens move between spot balances.
    let spot = |deposit: bool, amount: &str| {
        json!({"type": "subAccountSpotTransfer", "subAccountUser": sub, "isDeposit": deposit,
            "token": USDC, "amount": amount})
    };
    assert_eq!(t.exchange(&master.l1(spot(true, "40"))).await, ok());
    assert_eq!(balances(&t, &sub).await, (Decimal::ONE, Decimal::from(40)));
    assert_eq!(balances(&t, &master.address).await.1, Decimal::from(60));
    assert_eq!(t.exchange(&master.l1(spot(false, "5.5"))).await, ok());
    assert_eq!(balances(&t, &sub).await.1, "34.5".parse().unwrap());

    // The master moves the sub-account's own USDC between its spot and perp balances.
    let r = t
        .exchange(&user_signed(
            &master,
            json!({"type": "usdClassTransfer", "amount": format!("10 subaccount:{sub}"),
                "toPerp": true}),
        ))
        .await;
    assert_eq!(r, ok());
    assert_eq!(
        balances(&t, &sub).await,
        (Decimal::from(11), "24.5".parse().unwrap())
    );

    // Somebody else's sub-account.
    let r = t
        .exchange(
            &other.l1(json!({"type": "subAccountTransfer", "subAccountUser": sub,
            "isDeposit": true, "usd": 1_000_000})),
        )
        .await;
    assert_eq!(
        r,
        json!({"status": "err",
            "response": format!("Invalid sub-account transfer from {} to {sub}", other.address)})
    );

    // Rename (`subAccountModify`).
    let rename = json!({"type": "subAccountModify", "subAccountUser": sub, "name": "renamed"});
    let r = t.exchange(&other.l1(rename.clone())).await;
    assert_eq!(
        r,
        json!({"status": "err",
            "response": format!("Sub-account {sub} is not registered to {}.", other.address)})
    );
    assert_eq!(t.exchange(&master.l1(rename)).await, ok());
    let listed = t
        .info(json!({"type": "subAccounts", "user": master.address}))
        .await;
    assert_eq!(listed[0]["name"], "renamed");
}

#[tokio::test]
async fn master_and_its_agents_trade_for_a_sub_account_with_vault_address() {
    let t = start().await;
    let master = Wallet::new(150, Source::Testnet);
    let agent = Wallet::new(151, Source::Testnet);
    let stranger = Wallet::new(152, Source::Testnet);
    let sub = master_with_sub(&t, &master, "1", "trader").await;
    let r = t
        .exchange(
            &master.l1(json!({"type": "subAccountTransfer", "subAccountUser": sub,
            "isDeposit": true, "usd": 100_000_000})),
        )
        .await;
    assert_eq!(r, ok());

    let order = || order_action(vec![limit(0, true, "50000", "0.001", "Gtc")]);
    let r = t.exchange(&master.l1_vault(order(), &sub)).await;
    assert!(statuses(&r)[0]["resting"]["oid"].is_u64(), "{r}");
    let open = |user: &str| {
        let user = user.to_string();
        let t = &t;
        async move {
            t.info(json!({"type": "openOrders", "user": user}))
                .await
                .as_array()
                .unwrap()
                .len()
        }
    };
    assert_eq!(open(&sub).await, 1, "the order is the sub-account's");
    assert_eq!(open(&master.address).await, 0);

    // An API wallet of the master signs for the sub-account too.
    let n = nonce();
    let approve = json!({"type": "approveAgent", "hyperliquidChain": "Testnet",
        "signatureChainId": "0x66eee", "agentAddress": agent.address, "agentName": "", "nonce": n});
    assert_eq!(t.exchange(&master.user_signed(approve, n)).await, ok());
    let r = t.exchange(&agent.l1_vault(order(), &sub)).await;
    assert!(statuses(&r)[0]["resting"]["oid"].is_u64(), "{r}");
    assert_eq!(open(&sub).await, 2);

    // A signer that is not the master (nor its agent) is refused, and nothing is placed.
    let r = t.exchange(&stranger.l1(json!({"type": "noop"}))).await;
    assert_eq!(r, ok());
    let r = t
        .exchange(&stranger.l1(order_action(vec![limit(0, true, "50000", "0.001", "Gtc")])))
        .await;
    assert_eq!(
        r["status"], "ok",
        "the stranger has an account of its own: {r}"
    );
    let r = t.exchange(&stranger.l1_vault(order(), &sub)).await;
    assert_eq!(
        r,
        json!({"status": "err", "response": format!(
            "Vault not registered: {sub}. It must be one of the signer's own sub-accounts or a vault it leads.")})
    );
    assert_eq!(open(&sub).await, 2);
    // A sub-account address that does not exist at all.
    let r = t
        .exchange(&master.l1_vault(order(), "0x00000000000000000000000000000000000000ee"))
        .await;
    assert_eq!(r["status"], "err", "{r}");
}

/// ccxt issue 27010: a `usdClassTransfer` sent with `vaultAddress` set to a sub-account is
/// refused on mainnet with `Vault may not perform this action.` (the transfer for a
/// sub-account goes through the ` subaccount:` suffix instead). Before, Shadowbook ignored the
/// key and moved the master's own USDC.
#[tokio::test]
async fn user_signed_actions_with_vault_address_are_refused() {
    let t = start().await;
    let master = Wallet::new(153, Source::Testnet);
    let sub = master_with_sub(&t, &master, "1", "vaultkey").await;
    let before = balances(&t, &master.address).await;
    let mut body = user_signed(
        &master,
        json!({"type": "usdClassTransfer", "amount": "5", "toPerp": false}),
    );
    body["vaultAddress"] = json!(sub);
    let r = t.exchange(&body).await;
    assert_eq!(
        r,
        json!({"status": "err", "response": "Vault may not perform this action."})
    );
    assert_eq!(balances(&t, &master.address).await, before, "nothing moved");
    assert_eq!(balances(&t, &sub).await, (Decimal::ZERO, Decimal::ZERO));
    // The same transfer without `vaultAddress` goes through.
    let body = user_signed(
        &master,
        json!({"type": "usdClassTransfer", "amount": "5", "toPerp": false}),
    );
    assert_eq!(t.exchange(&body).await, ok());
}

#[tokio::test]
async fn sub_accounts_survive_a_restart() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "snapshot-subaccounts-{}-{}",
        std::process::id(),
        nonce()
    ));
    let mut cfg = config();
    cfg.data_dir = Some(dir.clone());
    let master = Wallet::new(160, Source::Testnet);
    let t = start_with(cfg.clone()).await;
    let sub = master_with_sub(&t, &master, "1", "keep").await;
    let r = t
        .exchange(
            &master.l1(json!({"type": "subAccountTransfer", "subAccountUser": sub,
            "isDeposit": true, "usd": 2_500_000})),
        )
        .await;
    assert_eq!(r, ok());
    t.server.shutdown().await.unwrap();

    let t = start_with(cfg).await;
    let listed = t
        .info(json!({"type": "subAccounts", "user": master.address}))
        .await;
    assert_eq!(listed[0]["name"], "keep");
    assert_eq!(listed[0]["subAccountUser"], sub);
    assert_eq!(
        dec(&listed[0]["clearinghouseState"]["marginSummary"]["accountValue"]),
        "2.5".parse().unwrap()
    );
    assert_eq!(
        t.info(json!({"type": "userRole", "user": sub})).await,
        json!({"role": "subAccount", "data": {"master": master.address}})
    );
    // The next sub-account gets the next index, not the first one again.
    let r = t
        .exchange(&master.l1(json!({"type": "createSubAccount", "name": "second"})))
        .await;
    assert_eq!(
        r["response"]["data"].as_str(),
        sb_server::exchange::sub_account_address(&master.address, 1).as_deref()
    );
}
