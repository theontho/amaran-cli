//! `auto-cct` (port of `commands/daylightSimulation/autoCct.ts`).

use std::time::Duration;

use amaran_circadian::js::{number_to_string as num, round};
use amaran_circadian::{
    CloudCoverInput, CurrentCctOptions, LightBackend, Precipitation, WeatherMode,
    automatic_cct_for_device, brightness_for_light, calculate_current_cct, format_location,
    parse_js_date, parse_strict_number,
};
use anyhow::{Result, anyhow};
use futures_util::future::join_all;
use serde_json::Value;

use crate::ble_http::{AutomaticBatchTarget, Device};
use crate::circadian::{live_deps, load_settings, local_tz, long_date, time_2digit_seconds};
use crate::cli::AutoCctArgs;
use crate::commands::{create_controller, exit_with};
use crate::devices::{find_device, is_light_device};
use crate::style::{blue, gray, yellow};

/// How long `getSleepStatus` waits for a reply before treating the light as off.
const SLEEP_STATUS_TIMEOUT: Duration = Duration::from_secs(3);

pub async fn run(args: AutoCctArgs) -> Result<()> {
    let tz = local_tz();
    let time = match args.time.as_deref() {
        Some(text) => parse_js_date(text, &tz).unwrap_or_else(|| {
            exit_with("Invalid time format. Use ISO 8601 format (e.g., 2025-10-26T14:30:00)")
        }),
        None => jiff::Timestamp::now(),
    };
    let lat = args
        .lat
        .as_deref()
        .map(|v| parse_strict_number(v, "Latitude").unwrap_or_else(|e| exit_with(&e.to_string())));
    let lon = args
        .lon
        .as_deref()
        .map(|v| parse_strict_number(v, "Longitude").unwrap_or_else(|e| exit_with(&e.to_string())));

    let (_config, settings) = match load_settings() {
        Ok(loaded) => loaded,
        Err(error) => exit_with(&error.to_string()),
    };
    let options = CurrentCctOptions {
        lat,
        lon,
        ip: args.ip.clone(),
        time: Some(time),
        curve: Some(args.curve.clone()),
        max_lux: args.max_lux.clone(),
        cloud_cover: args.cloud_cover.as_deref().map(CloudCoverInput::from),
        precipitation: args
            .precipitation
            .as_deref()
            .map(Precipitation::parse_lenient),
        weather: args.weather.then_some(true),
    };
    if args.std.debug {
        crate::console::enable_debug_log();
    }
    let calculation = match calculate_current_cct(&options, &settings, &live_deps()).await {
        Ok(calculation) => calculation,
        Err(error) => exit_with(&error.to_string()),
    };

    for warning in &calculation.warnings {
        // console.warn is not timestamped in service mode.
        std::eprintln!("{}", yellow(warning));
    }
    let auto_weather = calculation.weather_source == WeatherMode::Auto;
    if args.std.debug
        && auto_weather
        && let Some(weather) = &calculation.weather_options
    {
        println!(
            "{}",
            gray(&format!(
                "  Auto-weather: cloudCover={}, precipitation={} (from {})",
                weather.cloud_cover.map_or("undefined".into(), num),
                weather
                    .precipitation
                    .map_or("undefined", Precipitation::as_str),
                calculation
                    .weather_data_source
                    .as_deref()
                    .unwrap_or("undefined")
            ))
        );
    }

    let controller = create_controller(&args.std, None).await?;
    let result = &calculation.result;
    let percent = calculation.percent;

    println!(
        "{}",
        blue(&format!(
            "Setting CCT to {}K at {}% for active lights",
            num(result.cct),
            num(percent)
        ))
    );
    println!(
        "{}",
        gray(&format!(
            "  Location: {}",
            format_location(
                calculation.lat,
                calculation.lon,
                &calculation.source,
                args.privacy_off
            )
        ))
    );
    println!(
        "{}",
        gray(&format!(
            "  Time: {}, {}",
            long_date(time, &tz),
            time_2digit_seconds(time, &tz)
        ))
    );
    println!(
        "{}",
        gray(&format!(
            "  Curve: {}",
            calculation.curve_type.key().to_lowercase()
        ))
    );
    println!(
        "{}",
        gray(&format!("  Mode: {}", calculation.mode_description))
    );
    if calculation.effective_max_lux.is_some()
        && let Some(output) = result.light_output
    {
        let original = calculation
            .original_result
            .as_ref()
            .and_then(|r| r.light_output)
            .filter(|v| *v != 0.0 && !v.is_nan())
            .unwrap_or(0.0);
        println!(
            "{}",
            gray(&format!(
                "  Target Output: {} lux (original: {} lux)",
                num(round(output)),
                num(round(original))
            ))
        );
    }
    let cloud = args.cloud_cover.as_deref().filter(|s| !s.is_empty());
    let precip = args.precipitation.as_deref().filter(|s| !s.is_empty());
    if cloud.is_some() || precip.is_some() {
        let mut info = Vec::new();
        if let Some(cloud) = cloud {
            info.push(format!("Clouds: {cloud}"));
        }
        if let Some(precip) = precip {
            info.push(format!("Precip: {precip}"));
        }
        println!("{}", gray(&format!("  Weather: {}", info.join(", "))));
    } else if auto_weather && let Some(weather) = &calculation.weather_options {
        let mut info = Vec::new();
        if let Some(cloud) = weather.cloud_cover {
            info.push(format!("Clouds: {}", num(cloud)));
        }
        if let Some(precip) = weather.precipitation {
            info.push(format!("Precip: {}", precip.as_str()));
        }
        println!(
            "{}",
            gray(&format!("  Weather (Auto): {}", info.join(", ")))
        );
    }

    let candidates: Vec<Device> = match args
        .device
        .as_deref()
        .filter(|q| !q.is_empty() && q.to_lowercase() != "all")
    {
        Some(query) => match find_device(controller.devices(), query) {
            Some(device) => vec![device],
            None => exit_with(&format!("Device \"{query}\" not found")),
        },
        None => controller.devices().to_vec(),
    };
    let lights: Vec<Device> = candidates.into_iter().filter(is_light_device).collect();
    if lights.is_empty() {
        println!(
            "{}",
            yellow("No light devices found; skipping auto CCT update.")
        );
        return Ok(());
    }

    // Every connected BLE fixture counts as active: the daemon itself skips lights that are off.
    // Disconnected BLE fixtures are skipped locally. Other backends are asked concurrently for each
    // light's sleep state so offline lights do not serialize 3s timeouts.
    let checks = join_all(lights.into_iter().map(|device| {
        let controller = &controller;
        async move {
            if device.get("backend").and_then(Value::as_str) == Some("ble") {
                let disconnected = device.get("disconnected") == Some(&Value::Bool(true));
                return (device, !disconnected, disconnected);
            }
            let node_id = crate::commands::nid(&device);
            let sleep = tokio::time::timeout(
                SLEEP_STATUS_TIMEOUT,
                controller.get_light_sleep_status(&node_id),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|data| sleep_state(data.as_ref()));
            (device, sleep == Some(false), false)
        }
    }))
    .await;
    let mut active: Vec<Device> = Vec::new();
    let mut off = 0usize;
    let mut disconnected = 0usize;
    for (device, is_active, is_disconnected) in checks {
        if is_disconnected {
            disconnected += 1;
        } else if is_active {
            active.push(device);
        } else {
            off += 1;
        }
    }
    if active.is_empty() {
        if disconnected > 0 && off == 0 {
            println!(
                "{}",
                yellow("All discovered lights are disconnected; nothing to update.")
            );
        } else {
            println!(
                "{}",
                yellow("All discovered lights are off; nothing to update.")
            );
        }
        if off > 0 {
            println!(
                "{}",
                gray(&format!(
                    "  Skipped {off} light(s) to avoid turning them on."
                ))
            );
        }
        if disconnected > 0 {
            println!(
                "{}",
                gray(&format!("  Skipped {disconnected} disconnected light(s)."))
            );
        }
        return Ok(());
    }
    let mut skipped_parts = Vec::new();
    if off > 0 {
        skipped_parts.push(format!("skipped {off} off light(s)"));
    }
    if disconnected > 0 {
        skipped_parts.push(format!("skipped {disconnected} disconnected light(s)"));
    }
    let skipped = if skipped_parts.is_empty() {
        String::new()
    } else {
        format!(", {}", skipped_parts.join(", "))
    };
    println!(
        "{}",
        gray(&format!("  Updating {} light(s){skipped}", active.len()))
    );

    let planned: Vec<(String, String, LightBackend, f64, f64)> = active
        .iter()
        .map(|device| {
            let node_id = crate::commands::nid(device);
            let name = automatic_display_name(device, &node_id);
            let capabilities = device.get("capabilities").and_then(Value::as_object);
            let finite = |key: &str| {
                capabilities
                    .and_then(|c| c.get(key))
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
            };
            let backend = if device.get("backend").and_then(Value::as_str) == Some("ble") {
                LightBackend::Ble
            } else {
                LightBackend::Other
            };
            let device_cct = automatic_cct_for_device(
                result.cct,
                backend,
                finite("cct_min"),
                finite("cct_max"),
                &settings,
            );
            let device_percent = brightness_for_light(percent, &node_id, &settings);
            (node_id, name, backend, device_cct, device_percent)
        })
        .collect();

    let all_ble = planned
        .iter()
        .all(|(_, _, backend, _, _)| *backend == LightBackend::Ble);
    if all_ble && planned.len() > 1 {
        let batch_targets: Vec<AutomaticBatchTarget> = planned
            .iter()
            .map(|(node_id, _, _, cct, pct)| AutomaticBatchTarget {
                key: node_id.clone(),
                cct: *cct,
                intensity: *pct * 10.0,
            })
            .collect();
        if let Some(batch_results) = controller
            .apply_automatic_cct_batch(&batch_targets)
            .await
            .map_err(|message| anyhow!(message))?
        {
            for (node_id, name, _, device_cct, device_percent) in &planned {
                println!(
                    "  Setting {name} ({node_id}) to {}K at {}%",
                    num(*device_cct),
                    num(*device_percent)
                );
                let Some(entry) = batch_results.get(node_id) else {
                    return Err(anyhow!("Automatic CCT failed for {name}"));
                };
                if !entry.ok {
                    return Err(anyhow!(entry.message.clone()));
                }
                let is_skipped = entry
                    .data
                    .as_ref()
                    .and_then(|d| d.get("skipped"))
                    .is_some_and(|s| s == &Value::Bool(true));
                if is_skipped {
                    println!("{}", gray(&format!("  {name}: {}", entry.message)));
                }
            }
            return Ok(());
        }
    }

    let wait = crate::desktop::command_throttle();
    for (index, (node_id, name, backend, device_cct, device_percent)) in planned.iter().enumerate()
    {
        println!(
            "  Setting {name} ({node_id}) to {}K at {}%",
            num(*device_cct),
            num(*device_percent)
        );
        let (message, data) = controller
            .set_automatic_cct(node_id, *device_cct, *device_percent * 10.0)
            .await
            .map_err(|message| anyhow!(message))?;
        let skipped = data
            .as_ref()
            .and_then(|d| d.get("skipped"))
            .is_some_and(|s| s == &Value::Bool(true));
        if skipped {
            println!("{}", gray(&format!("  {name}: {message}")));
        }
        if index < planned.len() - 1 && *backend != LightBackend::Ble && !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
    Ok(())
}

/// `getSleepStatus`: the many shapes a sleep reply takes (`true`, `1`, `"on"`, `{ sleep }`,
/// `{ data: ... }`), or `None` when it cannot be read.
fn sleep_state(data: Option<&Value>) -> Option<bool> {
    fn scalar(value: &Value) -> Option<bool> {
        match value {
            Value::Bool(b) => Some(*b),
            Value::Number(n) => Some(n.as_f64().is_some_and(|f| f != 0.0)),
            Value::String(s) => {
                let s = s.trim().to_lowercase();
                Some(matches!(s.as_str(), "true" | "1" | "on" | "sleep"))
            }
            _ => None,
        }
    }
    fn sleep_field(value: Option<&Value>) -> Option<bool> {
        value
            .and_then(Value::as_object)
            .and_then(|m| m.get("sleep"))
            .and_then(scalar)
    }
    if !crate::js::truthy(data) {
        return None;
    }
    if let Some(sleep) = sleep_field(data) {
        return Some(sleep);
    }
    let inner = data.and_then(Value::as_object).and_then(|m| m.get("data"));
    if let Some(sleep) = inner.and_then(scalar) {
        return Some(sleep);
    }
    sleep_field(inner)
}

/// `device_name`, else `name`, else `id` (first that is a string), else `node_id`.
fn automatic_display_name(device: &Device, node_id: &str) -> String {
    ["device_name", "name", "id"]
        .iter()
        .find_map(|k| device.get(*k).and_then(Value::as_str))
        .map_or_else(|| node_id.to_string(), str::to_string)
}
