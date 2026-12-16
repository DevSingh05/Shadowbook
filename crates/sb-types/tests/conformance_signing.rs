//! Every action in the signing fixtures must parse into the typed action and re-serialize to
//! identical JSON, and `float_to_wire` must match the SDK vectors.

mod support;

use sb_types::exchange::{Action, ExchangeRequest, L1Action, UserSignedAction};
use sb_types::num::{NumError, float_to_wire, parse_decimal};
use serde_json::{Value, json};
use support::{check_exact, fixtures, read};

fn vectors(file: &str) -> Vec<Value> {
    let doc: Value = serde_json::from_str(&read(&fixtures("signing").join(file))).expect(file);
    doc["vectors"].as_array().expect("vectors").clone()
}

fn round_trip(action: &Value) -> Result<Action, String> {
    let typed: Action =
        serde_json::from_value(action.clone()).map_err(|e| format!("parse: {e}"))?;
    check_exact(action, &typed)?;
    Ok(typed)
}

/// The envelope a client would post for this vector must round-trip too.
fn envelope_round_trip(vector: &Value, action: &Value, signature: &Value) -> Result<(), String> {
    let envelope = json!({
        "action": action,
        "nonce": vector["nonce"],
        "signature": signature,
        "vaultAddress": vector["vaultAddress"],
        "expiresAfter": vector["expiresAfter"],
    });
    let typed: ExchangeRequest =
        serde_json::from_value(envelope.clone()).map_err(|e| format!("envelope: {e}"))?;
    check_exact(&envelope, &typed)
}

#[test]
fn every_l1_action_round_trips() {
    let vectors = vectors("l1_actions.json");
    let mut failures = Vec::new();
    let mut passed = 0;
    let mut rejected = Vec::new();
    for v in &vectors {
        let name = v["name"].as_str().unwrap_or("?");
        let action = &v["action"];
        // `dummy` is the SDK's own signing test action, not a Hyperliquid action: it must be
        // refused, not round-tripped.
        if action["type"] == "dummy" {
            match serde_json::from_value::<Action>(action.clone()) {
                Err(_) => rejected.push(name),
                Ok(a) => failures.push(format!("{name}: unknown action type parsed as {a:?}")),
            }
            continue;
        }
        let result = round_trip(action).and_then(|typed| {
            if !matches!(typed, Action::L1(_)) {
                return Err("parsed as a user-signed action".to_owned());
            }
            if typed.type_name() != action["type"] {
                return Err(format!("type_name {}", typed.type_name()));
            }
            envelope_round_trip(v, action, &v["mainnet"]["signature"])
        });
        match result {
            Ok(()) => passed += 1,
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    }
    println!(
        "l1 action conformance: {passed}/{} round-trip; rejected by design: {rejected:?}",
        vectors.len()
    );
    assert_eq!(vectors.len(), 31);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(rejected, ["dummy_with_vault_sdk_test"]);
    assert_eq!(passed, 30);
}

#[test]
fn every_user_signed_action_round_trips() {
    let vectors = vectors("user_signed_actions.json");
    let mut failures = Vec::new();
    let mut passed = 0;
    for v in &vectors {
        let name = v["name"].as_str().unwrap_or("?");
        for net in ["mainnet", "testnet"] {
            let action = &v[net]["action"];
            let result = round_trip(action).and_then(|typed| {
                let Action::UserSigned(u) = &typed else {
                    return Err("parsed as an L1 action".to_owned());
                };
                if u.type_name() != action["type"]
                    || u.signature_chain_id() != action["signatureChainId"]
                    || u.hyperliquid_chain() != action["hyperliquidChain"]
                {
                    return Err("accessors disagree with the JSON".to_owned());
                }
                envelope_round_trip(v, action, &v[net]["signature"])
            });
            match result {
                Ok(()) => passed += 1,
                Err(e) => failures.push(format!("{name}/{net}: {e}")),
            }
        }
    }
    println!(
        "user-signed action conformance: {passed}/{} round-trip",
        vectors.len() * 2
    );
    assert_eq!(vectors.len(), 9);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn float_to_wire_matches_the_sdk_vectors() {
    let doc: Value =
        serde_json::from_str(&read(&fixtures("signing").join("float_to_wire.json"))).expect("json");
    let ok = doc["ok"].as_array().expect("ok");
    let raises = doc["raises"].as_array().expect("raises");
    assert!(ok.len() >= 19 && raises.len() == 3);
    for case in ok {
        let input = case["input"].as_str().expect("input");
        let x = parse_decimal(input).expect("parse input");
        assert_eq!(
            float_to_wire(x).as_deref(),
            Ok(case["wire"].as_str().expect("wire")),
            "{input}"
        );
    }
    for case in raises {
        let input = case["input"].as_str().expect("input");
        let x = parse_decimal(input).expect("parse input");
        let err = float_to_wire(x).expect_err(input);
        assert!(matches!(err, NumError::Rounding(_)));
        assert!(
            err.to_string()
                .starts_with(case["error"].as_str().expect("error")),
            "{err}"
        );
    }
}

#[test]
fn optional_action_keys_and_unknown_types() {
    // Envelope as the Rust SDK sends it: different key order, no expiresAfter.
    let rs: ExchangeRequest = serde_json::from_value(json!({
        "action": {"type": "cancel", "cancels": [{"a": 0, "o": 1}], "f": true},
        "signature": {"r": "0x1", "s": "0x2", "v": 27},
        "nonce": 5,
        "vaultAddress": null
    }))
    .expect("rust sdk envelope");
    assert_eq!(rs.expires_after, None);
    let Action::L1(L1Action::Cancel(c)) = &rs.action else {
        panic!("not a cancel")
    };
    assert!(c.f);
    assert_eq!(
        serde_json::to_string(&rs.action).expect("ser"),
        r#"{"type":"cancel","cancels":[{"a":0,"o":1}],"f":true}"#
    );

    for (text, name) in [
        (r#"{"type":"noop"}"#, "noop"),
        (r#"{"type":"claimRewards"}"#, "claimRewards"),
        (
            r#"{"type":"twapOrder","twap":{"a":0,"b":true,"s":"1","r":false,"m":30,"t":true}}"#,
            "twapOrder",
        ),
        (r#"{"type":"twapCancel","a":0,"t":7}"#, "twapCancel"),
        (
            r#"{"type":"trailingStop","asset":0,"isBuy":true,"sz":"1","reduceOnly":true,"retracement":{"pct":"1.234%"},"activationPx":null}"#,
            "trailingStop",
        ),
        (
            r#"{"type":"trailingStop","asset":0,"isBuy":true,"sz":"1","reduceOnly":true,"retracement":{"px":"10"},"activationPx":"100"}"#,
            "trailingStop",
        ),
        (
            r#"{"type":"reserveRequestWeight","weight":10}"#,
            "reserveRequestWeight",
        ),
        (
            r#"{"type":"createSubAccount","name":"a"}"#,
            "createSubAccount",
        ),
        (
            r#"{"type":"subAccountTransfer","subAccountUser":"0x1","isDeposit":true,"usd":1000000}"#,
            "subAccountTransfer",
        ),
        (
            r#"{"type":"subAccountSpotTransfer","subAccountUser":"0x1","isDeposit":true,"token":"HYPE:0x1","amount":"1.5"}"#,
            "subAccountSpotTransfer",
        ),
        (
            r#"{"type":"subAccountModify","subAccountUser":"0x1","name":"b"}"#,
            "subAccountModify",
        ),
        (
            r#"{"type":"vaultTransfer","vaultAddress":"0x1","isDeposit":false,"usd":5}"#,
            "vaultTransfer",
        ),
        (
            r#"{"type":"evmUserModify","usingBigBlocks":true}"#,
            "evmUserModify",
        ),
        (
            r#"{"type":"spotUser","classTransfer":{"usdc":1000000,"toPerp":true}}"#,
            "spotUser",
        ),
        (
            r#"{"type":"topUpIsolatedOnlyMargin","asset":0,"leverage":"3"}"#,
            "topUpIsolatedOnlyMargin",
        ),
        (
            r#"{"type":"modify","oid":"0x1234567890abcdef1234567890abcdef","order":{"a":0,"b":true,"p":"1","s":"1","r":false,"t":{"limit":{"tif":"Alo"}}},"a":true}"#,
            "modify",
        ),
        (
            r#"{"destination":"0xAb","amount":"1","token":"PURR:0x1","time":1,"type":"spotSend","signatureChainId":"0x66eee","hyperliquidChain":"Mainnet"}"#,
            "spotSend",
        ),
        (
            r#"{"type":"sendAsset","destination":"0xAb","sourceDex":"","destinationDex":"spot","token":"USDC","amount":"1","fromSubAccount":"","nonce":1,"signatureChainId":"0x66eee","hyperliquidChain":"Mainnet"}"#,
            "sendAsset",
        ),
    ] {
        let a: Action = serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(a.type_name(), name);
        assert_eq!(serde_json::to_string(&a).expect("ser"), text, "{name}");
    }

    // Prices and sizes keep the client's text, canonical or not.
    let odd: Action = serde_json::from_str(
        r#"{"type":"order","orders":[{"a":0,"b":true,"p":"100.0","s":"-0","r":false,"t":{"limit":{"tif":"Gtc"}}}],"grouping":"na"}"#,
    )
    .expect("non-canonical numbers parse");
    let Action::L1(L1Action::Order(o)) = &odd else {
        panic!("not an order")
    };
    assert_eq!(o.orders[0].p.as_str(), "100.0");
    assert!(!o.orders[0].p.is_canonical());
    assert!(o.orders[0].s.is_canonical());
    assert!(
        serde_json::to_string(&odd)
            .expect("ser")
            .contains(r#""p":"100.0","s":"-0""#)
    );

    for bad in [
        r#"{"type":"nope"}"#,
        r#"{"orders":[]}"#,
        r#"{"type":5}"#,
        r#"{"type":"order","orders":[{"a":0,"b":true,"p":"abc","s":"1","r":false,"t":{"limit":{"tif":"Gtc"}}}],"grouping":"na"}"#,
        r#"{"type":"order","orders":[{"a":0,"b":true,"p":1,"s":"1","r":false,"t":{"limit":{"tif":"Gtc"}}}],"grouping":"na"}"#,
        r#"{"type":"order","orders":[],"grouping":"weird"}"#,
        r#"{"type":"usdSend","amount":"1"}"#,
    ] {
        assert!(serde_json::from_str::<Action>(bad).is_err(), "{bad}");
    }
    assert!(serde_json::from_str::<UserSignedAction>(r#"{"type":"order"}"#).is_err());
}

/// The typed L1 actions must msgpack to exactly the bytes the SDK hashed, so `sb-signing` can
/// hash a parsed action without keeping the client's JSON around.
#[test]
fn typed_l1_actions_msgpack_to_the_hashed_bytes() {
    let mut checked = 0;
    for v in vectors("l1_actions.json") {
        let name = v["name"].as_str().unwrap_or("?").to_owned();
        if v["action"]["type"] == "dummy" {
            continue;
        }
        let typed: L1Action = serde_json::from_value(v["action"].clone()).expect("parse action");
        // Every SDK already signs the canonical form, so canonicalizing changes nothing.
        assert_eq!(typed.canonical(), typed, "{name}");
        let bytes = rmp_serde::to_vec_named(&typed).expect("msgpack");
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            format!("0x{hex}"),
            v["actionMsgpack"].as_str().expect("actionMsgpack"),
            "{name}"
        );
        checked += 1;
    }
    assert_eq!(checked, 30);
}

/// What Hyperliquid's typed parse accepts and how it re-serializes it (testnet captures 21, 32,
/// 33 and 34; `L1Action::canonical`).
#[test]
fn canonical_reserialization_matches_the_testnet_captures() {
    let parse = |text: &str| serde_json::from_str::<L1Action>(text);
    // 34: a missing grouping is defaulted and then part of the hashed action.
    let a = parse(
        r#"{"type":"order","orders":[{"a":3,"b":true,"p":"50000","s":"0.001","r":false,"t":{"limit":{"tif":"Gtc"}}}]}"#,
    )
    .expect("grouping defaults");
    assert_eq!(
        serde_json::to_string(&a.canonical()).expect("ser"),
        r#"{"type":"order","orders":[{"a":3,"b":true,"p":"50000","s":"0.001","r":false,"t":{"limit":{"tif":"Gtc"}}}],"grouping":"na"}"#
    );
    // 21: numbers are printed back canonically; hex in lower case; key order is the struct's.
    let a = parse(
        r#"{"grouping":"na","type":"order","orders":[{"b":true,"a":3,"p":"50000.0","s":"1e-3","r":false,"t":{"trigger":{"tpsl":"sl","triggerPx":"-0","isMarket":true}},"c":"0x000000000000000000000000000000AB"}],"builder":{"b":"0x000000000000000000000000000000000000DEAD","f":10}}"#,
    )
    .expect("parses");
    assert_eq!(
        serde_json::to_string(&a.canonical()).expect("ser"),
        r#"{"type":"order","orders":[{"a":3,"b":true,"p":"50000","s":"0.001","r":false,"t":{"trigger":{"isMarket":true,"triggerPx":"0","tpsl":"sl"}},"c":"0x000000000000000000000000000000ab"}],"grouping":"na","builder":{"b":"0x000000000000000000000000000000000000dead","f":10}}"#
    );
    // `f: false` is dropped by the re-serialization (`exchange.md` 4.2).
    let a = parse(r#"{"type":"cancel","cancels":[{"a":0,"o":1}],"f":false}"#).expect("cancel");
    assert_eq!(
        serde_json::to_string(&a.canonical()).expect("ser"),
        r#"{"type":"cancel","cancels":[{"a":0,"o":1}]}"#
    );
    // The web UI's tif parses.
    assert!(
        parse(r#"{"type":"order","orders":[{"a":3,"b":true,"p":"1","s":"1","r":false,"t":{"limit":{"tif":"FrontendMarket"}}}],"grouping":"na"}"#)
            .is_ok()
    );
    // 32, 33 and friends: wire-type errors.
    for bad in [
        r#"{"type":"order","orders":[{"a":3,"b":true,"p":"50000","s":"-0.001","r":false,"t":{"limit":{"tif":"Gtc"}}}],"grouping":"na"}"#,
        r#"{"type":"order","orders":[{"a":3,"b":true,"p":"-1","s":"1","r":false,"t":{"limit":{"tif":"Gtc"}}}],"grouping":"na"}"#,
        r#"{"type":"order","orders":[{"a":3,"b":true,"p":"1","s":"1","r":false,"t":{"trigger":{"isMarket":true,"triggerPx":"-5","tpsl":"sl"}}}],"grouping":"na"}"#,
        r#"{"type":"order","orders":[{"a":3,"b":true,"p":"50000","s":"0.001","r":false,"t":{"limit":{"tif":"Gtc"}},"c":"0x12"}],"grouping":"na"}"#,
        r#"{"type":"order","orders":[],"grouping":"na","builder":{"b":"0xdead","f":1}}"#,
        r#"{"type":"cancelByCloid","cancels":[{"asset":0,"cloid":"abc"}]}"#,
        r#"{"type":"modify","oid":"0x12","order":{"a":0,"b":true,"p":"1","s":"1","r":false,"t":{"limit":{"tif":"Alo"}}}}"#,
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}
