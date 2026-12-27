//! Named/hex colors and simulated CCT (port of `src/ble/colors.ts`).

use crate::storage::LightModel;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

use crate::error::{Error, Result};
use crate::util::js_round;

/// Hue (0..360) and saturation (0..=100) for an HSI command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hsi {
    pub hue: u32,
    pub saturation: u32,
}

const COLORS: [(&str, &str); 15] = [
    ("red", "ff0000"),
    ("green", "008000"),
    ("lime", "00ff00"),
    ("blue", "0000ff"),
    ("white", "ffffff"),
    ("yellow", "ffff00"),
    ("cyan", "00ffff"),
    ("aqua", "00ffff"),
    ("magenta", "ff00ff"),
    ("fuchsia", "ff00ff"),
    ("orange", "ffa500"),
    ("purple", "800080"),
    ("pink", "ffc0cb"),
    ("violet", "ee82ee"),
    ("teal", "008080"),
];

fn rgb_bytes_to_hsi(r_byte: u8, g_byte: u8, b_byte: u8) -> Result<Hsi> {
    let r = f64::from(r_byte) / 255.0;
    let g = f64::from(g_byte) / 255.0;
    let b = f64::from(b_byte) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    if max == 0.0 {
        return Err(Error::invalid(
            "Black has no hue; use intensity 0 or off instead",
        ));
    }
    let delta = max - min;
    let mut hue = 0.0;
    if delta != 0.0 {
        hue = if max == r {
            ((g - b) / delta) % 6.0
        } else if max == g {
            (b - r) / delta + 2.0
        } else {
            (r - g) / delta + 4.0
        };
        hue *= 60.0;
    }
    Ok(Hsi {
        hue: (js_round((hue + 360.0) % 360.0) % 360.0) as u32,
        saturation: js_round(delta / max * 100.0) as u32,
    })
}

/// Converts a color name, `#RGB` or `#RRGGBB` (the `#` is optional) to HSI.
pub fn color_to_hsi(value: &str) -> Result<Hsi> {
    let lower = value.to_lowercase();
    let mut hex = COLORS
        .iter()
        .find(|(name, _)| *name == lower)
        .map(|(_, hex)| (*hex).to_owned())
        .unwrap_or_else(|| value.strip_prefix('#').unwrap_or(value).to_owned());
    let is_hex =
        |text: &str, len: usize| text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit());
    if is_hex(&hex, 3) {
        hex = hex.chars().flat_map(|c| [c, c]).collect();
    }
    if !is_hex(&hex, 6) {
        return Err(Error::Invalid(format!("Unsupported color: {value}")));
    }
    let channel =
        |offset: usize| u8::from_str_radix(&hex[offset..offset + 2], 16).expect("validated hex");
    rgb_bytes_to_hsi(channel(0), channel(2), channel(4))
}

pub const SIMULATED_CCT_MIN: f64 = 1000.0;
pub const SIMULATED_CCT_MAX: f64 = 20000.0;

struct Anchor {
    kelvin: f64,
    hue: f64,
    saturation: f64,
}

const fn anchor(kelvin: f64, hue: f64, saturation: f64) -> Anchor {
    Anchor {
        kelvin,
        hue,
        saturation,
    }
}

const LOW_CCT_ANCHORS: [Anchor; 7] = [
    anchor(1000.0, 32.0, 90.0),
    anchor(1200.0, 31.0, 84.0),
    anchor(1500.0, 30.0, 72.0),
    anchor(2000.0, 31.0, 58.0),
    anchor(2200.0, 32.0, 47.0),
    anchor(2400.0, 33.0, 36.0),
    anchor(2500.0, 33.0, 36.0),
];

/// The Ray 120c renders the same HSI command much less saturated than the
/// 150c, so it has its own table, camera-matched to the 150c's appearance at
/// each simulated temperature with both lights in one frame.
const RAY_LOW_CCT_ANCHORS: [Anchor; 6] = [
    anchor(1000.0, 16.0, 99.0),
    anchor(1200.0, 17.0, 98.0),
    anchor(1500.0, 20.0, 97.0),
    anchor(2000.0, 24.0, 93.0),
    anchor(2200.0, 28.0, 89.0),
    anchor(2500.0, 30.0, 86.0),
];

fn low_anchors(model: Option<LightModel>) -> &'static [Anchor] {
    match model {
        Some(LightModel::AmaranRay120c) => &RAY_LOW_CCT_ANCHORS,
        _ => &LOW_CCT_ANCHORS,
    }
}

const HIGH_CCT_ANCHORS: [Anchor; 5] = [
    anchor(7500.0, 200.0, 20.0),
    anchor(9000.0, 210.0, 20.0),
    anchor(12000.0, 220.0, 20.0),
    anchor(16000.0, 220.0, 22.0),
    anchor(20000.0, 220.0, 24.0),
];

fn interpolate_anchors(kelvin: f64, anchors: &[Anchor]) -> Hsi {
    let upper = anchors.iter().position(|anchor| anchor.kelvin >= kelvin);
    let Some(upper) = upper.filter(|&upper| upper > 0) else {
        return Hsi {
            hue: anchors[0].hue as u32,
            saturation: anchors[0].saturation as u32,
        };
    };
    let left = &anchors[upper - 1];
    let right = &anchors[upper];
    let fraction = (kelvin - left.kelvin) / (right.kelvin - left.kelvin);
    Hsi {
        hue: js_round(left.hue + (right.hue - left.hue) * fraction) as u32,
        saturation: js_round(left.saturation + (right.saturation - left.saturation) * fraction)
            as u32,
    }
}

/// Approximates a color temperature outside the native CCT range with HSI,
/// for kelvin in [`SIMULATED_CCT_MIN`]..=[`SIMULATED_CCT_MAX`].
pub fn kelvin_to_hsi(kelvin: f64) -> Result<Hsi> {
    kelvin_to_hsi_for(kelvin, None)
}

/// [`kelvin_to_hsi`] with a fixture-specific calibration (`None` is the 150c's).
pub fn kelvin_to_hsi_for(kelvin: f64, model: Option<LightModel>) -> Result<Hsi> {
    if !kelvin.is_finite() || !(SIMULATED_CCT_MIN..=SIMULATED_CCT_MAX).contains(&kelvin) {
        return Err(Error::invalid(
            "Simulated CCT must be a finite number between 1000 and 20000",
        ));
    }
    if kelvin <= 2500.0 {
        // Camera-matched to native 2500K, with an amber floor that avoids red-only output.
        return Ok(interpolate_anchors(kelvin, low_anchors(model)));
    }
    if kelvin >= 7500.0 {
        return Ok(interpolate_anchors(kelvin, &HIGH_CCT_ANCHORS));
    }
    let temperature = kelvin / 100.0;
    let red = if temperature <= 66.0 {
        255.0
    } else {
        329.698727446 * (temperature - 60.0).powf(-0.1332047592)
    };
    let green = if temperature <= 66.0 {
        99.4708025861 * temperature.ln() - 161.1195681661
    } else {
        288.1221695283 * (temperature - 60.0).powf(-0.0755148492)
    };
    let blue = if temperature >= 66.0 {
        255.0
    } else if temperature <= 19.0 {
        0.0
    } else {
        138.5177312231 * (temperature - 10.0).ln() - 305.0447927307
    };
    let r_byte = js_round(red).clamp(0.0, 255.0) as u8;
    let g_byte = js_round(green).clamp(0.0, 255.0) as u8;
    let b_byte = js_round(blue).clamp(0.0, 255.0) as u8;
    rgb_bytes_to_hsi(r_byte, g_byte, b_byte)
}

struct ReverseKelvinTable {
    anchors: HashMap<u32, Vec<u32>>,
    grid: HashMap<u32, Vec<u32>>,
}

fn hsi_key(hue: u32, saturation: u32) -> u32 {
    hue * 101 + saturation
}

fn build_reverse_table(model: Option<LightModel>) -> ReverseKelvinTable {
    let mut anchors: HashMap<u32, Vec<u32>> = HashMap::new();
    for candidate in low_anchors(model).iter().chain(HIGH_CCT_ANCHORS.iter()) {
        let key = hsi_key(candidate.hue as u32, candidate.saturation as u32);
        anchors
            .entry(key)
            .or_default()
            .push(candidate.kelvin as u32);
    }
    let mut grid: HashMap<u32, Vec<u32>> = HashMap::new();
    for kelvin in (SIMULATED_CCT_MIN as u32..=SIMULATED_CCT_MAX as u32).step_by(100) {
        let target =
            kelvin_to_hsi_for(f64::from(kelvin), model).expect("kelvin within simulated range");
        let key = hsi_key(target.hue, target.saturation);
        grid.entry(key).or_default().push(kelvin);
    }
    ReverseKelvinTable { anchors, grid }
}

fn lookup_reverse_table(
    table: &ReverseKelvinTable,
    key: u32,
    native_min: f64,
    native_max: f64,
) -> Option<u32> {
    let outside = |kelvin: u32| {
        let k = f64::from(kelvin);
        k < native_min || k > native_max
    };
    if let Some(matches) = table.anchors.get(&key)
        && let Some(&kelvin) = matches.iter().find(|&&k| outside(k))
    {
        return Some(kelvin);
    }
    if let Some(matches) = table.grid.get(&key)
        && let Some(&kelvin) = matches.iter().find(|&&k| outside(k))
    {
        return Some(kelvin);
    }
    None
}

fn default_reverse_table() -> &'static ReverseKelvinTable {
    static TABLE: OnceLock<ReverseKelvinTable> = OnceLock::new();
    TABLE.get_or_init(|| build_reverse_table(None))
}

fn ray_reverse_table() -> &'static ReverseKelvinTable {
    static TABLE: OnceLock<ReverseKelvinTable> = OnceLock::new();
    TABLE.get_or_init(|| build_reverse_table(Some(LightModel::AmaranRay120c)))
}

/// Recovers the simulated kelvin that produced `hue`/`saturation` on a
/// fixture with the given native range, if one matches exactly.
pub fn infer_simulated_kelvin(
    hue: Option<u32>,
    saturation: Option<u32>,
    native_min: f64,
    native_max: f64,
) -> Option<u32> {
    infer_simulated_kelvin_for(hue, saturation, native_min, native_max, None)
}

/// [`infer_simulated_kelvin`] with a fixture-specific calibration.
pub fn infer_simulated_kelvin_for(
    hue: Option<u32>,
    saturation: Option<u32>,
    native_min: f64,
    native_max: f64,
    model: Option<LightModel>,
) -> Option<u32> {
    let (hue, saturation) = (hue?, saturation?);
    if hue >= 360 || saturation > 100 {
        return None;
    }
    let key = hsi_key(hue, saturation);
    let is_ray = model.is_some() && !std::ptr::eq(low_anchors(model), low_anchors(None));
    if is_ray
        && let Some(kelvin) = lookup_reverse_table(ray_reverse_table(), key, native_min, native_max)
    {
        return Some(kelvin);
    }
    lookup_reverse_table(default_reverse_table(), key, native_min, native_max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brute_infer(
        hue: u32,
        sat: u32,
        native_min: f64,
        native_max: f64,
        model: Option<LightModel>,
        grid_default: &[(u32, Hsi)],
        grid_ray: &[(u32, Hsi)],
    ) -> Option<u32> {
        let outside = |kelvin: f64| kelvin < native_min || kelvin > native_max;
        if let Some(anchor) = low_anchors(model)
            .iter()
            .chain(HIGH_CCT_ANCHORS.iter())
            .find(|c| {
                outside(c.kelvin) && c.hue == f64::from(hue) && c.saturation == f64::from(sat)
            })
        {
            return Some(anchor.kelvin as u32);
        }
        let is_ray = model.is_some() && !std::ptr::eq(low_anchors(model), low_anchors(None));
        let grid = if is_ray { grid_ray } else { grid_default };
        let mut best: Option<(u32, u32)> = None;
        for &(kelvin, target) in grid {
            if !outside(f64::from(kelvin)) {
                continue;
            }
            let distance = target.hue.abs_diff(hue) + target.saturation.abs_diff(sat);
            if best.is_none_or(|(_, b)| distance < b) {
                best = Some((kelvin, distance));
            }
        }
        if let Some((kelvin, 0)) = best {
            return Some(kelvin);
        }
        if is_ray {
            return brute_infer(
                hue,
                sat,
                native_min,
                native_max,
                None,
                grid_default,
                grid_ray,
            );
        }
        None
    }

    #[test]
    fn kelvin_to_hsi_and_infer_exhaustive_grid_parity() {
        // Verify direct RGB->HSI matches hex roundtrip across 2501..7499K.
        for k in 2501..=7499 {
            let kelvin = f64::from(k);
            let temperature = kelvin / 100.0;
            let red = if temperature <= 66.0 {
                255.0
            } else {
                329.698727446 * (temperature - 60.0).powf(-0.1332047592)
            };
            let green = if temperature <= 66.0 {
                99.4708025861 * temperature.ln() - 161.1195681661
            } else {
                288.1221695283 * (temperature - 60.0).powf(-0.0755148492)
            };
            let blue = if temperature >= 66.0 {
                255.0
            } else if temperature <= 19.0 {
                0.0
            } else {
                138.5177312231 * (temperature - 10.0).ln() - 305.0447927307
            };
            let hex: String = [red, green, blue]
                .iter()
                .map(|v| format!("{:02x}", js_round(*v).clamp(0.0, 255.0) as u8))
                .collect();
            assert_eq!(kelvin_to_hsi(kelvin).unwrap(), color_to_hsi(&hex).unwrap());
        }

        // Verify exhaustive 360 x 101 hue/sat grid parity for 150c and ray-120c.
        let grid_default: Vec<(u32, Hsi)> = (1000..=20000)
            .step_by(100)
            .map(|k| (k, kelvin_to_hsi_for(f64::from(k), None).unwrap()))
            .collect();
        let grid_ray: Vec<(u32, Hsi)> = (1000..=20000)
            .step_by(100)
            .map(|k| {
                (
                    k,
                    kelvin_to_hsi_for(f64::from(k), Some(LightModel::AmaranRay120c)).unwrap(),
                )
            })
            .collect();
        for hue in 0..360u32 {
            for sat in 0..=100u32 {
                assert_eq!(
                    infer_simulated_kelvin_for(
                        Some(hue),
                        Some(sat),
                        2500.0,
                        7500.0,
                        Some(LightModel::Amaran150c),
                    ),
                    brute_infer(
                        hue,
                        sat,
                        2500.0,
                        7500.0,
                        Some(LightModel::Amaran150c),
                        &grid_default,
                        &grid_ray,
                    ),
                    "150c mismatch at hue={hue}, sat={sat}"
                );
                assert_eq!(
                    infer_simulated_kelvin_for(
                        Some(hue),
                        Some(sat),
                        2300.0,
                        10000.0,
                        Some(LightModel::AmaranRay120c),
                    ),
                    brute_infer(
                        hue,
                        sat,
                        2300.0,
                        10000.0,
                        Some(LightModel::AmaranRay120c),
                        &grid_default,
                        &grid_ray,
                    ),
                    "ray-120c mismatch at hue={hue}, sat={sat}"
                );
            }
        }
        assert_eq!(
            infer_simulated_kelvin(Some(360), Some(50), 2500.0, 7500.0),
            None
        );
        assert_eq!(
            infer_simulated_kelvin(Some(32), Some(101), 2500.0, 7500.0),
            None
        );
    }
}
