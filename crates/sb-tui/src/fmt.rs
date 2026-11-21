//! Number and time formatting: fixed decimals, thousands separators, lap-style offsets.

use rust_decimal::Decimal;
use unicode_width::UnicodeWidthStr;

/// Display width of `s` in cells.
pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// `s` cut to at most `max` cells, with `…` when something was cut.
pub fn truncate(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > max - 1 {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

fn group(int: &str) -> String {
    let (sign, digits) = match int.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", int),
    };
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    format!("{sign}{out}")
}

fn grouped(text: &str) -> String {
    match text.split_once('.') {
        Some((int, frac)) => format!("{}.{frac}", group(int)),
        None => group(text),
    }
}

/// `x` with `dp` decimals and thousands separators: `59,234.50`.
pub fn dec(x: Decimal, dp: u32) -> String {
    let x = x.round_dp(dp);
    let text = format!("{x:.prec$}", prec = dp as usize);
    // "-0.00" reads as a loss that did not happen.
    let text = match text.strip_prefix('-') {
        Some(rest) if rest.chars().all(|c| c == '0' || c == '.') => rest.to_string(),
        _ => text,
    };
    grouped(&text)
}

/// Like [`dec`], with an explicit `+` on positive values.
pub fn signed_dec(x: Decimal, dp: u32) -> String {
    let s = dec(x, dp);
    if x.round_dp(dp) > Decimal::ZERO {
        format!("+{s}")
    } else {
        s
    }
}

/// `x` with `dp` decimals and thousands separators.
pub fn float(x: f64, dp: usize) -> String {
    let text = format!("{x:.dp$}");
    let text = match text.strip_prefix('-') {
        Some(rest) if rest.chars().all(|c| c == '0' || c == '.') => rest.to_string(),
        _ => text,
    };
    grouped(&text)
}

/// Like [`float`], with an explicit `+` on positive values.
pub fn signed_float(x: f64, dp: usize) -> String {
    let s = float(x, dp);
    if s.starts_with('-') || s.chars().all(|c| c == '0' || c == '.' || c == ',') {
        s
    } else {
        format!("+{s}")
    }
}

/// An offset into the session like a lap time: `1:23.4`, `12:05.0`, `1:02:03`.
pub fn offset(ms: u64) -> String {
    let tenths = ms / 100;
    let (h, m, s, t) = (
        tenths / 36_000,
        tenths / 600 % 60,
        tenths / 10 % 60,
        tenths % 10,
    );
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}.{t}")
    }
}

/// A short offset for axis labels: `0:30`, `12:00`, `1:05:00`.
pub fn offset_short(ms: u64) -> String {
    let secs = ms / 1000;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// The UTC time of day of a Unix millisecond time: `09:23:41.2`.
pub fn clock(unix_ms: u64) -> String {
    let ms = unix_ms % 86_400_000;
    format!(
        "{:02}:{:02}:{:02}.{}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms / 100 % 10
    )
}

/// `0x5ab1…9e0c`.
pub fn short_addr(addr: &str) -> String {
    if addr.len() > 12 && addr.is_ascii() {
        format!("{}…{}", &addr[..6], &addr[addr.len() - 4..])
    } else {
        addr.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn numbers_group_thousands_and_keep_fixed_decimals() {
        assert_eq!(dec(d("59234.5"), 1), "59,234.5");
        assert_eq!(dec(d("1234567.891"), 2), "1,234,567.89");
        assert_eq!(dec(d("-8.8"), 2), "-8.80");
        assert_eq!(dec(d("-0.001"), 2), "0.00");
        assert_eq!(signed_dec(d("15"), 2), "+15.00");
        assert_eq!(signed_dec(d("0"), 2), "0.00");
        assert_eq!(float(-12345.678, 2), "-12,345.68");
        assert_eq!(signed_float(3.0, 1), "+3.0");
        assert_eq!(signed_float(-0.01, 1), "0.0");
    }

    #[test]
    fn times_read_like_lap_times() {
        assert_eq!(offset(83_456), "1:23.4");
        assert_eq!(offset(3_723_000), "1:02:03");
        assert_eq!(offset_short(30_000), "0:30");
        assert_eq!(clock(1_795_215_807_265), "23:03:27.2");
        assert_eq!(
            short_addr("0x00000000000000000000000000000000000000aa"),
            "0x0000…00aa"
        );
    }

    #[test]
    fn truncation_marks_the_cut() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
        assert_eq!(truncate("abc", 0), "");
    }
}
