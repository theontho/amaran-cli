//! Text and CSV rendering of a schedule (port of `textSchedule.ts`).
//!
//! Times are formatted like Node's `toLocaleTimeString`/`toLocaleDateString` in the `en-US` locale, in the given
//! time zone. Colours use the same ANSI codes chalk emits.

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
    fn code(self) -> u8 {
        match self {
            Color::Blue => 34,
            Color::Cyan => 36,
            Color::Yellow => 33,
            Color::Green => 32,
            Color::Magenta => 35,
            Color::White => 37,
        }
    }
}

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

struct Painter {
    enabled: bool,
}

impl Painter {
    /// chalk: wrap in open/close codes, closing and reopening around each line break.
    fn paint(&self, color: Color, text: &str) -> String {
        if !self.enabled || text.is_empty() {
            return text.to_string();
        }
        let open = format!("\u{1b}[{}m", color.code());
        let close = "\u{1b}[39m";
        let body = text.replace('\n', &format!("{close}\n{open}"));
        format!("{open}{body}{close}")
    }
}

/// `toLocaleTimeString('en-US', { hour: '2-digit', minute: '2-digit' })`, e.g. `"02:36 PM"`.
pub fn format_local_time(time: Timestamp, tz: &TimeZone) -> String {
    let z = time.to_zoned(tz.clone());
    let hour = z.hour();
    let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    format!(
        "{h12:02}:{:02} {}",
        z.minute(),
        if hour < 12 { "AM" } else { "PM" }
    )
}

/// `toLocaleDateString('en-US', { weekday: 'long', year: 'numeric', month: 'long', day: 'numeric' })`,
/// e.g. `"Saturday, June 21, 2025"`.
pub fn format_local_date(time: Timestamp, tz: &TimeZone) -> String {
    let z = time.to_zoned(tz.clone());
    z.strftime("%A, %B %-d, %Y").to_string()
}

/// `formatTitle`: `"nightEnd"` -> `"Night End"`.
pub fn format_title(key: &str) -> String {
    let mut out = String::new();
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
        _ => out.clone(),
    };
    js::trim(&titled).to_string()
}

fn special_styling(time: Timestamp, schedule: &Schedule) -> (Color, &'static str) {
    for (key, marker) in SPECIAL_TIMES {
        if let Some(t) = schedule.times.ms(key) {
            if (time.as_millisecond() - t).abs() < 30_000 {
                return (special_color(key), marker);
            }
        }
    }
    (Color::White, "")
}

fn value_str(cct: f64, intensity: f64) -> String {
    format!(
        "{}K/{}%",
        js::number_to_string(cct),
        js::to_fixed(intensity / 10.0, 0)
    )
}

/// `textSchedule`: a CSV document or a human-readable table, lines joined with `\n`.
pub fn text_schedule(schedule: &Schedule, options: &TextScheduleOptions, tz: &TimeZone) -> String {
    let p = Painter {
        enabled: options.color && !options.csv,
    };
    let mut lines: Vec<String> = Vec::new();

    if options.csv {
        let mut header = vec!["DateTime".to_string(), "Location".into(), "Event".into()];
        for c in &schedule.curves {
            header.push(format!("{}_CCT", c.key()));
            header.push(format!("{}_Intensity", c.key()));
            header.push(format!("{}_Lux", c.key()));
        }
        lines.push(header.join(","));
        for point in &schedule.points {
            let mut row = vec![
                point.time.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                format!(
                    "\"{},{}\"",
                    js::number_to_string(schedule.lat),
                    js::number_to_string(schedule.lon)
                ),
                point.event_name.map(format_title).unwrap_or_default(),
            ];
            for curve in &schedule.curves {
                match point.values.get(curve) {
                    Some(v) => {
                        row.push(js::number_to_string(v.cct));
                        row.push(js::to_fixed(v.intensity / 10.0, 1));
                        row.push(v.light_output.map(js::number_to_string).unwrap_or_default());
                    }
                    None => row.extend([String::new(), String::new(), String::new()]),
                }
            }
            lines.push(row.join(","));
        }
        return lines.join("\n");
    }

    let rule = "═".repeat(59);
    lines.push(p.paint(Color::Blue, &format!("\n{rule}")));
    lines.push(p.paint(Color::Blue, "               Auto-CCT Schedule Preview"));
    lines.push(p.paint(Color::Blue, &format!("{rule}\n")));
    lines.push(p.paint(
        Color::Cyan,
        &format!(
            "Location: {}°, {}° ({})",
            format_coordinate(schedule.lat, options.privacy_off),
            format_coordinate(schedule.lon, options.privacy_off),
            format_source(&schedule.source, options.privacy_off)
        ),
    ));
    lines.push(p.paint(
        Color::Cyan,
        &format!("Date: {}", format_local_date(schedule.date, tz)),
    ));
    let interval = options.interval.as_deref();
    lines.push(p.paint(
        Color::Cyan,
        &format!(
            "Interval: Every {} minute{}",
            interval.unwrap_or("30"),
            if interval != Some("1") { "s" } else { "" }
        ),
    ));
    let curve_line = if schedule.curves.len() > 1 {
        "Curve: Multiple curves selected\n".to_string()
    } else {
        format!(
            "Curve: {}\n",
            schedule
                .curves
                .first()
                .map(|c| c.key().to_lowercase())
                .unwrap_or_default()
        )
    };
    lines.push(p.paint(Color::Cyan, &curve_line));

    let mut all_special: Vec<(&str, &str, Color, Timestamp)> = SPECIAL_TIMES
        .iter()
        .filter_map(|(key, marker)| {
            schedule
                .times
                .get(key)
                .map(|t| (*key, *marker, special_color(key), t))
        })
        .collect();
    if let Some(t) = schedule.times.nadir {
        all_special.push(("nadir", "NA", Color::Blue, t));
    }
    let half = all_special.len().div_ceil(2);
    for i in 0..half {
        let mut line = String::new();
        if let Some((key, marker, color, t)) = all_special.get(i) {
            let label = js::pad_end(&format!("{marker} {}", format_title(key)), 20);
            line += &p.paint(*color, &format!("{label}: {}", format_local_time(*t, tz)));
        }
        if let Some((key, marker, color, t)) = all_special.get(i + half) {
            let label = js::pad_end(&format!("{marker} {}", format_title(key)), 20);
            line += &format!(
                "   {}",
                p.paint(*color, &format!("{label}: {}", format_local_time(*t, tz)))
            );
        }
        lines.push(line);
    }
    lines.push(p.paint(Color::Blue, "\n"));

    if schedule.curves.len() > 1 {
        let mut widths = vec![13usize];
        widths.extend(schedule.curves.iter().map(|_| 12usize));
        let total: usize = widths.iter().sum();
        let mut header = js::pad_end("Time", widths[0]);
        for (i, c) in schedule.curves.iter().enumerate() {
            header += &js::pad_end(c.short_name(), widths[i + 1]);
        }
        lines.push(p.paint(Color::Blue, &"─".repeat(total)));
        lines.push(p.paint(Color::Blue, &header));
        lines.push(p.paint(Color::Blue, &"─".repeat(total)));
        for point in &schedule.points {
            let time_str = format_local_time(point.time, tz);
            let (color, marker) = special_styling(point.time, schedule);
            let marker = if marker.is_empty() { "  " } else { marker };
            let mut row = p.paint(color, &format!("{time_str} {marker}  "));
            for (i, curve) in schedule.curves.iter().enumerate() {
                let v = point
                    .values
                    .get(curve)
                    .map(|v| value_str(v.cct, v.intensity))
                    .unwrap_or_default();
                row += &p.paint(color, &js::pad_end(&v, widths[i + 1]));
            }
            lines.push(row);
        }
        lines.push(p.paint(Color::Blue, &format!("{}\n", "─".repeat(total))));
    } else {
        let width = 31;
        lines.push(p.paint(Color::Blue, &"─".repeat(width)));
        lines.push(p.paint(Color::Blue, "Time           CCT/Intensity"));
        lines.push(p.paint(Color::Blue, &"─".repeat(width)));
        for point in &schedule.points {
            let v = schedule
                .curves
                .first()
                .and_then(|c| point.values.get(c))
                .map(|v| js::pad_end(&value_str(v.cct, v.intensity), 18))
                .unwrap_or_default();
            let time_str = format_local_time(point.time, tz);
            let (color, marker) = special_styling(point.time, schedule);
            let marker = if marker.is_empty() { "  " } else { marker };
            lines.push(p.paint(color, &format!("{time_str} {marker}    {v}")));
        }
        lines.push(p.paint(Color::Blue, &format!("{}\n", "─".repeat(width))));
    }

    lines.join("\n")
}
