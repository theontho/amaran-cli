//! Command handlers. `mod.rs` holds the shared pieces of `cmdUtils.ts` and `cli.ts`
//! (`createController`, `runDeviceAction`, exit-code handling).

pub mod auto_cct;
pub mod ble;
pub mod config;
pub mod device;
pub mod effect;
pub mod fan;
pub mod library;
pub mod schedule;
pub mod service;
pub mod stubs;
pub mod weather;

use std::sync::atomic::{AtomicI32, Ordering};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};

use crate::ble_http::{BleHttp, CmdResult, DEFAULT_BLE_URL, Data, Device};
use crate::cli::{Command, StdOpts};
use crate::config::load_config;
use crate::devices::{display_name, find_device, node_id};
use crate::js;
use crate::style::{blue, red};

static EXIT_CODE: AtomicI32 = AtomicI32::new(0);

/// `process.exitCode = code`.
pub fn set_exit_code(code: i32) {
    EXIT_CODE.store(code, Ordering::SeqCst);
}

pub fn exit_code() -> i32 {
    EXIT_CODE.load(Ordering::SeqCst)
}

/// `console.error(chalk.red(message)); process.exit(1)`.
pub fn exit_with(message: &str) -> ! {
    eprintln!("{}", red(message));
    std::process::exit(1);
}

/// Converts a callback-style result into an `anyhow` result (commandCallbackResult).
pub fn ok(result: CmdResult) -> Result<Data> {
    result.map_err(|message| anyhow!(message))
}

/// `console.log(JSON.stringify(value, null, 2))`.
pub fn print_json(value: Option<&Value>) {
    println!("{}", js::stringify_pretty(value));
}

/// `parseBackend` + `createController` for the BLE backend.
pub async fn create_controller(opts: &StdOpts, forced_backend: Option<&str>) -> Result<BleHttp> {
    let requested = forced_backend.or(opts.backend.as_deref());
    if let Some(backend) = requested
        && !matches!(backend, "ble" | "desktop" | "websocket")
    {
        bail!("Backend must be \"ble\" or \"desktop\" (\"websocket\" remains an alias)");
    }
    let config = load_config()?.unwrap_or_default();
    let selected = requested.or(config.backend.as_deref()).unwrap_or("ble");
    if selected != "ble" {
        bail!(
            "The Amaran Desktop (WebSocket) backend is not yet implemented in the Rust port; use --backend ble or the Node CLI"
        );
    }
    let url = opts
        .url
        .clone()
        .filter(|u| !u.is_empty())
        .or(config.ble_url.clone())
        .unwrap_or_else(|| DEFAULT_BLE_URL.to_string());
    if opts.debug {
        println!(
            "{}",
            blue(&format!("Connecting to BLE HTTP backend at {url}"))
        );
    }
    BleHttp::connect(Some(&url), config.ble_api_key)
        .await
        .map_err(|message| anyhow!(message))
}

/// The device selected by `runDeviceAction`.
pub enum Target {
    All,
    One(Device),
}

/// `runDeviceAction` target resolution: `all`/omitted selects every light; an unknown or
/// id-less device prints an error and exits 1 immediately.
pub fn select_target(controller: &BleHttp, query: Option<&str>) -> Target {
    let Some(query) = query.filter(|q| !q.is_empty() && q.to_lowercase() != "all") else {
        return Target::All;
    };
    let Some(device) = find_device(controller.devices(), query) else {
        exit_with(&format!("Device \"{query}\" not found"));
    };
    if !js::truthy(device.get("node_id")) {
        exit_with(&format!("Device \"{query}\" has no node_id"));
    }
    Target::One(device)
}

/// The `catch` of `runDeviceAction`: prints `✗ Failed to <action>: <message>` and rethrows.
pub fn report<T>(action_name: &str, result: Result<T>) -> Result<T> {
    if let Err(error) = &result {
        eprintln!("{}", red(&format!("✗ Failed to {action_name}: {error}")));
    }
    result
}

/// `node_id` of a device already validated by [`select_target`].
pub fn nid(device: &Device) -> String {
    node_id(device).map_or_else(|| js::to_js_string(device.get("node_id")), str::to_string)
}

pub fn name(device: &Device) -> String {
    display_name(device)
}

/// `targetList`-style parsing used by scene/quickshot/ble commands.
pub fn target_list(value: &str, filter_empty: bool) -> Result<Value> {
    if value.trim().to_lowercase() == "all" {
        return Ok(Value::String("all".into()));
    }
    let keys: Vec<Value> = value
        .split(',')
        .map(str::trim)
        .filter(|k| !filter_empty || !k.is_empty())
        .map(|k| Value::String(k.to_string()))
        .collect();
    if filter_empty && keys.is_empty() {
        bail!("Targets must contain at least one fixture or group");
    }
    Ok(Value::Array(keys))
}

/// `z.record(z.unknown()).parse(JSON.parse(text))`.
pub fn parse_json_object(text: &str) -> Result<Map<String, Value>> {
    match js::parse_json(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(other) => {
            let received = match other {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            bail!(
                "{}",
                js::stringify_pretty(Some(&serde_json::json!([{
                    "code": "invalid_type",
                    "expected": "object",
                    "received": received,
                    "path": [],
                    "message": format!("Expected object, received {received}"),
                }])))
            )
        }
        Err(error) => bail!("{error}"),
    }
}

/// Dispatches a parsed command.
pub async fn dispatch(command: Command) -> Result<()> {
    match command {
        Command::AutoCct(args) => auto_cct::run(args).await,
        Command::Ble { command } => ble::run(command).await,
        Command::Cct(args) => device::cct(args).await,
        Command::Color(args) => device::color(args).await,
        Command::Config(args) => config::run(args),
        Command::Desktop { command } => stubs::desktop(command),
        Command::Effect { command } => effect::run(command).await,
        Command::Fan { command } => fan::run(command).await,
        Command::Group { command } => library::group(command).await,
        Command::Hsi(args) => device::hsi(args).await,
        Command::Info(args) => device::info(args).await,
        Command::Intensity(args) => device::intensity(args).await,
        Command::List(args) => device::list(args).await,
        Command::Off(args) => device::power(args, false).await,
        Command::On(args) => device::power(args, true).await,
        Command::Preset { command } => library::preset(command).await,
        Command::Quickshot { command } => library::quickshot(command).await,
        Command::Scene { command } => library::scene(command).await,
        Command::Schedule { command } => schedule::run(command).await,
        Command::Service { command } => service::run(command),
        Command::Status(args) => device::status(args).await,
        Command::Toggle(args) => device::toggle(args).await,
        Command::Weather(args) => weather::run(args).await,
    }
}
