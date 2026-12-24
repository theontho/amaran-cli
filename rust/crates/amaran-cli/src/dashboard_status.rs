//! `GET /dashboard/circadian` (port of `daylightSimulation/dashboardStatus.ts`): the circadian
//! runner's state, the settings, the current target and today's schedule.
//!
//! The runner is the BLE daemon's own scheduler when `circadianDaemon` is configured (`runner:
//! "daemon"`), otherwise the installed launchd agent or systemd timer (`runner: "service"`),
//! whose last target is read from its log.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use amaran_circadian::constants::{DEFAULT_CURVE, SPECIAL_TIMES, cct_defaults};
use amaran_circadian::js;
use amaran_circadian::{
    CloudCoverInput, CurrentCctDeps, CurrentCctOptions, MakeScheduleOptions, WeatherMode,
    calculate_current_cct, format_location, make_schedule,
};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde_json::{Map, Value, json};

use crate::circadian::settings_from_config;
use crate::circadian_scheduler::{DaemonCircadianState, daemon_circadian_settings, target_json};
use crate::config::Config;
use crate::console::iso;
use crate::js::num;
use crate::service::{LAUNCHD_LABEL, Platform, SYSTEMD_SERVICE, SYSTEMD_TIMER};

const LOG_TAIL_BYTES: u64 = 256 * 1024;

/// Inputs of [`get_circadian_dashboard_status`] (`CircadianDashboardDeps`).
pub struct StatusDeps<'a> {
    pub home: PathBuf,
    pub now: Timestamp,
    /// The local zone for today's schedule.
    pub tz: TimeZone,
    pub platform: Platform,
    pub load_config: &'a (dyn Fn() -> Result<Option<Config>, String> + Sync),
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
    log: String,
}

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
    let config = (deps.load_config)()?.unwrap_or_default();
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
            log: String::new(),
        },
        None if deps.platform == Platform::Systemd => read_systemd_state(deps),
        None => read_launchd_state(deps),
    };
    let latest = match &daemon {
        Some(daemon) => match (&daemon.last_run_at, &daemon.last_target) {
            (Some(time), Some(target)) => Some(Latest {
                time: time.clone(),
                cct: target.cct,
                intensity: target.intensity,
            }),
            _ => None,
        },
        None => parse_latest_target(&service.log),
    };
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

    let interval_minutes = 15;
    let start = now
        .to_zoned(deps.tz.clone())
        .start_of_day()
        .map_err(|e| e.to_string())?;
    let end = start
        .checked_add(1.day())
        .and_then(|z| z.start_of_day())
        .map_err(|e| e.to_string())?;
    let mut uncapped = settings.clone();
    uncapped.intensity_max = Some(100.0);
    let mut points = Vec::new();
    let mut time = start.timestamp();
    while time <= end.timestamp() {
        let options = CurrentCctOptions {
            lat: Some(current.lat),
            lon: Some(current.lon),
            time: Some(time),
            curve: curve.clone(),
            weather: Some(false),
            cloud_cover: weather_options
                .and_then(|w| w.cloud_cover)
                .map(CloudCoverInput::Number),
            precipitation: weather_options.and_then(|w| w.precipitation),
            ..CurrentCctOptions::default()
        };
        let natural = calculate_current_cct(&options, &uncapped, calc)
            .await
            .map_err(|e| e.to_string())?;
        let applied = calculate_current_cct(&options, &settings, calc)
            .await
            .map_err(|e| e.to_string())?;
        let mut point = Map::new();
        point.insert("time".into(), json!(iso(time)));
        point.insert("cct".into(), num(natural.result.cct));
        point.insert("intensity".into(), num(natural.percent));
        point.insert("appliedIntensity".into(), num(applied.percent));
        if let Some(output) = natural.result.light_output {
            point.insert("lightOutput".into(), num(output));
            point.insert("sunlightLux".into(), num(output));
        }
        if let Some(capacity) = natural.effective_max_lux {
            point.insert("systemCapacityLux".into(), num(capacity));
        }
        points.push(Value::Object(point));
        time = time
            .checked_add(jiff::SignedDuration::from_mins(interval_minutes))
            .map_err(|e| e.to_string())?;
    }
    let schedule = json!({
        "date": start.strftime("%Y-%m-%d").to_string(),
        "timeZone": deps.tz.iana_name().unwrap_or("UTC"),
        "intervalMinutes": interval_minutes,
        "intensityLimit": num(config.intensity_max.unwrap_or(100.0)),
        "points": points,
    });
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
    let installed = plist_path.exists();
    let plist = if installed {
        std::fs::read_to_string(&plist_path).unwrap_or_default()
    } else {
        String::new()
    };
    ServiceState {
        installed,
        loaded: installed && (deps.is_service_loaded)(),
        interval_seconds: plist_integer(&plist, "StartInterval").unwrap_or(60.0),
        args: plist_program_arguments(&plist),
        log: if log_path.exists() {
            read_tail(&log_path)
        } else {
            String::new()
        },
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
    let installed = service_path.exists() && timer_path.exists();
    let read = |path: &Path| {
        if installed {
            std::fs::read_to_string(path).unwrap_or_default()
        } else {
            String::new()
        }
    };
    let service = read(&service_path);
    let timer = read(&timer_path);
    let log = if !installed {
        String::new()
    } else if log_path.exists() {
        read_tail(&log_path)
    } else {
        (deps.read_systemd_log)().unwrap_or_default()
    };
    ServiceState {
        installed,
        loaded: installed && (deps.is_systemd_timer_active)(),
        interval_seconds: systemd_interval(&timer).unwrap_or(60.0),
        args: systemd_arguments(&service),
        log,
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
    let config = (deps.load_config)()?.unwrap_or_default();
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

    let mut sun_times: Vec<(i64, Value)> = SPECIAL_TIMES
        .iter()
        .map(|(k, _)| *k)
        .chain(std::iter::once("nadir"))
        .filter_map(|key| {
            let ts = schedule.times.get(key)?;
            let (code, category) = event_code_and_category(key);
            Some((
                ts.as_millisecond(),
                json!({
                    "key": key,
                    "code": code,
                    "label": title_case_event(key),
                    "category": category,
                    "time": iso(ts),
                }),
            ))
        })
        .collect();
    sun_times.sort_by_key(|(ms, _)| *ms);
    let sun_times_json: Vec<Value> = sun_times.into_iter().map(|(_, v)| v).collect();

    let curves_json: Vec<Value> = schedule
        .curves
        .iter()
        .map(|c| {
            json!({
                "id": c.as_str(),
                "shortName": c.short_name(),
                "label": c.full_name(),
            })
        })
        .collect();

    let rows_json: Vec<Value> = schedule
        .points
        .iter()
        .map(|point| {
            let mut values = Map::new();
            for curve in &schedule.curves {
                if let Some(val) = point.values.get(curve) {
                    let natural_pct = (val.intensity / 10.0 * 10.0).round() / 10.0;
                    let applied_pct =
                        (natural_pct.clamp(intensity_min, intensity_limit) * 10.0).round() / 10.0;
                    let mut entry = json!({
                        "cct": val.cct.round() as i64,
                        "intensity": num(natural_pct),
                        "appliedIntensity": num(applied_pct),
                    });
                    if let Some(lux) = val.light_output {
                        entry["lightOutput"] = num(lux.round());
                    }
                    values.insert(curve.as_str().to_owned(), entry);
                }
            }
            let event_key = point.event_name;
            let (event_code, event_category) =
                event_key.map(event_code_and_category).unwrap_or(("", ""));
            let mut row = json!({
                "time": iso(point.time),
                "isSpecial": point.is_special,
                "values": Value::Object(values),
            });
            if let Some(k) = event_key {
                row["eventKey"] = json!(k);
                row["eventCode"] = json!(event_code);
                row["eventLabel"] = json!(title_case_event(k));
                row["eventCategory"] = json!(event_category);
            }
            row
        })
        .collect();

    let date_label =
        date_param.unwrap_or_else(|| schedule.date.to_zoned(deps.tz.clone()).date().to_string());

    Ok(json!({
        "date": date_label,
        "timeZone": deps.tz.iana_name().unwrap_or("UTC"),
        "location": {
            "label": format_location(schedule.lat, schedule.lon, &schedule.source, false),
            "source": schedule.source,
        },
        "intervalMinutes": num(interval_minutes),
        "activeCurve": active_curve,
        "intensityMin": num(intensity_min),
        "intensityLimit": num(intensity_limit),
        "weather": {
            "active": weather_mode != "clear",
            "mode": weather_mode,
            "cloudCover": effective_cloud,
            "precipitation": effective_precip,
        },
        "sunTimes": sun_times_json,
        "curves": curves_json,
        "rows": rows_json,
    }))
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
