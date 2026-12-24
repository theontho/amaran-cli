//! `config` (port of `src/commands/deviceControl/config.ts` and `saveCliConfig` in `cli.ts`).

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::exit_with;
use crate::cli::ConfigArgs;
use crate::config::{
    CircadianDaemon, Config, config_path, config_read_path, format_coordinate, load_config,
    parse_boolean_string, parse_curve_type, parse_max_lux_map, parse_strict_integer,
    parse_strict_number, save_config,
};
use crate::js::{self, fmt_num};
use crate::style::{blue, gray, green, red};

fn has_set_options(o: &ConfigArgs) -> bool {
    o.backend.is_some()
        || o.url.is_some()
        || o.ble_url.is_some()
        || o.ble_api_key.is_some()
        || o.client_id.is_some()
        || o.debug.is_some()
        || o.lat.is_some()
        || o.lon.is_some()
        || o.cct_min.is_some()
        || o.cct_max.is_some()
        || o.intensity_min.is_some()
        || o.intensity_max.is_some()
        || o.circadian_service_max.is_some()
        || o.circadian_runner.is_some()
        || o.circadian_interval.is_some()
        || o.default_curve.is_some()
        || o.auto_start_app.is_some()
        || o.max_lux.is_some()
        || o.weather.is_some()
}

fn or_exit<T>(result: Result<T, String>) -> T {
    result.unwrap_or_else(|message| exit_with(&message))
}

fn show(privacy_off: bool, json_only: bool) -> Result<()> {
    let config = load_config()?.unwrap_or_default();
    let read_path = config_read_path();
    let write_path = config_path();
    let mut display = config.to_json();
    if let Value::Object(map) = &mut display {
        for key in ["latitude", "longitude"] {
            if let Some(coord) = map.get(key).and_then(Value::as_f64) {
                map.insert(key.into(), json!(format_coordinate(coord, privacy_off)));
            }
        }
    }
    if json_only {
        println!("{}", js::stringify_pretty(Some(&display)));
        return Ok(());
    }
    println!("{}", blue("Current configuration:"));
    let shown = read_path.clone().unwrap_or_else(|| write_path.clone());
    println!("{}", gray(&format!("Config path: {}", shown.display())));
    let non_empty = display.as_object().is_some_and(|m| !m.is_empty());
    if read_path.as_ref().is_some_and(|p| *p != write_path) && non_empty {
        println!(
            "{}",
            gray(&format!(
                "Run any config update to migrate this file to {}.",
                write_path.display()
            ))
        );
    }
    println!("{}", js::stringify_pretty(Some(&display)));
    Ok(())
}

pub fn run(o: ConfigArgs) -> Result<()> {
    if o.show || !has_set_options(&o) {
        return show(o.privacy_off, o.json);
    }

    let mut config: Config = load_config()?.unwrap_or_default();
    let mut changes: Vec<String> = Vec::new();

    if let Some(backend) = &o.backend {
        let backend = backend.trim().to_lowercase();
        if !matches!(backend.as_str(), "ble" | "desktop" | "websocket") {
            exit_with("Backend must be \"ble\" or \"desktop\" (\"websocket\" remains an alias)");
        }
        changes.push(format!("Backend: {backend}"));
        config.backend = Some(backend);
    }
    if let Some(url) = o.url.as_ref().filter(|u| !u.is_empty()) {
        config.ws_url = Some(url.clone());
        changes.push(format!("WebSocket URL: {url}"));
    }
    if let Some(url) = o.ble_url.as_ref().filter(|u| !u.is_empty()) {
        config.ble_url = Some(url.clone());
        changes.push(format!("BLE HTTP URL: {url}"));
    }
    if let Some(key) = &o.ble_api_key {
        config.ble_api_key = Some(key.clone());
        changes.push("BLE HTTP API key: configured".into());
    }
    if let Some(id) = o.client_id.as_ref().filter(|c| !c.is_empty()) {
        config.client_id = Some(id.clone());
        changes.push(format!("Client ID: {id}"));
    }
    if let Some(debug) = &o.debug {
        let value = or_exit(parse_boolean_string(debug, "debug"));
        config.debug = Some(value);
        changes.push(format!(
            "Debug mode: {}",
            if value { "enabled" } else { "disabled" }
        ));
    }
    if let Some(lat) = &o.lat {
        let lat = or_exit(parse_strict_number(lat, "Latitude"));
        if lat.is_nan() || !(-90.0..=90.0).contains(&lat) {
            exit_with("Latitude must be between -90 and 90");
        }
        config.latitude = Some(lat);
        changes.push(format!("Latitude: {}", fmt_num(lat)));
    }
    if let Some(lon) = &o.lon {
        let lon = or_exit(parse_strict_number(lon, "Longitude"));
        if lon.is_nan() || !(-180.0..=180.0).contains(&lon) {
            exit_with("Longitude must be between -180 and 180");
        }
        config.longitude = Some(lon);
        changes.push(format!("Longitude: {}", fmt_num(lon)));
    }

    let clamp = |v: f64, lo: f64, hi: f64| v.max(lo).min(hi);
    if let Some(v) = &o.cct_min {
        let k = clamp(or_exit(parse_strict_integer(v, "cct-min")), 1000.0, 20000.0);
        config.cct_min = Some(k);
        changes.push(format!("CCT minimum: {}K", fmt_num(k)));
    }
    if let Some(v) = &o.cct_max {
        let k = clamp(or_exit(parse_strict_integer(v, "cct-max")), 1000.0, 20000.0);
        config.cct_max = Some(k);
        changes.push(format!("CCT maximum: {}K", fmt_num(k)));
    }
    if let Some(v) = &o.intensity_min {
        let p = clamp(or_exit(parse_strict_number(v, "intensity-min")), 0.0, 100.0);
        config.intensity_min = Some(p);
        changes.push(format!("Intensity minimum: {}%", fmt_num(p)));
    }
    if let Some(v) = &o.intensity_max {
        let p = clamp(or_exit(parse_strict_number(v, "intensity-max")), 0.0, 100.0);
        config.intensity_max = Some(p);
        changes.push(format!("Intensity maximum: {}%", fmt_num(p)));
    }

    if let Some(entries) = &o.circadian_service_max {
        let mut limits = config.circadian_max_by_light.clone().unwrap_or_default();
        for entry in entries {
            let Some((key, value)) = split_cap(entry) else {
                bail!("Circadian service max must use key=percent, e.g. desk=25");
            };
            let percent =
                parse_strict_integer(value, "Circadian service max").map_err(anyhow::Error::msg)?;
            if !(0.0..=100.0).contains(&percent) {
                bail!("Circadian service max must be between 0 and 100");
            }
            limits.insert(key.to_string(), js::num(percent));
            changes.push(format!(
                "Circadian service max ({key}): {}%",
                fmt_num(percent)
            ));
        }
        config.circadian_max_by_light = Some(limits);
    }

    if let Some(runner) = &o.circadian_runner {
        match runner.trim().to_lowercase().as_str() {
            "daemon" => {
                let existing = config.circadian_daemon.take().unwrap_or_default();
                config.circadian_daemon = Some(CircadianDaemon {
                    enabled: true,
                    ..existing
                });
                changes.push("Circadian runner: BLE daemon".into());
                changes.push(
                    "Stop the external circadian timer so lights are not updated twice (e.g. `amaran-cli service uninstall` or `systemctl --user disable --now amaran-circadian.timer`). A running daemon picks this up within 30s."
                        .into(),
                );
            }
            "service" => {
                config.circadian_daemon = None;
                changes.push("Circadian runner: external service (launchd/systemd timer)".into());
            }
            _ => exit_with("Circadian runner must be \"daemon\" or \"service\""),
        }
    }

    if let Some(interval) = &o.circadian_interval {
        if config.circadian_daemon.is_none() {
            exit_with(
                "--circadian-interval applies to the daemon runner; set --circadian-runner daemon first",
            );
        }
        let seconds =
            parse_strict_integer(interval, "circadian-interval").map_err(anyhow::Error::msg)?;
        if !(10.0..=86400.0).contains(&seconds) {
            exit_with("Circadian interval must be between 10 and 86400 seconds");
        }
        if let Some(daemon) = config.circadian_daemon.as_mut() {
            daemon.interval_seconds = Some(seconds);
        }
        changes.push(format!("Circadian interval: {}s", fmt_num(seconds)));
    }

    if let Some(curve) = &o.default_curve {
        or_exit(parse_curve_type(curve));
        config.default_curve = Some(curve.clone());
        changes.push(format!("Default curve: {curve}"));
    }

    if let Some(value) = &o.auto_start_app {
        let enabled = or_exit(parse_boolean_string(value, "auto-start-app"));
        config.auto_start_app = Some(enabled);
        changes.push(format!(
            "Auto-start app: {}",
            if enabled { "enabled" } else { "disabled" }
        ));
    }

    if let Some(lux) = &o.max_lux {
        let number = parse_strict_number(lux, "max-lux").unwrap_or(f64::NAN);
        if !number.is_nan() && number > 0.0 && !lux.contains(':') {
            config.max_lux = Some(js::num(number));
            changes.push(format!("Max Lux: {}", fmt_num(number)));
        } else if let Some(map) = parse_max_lux_map(lux) {
            let value = Value::Object(map);
            changes.push(format!("Max Lux Map: {}", js::stringify(&value)));
            config.max_lux = Some(value);
        } else {
            exit_with(
                "max-lux must be a positive number OR a map string like \"2700:8000,5600:10000\"",
            );
        }
    }

    if let Some(weather) = &o.weather {
        let enabled = or_exit(parse_boolean_string(weather, "weather"));
        config.weather = Some(enabled);
        changes.push(format!(
            "Default weather enabled: {}",
            if enabled { "enabled" } else { "disabled" }
        ));
    }

    if let (Some(min), Some(max)) = (config.cct_min, config.cct_max)
        && min > max
    {
        exit_with("cct-min must be <= cct-max");
    }
    if let (Some(min), Some(max)) = (config.intensity_min, config.intensity_max)
        && min > max
    {
        exit_with("intensity-min must be <= intensity-max");
    }

    save_cli_config(&config, &changes)
}

/// `/^([^=\s]+)=(.+)$/`.
fn split_cap(entry: &str) -> Option<(&str, &str)> {
    let (key, value) = entry.split_once('=')?;
    if key.is_empty()
        || key.chars().any(char::is_whitespace)
        || value.is_empty()
        || value.contains('\n')
    {
        return None;
    }
    Some((key, value))
}

/// `saveCliConfig`.
pub fn save_cli_config(config: &Config, changes: &[String]) -> Result<()> {
    if let Err(error) = save_config(config) {
        eprintln!("{} {error}", red("Error saving configuration:"));
        return Err(error);
    }
    if changes.is_empty() {
        println!("{}", green("Configuration saved successfully"));
    } else {
        println!("{}", green("Configuration saved successfully:"));
        for change in changes {
            println!("{}", green(&format!("  • {change}")));
        }
    }
    Ok(())
}
