//! Max-lux calibration maps (port of `mathUtil.ts`).

use crate::js;
use crate::types::MaxLux;

/// `parseMaxLuxMap`: parse `"CCT:LUX,CCT:LUX"` (e.g. `"2700:8000,5600:10000"`).
///
/// Mirrors the TypeScript leniency: CCT is read with `parseInt` (so `"27.9"` is 27) and lux with `parseFloat`.
/// Returns `None` for malformed input or non-positive values. The result is a [`MaxLux::Map`].
pub fn parse_max_lux_map(input: &str) -> Option<MaxLux> {
    if input.is_empty() || !input.contains(':') {
        return None;
    }
    let mut pairs = Vec::new();
    for pair in input.split(',') {
        let parts: Vec<&str> = pair.split(':').collect();
        if parts.len() != 2 {
            return None;
        }
        let cct = js::parse_int(js::trim(parts[0]));
        let lux = js::parse_float(js::trim(parts[1]));
        if cct.is_nan() || lux.is_nan() || cct <= 0.0 || lux <= 0.0 {
            return None;
        }
        pairs.push((cct, lux));
    }
    if pairs.is_empty() {
        None
    } else {
        Some(MaxLux::from_pairs(pairs))
    }
}

fn interpolate_sorted(cct: f64, points: &[(f64, f64)]) -> f64 {
    match points.len() {
        0 => return 0.0,
        1 => return points[0].1,
        _ => {}
    }
    let first = points[0];
    let last = points[points.len() - 1];
    if cct <= first.0 {
        return first.1;
    }
    if cct >= last.0 {
        return last.1;
    }
    for w in points.windows(2) {
        let (p1, p2) = (w[0], w[1]);
        if cct >= p1.0 && cct <= p2.0 {
            let t = (cct - p1.0) / (p2.0 - p1.0);
            return p1.1 + t * (p2.1 - p1.1);
        }
    }
    last.1
}

fn is_clean_sorted(points: &[(f64, f64)]) -> bool {
    let mut prev: Option<f64> = None;
    for &(c, l) in points {
        if c.is_nan() || l.is_nan() {
            return false;
        }
        if let Some(p) = prev
            && c < p
        {
            return false;
        }
        prev = Some(c);
    }
    true
}

/// `interpolateMaxLux`: linear interpolation between the two closest calibration points, clamped to the ends.
/// Returns 0 for an empty map.
pub fn interpolate_max_lux(cct: f64, points: &[(f64, f64)]) -> f64 {
    if is_clean_sorted(points) {
        return interpolate_sorted(cct, points);
    }
    let mut sorted: Vec<(f64, f64)> = points
        .iter()
        .copied()
        .filter(|(c, l)| !c.is_nan() && !l.is_nan())
        .collect();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    interpolate_sorted(cct, &sorted)
}

/// Effective capacity at a CCT: the single value, or the interpolated map value.
pub fn effective_max_lux(max_lux: &MaxLux, cct: f64) -> f64 {
    match max_lux {
        MaxLux::Single(v) => *v,
        MaxLux::Map(points) => interpolate_max_lux(cct, points),
    }
}
