//! The admin API under `/shadowbook/`. It is not part of Hyperliquid's API. Without an
//! `admin_token` only loopback callers may use it (anything else gets `403`); with one, every
//! request must carry `Authorization: Bearer <token>` (else `401`), from any address.
//!
//! | Method and path | Purpose |
//! |---|---|
//! | `GET /shadowbook/health` | Liveness, feed status, engine time |
//! | `GET /shadowbook/config` | The configuration in effect |
//! | `GET /shadowbook/accounts` | Every paper account with its value and counts |
//! | `GET /shadowbook/leaderboard?window=&sort=` | Accounts ranked by window PnL, ROI, volume or value, in mainnet's leaderboard shape |
//! | `POST /shadowbook/accounts` `{address, balance?}` | Create an account |
//! | `POST /shadowbook/accounts/{address}/fund` `{amount}` | Add USDC |
//! | `POST /shadowbook/accounts/{address}/reset` `{balance?}` | Back to a fresh account |
//! | `POST /shadowbook/accounts/{address}/rules` `{maxDailyLoss?, maxDrawdown?, profitTarget?}` | Start a challenge (`{}` clears it) |
//! | `GET /shadowbook/accounts/{address}/rules` | The challenge rules and status |
//! | `POST /shadowbook/agents` `{master, agent, name?, validUntil?}` | Register an agent wallet (replaces the master's agent of the same name) |
//! | `DELETE /shadowbook/agents/{agent}` | Deregister an agent wallet |
//! | `POST /shadowbook/mark` `{coin, markPx}` | Override a mark price; runs triggers and liquidations |
//! | `GET /shadowbook/events` | Engine effects as newline-delimited JSON, live |
//! | `GET /shadowbook/recordings` | Flight Recorder sessions on disk, and the one being recorded |
//! | `POST /shadowbook/annotate` `{user, kind, text?, time?, data?, tags?, cloid?, decisionId?}` | Attach a note to the recording (open to any caller, like `/exchange`) |

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rust_decimal::Decimal;
use sb_engine::{Command, CommandOutcome};
use sb_types::HexAddress;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use sb_recorder::{AnnotationKind, AnnotationRequest, Input};

use crate::format;
use crate::runtime::RuntimeError;
use crate::state::{AGENT_DEFAULT_LIFETIME_MS, AgentInfo, Shared};

/// The admin routes, to be nested under `/shadowbook`.
pub fn router(state: Shared) -> Router<Shared> {
    Router::new()
        .route("/health", get(health))
        .route("/clock/advance", post(advance))
        .route("/config", get(config))
        .route("/accounts", get(accounts).post(create_account))
        .route("/leaderboard", get(leaderboard))
        .route("/accounts/{address}/queue", get(queue))
        .route("/accounts/{address}/fund", post(fund))
        .route("/accounts/{address}/fees", post(fee_discounts))
        .route(
            "/accounts/{address}/rules",
            get(challenge_get).post(challenge_set),
        )
        .route("/oi-cap", post(oi_cap))
        .route("/post-only", get(post_only_get).post(post_only_set))
        .route("/accounts/{address}/reset", post(reset))
        .route("/agents", post(register_agent))
        .route("/agents/{agent}", delete(remove_agent))
        .route("/mark", post(set_mark))
        .route("/events", get(events))
        .route("/recordings", get(recordings))
        .route("/chaos", get(chaos_get).post(chaos_set))
        .route("/chaos/once", post(chaos_once))
        .route("/chaos/drop-websockets", post(chaos_drop))
        .layer(axum::middleware::from_fn_with_state(state, guard))
        // Bots annotate from wherever they trade, so this one is not behind the admin guard.
        .route("/annotate", post(annotate_route))
}

/// Admits loopback callers when no admin token is configured, and only requests carrying the
/// token when one is. A request without a known peer address (an embedding that does not
/// record it) counts as remote.
async fn guard(State(state): State<Shared>, request: Request, next: Next) -> Response {
    let authorization = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    match admit(state.cfg.admin_token.as_deref(), authorization, peer) {
        Ok(()) => next.run(request).await,
        Err(StatusCode::UNAUTHORIZED) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "admin token required: Authorization: Bearer <token>"})),
        )
            .into_response(),
        Err(status) => (
            status,
            Json(json!({"error": "the admin API only answers loopback callers unless an admin token is configured"})),
        )
            .into_response(),
    }
}

/// The admin access rule: with a token, `Authorization: Bearer <token>` is required (`401`
/// otherwise) from any address; without one, only loopback peers are admitted (`403`).
pub fn admit(
    token: Option<&str>,
    authorization: Option<&str>,
    peer: Option<std::net::IpAddr>,
) -> Result<(), StatusCode> {
    match token.filter(|t| !t.is_empty()) {
        Some(token) => {
            let presented = authorization
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::trim);
            if presented.is_some_and(|p| constant_time_eq(p.as_bytes(), token.as_bytes())) {
                Ok(())
            } else {
                Err(StatusCode::UNAUTHORIZED)
            }
        }
        None if peer.is_some_and(|ip| ip.is_loopback()) => Ok(()),
        None => Err(StatusCode::FORBIDDEN),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn bad(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": message.into()})),
    )
        .into_response()
}

fn unavailable(e: impl std::fmt::Display) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": e.to_string()})),
    )
        .into_response()
}

/// An error answer, boxed to keep `Result`s small.
type Rejection = Box<Response>;

fn address(text: &str) -> Result<String, Rejection> {
    HexAddress::parse(text)
        .map(|a| a.as_str().to_string())
        .map_err(|_| Box::new(bad(format!("invalid address {text:?}"))))
}

/// A decimal given as a JSON string or number.
fn decimal(v: &Value) -> Option<Decimal> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Advance {
    to_ms: Option<u64>,
}

async fn advance(State(state): State<Shared>, Json(body): Json<Advance>) -> Response {
    match state.rt.advance(body.to_ms).await {
        Ok(time) => Json(json!({"timeMs":time, "feedEnded":state.rt.feed_ended()})).into_response(),
        Err(RuntimeError::Clock(message)) => bad(message),
        Err(e) => unavailable(e),
    }
}

async fn health(State(state): State<Shared>) -> Response {
    let engine = state
        .rt
        .view(|e| {
            json!({
                "timeMs": e.now(),
                "accounts": e.account_addresses().len(),
                "pendingCommands": e.pending_commands(),
            })
        })
        .await;
    match engine {
        Ok(engine) => Json(json!({
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION"),
            "uptimeSecs": state.started.elapsed().as_secs(),
            "feed": state.market.status(),
            "feedEnded": state.rt.feed_ended(),
            "strategyClock": state.cfg.strategy_clock(),
            "engine": engine,
        }))
        .into_response(),
        Err(e) => unavailable(e),
    }
}

async fn config(State(state): State<Shared>) -> Response {
    let mut cfg = state.cfg.clone();
    if cfg.admin_token.is_some() {
        cfg.admin_token = Some("<redacted>".to_string());
    }
    Json(&cfg).into_response()
}

async fn account_row(state: &Shared, addr: String) -> Result<Value, Rejection> {
    let agents: Vec<String> = state
        .registry()
        .agents
        .iter()
        .filter(|(_, a)| a.master == addr)
        .map(|(k, _)| k.clone())
        .collect();
    state
        .rt
        .view_capital(move |e, ledger| {
            let capital = ledger.get(&addr);
            let cs = e.clearinghouse_state(&addr);
            json!({
                "address": addr,
                "exists": e.has_account(&addr),
                "accountValue": format::usd(cs.margin_summary.account_value),
                "startEquity": format::usd(capital.start),
                "netDeposits": format::usd(capital.net),
                "pnl": format::usd(capital.pnl(cs.margin_summary.account_value)),
                "withdrawable": format::usd(cs.withdrawable),
                "positions": cs.asset_positions.len(),
                "openOrders": e.open_orders(&addr).len(),
                "fills": e.account(&addr).map_or(0, |a| a.fills.len()),
                "agents": agents,
            })
        })
        .await
        .map_err(|e| Box::new(unavailable(e)))
}

async fn accounts(State(state): State<Shared>) -> Response {
    let addrs: Vec<String> = match state
        .rt
        .view(|e| {
            e.account_addresses()
                .iter()
                .map(|a| a.to_string())
                .collect()
        })
        .await
    {
        Ok(a) => a,
        Err(e) => return unavailable(e),
    };
    let mut rows = Vec::new();
    for addr in addrs {
        match account_row(&state, addr).await {
            Ok(row) => rows.push(row),
            Err(r) => return *r,
        }
    }
    Json(rows).into_response()
}

/// Query of `GET /shadowbook/leaderboard`.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct LeaderboardQuery {
    window: Option<String>,
    sort: Option<String>,
}

/// `GET /shadowbook/leaderboard?window=day|week|month|allTime&sort=pnl|roi|vlm|accountValue`:
/// every paper account in the row shape of mainnet's leaderboard
/// (`stats-data.hyperliquid.xyz/Mainnet/leaderboard`, 2026-12-16): `ethAddress`,
/// `accountValue`, `windowPerformances` with `pnl`, `roi` and `vlm` per window, `prize` 0 and the
/// `setDisplayName` name. Mainnet's file is unordered; this one is ranked, highest first, by
/// `sort` (default `pnl`) in `window` (default `allTime`), ties by address. A sub-account is no
/// row of its own: its value, PnL and volume count in its master's row. The figures come from
/// the `portfolio` history ([`crate::portfolio`]): `accountValue` is the total value (perps,
/// spot, vault shares), each window's PnL and ROI those of the total or the perp series,
/// whichever made more, and its volume the total volume.
async fn leaderboard(
    State(state): State<Shared>,
    axum::extract::Query(q): axum::extract::Query<LeaderboardQuery>,
) -> Response {
    let window = q.window.unwrap_or_else(|| "allTime".into());
    let Some(slot) = ["day", "week", "month", "allTime"]
        .iter()
        .position(|w| *w == window)
    else {
        return bad("window must be day, week, month or allTime");
    };
    let sort = q.sort.unwrap_or_else(|| "pnl".into());
    if !["pnl", "roi", "vlm", "accountValue"].contains(&sort.as_str()) {
        return bad("sort must be pnl, roi, vlm or accountValue");
    }
    let names = state.registry().display_names.clone();
    let rows = state
        .rt
        .view_capital_portfolio(move |e, capital, history| {
            let t = e.now().max(1);
            // Sub-accounts are not rows: each counts in its master's (mainnet's leaderboard
            // has none of a master's 50 sub-accounts and the master's value is their sum).
            e.account_addresses()
                .into_iter()
                .filter(|a| e.sub_account_master(a).is_none())
                .map(|a| {
                    let mut members = vec![a];
                    members.extend(e.sub_accounts_of(a).into_iter().map(|(s, _)| s));
                    let group: Vec<(&[crate::portfolio::Sample], crate::portfolio::Sample)> =
                        members
                            .iter()
                            .map(|m| {
                                (
                                    history.samples(m),
                                    crate::portfolio::Sample::of(e, capital, m, t),
                                )
                            })
                            .collect();
                    let value = group.iter().map(|(_, now)| now.total.value).sum();
                    let perf = crate::portfolio::performances(&group);
                    (a.to_string(), value, perf)
                })
                .collect::<Vec<_>>()
        })
        .await;
    let mut rows = match rows {
        Ok(r) => r,
        Err(e) => return unavailable(e),
    };
    let key = |(_, value, perf): &(String, Decimal, Vec<crate::portfolio::Performance>)| {
        let (_, pnl, roi, vlm) = perf[slot];
        match sort.as_str() {
            "roi" => roi,
            "vlm" => vlm,
            "accountValue" => *value,
            _ => pnl,
        }
    };
    crate::portfolio::rank(&mut rows, key, |r| r.0.as_str());
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|(address, value, perf)| {
            let windows: Vec<Value> = perf
                .into_iter()
                .map(|(w, pnl, roi, vlm)| {
                    json!([w, {
                        "pnl": format::usd(pnl).to_string(),
                        "roi": sb_types::Num(roi.round_dp(10)).to_string(),
                        "vlm": format::usd(vlm).to_string(),
                    }])
                })
                .collect();
            json!({
                "ethAddress": address,
                "accountValue": format::usd(value).to_string(),
                "windowPerformances": windows,
                "prize": 0,
                "displayName": names.get(&address),
            })
        })
        .collect();
    Json(json!({"leaderboardRows": rows})).into_response()
}

/// `GET /shadowbook/accounts/<addr>/queue`: the account's open orders, each with the engine's
/// estimate of its place in the queue (`null` for triggers and prices never seen in the book).
async fn queue(State(state): State<Shared>, Path(addr): Path<String>) -> Response {
    let addr = match address(&addr) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let rows = state
        .rt
        .view(move |e| {
            e.open_orders(&addr)
                .iter()
                .map(|o| {
                    let v = serde_json::to_value(o).unwrap_or(Value::Null);
                    json!({
                        "oid": v["oid"],
                        "coin": v["coin"],
                        "side": v["side"],
                        "limitPx": v["limit_px"],
                        "sz": v["sz"],
                        "queue": v["queue"],
                    })
                })
                .collect::<Vec<Value>>()
        })
        .await;
    match rows {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => unavailable(e),
    }
}

async fn run(state: &Shared, addr: &str, command: Command) -> Result<(), Rejection> {
    match state.rt.execute(addr, command).await {
        Ok(CommandOutcome::Error(m)) => Err(Box::new(bad(m))),
        Ok(_) => Ok(()),
        Err(e) => Err(Box::new(unavailable(e))),
    }
}

async fn create_account(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let addr = match body.get("address").and_then(Value::as_str).map(address) {
        Some(Ok(a)) => a,
        Some(Err(r)) => return *r,
        None => return bad("missing \"address\""),
    };
    let balance = match body.get("balance") {
        None | Some(Value::Null) => None,
        Some(v) => match decimal(v) {
            Some(d) => Some(d),
            None => return bad("\"balance\" must be a decimal"),
        },
    };
    if let Err(r) = run(&state, &addr, Command::CreateAccount { balance }).await {
        return *r;
    }
    match account_row(&state, addr).await {
        Ok(row) => Json(row).into_response(),
        Err(r) => *r,
    }
}

async fn fund(
    State(state): State<Shared>,
    Path(addr): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let addr = match address(&addr) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let Some(amount) = body.get("amount").and_then(decimal) else {
        return bad("\"amount\" must be a decimal");
    };
    if let Err(r) = run(&state, &addr, Command::Fund { amount }).await {
        return *r;
    }
    match account_row(&state, addr).await {
        Ok(row) => Json(row).into_response(),
        Err(r) => *r,
    }
}

/// `POST /shadowbook/accounts/{address}/fees {"hypeStaked": "1500", "referred": true}`: the
/// account's staking and referral fee discounts (trading-rules 7.1). A missing field is left as
/// it was.
async fn fee_discounts(
    State(state): State<Shared>,
    Path(addr): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let addr = match address(&addr) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let hype_staked = match body.get("hypeStaked") {
        None | Some(Value::Null) => None,
        Some(v) => match decimal(v) {
            Some(d) if !d.is_sign_negative() => Some(d),
            _ => return bad("\"hypeStaked\" must be a non-negative decimal"),
        },
    };
    let referred = match body.get("referred") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return bad("\"referred\" must be a boolean"),
    };
    let command = Command::SetFeeDiscounts {
        hype_staked,
        referred,
    };
    if let Err(r) = run(&state, &addr, command).await {
        return *r;
    }
    match account_row(&state, addr).await {
        Ok(row) => Json(row).into_response(),
        Err(r) => *r,
    }
}

/// `POST /shadowbook/accounts/{address}/rules {"maxDailyLoss": "500", "maxDrawdown": "1000",
/// "profitTarget": "800"}`: prop-firm challenge rules in USDC, all optional. Starts a new
/// challenge at the current equity (unlocking a locked account); `{}` or all `null` removes it.
/// Answers like the `GET`.
async fn challenge_set(
    State(state): State<Shared>,
    Path(addr): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let addr = match address(&addr) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let Some(fields) = body.as_object() else {
        return bad("the body must be an object");
    };
    const KEYS: [&str; 3] = ["maxDailyLoss", "maxDrawdown", "profitTarget"];
    if let Some(k) = fields.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return bad(format!("unknown field {k:?}; expected one of {KEYS:?}"));
    }
    let mut values = [None; 3];
    for (slot, key) in values.iter_mut().zip(KEYS) {
        *slot = match body.get(key) {
            None | Some(Value::Null) => None,
            Some(v) => match decimal(v) {
                Some(d) if d > Decimal::ZERO => Some(d),
                _ => return bad(format!("\"{key}\" must be a positive decimal")),
            },
        };
    }
    let [max_daily_loss, max_drawdown, profit_target] = values;
    let rules = sb_engine::ChallengeRules {
        max_daily_loss,
        max_drawdown,
        profit_target,
    };
    let command = Command::SetChallengeRules {
        rules: (!rules.is_empty()).then_some(rules),
    };
    if let Err(r) = run(&state, &addr, command).await {
        return *r;
    }
    challenge_row(&state, addr).await
}

/// `GET /shadowbook/accounts/{address}/rules`: `{address, rules, status}`; both `null` without
/// a challenge. `status` has the current equity, the start, day-start and peak equity, the
/// losses measured against the rules, the breach that locked the account and whether the
/// profit target was reached.
async fn challenge_get(State(state): State<Shared>, Path(addr): Path<String>) -> Response {
    match address(&addr) {
        Ok(a) => challenge_row(&state, a).await,
        Err(r) => *r,
    }
}

async fn challenge_row(state: &Shared, addr: String) -> Response {
    let row = state
        .rt
        .view(move |e| {
            let opt = |d: Option<Decimal>| d.map(|d| format::usd(d).to_string());
            let Some(c) = e.challenge(&addr) else {
                return json!({"address": addr, "rules": null, "status": null});
            };
            let equity = e.challenge_equity(&addr).unwrap_or_default();
            let usd = |d: Decimal| format::usd(d).to_string();
            json!({
                "address": addr,
                "rules": {
                    "maxDailyLoss": opt(c.rules.max_daily_loss),
                    "maxDrawdown": opt(c.rules.max_drawdown),
                    "profitTarget": opt(c.rules.profit_target),
                },
                "status": {
                    "setAt": c.set_at,
                    "equity": usd(equity),
                    "startEquity": usd(c.start_equity),
                    "dayStartEquity": usd(c.day_start_equity),
                    "peakEquity": usd(c.peak_equity),
                    "pnl": usd(equity - c.start_equity),
                    "dailyLoss": usd(c.day_start_equity - equity),
                    "drawdown": usd(c.peak_equity - equity),
                    "locked": c.breach.is_some(),
                    "breach": c.breach.as_ref().map(|b| json!({
                        "rule": b.rule.as_str(),
                        "limit": usd(b.limit),
                        "loss": usd(b.loss),
                        "equity": usd(b.equity),
                        "time": b.time_ms,
                        "message": b.message(),
                    })),
                    "targetReached": c.target_reached_at.is_some(),
                    "targetReachedAt": c.target_reached_at,
                },
            })
        })
        .await;
    match row {
        Ok(row) => Json(row).into_response(),
        Err(e) => unavailable(e),
    }
}

/// `POST /shadowbook/oi-cap {"coins": ["CANTO"]}`: replace the list of coins at their
/// open-interest cap (trading-rules 4.3). The server also mirrors mainnet's
/// `perpsAtOpenInterestCap` on its own; this overrides it until the next refresh.
async fn oi_cap(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let Some(coins) = body.get("coins").and_then(Value::as_array).and_then(|a| {
        a.iter()
            .map(|c| c.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
    }) else {
        return bad("\"coins\" must be an array of coin names");
    };
    if let Err(r) = run(
        &state,
        crate::state::OI_CAP_ACCOUNT,
        Command::SetOpenInterestCapped {
            coins: coins.clone(),
        },
    )
    .await
    {
        return *r;
    }
    Json(json!({ "coins": coins })).into_response()
}

/// `GET /shadowbook/post-only`: `{"untilMs": <engine time> | null}`.
async fn post_only_get(State(state): State<Shared>) -> Response {
    match state.rt.view(|e| e.post_only_until()).await {
        Ok(until) => Json(json!({ "untilMs": until })).into_response(),
        Err(e) => unavailable(e),
    }
}

/// `POST /shadowbook/post-only {"secs": 60}`: for that long only ALO orders are accepted; any
/// other order is rejected with mainnet's `Only post-only orders allowed immediately after a
/// network upgrade`. `{"secs": 0}` ends the window. Answers like the `GET`.
async fn post_only_set(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let Some(secs) = body
        .get("secs")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s >= 0.0)
    else {
        return bad("\"secs\" must be a non-negative number");
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ms = (secs * 1000.0).round() as u64;
    if let Err(r) = run(
        &state,
        crate::state::OI_CAP_ACCOUNT,
        Command::SetPostOnlyWindow { ms },
    )
    .await
    {
        return *r;
    }
    post_only_get(State(state)).await
}

async fn reset(
    State(state): State<Shared>,
    Path(addr): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let addr = match address(&addr) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let balance = match body.as_ref().and_then(|b| b.get("balance")) {
        None | Some(Value::Null) => None,
        Some(v) => match decimal(v) {
            Some(d) if !d.is_sign_negative() => Some(d),
            _ => return bad("\"balance\" must be a non-negative decimal"),
        },
    };
    let input = Input::ResetAccount {
        address: addr.clone(),
        balance,
    };
    if let Err(e) = state.rt.apply(input).await {
        return unavailable(e);
    }
    match account_row(&state, addr).await {
        Ok(row) => Json(row).into_response(),
        Err(r) => *r,
    }
}

/// `POST /shadowbook/mark {"coin": "BTC", "markPx": "50000"}`: override a coin's mark price
/// until the feed's next one and run the trigger and liquidation checks against it. Meant for
/// tests and demonstrations in replay mode, whose recordings carry no mark prices.
async fn set_mark(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let Some(coin) = body.get("coin").and_then(Value::as_str).map(str::to_string) else {
        return bad("missing \"coin\"");
    };
    let mark_px = match body.get("markPx").and_then(decimal) {
        Some(d) if d > Decimal::ZERO => d,
        _ => return bad("\"markPx\" must be a positive decimal"),
    };
    let result = state
        .rt
        .apply(Input::SetMark {
            coin: coin.clone(),
            mark_px,
        })
        .await;
    match result {
        Ok(true) => Json(json!({"coin": coin, "markPx": mark_px.to_string()})).into_response(),
        Ok(false) => bad(format!("unknown coin {coin}")),
        Err(e) => unavailable(e),
    }
}

async fn register_agent(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let field = |name: &str| match body.get(name).and_then(Value::as_str).map(address) {
        Some(Ok(a)) => Ok(a),
        Some(Err(r)) => Err(r),
        None => Err(Box::new(bad(format!("missing \"{name}\"")))),
    };
    let (master, agent) = match (field("master"), field("agent")) {
        (Ok(m), Ok(a)) => (m, a),
        (Err(r), _) | (_, Err(r)) => return *r,
    };
    if master == agent {
        return bad("an account cannot be its own agent");
    }
    // The master must exist for the agent to resolve to it.
    if let Err(r) = run(&state, &master, Command::CreateAccount { balance: None }).await {
        return *r;
    }
    let command = Command::RegisterAgent {
        agent: agent.clone(),
    };
    if let Err(r) = run(&state, &master, command).await {
        return *r;
    }
    let info = AgentInfo {
        master: master.clone(),
        name: body
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        valid_until: body
            .get("validUntil")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| state.wall_ms() + AGENT_DEFAULT_LIFETIME_MS),
    };
    let replaced = state.registry().approve_agent(&agent, info.clone());
    Json(json!({
        "master": master,
        "agent": agent,
        "name": info.name,
        "validUntil": info.valid_until,
        "replaced": replaced,
    }))
    .into_response()
}

async fn remove_agent(State(state): State<Shared>, Path(agent): Path<String>) -> Response {
    let agent = match address(&agent) {
        Ok(a) => a,
        Err(r) => return *r,
    };
    if state.registry().remove_agent(&agent) {
        Json(json!({"agent": agent, "removed": true})).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("{agent} is not a registered agent")})),
        )
            .into_response()
    }
}

/// Engine effects as they happen, one JSON object per line:
/// `{"timeMs": <exchange time>, "effect": <effect>}`.
async fn events(State(state): State<Shared>) -> Response {
    let rx = state.rt.effects();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        let chunk = match rx.recv().await {
            Ok(batch) => batch
                .effects
                .iter()
                .map(|effect| json!({"timeMs": batch.time_ms, "effect": effect}).to_string() + "\n")
                .collect::<String>(),
            Err(RecvError::Lagged(n)) => json!({"lagged": n}).to_string() + "\n",
            Err(RecvError::Closed) => return None,
        };
        Some((Ok::<_, std::convert::Infallible>(chunk), rx))
    });
    let mut r = Response::new(Body::from_stream(stream));
    r.headers_mut().insert(
        CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/x-ndjson"),
    );
    r
}

/// `GET /shadowbook/recordings`: the sessions in the recording directory, oldest first, and the
/// name of the one being written.
async fn recordings(State(state): State<Shared>) -> Response {
    let current = state.rt.recording().map(|r| r.session.clone());
    let Some(dir) = state.cfg.recording_dir() else {
        return Json(json!({"dir": null, "current": current, "sessions": []})).into_response();
    };
    // Absolute, so `shadowbook scope --live` finds the session from any directory.
    let listed = tokio::task::spawn_blocking(move || {
        let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        sb_recorder::list_sessions(&dir).map(|sessions| (dir, sessions))
    })
    .await;
    match listed {
        Ok(Ok((dir, sessions))) => {
            let rows: Vec<Value> = sessions
                .into_iter()
                .map(|s| {
                    let recording = current.as_deref() == Some(s.session.as_str());
                    json!({
                        "session": s.session,
                        "path": s.path,
                        "segments": s.segments,
                        "bytes": s.bytes,
                        "recording": recording,
                        "closed": s.meta.as_ref().is_some_and(|m| m.closed),
                        "meta": s.meta,
                    })
                })
                .collect();
            Json(json!({"dir": dir, "current": current, "sessions": rows})).into_response()
        }
        Ok(Err(e)) => unavailable(e),
        Err(e) => unavailable(e),
    }
}

async fn annotate_route(State(state): State<Shared>, body: axum::body::Bytes) -> Response {
    let body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("body is not JSON: {e}")),
    };
    match annotate(&state, &body).await {
        Ok(v) => Json(v).into_response(),
        Err((status, message)) => (status, Json(json!({"error": message}))).into_response(),
    }
}

/// Parses an annotation body and stores it. Shared by `POST /shadowbook/annotate` and the
/// websocket `post` request of type `annotate`. The answer is the stored annotation.
pub async fn annotate(state: &Shared, body: &Value) -> Result<Value, (StatusCode, String)> {
    let request = annotation_request(body).map_err(|m| (StatusCode::BAD_REQUEST, m))?;
    match state.rt.annotate(request).await {
        Ok(a) => {
            serde_json::to_value(a).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        Err(e @ RuntimeError::NotRecording) => Err((StatusCode::CONFLICT, e.to_string())),
        Err(e) => Err((StatusCode::SERVICE_UNAVAILABLE, e.to_string())),
    }
}

fn annotation_request(body: &Value) -> Result<AnnotationRequest, String> {
    let text_field = |name: &str| -> Result<Option<String>, String> {
        match body.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("\"{name}\" must be a string")),
        }
    };
    let user = text_field("user")?.ok_or("missing \"user\"")?;
    let user = HexAddress::parse(&user)
        .map(|a| a.as_str().to_string())
        .map_err(|_| format!("invalid address {user:?}"))?;
    let kind = text_field("kind")?.ok_or("missing \"kind\"")?;
    let kind = AnnotationKind::parse(&kind).ok_or_else(|| {
        format!("\"kind\" must be observation, prompt, response, decision or note, not {kind:?}")
    })?;
    let time = match body.get("time") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or("\"time\" must be milliseconds since the epoch")?,
        ),
    };
    let tags = match body.get("tags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|t| t.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or("\"tags\" must be a list of strings")?,
        Some(_) => return Err("\"tags\" must be a list of strings".into()),
    };
    let text = text_field("text")?.unwrap_or_default();
    let data = body.get("data").cloned().unwrap_or(Value::Null);
    if text.trim().is_empty() && data.is_null() {
        return Err("an annotation needs a \"text\" or \"data\": this one says nothing".into());
    }
    let decision_id = match text_field("decisionId")? {
        Some(d) => Some(d),
        None => text_field("decision_id")?,
    };
    Ok(AnnotationRequest {
        user,
        time,
        kind,
        text,
        data,
        tags,
        cloid: text_field("cloid")?,
        decision_id,
        oid: match body.get("oid") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().ok_or("\"oid\" must be an order id")?),
        },
        link: match body.get("link") {
            None | Some(Value::Null) => true,
            Some(v) => v.as_bool().ok_or("\"link\" must be a boolean")?,
        },
    })
}

/// `GET /shadowbook/chaos`: the fault injection settings and what was injected so far.
async fn chaos_get(State(state): State<Shared>) -> Response {
    let mut status = json!({"settings": state.chaos.settings(), "injected": state.chaos.counts()});
    if let Some(rule) = state.chaos.once() {
        status["once"] = json!(rule);
    }
    Json(status).into_response()
}

/// Arm a single HTTP order fault without changing the background rates.
async fn chaos_once(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let rule = match serde_json::from_value(body) {
        Ok(rule) => rule,
        Err(e) => return bad(e.to_string()),
    };
    if !state.chaos.arm(rule) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"an order fault is already pending"})),
        )
            .into_response();
    }
    chaos_get(State(state)).await
}

/// `POST /shadowbook/chaos {httpErrorRate?, lostReplyRate?, wsDropSecs?, wsErrorFrameRate?}`: replaces the settings
/// (omitted keys are off; `{}` turns everything off).
async fn chaos_set(State(state): State<Shared>, Json(body): Json<Value>) -> Response {
    let settings = match serde_json::from_value::<crate::chaos::ChaosSettings>(body)
        .map_err(|e| e.to_string())
        .and_then(crate::chaos::ChaosSettings::validated)
    {
        Ok(s) => s,
        Err(e) => return bad(e),
    };
    state.chaos.set(settings);
    chaos_get(State(state)).await
}

/// `POST /shadowbook/chaos/drop-websockets`: drops every open websocket connection now.
async fn chaos_drop(State(state): State<Shared>) -> Response {
    Json(json!({"dropped": state.rt.router().drop_all()})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_access_rule() {
        let local = Some("127.0.0.1".parse().unwrap());
        let local6 = Some("::1".parse().unwrap());
        let remote = Some("192.168.1.20".parse().unwrap());
        assert_eq!(admit(None, None, local), Ok(()));
        assert_eq!(admit(None, None, local6), Ok(()));
        assert_eq!(admit(None, None, remote), Err(StatusCode::FORBIDDEN));
        assert_eq!(admit(None, None, None), Err(StatusCode::FORBIDDEN));
        assert_eq!(admit(Some("s3cret"), Some("Bearer s3cret"), remote), Ok(()));
        assert_eq!(
            admit(Some("s3cret"), Some("Bearer nope"), remote),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            admit(Some("s3cret"), None, local),
            Err(StatusCode::UNAUTHORIZED),
            "with a token, loopback needs it too"
        );
        assert_eq!(
            admit(Some(""), None, local),
            Ok(()),
            "an empty token is no token"
        );
    }
}
