//! Constants (port of `constants.ts`, minus terminal colours which live in `text_schedule`).

use crate::types::CurveType;
use std::sync::LazyLock;
use std::time::Duration;

/// CCT calculation defaults (`CCT_DEFAULTS`).
pub mod cct_defaults {
    /// 1700K is the CCT of campfires or candles.
    pub const CCT_MIN_K: f64 = 1700.0;
    /// 5500K is the CCT of non-overcast noon sunlight.
    pub const CCT_MAX_K: f64 = 5500.0;
    pub const INTENSITY_MIN_PCT: f64 = 5.0;
    pub const INTENSITY_MAX_PCT: f64 = 100.0;
    /// Approximate clear sky zenith lux.
    pub const MAX_LUX: f64 = 110_000.0;
}

pub const DEFAULT_CURVE: CurveType = CurveType::CieDaylight;

/// Validation ranges (`VALIDATION_RANGES`).
pub mod validation {
    pub const LATITUDE: (f64, f64) = (-90.0, 90.0);
    pub const LONGITUDE: (f64, f64) = (-180.0, 180.0);
    pub const CCT: (f64, f64) = (1000.0, 20000.0);
    pub const INTENSITY: (f64, f64) = (0.0, 100.0);
}

/// Special sun times shown in schedules, with their two-letter markers (`SPECIAL_TIME_CONFIG`, without colours).
pub const SPECIAL_TIMES: [(&str, &str); 13] = [
    ("nightEnd", "NE"),
    ("nauticalDawn", "DN"),
    ("dawn", "DA"),
    ("sunrise", "SR"),
    ("sunriseEnd", "SE"),
    ("goldenHourEnd", "GE"),
    ("solarNoon", "SN"),
    ("goldenHour", "GH"),
    ("sunsetStart", "SB"),
    ("sunset", "SS"),
    ("nauticalDusk", "ND"),
    ("dusk", "DU"),
    ("night", "NI"),
];

pub static ERROR_INVALID_CURVE: LazyLock<String> = LazyLock::new(|| {
    format!(
        "Invalid curve type. Use one of: {}",
        crate::types::valid_curves_list()
    )
});
pub const ERROR_LOCATION_UNAVAILABLE: &str =
    "Could not determine location. Use --lat and --lon to specify manually.";
pub const ERROR_NIGHT_TIMES_UNAVAILABLE: &str = "Could not calculate night times for this location";

/// `CURVE_HELP_TEXT`.
pub fn curve_help_text() -> String {
    format!("Curve type ({})", crate::types::valid_curves_list())
}

/// Upper bound for each request to an external service (weather, public IP). Without it a service that accepts the
/// connection but never answers would hang the per-minute circadian run.
pub const EXTERNAL_FETCH_TIMEOUT: Duration = Duration::from_millis(10_000);
