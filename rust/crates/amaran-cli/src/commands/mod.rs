//! Command handlers. `mod.rs` holds the shared pieces of `cmdUtils.ts` and `cli.ts`
//! (`createController`, `runDeviceAction`, exit-code handling).

pub mod auto_cct;
pub mod ble;
pub mod config;
pub mod desktop;
pub mod device;
pub mod effect;
pub mod fan;
pub mod library;
pub mod schedule;
pub mod service;
pub mod weather;

use std::sync::atomic::{AtomicI32, Ordering};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value};

use crate::ble_http::{BleHttp, CmdResult, DEFAULT_BLE_URL, Data, Device};
use crate::cli::{Command, StdOpts};
use crate::config::{Config, load_config};
use crate::controller::Controller;
use crate::desktop::Desktop;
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

/// `parseBackend`, then the backend `createController` selects (`--backend`, else the config's
/// `backend`, else BLE).
fn selected_backend(opts: &StdOpts, forced_backend: Option<&str>) -> Result<(String, Config)> {
    let requested = forced_backend.or(opts.backend.as_deref());
    if let Some(backend) = requested
        && !matches!(backend, "ble" | "desktop" | "websocket")
    {
        bail!("Backend must be \"ble\" or \"desktop\" (\"websocket\" remains an alias)");
    }
    let config = load_config()?.unwrap_or_default();
    let selected = requested
        .or(config.backend.as_deref())
        .unwrap_or("ble")
        .to_string();
    Ok((selected, config))
}

/// `saveWsUrl` in `cli.ts`.
pub fn save_ws_url(url: &str) -> Result<()> {
    let mut config = load_config()?.unwrap_or_default();
    config.ws_url = Some(url.to_string());
    config::save_cli_config(&config, &[format!("WebSocket URL: {url}")])
}

/// `createController` for the Amaran Desktop backend.
pub async fn connect_desktop(
    url: Option<&str>,
    client_id: Option<&str>,
    debug: bool,
    config: &Config,
) -> Result<Desktop> {
    let url = url
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| config.ws_url.clone().filter(|u| !u.is_empty()));
    let client_id = client_id
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .or_else(|| config.client_id.clone().filter(|c| !c.is_empty()))
        .unwrap_or_else(|| "amaran-cli".to_string());
    let debug = debug || config.debug == Some(true);
    crate::desktop::create_controller(url, client_id, debug, save_ws_url).await
}

/// `parseBackend` + `createController`: the BLE HTTP or the Amaran Desktop backend.
pub async fn create_controller(opts: &StdOpts, forced_backend: Option<&str>) -> Result<Controller> {
    let (selected, config) = selected_backend(opts, forced_backend)?;
    if selected == "ble" {
        return Ok(Controller::Ble(connect_ble(opts, config).await?));
    }
    let desktop = connect_desktop(
        opts.url.as_deref(),
        opts.client_id.as_deref(),
        opts.debug,
        &config,
    )
    .await?;
    Ok(Controller::Desktop(desktop))
}

/// `createController(..., 'ble')`, used by the `ble` commands.
pub async fn create_ble_controller(opts: &StdOpts) -> Result<BleHttp> {
    let (_, config) = selected_backend(opts, Some("ble"))?;
    connect_ble(opts, config).await
}

/// `createController` for the BLE HTTP backend.
async fn connect_ble(opts: &StdOpts, config: Config) -> Result<BleHttp> {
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
pub fn select_target(devices: &[Device], query: Option<&str>) -> Target {
    let Some(query) = query.filter(|q| !q.is_empty() && q.to_lowercase() != "all") else {
        return Target::All;
    };
    let Some(device) = find_device(devices, query) else {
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

/// Dispatches a parsed command, then closes any Amaran Desktop connection it opened (the
/// `finally { await controller.disconnect() }` of the TypeScript handlers).
pub async fn dispatch(command: Command) -> Result<()> {
    let result = run_command(command).await;
    crate::desktop::disconnect_all().await;
    result
}

async fn run_command(command: Command) -> Result<()> {
    match command {
        Command::AutoCct(args) => auto_cct::run(args).await,
        Command::Ble { command } => ble::run(command).await,
        Command::Cct(args) => device::cct(args).await,
        Command::Color(args) => device::color(args).await,
        Command::Completions { shell } => {
            use std::io::Write as _;
            let mut cmd = crate::cli::command();
            let mut buf = Vec::new();
            clap_complete::generate(shell, &mut cmd, "amaran-cli", &mut buf);
            if let Err(err) = std::io::stdout().write_all(&buf)
                && err.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(err.into());
            }
            Ok(())
        }
        Command::Config(args) => config::run(args),
        Command::Desktop { command } => desktop::run(command).await,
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
