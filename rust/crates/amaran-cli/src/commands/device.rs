//! list, on/off/toggle, intensity, cct, hsi, color, status and info
//! (ports of `src/commands/deviceControl/{list,power,intensity,cct,hsi,color,status,info}.ts`).

use anyhow::Result;
use futures_util::future::join_all;
use futures_util::stream::{FuturesOrdered, StreamExt};
use serde_json::{Map, Value, json};

use super::{
    Target, create_controller, exit_with, name, nid, ok, report, select_target, set_exit_code,
};
use crate::ble_http::{CmdResult, Device};
use crate::cli::{CctArgs, ColorArgs, DeviceArgs, HsiArgs, IntensityArgs, PowerArgs, StdOnly};
use crate::controller::Controller;
use crate::desktop::AllLights;
use crate::devices::{applied_number, light_devices};
use crate::js::{self, defined, fmt_num, to_js_string, truthy};
use crate::style::{blue, bold, cyan, gray, green, red, yellow};

const CCT_MIN: f64 = 1000.0;
const CCT_MAX: f64 = 20000.0;

fn get(value: &Value, key: &str) -> Option<Value> {
    value.as_object().and_then(|m| m.get(key)).cloned()
}

/// Lights for the "all" branch of a getter, printing the empty-list messages.
fn lights_or_report(controller: &Controller, suffix: &str) -> Option<Vec<Device>> {
    if controller.devices().is_empty() {
        println!("{}", yellow(&format!("No devices found{suffix}")));
        return None;
    }
    let lights = light_devices(controller.devices());
    if lights.is_empty() {
        println!("{}", yellow(&format!("No light devices found{suffix}")));
        return None;
    }
    Some(lights)
}

enum AllReadEntry<T> {
    Disconnected,
    Unreachable,
    Ok(T),
    Err(String),
}

/// Fetches per-light state for `--get all`: a single bulk `/dashboard/status` call on BLE
/// (when supported and >1 connected light), concurrent WS reads on Desktop, or serialized
/// per-light fallback on BLE daemons without bulk status.
async fn fetch_all_light_reads<T, F, Fut>(
    controller: &Controller,
    lights: &[Device],
    from_bulk: impl Fn(Map<String, Value>) -> T,
    fetch_one: F,
) -> Result<Vec<(Device, AllReadEntry<T>)>>
where
    F: Fn(Device) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, String>>,
{
    let targets: Vec<Device> = lights
        .iter()
        .filter(|d| truthy(d.get("node_id")))
        .cloned()
        .collect();
    let connected: Vec<Device> = targets
        .iter()
        .filter(|d| d.get("disconnected") != Some(&Value::Bool(true)))
        .cloned()
        .collect();
    let bulk = if connected.is_empty() {
        None
    } else {
        controller
            .get_bulk_node_configs(&connected)
            .await
            .map_err(|message| anyhow::anyhow!(message))?
    };

    if let Some(bulk_map) = bulk {
        return Ok(targets
            .into_iter()
            .map(|device| {
                if device.get("disconnected") == Some(&Value::Bool(true)) {
                    return (device, AllReadEntry::Disconnected);
                }
                let entry = match bulk_map.get(&nid(&device)) {
                    Some(config) => AllReadEntry::Ok(from_bulk(config.clone())),
                    None => AllReadEntry::Unreachable,
                };
                (device, entry)
            })
            .collect());
    }

    if controller.is_ble() {
        let mut results = Vec::with_capacity(targets.len());
        for device in targets {
            if device.get("disconnected") == Some(&Value::Bool(true)) {
                results.push((device, AllReadEntry::Disconnected));
                continue;
            }
            let outcome = match fetch_one(device.clone()).await {
                Ok(value) => AllReadEntry::Ok(value),
                Err(err) => AllReadEntry::Err(err),
            };
            results.push((device, outcome));
        }
        return Ok(results);
    }

    Ok(join_all(targets.into_iter().map(|device| {
        let fut = if device.get("disconnected") == Some(&Value::Bool(true)) {
            None
        } else {
            Some(fetch_one(device.clone()))
        };
        async move {
            let Some(fut) = fut else {
                return (device, AllReadEntry::Disconnected);
            };
            let outcome = match fut.await {
                Ok(value) => AllReadEntry::Ok(value),
                Err(err) => AllReadEntry::Err(err),
            };
            (device, outcome)
        }
    }))
    .await)
}

pub async fn list(args: StdOnly) -> Result<()> {
    let controller = create_controller(&args.std, None).await?;
    let devices = light_devices(controller.devices());
    if args.std.json {
        println!("{}", serde_json::to_string_pretty(&devices)?);
        return Ok(());
    }
    if devices.is_empty() {
        println!("{}", yellow("No light devices found"));
        return Ok(());
    }
    println!("{}", blue("Available lights:"));
    for (index, device) in devices.iter().enumerate() {
        let id = ["node_id", "id"]
            .iter()
            .map(|k| device.get(*k))
            .find(|v| truthy(*v))
            .flatten()
            .map_or_else(|| "?".to_string(), |v| to_js_string(Some(v)));
        let disconnected = device.get("disconnected") == Some(&Value::Bool(true));
        let tag = if disconnected {
            format!(" {}", yellow("[disconnected]"))
        } else {
            String::new()
        };
        println!(
            "{}. {} ({}){tag}",
            index + 1,
            green(&name(device)),
            gray(&id)
        );
        if truthy(device.get("device_type")) {
            println!("   Type: {}", to_js_string(device.get("device_type")));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// on / off / toggle
// ---------------------------------------------------------------------------------------------

fn power_status(data: Option<&Value>) -> &'static str {
    let mut state = data.cloned();
    if let Some(inner) = state.as_ref().and_then(|s| get(s, "data")) {
        state = Some(if inner.is_boolean() {
            json!({ "sleep": inner })
        } else {
            inner
        });
    }
    let sleep = match &state {
        Some(Value::Bool(b)) => Some(Value::Bool(*b)),
        Some(s) => get(s, "sleep"),
        None => None,
    };
    match sleep {
        None => "Unknown",
        Some(v) if truthy(Some(&v)) => "OFF",
        Some(_) => "ON",
    }
}

async fn print_power(controller: &Controller, device: &Device) {
    let display = name(device);
    match controller.get_light_sleep_status(&nid(device)).await {
        Ok(data) => println!(
            "{}",
            green(&format!("✓ {display}: {}", power_status(data.as_ref())))
        ),
        Err(message) => eprintln!(
            "{}",
            red(&format!("✗ {display}: Failed to get status: {message}"))
        ),
    }
}

async fn get_power_status(args: &PowerArgs) -> Result<()> {
    let controller = create_controller(&args.std, None).await?;
    let result = async {
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => print_power(&controller, &device).await,
            Target::All => {
                if let Some(lights) = lights_or_report(&controller, "") {
                    let fetched = fetch_all_light_reads(
                        &controller,
                        &lights,
                        |config| Some(Value::Object(config)),
                        |device| {
                            let controller = &controller;
                            async move { controller.get_light_sleep_status(&nid(&device)).await }
                        },
                    )
                    .await?;
                    for (device, entry) in fetched {
                        let display = name(&device);
                        match entry {
                            AllReadEntry::Disconnected => {
                                println!("{}", yellow(&format!("⚠ {display}: Disconnected (away)")))
                            }
                            AllReadEntry::Unreachable => println!(
                                "{}",
                                yellow(&format!("⚠ {display}: Unreachable (silent/cooling)"))
                            ),
                            AllReadEntry::Ok(data) => println!(
                                "{}",
                                green(&format!("✓ {display}: {}", power_status(data.as_ref())))
                            ),
                            AllReadEntry::Err(message) => eprintln!(
                                "{}",
                                red(&format!("✗ {display}: Failed to get status: {message}"))
                            ),
                        }
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    report("get power status", result)
}

pub async fn power(args: PowerArgs, on: bool) -> Result<()> {
    if args.get {
        return get_power_status(&args).await;
    }
    let (action, verb) = if on {
        ("turn on light", "turned on")
    } else {
        ("turn off light", "turned off")
    };
    let controller = create_controller(&args.std, None).await?;
    let result = async {
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => {
                let id = nid(&device);
                ok(if on {
                    controller.turn_light_on(&id).await
                } else {
                    controller.turn_light_off(&id).await
                })?;
                println!("{}", green(&format!("✓ {} {verb}", name(&device))));
            }
            Target::All => {
                let op = if on { AllLights::On } else { AllLights::Off };
                controller
                    .for_all_lights(op, move |result| all_failure(result, action))
                    .await;
            }
        }
        Ok(())
    }
    .await;
    report(action, result)
}

/// The callback of the `...ForAllLights` helpers: a plain (uncoloured) error and exit code 1.
fn all_failure(result: CmdResult, action: &str) {
    if let Err(message) = result {
        set_exit_code(1);
        eprintln!("✗ Failed to {action}: {message}");
    }
}

pub async fn toggle(args: DeviceArgs) -> Result<()> {
    let controller = create_controller(&args.std, None).await?;
    let result = async {
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => {
                ok(controller.toggle_light(&nid(&device)).await)?;
                println!("{}", green(&format!("✓ {} toggled", name(&device))));
            }
            Target::All => {
                controller
                    .for_all_lights(AllLights::Toggle, |result| {
                        all_failure(result, "toggle light");
                    })
                    .await;
            }
        }
        Ok(())
    }
    .await;
    report("toggle light", result)
}

// ---------------------------------------------------------------------------------------------
// intensity
// ---------------------------------------------------------------------------------------------

fn intensity_display(data: Option<&Value>) -> String {
    let mut state = data.cloned();
    if let Some(inner) = state.as_ref().and_then(|s| get(s, "data")) {
        state = Some(inner);
    }
    let value = match &state {
        Some(Value::Number(n)) => n.as_f64(),
        Some(s) => js::as_number(get(s, "intensity").as_ref()),
        None => None,
    };
    value.map_or_else(|| "unknown".to_string(), |v| fmt_num(v / 10.0))
}

async fn print_intensity(controller: &Controller, device: &Device) {
    let display = name(device);
    match controller.get_intensity(&nid(device)).await {
        Ok(data) => println!(
            "{}",
            green(&format!(
                "✓ {display}: {}%",
                intensity_display(data.as_ref())
            ))
        ),
        Err(message) => eprintln!(
            "{}",
            red(&format!("✗ {display}: Failed to get intensity: {message}"))
        ),
    }
}

pub async fn intensity(args: IntensityArgs) -> Result<()> {
    if args.get {
        let target = args.device.as_deref().or(args.value.as_deref());
        let controller = create_controller(&args.std, None).await?;
        let result = async {
            match select_target(controller.devices(), target) {
                Target::One(device) => print_intensity(&controller, &device).await,
                Target::All => {
                    if let Some(lights) = lights_or_report(&controller, "") {
                        let fetched = fetch_all_light_reads(
                            &controller,
                            &lights,
                            |config| Some(Value::Object(config)),
                            |device| {
                                let controller = &controller;
                                async move { controller.get_intensity(&nid(&device)).await }
                            },
                        )
                        .await?;
                        for (device, entry) in fetched {
                            let display = name(&device);
                            match entry {
                                AllReadEntry::Disconnected => println!(
                                    "{}",
                                    yellow(&format!("⚠ {display}: Disconnected (away)"))
                                ),
                                AllReadEntry::Unreachable => println!(
                                    "{}",
                                    yellow(&format!("⚠ {display}: Unreachable (silent/cooling)"))
                                ),
                                AllReadEntry::Ok(data) => println!(
                                    "{}",
                                    green(&format!(
                                        "✓ {display}: {}%",
                                        intensity_display(data.as_ref())
                                    ))
                                ),
                                AllReadEntry::Err(message) => eprintln!(
                                    "{}",
                                    red(&format!(
                                        "✗ {display}: Failed to get intensity: {message}"
                                    ))
                                ),
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        return report("get intensity", result);
    }

    let Some(raw) = args.value.as_deref().filter(|v| !v.is_empty()) else {
        exit_with("Error: value is required unless using --get");
    };
    let intensity = js::js_number(raw);
    let min = if args.relative { -100.0 } else { 0.0 };
    if !intensity.is_finite() || intensity < min || intensity > 100.0 {
        exit_with(if args.relative {
            "Relative intensity must be between -100 and 100"
        } else {
            "Intensity must be a number between 0 and 100"
        });
    }
    let api_intensity = intensity * 10.0;
    let controller = create_controller(&args.std, None).await?;
    let result = async {
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => {
                let id = nid(&device);
                let data = ok(if args.relative {
                    controller.increment_intensity(&id, api_intensity).await
                } else {
                    controller.set_intensity(&id, api_intensity).await
                })?;
                let applied = applied_number(data.as_ref(), "intensity").map(|v| v / 10.0);
                let display = name(&device);
                let message = if args.relative {
                    let to = applied.map_or_else(String::new, |a| format!(" to {}%", fmt_num(a)));
                    format!(
                        "✓ {display} intensity adjusted{to} (relative request {}%)",
                        fmt_num(intensity)
                    )
                } else {
                    format!(
                        "✓ {display} intensity set to {}%",
                        fmt_num(applied.unwrap_or(intensity))
                    )
                };
                println!("{}", green(&message));
            }
            Target::All => {
                let op = if args.relative {
                    AllLights::IncrementIntensity(api_intensity)
                } else {
                    AllLights::Intensity(api_intensity)
                };
                controller
                    .for_all_lights(op, |result| all_failure(result, "set intensity"))
                    .await;
            }
        }
        Ok(())
    }
    .await;
    report("set intensity", result)
}

// ---------------------------------------------------------------------------------------------
// cct
// ---------------------------------------------------------------------------------------------

fn cct_display(data: Option<&Value>) -> String {
    let mut state = data.cloned();
    if let Some(inner) = state.as_ref().and_then(|s| get(s, "data")) {
        state = Some(if inner.is_number() {
            json!({ "cct": inner })
        } else {
            inner
        });
    }
    let cct = match &state {
        Some(v @ Value::Number(_)) => Some(v.clone()),
        Some(s) => get(s, "cct"),
        None => None,
    };
    let cct_text = if truthy(cct.as_ref()) {
        to_js_string(cct.as_ref())
    } else {
        "unknown".into()
    };
    let mut output = format!("{cct_text}K");
    if let Some(intensity) = state.as_ref().and_then(|s| get(s, "intensity")) {
        output.push_str(&format!(
            " at {}% intensity",
            fmt_num(js::to_number(Some(&intensity)) / 10.0)
        ));
    }
    output
}

async fn print_cct(controller: &Controller, device: &Device) {
    let display = name(device);
    match controller.get_cct(&nid(device)).await {
        Ok(data) => println!(
            "{}",
            green(&format!("✓ {display}: {}", cct_display(data.as_ref())))
        ),
        Err(message) => eprintln!(
            "{}",
            red(&format!("✗ {display}: Failed to get CCT: {message}"))
        ),
    }
}

/// `parseInt` validation of an `--intensity` option, returning API units (0-1000).
fn intensity_option(value: Option<&str>) -> Option<f64> {
    let raw = value.filter(|v| !v.is_empty())?;
    let intensity = js::parse_int(raw);
    if intensity.is_nan() || !(0.0..=100.0).contains(&intensity) {
        exit_with("Intensity must be a number between 0 and 100");
    }
    Some(intensity * 10.0)
}

pub async fn cct(args: CctArgs) -> Result<()> {
    if args.get {
        let target = args.device.as_deref().or(args.temperature.as_deref());
        let controller = create_controller(&args.std, None).await?;
        let result = async {
            match select_target(controller.devices(), target) {
                Target::One(device) => print_cct(&controller, &device).await,
                Target::All => {
                    if let Some(lights) = lights_or_report(&controller, "") {
                        let fetched = fetch_all_light_reads(
                            &controller,
                            &lights,
                            |config| Some(Value::Object(config)),
                            |device| {
                                let controller = &controller;
                                async move { controller.get_cct(&nid(&device)).await }
                            },
                        )
                        .await?;
                        for (device, entry) in fetched {
                            let display = name(&device);
                            match entry {
                                AllReadEntry::Disconnected => println!(
                                    "{}",
                                    yellow(&format!("⚠ {display}: Disconnected (away)"))
                                ),
                                AllReadEntry::Unreachable => println!(
                                    "{}",
                                    yellow(&format!("⚠ {display}: Unreachable (silent/cooling)"))
                                ),
                                AllReadEntry::Ok(data) => println!(
                                    "{}",
                                    green(&format!("✓ {display}: {}", cct_display(data.as_ref())))
                                ),
                                AllReadEntry::Err(message) => eprintln!(
                                    "{}",
                                    red(&format!("✗ {display}: Failed to get CCT: {message}"))
                                ),
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        return report("get temperature", result);
    }

    let Some(raw) = args.temperature.as_deref().filter(|v| !v.is_empty()) else {
        exit_with("Error: temperature is required unless using --get");
    };
    let temperature = js::js_number(raw);
    let (min, max) = if args.relative {
        (-7500.0, 7500.0)
    } else {
        (CCT_MIN, CCT_MAX)
    };
    if !temperature.is_finite() || temperature < min || temperature > max {
        exit_with(&if args.relative {
            "Relative CCT must be between -7500K and 7500K".to_string()
        } else {
            format!(
                "Temperature must be between {}K and {}K",
                fmt_num(CCT_MIN),
                fmt_num(CCT_MAX)
            )
        });
    }
    let intensity = intensity_option(args.intensity.as_deref());

    let controller = create_controller(&args.std, None).await?;
    let result = async {
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => {
                let id = nid(&device);
                let data = ok(if args.relative {
                    controller.increment_cct(&id, temperature, intensity).await
                } else {
                    controller.set_cct(&id, temperature, intensity).await
                })?;
                let mut applied_temperature = temperature;
                let mut observed = false;
                let mut applied_intensity = intensity;
                if device.get("backend").and_then(Value::as_str) == Some("ble")
                    && data.as_ref().is_some_and(Value::is_object)
                {
                    if let Some(cct) = applied_number(data.as_ref(), "cct") {
                        applied_temperature = cct;
                        observed = true;
                    }
                    applied_intensity =
                        applied_number(data.as_ref(), "intensity").or(applied_intensity);
                }
                let display = name(&device);
                let mut message = if args.relative {
                    let to = if observed {
                        format!(" to {}K", fmt_num(applied_temperature))
                    } else {
                        String::new()
                    };
                    format!(
                        "✓ {display} temperature adjusted{to} (relative request {}K)",
                        fmt_num(temperature)
                    )
                } else {
                    format!(
                        "✓ {display} temperature set to {}K",
                        fmt_num(applied_temperature)
                    )
                };
                if !args.relative && applied_temperature != temperature {
                    message.push_str(&format!(" (rounded from {}K)", fmt_num(temperature)));
                }
                if let Some(requested) = intensity {
                    message.push_str(&format!(
                        " at {}% intensity",
                        fmt_num(applied_intensity.unwrap_or(requested) / 10.0)
                    ));
                }
                println!("{}", green(&message));
            }
            Target::All => {
                let op = if args.relative {
                    AllLights::IncrementCct {
                        delta: temperature,
                        intensity,
                    }
                } else {
                    AllLights::Cct {
                        cct: temperature,
                        intensity,
                    }
                };
                controller
                    .for_all_lights(op, |result| all_failure(result, "set temperature"))
                    .await;
            }
        }
        Ok(())
    }
    .await;
    report("set temperature", result)
}

// ---------------------------------------------------------------------------------------------
// hsi / color
// ---------------------------------------------------------------------------------------------

/// `data?.data || data || {}`.
fn config_of(data: Option<&Value>) -> Value {
    if let Some(inner) = data
        .and_then(|d| get(d, "data"))
        .filter(|v| truthy(Some(v)))
    {
        return inner;
    }
    data.filter(|d| truthy(Some(d)))
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn first_defined(config: &Value, keys: &[&str]) -> Option<Value> {
    keys.iter()
        .find_map(|k| defined(get(config, k).as_ref()).cloned())
}

/// `inner = d?.data ?? d; typeof inner === 'number' ? inner : inner?.<field>`.
fn state_field(data: Option<&Value>, field: &str) -> Option<Value> {
    let inner = data
        .and_then(|d| defined(get(d, "data").as_ref()).cloned())
        .or_else(|| data.cloned())?;
    if inner.is_number() {
        Some(inner)
    } else {
        get(&inner, field)
    }
}

fn tenth(value: &Value) -> String {
    fmt_num(js::to_number(Some(value)) / 10.0)
}

fn print_hsi_config(device: &Device, config: &Value) {
    let display = name(device);
    let h = first_defined(config, &["hue", "h"]);
    let s = first_defined(config, &["saturation", "sat", "s"]);
    let i = first_defined(config, &["intensity", "int", "i"]);
    let output = match (&h, &s) {
        (Some(h), Some(s)) => format!(
            "H:{} S:{} I:{}",
            to_js_string(Some(h)),
            to_js_string(Some(s)),
            i.as_ref().map_or_else(|| "?".to_string(), tenth)
        ),
        _ => match &i {
            Some(i) => format!("Intensity: {}% (HSI unknown)", tenth(i)),
            None => "Unknown state".to_string(),
        },
    };
    println!("{}", green(&format!("✓ {display}: {output}")));
}

async fn fetch_hsi_config(controller: &Controller, device: &Device) -> Value {
    let id = nid(device);
    let is_ble =
        controller.is_ble() || device.get("backend").and_then(Value::as_str) == Some("ble");
    let data = controller.get_node_config(&id).await.ok().flatten();
    let mut config = config_of(data.as_ref());
    let h = first_defined(&config, &["hue", "h"]);
    let s = first_defined(&config, &["saturation", "sat", "s"]);
    // BLE `/lights/:id/state` already returns complete state; skip redundant fallback reads.
    if !is_ble
        && h.is_none()
        && s.is_none()
        && let Ok(d) = controller.get_intensity(&id).await
        && let Some(v) = state_field(d.as_ref(), "intensity")
        && let Some(map) = config.as_object_mut()
    {
        map.insert("intensity".into(), v);
    }
    config
}

async fn print_hsi(controller: &Controller, device: &Device) {
    let config = fetch_hsi_config(controller, device).await;
    print_hsi_config(device, &config);
}

pub async fn hsi(args: HsiArgs) -> Result<()> {
    if args.get {
        let mut target = args.device.clone();
        if target.is_none()
            && truthy_str(&args.hue)
            && !truthy_str(&args.saturation)
            && !truthy_str(&args.intensity)
        {
            target = args.hue.clone();
        }
        let controller = create_controller(&args.std, None).await?;
        let result = async {
            match select_target(controller.devices(), target.as_deref()) {
                Target::One(device) => print_hsi(&controller, &device).await,
                Target::All => {
                    if let Some(lights) = lights_or_report(&controller, "") {
                        let fetched =
                            fetch_all_light_reads(&controller, &lights, Value::Object, |device| {
                                let controller = &controller;
                                async move { Ok(fetch_hsi_config(controller, &device).await) }
                            })
                            .await?;
                        for (device, entry) in fetched {
                            let display = name(&device);
                            match entry {
                                AllReadEntry::Disconnected => println!(
                                    "{}",
                                    yellow(&format!("⚠ {display}: Disconnected (away)"))
                                ),
                                AllReadEntry::Unreachable => println!(
                                    "{}",
                                    yellow(&format!("⚠ {display}: Unreachable (silent/cooling)"))
                                ),
                                AllReadEntry::Ok(config) => print_hsi_config(&device, &config),
                                AllReadEntry::Err(message) => eprintln!(
                                    "{}",
                                    red(&format!(
                                        "✗ {display}: Failed to get HSI color: {message}"
                                    ))
                                ),
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        return report("get HSI color", result);
    }

    let (Some(h), Some(s), Some(i)) = (
        non_empty(&args.hue),
        non_empty(&args.saturation),
        non_empty(&args.intensity),
    ) else {
        exit_with("Hue, saturation, and intensity are required unless using --get");
    };
    let hue = js::parse_int(h);
    let saturation = js::parse_int(s);
    let intensity = js::parse_int(i);
    if hue.is_nan() || !(0.0..=360.0).contains(&hue) {
        exit_with("Hue must be between 0 and 360");
    }
    if saturation.is_nan() || !(0.0..=100.0).contains(&saturation) {
        exit_with("Saturation must be between 0 and 100");
    }
    if intensity.is_nan() || !(0.0..=100.0).contains(&intensity) {
        exit_with("Intensity must be between 0 and 100");
    }
    let api_intensity = intensity * 10.0;
    let controller = create_controller(&args.std, None).await?;
    let result = async {
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => {
                ok(controller
                    .set_hsi(&nid(&device), hue, saturation, api_intensity)
                    .await)?;
                println!(
                    "{}",
                    green(&format!(
                        "✓ {} color set to H:{} S:{} I:{}",
                        name(&device),
                        fmt_num(hue),
                        fmt_num(saturation),
                        fmt_num(intensity)
                    ))
                );
            }
            Target::All => {
                let op = AllLights::Hsi {
                    hue,
                    sat: saturation,
                    intensity: api_intensity,
                };
                controller
                    .for_all_lights(op, |result| all_failure(result, "set HSI color"))
                    .await;
            }
        }
        Ok(())
    }
    .await;
    report("set HSI color", result)
}

fn truthy_str(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|v| !v.is_empty())
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.is_empty())
}

fn print_color_config(device: &Device, config: &Value) {
    let display = name(device);
    let h = first_defined(config, &["hue", "h"]);
    let s = first_defined(config, &["saturation", "sat", "s"]);
    let i = first_defined(config, &["intensity", "int", "i"]);
    let cct = get(config, "cct").filter(|v| !v.is_null());
    let mut parts: Vec<String> = Vec::new();
    if let (Some(h), Some(s)) = (&h, &s) {
        parts.push(format!(
            "HSI({}, {}, {})",
            to_js_string(Some(h)),
            to_js_string(Some(s)),
            i.as_ref().map_or_else(|| "?".to_string(), tenth)
        ));
    } else if let Some(cct) = &cct {
        parts.push(format!("CCT: {}K", to_js_string(Some(cct))));
    }
    if let Some(i) = &i
        && (parts.is_empty() || !parts[0].contains("HSI"))
    {
        parts.push(format!("Intensity: {}%", tenth(i)));
    }
    if parts.is_empty() {
        parts.push("Unknown state".into());
    }
    println!("{}", green(&format!("✓ {display}: {}", parts.join(", "))));
}

async fn fetch_color_config(
    controller: &Controller,
    device: &Device,
) -> std::result::Result<Value, String> {
    let id = nid(device);
    let is_ble =
        controller.is_ble() || device.get("backend").and_then(Value::as_str) == Some("ble");
    let data = match controller.get_node_config(&id).await {
        Err(message) if is_ble => return Err(message),
        Err(_) => None,
        Ok(data) => data,
    };
    let mut config = config_of(data.as_ref());
    let h = first_defined(&config, &["hue", "h"]);
    let s = first_defined(&config, &["saturation", "sat", "s"]);
    let cct = get(&config, "cct").filter(|v| !v.is_null());
    // BLE `/lights/:id/state` already returns complete state; skip redundant fallback reads.
    if !is_ble && h.is_none() && s.is_none() && cct.is_none() {
        let (cct_res, int_res) =
            tokio::join!(controller.get_cct(&id), controller.get_intensity(&id));
        if let Some(map) = config.as_object_mut() {
            if let Ok(d) = cct_res
                && let Some(v) = state_field(d.as_ref(), "cct")
            {
                map.insert("cct".into(), v);
            }
            if let Ok(d) = int_res
                && let Some(v) = state_field(d.as_ref(), "intensity")
            {
                map.insert("intensity".into(), v);
            }
        }
    }
    Ok(config)
}

async fn print_color(controller: &Controller, device: &Device) -> Result<()> {
    let config = fetch_color_config(controller, device)
        .await
        .map_err(|message| anyhow::anyhow!(message))?;
    print_color_config(device, &config);
    Ok(())
}

pub async fn color(args: ColorArgs) -> Result<()> {
    if args.get {
        let target = args
            .device
            .clone()
            .or_else(|| args.color.clone().filter(|c| !c.is_empty()));
        let controller = create_controller(&args.std, None).await?;
        let result = async {
            match select_target(controller.devices(), target.as_deref()) {
                Target::One(device) => print_color(&controller, &device).await?,
                Target::All => {
                    if let Some(lights) = lights_or_report(&controller, "") {
                        let fetched =
                            fetch_all_light_reads(&controller, &lights, Value::Object, |device| {
                                let controller = &controller;
                                async move { fetch_color_config(controller, &device).await }
                            })
                            .await?;
                        let mut first_error: Option<String> = None;
                        for (device, entry) in fetched {
                            let display = name(&device);
                            match entry {
                                AllReadEntry::Disconnected => println!(
                                    "{}",
                                    yellow(&format!("⚠ {display}: Disconnected (away)"))
                                ),
                                AllReadEntry::Unreachable => println!(
                                    "{}",
                                    yellow(&format!("⚠ {display}: Unreachable (silent/cooling)"))
                                ),
                                AllReadEntry::Ok(config) => print_color_config(&device, &config),
                                AllReadEntry::Err(message) => {
                                    if first_error.is_none() {
                                        first_error = Some(message);
                                    }
                                }
                            }
                        }
                        if let Some(err) = first_error {
                            anyhow::bail!(err);
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        return report("get color", result);
    }

    let Some(color) = non_empty(&args.color).map(str::to_string) else {
        exit_with("error: missing required argument 'color'");
    };
    let intensity = intensity_option(args.intensity.as_deref());
    let controller = create_controller(&args.std, None).await?;
    let result = async {
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => {
                ok(controller.set_color(&nid(&device), &color, intensity).await)?;
                let mut message = format!("✓ {} color set to {color}", name(&device));
                if let Some(i) = intensity {
                    message.push_str(&format!(" at {}% intensity", fmt_num(i / 10.0)));
                }
                println!("{}", green(&message));
            }
            Target::All => {
                let op = AllLights::Color {
                    color: color.clone(),
                    intensity,
                };
                controller
                    .for_all_lights(op, |result| all_failure(result, "set color"))
                    .await;
            }
        }
        Ok(())
    }
    .await;
    report("set color", result)
}

// ---------------------------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------------------------

fn print_device_status(device: &Device, config: &Map<String, Value>) {
    println!(
        "{}",
        blue(&format!(
            "Status for {} ({}):",
            name(device),
            to_js_string(device.get("node_id"))
        ))
    );
    if let Some(Value::Object(members)) = config.get("member_states") {
        for (key, value) in members {
            if let Value::Object(member) = value {
                let mut stub = Map::new();
                stub.insert("node_id".into(), json!(key));
                stub.insert("name".into(), json!(key));
                print_device_status(&stub, member);
            }
        }
        return;
    }
    let field = |k: &str| config.get(k);
    let present = |k: &str| config.get(k).is_some();
    let state = match field("sleep") {
        Some(Value::Bool(true)) => red("Off"),
        Some(Value::Bool(false)) => green("On"),
        _ => gray("Unknown"),
    };
    println!("  State: {state}");
    if truthy(field("work_mode")) {
        println!("  Mode: {}", cyan(&to_js_string(field("work_mode"))));
    }
    if present("intensity") {
        println!("  Intensity: {}%", tenth(&config["intensity"]));
    }
    if present("cct") {
        println!("  Temperature: {}K", to_js_string(field("cct")));
    }
    if truthy(field("gm_support"))
        && let Some(gm) = js::as_number(field("gm"))
    {
        println!("  G/M: {}{}", if gm > 0.0 { "+" } else { "" }, fmt_num(gm));
    }
    if present("hue") && present("sat") {
        println!(
            "  HSI: Hue:{}° Sat:{}%",
            to_js_string(field("hue")),
            to_js_string(field("sat"))
        );
    }
    if present("r") || present("g") || present("b") {
        let channel = |k: &str| to_js_string(Some(defined(field(k)).unwrap_or(&json!(0))));
        println!(
            "  RGB: R:{} G:{} B:{}",
            channel("r"),
            channel("g"),
            channel("b")
        );
    }
    if present("x") && present("y") {
        println!(
            "  XY: X:{} Y:{}",
            to_js_string(field("x")),
            to_js_string(field("y"))
        );
    }
    if present("fan_mode") || present("fan_speed") {
        let mut fan = "  Fan:".to_string();
        if present("fan_mode") {
            fan.push_str(&format!(" Mode:{}", to_js_string(field("fan_mode"))));
        }
        if present("fan_speed") {
            fan.push_str(&format!(" Speed:{}", to_js_string(field("fan_speed"))));
        }
        println!("{fan}");
    }
    if truthy(field("effect_type")) {
        println!("  System Effect: {}", to_js_string(field("effect_type")));
    }
    if truthy(field("effect_name")) && field("effect_name") != field("effect_type") {
        println!("  Custom Effect: {}", to_js_string(field("effect_name")));
    }
}

/// Fills `sleep`, `cct` and `intensity` from individual state reads concurrently when missing.
async fn fill_status(
    controller: &Controller,
    id: &str,
    config: &mut Map<String, Value>,
    include_aliases: bool,
) {
    let need_sleep = !config.contains_key("sleep");
    let need_cct = !config.contains_key("cct");
    let need_intensity = !config.contains_key("intensity")
        && (!include_aliases || (!config.contains_key("int") && !config.contains_key("i")));

    let (sleep_res, cct_res, intensity_res) = tokio::join!(
        async {
            if need_sleep {
                controller.get_light_sleep_status(id).await.ok()
            } else {
                None
            }
        },
        async {
            if need_cct {
                controller.get_cct(id).await.ok()
            } else {
                None
            }
        },
        async {
            if need_intensity {
                controller.get_intensity(id).await.ok()
            } else {
                None
            }
        },
    );

    if let Some(d) = sleep_res {
        let inner = d
            .as_ref()
            .and_then(|v| defined(get(v, "data").as_ref()).cloned())
            .or(d);
        let value = match &inner {
            Some(Value::Bool(b)) => Some(Value::Bool(*b)),
            Some(v) => get(v, "sleep"),
            None => None,
        };
        if let Some(v) = value {
            config.insert("sleep".into(), v);
        }
    }
    if let Some(d) = cct_res
        && let Some(v) = state_field(d.as_ref(), "cct")
    {
        config.insert("cct".into(), v);
    }
    if let Some(d) = intensity_res
        && let Some(v) = state_field(d.as_ref(), "intensity")
    {
        config.insert("intensity".into(), v);
    }
}

async fn fetch_node_status(
    controller: &Controller,
    device: &Device,
    debug: bool,
    single: bool,
) -> Result<Map<String, Value>> {
    let id = nid(device);
    let is_ble =
        controller.is_ble() || device.get("backend").and_then(Value::as_str) == Some("ble");
    let result = controller.get_node_config(&id).await;
    let mut config = match result {
        Err(message) if is_ble => anyhow::bail!(message),
        Err(_) => {
            if single && debug {
                println!(
                    "{}",
                    gray(&format!(
                        "getNodeConfig failed/incomplete for {id}, trying individual getters..."
                    ))
                );
            }
            Map::new()
        }
        Ok(data) => match config_of(data.as_ref()) {
            Value::Object(map) => map,
            _ => Map::new(),
        },
    };
    // BLE `/lights/:id/state` already returns the complete fixture state; skip fallback reads.
    if !is_ble
        && !(single && device.get("device_type").and_then(Value::as_str) == Some("ble-group"))
    {
        fill_status(controller, &id, &mut config, single).await;
    }
    Ok(config)
}

enum NodeStatusEntry {
    Disconnected,
    Unreachable,
    Ok(Map<String, Value>),
    Err(String),
}

async fn fetch_all_node_statuses(
    controller: &Controller,
    lights: &[Device],
    debug: bool,
) -> Result<Vec<(Device, NodeStatusEntry)>> {
    let targets: Vec<Device> = lights
        .iter()
        .filter(|d| truthy(d.get("node_id")))
        .cloned()
        .collect();
    let connected: Vec<Device> = targets
        .iter()
        .filter(|d| d.get("disconnected") != Some(&Value::Bool(true)))
        .cloned()
        .collect();
    let bulk = if connected.is_empty() {
        None
    } else {
        controller
            .get_bulk_node_configs(&connected)
            .await
            .map_err(|message| anyhow::anyhow!(message))?
    };

    if let Some(bulk_map) = bulk {
        return Ok(targets
            .into_iter()
            .map(|device| {
                if device.get("disconnected") == Some(&Value::Bool(true)) {
                    return (device, NodeStatusEntry::Disconnected);
                }
                let entry = match bulk_map.get(&nid(&device)) {
                    Some(config) => NodeStatusEntry::Ok(config.clone()),
                    None => NodeStatusEntry::Unreachable,
                };
                (device, entry)
            })
            .collect());
    }

    if controller.is_ble() {
        let mut results = Vec::with_capacity(targets.len());
        for device in targets {
            if device.get("disconnected") == Some(&Value::Bool(true)) {
                results.push((device, NodeStatusEntry::Disconnected));
                continue;
            }
            let outcome = match fetch_node_status(controller, &device, debug, false).await {
                Ok(config) => NodeStatusEntry::Ok(config),
                Err(err) => NodeStatusEntry::Err(err.to_string()),
            };
            results.push((device, outcome));
        }
        return Ok(results);
    }

    Ok(join_all(targets.into_iter().map(|device| async move {
        if device.get("disconnected") == Some(&Value::Bool(true)) {
            return (device, NodeStatusEntry::Disconnected);
        }
        let outcome = match fetch_node_status(controller, &device, debug, false).await {
            Ok(config) => NodeStatusEntry::Ok(config),
            Err(err) => NodeStatusEntry::Err(err.to_string()),
        };
        (device, outcome)
    }))
    .await)
}

async fn node_status(
    controller: &Controller,
    device: &Device,
    debug: bool,
    single: bool,
) -> Result<()> {
    let config = fetch_node_status(controller, device, debug, single).await?;
    print_device_status(device, &config);
    Ok(())
}

pub async fn status(args: DeviceArgs) -> Result<()> {
    let controller = create_controller(&args.std, None).await?;
    let result = async {
        if args.std.json {
            match select_target(controller.devices(), args.device.as_deref()) {
                Target::One(device) => {
                    let config = fetch_node_status(&controller, &device, false, true).await?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "device": device,
                            "status": config,
                        }))?
                    );
                }
                Target::All => {
                    let lights = light_devices(controller.devices());
                    let fetched = fetch_all_node_statuses(&controller, &lights, false).await?;
                    let mut out = Vec::with_capacity(fetched.len());
                    for (device, entry) in fetched {
                        match entry {
                            NodeStatusEntry::Disconnected => out.push(json!({
                                "device": device,
                                "status": { "disconnected": true },
                            })),
                            NodeStatusEntry::Unreachable => out.push(json!({
                                "device": device,
                                "status": { "unreachable": true },
                            })),
                            NodeStatusEntry::Ok(config) => out.push(json!({
                                "device": device,
                                "status": config,
                            })),
                            NodeStatusEntry::Err(err) => anyhow::bail!(err),
                        }
                    }
                    println!("{}", serde_json::to_string_pretty(&out)?);
                }
            }
            return Ok(());
        }
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => node_status(&controller, &device, args.std.debug, true).await?,
            Target::All => {
                if let Some(lights) = lights_or_report(&controller, ".") {
                    println!(
                        "{}",
                        bold(&format!("Fetching status for {} light(s)...", lights.len()))
                    );
                    let fetched =
                        fetch_all_node_statuses(&controller, &lights, args.std.debug).await?;
                    let mut first_error: Option<String> = None;
                    for (device, entry) in fetched {
                        match entry {
                            NodeStatusEntry::Disconnected => {
                                println!(
                                    "{}",
                                    blue(&format!(
                                        "Status for {} ({}):",
                                        name(&device),
                                        nid(&device)
                                    ))
                                );
                                println!("  State: {}", yellow("Disconnected (away)"));
                                println!();
                            }
                            NodeStatusEntry::Unreachable => {
                                println!(
                                    "{}",
                                    blue(&format!(
                                        "Status for {} ({}):",
                                        name(&device),
                                        nid(&device)
                                    ))
                                );
                                println!("  State: {}", yellow("Unreachable (silent/cooling)"));
                                println!();
                            }
                            NodeStatusEntry::Ok(config) => {
                                print_device_status(&device, &config);
                                println!();
                            }
                            NodeStatusEntry::Err(err) => {
                                eprintln!(
                                    "{}",
                                    red(&format!(
                                        "✗ Failed to get status for {}: {err}",
                                        name(&device)
                                    ))
                                );
                                if first_error.is_none() {
                                    first_error = Some(err);
                                }
                            }
                        }
                    }
                    if let Some(err) = first_error {
                        anyhow::bail!(err);
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    report("get status", result)
}

// ---------------------------------------------------------------------------------------------
// info
// ---------------------------------------------------------------------------------------------

fn display_config(device: &Device, data: Option<&Value>) {
    let display = ["device_name", "name"]
        .iter()
        .map(|k| device.get(*k))
        .find(|v| truthy(*v))
        .flatten()
        .map_or_else(|| "Unknown".to_string(), |v| to_js_string(Some(v)));
    println!(
        "{}",
        blue(&format!(
            "Capabilities for {display} ({}):",
            to_js_string(device.get("node_id"))
        ))
    );
    let mut config = data.cloned();
    if let Some(inner) = config
        .as_ref()
        .and_then(|c| c.as_object())
        .and_then(|m| m.get("data"))
        .cloned()
    {
        config = Some(inner);
    }
    if let Some(Value::Object(map)) = config.as_mut() {
        for (product, plain) in [
            ("product_cct_min", "cct_min"),
            ("product_cct_max", "cct_max"),
        ] {
            if map.contains_key(product) && !map.contains_key(plain) {
                let value = map[product].clone();
                map.insert(plain.into(), value);
            }
        }
    }
    if !truthy(config.as_ref()) {
        println!("{}", yellow("  No capability data returned."));
        return;
    }
    let config = config.unwrap_or_default();
    let f = |k: &str| get(&config, k);
    let yes_no = |k: &str| {
        if truthy(f(k).as_ref()) {
            green("Yes")
        } else {
            red("No")
        }
    };
    let s = |k: &str| to_js_string(f(k).as_ref());
    println!("{}", bold("\nLighting Support:"));
    let cct_range = if truthy(f("cct_support").as_ref()) {
        format!(" ({}K - {}K)", s("cct_min"), s("cct_max"))
    } else {
        String::new()
    };
    println!(
        "  Correlated Color Temperature (CCT): {}{cct_range}",
        yes_no("cct_support")
    );
    println!(
        "  Hue, Saturation, Intensity (HSI):   {}",
        yes_no("hsi_support")
    );
    println!(
        "  Red, Green, Blue (RGB):             {}",
        yes_no("rgb_support")
    );
    let gm_range = if truthy(f("gm_support").as_ref()) {
        format!(" ({} - {})", s("gm_min"), s("gm_max"))
    } else {
        String::new()
    };
    println!(
        "  Green-Magenta (GM):                 {}{gm_range}",
        yes_no("gm_support")
    );
    println!("{}", bold("\nAdvanced Features:"));
    println!("  CCT Extension:      {}", yes_no("cct_extension_support"));
    if truthy(f("cct_extension_support").as_ref()) {
        println!("  CCT Ext Enabled:    {}", yes_no("cct_extension_enabled"));
        println!(
            "  CCT Ext Range:      {}K - {}K",
            s("cct_extension_min"),
            s("cct_extension_max")
        );
    }
    println!("  Advanced HSI:       {}", yes_no("advanced_hsi_support"));
    println!("  GM v2 Support:      {}", yes_no("gm_v2_support"));
}

fn print_info_result(device: &Device, result: CmdResult, trailing_newline: bool) {
    match result {
        Ok(data) => {
            display_config(device, data.as_ref());
            if trailing_newline {
                println!();
            }
        }
        Err(message) => {
            let who = ["name", "node_id"]
                .iter()
                .map(|k| device.get(*k))
                .find(|v| truthy(*v))
                .flatten();
            eprintln!(
                "{}",
                red(&format!(
                    "✗ Failed to get device capabilities for {}: {message}",
                    to_js_string(who)
                ))
            );
        }
    }
}

pub async fn info(args: DeviceArgs) -> Result<()> {
    let controller = create_controller(&args.std, None).await?;
    let result = async {
        if args.std.json {
            match select_target(controller.devices(), args.device.as_deref()) {
                Target::One(device) => {
                    let id = to_js_string(device.get("node_id"));
                    let data = ok(controller.get_device_capabilities(&id).await)?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "device": device,
                            "capabilities": data,
                        }))?
                    );
                }
                Target::All => {
                    let devices = controller.devices().to_vec();
                    let controller_ref = &controller;
                    let results = join_all(devices.into_iter().map(|device| async move {
                        let id = to_js_string(device.get("node_id"));
                        let data = controller_ref
                            .get_device_capabilities(&id)
                            .await
                            .ok()
                            .flatten();
                        json!({ "device": device, "capabilities": data })
                    }))
                    .await;
                    println!("{}", serde_json::to_string_pretty(&results)?);
                }
            }
            return Ok(());
        }
        match select_target(controller.devices(), args.device.as_deref()) {
            Target::One(device) => {
                let id = to_js_string(device.get("node_id"));
                let res = controller.get_device_capabilities(&id).await;
                print_info_result(&device, res, false);
            }
            Target::All => {
                if controller.devices().is_empty() {
                    println!("{}", yellow("No devices found."));
                } else {
                    let devices = controller.devices().to_vec();
                    let controller_ref = &controller;
                    let mut ordered: FuturesOrdered<_> = devices
                        .into_iter()
                        .map(|device| async move {
                            let id = to_js_string(device.get("node_id"));
                            let res = controller_ref.get_device_capabilities(&id).await;
                            (device, res)
                        })
                        .collect();
                    while let Some((device, res)) = ordered.next().await {
                        print_info_result(&device, res, true);
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    report("get device capabilities", result)
}
