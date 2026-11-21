//! Byte-for-byte comparison with the Hyperliquid testnet captures in
//! `fixtures/testnet-rejections/` (issue #35, `docs/compat/testnet-rejections.md`).
//!
//! The captures had their signatures removed. `tests/data/testnet-rejection-signatures.json`
//! holds the same signatures, re-made offline with the capture's throwaway key (never funded)
//! by `hyperliquid-python-sdk` 0.24.0: eth_account signs deterministically (RFC 6979), so each
//! one equals what was posted, tampering included, and the recovered addresses in the captures
//! (including the "wrong signer" ones of cases 17, 18, 21 and 34) must come out exactly.
//!
//! Every capture is of a signer with no account, so the server runs with `auto_create = false`
//! (and the default `default_source = "testnet"`, which is what testnet itself verifies with).
//! Each case compares the HTTP status, the `Content-Type` and the body bytes.

mod common;

use common::*;
use sb_server::ServerConfig;
use serde_json::Value;

fn signatures() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/testnet-rejection-signatures.json");
    serde_json::from_str(&std::fs::read_to_string(&path).expect("signatures")).expect("json")
}

async fn check(case: &str) {
    let fx = {
        let path = repo().join(format!("fixtures/testnet-rejections/{case}.json"));
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        serde_json::from_str::<Value>(&text).expect("fixture json")
    };
    assert_eq!(fx["case"], case);
    let mut body = fx["request_action"].clone();
    let sig = &signatures()[case];
    if fx["signature_removed"] == true {
        assert!(sig.is_object(), "{case}: no signature on file");
        body["signature"] = sig.clone();
    }

    let t = start_with(ServerConfig {
        auto_create: false,
        ..config()
    })
    .await;
    let r = t
        .http
        .post(format!("{}/exchange", t.base))
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&body).expect("body"))
        .send()
        .await
        .expect("request");
    let status = r.status().as_u16();
    let content_type = r
        .headers()
        .get("content-type")
        .map(|v| v.to_str().expect("ascii").to_owned());
    let bytes = r.bytes().await.expect("body");

    let expected_body = match &fx["response"] {
        Value::String(text) if status == 422 => text.clone(),
        other => serde_json::to_string(other).expect("ser"),
    };
    assert_eq!(
        (
            status,
            content_type.as_deref(),
            String::from_utf8_lossy(&bytes).into_owned()
        ),
        (
            u16::try_from(fx["http_status"].as_u64().expect("status")).expect("u16"),
            fx["content_type"].as_str(),
            expected_body
        ),
        "{case}"
    );
}

macro_rules! cases {
    ($($name:ident => $case:literal,)*) => {
        $(
            #[tokio::test]
            async fn $name() {
                check($case).await;
            }
        )*
    };
}

cases! {
    c01_valid_order_unfunded => "01-valid-order-unfunded",
    c02_tick_size => "02-tick-size",
    c03_lot_size => "03-lot-size",
    c04_min_notional => "04-min-notional",
    c05_bad_asset => "05-bad-asset",
    c06_price_band => "06-price-band",
    c07_invalid_tif => "07-invalid-tif",
    c08_reduce_only_no_position => "08-reduce-only-no-position",
    c09_bad_trigger_px => "09-bad-trigger-px",
    c10_cancel_unknown_oid => "10-cancel-unknown-oid",
    c11_modify_unknown_oid => "11-modify-unknown-oid",
    c12_leverage_above_max => "12-leverage-above-max",
    c13_isolated_margin_no_position => "13-isolated-margin-no-position",
    c14_nonce_too_old => "14-nonce-too-old",
    c15_nonce_too_new => "15-nonce-too-new",
    c16_expires_after_past => "16-expires-after-past",
    c17_wrong_signature_r_flipped => "17-wrong-signature-r-flipped",
    c18_mainnet_source_signature => "18-mainnet-source-signature",
    c19_zero_size => "19-zero-size",
    c20_zero_price => "20-zero-price",
    c21_trailing_zero_price => "21-trailing-zero-price",
    c22_schedule_cancel_too_soon => "22-schedule-cancel-too-soon",
    c23_noop => "23-noop",
    c24_empty_order_batch => "24-empty-order-batch",
    c25_unknown_action_type => "25-unknown-action-type",
    c26_missing_signature => "26-missing-signature",
    c27_usd_class_transfer_unfunded => "27-usd-class-transfer-unfunded",
    c28_approve_agent_unfunded => "28-approve-agent-unfunded",
    c29_vault_address_unknown => "29-vault-address-unknown",
    c30_user_signed_mainnet_chain_on_testnet => "30-user-signed-mainnet-chain-on-testnet",
    c31_price_as_number => "31-price-as-number",
    c32_negative_size => "32-negative-size",
    c33_cloid_malformed => "33-cloid-malformed",
    c34_missing_grouping => "34-missing-grouping",
    c35_sig_v_as_0_1 => "35-sig-v-as-0-1",
    c36_sig_r_s_zero_padded_68 => "36-sig-r-s-zero-padded-68",
    c37_sig_r_uppercase_hex => "37-sig-r-uppercase-hex",
    c38_sig_v_29 => "38-sig-v-29",
    c39_nonce_as_string => "39-nonce-as-string",
    c40_builder_unapproved => "40-builder-unapproved",
    c41_sig_r_no_0x_prefix => "41-sig-r-no-0x-prefix",
}

/// Every capture file has a test above.
#[test]
fn every_capture_is_covered() {
    let src = include_str!("testnet_rejections.rs");
    let mut n = 0;
    for entry in std::fs::read_dir(repo().join("fixtures/testnet-rejections")).expect("dir") {
        let name = entry.expect("entry").file_name();
        let case = name.to_str().expect("utf8").trim_end_matches(".json");
        assert!(
            src.contains(&format!("=> \"{case}\"")),
            "{case} has no test"
        );
        n += 1;
    }
    assert_eq!(n, 41);
}
