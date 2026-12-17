//! Compact tool replies: every token a reply spends is one the agent cannot spend thinking.
//!
//! Unless a call passes `verbose: true`, a reply loses what carries no information for the
//! agent: nulls and empty lists, wire fields that are always the same (`triggerPx: "0.0"` on a
//! plain limit, a fill's hash), explanations that never change (they are in the tool's
//! description instead), and digits past what a decision needs. Lists of uniform rows become
//! `columns` plus `rows`. `tools/demo/mcp_reply_sizes.py` measures the effect.

use rust_decimal::prelude::*;
use serde_json::{Map, Value, json};

/// Explanations a tool used to repeat in every reply; they are part of its description now.
pub const NOTES: &[(&str, &str)] = &[
    (
        "get_user_fills",
        "totals cover every matched fill, not only the ones shown.",
    ),
    (
        "get_my_funding",
        "Positive usdc was received, negative was paid.",
    ),
    (
        "place_orders",
        "One signed action; each order succeeds or fails on its own (see result).",
    ),
    (
        "list_vaults",
        "get_vault for details and performance; vault_transfer to deposit or withdraw; use_account with a vault you lead to trade it.",
    ),
    (
        "get_rate_limit",
        "Hyperliquid's address budget: 10000 requests plus 1 per USDC traded; a batch of n orders counts n. Past the cap an address may send one request every 10 seconds; cancels have a larger allowance, min(cap + 100000, cap x 2).",
    ),
    (
        "get_server_time",
        "exchangeMs is the clock orders, fills and funding use; in a replay it is the recording's time, not now.",
    ),
    (
        "get_order_flow",
        "Aggressor side from the public tape: a buy lifted the ask, a sell hit the bid. delta = buys - sells in coin units; cvdPath sums it bucket by bucket.",
    ),
    (
        "get_journal",
        "A trade is one order's fills; notes are the ones session_annotate wrote in this MCP session (with oid, or linked to the next order placed).",
    ),
    (
        "get_portfolio_history",
        "Sampled every 15 minutes of exchange time plus now; pnl excludes deposits and transfers, so drawdown and return are trading only.",
    ),
    (
        "get_book_summary",
        "imbalance is (bid USD - ask USD) / (bid USD + ask USD): +1 all bids, -1 all asks; microprice leans toward the thinner side's price. Only the visible 20 levels a side count; visibleBookShorter marks bands wider than that.",
    ),
    (
        "leaderboard",
        "pnl excludes deposits and transfers; roi is pnl over the capital that earned it.",
    ),
    (
        "get_performance",
        "Fill numbers cover the fills the server keeps (latest 2000); a closing fill is one that realizes PnL (a close, a flip, a liquidation, ADL or a spot sell), counted before fees; curve is the allTime portfolio history (drawdown and Sharpe of trading PnL, deposits excluded); for round trips and the queue-model share run `shadowbook report`.",
    ),
    (
        "estimate_fill",
        "Visible book only (20 levels a side); paper fills walk the same book.",
    ),
    (
        "preview_order",
        "The fill estimate uses the visible book only (20 levels a side); paper fills walk the same book.",
    ),
];

/// What `verbose` says in every tool's schema.
pub const VERBOSE_DOC: &str =
    "Full reply: every wire field, nulls and explanations (default false: compact)";

/// Makes `reply` (the answer of `tool`) compact.
pub fn slim(tool: &str, reply: &mut Value) {
    let Some(obj) = reply.as_object_mut() else {
        return;
    };
    if NOTES.iter().any(|(t, _)| *t == tool) {
        obj.remove("note");
    }
    match tool {
        "get_open_orders" => rows_of(obj, "orders", order_row),
        "get_order_status" => {
            if let Some(o) = obj.get_mut("status").and_then(|s| s.get_mut("order")) {
                let status = o["status"].take();
                let time = o["statusTimestamp"].take();
                let mut row = order_row(&o["order"]);
                row["status"] = status;
                row["statusTime"] = time;
                obj.insert("order".into(), row);
                obj.remove("status");
            }
        }
        "get_order_history" => {
            for o in array(obj, "orders") {
                if o["triggerPx"] == "0.0" {
                    o.as_object_mut().map(|m| m.remove("triggerPx"));
                }
                if o["placedAt"] == o["statusTime"] {
                    o.as_object_mut().map(|m| m.remove("placedAt"));
                }
                drop_false(o, "reduceOnly");
            }
        }
        "get_user_fills" => {
            for f in array(obj, "fills") {
                if let Some(m) = f.as_object_mut() {
                    for k in ["hash", "tid", "startPosition", "twapId"] {
                        m.remove(k);
                    }
                    if m.get("feeToken") == Some(&json!("USDC")) {
                        m.remove("feeToken");
                    }
                }
                round(f, "fee", 4);
            }
        }
        "get_account" => {
            obj.remove("server");
            account(obj);
            for d in array(obj, "builderDexes") {
                if let Some(m) = d.as_object_mut() {
                    account(m);
                }
            }
        }
        "get_market" => {
            for side in ["bids", "asks"] {
                if let Some(levels) = obj.get_mut(side).and_then(Value::as_array_mut) {
                    for l in levels.iter_mut() {
                        *l = json!([l["px"], l["sz"]]);
                    }
                }
            }
            obj.insert("levels".into(), json!("[px, sz] best first"));
            round_in(obj, "dayNtlVlm", 0);
            round_in(obj, "openInterest", 0);
        }
        "list_markets" => {
            for m in array(obj, "markets") {
                round(m, "dayNtlVlm", 0);
                round(m, "openInterest", 0);
            }
        }
        "get_recent_trades" => columns(obj, "trades", &["time", "px", "sz", "side"]),
        "get_order_flow" => {
            columns(obj, "cvdPath", &["start", "delta", "cvd"]);
            sig_in(obj, "vwap", 7);
        }
        "get_book_summary" => {
            sig_in(obj, "microprice", 8);
            for b in array(obj, "bands") {
                drop_false(b, "visibleBookShorter");
            }
        }
        "leaderboard" => {
            let you_in_top = obj
                .get("top")
                .and_then(Value::as_array)
                .is_some_and(|t| t.iter().any(|r| r["you"] == true));
            if you_in_top {
                obj.remove("you");
            }
            for r in array(obj, "top") {
                drop_false(r, "you");
                sig(r, "roi", 4);
                round(r, "pnl", 2);
                round(r, "account_value", 2);
            }
        }
        "get_journal" => {
            for t in array(obj, "trades") {
                if t["firstFill"] == t["time"] {
                    t.as_object_mut().map(|m| m.remove("firstFill"));
                }
            }
        }
        "get_performance" => round_in(obj, "accountValue", 2),
        "preview_order" => {
            if let Some(f) = obj.get_mut("fill").and_then(Value::as_object_mut) {
                f.remove("note");
            }
        }
        "place_orders" => {
            for o in array(obj, "orders") {
                if o["status"].get("resting").is_some() || o["status"].get("filled").is_some() {
                    if o["status"].get("filled").is_some() {
                        o["filled"] = o["status"]["filled"].clone();
                    }
                    o.as_object_mut().map(|m| m.remove("status"));
                }
            }
        }
        _ => {}
    }
    for v in obj.values_mut() {
        prune(v);
    }
    if tool == "get_account"
        && obj
            .get("builderDexes")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        obj.remove("builderDexes");
    }
    queue_slim(reply);
    let Some(obj) = reply.as_object_mut() else {
        return;
    };
    // At the top level an empty list says something ("no orders"); a null does not.
    obj.retain(|_, v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()));
}

/// A clearinghouse state: USDC to the cent, no wire-only fields.
fn account(obj: &mut Map<String, Value>) {
    if let Some(m) = obj.get_mut("marginSummary") {
        m.as_object_mut().map(|m| m.remove("totalRawUsd"));
        for k in ["accountValue", "totalNtlPos", "totalMarginUsed"] {
            round(m, k, 2);
        }
    }
    round_in(obj, "withdrawable", 2);
    for p in array(obj, "positions") {
        p["leverage"].as_object_mut().map(|m| m.remove("rawUsd"));
        let since_open = p["cumFunding"]["sinceOpen"].clone();
        p.as_object_mut().map(|m| m.remove("cumFunding"));
        if dec(&since_open).is_some_and(|d| !d.is_zero()) {
            p["fundingSinceOpen"] = since_open;
        }
        for k in ["positionValue", "unrealizedPnl", "marginUsed"] {
            round(p, k, 2);
        }
        sig(p, "liquidationPx", 6);
        sig(p, "returnOnEquity", 4);
    }
}

/// An open order as the agent needs it, from Hyperliquid's frontendOpenOrders row.
fn order_row(o: &Value) -> Value {
    let mut r = Map::new();
    for k in ["oid", "coin"] {
        r.insert(k.into(), o[k].clone());
    }
    r.insert(
        "side".into(),
        json!(match o["side"].as_str() {
            Some("B") => "buy",
            Some("A") => "sell",
            other => other.unwrap_or("?"),
        }),
    );
    r.insert("type".into(), o["orderType"].clone());
    if o["tif"].is_string() {
        r.insert("tif".into(), o["tif"].clone());
    }
    r.insert("px".into(), o["limitPx"].clone());
    r.insert("sz".into(), o["sz"].clone());
    if o["origSz"] != o["sz"] {
        r.insert("origSz".into(), o["origSz"].clone());
    }
    if o["isTrigger"] == true {
        r.insert("triggerPx".into(), o["triggerPx"].clone());
        r.insert("trigger".into(), o["triggerCondition"].clone());
    }
    if o["reduceOnly"] == true {
        r.insert("reduceOnly".into(), json!(true));
    }
    if o["isPositionTpsl"] == true {
        r.insert("positionTpsl".into(), json!(true));
    }
    if o["cloid"].is_string() {
        r.insert("cloid".into(), o["cloid"].clone());
    }
    if o["children"].as_array().is_some_and(|c| !c.is_empty()) {
        let kids: Vec<Value> = o["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(order_row)
            .collect();
        r.insert("children".into(), json!(kids));
    }
    r.insert("time".into(), o["timestamp"].clone());
    Value::Object(r)
}

/// The queue estimate without the engine's bookkeeping.
fn queue_slim(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if let Some(Value::Object(q)) = m.get_mut("queue") {
                q.retain(|k, _| !k.starts_with("blk_"));
                if q.get("traded_since_sample") == Some(&json!("0")) {
                    q.remove("traded_since_sample");
                }
                if q.get("in_gap") == Some(&json!(false)) {
                    q.remove("in_gap");
                }
            }
            m.values_mut().for_each(queue_slim);
        }
        Value::Array(a) => a.iter_mut().for_each(queue_slim),
        _ => {}
    }
}

/// Drops nulls, and empty lists and objects, everywhere below the top level.
fn prune(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.values_mut().for_each(prune);
            m.retain(|_, v| !is_empty(v));
        }
        Value::Array(a) => a.iter_mut().for_each(prune),
        _ => {}
    }
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

fn array<'a>(obj: &'a mut Map<String, Value>, key: &str) -> impl Iterator<Item = &'a mut Value> {
    obj.get_mut(key)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

fn rows_of(obj: &mut Map<String, Value>, key: &str, f: fn(&Value) -> Value) {
    for r in array(obj, key) {
        *r = f(r);
    }
}

/// `[{a, b}, ...]` becomes `{"columns": [a, b], "rows": [[...], ...]}`.
fn columns(obj: &mut Map<String, Value>, key: &str, cols: &[&str]) {
    let Some(list) = obj.get(key).and_then(Value::as_array) else {
        return;
    };
    let rows: Vec<Value> = list
        .iter()
        .map(|r| Value::Array(cols.iter().map(|c| r[*c].clone()).collect()))
        .collect();
    obj.insert(key.into(), json!({"columns": cols, "rows": rows}));
}

fn drop_false(v: &mut Value, key: &str) {
    if v[key] == false {
        v.as_object_mut().map(|m| m.remove(key));
    }
}

fn dec(v: &Value) -> Option<Decimal> {
    match v {
        Value::String(s) => Decimal::from_str(s).ok(),
        Value::Number(n) => Decimal::from_str(&n.to_string()).ok(),
        _ => None,
    }
}

/// Rounds a decimal string to `dp` places (keeps it a string).
fn round(v: &mut Value, key: &str, dp: u32) {
    if let Some(d) = dec(&v[key])
        && v[key].is_string()
    {
        v[key] = json!(d.round_dp(dp).normalize().to_string());
    }
}

fn round_in(obj: &mut Map<String, Value>, key: &str, dp: u32) {
    if let Some(v) = obj.get_mut(key)
        && let Some(d) = dec(v)
        && v.is_string()
    {
        *v = json!(d.round_dp(dp).normalize().to_string());
    }
}

/// Rounds to `n` significant digits, never dropping integer digits.
fn sig(v: &mut Value, key: &str, n: u32) {
    if let Some(d) = dec(&v[key])
        && v[key].is_string()
    {
        v[key] = json!(sig_str(d, n));
    }
}

fn sig_in(obj: &mut Map<String, Value>, key: &str, n: u32) {
    if let Some(v) = obj.get_mut(key)
        && let Some(d) = dec(v)
        && v.is_string()
    {
        *v = json!(sig_str(d, n));
    }
}

pub fn sig_str(d: Decimal, n: u32) -> String {
    if d.is_zero() {
        return "0".into();
    }
    let int_digits = d.abs().trunc().to_string().trim_start_matches('0').len() as i64;
    let dp = if int_digits > 0 {
        (n as i64 - int_digits).max(0)
    } else {
        // 0.000123 has three zeros after the point before the first significant digit.
        let s = d.abs().normalize().to_string();
        let frac = s.split('.').nth(1).unwrap_or("");
        let zeros = frac.chars().take_while(|c| *c == '0').count() as i64;
        zeros + n as i64
    };
    d.round_dp(dp as u32).normalize().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn significant_digits() {
        let s = |x: &str, n| sig_str(Decimal::from_str(x).unwrap(), n);
        assert_eq!(s("59089.59403793", 7), "59089.59");
        assert_eq!(s("59089.59403793", 3), "59090");
        assert_eq!(s("-0.0000423083", 4), "-0.00004231");
        assert_eq!(s("0.18769", 3), "0.188");
        assert_eq!(s("0", 3), "0");
    }

    #[test]
    fn open_orders_lose_only_constant_fields() {
        let mut v = json!({"orders": [{"coin": "BTC", "side": "A", "limitPx": "57970.0", "sz": "0.01",
            "oid": 2, "timestamp": 5, "triggerCondition": "Price below 57970", "isTrigger": true,
            "triggerPx": "57970.0", "children": [], "isPositionTpsl": false, "reduceOnly": true,
            "orderType": "Stop Market", "origSz": "0.01", "tif": null, "cloid": null}], "paper": true});
        slim("get_open_orders", &mut v);
        assert_eq!(
            v,
            json!({"orders": [{"oid": 2, "coin": "BTC", "side": "sell", "type": "Stop Market",
                "px": "57970.0", "sz": "0.01", "triggerPx": "57970.0",
                "trigger": "Price below 57970", "reduceOnly": true, "time": 5}], "paper": true})
        );
    }

    #[test]
    fn rows_become_columns_and_nulls_go() {
        let mut v = json!({"coin": "BTC", "trades": [{"time": 1, "px": "2", "sz": "3", "side": "B"}],
                           "x": {"y": null, "z": []}, "top": null});
        slim("get_recent_trades", &mut v);
        assert_eq!(
            v,
            json!({"coin": "BTC", "trades": {"columns": ["time", "px", "sz", "side"],
                   "rows": [[1, "2", "3", "B"]]}})
        );
    }
}
