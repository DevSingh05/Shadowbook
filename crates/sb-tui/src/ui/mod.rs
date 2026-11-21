//! Drawing. Everything is written straight into the frame buffer from the app's state, with
//! helpers that clip to the buffer, so no size of terminal can make a draw call panic.

mod bars;
mod chart;
mod overlay;
mod panels;
mod timeline;

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use crate::app::{App, Panel};
use crate::fmt::{truncate, width};
use crate::theme::Theme;

/// Below this the scope only says it needs more room.
pub const MIN_SIZE: (u16, u16) = (40, 12);
/// Below this the side panels are hidden.
pub const FULL_SIZE: (u16, u16) = (80, 24);

/// Draws the whole screen into the frame.
pub fn draw(app: &mut App, frame: &mut Frame) {
    let area = frame.area();
    render(app, frame.buffer_mut(), area);
}

/// Draws the whole screen into `area` of `buf`.
pub fn render(app: &mut App, buf: &mut Buffer, area: Rect) {
    let area = area.intersection(buf.area);
    app.state();
    app.compact = area.width < FULL_SIZE.0 || area.height < FULL_SIZE.1;
    if app.compact {
        app.focus = Panel::Equity;
    }
    let app: &App = app;
    let theme = &app.theme;
    fill(buf, area, theme.base);
    if area.width < MIN_SIZE.0 || area.height < MIN_SIZE.1 {
        let text = format!(
            "Terminal too small: {}x{} (needs {}x{}, {}x{} for every panel)",
            area.width, area.height, MIN_SIZE.0, MIN_SIZE.1, FULL_SIZE.0, FULL_SIZE.1
        );
        placeholder(buf, area, &text, theme.yellow);
        return;
    }
    let top = Rect { height: 1, ..area };
    let status = Rect {
        y: area.bottom() - 1,
        height: 1,
        ..area
    };
    let compact = area.width < FULL_SIZE.0 || area.height < FULL_SIZE.1;
    let timeline_h = if compact { 4 } else { 5 };
    let timeline = Rect {
        y: status.y - timeline_h,
        height: timeline_h,
        ..area
    };
    let body = Rect {
        y: area.y + 1,
        height: timeline.y - area.y - 1,
        ..area
    };
    bars::top(app, buf, top);
    if compact {
        chart::equity(app, buf, body, true);
    } else {
        body_panels(app, buf, body);
    }
    timeline::draw(app, buf, timeline, compact);
    bars::status(app, buf, status, compact);
    if app.overlay.is_some() {
        overlay::draw(app, buf, body.union(timeline));
    }
}

fn body_panels(app: &App, buf: &mut Buffer, body: Rect) {
    let left_w = body.width * 3 / 5;
    let right = Rect {
        x: body.x + left_w + 1,
        width: body.width - left_w - 1,
        ..body
    };
    let left = Rect {
        width: left_w,
        ..body
    };
    let chart_h = (left.height * 11 / 20).max(6);
    let (chart_area, fills_area) = split_v(left, chart_h);
    let focus = |p| app.focus == p;
    chart::equity(app, buf, chart_area, focus(Panel::Equity));
    panels::fills(app, buf, fills_area, focus(Panel::Fills));

    // Right column: positions and orders take what they need, the book and the agent's notes
    // share the rest.
    let pos_h = 4u16.min(right.height);
    let (pos, rest) = split_v(right, pos_h);
    let (orders, rest) = split_v(rest, 5u16.min(rest.height));
    let book_h = (rest.height * 9 / 20).max(5).min(rest.height);
    let (book, agent) = split_v(rest, book_h);
    panels::positions(app, buf, pos, focus(Panel::Positions));
    panels::orders(app, buf, orders, focus(Panel::Orders));
    panels::book(app, buf, book, focus(Panel::Book));
    panels::agent(app, buf, agent, focus(Panel::Agent));
}

fn split_v(area: Rect, top: u16) -> (Rect, Rect) {
    let top = top.min(area.height);
    (
        Rect {
            height: top,
            ..area
        },
        Rect {
            y: area.y + top,
            height: area.height - top,
            ..area
        },
    )
}

/// Writes `text` at `(x, y)`, clipped to `max` cells and to the buffer.
pub(crate) fn put(buf: &mut Buffer, x: u16, y: u16, max: u16, text: &str, style: Style) {
    let a = buf.area;
    if max == 0 || y < a.y || y >= a.bottom() || x < a.x || x >= a.right() {
        return;
    }
    let max = max.min(a.right() - x);
    buf.set_stringn(x, y, text, max as usize, style);
}

/// Writes `text` right-aligned so it ends at `x + max`.
pub(crate) fn put_right(buf: &mut Buffer, x: u16, y: u16, max: u16, text: &str, style: Style) {
    let text = truncate(text, max as usize);
    let w = width(&text) as u16;
    put(buf, x + max.saturating_sub(w), y, w, &text, style);
}

/// Clears `area` to spaces in `style`.
pub(crate) fn fill(buf: &mut Buffer, area: Rect, style: Style) {
    let area = area.intersection(buf.area);
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let cell = &mut buf[(x, y)];
            cell.reset();
            cell.set_style(style);
        }
    }
}

/// Patches the style of the cells of `area` without changing their text.
pub(crate) fn tint(buf: &mut Buffer, area: Rect, style: Style) {
    let area = area.intersection(buf.area);
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            buf[(x, y)].set_style(style);
        }
    }
}

/// A panel's title row: a thin rule with the title and a detail set into it. Returns the
/// area left for content.
pub(crate) fn title_bar(
    theme: &Theme,
    buf: &mut Buffer,
    area: Rect,
    focused: bool,
    title: &str,
    right: &str,
) -> Rect {
    if area.height == 0 || area.width == 0 {
        return area;
    }
    let (title_style, rule) = if focused {
        (theme.focus, theme.focus)
    } else {
        (theme.title, theme.rule)
    };
    for x in area.x..area.right() {
        put(buf, x, area.y, 1, "─", rule);
    }
    let lead = if focused { "▌" } else { "" };
    let label = format!("{lead} {title} ");
    let used = (width(&label) as u16).min(area.width.saturating_sub(1));
    put(buf, area.x, area.y, used, &label, title_style);
    if focused {
        put(buf, area.x, area.y, 1, "▌", theme.accent);
    }
    let right_w = width(right) as u16 + 2;
    if !right.is_empty() && area.width > used + right_w + 3 {
        put(
            buf,
            area.right() - right_w - 1,
            area.y,
            right_w,
            &format!(" {right} "),
            theme.dim,
        );
    }
    Rect {
        y: area.y + 1,
        height: area.height - 1,
        ..area
    }
}

/// A message centred in `area`, wrapped if long.
pub(crate) fn placeholder(buf: &mut Buffer, area: Rect, text: &str, style: Style) {
    if area.height == 0 || area.width < 3 {
        return;
    }
    let lines = wrap(text, area.width.saturating_sub(2).max(1) as usize);
    let shown = lines.len().min(area.height as usize);
    let top = area.y + (area.height - shown as u16) / 2;
    for (i, line) in lines.iter().take(shown).enumerate() {
        let w = width(line) as u16;
        let x = area.x + area.width.saturating_sub(w) / 2;
        put(buf, x, top + i as u16, area.width, line, style);
    }
}

/// Breaks `text` into lines of at most `max` cells, at spaces where possible. Keeps line
/// breaks that are in the text.
pub(crate) fn wrap(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut lines = Vec::new();
    for para in text.lines() {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let mut word = word.to_string();
            while width(&word) > max {
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                let mut head = String::new();
                let mut rest = String::new();
                for c in word.chars() {
                    if rest.is_empty() && width(&head) + width(c.encode_utf8(&mut [0; 4])) <= max {
                        head.push(c);
                    } else {
                        rest.push(c);
                    }
                }
                lines.push(head);
                word = rest;
            }
            if !line.is_empty() && width(&line) + 1 + width(&word) > max {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(&word);
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines
}

/// A table column: width in cells, and whether its text is right-aligned.
#[derive(Clone, Copy)]
pub(crate) struct Col {
    pub width: u16,
    pub right: bool,
}

pub(crate) const fn col(width: u16, right: bool) -> Col {
    Col { width, right }
}

/// How many of `cols` fit in `room` cells with one-cell gaps (the rightmost go first).
pub(crate) fn cols_that_fit(cols: &[Col], room: u16) -> usize {
    let mut used = 0u16;
    for (i, c) in cols.iter().enumerate() {
        let need = c.width + u16::from(i > 0);
        if used + need > room {
            return i;
        }
        used += need;
    }
    cols.len()
}

/// Draws one table row of the first `n` columns.
pub(crate) fn row(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    cols: &[Col],
    n: usize,
    cells: &[(String, Style)],
) {
    let mut cx = x;
    for (c, (text, style)) in cols.iter().zip(cells).take(n) {
        if c.right {
            put_right(buf, cx, y, c.width, text, *style);
        } else {
            put(
                buf,
                cx,
                y,
                c.width,
                &truncate(text, c.width as usize),
                *style,
            );
        }
        cx += c.width + 1;
    }
}

/// A centred window with a rounded border. Returns the inner area.
pub(crate) fn popup(
    theme: &Theme,
    buf: &mut Buffer,
    within: Rect,
    w: u16,
    h: u16,
    title: &str,
) -> Rect {
    let w = w.min(within.width);
    let h = h.min(within.height);
    let area = Rect {
        x: within.x + (within.width - w) / 2,
        y: within.y + (within.height - h) / 2,
        width: w,
        height: h,
    };
    let style = theme.popup;
    fill(buf, area, style);
    if w < 4 || h < 3 {
        return area;
    }
    let border = style.patch(theme.rule);
    let (right, bottom) = (area.right() - 1, area.bottom() - 1);
    for x in area.x + 1..right {
        put(buf, x, area.y, 1, "─", border);
        put(buf, x, bottom, 1, "─", border);
    }
    for y in area.y + 1..bottom {
        put(buf, area.x, y, 1, "│", border);
        put(buf, right, y, 1, "│", border);
    }
    put(buf, area.x, area.y, 1, "╭", border);
    put(buf, right, area.y, 1, "╮", border);
    put(buf, area.x, bottom, 1, "╰", border);
    put(buf, right, bottom, 1, "╯", border);
    put(
        buf,
        area.x + 2,
        area.y,
        w.saturating_sub(4),
        &format!(" {title} "),
        style.patch(theme.focus),
    );
    Rect {
        x: area.x + 2,
        y: area.y + 1,
        width: w.saturating_sub(4),
        height: h - 2,
    }
}

/// The buffer as plain text, one line per row (for tests and the README picture).
pub fn buffer_text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in buf.area.y..buf.area.bottom() {
        let mut line = String::new();
        let mut skip = 0usize;
        for x in buf.area.x..buf.area.right() {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let s = buf[(x, y)].symbol();
            skip = width(s).saturating_sub(1);
            line.push_str(s);
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}
