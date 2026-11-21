//! Reproduces every vector in `fixtures/signing/` (generated from the official
//! Python SDK) and checks the edge cases around them.

use std::path::Path;

use sb_signing::{
    Address, L1_DOMAIN_SEPARATOR, Scheme, Signature, SigningError, Source, action_scheme,
    address_from_private_key, l1_action_hash, l1_hash_preimage, l1_signing_digest, l1_struct_hash,
    msgpack_encode, parse_optional_address, recover_address, recover_l1_candidates,
    recover_l1_signer, recover_user_signed_signer, scheme_for_action_type, sign_l1_action,
    sign_user_signed_action, user_signed_digest, user_signed_type,
};
use serde_json::{Value, json};

fn load(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/signing")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    serde_json::from_str(&text).expect("fixture is JSON")
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::from("0x");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key]
        .as_str()
        .unwrap_or_else(|| panic!("fixture key {key} is not a string"))
}

fn key_of(v: &Value) -> [u8; 32] {
    let digits = text(v, "privateKey").strip_prefix("0x").expect("0x key");
    assert_eq!(digits.len(), 64);
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).expect("hex key");
    }
    out
}

fn vectors(file: &Value) -> &Vec<Value> {
    file["vectors"].as_array().expect("vectors array")
}

fn l1_vector(name: &str) -> Value {
    let file = load("l1_actions.json");
    vectors(&file)
        .iter()
        .find(|v| v["name"] == name)
        .unwrap_or_else(|| panic!("no vector {name}"))
        .clone()
}

struct L1Inputs {
    action: Value,
    nonce: u64,
    vault: Option<Address>,
    expires: Option<u64>,
}

fn l1_inputs(v: &Value) -> L1Inputs {
    L1Inputs {
        action: v["action"].clone(),
        nonce: v["nonce"].as_u64().expect("nonce"),
        vault: parse_optional_address(v.get("vaultAddress"), "vaultAddress").expect("vault"),
        expires: v["expiresAfter"].as_u64(),
    }
}

const NETWORKS: [(&str, Source); 2] = [("mainnet", Source::Mainnet), ("testnet", Source::Testnet)];

#[test]
fn l1_vectors_reproduce_hash_signature_and_signer() {
    let file = load("l1_actions.json");
    let all = vectors(&file);
    assert_eq!(all.len(), 31, "fixture changed; update this count");
    for v in all {
        let name = text(v, "name");
        let key = key_of(v);
        let signer = text(v, "signerAddress").to_lowercase();
        let i = l1_inputs(v);
        let (vault, expires) = (i.vault.as_ref(), i.expires);

        assert_eq!(action_scheme(&i.action).unwrap(), Scheme::L1, "{name}");
        assert_eq!(
            address_from_private_key(&key).unwrap().to_string(),
            signer,
            "{name}"
        );
        assert_eq!(
            hex(&msgpack_encode(&i.action).unwrap()),
            text(v, "actionMsgpack"),
            "{name} msgpack"
        );
        assert_eq!(
            hex(&l1_hash_preimage(&i.action, i.nonce, vault, expires).unwrap()),
            text(v, "hashPreimage"),
            "{name} preimage"
        );
        let hash = l1_action_hash(&i.action, i.nonce, vault, expires).unwrap();
        assert_eq!(hex(&hash), text(v, "actionHash"), "{name} action hash");

        for (block, source) in NETWORKS {
            let b = &v[block];
            let ctx = format!("{name}/{block}");
            assert_eq!(text(b, "source"), source.as_str(), "{ctx}");
            assert_eq!(
                hex(&L1_DOMAIN_SEPARATOR),
                text(b, "domainSeparator"),
                "{ctx}"
            );
            assert_eq!(
                hex(&l1_struct_hash(&hash, source)),
                text(b, "structHash"),
                "{ctx}"
            );
            let digest = l1_signing_digest(&hash, source);
            assert_eq!(hex(&digest), text(b, "signingDigest"), "{ctx}");

            // Signing reproduces the SDK's signature, in wire and padded form.
            let signed = sign_l1_action(&key, &i.action, i.nonce, vault, expires, source).unwrap();
            assert_eq!(signed.to_value(), b["signature"], "{ctx} signature");
            assert_eq!(signed.r_hex(), text(b, "r32"), "{ctx}");
            assert_eq!(signed.s_hex(), text(b, "s32"), "{ctx}");
            assert_eq!(u64::from(signed.v), b["v"].as_u64().unwrap(), "{ctx}");

            // Recovery from the wire signature (possibly unpadded r/s).
            let wire = Signature::from_value(&b["signature"]).unwrap();
            assert_eq!(wire, signed, "{ctx}");
            let expected = text(b, "recoveredAddressLower");
            assert_eq!(expected, signer, "{ctx}");
            assert_eq!(
                recover_address(&digest, &wire).unwrap().to_string(),
                expected
            );
            let one = recover_l1_signer(&i.action, i.nonce, vault, expires, &wire, source).unwrap();
            assert_eq!(one.to_string(), expected, "{ctx}");

            // The right network yields the signer, the other one does not.
            let both = recover_l1_candidates(&i.action, i.nonce, vault, expires, &wire).unwrap();
            assert_eq!(both.action_hash, hash, "{ctx}");
            assert_eq!(both.get(source).to_string(), expected, "{ctx}");
            assert_ne!(both.mainnet, both.testnet, "{ctx}");
            assert_eq!(
                both.both()
                    .iter()
                    .filter(|(_, a)| a.to_string() == signer)
                    .count(),
                1,
                "{ctx}"
            );
        }
    }
}

#[test]
fn user_signed_vectors_reproduce_digest_signature_and_signer() {
    let file = load("user_signed_actions.json");
    let all = vectors(&file);
    assert_eq!(all.len(), 9, "fixture changed; update this count");
    for v in all {
        let name = text(v, "name");
        let key = key_of(v);
        let signer = text(v, "signerAddress").to_lowercase();
        for (block, source) in NETWORKS {
            let b = &v[block];
            let ctx = format!("{name}/{block}");
            let action = &b["action"];
            assert_eq!(action_scheme(action).unwrap(), Scheme::UserSigned, "{ctx}");
            assert_eq!(text(action, "hyperliquidChain"), source.hyperliquid_chain());

            let d = user_signed_digest(action).unwrap();
            assert_eq!(d.ty.primary_type, text(v, "primaryType"), "{ctx}");
            let fixture_fields: Vec<(&str, &str)> = v["eip712Types"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| (text(f, "name"), text(f, "type")))
                .collect();
            let our_fields: Vec<(&str, &str)> =
                d.ty.fields
                    .iter()
                    .map(|(n, t)| (*n, t.solidity_name()))
                    .collect();
            assert_eq!(our_fields, fixture_fields, "{ctx} type fields");
            assert_eq!(
                hex(&d.domain_separator),
                text(b, "domainSeparator"),
                "{ctx}"
            );
            assert_eq!(hex(&d.struct_hash), text(b, "structHash"), "{ctx}");
            assert_eq!(hex(&d.digest), text(b, "signingDigest"), "{ctx}");

            let signed = sign_user_signed_action(&key, action).unwrap();
            assert_eq!(signed.to_value(), b["signature"], "{ctx} signature");
            assert_eq!(signed.r_hex(), text(b, "r32"), "{ctx}");
            assert_eq!(signed.s_hex(), text(b, "s32"), "{ctx}");

            let wire = Signature::from_value(&b["signature"]).unwrap();
            let recovered = recover_user_signed_signer(action, &wire).unwrap();
            assert_eq!(
                recovered.to_string(),
                text(b, "recoveredAddressLower"),
                "{ctx}"
            );
            assert_eq!(recovered.to_string(), signer, "{ctx}");
        }
    }
}

#[test]
fn unpadded_r_and_s_are_left_padded() {
    // The fixtures contain real signatures with 63- and 62-digit r values.
    let v = l1_vector("order_gtc_with_cloid_sdk_test");
    let b = &v["mainnet"];
    assert_eq!(text(&b["signature"], "r").len(), 2 + 63);
    let wire = Signature::from_value(&b["signature"]).unwrap();
    assert_eq!(wire.r_hex(), text(b, "r32"));
    let padded = json!({"r": b["r32"], "s": b["s32"], "v": b["v"]});
    assert_eq!(Signature::from_value(&padded).unwrap(), wire);

    let v = l1_vector("dummy_with_vault_sdk_test");
    let b = &v["mainnet"];
    assert_eq!(text(&b["signature"], "r").len(), 2 + 62);
    assert_eq!(
        Signature::from_value(&b["signature"]).unwrap().r_hex(),
        text(b, "r32")
    );

    // Odd and tiny lengths, either hex case, and round-tripping to the wire.
    let s = Signature::from_value(&json!({"r": "0xABC", "s": "0x1", "v": 28})).unwrap();
    assert_eq!(s.r[30..], [0x0a, 0xbc]);
    assert!(s.r[..30].iter().all(|b| *b == 0));
    assert_eq!(s.s[31], 1);
    assert_eq!(s.to_value(), json!({"r": "0xabc", "s": "0x1", "v": 28}));
    // Without the `0x` prefix (Hyperliquid accepts it: testnet capture 41).
    assert_eq!(
        Signature::from_value(&json!({"r": "ABC", "s": "1", "v": 28})).unwrap(),
        s
    );
    let wire = s.to_value();
    let keys: Vec<&String> = wire.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["r", "s", "v"]);
    // serde goes through the same code.
    let via_serde: Signature = serde_json::from_value(s.to_value()).unwrap();
    assert_eq!(via_serde, s);
    assert_eq!(serde_json::to_value(s).unwrap(), s.to_value());
}

#[test]
fn reordered_action_keys_change_the_hash() {
    let v = l1_vector("order_gtc_with_cloid");
    let i = l1_inputs(&v);
    let original = l1_action_hash(&i.action, i.nonce, None, None).unwrap();

    // Same content, cloid moved to the front of the order: equal as JSON,
    // different bytes, different hash, and the signature no longer recovers.
    let order = i.action["orders"][0].as_object().unwrap();
    let mut moved = serde_json::Map::new();
    moved.insert("c".to_owned(), order["c"].clone());
    for (k, val) in order {
        moved.insert(k.clone(), val.clone());
    }
    let mut reordered = i.action.clone();
    reordered["orders"][0] = Value::Object(moved);
    assert_eq!(reordered, i.action, "same JSON content");
    let changed = l1_action_hash(&reordered, i.nonce, None, None).unwrap();
    assert_ne!(changed, original);

    let wire = Signature::from_value(&v["mainnet"]["signature"]).unwrap();
    let signer = text(&v, "signerAddress").to_lowercase();
    let c = recover_l1_candidates(&reordered, i.nonce, None, None, &wire).unwrap();
    assert_ne!(c.mainnet.to_string(), signer);
    assert_ne!(c.testnet.to_string(), signer);

    // Parsing text keeps the order of the text.
    let a: Value = serde_json::from_str(r#"{"type":"noop","x":1}"#).unwrap();
    let b: Value = serde_json::from_str(r#"{"x":1,"type":"noop"}"#).unwrap();
    assert_ne!(msgpack_encode(&a).unwrap(), msgpack_encode(&b).unwrap());
}

#[test]
fn vault_and_expires_after_shape_the_preimage() {
    let action = json!({"type": "noop"});
    let packed = msgpack_encode(&action).unwrap();
    let vault: Address = "0x1719884EB866cb12b2287399b15f7db5e7d775ea"
        .parse()
        .unwrap();
    let nonce = 0x0102_0304_0506_0708_u64;
    let nonce_bytes = [1u8, 2, 3, 4, 5, 6, 7, 8];

    let plain = l1_hash_preimage(&action, nonce, None, None).unwrap();
    assert_eq!(plain, [&packed[..], &nonce_bytes, &[0]].concat());

    let with_vault = l1_hash_preimage(&action, nonce, Some(&vault), None).unwrap();
    assert_eq!(
        with_vault,
        [&packed[..], &nonce_bytes, &[1], vault.as_bytes()].concat()
    );

    let with_expiry = l1_hash_preimage(&action, nonce, None, Some(9)).unwrap();
    assert_eq!(
        with_expiry,
        [
            &packed[..],
            &nonce_bytes,
            &[0],
            &[0],
            &[0, 0, 0, 0, 0, 0, 0, 9]
        ]
        .concat()
    );

    let with_both = l1_hash_preimage(&action, nonce, Some(&vault), Some(9)).unwrap();
    assert_eq!(with_both.len(), with_vault.len() + 9);

    let hashes = [
        l1_action_hash(&action, nonce, None, None).unwrap(),
        l1_action_hash(&action, nonce, Some(&vault), None).unwrap(),
        l1_action_hash(&action, nonce, None, Some(9)).unwrap(),
        l1_action_hash(&action, nonce, Some(&vault), Some(9)).unwrap(),
        l1_action_hash(&action, nonce + 1, None, None).unwrap(),
    ];
    for (a, x) in hashes.iter().enumerate() {
        for y in &hashes[a + 1..] {
            assert_ne!(x, y);
        }
    }

    // The four fixture combinations, and what dropping a field does to recovery.
    let v = l1_vector("order_with_vault_and_expires_after");
    let i = l1_inputs(&v);
    assert!(i.vault.is_some() && i.expires.is_some());
    let wire = Signature::from_value(&v["testnet"]["signature"]).unwrap();
    let signer = text(&v, "signerAddress").to_lowercase();
    let ok = recover_l1_candidates(&i.action, i.nonce, i.vault.as_ref(), i.expires, &wire).unwrap();
    assert_eq!(ok.testnet.to_string(), signer);
    for (vault, expires) in [(None, i.expires), (i.vault.as_ref(), None), (None, None)] {
        let c = recover_l1_candidates(&i.action, i.nonce, vault, expires, &wire).unwrap();
        assert_ne!(c.testnet.to_string(), signer);
        assert_ne!(c.mainnet.to_string(), signer);
    }

    // null and absent both mean "no vault"; casing of the hex is irrelevant.
    assert_eq!(parse_optional_address(None, "vaultAddress").unwrap(), None);
    assert_eq!(
        parse_optional_address(Some(&Value::Null), "vaultAddress").unwrap(),
        None
    );
    let upper = json!("0x1719884EB866CB12B2287399B15F7DB5E7D775EA");
    assert_eq!(
        parse_optional_address(Some(&upper), "vaultAddress").unwrap(),
        Some(vault)
    );
    assert_eq!(
        vault.to_string(),
        "0x1719884eb866cb12b2287399b15f7db5e7d775ea"
    );
}

#[test]
fn msgpack_uses_the_smallest_encoding() {
    let enc = |v: Value| msgpack_encode(&v).unwrap();
    assert_eq!(enc(json!(null)), [0xc0]);
    assert_eq!(enc(json!(false)), [0xc2]);
    assert_eq!(enc(json!(true)), [0xc3]);
    assert_eq!(enc(json!(0)), [0x00]);
    assert_eq!(enc(json!(127)), [0x7f]);
    assert_eq!(enc(json!(128)), [0xcc, 0x80]);
    assert_eq!(enc(json!(255)), [0xcc, 0xff]);
    assert_eq!(enc(json!(256)), [0xcd, 0x01, 0x00]);
    assert_eq!(enc(json!(65535)), [0xcd, 0xff, 0xff]);
    assert_eq!(enc(json!(65536)), [0xce, 0, 1, 0, 0]);
    assert_eq!(enc(json!(4294967295u64)), [0xce, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(enc(json!(4294967296u64)), [0xcf, 0, 0, 0, 1, 0, 0, 0, 0]);
    assert_eq!(
        enc(json!(u64::MAX)),
        [0xcf, 255, 255, 255, 255, 255, 255, 255, 255]
    );
    assert_eq!(enc(json!(-1)), [0xff]);
    assert_eq!(enc(json!(-32)), [0xe0]);
    assert_eq!(enc(json!(-33)), [0xd0, 0xdf]);
    assert_eq!(enc(json!(-128)), [0xd0, 0x80]);
    assert_eq!(enc(json!(-129)), [0xd1, 0xff, 0x7f]);
    assert_eq!(enc(json!(-32768)), [0xd1, 0x80, 0x00]);
    assert_eq!(enc(json!(-32769)), [0xd2, 0xff, 0xff, 0x7f, 0xff]);
    assert_eq!(
        enc(json!(-2147483649i64)),
        [0xd3, 255, 255, 255, 255, 127, 255, 255, 255]
    );
    assert_eq!(enc(json!(1.5)), [0xcb, 0x3f, 0xf8, 0, 0, 0, 0, 0, 0]);
    assert_eq!(enc(json!("")), [0xa0]);
    assert_eq!(enc(json!("a".repeat(31)))[0], 0xbf);
    assert_eq!(enc(json!("a".repeat(32)))[..2], [0xd9, 32]);
    assert_eq!(enc(json!("a".repeat(256)))[..3], [0xda, 1, 0]);
    assert_eq!(enc(json!("a".repeat(65536)))[..5], [0xdb, 0, 1, 0, 0]);
    assert_eq!(enc(json!("é")), [0xa2, 0xc3, 0xa9]);
    assert_eq!(enc(json!([1, 2])), [0x92, 1, 2]);
    assert_eq!(enc(json!(vec![0; 15]))[0], 0x9f);
    assert_eq!(enc(json!(vec![0; 16]))[..3], [0xdc, 0, 16]);
    assert_eq!(enc(json!(vec![0; 65536]))[..5], [0xdd, 0, 1, 0, 0]);
    assert_eq!(enc(json!({"a": 1})), [0x81, 0xa1, b'a', 1]);
    let big: serde_json::Map<String, Value> =
        (0..16).map(|n| (format!("k{n:02}"), json!(n))).collect();
    assert_eq!(enc(Value::Object(big))[..3], [0xde, 0, 16]);
}

#[test]
fn scheme_is_reported_per_action_type() {
    for ty in [
        "approveAgent",
        "approveBuilderFee",
        "usdClassTransfer",
        "usdSend",
        "spotSend",
        "withdraw3",
        "sendAsset",
        "tokenDelegate",
        "userDexAbstraction",
        "userSetAbstraction",
        "convertToMultiSigUser",
    ] {
        assert_eq!(scheme_for_action_type(ty), Scheme::UserSigned, "{ty}");
        let t = user_signed_type(ty).unwrap();
        assert_eq!(t.fields[0].0, "hyperliquidChain");
        assert!(t.encode_type().starts_with("HyperliquidTransaction:"));
    }
    for ty in [
        "order",
        "cancel",
        "cancelByCloid",
        "modify",
        "batchModify",
        "noop",
        "whatever",
    ] {
        assert_eq!(scheme_for_action_type(ty), Scheme::L1, "{ty}");
        assert!(user_signed_type(ty).is_none());
    }
    assert_eq!(
        user_signed_type("withdraw3").unwrap().encode_type(),
        "HyperliquidTransaction:Withdraw(string hyperliquidChain,string destination,string amount,uint64 time)"
    );
    assert_eq!(
        user_signed_type("tokenDelegate").unwrap().encode_type(),
        "HyperliquidTransaction:TokenDelegate(string hyperliquidChain,address validator,uint64 wei,bool isUndelegate,uint64 nonce)"
    );
}

#[test]
fn user_signed_details() {
    let file = load("user_signed_actions.json");
    let find = |name: &str| {
        vectors(&file)
            .iter()
            .find(|v| v["name"] == name)
            .unwrap_or_else(|| panic!("no vector {name}"))
            .clone()
    };
    let named = find("approve_agent_named");
    let action = named["mainnet"]["action"].clone();
    let base = user_signed_digest(&action).unwrap();

    // Key order and unknown keys do not matter in this scheme.
    let mut shuffled = serde_json::Map::new();
    for (k, v) in action.as_object().unwrap().iter().rev() {
        shuffled.insert(k.clone(), v.clone());
    }
    shuffled.insert("extra".to_owned(), json!(1));
    assert_eq!(user_signed_digest(&Value::Object(shuffled)).unwrap(), base);

    // `address` fields ignore hex case; the chain id and chain name do not.
    let mut lower = action.clone();
    lower["agentAddress"] = json!(text(&action, "agentAddress").to_lowercase());
    assert_eq!(user_signed_digest(&lower).unwrap().digest, base.digest);
    let mut other_chain = action.clone();
    other_chain["signatureChainId"] = json!("0x1");
    let d = user_signed_digest(&other_chain).unwrap();
    assert_ne!(d.domain_separator, base.domain_separator);
    assert_eq!(d.struct_hash, base.struct_hash);
    let mut testnet = action.clone();
    testnet["hyperliquidChain"] = json!("Testnet");
    assert_eq!(
        hex(&user_signed_digest(&testnet).unwrap().digest),
        text(&named["testnet"], "signingDigest")
    );

    // A missing or null agentName is signed as the empty string.
    let unnamed = find("approve_agent_unnamed");
    let posted = unnamed["mainnet"]["action"].clone();
    assert!(posted.get("agentName").is_none());
    let mut explicit = posted.clone();
    explicit["agentName"] = json!("");
    let mut null = posted.clone();
    null["agentName"] = Value::Null;
    let want = user_signed_digest(&posted).unwrap().digest;
    assert_eq!(user_signed_digest(&explicit).unwrap().digest, want);
    assert_eq!(user_signed_digest(&null).unwrap().digest, want);

    // `string` fields are hashed exactly as sent: "100.0" is not "100".
    let transfer = find("usd_class_transfer_to_perp")["mainnet"]["action"].clone();
    let mut normalised = transfer.clone();
    normalised["amount"] = json!("100");
    assert_ne!(
        user_signed_digest(&transfer).unwrap().digest,
        user_signed_digest(&normalised).unwrap().digest
    );
}

#[test]
fn malformed_signatures_are_errors() {
    let bad = |v: Value| Signature::from_value(&v).unwrap_err();
    let r = "0x41ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3";
    assert!(matches!(
        bad(json!("0x00")),
        SigningError::InvalidSignature(_)
    ));
    assert!(matches!(
        bad(json!({"s": r, "v": 27})),
        SigningError::InvalidSignature(_)
    ));
    assert!(matches!(
        bad(json!({"r": r, "v": 27})),
        SigningError::InvalidSignature(_)
    ));
    assert!(matches!(
        bad(json!({"r": r, "s": r})),
        SigningError::InvalidSignature(_)
    ));
    assert!(matches!(
        bad(json!({"r": 5, "s": r, "v": 27})),
        SigningError::InvalidSignature(_)
    ));
    assert!(matches!(
        bad(json!({"r": r, "s": r, "v": "27"})),
        SigningError::InvalidSignature(_)
    ));
    for v in [
        json!(2),
        json!(26),
        json!(29),
        json!(-1),
        json!(27.5),
        json!(1000),
    ] {
        let e = bad(json!({"r": r, "s": r, "v": v}));
        assert!(matches!(e, SigningError::InvalidRecoveryId(_)), "{v}: {e}");
    }
    for r_bad in ["", "0x", "0xzz", "0x 1", &format!("0x{}", "1".repeat(65))] {
        let e = bad(json!({"r": r_bad, "s": r, "v": 27}));
        assert!(
            matches!(
                e,
                SigningError::InvalidHex {
                    what: "signature.r",
                    ..
                }
            ),
            "{r_bad}: {e}"
        );
    }
    assert!(matches!(
        bad(json!({"r": r, "s": "0xg", "v": 28})),
        SigningError::InvalidHex {
            what: "signature.s",
            ..
        }
    ));
    assert!(Signature::new([1; 32], [1; 32], 5).is_err());
    assert_eq!(Signature::new([1; 32], [1; 32], 1).unwrap().v, 28);
    assert_eq!(
        Signature::from_value(&json!({"r": r, "s": r, "v": 0}))
            .unwrap()
            .v,
        27
    );

    // Well-formed objects that are not valid curve data fail at recovery.
    let digest = [7u8; 32];
    let zero = Signature::from_value(&json!({"r": "0x0", "s": "0x1", "v": 27})).unwrap();
    assert_eq!(
        recover_address(&digest, &zero),
        Err(SigningError::RecoveryFailed)
    );
    let over = Signature::new([0xff; 32], [1; 32], 27).unwrap();
    assert_eq!(
        recover_address(&digest, &over),
        Err(SigningError::RecoveryFailed)
    );
}

#[test]
fn malformed_actions_keys_and_addresses_are_errors() {
    let sig = Signature::new([1; 32], [2; 32], 27).unwrap();
    for not_object in [json!(null), json!("order"), json!([1]), json!(3)] {
        assert!(matches!(
            l1_action_hash(&not_object, 0, None, None),
            Err(SigningError::InvalidAction(_))
        ));
        assert!(matches!(
            action_scheme(&not_object),
            Err(SigningError::InvalidAction(_))
        ));
        assert!(matches!(
            recover_l1_candidates(&not_object, 0, None, None, &sig),
            Err(SigningError::InvalidAction(_))
        ));
        assert!(matches!(
            user_signed_digest(&not_object),
            Err(SigningError::InvalidAction(_))
        ));
    }
    assert!(matches!(
        action_scheme(&json!({})),
        Err(SigningError::InvalidAction(_))
    ));
    assert!(matches!(
        action_scheme(&json!({"type": 1})),
        Err(SigningError::InvalidAction(_))
    ));

    assert_eq!(
        user_signed_digest(&json!({"type": "order"})),
        Err(SigningError::NotUserSigned("order".to_owned()))
    );
    let good = json!({
        "type": "usdClassTransfer", "amount": "1", "toPerp": true, "nonce": 5,
        "signatureChainId": "0x66eee", "hyperliquidChain": "Testnet"
    });
    assert!(user_signed_digest(&good).is_ok());
    let without = |key: &str| {
        let mut a = good.clone();
        a.as_object_mut().unwrap().shift_remove(key);
        user_signed_digest(&a).unwrap_err()
    };
    let with = |key: &str, v: Value| {
        let mut a = good.clone();
        a[key] = v;
        user_signed_digest(&a).unwrap_err()
    };
    for key in [
        "amount",
        "toPerp",
        "nonce",
        "signatureChainId",
        "hyperliquidChain",
    ] {
        assert_eq!(
            without(key),
            SigningError::MissingField(key.to_owned()),
            "{key}"
        );
    }
    assert!(matches!(
        with("amount", json!(1)),
        SigningError::InvalidField {
            expected: "string",
            ..
        }
    ));
    assert!(matches!(
        with("toPerp", json!("true")),
        SigningError::InvalidField {
            expected: "bool",
            ..
        }
    ));
    for n in [json!(-1), json!(1.5), json!("5")] {
        assert!(matches!(
            with("nonce", n),
            SigningError::InvalidField {
                expected: "uint64",
                ..
            }
        ));
    }
    assert!(matches!(
        with("signatureChainId", json!(421614)),
        SigningError::InvalidField { .. }
    ));
    assert!(matches!(
        with("signatureChainId", json!("66eee")),
        SigningError::InvalidHex { .. }
    ));
    let agent = json!({
        "type": "approveAgent", "agentAddress": "0x1234", "nonce": 5,
        "signatureChainId": "0x66eee", "hyperliquidChain": "Testnet"
    });
    assert!(matches!(
        user_signed_digest(&agent),
        Err(SigningError::InvalidField {
            expected: "address",
            ..
        })
    ));

    for bad in [
        "",
        "0x",
        "1719884eb866cb12b2287399b15f7db5e7d775ea",
        "0x1719",
        "0x1719884eb866cb12b2287399b15f7db5e7d775eg",
        "0x1719884eb866cb12b2287399b15f7db5e7d775ea00",
    ] {
        assert!(
            matches!(
                bad.parse::<Address>(),
                Err(SigningError::InvalidAddress { .. })
            ),
            "{bad}"
        );
    }
    assert!(parse_optional_address(Some(&json!(5)), "vaultAddress").is_err());
    assert!(serde_json::from_value::<Address>(json!("nope")).is_err());

    let action = json!({"type": "noop"});
    assert_eq!(
        sign_l1_action(&[0; 32], &action, 0, None, None, Source::Mainnet),
        Err(SigningError::InvalidPrivateKey)
    );
    assert_eq!(
        address_from_private_key(&[0xff; 32]),
        Err(SigningError::InvalidPrivateKey)
    );
    assert_eq!(
        sign_user_signed_action(&[0; 32], &good),
        Err(SigningError::InvalidPrivateKey)
    );
}
