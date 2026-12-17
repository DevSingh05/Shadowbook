//! Engine views to Hyperliquid wire types.
//!
//! The wire structs of `sb-types` fix key order and string-vs-number types; this module only
//! fills them. USD amounts are shown with at most 6 decimals, like mainnet's own values.

use rust_decimal::Decimal;
use sb_engine as eng;
use sb_types::Num;
use sb_types::common as wire;
use sb_types::info as winfo;
use serde_json::{Value, json};

/// A USD amount as mainnet prints one: at most 6 decimals.
pub fn usd(d: Decimal) -> Num {
    Num(d.round_dp(6))
}

fn num(d: Decimal) -> Num {
    Num(d.normalize())
}

fn summary(s: &eng::MarginSummary) -> wire::MarginSummary {
    wire::MarginSummary {
        account_value: usd(s.account_value),
        total_ntl_pos: usd(s.total_ntl_pos),
        total_raw_usd: usd(s.total_raw_usd),
        total_margin_used: usd(s.total_margin_used),
    }
}

/// `clearinghouseState`.
pub fn clearinghouse_state(s: &eng::ClearinghouseState) -> wire::ClearinghouseState {
    wire::ClearinghouseState {
        margin_summary: summary(&s.margin_summary),
        cross_margin_summary: summary(&s.cross_margin_summary),
        cross_maintenance_margin_used: usd(s.cross_maintenance_margin_used),
        withdrawable: usd(s.withdrawable),
        asset_positions: s
            .asset_positions
            .iter()
            .map(|p| wire::AssetPosition {
                kind: wire::PositionType::OneWay,
                position: wire::Position {
                    coin: p.coin.clone(),
                    szi: num(p.szi),
                    leverage: match p.isolated_raw_usd {
                        Some(raw) => wire::Leverage::Isolated {
                            value: p.leverage,
                            raw_usd: usd(raw),
                        },
                        None => wire::Leverage::Cross { value: p.leverage },
                    },
                    entry_px: Num(p.entry_px.round_dp(6)),
                    position_value: usd(p.position_value),
                    unrealized_pnl: usd(p.unrealized_pnl),
                    return_on_equity: Num(p.return_on_equity.round_dp(10)),
                    liquidation_px: p.liquidation_px.map(|x| Num(x.round_dp(6))),
                    margin_used: usd(p.margin_used),
                    max_leverage: p.max_leverage,
                    cum_funding: wire::CumFunding {
                        all_time: usd(p.cum_funding.all_time),
                        since_open: usd(p.cum_funding.since_open),
                        since_change: usd(p.cum_funding.since_change),
                    },
                },
            })
            .collect(),
        time: s.time,
    }
}

/// `spotClearinghouseState` (`info.md` 5.2) and the `spotState` channel body: every token the
/// account held, by token index, with what open orders hold.
pub fn spot_clearinghouse_state(e: &eng::Engine, user: &str) -> wire::SpotClearinghouseState {
    let mut balances: Vec<wire::SpotBalance> = e
        .spot_balances(user)
        .into_iter()
        .map(|(coin, b, hold)| wire::SpotBalance {
            coin,
            token: b.token,
            total: num(b.total),
            hold: num(hold),
            entry_ntl: num(b.entry_ntl),
        })
        .collect();
    // A unified account's one USDC balance is reported here (docs: "the source of truth for
    // trading account balance across spot and perps"). Not documented, taken from nofx's
    // client (trader_account.go: "Spot USDC total is already the mark-to-market account
    // equity"): `total` adds the first dex's account value, unrealized PnL included, and
    // `hold` adds the margin its positions use.
    if e.account(user)
        .is_some_and(|a| a.abstraction == eng::Abstraction::Unified)
    {
        let ch = e.clearinghouse_state(user);
        let perp_total = ch.margin_summary.account_value;
        let perp_hold = ch.margin_summary.total_margin_used;
        match balances.iter_mut().find(|b| b.coin == "USDC") {
            Some(b) => {
                b.total = num(b.total.0 + perp_total);
                b.hold = num(b.hold.0 + perp_hold);
            }
            None => balances.insert(
                0,
                wire::SpotBalance {
                    coin: "USDC".into(),
                    token: 0,
                    total: num(perp_total),
                    hold: num(perp_hold),
                    entry_ntl: num(Decimal::ZERO),
                },
            ),
        }
    }
    wire::SpotClearinghouseState {
        balances,
        token_to_available_after_maintenance: None,
    }
}

/// The all-zero `clearinghouseState` of an address with nothing.
pub fn empty_clearinghouse_state(time: u64) -> wire::ClearinghouseState {
    let zero = || wire::MarginSummary {
        account_value: Num(Decimal::ZERO),
        total_ntl_pos: Num(Decimal::ZERO),
        total_raw_usd: Num(Decimal::ZERO),
        total_margin_used: Num(Decimal::ZERO),
    };
    wire::ClearinghouseState {
        margin_summary: zero(),
        cross_margin_summary: zero(),
        cross_maintenance_margin_used: Num(Decimal::ZERO),
        withdrawable: Num(Decimal::ZERO),
        asset_positions: Vec::new(),
        time,
    }
}

/// An `openOrders` / `orderUpdates` row.
pub fn basic_order(o: &eng::Order) -> wire::BasicOrder {
    wire::BasicOrder {
        coin: o.coin.clone(),
        side: o.side,
        limit_px: num(o.limit_px),
        sz: num(o.sz),
        oid: o.oid,
        timestamp: o.timestamp,
        orig_sz: num(o.orig_sz),
        cloid: o.cloid.clone(),
    }
}

/// A `frontendOpenOrders` row without its children (see [`frontend_order_in`]).
pub fn frontend_order(o: &eng::Order) -> wire::FrontendOrder {
    frontend_row(o, Vec::new())
}

/// A `frontendOpenOrders` / `historicalOrders` row with its `normalTpsl` children nested under
/// it, as mainnet shows them (`info.md` 4.3).
pub fn frontend_order_in(e: &eng::Engine, o: &eng::Order) -> wire::FrontendOrder {
    let children = e
        .children_of(o)
        .iter()
        .map(|c| {
            let mut row = frontend_order(c);
            // A waiting child shows its parent's oid (fixture BIGTIME row; see `policy`).
            if eng::policy::WAITING_CHILD_SHOWS_PARENT_OID && c.waiting {
                row.oid = o.oid;
            }
            row
        })
        .collect();
    frontend_row(o, children)
}

/// A `userEvents` `nonUserCancel` entry (websocket.md 5.15).
pub fn non_user_cancel(o: &eng::Order) -> sb_types::ws::NonUserCancel {
    sb_types::ws::NonUserCancel {
        coin: o.coin.clone(),
        oid: o.oid,
    }
}

fn frontend_row(o: &eng::Order, children: Vec<wire::FrontendOrder>) -> wire::FrontendOrder {
    let (trigger_condition, is_trigger, trigger_px) = o.trigger_condition();
    wire::FrontendOrder {
        coin: o.coin.clone(),
        side: o.side,
        limit_px: num(o.limit_px),
        sz: num(o.sz),
        oid: o.oid,
        timestamp: o.timestamp,
        trigger_condition,
        is_trigger,
        trigger_px: num(trigger_px),
        children,
        is_position_tpsl: o.is_position_tpsl,
        reduce_only: o.reduce_only,
        order_type: o.order_type().to_string(),
        orig_sz: num(o.orig_sz),
        tif: o.display_tif().map(str::to_string),
        cloid: o.cloid.clone(),
    }
}

/// The wire status of an engine order status (same spelling on both sides).
pub fn order_status(s: eng::OrderStatus) -> wire::OrderStatus {
    serde_json::from_value(Value::String(s.as_str().to_string()))
        .unwrap_or(wire::OrderStatus::Rejected)
}

/// An `orderStatus` / `historicalOrders` row.
pub fn order_with_status(e: &eng::Engine, o: &eng::Order) -> wire::OrderWithStatus {
    wire::OrderWithStatus {
        order: frontend_order_in(e, o),
        status: order_status(o.status),
        status_timestamp: o.status_timestamp,
    }
}

/// An `orderUpdates` element.
pub fn order_update(o: &eng::Order) -> wire::OrderWithStatus<wire::BasicOrder> {
    wire::OrderWithStatus {
        order: basic_order(o),
        status: order_status(o.status),
        status_timestamp: o.status_timestamp,
    }
}

/// A TWAP's `state` object (`TwapState` in the TypeScript SDK): sizes so far, the request,
/// and `stopPx` / `trigger` always `null` (the API action has neither).
pub fn twap_state(user: &str, t: &eng::Twap, executed_sz: Decimal, executed_ntl: Decimal) -> Value {
    json!({
        "coin": t.coin,
        "executedNtl": Num(executed_ntl.round_dp(6).normalize()).to_string(),
        "executedSz": Num(executed_sz.normalize()).to_string(),
        "minutes": t.minutes,
        "randomize": t.randomize,
        "reduceOnly": t.reduce_only,
        "side": if t.side.is_buy() { "B" } else { "A" },
        "stopPx": null,
        "sz": Num(t.sz.normalize()).to_string(),
        "timestamp": t.start,
        "trigger": null,
        "user": user,
    })
}

/// `twapHistory`: an `activated` row when each TWAP started and a row for how it ended, oldest
/// first. `time` is in seconds (TypeScript SDK).
pub fn twap_history(user: &str, acct: &eng::Account) -> Vec<Value> {
    let mut rows: Vec<(u64, Value)> = Vec::new();
    for t in acct.twaps.values() {
        rows.push((t.start, twap_activated_row(user, t)));
        if let Some((ended, row)) = twap_ended_row(user, t) {
            rows.push((ended, row));
        }
    }
    rows.sort_by_key(|(t, _)| *t);
    rows.into_iter().map(|(_, v)| v).collect()
}

/// The `twapHistory` row of a TWAP starting: nothing executed yet.
pub fn twap_activated_row(user: &str, t: &eng::Twap) -> Value {
    json!({
        "time": t.start / 1000,
        "state": twap_state(user, t, Decimal::ZERO, Decimal::ZERO),
        "status": {"status": "activated"},
        "twapId": t.id,
    })
}

/// The `twapHistory` row of how a TWAP ended, with its end time; `None` while it runs.
pub fn twap_ended_row(user: &str, t: &eng::Twap) -> Option<(u64, Value)> {
    let ended = t.ended?;
    let status = match &t.status {
        eng::TwapStatus::Error(d) => json!({"status": "error", "description": d}),
        s => json!({"status": s.wire()}),
    };
    Some((
        ended,
        json!({
            "time": ended / 1000,
            "state": twap_state(user, t, t.executed_sz, t.executed_ntl),
            "status": status,
            "twapId": t.id,
        }),
    ))
}

/// `twapStates`: `[twapId, state]` for every running TWAP of `acct` on perp dex `dex`, by id.
pub fn twap_states(user: &str, acct: &eng::Account, dex: &str) -> Vec<Value> {
    acct.twaps
        .values()
        .filter(|t| t.status == eng::TwapStatus::Running && eng::coin_dex(&t.coin) == dex)
        .map(|t| json!([t.id, twap_state(user, t, t.executed_sz, t.executed_ntl)]))
        .collect()
}

/// `userTwapSliceFills`: `{fill, twapId}` for every fill of a TWAP slice, newest first.
pub fn twap_slice_fills(acct: &eng::Account, max: usize) -> Vec<Value> {
    twap_slice_fills_between(acct, 0, u64::MAX, max)
}

/// [`twap_slice_fills`] whose fill time is within `start..=end` (`userTwapSliceFillsByTime`).
pub fn twap_slice_fills_between(
    acct: &eng::Account,
    start: u64,
    end: u64,
    max: usize,
) -> Vec<Value> {
    let owner: std::collections::BTreeMap<u64, u64> = acct
        .twaps
        .values()
        .flat_map(|t| t.slice_oids.iter().map(move |oid| (*oid, t.id)))
        .collect();
    acct.fills
        .iter()
        .rev()
        .filter(|f| (start..=end).contains(&f.time))
        .filter_map(|f| {
            owner
                .get(&f.oid)
                .map(|id| json!({"fill": fill(f), "twapId": id}))
        })
        .take(max)
        .collect()
}

/// A fill row.
pub fn fill(f: &eng::Fill) -> wire::Fill {
    // Spot amounts carry up to 8 decimals on the wire (`"fee":"2.15733048"`, `"closedPnl":
    // "-364.68983366"` in the `userFills` fixture); perp USDC amounts 6.
    let spot = f.coin.starts_with('@') || f.coin.contains('/');
    let usd = |d: Decimal| if spot { num(d) } else { usd(d) };
    wire::Fill {
        coin: f.coin.clone(),
        px: num(f.px),
        sz: num(f.sz),
        side: f.side,
        time: f.time,
        start_position: num(f.start_position),
        dir: f.dir.clone(),
        closed_pnl: usd(f.closed_pnl),
        hash: f.hash.clone(),
        oid: f.oid,
        crossed: f.crossed,
        // Mainnet's `fee` includes the builder fee (`builderFee` repeats that share).
        fee: usd(f.total_fee()),
        builder_fee: f.builder_fee.filter(|b| !b.is_zero()).map(usd),
        tid: f.tid,
        cloid: f.cloid.clone(),
        liquidation: f.liquidation.as_ref().map(|l| wire::FillLiquidation {
            liquidated_user: l.liquidated_user.clone(),
            mark_px: num(l.mark_px),
            method: l.method.as_str().to_string(),
        }),
        fee_token: f.fee_token.clone(),
        twap_id: f.twap_id,
    }
}

/// A `userFunding` row. Funding has no transaction, so the hash is all zeros as on mainnet.
pub fn user_funding(p: &eng::FundingPayment) -> winfo::UserFundingEntry {
    winfo::UserFundingEntry {
        time: p.time,
        hash: format!("0x{}", "0".repeat(64)),
        delta: winfo::FundingDelta::Funding {
            coin: p.coin.clone(),
            usdc: usd(p.usdc),
            szi: num(p.szi),
            funding_rate: num(p.funding_rate),
            n_samples: None,
        },
    }
}

/// A websocket funding row (`userFundings`, `user` channel).
pub fn ws_funding(p: &eng::FundingPayment) -> sb_types::ws::WsUserFunding {
    sb_types::ws::WsUserFunding {
        time: p.time,
        coin: p.coin.clone(),
        usdc: usd(p.usdc),
        szi: num(p.szi),
        funding_rate: num(p.funding_rate),
        n_samples: None,
    }
}

/// `userRateLimit`.
pub fn rate_limit(r: &eng::RateLimitView) -> winfo::UserRateLimit {
    winfo::UserRateLimit {
        cum_vlm: usd(r.cum_vlm),
        n_requests_used: r.n_requests_used,
        n_requests_cap: r.n_requests_cap,
        n_requests_surplus: r.n_requests_surplus,
    }
}

/// `YYYY-MM-DD` of a day counted from the Unix epoch (proleptic Gregorian, UTC).
pub fn date_of_day(days: u64) -> String {
    // Howard Hinnant's civil-from-days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The `user` channel's liquidation event. The liquidator is a fixed placeholder address
/// (`policy::LIQUIDATOR_ADDRESS`); values are taken before the liquidation, as mainnet reports.
pub fn ws_liquidation(l: &eng::LiquidationEvent) -> sb_types::ws::WsLiquidation {
    sb_types::ws::WsLiquidation {
        lid: l.lid,
        liquidator: eng::policy::LIQUIDATOR_ADDRESS.to_string(),
        liquidated_user: l.liquidated_user.clone(),
        liquidated_ntl_pos: usd(l.liquidated_ntl_pos),
        liquidated_account_value: usd(l.liquidated_account_value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date_of_day(0), "1970-01-01");
        assert_eq!(date_of_day(20_777), "2026-11-20");
        assert_eq!(date_of_day(19_782), "2024-02-29");
    }
}
