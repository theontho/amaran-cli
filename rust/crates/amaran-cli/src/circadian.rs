//! Glue between the CLI and `amaran-circadian`: settings from the config file, the live network
//! dependencies (wttr.in, ipify) with the TypeScript weather cache paths, and the `en-US` date
//! formatting Node uses for `toLocaleDateString` / `toLocaleTimeString`.

use amaran_circadian::{
    DaylightSettings, LiveDeps, ReqwestClient, WeatherCachePaths, WeatherContext,
};
use anyhow::Result;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::config::{Config, config_dir, home_dir, load_config};

/// The daylight fields of a config (`loadConfig()` as seen by `calculateCurrentCCT` and `ScheduleMaker`).
pub fn settings_from_config(config: Option<&Config>) -> DaylightSettings {
    config
        .and_then(|c| serde_json::to_value(c).ok())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Loads the config and its daylight settings.
pub fn load_settings() -> Result<(Config, DaylightSettings)> {
    let config = load_config()?.unwrap_or_default();
    let settings = settings_from_config(Some(&config));
    Ok((config, settings))
}

/// Weather cache in the config directory plus the legacy `$HOME/.amaran-cli-weather.json` (read only).
pub fn weather_context() -> WeatherContext {
    let home = home_dir();
    WeatherContext::new(WeatherCachePaths::new(&config_dir(), Some(&home)))
}

/// An HTTP client for the public services (wttr.in, ipify).
pub fn http_client() -> ReqwestClient {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    ReqwestClient::new()
}

/// The real network dependencies.
pub fn live_deps() -> LiveDeps<ReqwestClient> {
    LiveDeps {
        http: http_client(),
        weather: weather_context(),
    }
}

/// The local time zone (`TZ` or the system zone), as Node uses for local dates.
pub fn local_tz() -> TimeZone {
    TimeZone::system()
}

/// `toLocaleDateString(undefined, { weekday: 'long', year: 'numeric', month: 'long', day: 'numeric' })`.
pub fn long_date(time: Timestamp, tz: &TimeZone) -> String {
    amaran_circadian::text_schedule::format_local_date(time, tz)
}

/// `toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit', second: '2-digit' })`,
/// e.g. `02:36:05 PM`.
pub fn time_2digit_seconds(time: Timestamp, tz: &TimeZone) -> String {
    let z = time.to_zoned(tz.clone());
    let (h12, suffix) = twelve_hour(z.hour());
    format!("{h12:02}:{:02}:{:02} {suffix}", z.minute(), z.second())
}

/// `toLocaleTimeString()` with no options, e.g. `2:36:05 PM`.
pub fn time_default(time: Timestamp, tz: &TimeZone) -> String {
    let z = time.to_zoned(tz.clone());
    let (h12, suffix) = twelve_hour(z.hour());
    format!("{h12}:{:02}:{:02} {suffix}", z.minute(), z.second())
}

/// `toLocaleString()` with no options, e.g. `12/7/2026, 2:36:05 PM`.
pub fn date_time_default(time: Timestamp, tz: &TimeZone) -> String {
    let z = time.to_zoned(tz.clone());
    format!(
        "{}/{}/{}, {}",
        z.month(),
        z.day(),
        z.year(),
        time_default(time, tz)
    )
}

/// `toDateString()`, e.g. `Sat Jun 21 2025`.
pub fn date_string(time: Timestamp, tz: &TimeZone) -> String {
    time.to_zoned(tz.clone())
        .strftime("%a %b %d %Y")
        .to_string()
}

fn twelve_hour(hour: i8) -> (i8, &'static str) {
    let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    (h12, if hour < 12 { "AM" } else { "PM" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_node_en_us() {
        let tz = TimeZone::get("America/New_York").unwrap();
        let t: Timestamp = "2025-06-21T16:05:09Z".parse().unwrap();
        assert_eq!(long_date(t, &tz), "Saturday, June 21, 2025");
        assert_eq!(time_2digit_seconds(t, &tz), "12:05:09 PM");
        assert_eq!(time_default(t, &tz), "12:05:09 PM");
        assert_eq!(date_time_default(t, &tz), "6/21/2025, 12:05:09 PM");
        assert_eq!(date_string(t, &tz), "Sat Jun 21 2025");
        let t: Timestamp = "2025-06-02T04:05:09Z".parse().unwrap();
        assert_eq!(time_default(t, &tz), "12:05:09 AM");
        assert_eq!(date_string(t, &tz), "Mon Jun 02 2025");
    }
}
