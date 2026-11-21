//! The side panels: positions, open orders, fills, the mirrored book and the agent's notes.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sb_engine::{Order, Tif, Tpsl};
use sb_recorder::{AnnotationKind, StateAt};

use super::{Col, col, cols_that_fit, placeholder, put, put_right, row, tint, title_bar, wrap};
use crate::app::App;
use crate::fmt::{dec, offset, signed_dec, truncate, width};

/// Size and price decimals of a coin: Hyperliquid's own (`szDecimals`, and prices with at
/// most `6 - szDecimals` decimals).
fn decimals(state: Option<&StateAt>, coin: &str) -> (u32, u32) {
    let sz = state
        .and_then(|s| s.engine.asset(coin))
        .map_or(4, |a| a.sz_decimals);
    (sz.min(6), 6u32.saturating_sub(sz).min(6))
}

fn header(buf: &mut Buffer, area: Rect, cols: &[Col], n: usize, names: &[&str], style: Style) {
    let cells: Vec<(String, Style)> = names.iter().map(|s| (s.to_string(), style)).collect();
    row(buf, area.x + 1, area.y, cols, n, &cells);
}

/// Open positions of the selected account.
pub fn positions(app: &App, buf: &mut Buffer, area: Rect, focused: bool) {
    let t = &app.theme;
    let state = app.cached_state();
    let acct = app.account();
    let positions = acct
        .and_then(|a| state.and_then(|s| s.account(a)))
        .map(|a| a.positions)
        .unwrap_or_default();
    let detail = if positions.is_empty() {
        String::new()
    } else {
        format!("{}", positions.len())
    };
    let inner = title_bar(t, buf, area, focused, "POSITIONS", &detail);
    if inner.height == 0 {
        return;
    }
    if positions.is_empty() {
        put(
            buf,
            inner.x + 1,
            inner.y,
            inner.width.saturating_sub(1),
            "flat",
            t.dim,
        );
        return;
    }
    const COLS: [Col; 6] = [
        col(6, false),
        col(8, true),
        col(9, true),
        col(9, true),
        col(9, true),
        col(7, true),
    ];
    let n = cols_that_fit(&COLS, inner.width.saturating_sub(1));
    header(
        buf,
        inner,
        &COLS,
        n,
        &["COIN", "SIZE", "ENTRY", "uPnL", "LIQ", "ROE"],
        t.header,
    );
    for (i, p) in positions.iter().enumerate() {
        let y = inner.y + 1 + i as u16;
        if y >= inner.bottom() {
            break;
        }
        let (sz_dp, px_dp) = decimals(state, &p.coin);
        let upnl = p.unrealized_pnl.to_f64().unwrap_or(0.0);
        let side = if p.szi.is_sign_negative() {
            t.ask
        } else {
            t.bid
        };
        let cells = [
            (p.coin.clone(), t.bright),
            (signed_dec(p.szi, sz_dp), side),
            (dec(p.entry_px, px_dp), t.text),
            (signed_dec(p.unrealized_pnl, 2), t.sector(upnl, None)),
            (
                p.liquidation_px.map_or("—".to_string(), |l| dec(l, px_dp)),
                t.dim,
            ),
            (
                format!(
                    "{}%",
                    signed_dec(p.return_on_equity * Decimal::ONE_HUNDRED, 1)
                ),
                t.sector(upnl, None),
            ),
        ];
        row(buf, inner.x + 1, y, &COLS, n, &cells);
    }
}

fn order_type(o: &Order) -> String {
    match &o.trigger {
        Some(tr) => {
            let kind = match tr.tpsl {
                Tpsl::Sl => "STOP",
                Tpsl::Tp => "TP",
            };
            format!("{kind} {}", if tr.is_market { "MKT" } else { "LMT" })
        }
        None => match o.tif {
            Tif::Gtc => "LIMIT".to_string(),
            Tif::Ioc => "IOC".to_string(),
            Tif::Alo => "ALO".to_string(),
        },
    }
}

/// Open orders of the selected account.
pub fn orders(app: &App, buf: &mut Buffer, area: Rect, focused: bool) {
    let t = &app.theme;
    let state = app.cached_state();
    let orders = app
        .account()
        .and_then(|a| state.and_then(|s| s.account(a)))
        .map(|a| a.open_orders)
        .unwrap_or_default();
    let detail = if orders.is_empty() {
        String::new()
    } else {
        format!("{}", orders.len())
    };
    let inner = title_bar(t, buf, area, focused, "ORDERS", &detail);
    if inner.height == 0 {
        return;
    }
    if orders.is_empty() {
        put(
            buf,
            inner.x + 1,
            inner.y,
            inner.width.saturating_sub(1),
            "no open orders",
            t.dim,
        );
        return;
    }
    const COLS: [Col; 6] = [
        col(4, false),
        col(8, false),
        col(9, true),
        col(8, true),
        col(9, true),
        col(2, false),
    ];
    let n = cols_that_fit(&COLS, inner.width.saturating_sub(1));
    header(
        buf,
        inner,
        &COLS,
        n,
        &["SIDE", "TYPE", "PRICE", "SIZE", "AHEAD~", ""],
        t.header,
    );
    let room = inner.height.saturating_sub(1) as usize;
    for (i, o) in orders.iter().take(room).enumerate() {
        let y = inner.y + 1 + i as u16;
        let (sz_dp, px_dp) = decimals(state, &o.coin);
        let buy = o.side.is_buy();
        let px = o.trigger.as_ref().map_or(o.limit_px, |tr| tr.trigger_px);
        let ahead = o.queue.as_ref().and_then(|q| q.ahead).map_or_else(
            || {
                if o.trigger.is_none() {
                    "?".to_string()
                } else {
                    String::new()
                }
            },
            |a| dec(a, sz_dp),
        );
        let cells = [
            (
                if buy { "BUY" } else { "SELL" }.to_string(),
                if buy { t.bid } else { t.ask },
            ),
            (order_type(o), t.text),
            (dec(px, px_dp), t.bright),
            (dec(o.sz, sz_dp), t.text),
            (ahead, t.dim),
            (if o.reduce_only { "RO" } else { "" }.to_string(), t.dim),
        ];
        row(buf, inner.x + 1, y, &COLS, n, &cells);
    }
    if orders.len() > room && room > 0 {
        let more = format!("+{} more", orders.len() - room);
        put_right(
            buf,
            inner.x,
            inner.bottom() - 1,
            inner.width.saturating_sub(1),
            &more,
            t.dim,
        );
    }
}

/// Fills of the selected account at or before the cursor, newest first.
pub fn fills(app: &App, buf: &mut Buffer, area: Rect, focused: bool) {
    let t = &app.theme;
    let m = &app.model;
    let state = app.cached_state();
    let Some(acct) = app.account() else {
        let inner = title_bar(t, buf, area, focused, "FILLS", "");
        placeholder(buf, inner, "no accounts", t.dim);
        return;
    };
    let rows: Vec<_> = m
        .fills_of(acct)
        .filter(|f| f.time_ms <= app.cursor_ms)
        .collect();
    let total = m.fills_of(acct).count();
    let inner = title_bar(
        t,
        buf,
        area,
        focused,
        "FILLS",
        &format!("{}/{}  ~ = estimated queue fill", rows.len(), total),
    );
    if inner.height == 0 {
        return;
    }
    if rows.is_empty() {
        put(
            buf,
            inner.x + 1,
            inner.y,
            inner.width.saturating_sub(1),
            "no fills yet",
            t.dim,
        );
        return;
    }
    const COLS: [Col; 8] = [
        col(8, true),
        col(4, false),
        col(9, true),
        col(8, true),
        col(6, false),
        col(8, true),
        col(6, true),
        col(11, false),
    ];
    let n = cols_that_fit(&COLS, inner.width.saturating_sub(2));
    let x = inner.x + 2;
    let cells: Vec<(String, Style)> =
        ["T+", "SIDE", "PRICE", "SIZE", "SOURCE", "PnL", "FEE", "DIR"]
            .iter()
            .map(|s| (s.to_string(), t.header))
            .collect();
    row(buf, x, inner.y, &COLS, n, &cells);

    // Best closed PnL so far, for the purple sector.
    let best = rows
        .iter()
        .map(|f| f.closed_pnl.to_f64().unwrap_or(0.0))
        .fold(f64::MIN, f64::max);
    let room = inner.height.saturating_sub(1) as usize;
    let scroll = app.fills_scroll.min(rows.len().saturating_sub(1));
    for (i, f) in rows.iter().rev().skip(scroll).take(room).enumerate() {
        let y = inner.y + 1 + i as u16;
        let (sz_dp, px_dp) = decimals(state, &f.coin);
        let pnl = f.closed_pnl.to_f64().unwrap_or(0.0);
        let opening = f.dir.starts_with("Open");
        let cells = [
            (offset(f.time_ms.saturating_sub(m.start_ms)), t.dim),
            (
                if f.buy { "BUY" } else { "SELL" }.to_string(),
                if f.buy { t.bid } else { t.ask },
            ),
            (dec(f.px, px_dp), t.bright),
            (dec(f.sz, sz_dp), t.text),
            (
                f.liquidity.label().to_string(),
                if f.liquidity.estimated() {
                    t.prompt
                } else if f.liquidity == crate::model::Liquidity::Liquidation {
                    t.alarm
                } else {
                    t.text
                },
            ),
            if opening && f.closed_pnl.is_zero() {
                ("—".to_string(), t.faint)
            } else {
                (signed_dec(f.closed_pnl, 2), t.sector(pnl, Some(best)))
            },
            (dec(f.fee, 2), t.dim),
            (f.dir.clone(), t.dim),
        ];
        row(buf, x, y, &COLS, n, &cells);
        if i == 0 && scroll == 0 {
            put(buf, inner.x, y, 1, "▸", t.accent);
            tint(
                buf,
                Rect {
                    x: inner.x,
                    y,
                    width: inner.width,
                    height: 1,
                },
                t.raised,
            );
        }
    }
}

/// The mirrored book of the selected coin at the cursor, with depth bars.
pub fn book(app: &App, buf: &mut Buffer, area: Rect, focused: bool) {
    let t = &app.theme;
    let state = app.cached_state();
    let coin = app.coin().unwrap_or("");
    let book = state.and_then(|s| s.book(coin));
    let detail = book
        .as_ref()
        .and_then(|b| b.mark_px.or(b.mid))
        .map_or(String::new(), |px| {
            let (_, dp) = decimals(state, coin);
            format!("mark {}", dec(px, dp))
        });
    let inner = title_bar(t, buf, area, focused, &format!("BOOK  {coin}"), &detail);
    let Some(book) = book.filter(|b| !b.bids.is_empty() || !b.asks.is_empty()) else {
        placeholder(buf, inner, "no book at this moment", t.dim);
        return;
    };
    if inner.height < 3 || inner.width < 20 {
        return;
    }
    let (sz_dp, px_dp) = decimals(state, coin);
    let per_side = ((inner.height - 1) / 2) as usize;
    let asks: Vec<_> = book.asks.iter().take(per_side).collect();
    let bids: Vec<_> = book.bids.iter().take(per_side).collect();
    let max = asks
        .iter()
        .chain(bids.iter())
        .map(|l| l.sz)
        .max()
        .unwrap_or(Decimal::ONE)
        .max(Decimal::new(1, 9));
    let own: Vec<Decimal> = app
        .account()
        .and_then(|a| state.and_then(|s| s.account(a)))
        .map(|a| {
            a.open_orders
                .iter()
                .filter(|o| o.coin == coin && o.trigger.is_none())
                .map(|o| o.limit_px)
                .collect()
        })
        .unwrap_or_default();
    let px_w = 10u16;
    let sz_w = 9u16;
    let bar_x = inner.x + 2 + px_w + 1 + sz_w + 1;
    let bar_w = inner.right().saturating_sub(bar_x + 1);
    let level_row = |buf: &mut Buffer, y: u16, l: &sb_core::Level, style: Style| {
        if own.contains(&l.px) {
            put(buf, inner.x, y, 1, "●", t.accent);
        }
        put_right(buf, inner.x + 2, y, px_w, &dec(l.px, px_dp), style);
        put_right(
            buf,
            inner.x + 2 + px_w + 1,
            y,
            sz_w,
            &dec(l.sz, sz_dp),
            t.text,
        );
        let frac = (l.sz / max).to_f64().unwrap_or(0.0).clamp(0.0, 1.0);
        put(buf, bar_x, y, bar_w, &bar(frac, bar_w as usize), style);
    };
    // Asks above the spread, best nearest it; bids below.
    let mid_y = inner.y + per_side as u16;
    for (i, l) in asks.iter().enumerate() {
        level_row(buf, mid_y - 1 - i as u16, l, t.ask);
    }
    for (i, l) in bids.iter().enumerate() {
        level_row(buf, mid_y + 1 + i as u16, l, t.bid);
    }
    let spread = match (book.asks.first(), book.bids.first()) {
        (Some(a), Some(b)) => {
            let s = a.px - b.px;
            let bp = book
                .mid
                .filter(|m| !m.is_zero())
                .map_or(Decimal::ZERO, |m| s / m * Decimal::from(10_000));
            format!(" spread {} · {} bp ", dec(s, px_dp), dec(bp, 2))
        }
        _ => " one-sided ".to_string(),
    };
    for x in inner.x..inner.right() {
        put(buf, x, mid_y, 1, "┈", t.rule);
    }
    let mid = book
        .mid
        .map_or(" — ".to_string(), |m| format!(" {} ", dec(m, px_dp + 1)));
    put_right(buf, inner.x + 1, mid_y, px_w + 2, &mid, t.bright);
    put(
        buf,
        inner.x + 2 + px_w + 1,
        mid_y,
        inner.width.saturating_sub(px_w + 3),
        &spread,
        t.dim,
    );
}

/// A horizontal bar of `frac` of `width` cells, in eighths.
fn bar(frac: f64, width: usize) -> String {
    const PARTS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let eighths = (frac * width as f64 * 8.0).round() as usize;
    let mut s = "█".repeat(eighths / 8);
    s.push_str(PARTS[eighths % 8]);
    if s.is_empty() && frac > 0.0 {
        s.push('▏');
    }
    s
}

fn kind_style(app: &App, kind: AnnotationKind) -> (&'static str, &'static str, Style) {
    let t = &app.theme;
    match kind {
        AnnotationKind::Observation => ("·", "OBSERVATION", t.observation),
        AnnotationKind::Prompt => ("›", "PROMPT", t.prompt),
        AnnotationKind::Response => ("‹", "RESPONSE", t.response),
        AnnotationKind::Decision => ("◆", "DECISION", t.bright),
        AnnotationKind::Note => ("•", "NOTE", t.dim),
    }
}

/// An annotation's `data` on one line: an object as `key value` pairs in key order, anything
/// else as compact JSON with object keys sorted (so the text does not depend on how the JSON
/// library keeps keys).
fn data_line(v: &serde_json::Value) -> String {
    use serde_json::Value;
    fn sorted(v: &Value) -> String {
        match v {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let inner: Vec<String> = keys
                    .into_iter()
                    .map(|k| format!("{}:{}", Value::String(k.clone()), sorted(&map[k])))
                    .collect();
                format!("{{{}}}", inner.join(","))
            }
            Value::Array(items) => {
                format!(
                    "[{}]",
                    items.iter().map(sorted).collect::<Vec<_>>().join(",")
                )
            }
            other => other.to_string(),
        }
    }
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            keys.into_iter()
                .map(|k| match &map[k] {
                    Value::String(s) => format!("{k} {s}"),
                    other => format!("{k} {}", sorted(other)),
                })
                .collect::<Vec<_>>()
                .join(" · ")
        }
        other => sorted(other),
    }
}

/// The agent's notes at or before the cursor, newest first.
pub fn agent(app: &App, buf: &mut Buffer, area: Rect, focused: bool) {
    let t = &app.theme;
    let m = &app.model;
    let notes: Vec<_> = match app.account() {
        Some(a) => m.annotations_of(a).collect(),
        None => m.session.annotations().iter().collect(),
    };
    let total = notes.len();
    let shown: Vec<_> = notes
        .into_iter()
        .filter(|n| n.time_ms <= app.cursor_ms)
        .collect();
    let inner = title_bar(
        t,
        buf,
        area,
        focused,
        "AGENT",
        &format!("{}/{}", shown.len(), total),
    );
    if inner.height == 0 || inner.width < 10 {
        return;
    }
    if shown.is_empty() {
        let text = if total == 0 {
            "no annotations (bots POST /shadowbook/annotate)"
        } else {
            "no annotations yet at this moment"
        };
        placeholder(buf, inner, text, t.dim);
        return;
    }
    let text_w = inner.width.saturating_sub(3) as usize;
    let scroll = app.notes_scroll.min(shown.len().saturating_sub(1));
    let mut y = inner.y;
    for (i, n) in shown.iter().rev().skip(scroll).enumerate() {
        if y >= inner.bottom() {
            break;
        }
        let (glyph, label, style) = kind_style(app, n.kind);
        let newest = i == 0 && scroll == 0;
        let gutter = if newest { t.accent } else { t.rule };
        // Header: glyph, kind, time, decision id; linked orders on the right.
        let mut x = inner.x;
        put(buf, x, y, 1, "▌", gutter);
        x += 1;
        let head = format!("{glyph} {label}");
        put(
            buf,
            x,
            y,
            inner.right() - x,
            &head,
            style.add_modifier(Modifier::BOLD),
        );
        x += width(&head) as u16 + 1;
        let when = format!("T+{}", offset(n.time_ms.saturating_sub(m.start_ms)));
        put(buf, x, y, inner.right().saturating_sub(x), &when, t.dim);
        x += width(&when) as u16 + 1;
        if let Some(d) = &n.decision_id {
            put(buf, x, y, inner.right().saturating_sub(x), d, t.faint);
        }
        if !n.linked_oids.is_empty() {
            let link = format!(
                "→ oid {}",
                n.linked_oids
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let lw = width(&link) as u16;
            if inner.width > lw + 30 {
                put(buf, inner.right() - lw, y, lw, &link, t.dim);
            }
        }
        y += 1;
        let body_style = match n.kind {
            AnnotationKind::Decision => t.text,
            AnnotationKind::Prompt => t.dim,
            _ => t.text,
        };
        let mut lines: Vec<(String, Style)> = wrap(&n.text, text_w)
            .into_iter()
            .map(|l| (l, body_style))
            .collect();
        if !n.data.is_null() && n.data != serde_json::json!({}) {
            lines.extend(
                wrap(&data_line(&n.data), text_w)
                    .into_iter()
                    .map(|l| (l, t.faint)),
            );
        }
        for (text, style) in lines {
            if y >= inner.bottom() {
                break;
            }
            put(buf, inner.x, y, 1, "▌", gutter);
            put(
                buf,
                inner.x + 2,
                y,
                text_w as u16,
                &truncate(&text, text_w),
                style,
            );
            y += 1;
        }
        y += 1;
    }
}
