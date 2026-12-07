//! Core data types (port of `types.ts` and the curve metadata in `constants.ts`).

use crate::error::DaylightError;
use crate::js;
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use std::fmt;

/// A daylight curve. `as_str()` gives the CLI/config value (`"cie-daylight"`), `key()` the TypeScript enum key
/// (`"CIE_DAYLIGHT"`) used in schedule output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CurveType {
    Hann,
    WiderMiddleSmall,
    WiderMiddleMedium,
    WiderMiddleLarge,
    CieDaylight,
    SunAltitude,
    PerezDaylight,
    Physics,
    Blackbody,
    Hazy,
}

impl CurveType {
    /// Canonical ordering (`ALL_CURVE_TYPES_ORDERED`).
    pub const ALL: [CurveType; 10] = [
        CurveType::Hann,
        CurveType::WiderMiddleSmall,
        CurveType::WiderMiddleMedium,
        CurveType::WiderMiddleLarge,
        CurveType::CieDaylight,
        CurveType::SunAltitude,
        CurveType::PerezDaylight,
        CurveType::Physics,
        CurveType::Blackbody,
        CurveType::Hazy,
    ];

    /// The curve value, e.g. `"cie-daylight"`.
    pub fn as_str(self) -> &'static str {
        match self {
            CurveType::Hann => "hann",
            CurveType::WiderMiddleSmall => "wider-middle-small",
            CurveType::WiderMiddleMedium => "wider-middle-medium",
            CurveType::WiderMiddleLarge => "wider-middle-large",
            CurveType::CieDaylight => "cie-daylight",
            CurveType::SunAltitude => "sun-altitude",
            CurveType::PerezDaylight => "perez-daylight",
            CurveType::Physics => "physics",
            CurveType::Blackbody => "blackbody",
            CurveType::Hazy => "hazy",
        }
    }

    /// The TypeScript enum key, e.g. `"CIE_DAYLIGHT"`.
    pub fn key(self) -> &'static str {
        match self {
            CurveType::Hann => "HANN",
            CurveType::WiderMiddleSmall => "WIDER_MIDDLE_SMALL",
            CurveType::WiderMiddleMedium => "WIDER_MIDDLE_MEDIUM",
            CurveType::WiderMiddleLarge => "WIDER_MIDDLE_LARGE",
            CurveType::CieDaylight => "CIE_DAYLIGHT",
            CurveType::SunAltitude => "SUN_ALTITUDE",
            CurveType::PerezDaylight => "PEREZ_DAYLIGHT",
            CurveType::Physics => "PHYSICS",
            CurveType::Blackbody => "BLACKBODY",
            CurveType::Hazy => "HAZY",
        }
    }

    /// Short column name used in multi-curve tables (`CURVE_METADATA[..].shortName`).
    pub fn short_name(self) -> &'static str {
        match self {
            CurveType::Hann => "HANN",
            CurveType::WiderMiddleSmall => "WM_SML",
            CurveType::WiderMiddleMedium => "WM_MED",
            CurveType::WiderMiddleLarge => "WM_LRG",
            CurveType::CieDaylight => "CIE",
            CurveType::SunAltitude => "SUN_ALT",
            CurveType::PerezDaylight => "PEREZ",
            CurveType::Physics => "PHYS",
            CurveType::Blackbody => "BLACK",
            CurveType::Hazy => "HAZY",
        }
    }

    /// Human-readable name (`CURVE_METADATA[..].fullName`).
    pub fn full_name(self) -> &'static str {
        match self {
            CurveType::Hann => "Hann Window",
            CurveType::WiderMiddleSmall => "Wider Middle (Small)",
            CurveType::WiderMiddleMedium => "Wider Middle (Medium)",
            CurveType::WiderMiddleLarge => "Wider Middle (Large)",
            CurveType::CieDaylight => "CIE Daylight",
            CurveType::SunAltitude => "Sun Altitude",
            CurveType::PerezDaylight => "Perez Daylight",
            CurveType::Physics => "Physics",
            CurveType::Blackbody => "Blackbody",
            CurveType::Hazy => "Hazy",
        }
    }

    /// Curves driven by the sun's altitude (as opposed to the time-based Hann / wider-middle curves).
    pub fn is_scientific(self) -> bool {
        matches!(
            self,
            CurveType::CieDaylight
                | CurveType::SunAltitude
                | CurveType::PerezDaylight
                | CurveType::Physics
                | CurveType::Blackbody
                | CurveType::Hazy
        )
    }
}

impl fmt::Display for CurveType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CurveType {
    type Err = DaylightError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_curve_type(s)
    }
}

/// `parseCurveType`: case-insensitive; `wider-middle` is an alias for `wider-middle-medium`.
pub fn parse_curve_type(curve: &str) -> Result<CurveType, DaylightError> {
    Ok(match curve.to_lowercase().as_str() {
        "hann" => CurveType::Hann,
        "wider-middle-small" => CurveType::WiderMiddleSmall,
        "wider-middle-medium" | "wider-middle" => CurveType::WiderMiddleMedium,
        "wider-middle-large" => CurveType::WiderMiddleLarge,
        "cie-daylight" => CurveType::CieDaylight,
        "sun-altitude" => CurveType::SunAltitude,
        "perez-daylight" => CurveType::PerezDaylight,
        "physics" => CurveType::Physics,
        "blackbody" => CurveType::Blackbody,
        "hazy" => CurveType::Hazy,
        _ => return Err(DaylightError::InvalidCurve),
    })
}

/// `getAvailableCurves`.
pub fn available_curves() -> Vec<&'static str> {
    CurveType::ALL.iter().map(|c| c.as_str()).collect()
}

/// Comma-separated list of curve values (`VALID_CURVES_LIST`).
pub fn valid_curves_list() -> String {
    available_curves().join(", ")
}

/// Result of a CCT calculation. Values are plain JavaScript-style numbers: `cct` and `intensity` (0-1000, i.e. tenths
/// of a percent) are whole numbers except where the TypeScript passes a fractional configured bound through
/// unchanged; `light_output` can be fractional after `simulation_max_lux` scaling.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CctResult {
    pub cct: f64,
    pub intensity: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_output: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_daily_output: Option<f64>,
}

/// Precipitation type. Strings the TypeScript does not recognise behave exactly like `none`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Precipitation {
    #[default]
    None,
    Rain,
    Snow,
    Drizzle,
}

impl Precipitation {
    pub fn as_str(self) -> &'static str {
        match self {
            Precipitation::None => "none",
            Precipitation::Rain => "rain",
            Precipitation::Snow => "snow",
            Precipitation::Drizzle => "drizzle",
        }
    }

    /// Lenient parse matching how the TypeScript treats an unchecked string: anything unknown acts like `none`.
    pub fn parse_lenient(s: &str) -> Precipitation {
        match s {
            "rain" => Precipitation::Rain,
            "snow" => Precipitation::Snow,
            "drizzle" => Precipitation::Drizzle,
            _ => Precipitation::None,
        }
    }
}

impl fmt::Display for Precipitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Weather modifiers (`WeatherOptions`).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeatherOptions {
    /// 0 = clear, 1 = overcast.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_cover: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub precipitation: Option<Precipitation>,
}

/// `MaxLuxCalibration`: one lux value, or a CCT -> lux calibration map.
///
/// In JSON the map is an object with numeric string keys (`{"2700": 8000}`); keys are read with JavaScript `Number()`
/// semantics, entries with non-numeric keys are kept out (like `interpolateMaxLux` ignores them).
#[derive(Debug, Clone, PartialEq)]
pub enum MaxLux {
    Single(f64),
    /// (cct, lux) pairs sorted by cct, unique cct values.
    Map(Vec<(f64, f64)>),
}

impl MaxLux {
    /// Build a map from (cct, lux) pairs; later duplicates win, like assigning JavaScript object keys.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (f64, f64)>) -> MaxLux {
        let mut out: Vec<(f64, f64)> = Vec::new();
        for (cct, lux) in pairs {
            if let Some(existing) = out.iter_mut().find(|(c, _)| *c == cct) {
                existing.1 = lux;
            } else {
                out.push((cct, lux));
            }
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        MaxLux::Map(out)
    }
}

impl Serialize for MaxLux {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            MaxLux::Single(v) => serializer.serialize_f64(*v),
            MaxLux::Map(pairs) => {
                let mut map = serializer.serialize_map(Some(pairs.len()))?;
                for (cct, lux) in pairs {
                    map.serialize_entry(&js::number_to_string(*cct), lux)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for MaxLux {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MaxLuxVisitor;
        impl<'de> Visitor<'de> for MaxLuxVisitor {
            type Value = MaxLux;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a number or an object mapping CCT to lux")
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<MaxLux, E> {
                Ok(MaxLux::Single(v))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<MaxLux, E> {
                Ok(MaxLux::Single(v as f64))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<MaxLux, E> {
                Ok(MaxLux::Single(v as f64))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<MaxLux, A::Error> {
                let mut pairs = Vec::new();
                while let Some((key, value)) = access.next_entry::<String, f64>()? {
                    let cct = js::number_from_str(&key);
                    if !cct.is_nan() && !value.is_nan() {
                        pairs.push((cct, value));
                    }
                }
                Ok(MaxLux::from_pairs(pairs))
            }
        }
        deserializer.deserialize_any(MaxLuxVisitor)
    }
}

/// Options for [`crate::calculate_cct`] (`CCTOptions`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CctOptions {
    pub cct_min_k: Option<f64>,
    pub cct_max_k: Option<f64>,
    pub intensity_min_pct: Option<f64>,
    pub intensity_max_pct: Option<f64>,
    pub weather: Option<WeatherOptions>,
    /// Light system capacity used to turn estimated lux into intensity.
    pub max_lux: Option<MaxLux>,
    /// Scale the day's simulated peak to this many lux (`-L` / `--max-lux` as a limit).
    pub simulation_max_lux: Option<f64>,
}
