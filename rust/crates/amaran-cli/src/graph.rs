//! PNG chart of a schedule (port of `daylightSimulation/graphSchedule.ts`).
//!
//! The TypeScript draws a Chart.js line chart through node-canvas. This uses `plotters` with its
//! pure-Rust bitmap backend and an embedded DejaVu Sans font, so it needs no system libraries
//! (cairo, fontconfig) on a Raspberry Pi. The output is not pixel-identical but shows the same
//! title, series, colours, axes and hourly labels. Chart.js stacks a third (lux) axis on the right
//! for `--metrics all`; plotters supports two y axes per chart, so `all` draws lux in a second
//! panel below the intensity/CCT chart.

use std::sync::Once;

use amaran_circadian::Schedule;
use jiff::tz::TimeZone;
use plotters::coord::Shift;
use plotters::prelude::*;
use plotters::style::{FontStyle, register_font};

use crate::circadian::date_string;
use amaran_circadian::js::to_fixed;
use amaran_circadian::text_schedule::format_local_time;

const FONT: &str = "sans-serif";
static FONT_BYTES: &[u8] = include_bytes!("../assets/DejaVuSans.ttf");

const COLORS: [RGBColor; 8] = [
    RGBColor(54, 162, 235),  // Blue
    RGBColor(255, 99, 132),  // Red
    RGBColor(75, 192, 192),  // Teal
    RGBColor(255, 205, 86),  // Yellow
    RGBColor(153, 102, 255), // Purple
    RGBColor(255, 159, 64),  // Orange
    RGBColor(75, 192, 75),   // Green
    RGBColor(255, 0, 255),   // Magenta
];
const TEXT: RGBColor = RGBColor(102, 102, 102);
const GRID: RGBColor = RGBColor(225, 225, 225);

/// `--metrics`: which values to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metrics {
    Cct,
    Intensity,
    Lux,
    Both,
    All,
}

impl Metrics {
    /// Unknown values draw nothing in the TypeScript (no dataset matches); here they fall back to
    /// the default, `both`.
    pub fn parse(value: &str) -> Metrics {
        match value {
            "cct" => Metrics::Cct,
            "intensity" => Metrics::Intensity,
            "lux" => Metrics::Lux,
            "all" => Metrics::All,
            _ => Metrics::Both,
        }
    }
    fn intensity(self) -> bool {
        matches!(self, Metrics::Intensity | Metrics::Both | Metrics::All)
    }
    fn cct(self) -> bool {
        matches!(self, Metrics::Cct | Metrics::Both | Metrics::All)
    }
    fn lux(self) -> bool {
        matches!(self, Metrics::Lux | Metrics::All)
    }
}

#[derive(Debug, Clone)]
pub struct GraphOptions {
    pub width: u32,
    pub height: u32,
    pub metrics: Metrics,
}

impl Default for GraphOptions {
    fn default() -> Self {
        Self {
            width: 1200,
            height: 600,
            metrics: Metrics::Both,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Intensity,
    Cct,
    Lux,
}

struct Series {
    label: String,
    color: RGBColor,
    dashed: bool,
    kind: Kind,
    data: Vec<f64>,
}

/// The datasets `graphSchedule` builds, in the same order with the same labels and colours.
fn datasets(schedule: &Schedule, metrics: Metrics) -> Vec<Series> {
    let multi = schedule.curves.len() > 1;
    let mut out = Vec::new();
    for (index, curve) in schedule.curves.iter().enumerate() {
        let pick = |offset: usize, single: RGBColor| {
            if multi {
                COLORS[(index + offset) % COLORS.len()]
            } else {
                single
            }
        };
        let values = |f: &dyn Fn(&amaran_circadian::CctResult) -> f64| -> Vec<f64> {
            schedule
                .points
                .iter()
                .map(|p| p.values.get(curve).map_or(0.0, f))
                .collect()
        };
        if metrics.intensity() {
            out.push(Series {
                label: if multi {
                    format!("{} (Int)", curve.key())
                } else {
                    "Intensity (%)".into()
                },
                color: pick(0, COLORS[0]),
                dashed: metrics.cct(),
                kind: Kind::Intensity,
                data: values(&|v| v.intensity / 10.0),
            });
        }
        if metrics.cct() {
            out.push(Series {
                label: if multi {
                    format!("{} (CCT)", curve.key())
                } else {
                    "CCT (K)".into()
                },
                color: pick(1, COLORS[1]),
                dashed: false,
                kind: Kind::Cct,
                data: values(&|v| v.cct),
            });
        }
        if metrics.lux() {
            out.push(Series {
                label: if multi {
                    format!("{} (Lux)", curve.key())
                } else {
                    "Light Output (Lux)".into()
                },
                color: pick(2, COLORS[6]),
                dashed: false,
                kind: Kind::Lux,
                data: values(&|v| v.light_output.unwrap_or(0.0)),
            });
        }
    }
    out
}

/// The chart title, checking all 10 `CurveType::ALL` variants for "All Curves".
pub fn title(schedule: &Schedule, tz: &TimeZone) -> String {
    let curve = match schedule.curves.as_slice() {
        [] => "None".into(),
        [single] => single.key().to_string(),
        curves
            if amaran_circadian::CurveType::ALL
                .iter()
                .all(|c| curves.contains(c)) =>
        {
            "All Curves".into()
        }
        _ => "Multiple Curves".into(),
    };
    format!(
        "Schedule: {} (Lat: {}, Lon: {}) - Curve: {curve}",
        date_string(schedule.date, tz),
        to_fixed(schedule.lat, 2),
        to_fixed(schedule.lon, 2)
    )
}

fn ensure_font() {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        let _ = register_font(FONT, FontStyle::Normal, FONT_BYTES);
    });
}

type Error = Box<dyn std::error::Error>;

/// Renders the schedule chart and returns PNG bytes.
pub fn render_png(
    schedule: &Schedule,
    options: &GraphOptions,
    tz: &TimeZone,
) -> Result<Vec<u8>, Error> {
    ensure_font();
    let (width, height) = (options.width, options.height);
    if width == 0 || height == 0 {
        return Err("Graph dimensions must be greater than zero".into());
    }
    let pixel_count = width
        .checked_mul(height)
        .ok_or("Graph dimensions overflow pixel buffer")?;
    let byte_len = (pixel_count as usize)
        .checked_mul(3)
        .ok_or("Graph dimensions overflow RGB buffer")?;
    let mut rgb = vec![0u8; byte_len];
    {
        let root = BitMapBackend::with_buffer(&mut rgb, (width, height)).into_drawing_area();
        root.fill(&WHITE)?;
        let series = datasets(schedule, options.metrics);
        let labels: Vec<String> = schedule
            .points
            .iter()
            .map(|p| {
                if p.time.to_zoned(tz.clone()).minute() == 0 {
                    format_local_time(p.time, tz)
                } else {
                    String::new()
                }
            })
            .collect();

        let body = root.titled(&title(schedule, tz), (FONT, 16).into_font().color(&TEXT))?;
        let body = draw_legend(&body, &series)?;
        if options.metrics == Metrics::All {
            let (top, bottom) = body.split_vertically(body.dim_in_pixel().1 * 3 / 5);
            draw_panel(&top, &series, &labels, &[Kind::Intensity, Kind::Cct])?;
            draw_panel(&bottom, &series, &labels, &[Kind::Lux])?;
        } else {
            let kinds: Vec<Kind> = [Kind::Intensity, Kind::Cct, Kind::Lux]
                .into_iter()
                .filter(|k| series.iter().any(|s| s.kind == *k))
                .collect();
            draw_panel(&body, &series, &labels, &kinds)?;
        }
        root.present()?;
    }
    encode_png(&rgb, width, height)
}

fn encode_png(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgb)?;
    }
    Ok(out)
}

/// A centred row of colour boxes and labels (Chart.js' default legend) above the plot.
fn draw_legend<'a>(
    area: &DrawingArea<BitMapBackend<'a>, Shift>,
    series: &[Series],
) -> Result<DrawingArea<BitMapBackend<'a>, Shift>, Error> {
    if series.is_empty() {
        return Ok(area.clone());
    }
    let font = (FONT, 12).into_font().color(&TEXT);
    let width = area.dim_in_pixel().0 as i32;
    let box_w = 40;
    let gap = 10;
    let items: Vec<(i32, &Series)> = series
        .iter()
        .map(|s| {
            let text_w = area.estimate_text_size(&s.label, &font)?.0 as i32;
            Ok((box_w + 6 + text_w, s))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    // Wrap into rows that fit the width.
    let mut rows: Vec<Vec<(i32, &Series)>> = Vec::new();
    let mut current: Vec<(i32, &Series)> = Vec::new();
    let mut row_w = 0;
    for (w, s) in items {
        let needed = if current.is_empty() { w } else { gap + w };
        if !current.is_empty() && row_w + needed > width - 20 {
            rows.push(std::mem::take(&mut current));
            row_w = 0;
        }
        row_w += if current.is_empty() { w } else { gap + w };
        current.push((w, s));
    }
    if !current.is_empty() {
        rows.push(current);
    }
    let row_h = 20;
    for (r, row) in rows.iter().enumerate() {
        let content_w: i32 =
            row.iter().map(|i| i.0).sum::<i32>() + gap * (row.len().saturating_sub(1) as i32);
        let mut x = ((width - content_w) / 2).max(0);
        let y = 6 + r as i32 * row_h;
        for (w, s) in row {
            let style = ShapeStyle::from(s.color).stroke_width(2);
            area.draw(&Rectangle::new([(x, y + 2), (x + box_w, y + 13)], style))?;
            area.draw(&Text::new(
                s.label.clone(),
                (x + box_w + 6, y + 1),
                font.clone(),
            ))?;
            x += w + gap;
        }
    }
    let used = 10 + rows.len() as u32 * row_h as u32;
    Ok(area.split_vertically(used).1)
}

fn y_range(kind: Kind, data: &[&Series]) -> (f64, f64) {
    let values = data.iter().flat_map(|s| s.data.iter().copied());
    let (lo, hi) = values.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
        (lo.min(v), hi.max(v))
    });
    if !lo.is_finite() || !hi.is_finite() {
        return (0.0, 1.0);
    }
    match kind {
        Kind::Intensity => (0.0, 100.0),
        Kind::Cct => {
            let lo = (lo / 500.0).floor() * 500.0;
            let hi = ((hi / 500.0).ceil() * 500.0).max(lo + 500.0);
            (lo, hi)
        }
        Kind::Lux => {
            let step = nice_step(hi / 5.0);
            (0.0, ((hi / step).ceil() * step).max(step))
        }
    }
}

fn nice_step(raw: f64) -> f64 {
    if raw <= 0.0 || !raw.is_finite() {
        return 1.0;
    }
    let magnitude = 10f64.powf(raw.log10().floor());
    let fraction = raw / magnitude;
    let nice = if fraction <= 1.0 {
        1.0
    } else if fraction <= 2.0 {
        2.0
    } else if fraction <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice * magnitude
}

fn axis_title(kind: Kind) -> &'static str {
    match kind {
        Kind::Intensity => "Intensity (%)",
        Kind::Cct => "CCT (K)",
        Kind::Lux => "Light Output (Lux)",
    }
}

fn format_tick(v: f64) -> String {
    amaran_circadian::js::number_to_string((v * 1000.0).round() / 1000.0)
}

/// One chart: `kinds[0]` on the left axis and, if present, `kinds[1]` on the right axis.
fn draw_panel(
    area: &DrawingArea<BitMapBackend<'_>, Shift>,
    series: &[Series],
    labels: &[String],
    kinds: &[Kind],
) -> Result<(), Error> {
    let Some(&primary) = kinds.first() else {
        return Ok(());
    };
    let secondary = kinds.get(1).copied();
    let of = |kind: Kind| -> Vec<&Series> { series.iter().filter(|s| s.kind == kind).collect() };
    let n = labels.len().max(2);
    let x_max = (n - 1) as f64;

    // Hourly labels, thinned so they do not overlap.
    let hours: Vec<usize> = labels
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.is_empty())
        .map(|(i, _)| i)
        .collect();
    let plot_width = area.dim_in_pixel().0.saturating_sub(140).max(1) as usize;
    let fit = (plot_width / 70).max(1);
    let stride = hours.len().div_ceil(fit).max(1);
    let keys: Vec<usize> = hours.iter().step_by(stride).copied().collect();
    let (p_lo, p_hi) = y_range(primary, &of(primary));
    let label_font = (FONT, 12).into_font().color(&TEXT);
    let desc_font = (FONT, 13).into_font().color(&TEXT);
    let mut builder = ChartBuilder::on(area);
    builder
        .margin(12)
        .x_label_area_size(36)
        .y_label_area_size(64)
        .right_y_label_area_size(if secondary.is_some() { 64 } else { 0 });
    let (s_lo, s_hi) = secondary.map_or((0.0, 1.0), |k| y_range(k, &of(k)));
    let mut chart = builder
        .build_cartesian_2d(0f64..x_max, p_lo..p_hi)?
        .set_secondary_coord(0f64..x_max, s_lo..s_hi);

    chart
        .configure_mesh()
        .disable_x_mesh()
        .x_labels(0)
        .light_line_style(TRANSPARENT)
        .bold_line_style(GRID)
        .axis_style(TEXT)
        .y_label_formatter(&|v| format_tick(*v))
        .y_label_style(label_font.clone())
        .y_desc(axis_title(primary))
        .axis_desc_style(desc_font.clone())
        .draw()?;
    if let Some(kind) = secondary {
        chart
            .configure_secondary_axes()
            .axis_style(TEXT)
            .x_labels(0)
            .y_label_formatter(&|v| format_tick(*v))
            .label_style(label_font.clone())
            .y_desc(axis_title(kind))
            .axis_desc_style(desc_font)
            .draw()?;
    }

    // Hourly grid lines and labels (the Chart.js category axis shows only full hours).
    let base = area.get_base_pixel();
    for idx in keys {
        let x = idx as f64;
        let (px, top) = chart.backend_coord(&(x, p_hi));
        let (_, bottom) = chart.backend_coord(&(x, p_lo));
        area.draw(&PathElement::new(
            vec![(px - base.0, top - base.1), (px - base.0, bottom - base.1)],
            ShapeStyle::from(GRID),
        ))?;
        area.draw(&PathElement::new(
            vec![
                (px - base.0, bottom - base.1),
                (px - base.0, bottom - base.1 + 5),
            ],
            ShapeStyle::from(TEXT),
        ))?;
        let text = &labels[idx];
        let width = area.estimate_text_size(text, &label_font)?.0 as i32;
        let area_width = area.dim_in_pixel().0 as i32;
        let left = (px - base.0 - width / 2).clamp(0, (area_width - width - 2).max(0));
        area.draw(&Text::new(
            text.clone(),
            (left, bottom - base.1 + 9),
            label_font.clone(),
        ))?;
    }

    for s in of(primary) {
        let points = s.data.iter().enumerate().map(|(i, v)| (i as f64, *v));
        let style = ShapeStyle::from(s.color).stroke_width(2);
        if s.dashed {
            chart.draw_series(DashedLineSeries::new(points, 5, 5, style))?;
        } else {
            chart.draw_series(LineSeries::new(points, style))?;
        }
    }
    if let Some(kind) = secondary {
        for s in of(kind) {
            let points = s.data.iter().enumerate().map(|(i, v)| (i as f64, *v));
            let style = ShapeStyle::from(s.color).stroke_width(2);
            chart.draw_secondary_series(LineSeries::new(points, style))?;
        }
    }
    Ok(())
}
