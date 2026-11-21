//! The scrubber along the bottom: lanes of marks like lap markers (agent notes, fills,
//! liquidations), the density of the tape, and a time axis with the cursor.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use sb_recorder::AnnotationKind;

use super::{put, title_bar};
use crate::app::App;
use crate::fmt::{offset, offset_short, width};

const GUTTER: u16 = 7;

fn note_rank(kind: AnnotationKind) -> u8 {
    match kind {
        AnnotationKind::Decision => 4,
        AnnotationKind::Response => 3,
        AnnotationKind::Prompt => 2,
        AnnotationKind::Observation => 1,
        AnnotationKind::Note => 0,
    }
}

/// Draws the timeline into `area` (5 rows, or 4 without the title row when `compact`).
pub fn draw(app: &App, buf: &mut Buffer, area: Rect, compact: bool) {
    let t = &app.theme;
    let m = &app.model;
    let inner = if compact {
        area
    } else {
        title_bar(
            t,
            buf,
            area,
            false,
            "TIMELINE",
            "◆ decision  ‹› llm  ▲▼ fill  ✕ liquidation",
        )
    };
    if inner.height < 4 || inner.width <= GUTTER + 4 {
        return;
    }
    let lane_x = inner.x + GUTTER;
    let w = (inner.right() - lane_x - 1) as usize;
    let [agent_y, fills_y, tape_y, axis_y] = [0u16, 1, 2, 3].map(|i| inner.y + i);
    for (y, label) in [(agent_y, "AGENT"), (fills_y, "FILLS"), (tape_y, "TAPE")] {
        put(buf, inner.x + 1, y, GUTTER - 1, label, t.header);
    }
    let cursor = m.bucket(app.cursor_ms, w);
    let past = |c: usize| cursor.is_some_and(|cc| c <= cc);
    let dim_if_future = |c: usize, s: Style| if past(c) { s } else { t.faint };

    // Agent lane: the most significant note in each column.
    let mut notes: Vec<Option<AnnotationKind>> = vec![None; w];
    let annotations: Vec<_> = match app.account() {
        Some(a) => m.annotations_of(a).collect(),
        None => m.session.annotations().iter().collect(),
    };
    for n in annotations {
        let Some(c) = m.bucket(n.time_ms.max(m.start_ms), w) else {
            continue;
        };
        if notes[c].is_none_or(|k| note_rank(n.kind) > note_rank(k)) {
            notes[c] = Some(n.kind);
        }
    }
    for (c, k) in notes.iter().enumerate() {
        let (glyph, style) = match k {
            Some(AnnotationKind::Decision) => ("◆", t.bright),
            Some(AnnotationKind::Response) => ("‹", t.response),
            Some(AnnotationKind::Prompt) => ("›", t.prompt),
            Some(AnnotationKind::Observation) => ("·", t.observation),
            Some(AnnotationKind::Note) => ("•", t.dim),
            None => ("·", t.faint),
        };
        let glyph = if k.is_none() { " " } else { glyph };
        put(
            buf,
            lane_x + c as u16,
            agent_y,
            1,
            glyph,
            dim_if_future(c, style),
        );
    }

    // Fills lane: buys, sells, both, and liquidations above all.
    #[derive(Clone, Copy, Default)]
    struct Cell {
        buy: bool,
        sell: bool,
        liq: bool,
    }
    let mut cells = vec![Cell::default(); w];
    if let Some(a) = app.account() {
        for f in m.fills_of(a) {
            if let Some(c) = m.bucket(f.time_ms, w) {
                if f.buy {
                    cells[c].buy = true;
                } else {
                    cells[c].sell = true;
                }
            }
        }
        for l in m.liquidations.iter().filter(|l| l.account == a) {
            if let Some(c) = m.bucket(l.time_ms, w) {
                cells[c].liq = true;
            }
        }
    }
    for (c, cell) in cells.iter().enumerate() {
        let (glyph, style) = match (cell.liq, cell.buy, cell.sell) {
            (true, _, _) => ("✕", t.alarm),
            (_, true, true) => ("◆", t.text),
            (_, true, false) => ("▲", t.bid),
            (_, false, true) => ("▼", t.ask),
            _ => ("─", t.rule),
        };
        let style = if cell.liq {
            style
        } else {
            dim_if_future(c, style)
        };
        put(buf, lane_x + c as u16, fills_y, 1, glyph, style);
    }

    // Tape: steps per column, on a square-root scale so quiet stretches still show.
    const BLOCKS: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    let density = m.density(w);
    let max = density.iter().copied().max().unwrap_or(0).max(1);
    for (c, n) in density.iter().enumerate() {
        let level = if *n == 0 {
            0
        } else {
            ((f64::from(*n) / f64::from(max)).sqrt() * 8.0)
                .ceil()
                .clamp(1.0, 8.0) as usize
        };
        let style = if past(c) { t.dim } else { t.faint };
        put(buf, lane_x + c as u16, tape_y, 1, BLOCKS[level], style);
    }

    // Axis: nice tick labels, then the cursor and its time on top of them.
    let span = m.span_ms();
    const STEPS: [u64; 16] = [
        1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000, 300_000, 600_000, 900_000,
        1_800_000, 3_600_000, 7_200_000, 21_600_000, 43_200_000,
    ];
    let label_room = 10u64;
    let step = STEPS
        .iter()
        .copied()
        .find(|s| span.saturating_mul(label_room) <= (w as u64).saturating_mul(*s))
        .unwrap_or(86_400_000);
    let mut tick = 0u64;
    while tick <= span {
        if let Some(c) = m.bucket(m.start_ms + tick, w) {
            let label = offset_short(tick);
            put(buf, lane_x + c as u16, axis_y, 1, "╵", t.rule);
            if c + 1 + width(&label) < w {
                put(
                    buf,
                    lane_x + c as u16 + 1,
                    axis_y,
                    width(&label) as u16,
                    &label,
                    t.header,
                );
            }
        }
        tick += step;
    }
    if let Some(cc) = cursor {
        let x = lane_x + cc as u16;
        for y in [agent_y, fills_y] {
            if buf[(x, y)].symbol() == " " || buf[(x, y)].symbol() == "─" {
                put(buf, x, y, 1, "│", t.accent);
            }
        }
        let tape = buf[(x, tape_y)].symbol().to_string();
        let tape = if tape == " " { "│".to_string() } else { tape };
        put(buf, x, tape_y, 1, &tape, t.accent);
        // Clear tick labels the cursor's own label would run into.
        for cx in x.saturating_sub(5).max(lane_x)..x {
            put(buf, cx, axis_y, 1, " ", t.base);
        }
        let label = format!(" {} ", offset(app.cursor_ms.saturating_sub(m.start_ms)));
        let lw = width(&label) as u16;
        let lx = if x + 1 + lw <= inner.right() {
            x + 1
        } else {
            x.saturating_sub(lw).max(lane_x)
        };
        // A tick label that runs into the cursor's label from the left loses its tail.
        let mut cx = lx;
        while cx > lane_x && !matches!(buf[(cx - 1, axis_y)].symbol(), " " | "╵") {
            cx -= 1;
            put(buf, cx, axis_y, 1, " ", t.base);
        }
        put(buf, lx, axis_y, lw, &label, t.accent.patch(t.raised));
        // And what is left of a tick label after it.
        let mut cx = lx + lw;
        while cx < inner.right() && !matches!(buf[(cx, axis_y)].symbol(), " " | "╵") {
            put(buf, cx, axis_y, 1, " ", t.base);
            cx += 1;
        }
        put(buf, x, axis_y, 1, "▲", t.accent);
    }
}
