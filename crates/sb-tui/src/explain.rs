//! Read-only explanation of one order. Step numbers break ties within a block.
//! Commands and fills come from the recording. Queue changes between them
//! are reconstructed by advancing the engine from the initial checkpoint.

use std::collections::BTreeMap;
use std::fmt::Write;

use rust_decimal::Decimal;
use sb_core::MarketEvent;
use sb_engine::{
    CancelStatus, Command, CommandOutcome, Effect, Order, OrderRef, PlaceStatus, QueueSource,
};
use sb_recorder::{Error, Input, Session};
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    step: u64,
    time_ms: u64,
    #[serde(flatten)]
    detail: Detail,
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Detail {
    Submit {
        request_id: u64,
        apply_at: u64,
        action: &'static str,
    },
    Status {
        status: &'static str,
        remaining: Decimal,
    },
    Reject {
        reason: String,
    },
    Cancel {
        result: String,
    },
    Gap {
        reason: String,
    },
    Queue {
        source: QueueSource,
        ahead: Option<Decimal>,
        low: Decimal,
        high: Option<Decimal>,
        in_gap: bool,
    },
    Fill {
        size: Decimal,
        price: Decimal,
        fee: Decimal,
        token: String,
        source: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        trade_id: Option<u64>,
    },
}

/// A deterministic order timeline. The note references omit prompt and response bodies.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Explanation {
    session: String,
    oid: u64,
    coin: String,
    side: &'static str,
    limit: Decimal,
    original_size: Decimal,
    status: &'static str,
    filled_size: Decimal,
    fees: BTreeMap<String, Decimal>,
    notes: Vec<String>,
    events: Vec<Event>,
}

impl Explanation {
    fn new(session: &Session, o: &Order) -> Self {
        Self {
            session: session.id().to_owned(),
            oid: o.oid,
            coin: o.coin.clone(),
            side: if o.side.is_buy() { "buy" } else { "sell" },
            limit: o.limit_px,
            original_size: o.orig_sz,
            status: o.status.as_str(),
            filled_size: Decimal::ZERO,
            fees: BTreeMap::new(),
            notes: session
                .annotations()
                .iter()
                .filter(|a| a.linked_oids.contains(&o.oid))
                .map(|a| a.id.clone())
                .collect(),
            events: Vec::new(),
        }
    }

    fn push(&mut self, step: u64, time_ms: u64, detail: Detail) {
        self.events.push(Event {
            step,
            time_ms,
            detail,
        });
    }

    /// A compact trace. Retain the first and last queue states between fills.
    pub fn to_text(&self) -> String {
        let mut out = format!(
            "#{}  {} {} {} @ {}   {}\n",
            self.oid,
            self.side,
            self.original_size,
            clean(&self.coin),
            self.limit,
            self.status
        );
        let _ = writeln!(out, "    Step     Elapsed   Event");
        let t0 = self.events.first().map_or(0, |e| e.time_ms);
        let show = |n: Option<Decimal>| {
            n.map_or_else(|| "?".to_owned(), |v| v.round_dp(8).normalize().to_string())
        };
        let mut skipped = 0;
        for (i, row) in self.events.iter().enumerate() {
            let ordinary = |e: &Event| matches!(e.detail, Detail::Queue { in_gap: false, .. });
            if i > 0
                && ordinary(row)
                && ordinary(&self.events[i - 1])
                && self.events.get(i + 1).is_some_and(ordinary)
            {
                skipped += 1;
                continue;
            }
            if skipped > 0 {
                let _ = writeln!(
                    out,
                    "                    … {skipped} queue changes (--json for all)"
                );
                skipped = 0;
            }
            let _ = write!(
                out,
                "  {:>6}  {:>9.3}s   ",
                row.step,
                row.time_ms.saturating_sub(t0) as f64 / 1000.0
            );
            match &row.detail {
                Detail::Submit {
                    action, apply_at, ..
                } => {
                    let _ = writeln!(
                        out,
                        "{action} submitted, due in {} ms",
                        apply_at.saturating_sub(row.time_ms)
                    );
                }
                Detail::Status { status, remaining } => {
                    let _ = writeln!(out, "{status}   {remaining} remaining");
                }
                Detail::Reject { reason } => {
                    let _ = writeln!(out, "rejected   {}", clean(reason));
                }
                Detail::Cancel { result } => {
                    let _ = writeln!(out, "cancel   {}", clean(result));
                }
                Detail::Gap { reason } => {
                    let _ = writeln!(out, "feed gap   {}", clean(reason));
                }
                Detail::Queue {
                    source,
                    ahead,
                    low,
                    high,
                    in_gap,
                } => {
                    let label = if *in_gap {
                        "uncertain"
                    } else if *source == QueueSource::Observed {
                        "observed"
                    } else {
                        "estimated"
                    };
                    let _ = writeln!(
                        out,
                        "{label} ahead {}   [{} … {}]   {source:?}",
                        show(*ahead),
                        show(Some(*low)),
                        show(*high)
                    );
                }
                Detail::Fill {
                    size,
                    price,
                    fee,
                    token,
                    source,
                    trade_id,
                } => {
                    let why = match source.as_str() {
                        "Trade" => "trade at limit",
                        "TradeThrough" => "trade through limit",
                        "Resync" => "uncertain across feed gap",
                        "Observed" => "observed queue",
                        "Churn" => "estimated turnover",
                        "TAKER" => "crossed the book",
                        "IMPACT~" => "modelled depth",
                        "LIQ" => "liquidation",
                        other => other,
                    };
                    let _ = write!(
                        out,
                        "fill {size} @ {price}   fee {fee} {}   {why}",
                        clean(token)
                    );
                    if let Some(id) = trade_id {
                        let _ = write!(out, "   tid {id}");
                    }
                    out.push('\n');
                }
            }
        }
        let _ = write!(
            out,
            "Filled in session   {} {}",
            self.filled_size,
            clean(&self.coin)
        );
        for (token, total) in &self.fees {
            let _ = write!(out, "   fees {total} {}", clean(token));
        }
        if !self.notes.is_empty() {
            let _ = write!(out, "   notes {}", clean(&self.notes.join(", ")));
        }
        out.push('\n');
        out
    }
}

fn clean(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

/// Find an order by its engine-wide ID. A missing ID returns None.
pub fn order(session: &Session, oid: u64) -> Result<Option<Explanation>, Error> {
    let mut state = session.start_state()?;
    let key = OrderRef::Oid(oid);
    let initial = state
        .engine
        .account_addresses()
        .into_iter()
        .find_map(|a| state.engine.order_status(a, &key));
    let mut owner = initial.as_ref().map(|o| o.account.clone());

    let mut trace = initial.as_ref().map(|o| {
        let mut trace = Explanation::new(session, o);
        trace.push(
            0,
            state.time_ms,
            Detail::Status {
                status: o.status.as_str(),
                remaining: o.sz,
            },
        );
        trace
    });
    let mut pending = BTreeMap::new();
    let mut last_queue = None;
    session.advance_with(&mut state, u64::MAX, |step, engine| {
        let seq = step.seq;
        let now = step.time_ms;
        match &step.input {
            Input::Submit(s) | Input::Execute(s) => {
                let cancel = match &s.command {
                    Command::Cancel { cancels } if owner.as_ref() == Some(&s.account) => {
                        cancels.iter().position(|(_, id)| *id == oid)
                    }
                    Command::CancelByCloid { cancels } if owner.as_ref() == Some(&s.account) => {
                        // A client ID can be reused after an order closes.
                        cancels.iter().position(|(_, id)| {
                            engine
                                .order_status(&s.account, &OrderRef::Cloid(id.clone()))
                                .is_some_and(|o| o.oid == oid)
                        })
                    }
                    _ => None,
                };
                pending.insert(s.request_id, (seq, now, s.apply_at, cancel));
            }
            Input::MoveAccount { from, to }
                if owner.as_ref() == Some(from) && !engine.has_account(from) =>
            {
                owner = Some(to.clone())
            }
            _ => {}
        }
        for fx in &step.effects {
            match fx {
                Effect::OrderUpdate { order: o } if o.oid == oid => {
                    let t = trace.get_or_insert_with(|| Explanation::new(session, o));
                    owner = Some(o.account.clone());
                    t.status = o.status.as_str();
                    t.push(
                        seq,
                        o.status_timestamp,
                        Detail::Status {
                            status: t.status,
                            remaining: o.sz,
                        },
                    );
                }
                Effect::Fill { fill: f, .. } if f.oid == oid => {
                    let Some(t) = trace.as_mut() else { continue };
                    t.filled_size += f.sz;
                    *t.fees.entry(f.fee_token.clone()).or_default() += f.total_fee();
                    let source = f.queue.as_ref().map_or_else(
                        || crate::Liquidity::of(f).label().to_string(),
                        |q| format!("{:?}", q.source),
                    );
                    let trade_id = match &step.input {
                        Input::Event(MarketEvent::Trade { tid, coin, .. })
                            if f.queue.is_some() && *coin == f.coin =>
                        {
                            Some(*tid)
                        }
                        _ => None,
                    };
                    t.push(
                        seq,
                        f.time,
                        Detail::Fill {
                            size: f.sz,
                            price: f.px,
                            fee: f.total_fee(),
                            token: f.fee_token.clone(),
                            source,
                            trade_id,
                        },
                    );
                }
                Effect::CommandResult {
                    request_id,
                    time_ms,
                    outcome,
                    ..
                } => {
                    let Some((sent, at, apply_at, cancel)) = pending.remove(request_id) else {
                        continue;
                    };
                    let Some(t) = trace.as_mut() else { continue };
                    let action = match outcome {
                        CommandOutcome::Order(rows) | CommandOutcome::Modify(rows) => {
                            let Some(row) = rows.iter().find(|r| match r {
                                PlaceStatus::Resting { oid: id, .. }
                                | PlaceStatus::Filled { oid: id, .. } => *id == oid,
                                PlaceStatus::Error { oid: id, .. } => *id == Some(oid),
                            }) else {
                                continue;
                            };
                            if let PlaceStatus::Error { message, .. } = row {
                                t.push(
                                    seq,
                                    *time_ms,
                                    Detail::Reject {
                                        reason: message.clone(),
                                    },
                                );
                            }
                            if matches!(outcome, CommandOutcome::Order(_)) {
                                "order"
                            } else {
                                "modify"
                            }
                        }
                        CommandOutcome::Cancel(rows) if cancel.is_some() => {
                            let Some(result) = cancel.and_then(|i| rows.get(i)) else {
                                continue;
                            };
                            let result = match result {
                                CancelStatus::Success => "accepted".to_string(),
                                CancelStatus::Error(m) => m.clone(),
                            };
                            t.push(seq, *time_ms, Detail::Cancel { result });
                            "cancel"
                        }
                        _ => continue,
                    };
                    t.push(
                        sent,
                        at,
                        Detail::Submit {
                            request_id: *request_id,
                            apply_at,
                            action,
                        },
                    );
                }
                _ => {}
            }
        }
        let (Some(t), Some(account)) = (&mut trace, &owner) else {
            return;
        };
        if t.status != "open" && t.status != "triggered" {
            return;
        }
        if let Input::Event(MarketEvent::Gap { coin, reason, .. }) = &step.input
            && coin.as_ref().is_none_or(|c| *c == t.coin)
        {
            t.push(
                seq,
                now,
                Detail::Gap {
                    reason: reason.clone(),
                },
            );
        }
        if let Some(q) = engine.order_status(account, &key).and_then(|o| o.queue) {
            let point = (q.source, q.ahead, q.ahead_lo, q.ahead_hi, q.in_gap);
            if last_queue != Some(point) {
                t.push(
                    seq,
                    now,
                    Detail::Queue {
                        source: q.source,
                        ahead: q.ahead,
                        low: q.ahead_lo,
                        high: q.ahead_hi,
                        in_gap: q.in_gap,
                    },
                );
                last_queue = Some(point);
            }
        }
    })?;
    if let Some(t) = &mut trace {
        t.filled_size = t.filled_size.normalize();
        t.events
            .sort_by_key(|e| (e.step, !matches!(e.detail, Detail::Submit { .. })));
    }
    Ok(trace)
}
