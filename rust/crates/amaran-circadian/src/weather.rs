//! Weather fetching with Open-Meteo (primary, smooth hourly cloud cover % and WMO codes)
//! and wttr.in (fallback), backed by a 4-hour file cache.

use crate::constants::EXTERNAL_FETCH_TIMEOUT;
use crate::error::DaylightError;
use crate::http::{HttpClient, get_with_timeout};
use crate::types::{Precipitation, WeatherOptions};
use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;

/// Cache entries younger than this are used instead of calling the API.
pub const CACHE_TTL_MS: i64 = 4 * 60 * 60 * 1000;
/// Cached data older than this (relative to the requested time) is replaced by the hourly forecast.
const FORECAST_AFTER_MS: i64 = 60 * 60 * 1000;
/// Short in-memory backoff after both providers fail so offline ticks do not stall repeatedly.
const NEGATIVE_BACKOFF: Duration = Duration::from_secs(120);
/// Maximum delay before hedging a slow Open-Meteo request with `wttr.in`.
const HEDGE_DELAY_CAP_MS: u64 = 2_500;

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
    /// Local time zone for interpreting wttr.in local-hour forecasts.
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
    /// Raw API document (Open-Meteo or legacy wttr.in).
    pub raw: Option<Value>,
    pub source: WeatherSource,
    pub description: Option<String>,
    pub effective_time: Option<String>,
    /// Milliseconds since the epoch.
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

// ----- WMO (Open-Meteo) mapping -----

/// Maps a WMO weather interpretation code (0..99) to precipitation and a human-readable description.
pub fn map_wmo_code(code: i64) -> (Precipitation, &'static str) {
    match code {
        0 => (Precipitation::None, "Clear sky"),
        1 => (Precipitation::None, "Mainly clear"),
        2 => (Precipitation::None, "Partly cloudy"),
        3 => (Precipitation::None, "Overcast"),
        45 => (Precipitation::None, "Fog"),
        48 => (Precipitation::None, "Depositing rime fog"),
        51 | 53 | 55 => (Precipitation::Drizzle, "Drizzle"),
        56 | 57 => (Precipitation::Drizzle, "Freezing drizzle"),
        61 | 63 | 65 => (Precipitation::Rain, "Rain"),
        66 | 67 => (Precipitation::Rain, "Freezing rain"),
        71 | 73 | 75 | 77 => (Precipitation::Snow, "Snow"),
        80..=82 => (Precipitation::Rain, "Rain showers"),
        85 | 86 => (Precipitation::Snow, "Snow showers"),
        95 => (Precipitation::Rain, "Thunderstorm"),
        96 | 99 => (Precipitation::Rain, "Thunderstorm with hail"),
        _ => (Precipitation::None, "Unknown"),
    }
}

/// The Open-Meteo URL for a location.
pub fn open_meteo_url(lat: f64, lon: f64) -> String {
    format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}&current=cloud_cover,weather_code,temperature_2m&hourly=cloud_cover,weather_code,temperature_2m&forecast_days=2&timezone=UTC"
    )
}

/// Structural check of an Open-Meteo response document.
pub fn is_open_meteo_response(data: &Value) -> bool {
    let Some(current) = data.get("current").and_then(Value::as_object) else {
        return false;
    };
    let current_ok = current.get("time").is_some_and(Value::is_string)
        && current.get("cloud_cover").is_some_and(Value::is_number)
        && current.get("weather_code").is_some_and(Value::is_number);
    if !current_ok {
        return false;
    }
    let Some(hourly) = data.get("hourly").and_then(Value::as_object) else {
        return false;
    };
    let Some(times) = hourly.get("time").and_then(Value::as_array) else {
        return false;
    };
    let Some(clouds) = hourly.get("cloud_cover").and_then(Value::as_array) else {
        return false;
    };
    let Some(codes) = hourly.get("weather_code").and_then(Value::as_array) else {
        return false;
    };
    !times.is_empty() && times.len() == clouds.len() && times.len() == codes.len()
}

fn parse_utc_iso_ms(text: &str) -> Option<i64> {
    if let Ok(ts) = text.parse::<Timestamp>() {
        return Some(ts.as_millisecond());
    }
    let dt: DateTime = text.parse().ok()?;
    let zoned = TimeZone::UTC.to_ambiguous_zoned(dt).compatible().ok()?;
    Some(zoned.timestamp().as_millisecond())
}

fn format_temp_c(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_f64).map(|t| format!("{t:.0}"))
}

fn open_meteo_current(
    data: Value,
    source: WeatherSource,
    data_timestamp: Option<i64>,
) -> WeatherData {
    let current = &data["current"];
    let cloud_cover = (current["cloud_cover"].as_f64().unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
    let code = current["weather_code"].as_i64().unwrap_or(0);
    let (precipitation, desc) = map_wmo_code(code);
    let effective_time = current["time"].as_str().map(|time| format!("{time} UTC"));
    let temp_c = format_temp_c(current.get("temperature_2m"));
    WeatherData {
        cloud_cover,
        precipitation,
        raw: Some(data),
        source,
        description: Some(desc.to_owned()),
        effective_time,
        data_timestamp,
        temp_c,
    }
}

fn open_meteo_for_time(data: &Value, date_ms: i64) -> WeatherData {
    let hourly = &data["hourly"];
    let times = hourly["time"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let clouds = hourly["cloud_cover"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let codes = hourly["weather_code"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let temps = hourly["temperature_2m"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut best_idx = 0usize;
    let mut best_diff = i64::MAX;
    let mut best_ts: Option<i64> = None;
    for (idx, time_val) in times.iter().enumerate() {
        if let Some(slot_ms) = time_val.as_str().and_then(parse_utc_iso_ms) {
            let diff = (slot_ms - date_ms).abs();
            if diff < best_diff {
                best_diff = diff;
                best_idx = idx;
                best_ts = Some(slot_ms);
            }
        }
    }

    let cloud_cover = clouds
        .get(best_idx)
        .and_then(Value::as_f64)
        .map_or(0.0, |c| (c / 100.0).clamp(0.0, 1.0));
    let code = codes.get(best_idx).and_then(Value::as_i64).unwrap_or(0);
    let (precipitation, desc) = map_wmo_code(code);
    let effective_time = times
        .get(best_idx)
        .and_then(Value::as_str)
        .map(|t| format!("Forecast for {t} UTC"));
    let temp_c = format_temp_c(temps.get(best_idx));

    WeatherData {
        cloud_cover,
        precipitation,
        raw: None,
        source: WeatherSource::Forecast,
        description: Some(desc.to_owned()),
        effective_time,
        data_timestamp: best_ts,
        temp_c,
    }
}

// ----- WWO (wttr.in) fallback & legacy cache support -----

const SNOW: [i64; 13] = [
    395, 392, 371, 368, 338, 335, 332, 329, 326, 323, 230, 227, 179,
];
const RAIN: [i64; 12] = [389, 386, 359, 356, 353, 308, 305, 302, 299, 296, 293, 176];
const DRIZZLE: [i64; 7] = [284, 281, 266, 263, 185, 182, 143];

/// Map a WWO weather code to cloud cover and precipitation (`mapWeatherCode`).
pub fn map_weather_code(code: &str) -> (f64, Precipitation) {
    let parsed: Option<i64> = code.trim().parse().ok();
    let has = |list: &[i64]| parsed.is_some_and(|c| list.contains(&c));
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

/// Structural check of a wttr.in `format=j1` document.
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

fn is_valid_weather_document(data: &Value) -> bool {
    is_open_meteo_response(data) || is_wttr_response(data)
}

fn current_condition(data: &Value) -> &Value {
    &data["current_condition"][0]
}

fn wttr_description(v: &Value) -> Option<String> {
    v["weatherDesc"][0]["value"].as_str().map(str::to_string)
}

fn local_forecast_timestamp(date: Date, hhmm: &str, tz: &TimeZone) -> Option<i64> {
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

/// Closest hourly forecast slot for `date_ms`, matching both date and hour in `tz`.
fn wttr_for_time(data: &Value, date_ms: i64, tz: &TimeZone) -> WeatherData {
    let ts = Timestamp::from_millisecond(date_ms).unwrap_or(Timestamp::UNIX_EPOCH);
    let local = ts.to_zoned(tz.clone());
    let local_date = local.date();
    let date_str = local_date.to_string();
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
            description: wttr_description(current),
            effective_time: None,
            data_timestamp: None,
            temp_c: current["temp_C"].as_str().map(str::to_string),
        };
    };

    let target_hhmm = i32::from(local.hour()) * 100 + i32::from(local.minute());
    let hours = day["hourly"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut best = &hours[0];
    let mut min_diff = i32::MAX;
    for h in hours {
        let Some(parsed) = h["time"]
            .as_str()
            .and_then(|s| s.trim().parse::<i32>().ok())
        else {
            continue;
        };
        let diff = (parsed - target_hhmm).abs();
        if diff < min_diff {
            min_diff = diff;
            best = h;
        }
    }

    let (cloud_cover, precipitation) = map_weather_code(best["weatherCode"].as_str().unwrap_or(""));
    let time_raw = best["time"].as_str().unwrap_or("0");
    let padded = format!("{time_raw:0>4}");
    let hh = &padded[..2.min(padded.len())];
    let with_colon = if padded.len() >= 4 {
        format!("{}:{}", &padded[..2], &padded[2..])
    } else {
        padded.clone()
    };
    WeatherData {
        cloud_cover,
        precipitation,
        raw: None,
        source: WeatherSource::Forecast,
        description: wttr_description(best),
        effective_time: Some(format!("Forecast for {hh}:00")),
        data_timestamp: local_forecast_timestamp(local_date, &with_colon, tz),
        temp_c: best["tempC"].as_str().map(str::to_string),
    }
}

fn wttr_current(data: Value, source: WeatherSource, data_timestamp: Option<i64>) -> WeatherData {
    let current = current_condition(&data);
    let (cloud_cover, precipitation) =
        map_weather_code(current["weatherCode"].as_str().unwrap_or(""));
    let description = wttr_description(current);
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

fn current_from_doc(
    data: Value,
    source: WeatherSource,
    data_timestamp: Option<i64>,
) -> WeatherData {
    if is_open_meteo_response(&data) {
        open_meteo_current(data, source, data_timestamp)
    } else {
        wttr_current(data, source, data_timestamp)
    }
}

fn forecast_from_doc(data: &Value, date_ms: i64, tz: &TimeZone) -> WeatherData {
    if is_open_meteo_response(data) {
        open_meteo_for_time(data, date_ms)
    } else {
        wttr_for_time(data, date_ms, tz)
    }
}

#[derive(Clone)]
struct WeatherCache {
    lat: f64,
    lon: f64,
    timestamp: i64,
    data: Value,
}

#[derive(Clone)]
struct DiskCacheEntry {
    modified: Option<SystemTime>,
    len: u64,
    cache: Arc<WeatherCache>,
}

type WeatherFetchResult = Result<Value, String>;
type WeatherInFlightMap = HashMap<String, watch::Receiver<Option<WeatherFetchResult>>>;

struct WeatherMemoryState {
    disk_cache: Mutex<HashMap<PathBuf, DiskCacheEntry>>,
    in_flight: Mutex<WeatherInFlightMap>,
    negative_backoff: Mutex<HashMap<String, Instant>>,
}

fn weather_state() -> &'static WeatherMemoryState {
    static STATE: OnceLock<WeatherMemoryState> = OnceLock::new();
    STATE.get_or_init(|| WeatherMemoryState {
        disk_cache: Mutex::new(HashMap::new()),
        in_flight: Mutex::new(HashMap::new()),
        negative_backoff: Mutex::new(HashMap::new()),
    })
}

/// Clears process-wide weather in-memory caches and backoff state (intended for tests).
#[doc(hidden)]
pub fn reset_weather_cache() {
    let state = weather_state();
    state
        .disk_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    state
        .in_flight
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    state
        .negative_backoff
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn weather_scope_key(cache_path: &Path, lat: f64, lon: f64) -> String {
    format!("{}:{lat:.2},{lon:.2}", cache_path.display())
}

fn file_signature(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

struct InFlightGuard {
    key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        weather_state()
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

fn read_cache(paths: &WeatherCachePaths) -> Result<Option<Arc<WeatherCache>>, String> {
    let state = weather_state();
    let candidates = std::iter::once(&paths.cache).chain(paths.legacy.as_ref());
    for file in candidates {
        let Some((modified, len)) = file_signature(file) else {
            continue;
        };
        {
            let guard = state.disk_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get(file)
                && entry.modified == modified
                && entry.len == len
            {
                return Ok(Some(Arc::clone(&entry.cache)));
            }
        }
        let content = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
        let value: Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
        let data = value.get("data").cloned().unwrap_or(Value::Null);
        if !is_valid_weather_document(&data) {
            return Err("Invalid weather cache format".into());
        }
        let lat = value
            .get("lat")
            .and_then(Value::as_f64)
            .ok_or_else(|| "Missing lat in weather cache".to_owned())?;
        let lon = value
            .get("lon")
            .and_then(Value::as_f64)
            .ok_or_else(|| "Missing lon in weather cache".to_owned())?;
        let timestamp = value
            .get("timestamp")
            .and_then(Value::as_f64)
            .map(|t| t as i64)
            .ok_or_else(|| "Missing timestamp in weather cache".to_owned())?;
        let parsed = Arc::new(WeatherCache {
            lat,
            lon,
            timestamp,
            data,
        });
        state
            .disk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                file.to_path_buf(),
                DiskCacheEntry {
                    modified,
                    len,
                    cache: Arc::clone(&parsed),
                },
            );
        return Ok(Some(parsed));
    }
    let mut guard = state.disk_cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.remove(&paths.cache);
    if let Some(legacy) = &paths.legacy {
        guard.remove(legacy);
    }
    Ok(None)
}

fn same_location(cache: &WeatherCache, lat: f64, lon: f64) -> bool {
    // Roughly the same place: within ~11 km / 0.1 degree.
    (cache.lat - lat).abs() < 0.1 && (cache.lon - lon).abs() < 0.1
}

/// The wttr.in fallback URL for a location.
pub fn wttr_url(lat: f64, lon: f64) -> String {
    format!("https://wttr.in/{lat},{lon}?format=j1")
}

async fn fetch_open_meteo<H: HttpClient>(
    http: &H,
    timeout: Duration,
    lat: f64,
    lon: f64,
) -> Result<Value, DaylightError> {
    let url = open_meteo_url(lat, lon);
    log::debug!("Fetching weather from Open-Meteo for {lat},{lon}...");
    let response = get_with_timeout(http, &url, &[("User-Agent", "amaran-cli")], timeout).await?;
    if !response.ok() {
        return Err(DaylightError::Http(format!(
            "Open-Meteo returned {}",
            response.status
        )));
    }
    let data: Value =
        serde_json::from_str(&response.body).map_err(|e| DaylightError::Http(e.to_string()))?;
    if !is_open_meteo_response(&data) {
        return Err(DaylightError::Http(
            "Open-Meteo returned an unexpected response".into(),
        ));
    }
    Ok(data)
}

async fn fetch_wttr<H: HttpClient>(
    http: &H,
    timeout: Duration,
    lat: f64,
    lon: f64,
) -> Result<Value, DaylightError> {
    let url = wttr_url(lat, lon);
    log::debug!("Fetching weather from wttr.in for {lat},{lon}...");
    let response = get_with_timeout(http, &url, &[("User-Agent", "amaran-cli")], timeout).await?;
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

async fn fetch_live_weather<H: HttpClient>(
    http: &H,
    ctx: &WeatherContext,
    lat: f64,
    lon: f64,
) -> Result<Value, DaylightError> {
    let timeout = ctx.timeout.max(Duration::from_millis(1));
    let deadline = Instant::now() + timeout;
    let hedge_ms = ((timeout.as_millis() as u64).saturating_mul(35) / 100)
        .clamp(1, HEDGE_DELAY_CAP_MS)
        .min(timeout.as_millis() as u64);
    let hedge_delay = Duration::from_millis(hedge_ms);

    let open_meteo = fetch_open_meteo(http, timeout, lat, lon);
    tokio::pin!(open_meteo);

    if timeout <= Duration::from_millis(1) {
        return match open_meteo.await {
            Ok(data) => Ok(data),
            Err(primary_err) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(primary_err);
                }
                fetch_wttr(http, remaining, lat, lon).await
            }
        };
    }

    tokio::select! {
        primary = &mut open_meteo => {
            match primary {
                Ok(data) => Ok(data),
                Err(primary_err) => {
                    log::debug!("Open-Meteo failed ({primary_err}); trying wttr.in fallback...");
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(primary_err);
                    }
                    fetch_wttr(http, remaining, lat, lon).await
                }
            }
        }
        () = tokio::time::sleep(hedge_delay) => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return open_meteo.await;
            }
            log::debug!("Open-Meteo slow after {}ms; hedging with wttr.in...", hedge_delay.as_millis());
            let wttr = fetch_wttr(http, remaining, lat, lon);
            tokio::pin!(wttr);
            tokio::select! {
                primary = &mut open_meteo => {
                    match primary {
                        Ok(data) => Ok(data),
                        Err(primary_err) => wttr.await.map_err(|_| primary_err),
                    }
                }
                fallback = &mut wttr => {
                    match fallback {
                        Ok(data) => Ok(data),
                        Err(fallback_err) => open_meteo.await.map_err(|_| fallback_err),
                    }
                }
            }
        }
    }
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
    std::fs::write(path, body.to_string())?;
    if let Some((modified, len)) = file_signature(path) {
        let entry = DiskCacheEntry {
            modified,
            len,
            cache: Arc::new(WeatherCache {
                lat,
                lon,
                timestamp,
                data: data.clone(),
            }),
        };
        weather_state()
            .disk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), entry);
    }
    Ok(())
}

fn expired_cache_or_fallback(
    cache: Option<&Arc<WeatherCache>>,
    lat: f64,
    lon: f64,
    date_ms: i64,
    tz: &TimeZone,
) -> WeatherData {
    if let Some(cache) = cache
        && same_location(cache, lat, lon)
    {
        log::debug!("API failed, using expired cache for same location");
        let mut forecast = forecast_from_doc(&cache.data, date_ms, tz);
        forecast.raw = Some(cache.data.clone());
        return forecast;
    }
    WeatherData::fallback()
}

/// Cached weather when fresh (4 h, same place within 0.1°), else Open-Meteo with hedged wttr.in fallback,
/// else an expired cache for the same place, else clear skies. Never fails.
pub async fn get_weather_data<H: HttpClient>(
    http: &H,
    ctx: &WeatherContext,
    lat: f64,
    lon: f64,
    date: Timestamp,
) -> WeatherData {
    let date_ms = date.as_millisecond();
    let scope_key = weather_scope_key(&ctx.paths.cache, lat, lon);
    let state = weather_state();

    let mut disk_cache: Option<Arc<WeatherCache>> = None;
    match read_cache(&ctx.paths) {
        Ok(Some(cache)) => {
            let now = ctx.now_ms();
            let is_recent = now.saturating_sub(cache.timestamp) < CACHE_TTL_MS;
            if is_recent && same_location(&cache, lat, lon) {
                state
                    .negative_backoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&scope_key);
                log::debug!("Using cached weather data");
                let age_ms = (date_ms - cache.timestamp).abs();
                if age_ms > FORECAST_AFTER_MS {
                    log::debug!(
                        "Cache is {}m old, using hourly forecast",
                        (age_ms as f64 / 60_000.0).round()
                    );
                    let mut forecast = forecast_from_doc(&cache.data, date_ms, &ctx.time_zone);
                    forecast.raw = Some(cache.data.clone());
                    return forecast;
                }
                return current_from_doc(
                    cache.data.clone(),
                    WeatherSource::Cache,
                    Some(cache.timestamp),
                );
            }
            disk_cache = Some(cache);
        }
        Ok(None) => {}
        Err(err) => log::debug!("Error reading weather cache: {err}"),
    }

    // Short negative-result backoff so offline networks don't stall every circadian tick / dashboard poll.
    {
        let mut backoff = state
            .negative_backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&until) = backoff.get(&scope_key) {
            if Instant::now() < until {
                log::debug!("Skipping weather fetch during negative backoff");
                return expired_cache_or_fallback(
                    disk_cache.as_ref(),
                    lat,
                    lon,
                    date_ms,
                    &ctx.time_zone,
                );
            }
            backoff.remove(&scope_key);
        }
    }

    // Coalesce concurrent cold-cache fetches for the same cache path and location.
    let (tx, existing_rx) = {
        let mut guard = state.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rx) = guard.get(&scope_key).cloned() {
            (None, Some(rx))
        } else {
            let (tx, rx) = watch::channel(None::<WeatherFetchResult>);
            guard.insert(scope_key.clone(), rx);
            (Some(tx), None)
        }
    };
    if let Some(mut rx) = existing_rx {
        if let Ok(result_ref) = rx.wait_for(|v| v.is_some()).await {
            if let Some(Ok(data)) = result_ref.as_ref() {
                let now = ctx.now_ms();
                return current_from_doc(data.clone(), WeatherSource::Api, Some(now));
            }
            return expired_cache_or_fallback(
                disk_cache.as_ref(),
                lat,
                lon,
                date_ms,
                &ctx.time_zone,
            );
        }
        // Leader was cancelled before completing; fall through to fetch ourselves.
        let (retry_tx, retry_rx) = watch::channel(None::<WeatherFetchResult>);
        state
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(scope_key.clone(), retry_rx);
        let _in_flight_guard = InFlightGuard {
            key: scope_key.clone(),
        };
        return finish_live_weather_fetch(
            http, ctx, lat, lon, date_ms, scope_key, disk_cache, retry_tx,
        )
        .await;
    }

    let tx = tx.expect("leader always creates watch sender");
    let _in_flight_guard = InFlightGuard {
        key: scope_key.clone(),
    };
    finish_live_weather_fetch(http, ctx, lat, lon, date_ms, scope_key, disk_cache, tx).await
}

#[allow(clippy::too_many_arguments)]
async fn finish_live_weather_fetch<H: HttpClient>(
    http: &H,
    ctx: &WeatherContext,
    lat: f64,
    lon: f64,
    date_ms: i64,
    scope_key: String,
    mut disk_cache: Option<Arc<WeatherCache>>,
    tx: watch::Sender<Option<WeatherFetchResult>>,
) -> WeatherData {
    let state = weather_state();
    match fetch_live_weather(http, ctx, lat, lon).await {
        Ok(data) => {
            let now = ctx.now_ms();
            state
                .negative_backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&scope_key);
            if let Err(err) = write_cache(&ctx.paths.cache, lat, lon, now, &data) {
                log::debug!("Could not write weather cache: {err}");
            }
            let _ = tx.send(Some(Ok(data.clone())));
            current_from_doc(data, WeatherSource::Api, Some(now))
        }
        Err(err) => {
            log::debug!("Weather API failed: {err}");
            state
                .negative_backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(scope_key, Instant::now() + NEGATIVE_BACKOFF);
            let _ = tx.send(Some(Err(err.to_string())));
            if disk_cache.is_none()
                && let Ok(Some(cache)) = read_cache(&ctx.paths)
            {
                disk_cache = Some(cache);
            }
            expired_cache_or_fallback(disk_cache.as_ref(), lat, lon, date_ms, &ctx.time_zone)
        }
    }
}
