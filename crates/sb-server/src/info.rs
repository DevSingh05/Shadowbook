//! `POST /info`.
//!
//! Market-data types are answered from the feed cache where that is possible and otherwise
//! proxied upstream with the response bytes passed on unchanged. Account types are answered
//! from the engine's paper state. No request is ever proxied with the caller's address.

use std::time::Duration;

use bytes::Bytes;
use rust_decimal::Decimal;
use sb_engine::{Engine, OrderRef};
use sb_types::common::OidOrCloid;
use sb_types::info as winfo;
use sb_types::{InfoRequest, Num};
use serde::Serialize;
use serde_json::{Value, json};

use crate::format;
use crate::market::Upstream;
use crate::state::AppState;

/// Row caps of the paged account types (`info.md` 5.6 - 5.9).
const MAX_ROWS: usize = 2000;
const MAX_FUNDING_ROWS: usize = 500;
/// The address used when a template of a mixed response is fetched upstream. Never the caller's.
const ZERO_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

/// Body of the 400 class.
pub const E400: &str = "Failed to parse the request body as JSON";
/// Body of the 415 class.
pub const E415: &str = "Expected request with `Content-Type: application/json`";
/// Body of the 422 class.
pub const E422: &str = "Failed to deserialize the JSON body into the target type";

/// An HTTP answer: status, body and whether the body is JSON or plain text.
#[derive(Clone, Debug)]
pub struct Reply {
    /// HTTP status.
    pub status: u16,
    /// Body bytes.
    pub body: Bytes,
    /// `text/plain; charset=utf-8` instead of `application/json`.
    pub text: bool,
}

impl Reply {
    /// 200 with a JSON body.
    pub fn json<T: Serialize>(value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => Self {
                status: 200,
                body: Bytes::from(body),
                text: false,
            },
            Err(_) => Self::null_500(),
        }
    }

    /// A plain-text error.
    pub fn text(status: u16, body: &'static str) -> Self {
        Self {
            status,
            body: Bytes::from_static(body.as_bytes()),
            text: true,
        }
    }

    /// The 422 class.
    pub fn e422() -> Self {
        Self::text(422, E422)
    }

    /// Mainnet's IP rate-limit answer: `429` with the JSON body `null` (`trading-rules.md`
    /// 13.1).
    pub fn rate_limited() -> Self {
        Self {
            status: 429,
            body: Bytes::from_static(b"null"),
            text: false,
        }
    }

    /// The 500 class: status 500, JSON `null`.
    pub fn null_500() -> Self {
        Self {
            status: 500,
            body: Bytes::from_static(b"null"),
            text: false,
        }
    }
}

impl From<Upstream> for Reply {
    fn from(u: Upstream) -> Self {
        Self {
            status: u.status,
            body: u.body,
            text: false,
        }
    }
}

/// Market-data types that are not in [`InfoRequest`] but are safe to proxy: none of them names
/// a user.
const EXTRA_MARKET_TYPES: &[&str] = &[
    "recentTrades",
    "perpsAtOpenInterestCap",
    "perpDexLimits",
    "perpCategories",
    "perpAnnotation",
    "marginTable",
    "tokenDetails",
    "spotDeployState",
    "perpDeployAuctionStatus",
    "spotPairDeployAuctionStatus",
    "outcomeMeta",
    "maxMarketOrderNtls",
    "liquidatable",
    "vaultSummaries",
    "validatorSummaries",
    // Answered by mainnet, found missing by probing every type the TypeScript SDK knows
    // (2026-12-16).
    "allBorrowLendReserveStates",
    "borrowLendReserveState",
    "gossipPriorityAuctionStatus",
    "gossipRootIps",
    "outcomeTemplates",
    "perpConciseAnnotations",
    "tokenConciseAnnotations",
    "tokenAnnotation",
    "perpDexStatus",
    "settledOutcome",
    "validatorL1Votes",
    "usdcRouting",
];

/// `userTwapSliceFills`: "Returns at most 2000 most recent TWAP slice fills" (info-endpoint docs).
const MAX_TWAP_SLICE_FILLS: usize = 2000;

const TTL_STATIC: Duration = Duration::from_secs(60);
const TTL_LIVE: Duration = Duration::from_secs(1);

/// Answers one parsed `/info` body.
pub async fn handle(state: &AppState, body: Value) -> Reply {
    let Some(ty) = body.get("type").and_then(Value::as_str).map(str::to_owned) else {
        return Reply::e422();
    };
    // `portfolio` is the one account type whose `user` is optional on mainnet.
    if ty == "portfolio" && body.get("user").is_none() {
        return Reply::json(&portfolio(None, state.wall_ms()));
    }
    let request = match serde_json::from_value::<InfoRequest>(body.clone()) {
        Ok(r) => r,
        Err(_) => return extra(state, &ty, &body).await,
    };
    match request {
        InfoRequest::Meta { .. }
        | InfoRequest::PerpDexs
        | InfoRequest::AllPerpMetas
        | InfoRequest::SpotMeta => state.market.upstream(&body, TTL_STATIC).await.into(),
        InfoRequest::SpotMetaAndAssetCtxs => state.market.upstream(&body, TTL_LIVE).await.into(),
        InfoRequest::MetaAndAssetCtxs { .. } | InfoRequest::PredictedFundings => {
            state.market.upstream(&body, TTL_LIVE).await.into()
        }
        InfoRequest::CandleSnapshot { req } if state.market.is_replay() => {
            replay_candles(state, req).await
        }
        InfoRequest::FundingHistory {
            coin,
            start_time,
            end_time,
        } if state.market.is_replay() => replay_funding(state, &coin, start_time, end_time).await,
        InfoRequest::CandleSnapshot { .. } | InfoRequest::FundingHistory { .. } => {
            state.market.upstream(&body, TTL_LIVE).await.into()
        }
        InfoRequest::AllMids { dex } => all_mids(state, &body, dex.as_deref()).await,
        InfoRequest::L2Book {
            coin,
            n_sig_figs,
            mantissa,
        } => l2_book(state, &body, &coin, n_sig_figs, mantissa).await,
        InfoRequest::ExchangeStatus => Reply::json(&winfo::ExchangeStatus {
            special_statuses: None,
            time: state.wall_ms(),
        }),
        account => account_request(state, account).await,
    }
}

async fn extra(state: &AppState, ty: &str, body: &Value) -> Reply {
    if EXTRA_MARKET_TYPES.contains(&ty) && body.get("user").is_none() {
        if ty == "recentTrades"
            && let Some(coin) = body.get("coin").and_then(Value::as_str)
            && state.market.is_replay()
        {
            let mut trades = state.market.cache().recent_trades(coin);
            trades.reverse();
            trades.truncate(10);
            return Reply::json(&trades);
        }
        return state.market.upstream(body, TTL_LIVE).await.into();
    }
    if ty == "vaultDetails" {
        return vault_details(state, body).await;
    }
    // Account-scoped types outside `InfoRequest` that a paper account answers with a constant.
    let Some(user) = body
        .get("user")
        .and_then(Value::as_str)
        .and_then(|u| sb_types::HexAddress::parse(u).ok())
    else {
        return Reply::e422();
    };
    // The destination of a transfer: a new address costs the 1 USDC activation fee
    // (mainnet, 2026-12-16: `"fee":"1.0"` for a fresh address, `"0.0"` for an active one).
    // On paper an address exists once it has an account. Answered before `note_user`, which
    // would open one.
    if ty == "preTransferCheck" {
        let address = user.as_str().to_string();
        let exists = state
            .rt
            .view(move |e| e.has_account(&address))
            .await
            .unwrap_or(false);
        let signed = exists || state.registry().nonces.contains_key(user.as_str());
        return Reply::json(&json!({
            "isSanctioned": false,
            "userExists": exists,
            "fee": if exists { "0.0" } else { "1.0" },
            "userHasSentTx": signed,
        }));
    }
    state.note_user(user.as_str()).await;
    match ty {
        // `"default"` until the account sets a mode with `userSetAbstraction`.
        "userAbstraction" => {
            let user = user.as_str().to_string();
            let mode = state
                .rt
                .view(move |e| e.account(&user).map(|a| a.abstraction).unwrap_or_default())
                .await
                .unwrap_or_default();
            Reply::json(&mode.wire())
        }
        "twapHistory" | "userTwapSliceFills" => {
            let user = user.as_str().to_string();
            let history = ty == "twapHistory";
            state
                .rt
                .view(move |e| {
                    let Some(acct) = e.account(&user) else {
                        return json!([]);
                    };
                    if history {
                        Value::Array(format::twap_history(&user, acct))
                    } else {
                        Value::Array(format::twap_slice_fills(acct, MAX_TWAP_SLICE_FILLS))
                    }
                })
                .await
                .map_or_else(|_| Reply::null_500(), |v| Reply::json(&v))
        }
        "userToMultiSigSigners" => Reply::json(&crate::exchange::multisig::signers_json(
            state,
            user.as_str(),
        )),
        // `[{vaultAddress, equity, lockedUntilTimestamp}]`: the live answer carries the lockup end,
        // which the info-endpoint docs leave out (mainnet, 2026-12-16).
        "userVaultEquities" => {
            let user = user.as_str().to_string();
            view(state, move |e| {
                e.vault_equities_of(&user)
                    .into_iter()
                    .map(|(vault, equity, locked)| {
                        json!({
                            "vaultAddress": vault,
                            "equity": format::usd(equity).to_string(),
                            "lockedUntilTimestamp": locked,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .await
        }
        // `[{address, name}]`, `[]` for none (mainnet, 2026-12-16).
        "leadingVaults" => {
            let user = user.as_str().to_string();
            view(state, move |e| {
                e.vaults()
                    .iter()
                    .filter(|(_, v)| v.leader == user)
                    .map(|(a, v)| json!({"address": a, "name": v.name}))
                    .collect::<Vec<_>>()
            })
            .await
        }
        "webData2" => web_data2(state, user.as_str()).await,
        "userTwapSliceFillsByTime" => {
            let Some(start) = body.get("startTime").and_then(Value::as_u64) else {
                return Reply::e422();
            };
            let end = body
                .get("endTime")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            let user = user.as_str().to_string();
            view(state, move |e| {
                e.account(&user).map_or_else(Vec::new, |a| {
                    format::twap_slice_fills_between(a, start, end, MAX_TWAP_SLICE_FILLS)
                })
            })
            .await
        }
        // The perp form of the `activeAssetData` websocket frame; `null` with 500 for a coin
        // that is not a perp (mainnet, 2026-12-16: `NOPE` and `PURR/USDC`).
        "activeAssetData" => {
            let Some(coin) = body.get("coin").and_then(Value::as_str) else {
                return Reply::e422();
            };
            let Some(sz_decimals) = state.market.perp(coin).map(|a| a.sz_decimals) else {
                return Reply::null_500();
            };
            let (user, coin) = (user.as_str().to_string(), coin.to_string());
            match state
                .rt
                .view(move |e| crate::ws::active_asset_data(e, &user, &coin, sz_decimals))
                .await
            {
                Ok(Some(data)) => Reply::json(&data),
                _ => Reply::null_500(),
            }
        }
        // Builders the user approved a fee for (`approveBuilderFee`), lowercase.
        "approvedBuilders" => {
            let prefix = format!("{}|", user.as_str());
            let builders: Vec<String> = state
                .registry()
                .builder_fees
                .iter()
                .filter(|(k, fee)| **fee > 0 && k.starts_with(&prefix))
                .map(|(k, _)| k[prefix.len()..].to_string())
                .collect();
            Reply::json(&builders)
        }
        // Like `subAccounts`, with every dex's clearinghouse state.
        "subAccounts2" => {
            let mut dexes = vec![String::new()];
            dexes.extend(state.market.dex_names());
            let user = user.as_str().to_string();
            view(state, move |e| {
                let subs: Vec<Value> = e
                    .sub_accounts_of(&user)
                    .into_iter()
                    .map(|(address, link)| {
                        let per_dex: Vec<Value> = dexes
                            .iter()
                            .map(|d| {
                                json!([
                                    d,
                                    format::clearinghouse_state(
                                        &e.clearinghouse_state_in(address, d)
                                    )
                                ])
                            })
                            .collect();
                        json!({
                            "name": link.name,
                            "subAccountUser": address,
                            "master": link.master,
                            "dexToClearinghouseState": per_dex,
                            "spotState": format::spot_clearinghouse_state(e, address),
                        })
                    })
                    .collect();
                (!subs.is_empty()).then_some(subs)
            })
            .await
        }
        // Constants: Shadowbook models no staking, borrow/lend, VIP tier or terms of use.
        // Each is mainnet's answer for a fresh address (2026-12-16).
        "isVip" => Reply::json(&json!(false)),
        "legalCheck" => {
            Reply::json(&json!({"acceptedTerms": false, "userAllowed": true, "restrictions": "a"}))
        }
        "delegatorSummary" => Reply::json(&json!({
            "delegated": "0.0",
            "undelegated": "0.0",
            "totalPendingWithdrawal": "0.0",
            "nPendingWithdrawals": 0,
        })),
        "borrowLendUserState" => Reply::json(&json!({
            "tokenToState": [],
            "health": "healthy",
            "healthFactor": null,
        })),
        "userNonFundingLedgerUpdates"
        | "delegations"
        | "delegatorHistory"
        | "delegatorRewards"
        | "userBorrowLendInterest" => Reply::json(&json!([])),
        _ => Reply::e422(),
    }
}

/// `webData2`, the frontend's one-call snapshot, in mainnet's shape (2026-12-16): the paper
/// account's first-dex `clearinghouseState`, `frontendOpenOrders`, vaults and TWAPs, with the
/// upstream perp and spot contexts. No agent expiry or ledger total is kept on paper
/// (`agentAddress` and `agentValidUntil` `null`, `cumLedger` `"0.0"`, as for a fresh address).
async fn web_data2(state: &AppState, user: &str) -> Reply {
    async fn part(state: &AppState, body: Value) -> Option<Value> {
        let reply = Box::pin(handle(state, body)).await;
        (reply.status == 200)
            .then(|| serde_json::from_slice(&reply.body).ok())
            .flatten()
    }
    let clearinghouse = part(state, json!({"type": "clearinghouseState", "user": user})).await;
    let orders = part(state, json!({"type": "frontendOpenOrders", "user": user})).await;
    let perp = part(state, json!({"type": "metaAndAssetCtxs"})).await;
    let spot = part(state, json!({"type": "spotMetaAndAssetCtxs"})).await;
    // Not captured for replays (no fixture), where it is `[]`.
    let cap = part(state, json!({"type": "perpsAtOpenInterestCap"}))
        .await
        .unwrap_or_else(|| json!([]));
    let (Some(clearinghouse), Some(orders), Some(Value::Array(perp)), Some(Value::Array(spot))) =
        (clearinghouse, orders, perp, spot)
    else {
        return Reply::null_500();
    };
    let u = user.to_string();
    let Ok((leading, vault_equity, is_vault, twaps)) = state
        .rt
        .view(move |e| {
            let leading: Vec<Value> = e
                .vaults()
                .iter()
                .filter(|(_, v)| v.leader == u)
                .map(|(a, v)| json!({"address": a, "name": v.name}))
                .collect();
            let equity: Decimal = e
                .vault_equities_of(&u)
                .into_iter()
                .map(|(_, eq, _)| eq)
                .sum();
            let is_vault = e.vaults().contains_key(u.as_str());
            let twaps = e
                .account(&u)
                .map(|a| format::twap_states(&u, a, ""))
                .unwrap_or_default();
            (leading, equity, is_vault, twaps)
        })
        .await
    else {
        return Reply::null_500();
    };
    Reply::json(&json!({
        "clearinghouseState": clearinghouse,
        "leadingVaults": leading,
        "totalVaultEquity": format::usd(vault_equity).to_string(),
        "openOrders": orders,
        "agentAddress": null,
        "agentValidUntil": null,
        "cumLedger": "0.0",
        "meta": perp.first().cloned().unwrap_or(Value::Null),
        "assetCtxs": perp.get(1).cloned().unwrap_or(Value::Null),
        "serverTime": state.wall_ms(),
        "isVault": is_vault,
        "user": user,
        "twapStates": twaps,
        "spotAssetCtxs": spot.get(1).cloned().unwrap_or(Value::Null),
        "perpsAtOpenInterestCap": cap,
    }))
}

async fn all_mids(state: &AppState, body: &Value, dex: Option<&str>) -> Reply {
    if state.market.is_replay() && !state.market.dex_known(dex) {
        // Mainnet answers an unknown dex with 200 and `null`.
        return Reply::json(&Value::Null);
    }
    let upstream = state.market.upstream(body, TTL_LIVE).await;
    if !state.market.is_replay() || upstream.status != 200 {
        return upstream.into();
    }
    // Replay: the captured mids are overlaid with the recording's current mids so that market
    // orders are priced against the book the engine actually holds. A builder dex's mids hold
    // only its own `dex:` coins; the first dex's only unprefixed ones.
    let Ok(Value::Object(mut mids)) = serde_json::from_slice::<Value>(&upstream.body) else {
        return upstream.into();
    };
    let dex = dex.unwrap_or_default();
    for coin in state.market.cache().coins() {
        if sb_engine::coin_dex(&coin) != dex {
            continue;
        }
        if let Some(mid) = state.market.cache().mid(&coin) {
            mids.insert(coin, Value::String(Num(mid).to_string()));
        }
    }
    Reply::json(&Value::Object(mids))
}

async fn l2_book(
    state: &AppState,
    body: &Value,
    coin: &str,
    n_sig_figs: Option<u8>,
    mantissa: Option<u8>,
) -> Reply {
    let params_valid = matches!(
        (n_sig_figs, mantissa),
        (None, None) | (Some(5), Some(2 | 5)) | (Some(2..=5), None)
    );
    if !params_valid {
        return Reply::null_500();
    }
    if n_sig_figs.is_none() && state.market.asset(coin).is_some() {
        // A perp or spot pair at full precision: subscribe on first use and answer from the
        // same book the engine fills against.
        if state.market.ensure_coin(coin).await.is_ok()
            && let Some(mut book) = state.market.cache().book(coin)
        {
            fill_order_counts(&mut book);
            return Reply::json(&book);
        }
        if state.cfg.strategy_clock() {
            // A fixture from another moment would leak a price through a feed gap.
            return Reply::null_500();
        }
        if state.market.is_replay() {
            return state.market.upstream(body, Duration::ZERO).await.into();
        }
    }
    state.market.upstream(body, Duration::ZERO).await.into()
}

/// Diffs do not carry order counts, so a level the feed inserted or resized has `n == 0` until
/// the next full frame. A level with size has at least one order; mainnet never shows `0`.
pub fn fill_order_counts(book: &mut sb_types::common::L2Book) {
    for side in &mut book.levels {
        for level in side {
            if level.n == 0 {
                level.n = 1;
            }
        }
    }
}

fn order_ref(oid: &OidOrCloid) -> OrderRef {
    match oid {
        OidOrCloid::Oid(o) => OrderRef::Oid(*o),
        OidOrCloid::Cloid(c) => OrderRef::Cloid(c.as_str().to_string()),
    }
}

/// The engine's exchange time and the wall clock, read together, for [`to_exchange`].
async fn clocks(state: &AppState) -> Option<(u64, u64)> {
    let engine_now = state.rt.view(|e| e.now()).await.ok()?;
    Some((engine_now, state.wall_ms()))
}

/// `candleSnapshot` in a replay: built from the trades released so far, with the client's
/// wall-clock times moved onto the replay clock. Errors as on mainnet (`info.md` 4.5).
async fn replay_candles(state: &AppState, req: winfo::CandleSnapshotReq) -> Reply {
    if state.market.asset(&req.coin).is_none() {
        return Reply::null_500();
    }
    let Some((engine_now, wall)) = clocks(state).await else {
        return Reply::null_500();
    };
    // An explicit end before the start is an error; a start in the future with no end is `[]`.
    if req.end_time.is_some_and(|end| req.start_time > end) {
        return Reply::null_500();
    }
    let start = to_exchange(true, engine_now, wall, req.start_time);
    let end = req
        .end_time
        .map_or(engine_now, |t| to_exchange(true, engine_now, wall, t));
    let Some(tape) = state.market.tape() else {
        return Reply::null_500();
    };
    Reply::json(&tape.candles(&req.coin, req.interval, start, end))
}

/// `fundingHistory` in a replay: the settlements released so far (`info.md` 4.6).
async fn replay_funding(
    state: &AppState,
    coin: &str,
    start_time: u64,
    end_time: Option<u64>,
) -> Reply {
    if state.market.perp(coin).is_none() {
        return Reply::null_500();
    }
    let Some((engine_now, wall)) = clocks(state).await else {
        return Reply::null_500();
    };
    let start = to_exchange(true, engine_now, wall, start_time);
    let end = end_time.map_or(engine_now, |t| to_exchange(true, engine_now, wall, t));
    let Some(tape) = state.market.tape() else {
        return Reply::null_500();
    };
    Reply::json(&tape.fundings(coin, start, end))
}

/// Translates a wall-clock time sent by a client into exchange time. The two only differ in a
/// replay, where exchange time is the recording's.
fn to_exchange(replay: bool, engine_now: u64, wall_now: u64, t: u64) -> u64 {
    if !replay {
        return t;
    }
    if engine_now >= wall_now {
        t.saturating_add(engine_now - wall_now)
    } else {
        t.saturating_sub(wall_now - engine_now)
    }
}

async fn account_request(state: &AppState, request: InfoRequest) -> Reply {
    let replay = state.market.is_replay();
    let wall = state.wall_ms();
    let user = match &request {
        InfoRequest::ClearinghouseState { user, .. }
        | InfoRequest::SpotClearinghouseState { user }
        | InfoRequest::OpenOrders { user, .. }
        | InfoRequest::FrontendOpenOrders { user, .. }
        | InfoRequest::OrderStatus { user, .. }
        | InfoRequest::HistoricalOrders { user }
        | InfoRequest::UserFills { user, .. }
        | InfoRequest::UserFillsByTime { user, .. }
        | InfoRequest::UserFunding { user, .. }
        | InfoRequest::UserFees { user }
        | InfoRequest::UserRateLimit { user }
        | InfoRequest::Portfolio { user }
        | InfoRequest::ExtraAgents { user }
        | InfoRequest::UserRole { user }
        | InfoRequest::MaxBuilderFee { user, .. }
        | InfoRequest::Referral { user }
        | InfoRequest::SubAccounts { user } => user.as_str().to_string(),
        _ => return Reply::e422(),
    };
    state.note_user(&user).await;

    match request {
        InfoRequest::ClearinghouseState { dex, .. } => {
            if !state.market.dex_known(dex.as_deref()) {
                return Reply::null_500();
            }
            let dex = dex.unwrap_or_default();
            view(state, move |e| {
                format::clearinghouse_state(&e.clearinghouse_state_in(&user, &dex))
            })
            .await
        }
        InfoRequest::SpotClearinghouseState { .. } => {
            view(state, move |e| format::spot_clearinghouse_state(e, &user)).await
        }
        InfoRequest::OpenOrders { dex, .. } => {
            if !state.market.dex_known(dex.as_deref()) {
                return Reply::null_500();
            }
            view(state, move |e| {
                orders_of_dex(e, &user, dex.as_deref())
                    .iter()
                    .map(format::basic_order)
                    .collect::<Vec<_>>()
            })
            .await
        }
        InfoRequest::FrontendOpenOrders { dex, .. } => {
            if !state.market.dex_known(dex.as_deref()) {
                return Reply::null_500();
            }
            view(state, move |e| {
                orders_of_dex(e, &user, dex.as_deref())
                    .iter()
                    .map(|o| format::frontend_order_in(e, o))
                    .collect::<Vec<_>>()
            })
            .await
        }
        InfoRequest::OrderStatus { oid, .. } => {
            let target = order_ref(&oid);
            view(state, move |e| match e.order_status(&user, &target) {
                Some(o) => winfo::OrderStatusResponse::Order {
                    order: Box::new(format::order_with_status(e, &o)),
                },
                None => winfo::OrderStatusResponse::UnknownOid,
            })
            .await
        }
        InfoRequest::HistoricalOrders { .. } => {
            view(state, move |e| {
                e.historical_orders(&user, MAX_ROWS)
                    .iter()
                    .map(|o| format::order_with_status(e, o))
                    .collect::<Vec<_>>()
            })
            .await
        }
        InfoRequest::UserFills { .. } => {
            view(state, move |e| {
                e.fills(&user, MAX_ROWS)
                    .iter()
                    .map(format::fill)
                    .collect::<Vec<_>>()
            })
            .await
        }
        InfoRequest::UserFillsByTime {
            start_time,
            end_time,
            ..
        } => {
            view(state, move |e| {
                let start = to_exchange(replay, e.now(), wall, start_time);
                let end = end_time.map(|t| to_exchange(replay, e.now(), wall, t));
                e.fills_by_time(&user, start, end, MAX_ROWS)
                    .iter()
                    .map(format::fill)
                    .collect::<Vec<_>>()
            })
            .await
        }
        InfoRequest::UserFunding {
            start_time,
            end_time,
            ..
        } => {
            view(state, move |e| {
                let start = to_exchange(replay, e.now(), wall, start_time.unwrap_or(0));
                let end = end_time.map(|t| to_exchange(replay, e.now(), wall, t));
                e.funding_history(&user, start, end, MAX_FUNDING_ROWS)
                    .iter()
                    .map(format::user_funding)
                    .collect::<Vec<_>>()
            })
            .await
        }
        InfoRequest::UserFees { .. } => user_fees(state, user).await,
        InfoRequest::UserRateLimit { .. } => {
            view(state, move |e| format::rate_limit(&e.rate_limit(&user))).await
        }
        InfoRequest::Portfolio { .. } => {
            let answer = state
                .rt
                .view_capital_portfolio(move |e, capital, history| {
                    let a = e.account(&user)?;
                    let value = e.clearinghouse_state(&user).margin_summary.account_value;
                    let now = crate::portfolio::Sample {
                        t: e.now().max(1),
                        value,
                        pnl: capital.get(&user).pnl(value),
                    };
                    let day_vlm = a
                        .daily_vlm
                        .iter()
                        .map(|(day, (taker, maker))| (*day, *taker + *maker))
                        .collect();
                    Some(crate::portfolio::windows(
                        history.samples(&user),
                        now,
                        &day_vlm,
                        a.cum_vlm,
                    ))
                })
                .await;
            match answer {
                Ok(Some(v)) => Reply::json(&v),
                Ok(None) => Reply::json(&portfolio(None, wall)),
                Err(_) => Reply::null_500(),
            }
        }
        InfoRequest::ExtraAgents { .. } => {
            let agents: Vec<winfo::ExtraAgent> = state
                .registry()
                .agents
                .iter()
                .filter(|(_, a)| a.master == user && a.valid_until >= wall)
                .map(|(address, a)| winfo::ExtraAgent {
                    name: a.name.clone(),
                    address: address.clone(),
                    valid_until: a.valid_until,
                })
                .collect();
            Reply::json(&agents)
        }
        InfoRequest::UserRole { .. } => {
            // The registry decides agents: an expired or deregistered one is pruned.
            let agent = state
                .registry()
                .agent_master(&user, wall)
                .map(|m| m.map(str::to_string));
            view(state, move |e| match agent {
                Ok(Some(master)) => winfo::UserRole::Agent { user: master },
                _ if let Some(master) = e.sub_account_master(&user) => {
                    winfo::UserRole::SubAccount {
                        master: master.to_string(),
                    }
                }
                _ if e.vault(&user).is_some() => winfo::UserRole::Vault,
                _ if e.has_account(&user) => winfo::UserRole::User,
                _ => winfo::UserRole::Missing,
            })
            .await
        }
        InfoRequest::MaxBuilderFee { builder, .. } => {
            Reply::json(&state.registry().builder_fee(&user, builder.as_str()))
        }
        InfoRequest::Referral { .. } => {
            let (referred_by, own_code, n_referrals) = {
                let reg = state.registry();
                let referred_by = reg.referrers.get(&user).map(|code| {
                    let referrer = reg.referral_codes.get(code).map_or(ZERO_ADDRESS, |o| o);
                    json!({"referrer": referrer, "code": code})
                });
                let own = reg
                    .referral_codes
                    .iter()
                    .find(|(_, owner)| **owner == user)
                    .map(|(code, _)| code.clone());
                let n = own
                    .as_ref()
                    .map_or(0, |c| reg.referrers.values().filter(|v| *v == c).count());
                (referred_by, own, n)
            };
            let who = user.clone();
            let vlm = state
                .rt
                .view(move |e| e.account(&who).map(|a| a.cum_vlm))
                .await
                .ok()
                .flatten();
            let cum_vlm = sb_types::num::to_response_string(vlm.unwrap_or_default());
            let referrer_state = match own_code {
                Some(code) => json!({"stage": "ready",
                    "data": {"code": code, "nReferrals": n_referrals, "referralStates": []}}),
                None if vlm.unwrap_or_default() >= sb_engine::policy::REFERRAL_CODE_VOLUME => {
                    json!({"stage": "needToCreateCode"})
                }
                None => json!({"stage": "needToTrade", "data": {"required": "10000.0"}}),
            };
            Reply::json(&json!({
                "referredBy": referred_by,
                "cumVlm": cum_vlm,
                "unclaimedRewards": "0.0",
                "claimedRewards": "0.0",
                "builderRewards": "0.0",
                "referrerState": referrer_state,
                "rewardHistory": [],
                "tokenToState": [],
            }))
        }
        // `null` when there are none (fixture `subAccounts__empty`), else the docs' array.
        InfoRequest::SubAccounts { .. } => {
            view(state, move |e| {
                let subs: Vec<winfo::SubAccount> = e
                    .sub_accounts_of(&user)
                    .into_iter()
                    .map(|(address, link)| winfo::SubAccount {
                        name: link.name.clone(),
                        sub_account_user: address.to_string(),
                        master: link.master.clone(),
                        clearinghouse_state: format::clearinghouse_state(
                            &e.clearinghouse_state(address),
                        ),
                        spot_state: format::spot_clearinghouse_state(e, address),
                    })
                    .collect();
                (!subs.is_empty()).then_some(subs)
            })
            .await
        }
        _ => Reply::e422(),
    }
}

/// Open orders of one dex: the first dex (and everything without a dex prefix) for `None` or
/// `""`, otherwise the coins prefixed `dex:`.
fn orders_of_dex(e: &Engine, user: &str, dex: Option<&str>) -> Vec<sb_engine::Order> {
    let mut orders = e.open_orders(user);
    match dex {
        None | Some("") => orders.retain(|o| !o.coin.contains(':')),
        Some(d) => orders.retain(|o| o.coin.split_once(':').is_some_and(|(p, _)| p == d)),
    }
    orders
}

async fn view<T, F>(state: &AppState, f: F) -> Reply
where
    T: Serialize + Send + 'static,
    F: FnOnce(&Engine) -> T + Send + 'static,
{
    match state.rt.view(f).await {
        Ok(v) => Reply::json(&v),
        Err(_) => Reply::null_500(),
    }
}

/// `vaultDetails`: a paper vault in the live answer's shape; any other address is a real vault,
/// proxied without `user` (a paper account holds nothing in it).
async fn vault_details(state: &AppState, body: &Value) -> Reply {
    let Some(vault) = body
        .get("vaultAddress")
        .and_then(Value::as_str)
        .and_then(|v| sb_types::HexAddress::parse(v).ok())
        .map(|v| v.as_str().to_string())
    else {
        return Reply::e422();
    };
    let user = body
        .get("user")
        .and_then(Value::as_str)
        .and_then(|u| sb_types::HexAddress::parse(u).ok())
        .map(|u| u.as_str().to_string());
    let wall = state.wall_ms();
    let found = state
        .rt
        .view(move |e| paper_vault_details(e, &vault, user.as_deref(), wall))
        .await
        .ok()
        .flatten();
    if let Some(details) = found {
        return Reply::json(&details);
    }
    let mut upstream = body.clone();
    if let Some(o) = upstream.as_object_mut() {
        o.remove("user");
    }
    state.market.upstream(&upstream, TTL_LIVE).await.into()
}

fn paper_vault_details(e: &Engine, vault: &str, user: Option<&str>, wall: u64) -> Option<Value> {
    let v = e.vault(vault)?;
    let equity = e.vault_equity(vault);
    let now = e.now();
    let holders = e.vault_holders(vault);
    let row = |h: &sb_engine::HolderValue, name: &str| {
        json!({
            "user": name,
            "vaultEquity": format::usd(h.equity).to_string(),
            "pnl": format::usd(h.pnl).to_string(),
            "allTimePnl": format::usd(h.all_time_pnl).to_string(),
            "daysFollowing": now.saturating_sub(h.entry_ms) / 86_400_000,
            "vaultEntryTime": h.entry_ms,
            "lockupUntil": h.lockup_until,
        })
    };
    // Mainnet names the leader's row "Leader" (vaultDetails of a user vault, 2026-12-16).
    let followers: Vec<Value> = holders
        .iter()
        .map(|h| {
            let name = if h.user == v.leader {
                "Leader"
            } else {
                h.user.as_str()
            };
            row(h, name)
        })
        .collect();
    let mine = user.and_then(|u| holders.iter().find(|h| h.user == u));
    let leader_value = holders
        .iter()
        .find(|h| h.user == v.leader)
        .map_or(Decimal::ZERO, |h| h.equity);
    let f = |d: Decimal| d.to_string().parse::<f64>().unwrap_or(0.0);
    let leader_fraction = if equity > Decimal::ZERO {
        f(leader_value / equity)
    } else {
        0.0
    };
    let value = e.clearinghouse_state(vault).margin_summary.account_value;
    Some(json!({
        "name": v.name,
        "vaultAddress": vault,
        "leader": v.leader,
        "description": v.description,
        "portfolio": portfolio(Some((value, Decimal::ZERO)), wall),
        "apr": 0.0,
        "followerState": mine.map(|h| row(h, h.user.as_str())),
        "leaderFraction": leader_fraction,
        "leaderCommission": f(sb_engine::policy::VAULT_LEADER_COMMISSION),
        "followers": followers,
        "maxDistributable": f(e.vault_releasable(vault).min(equity.max(Decimal::ZERO))),
        "maxWithdrawable": mine.map_or(0.0, |h| f(h.max_withdrawable)),
        "isClosed": false,
        "relationship": {"type": "normal"},
        "allowDeposits": v.allow_deposits,
        "alwaysCloseOnWithdraw": v.always_close_on_withdraw,
    }))
}

/// A minimal valid `portfolio`: the eight periods, each with one sample of the current account
/// value. Paper equity history is not sampled yet.
fn portfolio(account: Option<(Decimal, Decimal)>, wall_ms: u64) -> Value {
    let (value, vlm) = account.unwrap_or((Decimal::ZERO, Decimal::ZERO));
    let value = format::usd(value).to_string();
    let vlm = format::usd(vlm).to_string();
    Value::Array(
        winfo::PORTFOLIO_PERIODS
            .iter()
            .map(|period| {
                json!([period, {
                    "accountValueHistory": [[wall_ms, value]],
                    "pnlHistory": [[wall_ms, "0.0"]],
                    "vlm": vlm,
                }])
            })
            .collect(),
    )
}

/// `userFees`: mainnet's fee schedule and exchange volumes (fetched for the zero address, never
/// the caller's) with the paper account's own volumes and rates.
async fn user_fees(state: &AppState, user: String) -> Reply {
    let template = match state.market.fixtures() {
        Some(f) => f.named("userFees__empty"),
        None => {
            let req = json!({"type": "userFees", "user": ZERO_ADDRESS});
            let up = state.market.upstream(&req, Duration::from_secs(600)).await;
            (up.status == 200).then_some(up.body)
        }
    };
    let Ok(view) = state.rt.view(move |e| e.fees(&user)).await else {
        return Reply::null_500();
    };
    let zero = || Num(Decimal::ZERO);
    let mut fees = template
        .and_then(|b| serde_json::from_slice::<winfo::UserFees>(&b).ok())
        .unwrap_or_else(|| winfo::UserFees {
            daily_user_vlm: Vec::new(),
            fee_schedule: winfo::FeeSchedule {
                cross: Num(view.cross),
                add: Num(view.add),
                spot_cross: Num(Decimal::new(7, 4)),
                spot_add: Num(Decimal::new(4, 4)),
                tiers: winfo::FeeTiers {
                    vip: Vec::new(),
                    mm: Vec::new(),
                },
                referral_discount: Num(Decimal::new(4, 2)),
                staking_discount_tiers: Vec::new(),
            },
            user_cross_rate: zero(),
            user_add_rate: zero(),
            user_spot_cross_rate: Num(Decimal::new(7, 4)),
            user_spot_add_rate: Num(Decimal::new(4, 4)),
            active_referral_discount: zero(),
            trial: None,
            fee_trial_escrow: zero(),
            next_trial_available_timestamp: None,
            staking_link: None,
            active_staking_discount: winfo::StakingDiscount {
                bps_of_max_supply: zero(),
                discount: zero(),
            },
        });
    fees.user_cross_rate = Num(view.user_cross_rate);
    fees.user_add_rate = Num(view.user_add_rate);
    fees.active_referral_discount = Num(view.referral_discount);
    fees.active_staking_discount = winfo::StakingDiscount {
        bps_of_max_supply: Num(view.staking_bps_of_max_supply),
        discount: Num(view.staking_discount),
    };
    for day in &view.daily_user_vlm {
        let date = format::date_of_day(day.day);
        match fees.daily_user_vlm.iter_mut().find(|r| r.date == date) {
            Some(row) => {
                row.user_cross = format::usd(day.user_cross);
                row.user_add = format::usd(day.user_add);
            }
            None => fees.daily_user_vlm.push(winfo::DailyUserVlm {
                date,
                user_cross: format::usd(day.user_cross),
                user_add: format::usd(day.user_add),
                exchange: zero(),
            }),
        }
    }
    fees.daily_user_vlm.sort_by(|a, b| a.date.cmp(&b.date));
    Reply::json(&fees)
}
