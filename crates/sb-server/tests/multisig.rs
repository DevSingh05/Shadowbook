//! Multi-sig users: `convertToMultiSigUser`, `multiSig` with L1 and user-signed inner actions,
//! `userToMultiSigSigners`. Signatures are built the way the Python SDK's `signing.py` does.

mod common;

use common::*;
use sb_signing::{
    Source, l1_action_hash, l1_signing_digest, multi_sig_inner_l1_hash,
    multi_sig_user_signed_digest, send_multi_sig_digest, sign_digest,
};
use serde_json::{Value, json};

const CHAIN_ID: &str = "0x66eee";

/// Any action opens the account; an unscheduled cancel changes nothing.
async fn open(t: &TestServer, w: &Wallet) {
    let r = t.exchange(&w.l1(json!({"type": "scheduleCancel"}))).await;
    assert_eq!(r["status"], "ok", "{r}");
}

fn convert_action(signers: &str, nonce: u64) -> Value {
    json!({
        "type": "convertToMultiSigUser",
        "signatureChainId": CHAIN_ID,
        "hyperliquidChain": "Testnet",
        "signers": signers,
        "nonce": nonce,
    })
}

/// A `multiSig` body: `inner` signed by `signers`, the whole by `outer`.
fn multi_sig(
    user: &Wallet,
    outer: &Wallet,
    signers: &[&Wallet],
    inner: Value,
    nonce: u64,
) -> Value {
    let l1 = inner["type"] != "convertToMultiSigUser";
    let sigs: Vec<Value> = signers
        .iter()
        .map(|w| {
            let digest = if l1 {
                let h = multi_sig_inner_l1_hash(
                    &user.address,
                    &outer.address,
                    &inner,
                    nonce,
                    None,
                    None,
                )
                .unwrap();
                l1_signing_digest(&h, Source::Testnet)
            } else {
                multi_sig_user_signed_digest(&inner, &user.address, &outer.address).unwrap()
            };
            sign_digest(&w.key, &digest).unwrap().to_value()
        })
        .collect();
    let action = json!({
        "type": "multiSig",
        "signatureChainId": CHAIN_ID,
        "signatures": sigs,
        "payload": {
            "multiSigUser": user.address.to_lowercase(),
            "outerSigner": outer.address.to_lowercase(),
            "action": inner,
        },
    });
    let mut hashed = action.clone();
    hashed.as_object_mut().unwrap().shift_remove("type");
    let h = l1_action_hash(&hashed, nonce, None, None).unwrap();
    let outer_sig = sign_digest(
        &outer.key,
        &send_multi_sig_digest(CHAIN_ID, "Testnet", &h, nonce).unwrap(),
    )
    .unwrap();
    json!({"action": action, "nonce": nonce, "signature": outer_sig.to_value(), "vaultAddress": null})
}

#[tokio::test]
async fn a_multi_sig_user_acts_only_with_enough_authorized_signatures() {
    let t = start().await;
    let [m, a, b, c, d] = [70u8, 71, 72, 73, 74].map(|s| Wallet::new(s, Source::Testnet));
    for w in [&m, &a, &b, &c, &d] {
        open(&t, w).await;
    }
    let mut users = vec![a.address.clone(), b.address.clone(), c.address.clone()];
    users.sort();

    // Convert M: 2 of A, B, C.
    let signers = json!({"authorizedUsers": users, "threshold": 2}).to_string();
    let n = nonce();
    let r = t
        .exchange(&m.user_signed(convert_action(&signers, n), n))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    let s = t
        .info(json!({"type": "userToMultiSigSigners", "user": m.address}))
        .await;
    assert_eq!(s, json!({"authorizedUsers": users, "threshold": 2}));
    let normal = t
        .info(json!({"type": "userToMultiSigSigners", "user": a.address}))
        .await;
    assert_eq!(normal, Value::Null);

    // M's own key no longer acts.
    let bid = order_action(vec![limit(0, true, "50000", "0.001", "Gtc")]);
    let r = t.exchange(&m.l1(bid.clone())).await;
    assert!(
        r["response"].as_str().unwrap().contains("multi-sig user"),
        "{r}"
    );

    // One signature (twice) is below the threshold.
    let r = t
        .exchange(&multi_sig(&m, &a, &[&a, &a], bid.clone(), nonce()))
        .await;
    assert!(
        r["response"]
            .as_str()
            .unwrap()
            .contains("1 valid signatures"),
        "{r}"
    );
    // A signer outside the set does not count, nor may it lead.
    let r = t
        .exchange(&multi_sig(&m, &a, &[&a, &d], bid.clone(), nonce()))
        .await;
    assert!(
        r["response"]
            .as_str()
            .unwrap()
            .contains("1 valid signatures"),
        "{r}"
    );
    let r = t
        .exchange(&multi_sig(&m, &d, &[&a, &b], bid.clone(), nonce()))
        .await;
    assert!(
        r["response"]
            .as_str()
            .unwrap()
            .contains("not an authorized user"),
        "{r}"
    );

    // A and B sign, A leads: the order rests on M's account.
    let r = t
        .exchange(&multi_sig(&m, &a, &[&a, &b], bid.clone(), nonce()))
        .await;
    assert!(statuses(&r)[0]["resting"].is_object(), "{r}");
    let open_orders = t
        .info(json!({"type": "openOrders", "user": m.address}))
        .await;
    assert_eq!(open_orders.as_array().unwrap().len(), 1, "{open_orders}");
    let mine = t
        .info(json!({"type": "openOrders", "user": a.address}))
        .await;
    assert_eq!(mine, json!([]));

    // B and C turn M back into a normal user with a user-signed inner action.
    let n = nonce();
    let r = t
        .exchange(&multi_sig(&m, &b, &[&b, &c], convert_action("null", n), n))
        .await;
    assert_eq!(r["status"], "ok", "{r}");
    let s = t
        .info(json!({"type": "userToMultiSigSigners", "user": m.address}))
        .await;
    assert_eq!(s, Value::Null);
    let r = t.exchange(&m.l1(bid)).await;
    assert!(statuses(&r)[0]["resting"].is_object(), "{r}");
}

#[tokio::test]
async fn conversion_rules_are_checked() {
    let t = start().await;
    let [m, a] = [80u8, 81].map(|s| Wallet::new(s, Source::Testnet));
    open(&t, &m).await;
    open(&t, &a).await;
    let ghost = Wallet::new(82, Source::Testnet);
    let cases = [
        (
            json!({"authorizedUsers": [a.address], "threshold": 2}),
            "threshold",
        ),
        (
            json!({"authorizedUsers": [a.address], "threshold": 0}),
            "threshold",
        ),
        (
            json!({"authorizedUsers": [ghost.address], "threshold": 1}),
            "does not exist",
        ),
        (
            json!({"authorizedUsers": [a.address, a.address], "threshold": 1}),
            "distinct",
        ),
    ];
    for (signers, expect) in cases {
        let n = nonce();
        let r = t
            .exchange(&m.user_signed(convert_action(&signers.to_string(), n), n))
            .await;
        assert!(
            r["response"].as_str().unwrap().contains(expect),
            "{signers}: {r}"
        );
    }
    let many: Vec<String> = (0..11u8)
        .map(|i| Wallet::new(100 + i, Source::Testnet).address)
        .collect();
    let n = nonce();
    let r = t
        .exchange(&m.user_signed(
            convert_action(
                &json!({"authorizedUsers": many, "threshold": 1}).to_string(),
                n,
            ),
            n,
        ))
        .await;
    assert!(
        r["response"].as_str().unwrap().contains("at most 10"),
        "{r}"
    );
}
