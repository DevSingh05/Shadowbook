//! HIP-4 outcome markets against the live mainnet feed: buy shares of an outcome side, see them
//! as a `+enc` balance, sell them back. Needs the network, so it is opt-in:
//! `cargo test -p shadowbook-server --test outcomes_live -- --ignored --nocapture`.

mod common;

use common::*;
use rust_decimal::Decimal;
use sb_server::{Server, ServerConfig};
use sb_signing::Source;
use serde_json::{Value, json};

fn live() -> ServerConfig {
    ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        replay: None,
        // Outcome shares are bought with spot USDC; a unified account spends its one balance.
        unified_accounts: true,
        ..ServerConfig::default()
    }
}

fn balance(state: &Value, token: &str) -> Decimal {
    state["balances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["coin"] == token)
        .map_or(Decimal::ZERO, |b| {
            b["total"].as_str().unwrap().parse().unwrap()
        })
}

/// A price with at most 5 significant figures and 5 decimals, as outcome books quote.
fn px(p: Decimal) -> String {
    let p = p.round_sf(5).unwrap_or(p).round_dp(5).normalize();
    p.to_string()
}

#[tokio::test]
#[ignore = "live mainnet data; run with --ignored"]
async fn buy_and_sell_an_outcome_side_against_the_live_book() {
    let server = Server::start(live()).await.expect("server starts");
    let t = TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    // An outcome side with a two-sided book in the middle of the range.
    let mids = t.info(json!({"type": "allMids"})).await;
    let mut picked = None;
    for (coin, mid) in mids.as_object().unwrap() {
        let Some(enc) = coin.strip_prefix('#').and_then(|e| e.parse::<u32>().ok()) else {
            continue;
        };
        let mid: Decimal = mid.as_str().unwrap().parse().unwrap();
        if mid < Decimal::new(2, 1) || mid > Decimal::new(8, 1) {
            continue;
        }
        let book = t.info(json!({"type": "l2Book", "coin": coin})).await;
        let (Some(bid), Some(ask)) = (
            book["levels"][0][0]["px"].as_str(),
            book["levels"][1][0]["px"].as_str(),
        ) else {
            continue;
        };
        let (bid, ask): (Decimal, Decimal) = (bid.parse().unwrap(), ask.parse().unwrap());
        if ask - bid < Decimal::new(5, 2) {
            picked = Some((coin.clone(), enc, bid, ask));
            break;
        }
    }
    let (coin, enc, _, ask) = picked.expect("a liquid outcome side");
    eprintln!("trading {coin} at ask {ask}");
    let asset = 100_000_000 + enc;
    let w = Wallet::new(120, Source::Testnet);
    let shares = (Decimal::from(15) / ask).ceil();
    let limit = px((ask * Decimal::new(105, 2)).min(Decimal::new(99, 2)));
    let r = t
        .exchange(&w.l1(order_action(vec![limit_order(
            asset,
            true,
            &limit,
            &shares.to_string(),
        )])))
        .await;
    let filled = &statuses(&r)[0]["filled"];
    assert!(filled.is_object(), "{r}");
    let got: Decimal = filled["totalSz"].as_str().unwrap().parse().unwrap();
    let state = t
        .info(json!({"type": "spotClearinghouseState", "user": w.address}))
        .await;
    assert_eq!(balance(&state, &format!("+{enc}")), got, "{state}");
    assert!(balance(&state, "USDC") < Decimal::from(10_000), "{state}");

    // Sell them back into the bid.
    let book = t.info(json!({"type": "l2Book", "coin": coin})).await;
    let bid: Decimal = book["levels"][0][0]["px"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let limit = px((bid * Decimal::new(95, 2)).max(Decimal::new(1, 3)));
    // Sizes go on the wire without trailing zeros, as the SDKs send them: the signature hashes
    // that form, so "59.0" would recover a different (empty) signer.
    let sell = order_action(vec![limit_order(
        asset,
        false,
        &limit,
        &got.normalize().to_string(),
    )]);
    let r = t.exchange(&w.l1(sell)).await;
    assert!(statuses(&r)[0]["filled"].is_object(), "{r}");
    let state = t
        .info(json!({"type": "spotClearinghouseState", "user": w.address}))
        .await;
    assert_eq!(
        balance(&state, &format!("+{enc}")),
        Decimal::ZERO,
        "{state}"
    );
}

fn limit_order(asset: u32, buy: bool, px: &str, sz: &str) -> Value {
    limit(asset, buy, px, sz, "Ioc")
}

/// `userOutcome` conversions on a live question: split, negate, merge the question, merge the
/// pairs left. Every share made is unmade, so USDC ends where it started.
#[tokio::test]
#[ignore = "live mainnet data; run with --ignored"]
async fn split_negate_and_merge_on_a_live_question() {
    let server = Server::start(live()).await.expect("server starts");
    let t = TestServer {
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    let meta = t.info(json!({"type": "outcomeMeta"})).await;
    let usdc: Vec<u64> = meta["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["quoteToken"] == "USDC")
        .filter_map(|o| o["outcome"].as_u64())
        .collect();
    let ids = |v: &Value| -> Vec<u64> {
        v.as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_u64)
            .collect()
    };
    // A question with no settled leg, every leg USDC-quoted.
    let q = meta["questions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| {
            ids(&q["settledNamedOutcomes"]).is_empty()
                && ids(&q["namedOutcomes"])
                    .iter()
                    .chain([&q["fallbackOutcome"].as_u64().unwrap()])
                    .all(|o| usdc.contains(o))
        })
        .expect("an open USDC question");
    let question = q["question"].as_u64().unwrap();
    let fallback = q["fallbackOutcome"].as_u64().unwrap();
    let named = ids(&q["namedOutcomes"]);
    let x = named[0];
    eprintln!("question {question}: named {named:?}, fallback {fallback}");
    let w = Wallet::new(121, Source::Testnet);
    // The account exists (and holds its 10000) once it has acted.
    let usdc_of = |state: &Value| balance(state, "USDC");
    let state_of = || t.info(json!({"type": "spotClearinghouseState", "user": w.address}));
    let send = |inner: Value| {
        let mut a = json!({"type": "userOutcome"});
        a.as_object_mut()
            .unwrap()
            .extend(inner.as_object().unwrap().clone());
        w.l1(a)
    };
    let ok = |r: &Value| assert_eq!(r["status"], "ok", "{r}");

    let r = t
        .exchange(&send(
            json!({"splitOutcome": {"outcome": fallback, "amount": "1"}}),
        ))
        .await;
    assert_eq!(r["response"], "Cannot split fallback outcome", "{r}");

    ok(&t
        .exchange(&send(
            json!({"splitOutcome": {"outcome": x, "amount": "3"}}),
        ))
        .await);
    let start = usdc_of(&state_of().await) + Decimal::from(3);
    let s = state_of().await;
    assert_eq!(
        balance(&s, &format!("+{}", x * 10)),
        Decimal::from(3),
        "{s}"
    );
    assert_eq!(
        balance(&s, &format!("+{}", x * 10 + 1)),
        Decimal::from(3),
        "{s}"
    );

    ok(&t
        .exchange(&send(
            json!({"negateOutcome": {"question": question, "outcome": x, "amount": "1"}}),
        ))
        .await);
    let s = state_of().await;
    for o in named.iter().skip(1).chain([&fallback]) {
        assert_eq!(
            balance(&s, &format!("+{}", o * 10)),
            Decimal::ONE,
            "{o}: {s}"
        );
    }

    ok(&t
        .exchange(&send(
            json!({"mergeQuestion": {"question": question, "amount": null}}),
        ))
        .await);
    ok(&t
        .exchange(&send(
            json!({"mergeOutcome": {"outcome": x, "amount": null}}),
        ))
        .await);
    let s = state_of().await;
    for o in named.iter().chain([&fallback]) {
        for side in 0..2 {
            assert_eq!(
                balance(&s, &format!("+{}", o * 10 + side)),
                Decimal::ZERO,
                "{s}"
            );
        }
    }
    // Everything came back but the merge's fee, paid on its two "Merge Outcome" fills.
    let fills = t
        .info(json!({"type": "userFills", "user": w.address}))
        .await;
    let fees: Decimal = fills
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["dir"] == "Merge Outcome")
        .map(|f| f["fee"].as_str().unwrap().parse::<Decimal>().unwrap())
        .sum();
    assert!(fees > Decimal::ZERO, "{fills}");
    assert_eq!(usdc_of(&s), start - fees, "{s}");
}
