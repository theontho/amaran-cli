//! Per-light adjustments applied when sending the circadian target to each light (pure parts of
//! `commands/daylightSimulation/autoCct.ts` and `ble/circadianScheduler.ts`).

use crate::js;
use crate::settings::DaylightSettings;

/// The light backend a target is sent through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightBackend {
    Ble,
    /// Desktop/WebSocket or anything that is not the direct BLE backend.
    Other,
}

/// `automaticCctForDevice`: the CCT to send to one fixture.
///
/// Non-BLE backends always clamp to the fixture's native range. BLE fixtures can render CCT outside their native range
/// (via colour mixing), so the target is only clamped when `extendCctBelowNative` / `extendCctAboveNative` is
/// explicitly `false`.
pub fn automatic_cct_for_device(
    target: f64,
    backend: LightBackend,
    minimum: Option<f64>,
    maximum: Option<f64>,
    settings: &DaylightSettings,
) -> f64 {
    if backend != LightBackend::Ble {
        return js::min(
            maximum.unwrap_or(target),
            js::max(minimum.unwrap_or(target), target),
        );
    }
    if let Some(min) = minimum {
        if target < min && settings.extend_cct_below_native == Some(false) {
            return min;
        }
    }
    if let Some(max) = maximum {
        if target > max && settings.extend_cct_above_native == Some(false) {
            return max;
        }
    }
    target
}

/// Brightness percent for one light: the circadian percent capped by `circadianMaxByLight[key]` (default 100).
pub fn brightness_for_light(percent: f64, light_key: &str, settings: &DaylightSettings) -> f64 {
    let cap = settings
        .circadian_max_by_light
        .as_ref()
        .and_then(|m| m.get(light_key))
        .copied()
        .unwrap_or(100.0);
    js::min(percent, cap)
}

/// Target for one light.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LightTarget {
    pub kelvin: f64,
    /// Percent (0-100, one decimal).
    pub brightness: f64,
}

impl LightTarget {
    /// Intensity in tenths of a percent as sent by `auto-cct` (`devicePercent * 10`).
    pub fn intensity(&self) -> f64 {
        self.brightness * 10.0
    }
}

/// Combine [`automatic_cct_for_device`] and [`brightness_for_light`] the way the BLE daemon's circadian scheduler does.
pub fn light_target(
    cct: f64,
    percent: f64,
    light_key: &str,
    backend: LightBackend,
    cct_min: Option<f64>,
    cct_max: Option<f64>,
    settings: &DaylightSettings,
) -> LightTarget {
    LightTarget {
        kelvin: automatic_cct_for_device(cct, backend, cct_min, cct_max, settings),
        brightness: brightness_for_light(percent, light_key, settings),
    }
}
