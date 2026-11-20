//! Every `/info` fixture must deserialize into the typed response for its request type and
//! re-serialize to identical JSON (key order and string-vs-number types included).

mod support;

use std::collections::BTreeSet;

use sb_types::{InfoRequest, InfoResponse};
use serde_json::Value;
use support::{check_exact, fixtures, read};

const ALL_TYPES: [&str; 29] = [
    "meta",
    "metaAndAssetCtxs",
    "allMids",
    "l2Book",
    "candleSnapshot",
    "fundingHistory",
    "predictedFundings",
    "spotMeta",
    "spotMetaAndAssetCtxs",
    "perpDexs",
    "allPerpMetas",
    "exchangeStatus",
    "clearinghouseState",
    "spotClearinghouseState",
    "openOrders",
    "frontendOpenOrders",
    "orderStatus",
    "historicalOrders",
    "userFills",
    "userFillsByTime",
    "userFunding",
    "userFees",
    "userRateLimit",
    "portfolio",
    "extraAgents",
    "userRole",
    "maxBuilderFee",
    "referral",
    "subAccounts",
];

fn fixture_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(fixtures("info"))
        .expect("fixtures/info")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|n| n.strip_suffix(".request.json").map(str::to_owned))
        .collect();
    names.sort();
    names
}

#[test]
fn every_info_fixture_round_trips() {
    let names = fixture_names();
    let mut failures = Vec::new();
    let mut seen_types = BTreeSet::new();

    for name in &names {
        let request_text = read(&fixtures("info").join(format!("{name}.request.json")));
        let response_text = read(&fixtures("info").join(format!("{name}.response.json")));
        let result = (|| -> Result<(), String> {
            let request: InfoRequest =
                serde_json::from_str(&request_text).map_err(|e| format!("request: {e}"))?;
            let expected_type = name.split("__").next().unwrap_or(name);
            if request.type_name() != expected_type {
                return Err(format!("request parsed as {}", request.type_name()));
            }
            // The request's own tag must survive a round trip.
            let reparsed: InfoRequest =
                serde_json::from_value(serde_json::to_value(&request).map_err(|e| e.to_string())?)
                    .map_err(|e| format!("request reparse: {e}"))?;
            if reparsed != request {
                return Err("request does not round-trip".to_owned());
            }
            seen_types.insert(request.type_name());
            let expected: Value =
                serde_json::from_str(&response_text).map_err(|e| format!("fixture json: {e}"))?;
            let typed = InfoResponse::from_json(&request, &response_text)
                .map_err(|e| format!("response: {e}"))?;
            check_exact(&expected, &typed)
        })();
        if let Err(e) = result {
            failures.push(format!("{name}: {e}"));
        }
    }

    println!(
        "info conformance: {}/{} fixtures round-trip",
        names.len() - failures.len(),
        names.len()
    );
    assert!(
        names.len() >= 80,
        "expected the full fixture set, found {}",
        names.len()
    );
    assert!(
        failures.is_empty(),
        "fixtures that do not round-trip:\n{}",
        failures.join("\n")
    );
    let missing: Vec<_> = ALL_TYPES
        .iter()
        .filter(|t| !seen_types.contains(*t))
        .collect();
    assert!(
        missing.is_empty(),
        "request types with no fixture: {missing:?}"
    );
}

#[test]
fn index_lists_exactly_the_fixtures_on_disk() {
    let index: Vec<Value> =
        serde_json::from_str(&read(&fixtures("info").join("_index.json"))).expect("_index.json");
    let indexed: BTreeSet<String> = index
        .iter()
        .filter_map(|e| e["fixture"].as_str().map(str::to_owned))
        .collect();
    let on_disk: BTreeSet<String> = fixture_names().into_iter().collect();
    assert_eq!(indexed, on_disk);
}

/// Probes where Shadowbook deliberately differs from mainnet (info.md section 1.5): the request
/// is answered 200 upstream but must not parse here.
const ACCEPTED_DEVIATIONS: [&str; 3] =
    [r#"{"type":5}"#, r#"{"type":0}"#, r#"{"type":"portfolio"}"#];

/// Parses the first JSON value of a body, ignoring trailing bytes, as the live server does.
fn parse_request(body: &str) -> Result<InfoRequest, String> {
    let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Value>();
    let first = stream
        .next()
        .ok_or("empty body")?
        .map_err(|e| e.to_string())?;
    serde_json::from_value(first).map_err(|e| e.to_string())
}

#[test]
fn malformed_probes_parse_or_fail_like_mainnet() {
    let probes: Vec<Value> =
        serde_json::from_str(&read(&fixtures("info").join("_errors.json"))).expect("_errors.json");
    let mut checked = 0;
    let mut failures = Vec::new();
    for p in &probes {
        let case = p["case"].as_str().unwrap_or("?");
        let status = p["status"].as_u64().unwrap_or(0);
        let json_post = p["method"] == "POST"
            && p["path"] == "/info"
            && p["requestContentType"]
                .as_str()
                .is_some_and(|c| c.starts_with("application/json"));
        let Some(body) = p["requestBody"].as_str() else {
            continue;
        };
        // 400/404/405/415 are decided by the HTTP layer before the body reaches these types.
        if !json_post || !matches!(status, 200 | 422 | 500) {
            continue;
        }
        checked += 1;
        let parsed = parse_request(body);
        let should_parse = status != 422 && !ACCEPTED_DEVIATIONS.contains(&body);
        match (should_parse, parsed) {
            (true, Err(e)) => failures.push(format!("{case}: {body} should parse ({status}): {e}")),
            (false, Ok(r)) => {
                failures.push(format!("{case}: {body} should be rejected, got {r:?}"))
            }
            _ => {}
        }
    }
    println!(
        "info error probes: {}/{checked} behave like mainnet",
        checked - failures.len()
    );
    assert!(checked >= 50, "only {checked} probes were applicable");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
