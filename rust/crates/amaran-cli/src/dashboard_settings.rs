//! Circadian settings changed from the dashboard (port of
//! `daylightSimulation/dashboardSettings.ts`): validates the update, saves it to the config and,
//! unless the BLE daemon runs the circadian loop itself, rewrites and reloads the installed
//! launchd agent or systemd timer.

use std::path::{Path, PathBuf};

use amaran_circadian::parse_curve_type;
use serde_json::{Map, Value};

use crate::config::{Config, validate};
use crate::service::{LAUNCHD_LABEL, Platform, SYSTEMD_SERVICE, SYSTEMD_TIMER, escape_xml_text};

/// Where the settings go and how services are controlled. Platforms other than launchd/systemd
/// (`platform: None`, e.g. Windows) only save the config.
pub struct SettingsDeps<'a> {
    pub home: PathBuf,
    pub platform: Option<Platform>,
    pub load_config: &'a dyn Fn() -> Option<Config>,
    pub save_config: &'a mut dyn FnMut(Config) -> Result<(), String>,
    pub run_launchctl: &'a dyn Fn(&[String]) -> Result<(), String>,
    pub is_service_loaded: &'a dyn Fn() -> bool,
    pub run_systemctl: &'a dyn Fn(&[String]) -> Result<(), String>,
    pub is_systemd_timer_active: &'a dyn Fn() -> bool,
    /// Known fixture keys for `circadianMaxByLight`; `None` accepts any key.
    pub fixture_keys: Option<Vec<String>>,
}

/// A validated `CircadianSettingsSchema` value.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CircadianSettingsUpdate {
    pub enabled: Option<bool>,
    pub interval_seconds: Option<f64>,
    pub curve: Option<String>,
    /// The remaining config fields, as given (`latitude`/`longitude` may be `null` = automatic).
    pub fields: Map<String, Value>,
    pub circadian_max_by_light: Option<Map<String, Value>>,
}

fn issue(path: &str, message: &str) -> String {
    serde_json::to_string_pretty(&serde_json::json!([{ "path": [path], "message": message }]))
        .unwrap_or_else(|_| message.to_string())
}

fn number_in(value: &Value, key: &str, min: f64, max: f64, int: bool) -> Result<f64, String> {
    let Some(n) = value.as_f64() else {
        return Err(issue(key, "Expected number"));
    };
    if int && n.fract() != 0.0 {
        return Err(issue(key, "Expected integer, received float"));
    }
    if n < min {
        return Err(issue(
            key,
            &format!("Number must be greater than or equal to {min}"),
        ));
    }
    if n > max {
        return Err(issue(
            key,
            &format!("Number must be less than or equal to {max}"),
        ));
    }
    Ok(n)
}

/// `CircadianSettingsSchema.parse` (strict: unknown keys are rejected).
pub fn parse_update(value: &Value) -> Result<CircadianSettingsUpdate, String> {
    let Some(map) = value.as_object() else {
        return Err(issue("", "Expected object"));
    };
    let mut update = CircadianSettingsUpdate::default();
    for (key, v) in map {
        match key.as_str() {
            "enabled" => {
                update.enabled = Some(v.as_bool().ok_or_else(|| issue(key, "Expected boolean"))?)
            }
            "intervalSeconds" => {
                update.interval_seconds = Some(number_in(v, key, 10.0, 86400.0, true)?)
            }
            "curve" => {
                let curve = v
                    .as_str()
                    .map(str::trim)
                    .ok_or_else(|| issue(key, "Expected string"))?;
                if curve.is_empty() {
                    return Err(issue(key, "String must contain at least 1 character(s)"));
                }
                update.curve = Some(curve.to_string());
            }
            "weather" | "extendCctBelowNative" | "extendCctAboveNative" => {
                v.as_bool().ok_or_else(|| issue(key, "Expected boolean"))?;
                update.fields.insert(key.clone(), v.clone());
            }
            "latitude" | "longitude" => {
                if !v.is_null() {
                    let limit = if key == "latitude" { 90.0 } else { 180.0 };
                    number_in(v, key, -limit, limit, false)?;
                }
                update.fields.insert(key.clone(), v.clone());
            }
            "cctMin" | "cctMax" => {
                number_in(v, key, 1000.0, 20000.0, false)?;
                update.fields.insert(key.clone(), v.clone());
            }
            "intensityMin" | "intensityMax" => {
                number_in(v, key, 0.0, 100.0, false)?;
                update.fields.insert(key.clone(), v.clone());
            }
            "circadianMaxByLight" => {
                let caps = v.as_object().ok_or_else(|| issue(key, "Expected object"))?;
                for (light, cap) in caps {
                    if light.trim().is_empty() {
                        return Err(issue(key, "String must contain at least 1 character(s)"));
                    }
                    number_in(cap, key, 0.0, 100.0, true)?;
                }
                update.circadian_max_by_light = Some(caps.clone());
            }
            "manualOverrideMinutes" => {
                if !v.is_null() {
                    number_in(
                        v,
                        key,
                        0.0,
                        amaran_ble::controller::MAX_OVERRIDE_MINUTES,
                        false,
                    )?;
                }
                update
                    .fields
                    .insert("circadianManualOverrideMinutes".into(), v.clone());
            }
            other => {
                return Err(issue(
                    "",
                    &format!("Unrecognized key(s) in object: '{other}'"),
                ));
            }
        }
    }
    Ok(update)
}

/// `updateCircadianDashboardSettings`.
pub fn update_circadian_dashboard_settings(
    value: &Value,
    deps: &mut SettingsDeps<'_>,
) -> Result<(), String> {
    let update = parse_update(value)?;
    let current = (deps.load_config)().unwrap_or_default();
    let current_json = current.to_json();
    let mut config = current_json.as_object().cloned().unwrap_or_default();

    if let Some(caps) = &update.circadian_max_by_light {
        if let Some(keys) = &deps.fixture_keys
            && let Some(unknown) = caps.keys().find(|k| !keys.contains(k))
        {
            return Err(format!("Unknown circadian fixture: {unknown}"));
        }
        let mut merged = current.circadian_max_by_light.clone().unwrap_or_default();
        for (k, v) in caps {
            merged.insert(k.clone(), v.clone());
        }
        config.insert("circadianMaxByLight".into(), Value::Object(merged));
    }
    if let Some(curve) = &update.curve {
        let parsed = parse_curve_type(curve).map_err(|e| e.to_string())?;
        config.insert("defaultCurve".into(), Value::String(parsed.as_str().into()));
    }
    for (key, v) in &update.fields {
        if (key == "latitude" || key == "longitude") && v.is_null() {
            config.remove(key);
        } else {
            config.insert(key.clone(), v.clone());
        }
    }
    let has = |k: &str| config.get(k).is_some_and(Value::is_number);
    if has("latitude") != has("longitude") {
        return Err("Latitude and longitude must both be set or both be automatic".into());
    }
    let daemon = current.circadian_daemon;
    if let Some(daemon) = &daemon {
        // The BLE daemon runs the loop: keep its on/off and interval in the config, which it re-reads every run.
        let mut runner = serde_json::to_value(daemon)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if let Some(enabled) = update.enabled {
            runner.insert("enabled".into(), Value::Bool(enabled));
        }
        if let Some(interval) = update.interval_seconds {
            runner.insert("intervalSeconds".into(), crate::js::num(interval));
        }
        config.insert("circadianDaemon".into(), Value::Object(runner));
    }
    let validated = validate(&Value::Object(config.clone())).map_err(|e| e.to_string())?;
    let saved = Config::from_validated(validated).map_err(|e| e.to_string())?;
    (deps.save_config)(saved)?;
    if daemon.is_some() {
        return Ok(());
    }

    let curve = config
        .get("defaultCurve")
        .and_then(Value::as_str)
        .unwrap_or("cie-daylight")
        .to_string();
    match deps.platform {
        Some(Platform::Systemd) => update_systemd(&update, &curve, deps),
        Some(Platform::Launchd) => update_launchd(&update, &curve, deps),
        Some(Platform::Unsupported) | None => Ok(()),
    }
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// Replaces the text after `prefix` (up to the next `<`) at its first occurrence.
fn replace_plist_value(
    source: &str,
    prefix_parts: &[&str],
    value: &str,
    digits_only: bool,
) -> String {
    // Find the first occurrence of the prefix parts separated only by whitespace.
    let mut search = 0;
    while let Some(found) = source[search..].find(prefix_parts[0]) {
        let start = search + found;
        let mut pos = start + prefix_parts[0].len();
        let mut ok = true;
        for part in &prefix_parts[1..] {
            let rest = &source[pos..];
            let trimmed = rest.trim_start();
            pos += rest.len() - trimmed.len();
            if trimmed.starts_with(part) {
                pos += part.len();
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            let rest = &source[pos..];
            let end = rest.find('<').unwrap_or(rest.len());
            let old = &rest[..end];
            if digits_only && (old.is_empty() || !old.bytes().all(|b| b.is_ascii_digit())) {
                search = start + 1;
                continue;
            }
            return format!("{}{}{}", &source[..pos], value, &rest[end..]);
        }
        search = start + 1;
    }
    source.to_string()
}

fn plist_integer(source: &str, key: &str) -> Option<f64> {
    let start = source.find(&format!("<key>{key}</key>"))?;
    let rest = source[start..].split_once("</key>")?.1.trim_start();
    let rest = rest.strip_prefix("<integer>")?;
    let digits = &rest[..rest.find("</integer>")?];
    digits.parse().ok()
}

fn update_launchd(
    update: &CircadianSettingsUpdate,
    curve: &str,
    deps: &mut SettingsDeps<'_>,
) -> Result<(), String> {
    let plist_path = deps
        .home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"));
    if !plist_path.exists() {
        return Ok(());
    }
    let plist = std::fs::read_to_string(&plist_path).map_err(|e| e.to_string())?;
    let interval = update
        .interval_seconds
        .or_else(|| plist_integer(&plist, "StartInterval"))
        .unwrap_or(60.0);
    let next = replace_plist_value(
        &plist,
        &["<string>--curve</string>", "<string>"],
        &escape_xml_text(curve),
        false,
    );
    let next = replace_plist_value(
        &next,
        &["<key>StartInterval</key>", "<integer>"],
        &crate::js::fmt_num(interval),
        true,
    );
    let changed = next != plist;
    if changed {
        std::fs::write(&plist_path, &next).map_err(|e| e.to_string())?;
    }
    let loaded = (deps.is_service_loaded)();
    let enabled = update.enabled.unwrap_or(loaded);
    let path = plist_path.display().to_string();
    if loaded && !enabled {
        (deps.run_launchctl)(&args(&["unload", "-w", &path]))?;
    } else if loaded && changed {
        (deps.run_launchctl)(&args(&["unload", &path]))?;
    }
    if enabled && !loaded {
        (deps.run_launchctl)(&args(&["load", "-w", &path]))?;
    } else if enabled && changed {
        (deps.run_launchctl)(&args(&["load", &path]))?;
    }
    Ok(())
}

fn systemd_interval(timer: &str) -> Option<f64> {
    timer.lines().find_map(|l| {
        let v = l.strip_prefix("OnUnitActiveSec=")?.strip_suffix('s')?;
        (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())).then(|| v.parse().ok())?
    })
}

fn update_systemd(
    update: &CircadianSettingsUpdate,
    curve: &str,
    deps: &mut SettingsDeps<'_>,
) -> Result<(), String> {
    let dir: &Path = &deps.home.join(".config").join("systemd").join("user");
    let service_path = dir.join(SYSTEMD_SERVICE);
    let timer_path = dir.join(SYSTEMD_TIMER);
    if !service_path.exists() || !timer_path.exists() {
        return Ok(());
    }
    let service = std::fs::read_to_string(&service_path).map_err(|e| e.to_string())?;
    let timer = std::fs::read_to_string(&timer_path).map_err(|e| e.to_string())?;
    let interval = update
        .interval_seconds
        .or_else(|| systemd_interval(&timer))
        .unwrap_or(60.0);

    // `service.replace(/(--curve\s+)\S+/, '$1<curve>')`
    let next_service = match service.find("--curve") {
        Some(at) => {
            let after = &service[at + "--curve".len()..];
            let ws = after.len() - after.trim_start().len();
            if ws == 0 || after.trim_start().is_empty() {
                service.clone()
            } else {
                let value_start = at + "--curve".len() + ws;
                let rest = &service[value_start..];
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                format!("{}{}{}", &service[..value_start], curve, &rest[end..])
            }
        }
        None => service.clone(),
    };
    let mut replaced_boot = false;
    let mut replaced_interval = false;
    let next_timer: String = timer
        .split_inclusive('\n')
        .map(|line| {
            if !replaced_boot && line.starts_with("OnBootSec=") {
                replaced_boot = true;
                return format!("OnActiveSec={}", &line["OnBootSec=".len()..]);
            }
            if !replaced_interval
                && line.starts_with("OnUnitActiveSec=")
                && line.trim_end().len() > "OnUnitActiveSec=".len()
            {
                replaced_interval = true;
                let newline = if line.ends_with('\n') { "\n" } else { "" };
                return format!("OnUnitActiveSec={}s{newline}", crate::js::fmt_num(interval));
            }
            line.to_string()
        })
        .collect();
    let changed = next_service != service || next_timer != timer;
    if next_service != service {
        std::fs::write(&service_path, &next_service).map_err(|e| e.to_string())?;
    }
    if next_timer != timer {
        std::fs::write(&timer_path, &next_timer).map_err(|e| e.to_string())?;
    }
    let active = (deps.is_systemd_timer_active)();
    let enabled = update.enabled.unwrap_or(active);
    if changed {
        (deps.run_systemctl)(&args(&["daemon-reload"]))?;
    }
    if active && !enabled {
        (deps.run_systemctl)(&args(&["disable", "--now", SYSTEMD_TIMER]))?;
    } else if enabled && !active {
        (deps.run_systemctl)(&args(&["enable", "--now", SYSTEMD_TIMER]))?;
    } else if enabled && changed {
        (deps.run_systemctl)(&args(&["restart", SYSTEMD_TIMER]))?;
    }
    Ok(())
}
