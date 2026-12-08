//! Named/hex colors and simulated CCT (port of `src/ble/colors.ts`).

use crate::storage::LightModel;
use serde::{Deserialize, Serialize};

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
    let channel = |offset: usize| {
        f64::from(u8::from_str_radix(&hex[offset..offset + 2], 16).expect("validated hex")) / 255.0
    };
    let (r, g, b) = (channel(0), channel(2), channel(4));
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
    let hex: String = [red, green, blue]
        .iter()
        .map(|value| format!("{:02x}", js_round(*value).clamp(0.0, 255.0) as u8))
        .collect();
    color_to_hsi(&hex)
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
    let outside = |kelvin: f64| kelvin < native_min || kelvin > native_max;
    if let Some(anchor) = low_anchors(model)
        .iter()
        .chain(HIGH_CCT_ANCHORS.iter())
        .find(|candidate| {
            outside(candidate.kelvin)
                && candidate.hue == f64::from(hue)
                && candidate.saturation == f64::from(saturation)
        })
    {
        return Some(anchor.kelvin as u32);
    }
    let mut best: Option<(u32, u32)> = None;
    for kelvin in (SIMULATED_CCT_MIN as u32..=SIMULATED_CCT_MAX as u32).step_by(100) {
        if !outside(f64::from(kelvin)) {
            continue;
        }
        let target =
            kelvin_to_hsi_for(f64::from(kelvin), model).expect("kelvin within simulated range");
        let distance = target.hue.abs_diff(hue) + target.saturation.abs_diff(saturation);
        if best.is_none_or(|(_, best)| distance < best) {
            best = Some((kelvin, distance));
        }
    }
    if let Some((kelvin, 0)) = best {
        return Some(kelvin);
    }
    // Scenes saved before a model got its own table hold the default table's HSI.
    if model.is_some() && !std::ptr::eq(low_anchors(model), low_anchors(None)) {
        return infer_simulated_kelvin_for(
            Some(hue),
            Some(saturation),
            native_min,
            native_max,
            None,
        );
    }
    None
}
