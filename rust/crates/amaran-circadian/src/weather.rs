//! Weather from wttr.in with a 4-hour file cache (port of `weatherUtil.ts`).

use crate::constants::EXTERNAL_FETCH_TIMEOUT;
use crate::error::DaylightError;
use crate::http::{HttpClient, get_with_timeout};
use crate::js;
use crate::types::{Precipitation, WeatherOptions};
use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Cache entries younger than this are used instead of calling the API.
pub const CACHE_TTL_MS: i64 = 4 * 60 * 60 * 1000;
/// Cached data older than this (relative to the requested time) is replaced by the hourly forecast.
const FORECAST_AFTER_MS: i64 = 60 * 60 * 1000;

/// Writable cache location inside the config directory (`weatherCachePath()`).
pub fn weather_cache_path(config_dir: &Path) -> PathBuf {
    config_dir.join("weather-cache.json")
}

/// Read-only fallback written by older versions: `$HOME/.amaran-cli-weather.json`.
pub fn legacy_weather_cache_path(home: &Path) -> PathBuf {
    home.join(".amaran-cli-weather.json")
}

/// Where the weather cache lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeatherCachePaths {
    /// Read and written.
    pub cache: PathBuf,
    /// Read only, when `cache` does not exist.
    pub legacy: Option<PathBuf>,
}

impl WeatherCachePaths {
    /// Paths for a config directory and an optional home directory.
    pub fn new(config_dir: &Path, home: Option<&Path>) -> Self {
        Self {
            cache: weather_cache_path(config_dir),
            legacy: home.map(legacy_weather_cache_path),
        }
    }
}

/// Everything [`get_weather_data`] needs besides the HTTP client.
#[derive(Debug, Clone)]
pub struct WeatherContext {
    pub paths: WeatherCachePaths,
    /// Local time zone: the TypeScript picks the forecast hour from the local clock (`Date#getHours`).
    pub time_zone: TimeZone,
    pub timeout: Duration,
    /// Fixed "now" for tests; `None` uses the system clock.
    pub now: Option<Timestamp>,
}

impl WeatherContext {
    pub fn new(paths: WeatherCachePaths) -> Self {
        Self {
            paths,
            time_zone: TimeZone::system(),
            timeout: EXTERNAL_FETCH_TIMEOUT,
            now: None,
        }
    }

    fn now_ms(&self) -> i64 {
        self.now.unwrap_or_else(Timestamp::now).as_millisecond()
    }
}

/// Where the weather came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeatherSource {
    Api,
    Cache,
    Forecast,
}

impl WeatherSource {
    pub fn as_str(self) -> &'static str {
        match self {
            WeatherSource::Api => "api",
            WeatherSource::Cache => "cache",
            WeatherSource::Forecast => "forecast",
        }
    }
}

/// Weather for a time and place, plus how it was obtained.
#[derive(Debug, Clone, PartialEq)]
pub struct WeatherData {
    pub cloud_cover: f64,
    pub precipitation: Precipitation,
    /// The wttr.in `format=j1` document the values came from.
    pub raw: Option<Value>,
    pub source: WeatherSource,
    pub description: Option<String>,
    pub effective_time: Option<String>,
    /// Milliseconds since the epoch. `None` also stands for the TypeScript's `NaN` (unparseable forecast hour).
    pub data_timestamp: Option<i64>,
    pub temp_c: Option<String>,
}

impl WeatherData {
    pub fn options(&self) -> WeatherOptions {
        WeatherOptions {
            cloud_cover: Some(self.cloud_cover),
            precipitation: Some(self.precipitation),
        }
    }

    fn fallback() -> Self {
        WeatherData {
            cloud_cover: 0.0,
            precipitation: Precipitation::None,
            raw: None,
            source: WeatherSource::Cache,
            description: None,
            effective_time: None,
            data_timestamp: None,
            temp_c: None,
        }
    }
}

const SNOW: [i64; 13] = [
    395, 392, 371, 368, 338, 335, 332, 329, 326, 323, 230, 227, 179,
];
const RAIN: [i64; 12] = [389, 386, 359, 356, 353, 308, 305, 302, 299, 296, 293, 176];
const DRIZZLE: [i64; 7] = [284, 281, 266, 263, 185, 182, 143];

/// Map a WWO weather code to cloud cover and precipitation (`mapWeatherCode`). The code is read with `parseInt`.
pub fn map_weather_code(code: &str) -> (f64, Precipitation) {
    let c = js::parse_int(code);
    let has = |list: &[i64]| !c.is_nan() && list.iter().any(|&v| v as f64 == c);
    let precipitation = if has(&SNOW) {
        Precipitation::Snow
    } else if has(&RAIN) {
        Precipitation::Rain
    } else if has(&DRIZZLE) {
        Precipitation::Drizzle
    } else {
        Precipitation::None
    };
    let cloud_cover = if has(&[122, 143, 248, 260]) {
        1.0
    } else if has(&[119, 200, 308, 338]) {
        0.8
    } else if has(&[116]) {
        0.4
    } else if has(&[113]) || precipitation == Precipitation::None {
        0.0
    } else {
        0.9
    };
    (cloud_cover, precipitation)
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn has_weather_description(v: Option<&Value>) -> bool {
    v.and_then(Value::as_array)
        .and_then(|a| a.first())
        .is_some_and(|first| first.get("value").is_some_and(Value::is_string))
}

/// `isWttrResponse`: structural check of a wttr.in `format=j1` document.
pub fn is_wttr_response(data: &Value) -> bool {
    let Some(current) = data.get("current_condition").and_then(Value::as_array) else {
        return false;
    };
    let Some(current) = current.first() else {
        return false;
    };
    let current_ok = str_field(current, "weatherCode").is_some()
        && str_field(current, "temp_C").is_some()
        && has_weather_description(current.get("weatherDesc"));
    if !current_ok {
        return false;
    }
    let Some(days) = data.get("weather").and_then(Value::as_array) else {
        return false;
    };
    days.iter().all(|day| {
        str_field(day, "date").is_some()
            && day
                .get("hourly")
                .and_then(Value::as_array)
                .is_some_and(|hours| {
                    !hours.is_empty()
                        && hours.iter().all(|h| {
                            str_field(h, "time").is_some()
                                && str_field(h, "weatherCode").is_some()
                                && str_field(h, "tempC").is_some()
                                && has_weather_description(h.get("weatherDesc"))
                        })
                })
    })
}

fn current_condition(data: &Value) -> &Value {
    &data["current_condition"][0]
}

fn description(v: &Value) -> Option<String> {
    v["weatherDesc"][0]["value"].as_str().map(str::to_string)
}

/// `new Date("YYYY-MM-DDTHH:MM:00")` in the local zone; `None` for an invalid string (JavaScript `NaN`).
fn local_forecast_timestamp(date: &str, hhmm: &str, tz: &TimeZone) -> Option<i64> {
    let date: Date = date.parse().ok()?;
    let b = hhmm.as_bytes();
    if b.len() != 5 || b[2] != b':' || !b[..2].iter().chain(&b[3..]).all(u8::is_ascii_digit) {
        return None;
    }
    let hour: i8 = hhmm[..2].parse().ok()?;
    let minute: i8 = hhmm[3..].parse().ok()?;
    if minute > 59 || hour > 24 || (hour == 24 && minute != 0) {
        return None;
    }
    let (date, hour) = if hour == 24 {
        (date.tomorrow().ok()?, 0)
    } else {
        (date, hour)
    };
    let dt = DateTime::from_parts(date, jiff::civil::Time::new(hour, minute, 0, 0).ok()?);
    tz.to_ambiguous_zoned(dt)
        .compatible()
        .ok()
        .map(|z| z.timestamp().as_millisecond())
}

/// `getWeatherForTime`: the hourly forecast closest to `date`.
///
/// Matches the TypeScript exactly, including its mix of time bases: the forecast day is picked by the UTC date while
/// the hour is picked by the local clock.
fn weather_for_time(data: &Value, date_ms: i64, tz: &TimeZone) -> WeatherData {
    let ts = Timestamp::from_millisecond(date_ms).unwrap_or(Timestamp::UNIX_EPOCH);
    let date_str = ts.strftime("%Y-%m-%d").to_string();
    let day = data["weather"].as_array().and_then(|days| {
        days.iter()
            .find(|d| d["date"].as_str() == Some(date_str.as_str()))
    });

    let Some(day) = day else {
        let current = current_condition(data);
        let (cloud_cover, precipitation) =
            map_weather_code(current["weatherCode"].as_str().unwrap_or(""));
        return WeatherData {
            cloud_cover,
            precipitation,
            raw: None,
            source: WeatherSource::Forecast,
            description: description(current),
            effective_time: None,
            data_timestamp: None,
            temp_c: current["temp_C"].as_str().map(str::to_string),
        };
    };

    let local = ts.to_zoned(tz.clone());
    let target_hour = f64::from(local.hour()) * 100.0 + f64::from(local.minute());
    let hours = day["hourly"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let time_of = |h: &Value| h["time"].as_str().unwrap_or("").to_string();
    let mut best = &hours[0];
    let mut min_diff = (js::parse_int(&time_of(best)) - target_hour).abs();
    for h in hours {
        let diff = (js::parse_int(&time_of(h)) - target_hour).abs();
        if diff < min_diff {
            min_diff = diff;
            best = h;
        }
    }

    let (cloud_cover, precipitation) = map_weather_code(best["weatherCode"].as_str().unwrap_or(""));
    let time = time_of(best);
    let padded = format!(
        "{}{}",
        "0".repeat(4usize.saturating_sub(time.encode_utf16().count())),
        time
    );
    let hh: String = padded.chars().take(2).collect();
    // `.replace(/(..)(..)/, '$1:$2')`: insert a colon after the first two characters of the first four.
    let with_colon = {
        let chars: Vec<char> = padded.chars().collect();
        if chars.len() >= 4 {
            let mut s: String = chars[..2].iter().collect();
            s.push(':');
            s.extend(&chars[2..]);
            s
        } else {
            padded.clone()
        }
    };
    WeatherData {
        cloud_cover,
        precipitation,
        raw: None,
        source: WeatherSource::Forecast,
        description: description(best),
        effective_time: Some(format!("Forecast for {hh}:00")),
        data_timestamp: local_forecast_timestamp(&date_str, &with_colon, tz),
        temp_c: best["tempC"].as_str().map(str::to_string),
    }
}

struct WeatherCache {
    lat: f64,
    lon: f64,
    timestamp: f64,
    data: Value,
}

fn read_cache(paths: &WeatherCachePaths) -> Result<Option<WeatherCache>, String> {
    let file = std::iter::once(&paths.cache)
        .chain(paths.legacy.as_ref())
        .find(|p| p.exists());
    let Some(file) = file else {
        return Ok(None);
    };
    let content = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
    let value: Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    if !is_wttr_response(&data) {
        return Err("Invalid weather cache format".into());
    }
    let num = |k: &str| value.get(k).and_then(Value::as_f64).unwrap_or(f64::NAN);
    Ok(Some(WeatherCache {
        lat: num("lat"),
        lon: num("lon"),
        timestamp: num("timestamp"),
        data,
    }))
}

fn same_location(cache: &WeatherCache, lat: f64, lon: f64) -> bool {
    // Roughly the same place: within ~11 km / 0.1 degree.
    (cache.lat - lat).abs() < 0.1 && (cache.lon - lon).abs() < 0.1
}

fn current_weather(data: Value, source: WeatherSource, data_timestamp: Option<i64>) -> WeatherData {
    let current = current_condition(&data);
    let (cloud_cover, precipitation) =
        map_weather_code(current["weatherCode"].as_str().unwrap_or(""));
    let description = description(current);
    // wttr.in stopped sending localObsDateTime in late 2026; observation_time (UTC) remains.
    let effective_time = current["localObsDateTime"]
        .as_str()
        .map(str::to_string)
        .or_else(|| {
            current["observation_time"]
                .as_str()
                .map(|time| format!("{time} UTC"))
        });
    WeatherData {
        cloud_cover,
        precipitation,
        raw: Some(data),
        source,
        description,
        effective_time,
        data_timestamp,
        temp_c: None,
    }
}

/// The wttr.in URL for a location.
pub fn wttr_url(lat: f64, lon: f64) -> String {
    format!(
        "https://wttr.in/{},{}?format=j1",
        js::number_to_string(lat),
        js::number_to_string(lon)
    )
}

async fn fetch_wttr<H: HttpClient>(
    http: &H,
    ctx: &WeatherContext,
    lat: f64,
    lon: f64,
) -> Result<Value, DaylightError> {
    let url = wttr_url(lat, lon);
    log::debug!("Fetching weather from wttr.in for {lat},{lon}...");
    let response =
        get_with_timeout(http, &url, &[("User-Agent", "amaran-cli")], ctx.timeout).await?;
    if !response.ok() {
        return Err(DaylightError::Http(format!(
            "Weather API returned {}",
            response.status
        )));
    }
    let data: Value =
        serde_json::from_str(&response.body).map_err(|e| DaylightError::Http(e.to_string()))?;
    if !is_wttr_response(&data) {
        return Err(DaylightError::Http(
            "Weather API returned an unexpected response".into(),
        ));
    }
    Ok(data)
}

fn write_cache(
    path: &Path,
    lat: f64,
    lon: f64,
    timestamp: i64,
    data: &Value,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::json!({ "lat": lat, "lon": lon, "timestamp": timestamp, "data": data });
    std::fs::write(path, body.to_string())
}

/// `getWeatherData`: cached weather when fresh (4 h, same place within 0.1°), else wttr.in, else an expired cache for
/// the same place, else clear skies. Never fails.
///
/// A cache hit older than one hour relative to `date` returns the hourly forecast for `date` instead of the current
/// conditions. A failed cache write does not discard freshly fetched weather.
pub async fn get_weather_data<H: HttpClient>(
    http: &H,
    ctx: &WeatherContext,
    lat: f64,
    lon: f64,
    date: Timestamp,
) -> WeatherData {
    let date_ms = date.as_millisecond();

    match read_cache(&ctx.paths) {
        Ok(Some(cache)) => {
            let now = ctx.now_ms() as f64;
            let is_recent = now - cache.timestamp < CACHE_TTL_MS as f64;
            if is_recent && same_location(&cache, lat, lon) {
                log::debug!("Using cached weather data");
                let age_ms = (date_ms as f64 - cache.timestamp).abs();
                if age_ms > FORECAST_AFTER_MS as f64 {
                    log::debug!(
                        "Cache is {}m old, using hourly forecast",
                        js::number_to_string(js::round(age_ms / 60000.0))
                    );
                    let mut forecast = weather_for_time(&cache.data, date_ms, &ctx.time_zone);
                    forecast.raw = Some(cache.data);
                    return forecast;
                }
                return current_weather(
                    cache.data,
                    WeatherSource::Cache,
                    js::time_clip(cache.timestamp),
                );
            }
        }
        Ok(None) => {}
        Err(err) => log::debug!("Error reading weather cache: {err}"),
    }

    match fetch_wttr(http, ctx, lat, lon).await {
        Ok(data) => {
            if let Err(err) = write_cache(&ctx.paths.cache, lat, lon, ctx.now_ms(), &data) {
                log::debug!("Could not write weather cache: {err}");
            }
            current_weather(data, WeatherSource::Api, Some(ctx.now_ms()))
        }
        Err(err) => {
            log::debug!("Weather API failed: {err}");
            if let Ok(Some(cache)) = read_cache(&ctx.paths) {
                if same_location(&cache, lat, lon) {
                    log::debug!("API failed, using expired cache for same location");
                    let mut forecast = weather_for_time(&cache.data, date_ms, &ctx.time_zone);
                    forecast.raw = Some(cache.data);
                    return forecast;
                }
            }
            WeatherData::fallback()
        }
    }
}
