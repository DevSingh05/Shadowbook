//! Shapes that have no recording in `fixtures/` but are quoted verbatim in `docs/spec/`:
//! user websocket channels, subscription normalisation, client messages, `/exchange` responses,
//! and the number rules.

use rust_decimal::Decimal;
use sb_types::common::{Cloid, HexAddress};
use sb_types::exchange::{ActionStatus, ExchangeResponse};
use sb_types::info::{InfoRequest, Meta};
use sb_types::num::{
    ActionNum, MarketKind, Num, is_valid_price, is_valid_size, round_price, round_size,
    to_response_string,
};
use sb_types::ws::{ClientMessage, PostRequest, ServerMessage, Subscription, UserEvent};

const U: &str = "0x469f00000000000000000000000000000000d7d8";

fn dec(s: &str) -> Decimal {
    s.parse().expect("decimal")
}

/// Server frames quoted in websocket.md sections 4-6 and 8 (elided `...` strings are still
/// strings, so the frames are used as printed; elided arrays were filled with nothing).
#[test]
fn spec_server_frames_round_trip_byte_for_byte() {
    let frames = [
        r#"{"channel":"pong"}"#,
        r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades","coin":"SOL"}}}"#,
        r#"{"channel":"subscriptionResponse","data":{"method":"unsubscribe","subscription":{"type":"candle","interval":"1m","coin":"SOL"}}}"#,
        r##"{"channel":"allMids","data":{"mids":{"#114910":"0.5","#114911":"0.5","@1":"13.3815","BTC":"59160.5","kPEPE":"0.0031"}}}"##,
        r#"{"channel":"allMids","data":{"dex":"xyz","mids":{"xyz:AAOI":"1.0","xyz:AAPL":"2.5"}}}"#,
        r#"{"channel":"l2","data":{"u":{"c":"xyz:XYZ100","t":1795215807827,"l":[[{"p":"25366.0","s":"6.2046"}],[{"p":"25375.0","s":"3.6114"}]],"r":[[],[]]}}}"#,
        r#"{"channel":"trades","data":[{"coin":"SOL","side":"A","px":"69.347","sz":"0.66","time":1795215430866,"hash":"0xed0e27bc3d15fcefee8704493d3ed00202c100a1d8191bc190d6d30efc19d6da","tid":576622015178212,"users":["0xa7ee50426a609c0829c0b810e261e3f400e8345c","0x7b7f72a28fe109fa703eeed7984f2a8a68fedee2"]}]}"#,
        r#"{"channel":"bbo","data":{"coin":"SOL","time":1795215431140,"bbo":[{"px":"69.332","sz":"13.0","n":1},{"px":"69.333","sz":"1015.35","n":2}]}}"#,
        r#"{"channel":"bbo","data":{"coin":"SOL","time":1795215431140,"bbo":[null,{"px":"69.333","sz":"1015.35","n":2}]}}"#,
        r#"{"channel":"candle","data":{"t":1795215420000,"T":1795215479999,"s":"SOL","i":"1m","o":"69.345","c":"69.348","h":"69.35","l":"69.344","v":"12.57","n":10}}"#,
        r#"{"channel":"activeAssetCtx","data":{"coin":"SOL","ctx":{"funding":"-0.0000158768","openInterest":"4303586.4000000013","prevDayPx":"73.216","dayNtlVlm":"262549387.6117399931","premium":"-0.0005605591","oraclePx":"69.395","markPx":"69.347","midPx":"69.3475","impactPxs":["69.347","69.3561"],"dayBaseVlm":"3742437.8100000005"}}}"#,
        r#"{"channel":"activeSpotAssetCtx","data":{"coin":"@107","ctx":{"prevDayPx":"67.1","dayNtlVlm":"140712479.0496501625","markPx":"61.566","midPx":"61.5655","circulatingSupply":"301492761.164275229","coin":"@107","totalSupply":"998706961.712272048","dayBaseVlm":"2244771.2499999995"}}}"#,
        r#"{"channel":"activeAssetData","data":{"user":"0x469f...d7d8","coin":"BTC","leverage":{"type":"cross","value":20},"maxTradeSzs":["0.33871","0.33871"],"availableToTrade":["1000.0","1000.0"],"markPx":"59047.0"}}"#,
        r#"{"channel":"activeAssetData","data":{"user":"0x469f...d7d8","coin":"BTC","leverage":{"type":"isolated","value":5,"rawUsd":"12.5"},"maxTradeSzs":["0.33871","0.33871"],"availableToTrade":["1000.0","1000.0"],"markPx":"59047.0"}}"#,
        r#"{"channel":"notification","data":{"notification":"Resting order filled: Bought 13001 BLUR at $0.007432"}}"#,
        r#"{"channel":"webData3","data":{"userState":{"agentAddress":null,"agentValidUntil":null,"cumLedger":"100012020.9399999976","serverTime":1795215636614,"isVault":true,"user":"0x469f...d7d8"},"perpDexStates":[{"totalVaultEquity":"0.0","perpsAtOpenInterestCap":["CANTO","FTM"]},{"totalVaultEquity":"0.0"}]}}"#,
        r#"{"channel":"clearinghouseState","data":{"dex":"","user":"0x469f...d7d8","clearinghouseState":{"marginSummary":{"accountValue":"1000.0","totalNtlPos":"0.0","totalRawUsd":"1000.0","totalMarginUsed":"0.0"},"crossMarginSummary":{"accountValue":"1000.0","totalNtlPos":"0.0","totalRawUsd":"1000.0","totalMarginUsed":"0.0"},"crossMaintenanceMarginUsed":"0.0","withdrawable":"1000.0","assetPositions":[],"time":1795215630580}}}"#,
        r#"{"channel":"allDexsClearinghouseState","data":{"user":"0x469f...d7d8","clearinghouseStates":[["",{"marginSummary":{"accountValue":"1000.0","totalNtlPos":"0.0","totalRawUsd":"1000.0","totalMarginUsed":"0.0"},"crossMarginSummary":{"accountValue":"1000.0","totalNtlPos":"0.0","totalRawUsd":"1000.0","totalMarginUsed":"0.0"},"crossMaintenanceMarginUsed":"0.0","withdrawable":"1000.0","assetPositions":[],"time":1795215630580}]]}}"#,
        r#"{"channel":"openOrders","data":{"dex":"ALL_DEXS","user":"0x9aa5...58af","orders":[{"coin":"xyz:NVDA","side":"A","limitPx":"129.95","sz":"212.09","oid":612023286474,"timestamp":1795216398197,"triggerCondition":"N/A","isTrigger":false,"triggerPx":"0.0","children":[],"isPositionTpsl":false,"reduceOnly":false,"orderType":"Limit","origSz":"212.09","tif":"Alo","cloid":null}]}}"#,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"xyz:NVDA","side":"A","limitPx":"129.94","sz":"235.389","oid":612023321959,"timestamp":1795216400258,"origSz":"235.389"},"status":"open","statusTimestamp":1795216400258}]}"#,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"@107","side":"B","limitPx":"61.342","sz":"163.02","oid":612019513221,"timestamp":1795215952008,"origSz":"163.02","cloid":"0x1234567890abcdef1234567890abcdef"},"status":"canceled","statusTimestamp":1795215953024}]}"#,
        r#"{"channel":"user","data":{"fills":[{"coin":"ZRO","px":"1.1628","sz":"170.0","side":"A","time":1795215590769,"startPosition":"22163.8","dir":"Close Long","closedPnl":"-8.1447","hash":"0xf2e9...b873","oid":612015964476,"crossed":false,"fee":"0.0","tid":893387628130680,"feeToken":"USDC","twapId":null}]}}"#,
        r#"{"channel":"user","data":{"funding":{"time":1795215600008,"coin":"BTC","usdc":"0.074131","szi":"-0.10023","fundingRate":"0.0000125","nSamples":null}}}"#,
        r#"{"channel":"user","data":{"nonUserCancel":[{"coin":"MINA","oid":612015931787}]}}"#,
        r#"{"channel":"user","data":{"liquidation":{"lid":7,"liquidator":"0x1","liquidated_user":"0x2","liquidated_ntl_pos":"10.5","liquidated_account_value":"1.0"}}}"#,
        r#"{"channel":"userFills","data":{"isSnapshot":true,"user":"0x010461c1...703a","fills":[]}}"#,
        r#"{"channel":"userFills","data":{"user":"0x010461c1...703a","fills":[{"coin":"kFLOKI","px":"0.016154","sz":"987.0","side":"A","time":1795215567660,"startPosition":"1487906.0","dir":"Close Long","closedPnl":"-1.349229","hash":"0x033a...039d","oid":612015799376,"crossed":true,"fee":"0.002295","tid":668683271834815,"feeToken":"USDC","twapId":null}]}}"#,
        r#"{"channel":"userFundings","data":{"isSnapshot":true,"user":"U","fundings":[{"time":1795212000074,"coin":"ZETA","usdc":"-0.147223","szi":"434929.8","fundingRate":"0.0000125","nSamples":null}]}}"#,
        r#"{"channel":"userFundings","data":{"user":"U","fundings":[]}}"#,
        r#"{"channel":"userNonFundingLedgerUpdates","data":{"isSnapshot":true,"user":"U","nonFundingLedgerUpdates":[{"time":1743346768761,"hash":"0xfcd9...e1ad","delta":{"type":"vaultDeposit","vault":"0x0104...703a","usdc":"14523232.8222349994"}}]}}"#,
        r#"{"channel":"userNonFundingLedgerUpdates","data":{"user":"U","nonFundingLedgerUpdates":[]}}"#,
        r#"{"channel":"userTwapSliceFills","data":{"isSnapshot":true,"user":"U","twapSliceFills":[]}}"#,
        r#"{"channel":"userTwapHistory","data":{"isSnapshot":true,"user":"U","history":[]}}"#,
        r#"{"channel":"twapStates","data":{"dex":"","user":"U","states":[]}}"#,
        r#"{"channel":"spotState","data":{"user":"U","spotState":{"balances":[]}}}"#,
        r#"{"channel":"fastAssetCtxs","data":"VZO7TgQxDEX/JfXI8jN2toRfoENT0VIgoFvtv+OVkDMuR2ducnyt"}"#,
        r#"{"channel":"post","data":{"id":123,"response":{"type":"info","payload":{"type":"l2Book","data":{"coin":"ETH","time":1795215538740,"levels":[[],[]]}}}}}"#,
        r#"{"channel":"post","data":{"id":131,"response":{"type":"info","payload":{"type":"openOrders","data":[]}}}}"#,
        r#"{"channel":"post","data":{"id":126,"response":{"type":"error","payload":"500 Internal Server Error"}}}"#,
        r#"{"channel":"post","data":{"id":18446744073709551615,"response":{"type":"action","payload":{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":88383}}]}}}}}}"#,
        r#"{"channel":"error","data":"Already subscribed: {\"type\":\"trades\",\"coin\":\"ENA\"}"}"#,
    ];
    for raw in frames {
        let msg: ServerMessage = serde_json::from_str(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
        assert_eq!(serde_json::to_string(&msg).expect("ser"), raw);
    }
    assert!(serde_json::from_str::<ServerMessage>(r#"{"channel":"nope","data":1}"#).is_err());
}

/// The table in websocket.md section 4: what a client sends and what the server echoes.
#[test]
fn subscriptions_normalise_like_the_server() {
    let upper = U.to_uppercase().replace("0X", "0x");
    let cases = [
        (
            r#"{"type":"l2Book","coin":"SOL"}"#.to_owned(),
            r#"{"type":"l2Book","coin":"SOL","nSigFigs":null,"mantissa":null,"fast":false}"#
                .to_owned(),
        ),
        (
            r#"{"fast":true,"mantissa":5,"nSigFigs":5,"coin":"HYPE","type":"l2Book"}"#.to_owned(),
            r#"{"type":"l2Book","coin":"HYPE","nSigFigs":5,"mantissa":5,"fast":true}"#.to_owned(),
        ),
        (
            r#"{"type":"l2","c":"BTC"}"#.to_owned(),
            r#"{"type":"l2","c":"BTC","s":null,"m":null}"#.to_owned(),
        ),
        (
            r#"{"type":"candle","coin":"SOL","interval":"1m"}"#.to_owned(),
            r#"{"type":"candle","interval":"1m","coin":"SOL"}"#.to_owned(),
        ),
        (
            format!(r#"{{"type":"userFills","user":"{U}"}}"#),
            format!(r#"{{"type":"userFills","user":"{U}","aggregateByTime":false}}"#),
        ),
        (
            format!(r#"{{"type":"clearinghouseState","user":"{U}"}}"#),
            format!(r#"{{"type":"clearinghouseState","dex":"","user":"{U}"}}"#),
        ),
        (
            format!(r#"{{"type":"openOrders","user":"{U}"}}"#),
            format!(r#"{{"type":"openOrders","dex":"","user":"{U}"}}"#),
        ),
        (
            format!(r#"{{"type":"twapStates","user":"{U}"}}"#),
            format!(r#"{{"type":"twapStates","dex":"","user":"{U}"}}"#),
        ),
        (
            format!(r#"{{"type":"spotState","user":"{U}"}}"#),
            format!(r#"{{"type":"spotState","user":"{U}","ignorePortfolioMargin":false}}"#),
        ),
        (
            format!(r#"{{"type":"user","user":"{U}"}}"#),
            format!(r#"{{"type":"userEvents","user":"{U}"}}"#),
        ),
        (
            r#"{"type":"trades","coin":"ENA","extra":true}"#.to_owned(),
            r#"{"type":"trades","coin":"ENA"}"#.to_owned(),
        ),
        (
            format!(r#"{{"type":"orderUpdates","user":"{upper}"}}"#),
            format!(r#"{{"type":"orderUpdates","user":"{U}"}}"#),
        ),
        (
            r#"{"type":"allMids"}"#.to_owned(),
            r#"{"type":"allMids"}"#.to_owned(),
        ),
        (
            r#"{"type":"allMids","dex":"xyz"}"#.to_owned(),
            r#"{"type":"allMids","dex":"xyz"}"#.to_owned(),
        ),
        (
            r#"{"type":"fastAssetCtxs"}"#.to_owned(),
            r#"{"type":"fastAssetCtxs"}"#.to_owned(),
        ),
        (
            r#"{"type":"activeAssetCtx","coin":"btc"}"#.to_owned(),
            r#"{"type":"activeAssetCtx","coin":"btc"}"#.to_owned(),
        ),
    ];
    for (sent, echoed) in &cases {
        let sub: Subscription =
            serde_json::from_str(sent).unwrap_or_else(|e| panic!("{sent}: {e}"));
        assert_eq!(&sub.normalized_json(), echoed, "sent {sent}");
        // The echo is a fixed point.
        let again: Subscription = serde_json::from_str(echoed).expect("echo parses");
        assert_eq!(again, sub);
    }

    // `user` and `userEvents` are the same subscription; `fast` makes a different one.
    let a: Subscription =
        serde_json::from_str(&format!(r#"{{"type":"user","user":"{U}"}}"#)).expect("a");
    let b: Subscription =
        serde_json::from_str(&format!(r#"{{"type":"userEvents","user":"{U}"}}"#)).expect("b");
    assert_eq!(a, b);
    let slow: Subscription =
        serde_json::from_str(r#"{"type":"l2Book","coin":"BTC"}"#).expect("slow");
    let fast: Subscription =
        serde_json::from_str(r#"{"type":"l2Book","coin":"BTC","fast":true}"#).expect("fast");
    assert_ne!(slow, fast);

    assert_eq!(
        serde_json::to_string(&ServerMessage::already_subscribed(&fast)).expect("ser"),
        r#"{"channel":"error","data":"Already subscribed: {\"type\":\"l2Book\",\"coin\":\"BTC\",\"nSigFigs\":null,\"mantissa\":null,\"fast\":true}"}"#
    );
    let lower: Subscription =
        serde_json::from_str(r#"{"type":"activeAssetCtx","coin":"btc"}"#).expect("lower");
    assert_eq!(
        serde_json::to_string(&ServerMessage::invalid_subscription(&lower)).expect("ser"),
        r#"{"channel":"error","data":"Invalid subscription {\"type\":\"activeAssetCtx\",\"coin\":\"btc\"}"}"#
    );
    assert_eq!(
        serde_json::to_string(&ServerMessage::parse_error("not json at all")).expect("ser"),
        r#"{"channel":"error","data":"Error parsing JSON into valid websocket request: not json at all"}"#
    );

    // Things mainnet answers with a parse error.
    for bad in [
        r#"{"type":"notAChannel"}"#.to_owned(),
        format!(r#"{{"type":"webData2","user":"{U}"}}"#),
        r#"{"type":"candle","coin":"SOL","interval":"7m"}"#.to_owned(),
        r#"{"type":"trades"}"#.to_owned(),
        r#"{"type":"orderUpdates","user":"0x1234"}"#.to_owned(),
    ] {
        assert!(serde_json::from_str::<Subscription>(&bad).is_err(), "{bad}");
    }
}

#[test]
fn client_messages() {
    let ping: ClientMessage =
        serde_json::from_str(r#"{"method":"ping","id":5}"#).expect("ping with extras");
    assert_eq!(ping, ClientMessage::Ping);
    assert_eq!(
        serde_json::to_string(&ping).expect("ser"),
        r#"{"method":"ping"}"#
    );

    let sub: ClientMessage = serde_json::from_str(
        r#" { "method" : "subscribe", "subscription" : { "type" : "bbo", "coin" : "BTC" } } "#,
    )
    .expect("whitespace is accepted");
    assert!(matches!(
        sub,
        ClientMessage::Subscribe {
            subscription: Subscription::Bbo { .. }
        }
    ));
    assert_eq!(
        serde_json::to_string(&sub).expect("ser"),
        r#"{"method":"subscribe","subscription":{"type":"bbo","coin":"BTC"}}"#
    );
    let unsub: ClientMessage = serde_json::from_str(
        r#"{"method":"unsubscribe","subscription":{"type":"trades","coin":"DOGE"}}"#,
    )
    .expect("unsub");
    assert!(matches!(unsub, ClientMessage::Unsubscribe { .. }));

    let raw = r#"{"method":"post","id":18446744073709551615,"request":{"type":"info","payload":{"type":"l2Book","coin":"ETH","nSigFigs":2,"mantissa":null}}}"#;
    let post: ClientMessage = serde_json::from_str(raw).expect("post");
    let ClientMessage::Post {
        id,
        request:
            PostRequest::Info(InfoRequest::L2Book {
                n_sig_figs,
                mantissa,
                ..
            }),
    } = &post
    else {
        panic!("not an l2Book post: {post:?}")
    };
    assert_eq!((*id, *n_sig_figs, *mantissa), (u64::MAX, Some(2), None));

    let action = r#"{"method":"post","id":1,"request":{"type":"action","payload":{"action":{"type":"noop"},"nonce":1,"signature":{"r":"0x1","s":"0x2","v":28},"vaultAddress":null}}}"#;
    assert!(matches!(
        serde_json::from_str::<ClientMessage>(action).expect("action post"),
        ClientMessage::Post {
            request: PostRequest::Action(_),
            ..
        }
    ));

    for bad in [
        "not json at all",
        r#"{"method":"nope"}"#,
        r#"{"method":"subscribe"}"#,
        r#"{"method":"subscribe","subscription":"trades"}"#,
        r#"{"method":"post","request":{"type":"info","payload":{"type":"meta"}}}"#,
        r#"{"method":"post","id":"1","request":{"type":"info","payload":{"type":"meta"}}}"#,
        r#"{"method":"post","id":-1,"request":{"type":"info","payload":{"type":"meta"}}}"#,
        r#"{"method":"post","id":1.5,"request":{"type":"info","payload":{"type":"meta"}}}"#,
        r#"{"method":"post","id":1,"request":{"type":"explorer","payload":{}}}"#,
        r#"{"method":"post","id":1,"request":{"type":"info","payload":{}}}"#,
        r#"{"method":"post","id":1,"request":{"type":"info","payload":{"type":"l2Book"}}}"#,
    ] {
        assert!(serde_json::from_str::<ClientMessage>(bad).is_err(), "{bad}");
    }
}

/// exchange.md section 12, every body printed there.
#[test]
fn exchange_responses_round_trip() {
    let bodies = [
        r#"{"status":"err","response":"User or API Wallet 0x0000000000000000000000000000000000000000 does not exist."}"#,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":77738308}}]}}}"#,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.02","avgPx":"1891.4","oid":77747314}}]}}}"#,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order must have minimum value of $10."}]}}}"#,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":1,"cloid":"0x1234567890abcdef1234567890abcdef"}},"waitingForFill","waitingForTrigger"]}}}"#,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled."}]}}}"#,
        r#"{"status":"ok","response":{"type":"default"}}"#,
        r#"{"status":"ok","response":{"type":"twapOrder","data":{"status":{"running":{"twapId":77738308}}}}}"#,
        r#"{"status":"ok","response":{"type":"twapOrder","data":{"status":{"error":"Invalid TWAP duration: 1 min(s)"}}}}"#,
        r#"{"status":"ok","response":{"type":"twapCancel","data":{"status":"success"}}}"#,
        r#"{"status":"ok","response":{"type":"twapCancel","data":{"status":{"error":"TWAP was never placed, already canceled, or filled."}}}}"#,
        r#"{"status":"ok","response":{"type":"trailingStop","data":{"oid":77738308}}}"#,
    ];
    for raw in bodies {
        let r: ExchangeResponse =
            serde_json::from_str(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
        assert_eq!(serde_json::to_string(&r).expect("ser"), raw);
    }

    // Built from engine values, the numbers come out in the server's form.
    let built = ExchangeResponse::order(vec![
        ActionStatus::Filled {
            total_sz: Num(dec("0.0200")),
            avg_px: Num(dec("1891")),
            oid: 7,
            cloid: None,
        },
        ActionStatus::Error("Order must have minimum value of $10.".to_owned()),
    ]);
    assert_eq!(
        serde_json::to_string(&built).expect("ser"),
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.02","avgPx":"1891.0","oid":7}},{"error":"Order must have minimum value of $10."}]}}}"#
    );
    assert_eq!(
        serde_json::to_string(&ExchangeResponse::default_ok()).expect("ser"),
        bodies[7]
    );
    assert_eq!(
        serde_json::to_string(&ExchangeResponse::cancel(vec![ActionStatus::Success])).expect("ser"),
        bodies[5]
    );
    assert!(matches!(
        ExchangeResponse::error("x"),
        ExchangeResponse::Err(_)
    ));
    // An unknown status variant must be an error, as it is for the Rust SDK.
    assert!(
        serde_json::from_str::<ExchangeResponse>(
            r#"{"status":"ok","response":{"type":"order","data":{"statuses":["queued"]}}}"#
        )
        .is_err()
    );
}

#[test]
fn response_numbers_always_have_a_decimal_point() {
    for (input, wire) in [
        ("59122", "59122.0"),
        ("0", "0.0"),
        ("-0.0", "0.0"),
        ("0.0702090", "0.070209"),
        ("1.10865", "1.10865"),
        ("100.000", "100.0"),
        ("-8.1447", "-8.1447"),
        ("3220538.2477540001", "3220538.2477540001"),
        ("39685702172.8099975586", "39685702172.8099975586"),
    ] {
        assert_eq!(to_response_string(dec(input)), wire);
        assert_eq!(
            serde_json::to_string(&Num(dec(input))).expect("ser"),
            format!("\"{wire}\"")
        );
    }
    assert_eq!(
        serde_json::from_str::<Num>("\"1.231e-05\"").expect("sci"),
        Num(dec("0.00001231"))
    );
    assert!(serde_json::from_str::<Num>("\"abc\"").is_err());
    assert!(
        serde_json::from_str::<Num>("1.5").is_err(),
        "decimals are strings on the wire"
    );
    assert_eq!(Num::ZERO.to_string(), "0.0");
    assert_eq!("2.50".parse::<Num>().expect("parse").get(), dec("2.5"));
}

#[test]
fn action_numbers() {
    assert_eq!(
        ActionNum::new(dec("62083.0")).expect("new").as_str(),
        "62083"
    );
    assert_eq!(
        ActionNum::new(dec("0.00001231")).expect("new").as_str(),
        "0.00001231"
    );
    assert!(ActionNum::new(dec("0.123456789")).is_err());
    let raw = ActionNum::parse("100.0").expect("parse");
    assert_eq!(
        (raw.as_str(), raw.value(), raw.is_canonical()),
        ("100.0", dec("100"), false)
    );
    assert!(ActionNum::parse("0.3").expect("parse").is_canonical());
    assert!(ActionNum::parse("x").is_err());
}

/// info.md section 3.2 examples.
#[test]
fn price_and_size_precision_rules() {
    use MarketKind::{Perp, Spot};
    assert!(is_valid_price(dec("1234.5"), 0, Perp));
    assert!(!is_valid_price(dec("1234.56"), 0, Perp));
    assert!(is_valid_price(dec("0.001234"), 0, Perp));
    assert!(!is_valid_price(dec("0.0012345"), 0, Perp));
    assert!(is_valid_price(dec("0.01234"), 1, Perp));
    assert!(!is_valid_price(dec("0.012345"), 1, Perp));
    // Integers are always valid, however many digits; trailing zeros do not count.
    assert!(is_valid_price(dec("123456"), 5, Perp));
    assert!(is_valid_price(dec("123456.0"), 5, Perp));
    assert!(is_valid_price(dec("59122.0"), 5, Perp));
    assert!(!is_valid_price(dec("59122.5"), 5, Perp));
    // Spot allows 8 - szDecimals decimals.
    assert!(is_valid_price(dec("0.070209"), 0, Spot));
    assert!(is_valid_price(dec("0.00001234"), 0, Spot));
    assert!(!is_valid_price(dec("0.00001234"), 0, Perp));
    assert!(
        !is_valid_price(dec("0.5"), 9, Spot),
        "szDecimals above MAX_DECIMALS leaves no decimals"
    );

    assert_eq!(round_price(dec("1234.56"), 0, Perp), dec("1234.6"));
    assert_eq!(round_price(dec("0.0012345678"), 0, Perp), dec("0.001235"));
    assert_eq!(round_price(dec("62083.123"), 5, Perp), dec("62083"));
    assert_eq!(round_price(dec("123456.7"), 0, Perp), dec("123460"));
    assert_eq!(round_price(dec("0.070209123"), 0, Spot), dec("0.070209"));
    assert!(is_valid_price(
        round_price(dec("69.34567"), 2, Perp),
        2,
        Perp
    ));

    assert!(is_valid_size(dec("0.001"), 5));
    assert!(is_valid_size(dec("0.00100"), 3));
    assert!(!is_valid_size(dec("0.0001"), 3));
    assert!(is_valid_size(dec("12"), 0));
    assert_eq!(round_size(dec("0.123456"), 4), dec("0.1235"));
    assert_eq!(round_size(dec("7.9"), 0), dec("8"));
}

/// info.md section 1.6.
#[test]
fn address_and_cloid_parsing() {
    let lower = "0xcb331197e84f135ab9ed6fb51cd9757c0bd29d0d";
    for ok in [
        "0xCB331197E84f135AB9Ed6FB51Cd9757c0bd29d0D",
        "0xCB331197E84F135AB9ED6FB51CD9757C0BD29D0D",
        lower,
        "cb331197e84f135ab9ed6fb51cd9757c0bd29d0d",
    ] {
        assert_eq!(HexAddress::parse(ok).expect(ok).as_str(), lower);
    }
    for bad in [
        "0XCB331197E84f135AB9Ed6FB51Cd9757c0bd29d0D",
        "0x1234",
        "0xzz331197e84f135ab9ed6fb51cd9757c0bd29d0d",
        "",
        "0xcb331197e84f135ab9ed6fb51cd9757c0bd29d0d00",
    ] {
        assert!(HexAddress::parse(bad).is_err(), "{bad}");
    }
    assert!(serde_json::from_str::<HexAddress>("5").is_err());
    assert!(serde_json::from_str::<HexAddress>("null").is_err());

    assert_eq!(
        Cloid::parse("0xC5AE38BFE5546AFF224A000000727413")
            .expect("cloid")
            .as_str(),
        "0xc5ae38bfe5546aff224a000000727413"
    );
    for bad in ["0x1234", "123", "c5ae38bfe5546aff224a000000727413"] {
        assert!(Cloid::parse(bad).is_err(), "{bad}");
    }
    let by_cloid: InfoRequest = serde_json::from_str(&format!(
        r#"{{"type":"orderStatus","user":"{lower}","oid":"0xC5AE38BFE5546AFF224A000000727413"}}"#
    ))
    .expect("orderStatus by cloid");
    assert!(
        serde_json::to_string(&by_cloid)
            .expect("ser")
            .ends_with(r#""oid":"0xc5ae38bfe5546aff224a000000727413"}"#)
    );
    for bad_oid in [r#""123""#, r#""0x1234""#, "-1", "1.5"] {
        let body = format!(r#"{{"type":"orderStatus","user":"{lower}","oid":{bad_oid}}}"#);
        assert!(
            serde_json::from_str::<InfoRequest>(&body).is_err(),
            "{body}"
        );
    }
}

/// Upstream may add keys at any time; market-data responses must keep parsing.
#[test]
fn unknown_upstream_fields_are_ignored() {
    let meta: Meta = serde_json::from_str(
        r#"{"universe":[{"szDecimals":5,"name":"BTC","maxLeverage":40,"marginTableId":56,"brandNew":{"x":1}}],"marginTables":[],"collateralToken":0,"alsoNew":[1,2]}"#,
    )
    .expect("extra keys ignored");
    assert_eq!(
        serde_json::to_string(&meta).expect("ser"),
        r#"{"universe":[{"szDecimals":5,"name":"BTC","maxLeverage":40,"marginTableId":56}],"marginTables":[],"collateralToken":0}"#
    );
    let frame: ServerMessage = serde_json::from_str(
        r#"{"channel":"bbo","data":{"coin":"SOL","time":1,"bbo":[null,null],"seq":9},"extra":true}"#,
    )
    .expect("extra keys ignored");
    assert!(matches!(frame, ServerMessage::Bbo(_)));
    let ev: ServerMessage =
        serde_json::from_str(r#"{"channel":"user","data":{"nonUserCancel":[]}}"#).expect("event");
    assert!(matches!(
        ev,
        ServerMessage::User(UserEvent::NonUserCancel(_))
    ));
}
