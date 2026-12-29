//! `GET /dashboard/circadian` (port of `daylightSimulation/dashboardStatus.ts`): the circadian
//! runner's state, the settings, the current target and today's schedule.
//!
//! The runner is the BLE daemon's own scheduler when `circadianDaemon` is configured (`runner:
//! "daemon"`), otherwise the installed launchd agent or systemd timer (`runner: "service"`),
//! whose last target is read from its log.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use amaran_circadian::constants::{DEFAULT_CURVE, SPECIAL_TIMES, cct_defaults};
use amaran_circadian::js;
use amaran_circadian::{
    CctOptions, CloudCoverInput, CurrentCctDeps, CurrentCctOptions, CurveType, DaylightSettings,
    MakeScheduleOptions, MaxLux, SolarDayCache, WeatherMode, WeatherOptions,
    calculate_cct_with_solar, calculate_current_cct, effective_max_lux, format_location,
    make_schedule, resolve_bounds,
};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::circadian::settings_from_config;
use crate::circadian_scheduler::{DaemonCircadianState, daemon_circadian_settings, target_json};
use crate::config::Config;
use crate::console::iso;
use crate::js::num;
use crate::service::{LAUNCHD_LABEL, Platform, SYSTEMD_SERVICE, SYSTEMD_TIMER};

const LOG_TAIL_BYTES: u64 = 256 * 1024;
const DAILY_SCHEDULE_CACHE_MAX: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
    ino: u64,
}

#[derive(Debug, Clone)]
struct CachedFileText {
    path: PathBuf,
    stamp: FileStamp,
    content: String,
}

#[derive(Debug, Clone)]
struct CachedLogLatest {
    path: PathBuf,
    primary: FileStamp,
    previous: Option<FileStamp>,
    latest: Option<Latest>,
}

fn file_stamp(path: &Path) -> Option<(FileStamp, bool)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok();
    let racy = match modified {
        Some(mtime) => {
            let subsec = mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let window_ms: u128 = if subsec == 0 { 1100 } else { 25 };
            let now = SystemTime::now();
            let diff_ms = now
                .duration_since(mtime)
                .or_else(|e| Ok::<_, ()>(e.duration()))
                .map(|d| d.as_millis())
                .unwrap_or(0);
            diff_ms < window_ms
        }
        None => true,
    };
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let ino = 0u64;
    Some((
        FileStamp {
            modified,
            len: meta.len(),
            ino,
        },
        racy,
    ))
}

fn file_text_cache() -> &'static Mutex<Vec<CachedFileText>> {
    static CACHE: OnceLock<Mutex<Vec<CachedFileText>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn log_latest_cache() -> &'static Mutex<Vec<CachedLogLatest>> {
    static CACHE: OnceLock<Mutex<Vec<CachedLogLatest>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn daily_schedule_cache() -> &'static Mutex<Vec<(String, Value)>> {
    static CACHE: OnceLock<Mutex<Vec<(String, Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Clears cached service unit files and parsed log tails (called when circadian settings change).
pub fn invalidate_service_file_cache() {
    file_text_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    log_latest_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn read_cached_text_file(path: &Path) -> Option<String> {
    let (stamp, racy) = file_stamp(path)?;
    if !racy {
        let cache = file_text_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.iter().find(|e| e.path == path && e.stamp == stamp) {
            return Some(entry.content.clone());
        }
    }
    let content = std::fs::read_to_string(path).ok()?;
    let mut cache = file_text_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = cache.iter_mut().find(|e| e.path == path) {
        entry.stamp = stamp;
        entry.content.clone_from(&content);
    } else {
        if cache.len() >= 32 {
            cache.remove(0);
        }
        cache.push(CachedFileText {
            path: path.to_path_buf(),
            stamp,
            content: content.clone(),
        });
    }
    Some(content)
}

fn read_cached_latest_target(log_path: &Path) -> Option<Latest> {
    let (primary, primary_racy) = file_stamp(log_path)?;
    let mut previous_path = log_path.as_os_str().to_owned();
    previous_path.push(".1");
    let previous_info = file_stamp(Path::new(&previous_path));
    let previous_stamp = previous_info.map(|(s, _)| s);
    let previous_racy = previous_info.is_some_and(|(_, r)| r);
    if !primary_racy && !previous_racy {
        let cache = log_latest_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache
            .iter()
            .find(|e| e.path == log_path && e.primary == primary && e.previous == previous_stamp)
        {
            return entry.latest.clone();
        }
    }
    let latest = parse_latest_target(&read_tail(log_path));
    let mut cache = log_latest_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = cache.iter_mut().find(|e| e.path == log_path) {
        entry.primary = primary;
        entry.previous = previous_stamp;
        entry.latest.clone_from(&latest);
    } else {
        if cache.len() >= 16 {
            cache.remove(0);
        }
        cache.push(CachedLogLatest {
            path: log_path.to_path_buf(),
            primary,
            previous: previous_stamp,
            latest: latest.clone(),
        });
    }
    latest
}

#[derive(Debug, Clone, Copy)]
struct JsNum(f64);

impl Serialize for JsNum {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let v = self.0;
        if v.is_finite() && v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
            serializer.serialize_i64(v as i64)
        } else if v.is_finite() {
            serializer.serialize_f64(v)
        } else {
            serializer.serialize_none()
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DailySchedulePoint {
    time: String,
    cct: JsNum,
    intensity: JsNum,
    applied_intensity: JsNum,
    #[serde(skip_serializing_if = "Option::is_none")]
    light_output: Option<JsNum>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sunlight_lux: Option<JsNum>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_capacity_lux: Option<JsNum>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DailySchedulePayload<'a> {
    date: String,
    time_zone: &'a str,
    interval_minutes: i64,
    intensity_limit: JsNum,
    points: Vec<DailySchedulePoint>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableLocation<'a> {
    label: String,
    source: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableWeather<'a> {
    active: bool,
    mode: &'a str,
    cloud_cover: Option<f64>,
    precipitation: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableSunTime {
    key: &'static str,
    code: &'static str,
    label: String,
    category: &'static str,
    time: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableCurve {
    id: &'static str,
    short_name: &'static str,
    label: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableCurveValue {
    cct: i64,
    intensity: JsNum,
    applied_intensity: JsNum,
    #[serde(skip_serializing_if = "Option::is_none")]
    light_output: Option<JsNum>,
}

struct OrderedCurveValues(Vec<(&'static str, TableCurveValue)>);

impl Serialize for OrderedCurveValues {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TableRow {
    time: String,
    is_special: bool,
    values: OrderedCurveValues,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_key: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_category: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleTablePayload<'a> {
    date: String,
    time_zone: &'a str,
    location: TableLocation<'a>,
    interval_minutes: JsNum,
    active_curve: &'a str,
    intensity_min: JsNum,
    intensity_limit: JsNum,
    weather: TableWeather<'a>,
    sun_times: Vec<TableSunTime>,
    curves: Vec<TableCurve>,
    rows: Vec<TableRow>,
}

fn max_lux_cache_key(max_lux: Option<&MaxLux>) -> String {
    match max_lux {
        None => "none".into(),
        Some(MaxLux::Single(v)) => format!("s:{:x}", v.to_bits()),
        Some(MaxLux::Map(pairs)) => {
            let mut out = String::from("m:");
            for (c, l) in pairs {
                use std::fmt::Write as _;
                let _ = write!(out, "{:x}={:x},", c.to_bits(), l.to_bits());
            }
            out
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn get_or_build_daily_schedule(
    start: &jiff::Zoned,
    end: &jiff::Zoned,
    tz_name: &str,
    lat: f64,
    lon: f64,
    curve_type: CurveType,
    weather_options: Option<WeatherOptions>,
    settings: &DaylightSettings,
    intensity_limit: f64,
) -> Result<Value, String> {
    let date_str = start.strftime("%Y-%m-%d").to_string();
    let applied_bounds = resolve_bounds(settings);
    let mut uncapped_settings = settings.clone();
    uncapped_settings.intensity_max = Some(100.0);
    let natural_bounds = resolve_bounds(&uncapped_settings);

    let key = format!(
        "{date_str}|{tz_name}|{}|{}|{:x}|{:x}|{}|{:?}|{:?}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}|{}",
        start.timestamp().as_millisecond(),
        end.timestamp().as_millisecond(),
        lat.to_bits(),
        lon.to_bits(),
        curve_type.as_str(),
        weather_options
            .and_then(|w| w.cloud_cover)
            .map(f64::to_bits),
        weather_options.and_then(|w| w.precipitation),
        applied_bounds.min_k.to_bits(),
        applied_bounds.max_k.to_bits(),
        applied_bounds.min_pct.to_bits(),
        applied_bounds.max_pct.to_bits(),
        natural_bounds.min_pct.to_bits(),
        natural_bounds.max_pct.to_bits(),
        intensity_limit.to_bits(),
        max_lux_cache_key(settings.max_lux.as_ref()),
    );

    {
        let cache = daily_schedule_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, val)) = cache.iter().find(|(k, _)| *k == key) {
            return Ok(val.clone());
        }
    }

    let interval_minutes: i64 = 15;
    let natural_opts = CctOptions {
        cct_min_k: Some(natural_bounds.min_k),
        cct_max_k: Some(natural_bounds.max_k),
        intensity_min_pct: Some(natural_bounds.min_pct),
        intensity_max_pct: Some(natural_bounds.max_pct),
        weather: weather_options,
        max_lux: settings.max_lux.clone(),
        simulation_max_lux: None,
    };
    let applied_opts = CctOptions {
        cct_min_k: Some(applied_bounds.min_k),
        cct_max_k: Some(applied_bounds.max_k),
        intensity_min_pct: Some(applied_bounds.min_pct),
        intensity_max_pct: Some(applied_bounds.max_pct),
        weather: weather_options,
        max_lux: settings.max_lux.clone(),
        simulation_max_lux: None,
    };
    let has_positive_capacity = settings.max_lux.as_ref().is_some_and(|m| match m {
        MaxLux::Single(n) => *n > 0.0,
        MaxLux::Map(pts) => pts.iter().any(|(_, v)| *v > 0.0),
    });
    let can_clamp_applied =
        has_positive_capacity && applied_bounds.min_pct == natural_bounds.min_pct;

    let mut solar_cache = SolarDayCache::new(lat, lon);
    let mut points = Vec::with_capacity(97);
    let mut time = start.timestamp();
    let end_ts = end.timestamp();
    while time <= end_ts {
        let solar_ctx = solar_cache.point_context(time);
        let natural =
            calculate_cct_with_solar(lat, lon, time, &natural_opts, curve_type, &solar_ctx);
        let natural_raw_pct = natural.intensity / 10.0;
        let natural_clamped = js::min(
            natural_bounds.max_pct,
            js::max(natural_bounds.min_pct, natural_raw_pct),
        );
        let natural_percent = js::round(natural_clamped * 10.0) / 10.0;

        let applied_percent = if can_clamp_applied {
            let clamped = js::min(
                applied_bounds.max_pct,
                js::max(applied_bounds.min_pct, natural_raw_pct),
            );
            js::round(clamped * 10.0) / 10.0
        } else {
            let applied =
                calculate_cct_with_solar(lat, lon, time, &applied_opts, curve_type, &solar_ctx);
            let clamped = js::min(
                applied_bounds.max_pct,
                js::max(applied_bounds.min_pct, applied.intensity / 10.0),
            );
            js::round(clamped * 10.0) / 10.0
        };

        let capacity = match (&settings.max_lux, natural.light_output) {
            (Some(system), Some(_)) => Some(JsNum(effective_max_lux(system, natural.cct))),
            _ => None,
        };
        let lux = natural.light_output.map(JsNum);
        points.push(DailySchedulePoint {
            time: iso(time),
            cct: JsNum(natural.cct),
            intensity: JsNum(natural_percent),
            applied_intensity: JsNum(applied_percent),
            light_output: lux,
            sunlight_lux: lux,
            system_capacity_lux: capacity,
        });
        time = time
            .checked_add(jiff::SignedDuration::from_mins(interval_minutes))
            .map_err(|e| e.to_string())?;
    }

    let payload = DailySchedulePayload {
        date: date_str,
        time_zone: tz_name,
        interval_minutes,
        intensity_limit: JsNum(intensity_limit),
        points,
    };
    let value = serde_json::to_value(payload).map_err(|e| e.to_string())?;
    let mut cache = daily_schedule_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= DAILY_SCHEDULE_CACHE_MAX {
        cache.remove(0);
    }
    cache.push((key, value.clone()));
    Ok(value)
}

/// Inputs of [`get_circadian_dashboard_status`] (`CircadianDashboardDeps`).
pub struct StatusDeps<'a> {
    pub home: PathBuf,
    pub now: Timestamp,
    /// The local zone for today's schedule.
    pub tz: TimeZone,
    pub platform: Platform,
    pub load_config: &'a (dyn Fn() -> Result<Option<Arc<Config>>, String> + Sync),
    pub is_service_loaded: &'a (dyn Fn() -> bool + Sync),
    pub is_systemd_timer_active: &'a (dyn Fn() -> bool + Sync),
    /// The systemd journal of the service when no log file exists.
    pub read_systemd_log: &'a (dyn Fn() -> Result<String, String> + Sync),
    /// Live state of the in-daemon scheduler, used when `circadianDaemon` is configured.
    pub daemon_circadian: Option<&'a (dyn Fn() -> DaemonCircadianState + Sync)>,
}

struct ServiceState {
    installed: bool,
    loaded: bool,
    interval_seconds: f64,
    args: Vec<String>,
    latest: Option<Latest>,
}

#[derive(Debug, Clone)]
struct Latest {
    time: String,
    cct: f64,
    intensity: f64,
}

/// `getCircadianDashboardStatus`.
pub async fn get_circadian_dashboard_status<D: CurrentCctDeps>(
    deps: &StatusDeps<'_>,
    calc: &D,
) -> Result<Value, String> {
    let now = deps.now;
    let config = (deps.load_config)()?.unwrap_or_else(|| Arc::new(Config::default()));
    let daemon = daemon_circadian_settings(Some(&config)).map(|(enabled, interval_seconds)| {
        deps.daemon_circadian.map_or_else(
            || DaemonCircadianState {
                enabled,
                interval_seconds,
                ..DaemonCircadianState::default()
            },
            |state| state(),
        )
    });
    let service = match &daemon {
        Some(daemon) => ServiceState {
            installed: true,
            loaded: daemon.enabled,
            interval_seconds: daemon.interval_seconds,
            args: Vec::new(),
            latest: match (&daemon.last_run_at, &daemon.last_target) {
                (Some(time), Some(target)) => Some(Latest {
                    time: time.clone(),
                    cct: target.cct,
                    intensity: target.intensity,
                }),
                _ => None,
            },
        },
        None if deps.platform == Platform::Systemd => read_systemd_state(deps),
        None => read_launchd_state(deps),
    };
    let latest = service.latest.as_ref();
    let recent = latest.as_ref().is_some_and(|latest| {
        latest.time.parse::<Timestamp>().is_ok_and(|time| {
            let age = now.as_millisecond() - time.as_millisecond();
            (age as f64) <= js::max(service.interval_seconds * 3.0 * 1000.0, 180_000.0)
        })
    });
    let curve = option_value(&service.args, "--curve").or_else(|| config.default_curve.clone());
    let weather_configured =
        service.args.iter().any(|arg| arg == "--weather") || config.weather == Some(true);

    let mut service_json = Map::new();
    service_json.insert(
        "runner".into(),
        json!(if daemon.is_some() {
            "daemon"
        } else {
            "service"
        }),
    );
    service_json.insert("installed".into(), json!(service.installed));
    service_json.insert("loaded".into(), json!(service.loaded));
    service_json.insert("active".into(), json!(service.loaded));
    service_json.insert("healthy".into(), json!(service.loaded && recent));
    service_json.insert("intervalSeconds".into(), num(service.interval_seconds));
    if let Some(curve) = &curve {
        service_json.insert("curve".into(), json!(curve));
    }
    service_json.insert("weatherConfigured".into(), json!(weather_configured));
    if let Some(latest) = &latest {
        service_json.insert("lastRunAt".into(), json!(latest.time));
        service_json.insert(
            "lastTarget".into(),
            target_json(&crate::circadian_scheduler::CircadianTarget {
                cct: latest.cct,
                intensity: latest.intensity,
            }),
        );
    }
    if let Some(error) = daemon
        .as_ref()
        .and_then(|d| d.last_error.as_ref())
        .filter(|e| !e.is_empty())
    {
        service_json.insert("lastError".into(), json!(error));
    }

    let mut settings_json = Map::new();
    settings_json.insert("enabled".into(), json!(service.loaded));
    settings_json.insert("intervalSeconds".into(), num(service.interval_seconds));
    settings_json.insert(
        "curve".into(),
        json!(
            curve
                .clone()
                .unwrap_or_else(|| DEFAULT_CURVE.as_str().into())
        ),
    );
    settings_json.insert("weather".into(), json!(weather_configured));
    if let Some(lat) = config.latitude {
        settings_json.insert("latitude".into(), num(lat));
    }
    if let Some(lon) = config.longitude {
        settings_json.insert("longitude".into(), num(lon));
    }
    settings_json.insert(
        "cctMin".into(),
        num(config.cct_min.unwrap_or(cct_defaults::CCT_MIN_K)),
    );
    settings_json.insert(
        "cctMax".into(),
        num(config.cct_max.unwrap_or(cct_defaults::CCT_MAX_K)),
    );
    settings_json.insert(
        "extendCctBelowNative".into(),
        json!(config.extend_cct_below_native != Some(false)),
    );
    settings_json.insert(
        "extendCctAboveNative".into(),
        json!(config.extend_cct_above_native != Some(false)),
    );
    settings_json.insert(
        "intensityMin".into(),
        num(config
            .intensity_min
            .unwrap_or(cct_defaults::INTENSITY_MIN_PCT)),
    );
    settings_json.insert(
        "intensityMax".into(),
        num(config
            .intensity_max
            .unwrap_or(cct_defaults::INTENSITY_MAX_PCT)),
    );
    settings_json.insert(
        "circadianMaxByLight".into(),
        crate::js::normalize(Value::Object(
            config.circadian_max_by_light.clone().unwrap_or_default(),
        )),
    );
    settings_json.insert(
        "manualOverrideMinutes".into(),
        match config.manual_override_minutes() {
            None => Value::Null,
            Some(m) => num(m),
        },
    );

    let mut result = Map::new();
    result.insert("generatedAt".into(), json!(iso(now)));
    result.insert("service".into(), Value::Object(service_json));
    result.insert("settings".into(), Value::Object(settings_json));
    match calculations(deps, calc, &config, curve, weather_configured).await {
        Ok((current, schedule)) => {
            result.insert("current".into(), current);
            result.insert("schedule".into(), schedule);
        }
        Err(error) => {
            result.insert("calculationError".into(), json!(error));
        }
    }
    Ok(Value::Object(result))
}

async fn calculations<D: CurrentCctDeps>(
    deps: &StatusDeps<'_>,
    calc: &D,
    config: &Config,
    curve: Option<String>,
    weather: bool,
) -> Result<(Value, Value), String> {
    let now = deps.now;
    let settings = settings_from_config(Some(config));
    let current = calculate_current_cct(
        &CurrentCctOptions {
            time: Some(now),
            curve: curve.clone(),
            weather: Some(weather),
            ..CurrentCctOptions::default()
        },
        &settings,
        calc,
    )
    .await
    .map_err(|e| e.to_string())?;
    let clear = if current.weather_source == WeatherMode::None {
        None
    } else {
        Some(
            calculate_current_cct(
                &CurrentCctOptions {
                    lat: Some(current.lat),
                    lon: Some(current.lon),
                    time: Some(now),
                    curve: curve.clone(),
                    weather: Some(false),
                    ..CurrentCctOptions::default()
                },
                &settings,
                calc,
            )
            .await
            .map_err(|e| e.to_string())?,
        )
    };
    let weather_options = current.weather_options;
    let mut current_json = Map::new();
    current_json.insert("time".into(), json!(iso(now)));
    current_json.insert("cct".into(), num(current.result.cct));
    current_json.insert("intensity".into(), num(current.percent));
    current_json.insert("curve".into(), json!(current.curve_type.as_str()));
    current_json.insert(
        "weatherActive".into(),
        json!(current.weather_source != WeatherMode::None),
    );
    current_json.insert(
        "weatherSource".into(),
        json!(current.weather_source.as_str()),
    );
    if let Some(source) = &current.weather_data_source {
        current_json.insert("weatherDataSource".into(), json!(source));
    }
    if let Some(cloud) = weather_options.and_then(|w| w.cloud_cover) {
        current_json.insert("cloudCover".into(), num(cloud));
    }
    if let Some(precipitation) = weather_options.and_then(|w| w.precipitation) {
        current_json.insert("precipitation".into(), json!(precipitation.as_str()));
    }
    if let Some(clear) = &clear {
        let mut effect = Map::new();
        effect.insert(
            "cctDelta".into(),
            num(current.result.cct - clear.result.cct),
        );
        effect.insert(
            "intensityDelta".into(),
            num(js::round((current.percent - clear.percent) * 10.0) / 10.0),
        );
        if let (Some(a), Some(b)) = (current.result.light_output, clear.result.light_output) {
            effect.insert("sunlightLuxDelta".into(), num(js::round(a - b)));
        }
        current_json.insert("weatherEffect".into(), Value::Object(effect));
    }

    let start = now
        .to_zoned(deps.tz.clone())
        .start_of_day()
        .map_err(|e| e.to_string())?;
    let end = start
        .checked_add(1.day())
        .and_then(|z| z.start_of_day())
        .map_err(|e| e.to_string())?;
    let schedule = get_or_build_daily_schedule(
        &start,
        &end,
        deps.tz.iana_name().unwrap_or("UTC"),
        current.lat,
        current.lon,
        current.curve_type,
        weather_options,
        &settings,
        config.intensity_max.unwrap_or(100.0),
    )?;
    Ok((Value::Object(current_json), schedule))
}

fn read_launchd_state(deps: &StatusDeps<'_>) -> ServiceState {
    let plist_path = deps
        .home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"));
    let log_path = deps
        .home
        .join("Library")
        .join("Logs")
        .join("amaran-circadian-service.log");
    let plist = read_cached_text_file(&plist_path);
    let installed = plist.is_some();
    let plist_str = plist.as_deref().unwrap_or("");
    ServiceState {
        installed,
        loaded: installed && (deps.is_service_loaded)(),
        interval_seconds: plist_integer(plist_str, "StartInterval").unwrap_or(60.0),
        args: plist_program_arguments(plist_str),
        latest: read_cached_latest_target(&log_path),
    }
}

fn read_systemd_state(deps: &StatusDeps<'_>) -> ServiceState {
    let unit_dir = deps.home.join(".config").join("systemd").join("user");
    let service_path = unit_dir.join(SYSTEMD_SERVICE);
    let timer_path = unit_dir.join(SYSTEMD_TIMER);
    let log_path = deps
        .home
        .join(".config")
        .join("amaran-cli")
        .join("circadian.log");
    let service = read_cached_text_file(&service_path);
    let timer = read_cached_text_file(&timer_path);
    let installed = service.is_some() && timer.is_some();
    let latest = if !installed {
        None
    } else if log_path.exists() {
        read_cached_latest_target(&log_path)
    } else {
        (deps.read_systemd_log)()
            .ok()
            .and_then(|log| parse_latest_target(&log))
    };
    ServiceState {
        installed,
        loaded: installed && (deps.is_systemd_timer_active)(),
        interval_seconds: systemd_interval(timer.as_deref().unwrap_or("")).unwrap_or(60.0),
        args: systemd_arguments(service.as_deref().unwrap_or("")),
        latest,
    }
}

/// `/<key>ProgramArguments<\/key>\s*<array>(.*?)<\/array>/s` then every `<string>(.*?)</string>`.
fn plist_program_arguments(plist: &str) -> Vec<String> {
    let Some(at) = plist.find("<key>ProgramArguments</key>") else {
        return Vec::new();
    };
    let rest = plist[at + "<key>ProgramArguments</key>".len()..].trim_start();
    let Some(rest) = rest.strip_prefix("<array>") else {
        return Vec::new();
    };
    let block = &rest[..rest.find("</array>").unwrap_or(0)];
    let mut out = Vec::new();
    let mut remaining = block;
    while let Some(start) = remaining.find("<string>") {
        let after = &remaining[start + "<string>".len()..];
        let Some(end) = after.find("</string>") else {
            break;
        };
        out.push(after[..end].to_string());
        remaining = &after[end + "</string>".len()..];
    }
    out
}

/// `/^ExecStart=(.+)$/m` split on whitespace.
fn systemd_arguments(service: &str) -> Vec<String> {
    service
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))
        .filter(|command| !command.is_empty())
        .map(|command| command.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn plist_integer(plist: &str, key: &str) -> Option<f64> {
    let marker = format!("<key>{key}</key>");
    let at = plist.find(&marker)?;
    let rest = plist[at + marker.len()..]
        .trim_start()
        .strip_prefix("<integer>")?;
    let digits = &rest[..rest.find("</integer>")?];
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())?
}

fn systemd_interval(timer: &str) -> Option<f64> {
    timer.lines().find_map(|line| {
        let value = line.strip_prefix("OnUnitActiveSec=")?.strip_suffix('s')?;
        (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            .then(|| value.parse().ok())?
    })
}

fn option_value(args: &[String], option: &str) -> Option<String> {
    let index = args.iter().position(|arg| arg == option)?;
    args.get(index + 1).cloned()
}

/// The last `[<time>] Setting CCT to <cct>K at <percent>% for active lights` line.
fn parse_latest_target(log: &str) -> Option<Latest> {
    log.lines().rev().find_map(|line| {
        let rest = line.strip_prefix('[')?;
        let (time, rest) = rest.split_once(']')?;
        if time.is_empty() || !rest.starts_with(char::is_whitespace) {
            return None;
        }
        let rest = rest
            .trim_start()
            .strip_prefix("Setting CCT to ")?
            .strip_suffix("% for active lights")?;
        let (cct, percent) = rest.split_once("K at ")?;
        let digits = |s: &str, dot: bool| {
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || (dot && b == b'.'))
        };
        if !digits(cct, false) || !digits(percent, true) {
            return None;
        }
        Some(Latest {
            time: time.to_string(),
            cct: js::number_from_str(cct),
            intensity: js::number_from_str(percent),
        })
    })
}

/// The end of a log; right after a rotation the live log may not yet contain the last target,
/// so the previous generation is prepended.
pub fn read_tail(file: &Path) -> String {
    let current = read_file_tail(file, LOG_TAIL_BYTES);
    let mut previous = file.as_os_str().to_owned();
    previous.push(".1");
    let previous = PathBuf::from(previous);
    if current.len() as u64 >= LOG_TAIL_BYTES || !previous.exists() {
        return current;
    }
    read_file_tail(&previous, LOG_TAIL_BYTES - current.len() as u64) + &current
}

fn read_file_tail(file: &Path, maximum: u64) -> String {
    let read = || -> std::io::Result<String> {
        let mut handle = std::fs::File::open(file)?;
        let size = handle.metadata()?.len();
        let length = size.min(maximum);
        handle.seek(SeekFrom::Start(size - length))?;
        let mut buffer = Vec::with_capacity(length as usize);
        handle.take(length).read_to_end(&mut buffer)?;
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    };
    read().unwrap_or_default()
}

fn title_case_event(key: &str) -> String {
    let mut out = String::new();
    for (idx, ch) in key.chars().enumerate() {
        if idx == 0 {
            for upper in ch.to_uppercase() {
                out.push(upper);
            }
        } else if ch.is_uppercase() {
            out.push(' ');
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

fn event_code_and_category(key: &str) -> (&'static str, &'static str) {
    match key {
        "nightEnd" => ("NE", "night"),
        "nauticalDawn" => ("DN", "twilight"),
        "dawn" => ("DA", "twilight"),
        "sunrise" => ("SR", "sunrise"),
        "sunriseEnd" => ("SE", "sunrise"),
        "goldenHourEnd" => ("GE", "sunrise"),
        "solarNoon" => ("SN", "noon"),
        "goldenHour" => ("GH", "sunset"),
        "sunsetStart" => ("SB", "sunset"),
        "sunset" => ("SS", "sunset"),
        "dusk" => ("DU", "twilight"),
        "nauticalDusk" => ("ND", "twilight"),
        "night" => ("NI", "night"),
        "nadir" => ("NA", "night"),
        _ => ("", "other"),
    }
}

/// Computes the multi-curve circadian schedule table and astronomical sun events for the Web UI.
pub async fn get_circadian_schedule_table<D: CurrentCctDeps>(
    deps: &StatusDeps<'_>,
    calc: &D,
    query: &BTreeMap<String, String>,
) -> Result<Value, String> {
    let config = (deps.load_config)()?.unwrap_or_else(|| Arc::new(Config::default()));
    let settings = settings_from_config(Some(&config));
    let active_curve = config
        .default_curve
        .clone()
        .unwrap_or_else(|| DEFAULT_CURVE.as_str().to_owned());

    let interval_minutes: f64 = match query.get("interval").filter(|s| !s.is_empty()) {
        Some(raw) => {
            let parsed: f64 = raw
                .parse()
                .map_err(|_| "interval must be a number between 1 and 180".to_owned())?;
            if !(1.0..=180.0).contains(&parsed) {
                return Err("interval must be between 1 and 180 minutes".to_owned());
            }
            parsed
        }
        None => 30.0,
    };

    let date_param = query
        .get("date")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref d) = date_param
        && d.parse::<jiff::civil::Date>().is_err()
    {
        return Err("date must use YYYY-MM-DD format".to_owned());
    }

    let curves_param = query
        .get("curves")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("all")
        .to_owned();

    // Resolve weather mode: explicit cloudCover/precipitation -> simulated; weather=0 -> clear; else live when configured.
    let explicit_cloud = query
        .get("cloudCover")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let explicit_precip = query
        .get("precipitation")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let weather_flag = query.get("weather").map(|s| s.trim().to_ascii_lowercase());

    let mut cloud_cover: Option<CloudCoverInput> = None;
    let mut precipitation: Option<String> = None;
    let mut weather_mode = "clear";
    let mut effective_cloud: Option<f64> = None;
    let mut effective_precip: Option<String> = None;

    if explicit_cloud.is_some() || explicit_precip.is_some() {
        weather_mode = "simulated";
        if let Some(raw) = explicit_cloud {
            let parsed: f64 = raw.trim_end_matches('%').parse().map_err(|_| {
                "cloudCover must be a number between 0 and 1 (or 0-100%)".to_owned()
            })?;
            let normalized = if raw.ends_with('%') || parsed > 1.0 {
                (parsed / 100.0).clamp(0.0, 1.0)
            } else {
                parsed.clamp(0.0, 1.0)
            };
            cloud_cover = Some(CloudCoverInput::Number(normalized));
            effective_cloud = Some(normalized);
        }
        if let Some(raw) = explicit_precip {
            let norm = raw.to_ascii_lowercase();
            if !matches!(norm.as_str(), "none" | "drizzle" | "rain" | "snow") {
                return Err("precipitation must be none, drizzle, rain, or snow".to_owned());
            }
            precipitation = Some(norm.clone());
            effective_precip = Some(norm);
        }
    } else {
        let want_live = match weather_flag.as_deref() {
            Some("0" | "false") => false,
            Some("1" | "true") => true,
            _ => config.weather == Some(true),
        };
        if want_live
            && let Ok(current) = calculate_current_cct(
                &CurrentCctOptions {
                    time: Some(deps.now),
                    curve: Some(active_curve.clone()),
                    weather: Some(true),
                    ..CurrentCctOptions::default()
                },
                &settings,
                calc,
            )
            .await
            && let Some(opts) = current.weather_options
        {
            weather_mode = "live";
            if let Some(c) = opts.cloud_cover {
                cloud_cover = Some(CloudCoverInput::Number(c));
                effective_cloud = Some(c);
            }
            if let Some(p) = opts.precipitation {
                precipitation = Some(p.as_str().to_owned());
                effective_precip = Some(p.as_str().to_owned());
            }
        }
    }

    // Build uncapped schedule (intensityMax = 100) so we can display both natural and capped intensities.
    let mut uncapped_settings = settings.clone();
    uncapped_settings.intensity_max = Some(100.0);

    let schedule = make_schedule(
        &MakeScheduleOptions {
            date: date_param.clone(),
            interval_minutes: Some(interval_minutes),
            curves: Some(curves_param),
            include_special_times: Some(true),
            cloud_cover,
            precipitation,
            ..MakeScheduleOptions::default()
        },
        &uncapped_settings,
        calc,
        &deps.tz,
    )
    .await
    .map_err(|e| e.to_string())?;

    let intensity_min = config
        .intensity_min
        .unwrap_or(cct_defaults::INTENSITY_MIN_PCT);
    let intensity_limit = config
        .intensity_max
        .unwrap_or(cct_defaults::INTENSITY_MAX_PCT);

    let mut sun_times: Vec<(i64, TableSunTime)> = SPECIAL_TIMES
        .iter()
        .map(|(k, _)| *k)
        .chain(std::iter::once("nadir"))
        .filter_map(|key| {
            let ts = schedule.times.get(key)?;
            let (code, category) = event_code_and_category(key);
            Some((
                ts.as_millisecond(),
                TableSunTime {
                    key,
                    code,
                    label: title_case_event(key),
                    category,
                    time: iso(ts),
                },
            ))
        })
        .collect();
    sun_times.sort_by_key(|(ms, _)| *ms);
    let sun_times: Vec<TableSunTime> = sun_times.into_iter().map(|(_, v)| v).collect();

    let curves: Vec<TableCurve> = schedule
        .curves
        .iter()
        .map(|c| TableCurve {
            id: c.as_str(),
            short_name: c.short_name(),
            label: c.full_name(),
        })
        .collect();

    let rows: Vec<TableRow> = schedule
        .points
        .iter()
        .map(|point| {
            let mut values = Vec::with_capacity(schedule.curves.len());
            for curve in &schedule.curves {
                if let Some(val) = point.values.get(curve) {
                    let natural_pct = (val.intensity / 10.0 * 10.0).round() / 10.0;
                    let applied_pct =
                        (natural_pct.clamp(intensity_min, intensity_limit) * 10.0).round() / 10.0;
                    values.push((
                        curve.as_str(),
                        TableCurveValue {
                            cct: val.cct.round() as i64,
                            intensity: JsNum(natural_pct),
                            applied_intensity: JsNum(applied_pct),
                            light_output: val.light_output.map(|lux| JsNum(lux.round())),
                        },
                    ));
                }
            }
            let event_key = point.event_name;
            let (event_code, event_label, event_category) = match event_key {
                Some(k) => {
                    let (code, category) = event_code_and_category(k);
                    (Some(code), Some(title_case_event(k)), Some(category))
                }
                None => (None, None, None),
            };
            TableRow {
                time: iso(point.time),
                is_special: point.is_special,
                values: OrderedCurveValues(values),
                event_key,
                event_code,
                event_label,
                event_category,
            }
        })
        .collect();

    let date_label =
        date_param.unwrap_or_else(|| schedule.date.to_zoned(deps.tz.clone()).date().to_string());

    let payload = ScheduleTablePayload {
        date: date_label,
        time_zone: deps.tz.iana_name().unwrap_or("UTC"),
        location: TableLocation {
            label: format_location(schedule.lat, schedule.lon, &schedule.source, false),
            source: &schedule.source,
        },
        interval_minutes: JsNum(interval_minutes),
        active_curve: &active_curve,
        intensity_min: JsNum(intensity_min),
        intensity_limit: JsNum(intensity_limit),
        weather: TableWeather {
            active: weather_mode != "clear",
            mode: weather_mode,
            cloud_cover: effective_cloud,
            precipitation: effective_precip,
        },
        sun_times,
        curves,
        rows,
    };
    serde_json::to_value(payload).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_last_target_from_a_service_log() {
        let log = "[2026-12-07T06:00:00.000Z] Setting CCT to 3200K at 40% for active lights\n\
                   [2026-12-07T06:01:00.000Z] Setting CCT to 3300K at 41.5% for active lights\n\
                   [2026-12-07T06:02:00.000Z] Circadian lighting service started\n";
        let latest = parse_latest_target(log).unwrap();
        assert_eq!(latest.time, "2026-12-07T06:01:00.000Z");
        assert_eq!((latest.cct, latest.intensity), (3300.0, 41.5));
        assert!(parse_latest_target("Setting CCT to 3200K at 40% for active lights").is_none());
    }

    #[test]
    fn reads_service_arguments() {
        let plist = "<key>ProgramArguments</key>\n<array><string>node</string><string>--curve</string><string>physics</string></array><key>StartInterval</key> <integer>120</integer>";
        assert_eq!(
            plist_program_arguments(plist),
            ["node", "--curve", "physics"]
        );
        assert_eq!(plist_integer(plist, "StartInterval"), Some(120.0));
        assert_eq!(
            systemd_arguments("[Service]\nExecStart=/bin/amaran-cli  auto-cct --weather\n"),
            ["/bin/amaran-cli", "auto-cct", "--weather"]
        );
        assert_eq!(
            systemd_interval("[Timer]\nOnUnitActiveSec=90s\n"),
            Some(90.0)
        );
    }
}
