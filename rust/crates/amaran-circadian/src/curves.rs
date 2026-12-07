//! Daylight curves (port of `curves/mathematical.ts`, `curves/approximations.ts`, `curves/realistic.ts` and the
//! `CURVE_FUNCTIONS` table in `curves/index.ts`). Expressions keep the TypeScript evaluation order so results match
//! bit for bit.

use crate::js::{self, cos, exp, pow, sin};
use crate::types::{CurveType, WeatherOptions};

const PI: f64 = std::f64::consts::PI;

/// Plateau width of [`wider_middle_curve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlateauWidth {
    /// Narrow plateau (30% of day).
    Small,
    /// Medium plateau (60% of day).
    #[default]
    Medium,
    /// Wide plateau (80% of day).
    Large,
}

/// Hann window, `x` is progress through the day (0 to 1).
pub fn hann_curve(x: f64) -> f64 {
    0.5 * (1.0 - cos(2.0 * PI * x))
}

/// Curve with a wider plateau in the middle.
pub fn wider_middle_curve(x: f64, width: PlateauWidth) -> f64 {
    let (start, end) = match width {
        PlateauWidth::Small => (0.35, 0.65),
        PlateauWidth::Medium => (0.2, 0.8),
        PlateauWidth::Large => (0.1, 0.9),
    };
    if x < start {
        sin(((x / start) * PI) / 2.0)
    } else if x > end {
        cos((((x - end) / (1.0 - end)) * PI) / 2.0)
    } else {
        1.0
    }
}

/// CIE daylight locus approximation.
pub fn cie_daylight_curve(x: f64) -> f64 {
    pow(sin(PI * x), 0.8)
}

/// Simple sun altitude-based approximation.
pub fn sun_altitude_curve(x: f64) -> f64 {
    1.0 - cos(PI * x)
}

/// Perez daylight model approximation.
pub fn perez_daylight_curve(x: f64) -> f64 {
    let zenith_angle = PI * (0.5 - (x - 0.5).abs());
    let scattering = exp(-2.0 * js::max(0.0, cos(zenith_angle)));
    pow(sin(PI * x), 0.6) * (1.0 - 0.2 * scattering)
}

/// The time-based curve function for a curve type (`CURVE_FUNCTIONS`).
pub fn curve_function(curve: CurveType) -> fn(f64) -> f64 {
    match curve {
        CurveType::Hann => hann_curve,
        CurveType::WiderMiddleSmall => |x| wider_middle_curve(x, PlateauWidth::Small),
        CurveType::WiderMiddleMedium => |x| wider_middle_curve(x, PlateauWidth::Medium),
        CurveType::WiderMiddleLarge => |x| wider_middle_curve(x, PlateauWidth::Large),
        CurveType::CieDaylight => cie_daylight_curve,
        CurveType::SunAltitude => sun_altitude_curve,
        CurveType::PerezDaylight => perez_daylight_curve,
        CurveType::Physics => |x| pow(sin(PI * x), 1.2),
        CurveType::Blackbody => |x| pow(sin(PI * x), 1.5),
        CurveType::Hazy => |x| pow(sin(PI * x), 0.8),
    }
}

/// Output of the altitude-based models: factors in 0..=1 plus the raw (unnormalised) intensity and the day's peak.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RealisticFactors {
    pub cct_factor: f64,
    pub intensity_factor: f64,
    pub raw_intensity: f64,
    pub max_daily_intensity: f64,
}

impl RealisticFactors {
    pub fn to_array(self) -> [f64; 4] {
        [
            self.cct_factor,
            self.intensity_factor,
            self.raw_intensity,
            self.max_daily_intensity,
        ]
    }
}

fn unit(v: f64) -> f64 {
    js::max(0.0, js::min(1.0, v))
}

fn deg(rad: f64) -> f64 {
    (rad * 180.0) / PI
}

fn finish(cct_factor: f64, intensity_factor: f64, raw: f64, max_daily: f64) -> RealisticFactors {
    RealisticFactors {
        cct_factor: unit(cct_factor),
        intensity_factor: unit(intensity_factor),
        raw_intensity: raw,
        max_daily_intensity: max_daily,
    }
}

/// Realistic daylight based on sun altitude. Angles in radians.
pub fn realistic_sun_altitude(altitude: f64, max_altitude: f64) -> RealisticFactors {
    let a = deg(altitude);
    let max_a = deg(max_altitude);
    let cct_factor = if a < -6.0 {
        0.0
    } else if a < 0.0 {
        0.3 + ((a + 6.0) / 6.0) * 0.2
    } else if a < 30.0 {
        0.5 + (a / 30.0) * 0.3
    } else if a < 60.0 {
        0.8 + ((a - 30.0) / 30.0) * 0.2
    } else {
        1.0
    };
    let intensity = |d: f64| {
        if d < -6.0 {
            0.0
        } else if d < 0.0 {
            pow((d + 6.0) / 6.0, 2.0) * 0.05
        } else if d < 10.0 {
            0.05 + (d / 10.0) * 0.15
        } else if d < 30.0 {
            0.2 + ((d - 10.0) / 20.0) * 0.4
        } else {
            0.6 + ((d - 30.0) / 60.0) * 0.4
        }
    };
    let raw = intensity(a);
    let max_daily = intensity(max_a);
    let factor = js::min(
        1.0,
        if max_daily > 0.01 {
            raw / max_daily
        } else {
            0.0
        },
    );
    finish(cct_factor, factor, raw, max_daily)
}

/// CIE daylight model with atmospheric path modelling. Angles in radians.
pub fn realistic_cie_daylight(altitude: f64, max_altitude: f64) -> RealisticFactors {
    let a = deg(altitude);
    let max_a = deg(max_altitude);
    let cct_factor = if a < -6.0 {
        0.0
    } else if a < 0.0 {
        0.4 + pow((a + 6.0) / 6.0, 1.5) * 0.2
    } else if a < 15.0 {
        0.6 - sin((a * PI) / 30.0) * 0.1
    } else if a < 45.0 {
        0.5 + ((a - 15.0) / 30.0) * 0.4
    } else {
        0.9 + js::min(0.1, ((a - 45.0) / 45.0) * 0.1)
    };
    let intensity = |d: f64| {
        if d < -6.0 {
            0.0
        } else if d < 0.0 {
            pow((d + 6.0) / 6.0, 3.0) * 0.03
        } else if d < 15.0 {
            let alt_rad = js::max(0.01, (d * PI) / 180.0);
            let air_mass = 1.0 / sin(alt_rad);
            js::min(0.25, 1.0 / pow(air_mass, 0.7))
        } else if d < 40.0 {
            0.25 + ((d - 15.0) / 25.0) * 0.55
        } else if d < 70.0 {
            0.8 + ((d - 40.0) / 30.0) * 0.15
        } else {
            0.95 + ((d - 70.0) / 20.0) * 0.05
        }
    };
    let raw = intensity(a);
    let max_daily = intensity(max_a);
    let factor = if max_daily > 0.001 {
        raw / max_daily
    } else {
        0.0
    };
    finish(cct_factor, factor, raw, max_daily)
}

/// Perez daylight model with turbidity and atmospheric effects. Angles in radians.
pub fn realistic_perez_daylight(altitude: f64, max_altitude: f64) -> RealisticFactors {
    let a = deg(altitude);
    let max_a = deg(max_altitude);
    let cct_factor = if a < -6.0 {
        0.0
    } else if a < 0.0 {
        0.35 + pow((a + 6.0) / 6.0, 2.0) * 0.25
    } else if a < 25.0 {
        let golden_hour_effect = exp(-pow(a - 12.5, 2.0) / 100.0);
        0.6 - golden_hour_effect * 0.15 + (a / 25.0) * 0.3
    } else if a < 50.0 {
        0.75 + ((a - 25.0) / 25.0) * 0.2
    } else {
        js::min(1.0, 0.95 + ((a - 50.0) / 40.0) * 0.05)
    };
    let intensity = |d: f64| {
        if d < -6.0 {
            0.0
        } else if d < 5.0 {
            pow(js::max(0.0, d + 6.0) / 11.0, 4.0) * 0.15
        } else if d < 20.0 {
            let zenith_angle = js::max(0.01, ((90.0 - d) * PI) / 180.0);
            let relative_luminance = exp(-0.2 / js::max(0.01, cos(zenith_angle)));
            js::min(0.4, relative_luminance * 0.35 + 0.05)
        } else if d < 45.0 {
            0.25 + ((d - 20.0) / 25.0) * 0.65
        } else if d < 80.0 {
            0.9 + ((d - 45.0) / 35.0) * 0.1
        } else {
            1.0
        }
    };
    let raw = intensity(a);
    let max_daily = intensity(max_a);
    let factor = if max_daily > 0.001 {
        raw / max_daily
    } else {
        0.0
    };
    finish(cct_factor, factor, raw, max_daily)
}

/// Kasten-Young air mass formula, valid down to the horizon.
fn air_mass(altitude_deg: f64) -> f64 {
    let gamma = js::max(-0.5, altitude_deg);
    1.0 / (sin((gamma * PI) / 180.0) + 0.50572 * pow(gamma + 6.07995, -1.6364))
}

/// Physics-based atmospheric model (Beer-Lambert intensity, exponential CCT), shaped by cloud cover.
pub fn realistic_physics_daylight(
    altitude: f64,
    max_altitude: f64,
    weather: Option<&WeatherOptions>,
) -> RealisticFactors {
    let a = deg(altitude);
    let max_a = deg(max_altitude);
    let cloud_cover = weather.and_then(|w| w.cloud_cover).unwrap_or(0.0);
    let cloud_mix = js::min(1.0, js::max(0.0, cloud_cover));

    let cct_factor = if a < -6.0 {
        0.0
    } else {
        let clear = 1.0 - exp(-0.05 * (a + 6.0));
        let overcast = 1.0;
        clear * (1.0 - cloud_mix) + overcast * cloud_mix
    };

    let intensity = |d: f64| {
        if d < -6.0 {
            return 0.0;
        }
        let m = air_mass(d);
        let tau: f64 = 0.75;
        let direct_clear = pow(tau, m);
        let ambient_clear = if d < 0.0 {
            pow((d + 6.0) / 6.0, 2.0) * 0.05
        } else {
            0.05 + (d / 90.0) * 0.05
        };
        let alt_rad = js::max(0.0, (d * PI) / 180.0);
        let overcast_shape = (1.0 + 2.0 * sin(alt_rad)) / 3.0;
        let shape = direct_clear * (1.0 - cloud_mix) + overcast_shape * cloud_mix;
        let ambient = ambient_clear * (1.0 - cloud_mix);
        let twilight = if d < -6.0 {
            0.0
        } else if d < 0.0 {
            pow((d + 6.0) / 6.0, 2.0)
        } else {
            1.0
        };
        (shape + ambient) * twilight
    };

    let raw = intensity(a);
    let max_daily = intensity(max_a);
    let factor = if max_daily > 0.001 {
        raw / max_daily
    } else {
        0.0
    };
    finish(cct_factor, factor, raw, max_daily)
}

/// Blackbody sun model. Angles in radians.
pub fn realistic_blackbody_daylight(altitude: f64, max_altitude: f64) -> RealisticFactors {
    let a = deg(altitude);
    let max_a = deg(max_altitude);
    let cct_factor = if a < -6.0 {
        0.0
    } else {
        1.0 - exp(-0.08 * (a + 6.0))
    };
    let intensity = |d: f64| {
        if d < -6.0 {
            return 0.0;
        }
        let direct = pow(0.7, air_mass(d));
        let ambient = if d < 0.0 {
            pow((d + 6.0) / 6.0, 2.0) * 0.04
        } else {
            0.04 + (d / 90.0) * 0.04
        };
        direct + ambient
    };
    let raw = intensity(a);
    let max_daily = intensity(max_a);
    let factor = if max_daily > 0.001 {
        raw / max_daily
    } else {
        0.0
    };
    finish(cct_factor, factor, raw, max_daily)
}

/// Hazy/turbid sky model. Angles in radians.
pub fn realistic_hazy_daylight(altitude: f64, max_altitude: f64) -> RealisticFactors {
    let a = deg(altitude);
    let max_a = deg(max_altitude);
    let cct_factor = if a < -6.0 {
        0.0
    } else {
        1.0 - exp(-0.03 * (a + 6.0))
    };
    let intensity = |d: f64| {
        if d < -6.0 {
            return 0.0;
        }
        let direct = pow(0.5, air_mass(d));
        let ambient = if d < 0.0 {
            pow((d + 6.0) / 6.0, 1.5) * 0.08
        } else {
            0.08 + (d / 90.0) * 0.04
        };
        direct + ambient
    };
    let raw = intensity(a);
    let max_daily = intensity(max_a);
    let factor = if max_daily > 0.001 {
        raw / max_daily
    } else {
        0.0
    };
    finish(cct_factor, factor, raw, max_daily)
}
