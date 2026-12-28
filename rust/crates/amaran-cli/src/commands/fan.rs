//! `fan ...` (port of `src/commands/deviceControl/fan.ts`).

use anyhow::{Result, anyhow, bail};
use futures_util::future::try_join_all;
use serde_json::{Value, json};

use super::{Target, create_controller, nid, ok, print_json, report, select_target};
use crate::ble_http::{
    BleHttp, Device, FAN_MODES, RpmInput, parse_fan_mode, parse_fan_states, validate_fan_rpm,
};
use crate::cli::{FanCommand, StdOpts};
use crate::controller::Controller;
use crate::desktop::Desktop;
use crate::devices::light_devices;
use crate::js::{self, defined, to_js_string};
use crate::style::{blue, green, red};

pub async fn run(command: FanCommand) -> Result<()> {
    match command {
        FanCommand::Mode {
            device,
            mode,
            rpm,
            std,
        } => {
            let mode = parse_fan_mode(&Value::String(mode)).map_err(|e| anyhow!(e))?;
            let input = match rpm {
                None => RpmInput::Missing,
                Some(raw) if !raw.trim().is_empty() => RpmInput::Number(js::js_number(&raw)),
                Some(_) => RpmInput::Text,
            };
            let rpm = validate_fan_rpm(mode, input).map_err(|e| anyhow!(e))?;
            fan_action(&std, std.json, Some(&device), Some(mode), rpm).await
        }
        FanCommand::Info { device, std } => {
            fan_action(&std, std.json, device.as_deref(), None, None).await
        }
        FanCommand::Speed { device, speed, std } => {
            let value = if speed.trim().is_empty() {
                f64::NAN
            } else {
                js::js_number(&speed)
            };
            let rpm =
                validate_fan_rpm("manual", RpmInput::Number(value)).map_err(|e| anyhow!(e))?;
            fan_action(&std, std.json, Some(&device), Some("manual"), rpm).await
        }
    }
}

fn print_fan(name: &str, state: &Value, desired: Option<&str>) {
    let f = |k: &str| state.get(k);
    let mode = to_js_string(f("mode"));
    if let Some(desired) = desired {
        let mode_name =
            defined(f("modeName")).map_or_else(|| desired.to_string(), |v| to_js_string(Some(v)));
        println!(
            "{}",
            green(&format!("Fan mode set to {mode} ({mode_name}) on {name}"))
        );
    } else {
        println!("{}", blue(&format!("Fan Information for {name}:")));
    }
    let mode_name =
        defined(f("modeName")).map_or_else(|| "unknown".to_string(), |v| to_js_string(Some(v)));
    println!("  Mode: {mode_name} ({mode})");
    let speed = f("speed").and_then(Value::as_f64);
    let zero = if speed == Some(0.0) {
        " (zero reported; not a confirmed fan fault)"
    } else {
        ""
    };
    println!("  Reported RPM: {}{zero}", to_js_string(f("speed")));
    println!("  Reported temperature: {}", to_js_string(f("temperature")));
    let thermal = if js::truthy(f("highTemperature")) {
        red("ACTIVE - allow cooling; do not restart")
    } else {
        "not active".to_string()
    };
    println!("  Thermal protection: {thermal}");
    let profiles = f("allowedModes")
        .and_then(Value::as_array)
        .map(|modes| {
            modes
                .iter()
                .map(|m| to_js_string(Some(m)))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none reported".to_string());
    println!("  Available profiles: {profiles}");
    let unsupported: Vec<&str> = FAN_MODES
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| !js::truthy(f("supported").and_then(|s| s.get(*n))))
        .collect();
    if !unsupported.is_empty() {
        println!(
            "  Not advertised by this fixture: {}",
            unsupported.join(", ")
        );
    }
}

async fn work(
    controller: &BleHttp,
    targets: Value,
    json_out: bool,
    desired: Option<&str>,
    rpm: Option<f64>,
) -> Result<()> {
    let data = ok(controller
        .fan_states(targets, desired.map(|d| json!(d)), rpm)
        .await)?;
    let result = parse_fan_states(data.as_ref()).map_err(|e| anyhow!(e))?;
    if json_out {
        print_json(Some(&result));
        return Ok(());
    }
    if let Some(Value::Object(states)) = result.get("states") {
        for (key, state) in states {
            let light = controller
                .devices()
                .iter()
                .find(|d| d.get("node_id").and_then(Value::as_str) == Some(key));
            let name = light
                .and_then(|l| defined(l.get("device_name")))
                .map_or_else(|| key.clone(), |v| to_js_string(Some(v)));
            print_fan(&name, state, desired);
        }
    }
    Ok(())
}

async fn fan_action(
    std: &StdOpts,
    json_out: bool,
    device: Option<&str>,
    desired: Option<&str>,
    rpm: Option<f64>,
) -> Result<()> {
    let controller = create_controller(std, None).await?;
    let result = async {
        let target = select_target(controller.devices(), device);
        let ble = match &controller {
            Controller::Ble(ble) => ble,
            Controller::Desktop(desktop) => {
                let lights = match target {
                    Target::One(d) => vec![d],
                    Target::All => light_devices(desktop.devices()),
                };
                return desktop_work(desktop, lights, json_out, desired).await;
            }
        };
        match target {
            Target::One(d) => work(ble, json!([nid(&d)]), json_out, desired, rpm).await,
            Target::All => work(ble, json!("all"), json_out, desired, rpm).await,
        }
    }
    .await;
    report("access fan settings", result)
}

/// The non-BLE branch of `fanAction`: legacy Desktop fan mode and speed commands.
async fn desktop_work(
    controller: &Desktop,
    lights: Vec<Device>,
    json_out: bool,
    desired: Option<&str>,
) -> Result<()> {
    if json_out {
        bail!("Structured fan telemetry requires --backend ble");
    }
    if desired.is_some_and(|d| matches!(d, "manual" | "off" | "low" | "silent")) {
        bail!("Extended fan modes require --backend ble for capability and safety checks");
    }
    if lights.is_empty() {
        bail!("No lights available for fan control");
    }
    if desired.is_none() {
        let targets: Vec<(String, String)> = lights
            .into_iter()
            .map(|light| {
                let Some(key) = light
                    .get("node_id")
                    .filter(|v| js::truthy(Some(v)))
                    .map(|v| to_js_string(Some(v)))
                else {
                    bail!("Fan target has no node ID");
                };
                Ok((key, to_js_string(light.get("device_name"))))
            })
            .collect::<Result<Vec<_>>>()?;
        let results = try_join_all(targets.into_iter().map(|(key, name)| async move {
            let (mode, speed) =
                tokio::try_join!(async { ok(controller.get_fan_mode(&key).await) }, async {
                    ok(controller.get_fan_speed(&key).await)
                },)?;
            Ok::<_, anyhow::Error>((name, mode, speed))
        }))
        .await?;
        for (name, mode, speed) in results {
            println!("{}", blue(&format!("Fan Information for {name}:")));
            println!(
                "  Mode: {}\n  Reported RPM: {}",
                to_js_string(mode.as_ref()),
                to_js_string(speed.as_ref())
            );
        }
        return Ok(());
    }
    for light in lights {
        let Some(key) = light
            .get("node_id")
            .filter(|v| js::truthy(Some(v)))
            .map(|v| to_js_string(Some(v)))
        else {
            bail!("Fan target has no node ID");
        };
        let name = to_js_string(light.get("device_name"));
        if let Some(desired) = desired {
            let mode = FAN_MODES
                .iter()
                .find(|(n, _)| *n == desired)
                .map(|(_, m)| *m)
                .ok_or_else(|| anyhow!("Unknown fan mode: {desired}"))?;
            ok(controller.set_fan_mode(&key, mode).await)?;
            println!(
                "{}",
                green(&format!("Fan mode set to {mode} ({desired}) on {name}"))
            );
        }
    }
    Ok(())
}
