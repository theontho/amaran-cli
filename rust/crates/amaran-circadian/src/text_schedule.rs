//! Text and CSV rendering of a schedule (port of `textSchedule.ts`).
//!
//! Times are formatted like Node's `toLocaleTimeString`/`toLocaleDateString` in the `en-US` locale, in the given
//! time zone. Colours use the same ANSI codes chalk emits.

use std::fmt::Write as _;

use crate::constants::SPECIAL_TIMES;
use crate::js;
use crate::privacy::{format_coordinate, format_source};
use crate::schedule::Schedule;
use jiff::Timestamp;
use jiff::tz::TimeZone;

/// Options for [`text_schedule`] (`TextScheduleOptions`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TextScheduleOptions {
    pub csv: bool,
    pub privacy_off: bool,
    /// Shown in the header (`Every <interval> minutes`); defaults to `"30"`.
    pub interval: Option<String>,
    /// Emit ANSI colours (chalk's behaviour on a colour terminal). `false` equals the TypeScript `stripAnsi: true`.
    pub color: bool,
}

#[derive(Clone, Copy)]
enum Color {
    Blue,
    Cyan,
    Yellow,
    Green,
    Magenta,
    White,
}

impl Color {
    const fn open(self) -> &'static str {
        match self {
            Color::Blue => "\u{1b}[34m",
            Color::Cyan => "\u{1b}[36m",
            Color::Yellow => "\u{1b}[33m",
            Color::Green => "\u{1b}[32m",
            Color::Magenta => "\u{1b}[35m",
            Color::White => "\u{1b}[37m",
        }
    }
}

const CLOSE: &str = "\u{1b}[39m";
const RULE_59: &str = "═══════════════════════════════════════════════════════════";

/// Colour for each special time, same order as [`SPECIAL_TIMES`].
fn special_color(key: &str) -> Color {
    match key {
        "nightEnd" | "night" | "nadir" => Color::Blue,
        "nauticalDawn" | "dawn" => Color::Cyan,
        "sunrise" | "sunriseEnd" | "goldenHourEnd" | "goldenHour" => Color::Yellow,
        "solarNoon" => Color::Green,
        _ => Color::Magenta,
    }
}

#[inline]
fn push_two_digits(buf: &mut String, n: u32) {
    buf.push((b'0' + (n / 10) as u8) as char);
    buf.push((b'0' + (n % 10) as u8) as char);
}

#[inline]
fn push_three_digits(buf: &mut String, n: u32) {
    buf.push((b'0' + (n / 100) as u8) as char);
    buf.push((b'0' + ((n / 10) % 10) as u8) as char);
    buf.push((b'0' + (n % 10) as u8) as char);
}

#[inline]
fn push_four_digits(buf: &mut String, n: u32) {
    buf.push((b'0' + (n / 1000) as u8) as char);
    buf.push((b'0' + ((n / 100) % 10) as u8) as char);
    buf.push((b'0' + ((n / 10) % 10) as u8) as char);
    buf.push((b'0' + (n % 10) as u8) as char);
}

#[inline]
fn push_u64(buf: &mut String, mut n: u64) {
    if n == 0 {
        buf.push('0');
        return;
    }
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    while n > 0 {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    // SAFETY: digits[i..] contains only ASCII '0'..'9'.
    buf.push_str(unsafe { std::str::from_utf8_unchecked(&digits[i..]) });
}

/// Writes `js::number_to_string(x)` directly into `buf` without intermediate allocations.
#[inline]
fn push_js_number(buf: &mut String, x: f64) {
    if x == 0.0 {
        buf.push('0');
        return;
    }
    let abs = x.abs();
    if x.fract() == 0.0 && abs < 1e15 {
        if x < 0.0 {
            buf.push('-');
        }
        push_u64(buf, abs as u64);
        return;
    }
    if (1e-6..1e21).contains(&abs) {
        let _ = write!(buf, "{x}");
        return;
    }
    buf.push_str(&js::number_to_string(x));
}

/// Writes `js::to_fixed(x, 0)` directly into `buf`.
/// Every half-integer `n + 0.5` with `|n| < 2^52` is exact in IEEE-754 f64, so
/// `abs - trunc >= 0.5` matches exact decimal rounding away from zero bit-for-bit.
#[inline]
fn push_to_fixed_0(buf: &mut String, x: f64) {
    if x.is_finite() && x.abs() < 1e15 {
        let abs = x.abs();
        let trunc = abs.trunc();
        let rounded = if abs - trunc >= 0.5 {
            trunc + 1.0
        } else {
            trunc
        } as u64;
        if x < 0.0 {
            buf.push('-');
        }
        push_u64(buf, rounded);
    } else {
        buf.push_str(&js::to_fixed(x, 0));
    }
}

/// Writes `js::to_fixed(x, 1)` directly into `buf`, falling back to `js::to_fixed`
/// whenever `|x| * 10` is near a half-integer tie so binary rounding never diverges.
#[inline]
fn push_to_fixed_1(buf: &mut String, x: f64) {
    if x.is_finite() && x.abs() < 1e14 {
        let scaled = x.abs() * 10.0;
        let frac = scaled.fract();
        if !(0.499_999..=0.500_001).contains(&frac) {
            let rounded = if frac > 0.5 {
                scaled.trunc() + 1.0
            } else {
                scaled.trunc()
            } as u64;
            if x < 0.0 {
                buf.push('-');
            }
            push_u64(buf, rounded / 10);
            buf.push('.');
            buf.push((b'0' + (rounded % 10) as u8) as char);
            return;
        }
    }
    buf.push_str(&js::to_fixed(x, 1));
}

/// Writes `YYYY-MM-DDTHH:MM:SS.mmmZ` directly into `buf`.
#[inline]
fn push_iso_utc(buf: &mut String, time: Timestamp) {
    let secs = time.as_second();
    if secs >= 0 {
        let days = secs / 86_400;
        let rem = (secs % 86_400) as u32;
        // Howard Hinnant's civil-from-days algorithm (exact for all proleptic Gregorian dates).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe as i64 + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let y = if m <= 2 { y + 1 } else { y };
        if (0..=9999).contains(&y) {
            let hh = rem / 3600;
            let mm = (rem % 3600) / 60;
            let ss = rem % 60;
            let ms = time.subsec_millisecond() as u32;
            push_four_digits(buf, y as u32);
            buf.push('-');
            push_two_digits(buf, m);
            buf.push('-');
            push_two_digits(buf, d);
            buf.push('T');
            push_two_digits(buf, hh);
            buf.push(':');
            push_two_digits(buf, mm);
            buf.push(':');
            push_two_digits(buf, ss);
            buf.push('.');
            push_three_digits(buf, ms);
            buf.push('Z');
            return;
        }
    }
    let _ = write!(buf, "{}", time.strftime("%Y-%m-%dT%H:%M:%S%.3fZ"));
}

#[inline]
fn push_local_time_hm(buf: &mut String, hour: i8, minute: i8) {
    let h = hour as u32;
    let h12 = if h.is_multiple_of(12) { 12 } else { h % 12 };
    push_two_digits(buf, h12);
    buf.push(':');
    push_two_digits(buf, minute as u32);
    buf.push_str(if h < 12 { " AM" } else { " PM" });
}

#[inline]
fn push_local_time(
    buf: &mut String,
    time: Timestamp,
    tz: &TimeZone,
    fast_offset_secs: Option<i64>,
) {
    if let Some(offset_secs) = fast_offset_secs {
        let sec_of_day = (time.as_second() + offset_secs).rem_euclid(86_400);
        let hour = (sec_of_day / 3600) as i8;
        let minute = ((sec_of_day % 3600) / 60) as i8;
        push_local_time_hm(buf, hour, minute);
    } else {
        let z = time.to_zoned(tz.clone());
        push_local_time_hm(buf, z.hour(), z.minute());
    }
}

/// Writes `Painter::paint(color, text)` directly into `buf`, closing and reopening
/// ANSI codes around any embedded `\n` exactly like chalk.
#[inline]
fn push_painted_str(buf: &mut String, enabled: bool, color: Color, text: &str) {
    if !enabled || text.is_empty() {
        buf.push_str(text);
        return;
    }
    let open = color.open();
    for (idx, segment) in text.split('\n').enumerate() {
        if idx > 0 {
            buf.push('\n');
        }
        buf.push_str(open);
        buf.push_str(segment);
        buf.push_str(CLOSE);
    }
}

#[inline]
fn push_spaces(buf: &mut String, count: usize) {
    const SPACES: &str = "                                ";
    let mut rem = count;
    while rem > 0 {
        let n = rem.min(SPACES.len());
        buf.push_str(&SPACES[..n]);
        rem -= n;
    }
}

#[inline]
fn push_dashes(buf: &mut String, count: usize) {
    for _ in 0..count {
        buf.push('─');
    }
}

/// Writes `format_title(key)` directly into `buf` without allocating.
#[inline]
fn push_title(buf: &mut String, key: &str) {
    let trimmed = js::trim(key);
    if trimmed.is_empty() {
        return;
    }
    let mut first = true;
    for c in trimmed.chars() {
        if first {
            first = false;
            if c.is_ascii_lowercase() {
                buf.push(c.to_ascii_uppercase());
            } else {
                buf.push(c);
            }
        } else {
            if c.is_ascii_uppercase() {
                buf.push(' ');
            }
            buf.push(c);
        }
    }
}

/// `toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit' })`, e.g. `"02:36 PM"`.
pub fn format_local_time(time: Timestamp, tz: &TimeZone) -> String {
    let mut out = String::with_capacity(8);
    push_local_time(&mut out, time, tz, None);
    out
}

/// `toLocaleDateString('en-US', { weekday: 'long', year: 'numeric', month: 'long', day: 'numeric' })`,
/// e.g. `"Saturday, June 21, 2025"`.
pub fn format_local_date(time: Timestamp, tz: &TimeZone) -> String {
    let z = time.to_zoned(tz.clone());
    z.strftime("%A, %B %-d, %Y").to_string()
}

/// `formatTitle`: `"nightEnd"` -> `"Night End"`.
pub fn format_title(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_uppercase() {
            out.push(' ');
        }
        out.push(c);
    }
    let mut chars = out.chars();
    let titled = match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {
            first.to_ascii_uppercase().to_string() + chars.as_str()
        }
        _ => out,
    };
    js::trim(&titled).to_string()
}

#[inline]
fn special_styling_fast(
    time_ms: i64,
    specials: &[(i64, Color, &'static str)],
) -> (Color, &'static str) {
    for &(t, color, marker) in specials {
        if (time_ms - t).abs() < 30_000 {
            return (color, marker);
        }
    }
    (Color::White, "")
}

/// Writes `"{cct}K/{intensity_pct}%"` into `buf` and returns its UTF-16 length (all ASCII).
#[inline]
fn push_value_str(buf: &mut String, cct: f64, intensity: f64) -> usize {
    let start = buf.len();
    push_js_number(buf, cct);
    buf.push_str("K/");
    push_to_fixed_0(buf, intensity / 10.0);
    buf.push('%');
    buf.len() - start
}

/// Returns `Some(offset_seconds)` when `tz` has a strictly constant UTC offset
/// across `[first, last]` (no DST transitions in range).
fn constant_offset_secs(tz: &TimeZone, first: Timestamp, last: Timestamp) -> Option<i64> {
    let off_start = tz.to_offset(first);
    let off_end = tz.to_offset(last);
    if off_start != off_end {
        return None;
    }
    let has_transition = tz
        .following(first)
        .next()
        .is_some_and(|tr| tr.timestamp() <= last);
    if has_transition {
        None
    } else {
        Some(i64::from(off_start.seconds()))
    }
}

/// `textSchedule`: a CSV document or a human-readable table, lines joined with `\n`.
pub fn text_schedule(schedule: &Schedule, options: &TextScheduleOptions, tz: &TimeZone) -> String {
    if options.csv {
        let curve_count = schedule.curves.len();
        let mut out = String::with_capacity(schedule.points.len() * (52 + curve_count * 18) + 128);
        out.push_str("DateTime,Location,Event");
        for c in &schedule.curves {
            let k = c.key();
            out.push(',');
            out.push_str(k);
            out.push_str("_CCT,");
            out.push_str(k);
            out.push_str("_Intensity,");
            out.push_str(k);
            out.push_str("_Lux");
        }
        let mut location = String::with_capacity(32);
        location.push('"');
        push_js_number(&mut location, schedule.lat);
        location.push(',');
        push_js_number(&mut location, schedule.lon);
        location.push('"');

        for point in &schedule.points {
            out.push('\n');
            push_iso_utc(&mut out, point.time);
            out.push(',');
            out.push_str(&location);
            out.push(',');
            if let Some(event) = point.event_name {
                push_title(&mut out, event);
            }
            for curve in &schedule.curves {
                match point.values.get(curve) {
                    Some(v) => {
                        out.push(',');
                        push_js_number(&mut out, v.cct);
                        out.push(',');
                        push_to_fixed_1(&mut out, v.intensity / 10.0);
                        out.push(',');
                        if let Some(lux) = v.light_output {
                            push_js_number(&mut out, lux);
                        }
                    }
                    None => out.push_str(",,,"),
                }
            }
        }
        return out;
    }

    let color_on = options.color;
    let curve_count = schedule.curves.len();
    let per_point = if curve_count > 1 {
        28 + curve_count * if color_on { 22 } else { 12 }
    } else if color_on {
        48
    } else {
        36
    };
    let mut out = String::with_capacity(schedule.points.len() * per_point + 1024);

    // Precompute special times (same order as SPECIAL_TIMES) for O(1)-alloc row lookup.
    let mut specials: [(i64, Color, &'static str); SPECIAL_TIMES.len()] =
        [(0, Color::White, ""); SPECIAL_TIMES.len()];
    let mut specials_len = 0usize;
    for (key, marker) in SPECIAL_TIMES {
        if let Some(t) = schedule.times.ms(key) {
            specials[specials_len] = (t, special_color(key), marker);
            specials_len += 1;
        }
    }
    let specials = &specials[..specials_len];

    // Constant-offset fast path across the schedule points (exact fallback on DST days).
    let fast_offset = schedule
        .points
        .iter()
        .fold(None::<(Timestamp, Timestamp)>, |acc, p| {
            Some(match acc {
                Some((min_ts, max_ts)) => (min_ts.min(p.time), max_ts.max(p.time)),
                None => (p.time, p.time),
            })
        })
        .and_then(|(min_ts, max_ts)| constant_offset_secs(tz, min_ts, max_ts));

    // Header lines
    if color_on {
        out.push_str(Color::Blue.open());
        out.push_str(CLOSE);
        out.push('\n');
        out.push_str(Color::Blue.open());
        out.push_str(RULE_59);
        out.push_str(CLOSE);
    } else {
        out.push('\n');
        out.push_str(RULE_59);
    }
    out.push('\n');
    push_painted_str(
        &mut out,
        color_on,
        Color::Blue,
        "               Auto-CCT Schedule Preview",
    );
    out.push('\n');
    if color_on {
        out.push_str(Color::Blue.open());
        out.push_str(RULE_59);
        out.push_str(CLOSE);
        out.push('\n');
        out.push_str(Color::Blue.open());
        out.push_str(CLOSE);
    } else {
        out.push_str(RULE_59);
        out.push('\n');
    }

    // Location
    out.push('\n');
    if color_on {
        out.push_str(Color::Cyan.open());
    }
    let _ = write!(
        out,
        "Location: {}°, {}° ({})",
        format_coordinate(schedule.lat, options.privacy_off),
        format_coordinate(schedule.lon, options.privacy_off),
        format_source(&schedule.source, options.privacy_off)
    );
    if color_on {
        out.push_str(CLOSE);
    }

    // Date
    out.push('\n');
    if color_on {
        out.push_str(Color::Cyan.open());
    }
    out.push_str("Date: ");
    let _ = write!(
        out,
        "{}",
        schedule
            .date
            .to_zoned(tz.clone())
            .strftime("%A, %B %-d, %Y")
    );
    if color_on {
        out.push_str(CLOSE);
    }

    // Interval
    out.push('\n');
    let interval = options.interval.as_deref();
    if color_on {
        out.push_str(Color::Cyan.open());
    }
    out.push_str("Interval: Every ");
    out.push_str(interval.unwrap_or("30"));
    out.push_str(if interval != Some("1") {
        " minutes"
    } else {
        " minute"
    });
    if color_on {
        out.push_str(CLOSE);
    }

    // Curve (ends with '\n')
    out.push('\n');
    if color_on {
        out.push_str(Color::Cyan.open());
    }
    if curve_count > 1 {
        out.push_str("Curve: Multiple curves selected");
    } else {
        out.push_str("Curve: ");
        if let Some(c) = schedule.curves.first() {
            for ch in c.key().chars() {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    if color_on {
        out.push_str(CLOSE);
        out.push('\n');
        out.push_str(Color::Cyan.open());
        out.push_str(CLOSE);
    } else {
        out.push('\n');
    }

    // Special times two-column block
    let mut all_special: [(&str, &str, Color, Timestamp); SPECIAL_TIMES.len() + 1] =
        [("", "", Color::White, Timestamp::UNIX_EPOCH); SPECIAL_TIMES.len() + 1];
    let mut all_len = 0usize;
    for (key, marker) in SPECIAL_TIMES {
        if let Some(t) = schedule.times.get(key) {
            all_special[all_len] = (key, marker, special_color(key), t);
            all_len += 1;
        }
    }
    if let Some(t) = schedule.times.nadir {
        all_special[all_len] = ("nadir", "NA", Color::Blue, t);
        all_len += 1;
    }
    let all_special = &all_special[..all_len];
    let half = all_special.len().div_ceil(2);
    for i in 0..half {
        out.push('\n');
        if let Some(&(key, marker, color, t)) = all_special.get(i) {
            if color_on {
                out.push_str(color.open());
            }
            let label_start = out.len();
            out.push_str(marker);
            out.push(' ');
            push_title(&mut out, key);
            let utf16_len: usize = out[label_start..].chars().map(char::len_utf16).sum();
            if utf16_len < 20 {
                push_spaces(&mut out, 20 - utf16_len);
            }
            out.push_str(": ");
            push_local_time(&mut out, t, tz, None);
            if color_on {
                out.push_str(CLOSE);
            }
        }
        if let Some(&(key, marker, color, t)) = all_special.get(i + half) {
            out.push_str("   ");
            if color_on {
                out.push_str(color.open());
            }
            let label_start = out.len();
            out.push_str(marker);
            out.push(' ');
            push_title(&mut out, key);
            let utf16_len: usize = out[label_start..].chars().map(char::len_utf16).sum();
            if utf16_len < 20 {
                push_spaces(&mut out, 20 - utf16_len);
            }
            out.push_str(": ");
            push_local_time(&mut out, t, tz, None);
            if color_on {
                out.push_str(CLOSE);
            }
        }
    }

    // Blank painted line: p.paint(Color::Blue, "\n")
    out.push('\n');
    push_painted_str(&mut out, color_on, Color::Blue, "\n");

    if curve_count > 1 {
        let total = 13 + curve_count * 12;
        // Top rule
        out.push('\n');
        if color_on {
            out.push_str(Color::Blue.open());
        }
        push_dashes(&mut out, total);
        if color_on {
            out.push_str(CLOSE);
        }
        // Header row
        out.push('\n');
        if color_on {
            out.push_str(Color::Blue.open());
        }
        out.push_str("Time         ");
        for c in &schedule.curves {
            let short = c.short_name();
            out.push_str(short);
            let utf16_len: usize = short.chars().map(char::len_utf16).sum();
            if utf16_len < 12 {
                push_spaces(&mut out, 12 - utf16_len);
            }
        }
        if color_on {
            out.push_str(CLOSE);
        }
        // Mid rule
        out.push('\n');
        if color_on {
            out.push_str(Color::Blue.open());
        }
        push_dashes(&mut out, total);
        if color_on {
            out.push_str(CLOSE);
        }
        // Data rows
        for point in &schedule.points {
            out.push('\n');
            let (color, marker) = special_styling_fast(point.time.as_millisecond(), specials);
            let marker = if marker.is_empty() { "  " } else { marker };
            let open = color.open();
            if color_on {
                out.push_str(open);
            }
            push_local_time(&mut out, point.time, tz, fast_offset);
            out.push(' ');
            out.push_str(marker);
            out.push_str("  ");
            if color_on {
                out.push_str(CLOSE);
            }
            for curve in &schedule.curves {
                if color_on {
                    out.push_str(open);
                }
                let written = match point.values.get(curve) {
                    Some(v) => push_value_str(&mut out, v.cct, v.intensity),
                    None => 0,
                };
                if written < 12 {
                    push_spaces(&mut out, 12 - written);
                }
                if color_on {
                    out.push_str(CLOSE);
                }
            }
        }
        // Bottom rule + trailing '\n'
        out.push('\n');
        if color_on {
            out.push_str(Color::Blue.open());
        }
        push_dashes(&mut out, total);
        if color_on {
            out.push_str(CLOSE);
            out.push('\n');
            out.push_str(Color::Blue.open());
            out.push_str(CLOSE);
        } else {
            out.push('\n');
        }
    } else {
        const WIDTH: usize = 31;
        out.push('\n');
        if color_on {
            out.push_str(Color::Blue.open());
        }
        push_dashes(&mut out, WIDTH);
        if color_on {
            out.push_str(CLOSE);
        }
        out.push('\n');
        push_painted_str(
            &mut out,
            color_on,
            Color::Blue,
            "Time           CCT/Intensity",
        );
        out.push('\n');
        if color_on {
            out.push_str(Color::Blue.open());
        }
        push_dashes(&mut out, WIDTH);
        if color_on {
            out.push_str(CLOSE);
        }
        let single_curve = schedule.curves.first();
        for point in &schedule.points {
            out.push('\n');
            let (color, marker) = special_styling_fast(point.time.as_millisecond(), specials);
            let marker = if marker.is_empty() { "  " } else { marker };
            if color_on {
                out.push_str(color.open());
            }
            push_local_time(&mut out, point.time, tz, fast_offset);
            out.push(' ');
            out.push_str(marker);
            out.push_str("    ");
            if let Some(v) = single_curve.and_then(|c| point.values.get(c)) {
                let written = push_value_str(&mut out, v.cct, v.intensity);
                if written < 18 {
                    push_spaces(&mut out, 18 - written);
                }
            }
            if color_on {
                out.push_str(CLOSE);
            }
        }
        out.push('\n');
        if color_on {
            out.push_str(Color::Blue.open());
        }
        push_dashes(&mut out, WIDTH);
        if color_on {
            out.push_str(CLOSE);
            out.push('\n');
            out.push_str(Color::Blue.open());
            out.push_str(CLOSE);
        } else {
            out.push('\n');
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CurrentCctDeps;
    use crate::error::DaylightError;
    use crate::geoip::Location;
    use crate::schedule::{MakeScheduleOptions, make_schedule};
    use crate::settings::DaylightSettings;
    use crate::weather::WeatherData;
    use serde_json::Value;

    struct NoNet;
    impl CurrentCctDeps for NoNet {
        async fn fetch_json(&self, _: &str) -> Result<Value, DaylightError> {
            Err(DaylightError::Http("offline".into()))
        }
        fn location_from_ip(&self, _: Option<&str>) -> Result<Option<Location>, DaylightError> {
            Ok(None)
        }
        async fn weather_data(
            &self,
            _: f64,
            _: f64,
            _: Timestamp,
        ) -> Result<WeatherData, DaylightError> {
            Err(DaylightError::Http("offline".into()))
        }
    }

    #[test]
    fn fast_number_and_to_fixed_match_js_helpers_exactly() {
        let samples = [
            0.0,
            -0.0,
            0.04,
            0.05,
            0.15,
            0.25,
            0.499_999_999_999_999_94,
            0.5,
            1.05,
            2.5,
            99.95,
            100.0,
            2700.0,
            6500.0,
            -0.04,
            -1.25,
            40.7128,
            -74.006,
            1e21,
            1.5e-7,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        for x in samples {
            let mut s0 = String::new();
            push_to_fixed_0(&mut s0, x);
            assert_eq!(s0, js::to_fixed(x, 0), "to_fixed_0({x:?})");

            let mut s1 = String::new();
            push_to_fixed_1(&mut s1, x);
            assert_eq!(s1, js::to_fixed(x, 1), "to_fixed_1({x:?})");

            let mut sn = String::new();
            push_js_number(&mut sn, x);
            assert_eq!(sn, js::number_to_string(x), "number_to_string({x:?})");
        }
    }

    #[tokio::test]
    async fn text_schedule_handles_spring_forward_and_fall_back_dst_days_exactly() {
        let tz = TimeZone::get("America/New_York").unwrap();
        let settings = DaylightSettings {
            latitude: Some(40.7128),
            longitude: Some(-74.0060),
            ..DaylightSettings::default()
        };

        // Full 24h UTC spans across US spring-forward (2026-03-08) and fall-back (2026-11-01)
        // must disable the constant-offset fast path and match format_local_time on every point.
        for (date_str, start_iso, expect_fast_offset) in [
            ("2026-06-21", "2026-06-21T04:00:00Z", true),
            ("2026-03-08", "2026-03-08T05:00:00Z", false),
            ("2026-11-01", "2026-11-01T04:00:00Z", false),
        ] {
            let mut sched = make_schedule(
                &MakeScheduleOptions {
                    date: Some(date_str.into()),
                    interval_minutes: Some(30.0),
                    curves: Some("all".into()),
                    include_special_times: Some(true),
                    ..MakeScheduleOptions::default()
                },
                &settings,
                &NoNet,
                &tz,
            )
            .await
            .unwrap();

            // Verify make_schedule output matches format_local_time on every point.
            let plain_default = text_schedule(
                &sched,
                &TextScheduleOptions {
                    csv: false,
                    privacy_off: false,
                    interval: Some("30".into()),
                    color: false,
                },
                &tz,
            );
            for point in &sched.points {
                let expected = format_local_time(point.time, &tz);
                assert!(
                    plain_default.contains(&expected),
                    "missing local time {expected} on {date_str}"
                );
            }

            // Also synthesize a full 24h schedule (49 half-hour ticks starting at local midnight)
            // so the points explicitly cross the 02:00 AM DST transition.
            let start_ts: Timestamp = start_iso.parse().unwrap();
            let template = sched.points[0].clone();
            sched.points = (0..49)
                .map(|i| {
                    let mut p = template.clone();
                    p.time =
                        Timestamp::from_millisecond(start_ts.as_millisecond() + i * 30 * 60_000)
                            .unwrap();
                    p.event_name = None;
                    p
                })
                .collect();

            let offset = constant_offset_secs(
                &tz,
                sched.points.first().unwrap().time,
                sched.points.last().unwrap().time,
            );
            assert_eq!(offset.is_some(), expect_fast_offset, "date={date_str}");

            let plain = text_schedule(
                &sched,
                &TextScheduleOptions {
                    csv: false,
                    privacy_off: false,
                    interval: Some("30".into()),
                    color: false,
                },
                &tz,
            );
            for point in &sched.points {
                let expected = format_local_time(point.time, &tz);
                assert!(
                    plain.contains(&expected),
                    "missing full-day local time {expected} on {date_str}"
                );
            }
            if date_str == "2026-03-08" {
                // 02:30 AM does not exist on US spring-forward day.
                assert!(!plain.contains("\n02:30 AM "));
            }
            if date_str == "2026-11-01" {
                // 01:30 AM occurs twice on US fall-back day.
                assert_eq!(plain.matches("\n01:30 AM ").count(), 2);
            }

            // Reversed/unsorted points must still detect DST transitions via (min_ts, max_ts).
            sched.points.reverse();
            let plain_rev = text_schedule(
                &sched,
                &TextScheduleOptions {
                    csv: false,
                    privacy_off: false,
                    interval: Some("30".into()),
                    color: false,
                },
                &tz,
            );
            for point in &sched.points {
                let expected = format_local_time(point.time, &tz);
                assert!(
                    plain_rev.contains(&expected),
                    "missing reversed local time {expected} on {date_str}"
                );
            }
            if date_str == "2026-03-08" {
                assert!(!plain_rev.contains("\n02:30 AM "));
            }
            if date_str == "2026-11-01" {
                assert_eq!(plain_rev.matches("\n01:30 AM ").count(), 2);
            }
        }
    }
}
