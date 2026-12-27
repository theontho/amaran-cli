//! Daylight simulation for amaran-cli: circadian CCT and intensity targets from sun position, schedules, weather
//! adjustments and per-light caps. A port of `src/daylightSimulation/` from the TypeScript implementation; numeric
//! results match it exactly (see `tests/golden.rs`).
//!
//! Times are [`jiff::Timestamp`]s with millisecond precision, like JavaScript `Date`. Functions that depend on the
//! local clock (forecast hour selection, text output, parsing a date without an offset) take an explicit
//! [`jiff::tz::TimeZone`].

pub mod auto_cct;
pub mod cct;
pub mod constants;
pub mod current;
pub mod curves;
pub mod error;
pub mod geoip;
pub mod http;
pub mod js;
pub mod math_util;
pub mod parse_utils;
pub mod privacy;
pub mod schedule;
pub mod settings;
pub mod sun;
pub mod text_schedule;
pub mod types;
pub mod weather;

pub use auto_cct::{
    LightBackend, LightTarget, automatic_cct_for_device, brightness_for_light, light_target,
};
pub use cct::{SolarDayCache, SolarPointContext, calculate_cct, calculate_cct_with_solar};
pub use current::{
    Bounds, CurrentCctDeps, CurrentCctOptions, CurrentCctResult, LiveDeps, WeatherMode,
    calculate_current_cct, resolve_bounds,
};
pub use error::DaylightError;
pub use geoip::{Location, geoip_cache_path, get_location_from_ip, lookup_location_cached};
pub use http::{HttpClient, HttpResponse, ReqwestClient};
pub use math_util::{effective_max_lux, interpolate_max_lux, parse_max_lux_map};
pub use parse_utils::{CloudCoverInput, parse_cloud_cover, parse_strict_number};
pub use privacy::{format_coordinate, format_location, format_source};
pub use schedule::{MakeScheduleOptions, Schedule, SchedulePoint, make_schedule, parse_js_date};
pub use settings::DaylightSettings;
pub use sun::{SunPosition, SunTimes, get_position, get_times};
pub use text_schedule::{TextScheduleOptions, text_schedule};
pub use types::{
    CctOptions, CctResult, CurveType, MaxLux, Precipitation, WeatherOptions, available_curves,
    parse_curve_type,
};
pub use weather::{
    WeatherCachePaths, WeatherContext, WeatherData, WeatherSource, get_weather_data,
};
