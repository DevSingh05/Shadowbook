//! Engine views to Hyperliquid wire types.
//!
//! The wire structs of `sb-types` fix key order and string-vs-number types; this module only
//! fills them. USD amounts are shown with at most 6 decimals, like mainnet's own values.

use rust_decimal::Decimal;
use sb_engine as eng;
use sb_types::Num;
use sb_types::common as wire;
use sb_types::info as winfo;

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
                    leverage: wire::Leverage::Cross { value: p.leverage },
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

/// The all-zero `clearinghouseState` of an address with nothing (also used for builder dexes,
/// where paper accounts hold no separate margin).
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

/// A `frontendOpenOrders` row. Paper orders are plain limit orders, so the trigger fields are
/// the constants mainnet shows for those.
pub fn frontend_order(o: &eng::Order) -> wire::FrontendOrder {
    wire::FrontendOrder {
        coin: o.coin.clone(),
        side: o.side,
        limit_px: num(o.limit_px),
        sz: num(o.sz),
        oid: o.oid,
        timestamp: o.timestamp,
        trigger_condition: "N/A".to_string(),
        is_trigger: false,
        trigger_px: Num(Decimal::ZERO),
        children: Vec::new(),
        is_position_tpsl: false,
        reduce_only: o.reduce_only,
        order_type: "Limit".to_string(),
        orig_sz: num(o.orig_sz),
        tif: Some(
            match o.tif {
                eng::Tif::Gtc => "Gtc",
                eng::Tif::Ioc => "Ioc",
                eng::Tif::Alo => "Alo",
            }
            .to_string(),
        ),
        cloid: o.cloid.clone(),
    }
}

/// The wire status of an engine order status (same spelling on both sides).
pub fn order_status(s: eng::OrderStatus) -> wire::OrderStatus {
    serde_json::from_value(serde_json::Value::String(s.as_str().to_string()))
        .unwrap_or(wire::OrderStatus::Rejected)
}

/// An `orderStatus` / `historicalOrders` row.
pub fn order_with_status(o: &eng::Order) -> wire::OrderWithStatus {
    wire::OrderWithStatus {
        order: frontend_order(o),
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

/// A fill row.
pub fn fill(f: &eng::Fill) -> wire::Fill {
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
        fee: usd(f.fee),
        tid: f.tid,
        cloid: f.cloid.clone(),
        liquidation: None,
        builder_fee: f.builder_fee.filter(|b| !b.is_zero()).map(usd),
        fee_token: f.fee_token.clone(),
        twap_id: None,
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
