//! `ble ...` (ports of `src/commands/deviceControl/ble.ts` and `program.ts`), including the
//! daemon itself (`serve`), its macOS service and the one-time mesh import. Local camera and
//! microphone capture run in the CLI and push samples to the daemon.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures_util::stream::{self, StreamExt};
use serde_json::{Map, Value, json};

use super::{
    Target, create_ble_controller, name as device_name, nid, ok, parse_json_object, print_json,
    report, select_target, set_exit_code,
};
use crate::ble_http::{BleHttp, CmdResult, DEFAULT_BLE_URL, trim_trailing_slashes};
use crate::cli::{BleCommand, MeshCommand, ProgramOpts, StdOpts};
use crate::config::load_config;
use crate::js::{self, defined, to_js_string};
use amaran_ble::BleError;
use amaran_ble::clock::Signal;
use amaran_ble::programs::MediaProcess;
use amaran_mesh::media::MediaSource;

/// The BLE state directory: `--dir`, else the default config's `ble/`.
fn ble_directory(dir: Option<String>) -> std::path::PathBuf {
    dir.map_or_else(
        || amaran_ble::daemon::mesh_directory(&amaran_ble::daemon::default_config_dir()),
        std::path::PathBuf::from,
    )
}

/// `realpathSync` with Node's error text.
fn realpath(path: &str) -> Result<String> {
    match std::fs::canonicalize(path) {
        Ok(p) => Ok(p.to_string_lossy().into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("ENOENT: no such file or directory, realpath '{path}'")
        }
        Err(e) => bail!("{e}"),
    }
}

/// `options.targets === 'all' ? 'all' : split(',').map(trim)`.
fn split_targets(value: &str) -> Value {
    if value == "all" {
        json!("all")
    } else {
        Value::Array(value.split(',').map(|k| json!(k.trim())).collect())
    }
}

/// `targets()` in program.ts: undefined or `all` selects every fixture.
fn program_targets(value: Option<&str>) -> Value {
    value.map_or_else(|| json!("all"), split_targets)
}

async fn print_result(std: &StdOpts, call: impl AsyncFnOnce(&BleHttp) -> CmdResult) -> Result<()> {
    let controller = create_ble_controller(std).await?;
    let data = ok(call(&controller).await)?;
    print_json(data.as_ref());
    Ok(())
}

pub async fn run(command: BleCommand) -> Result<()> {
    match command {
        BleCommand::Health(args) => {
            let controller = create_ble_controller(&args.std).await?;
            let data = match controller.initial_health() {
                Some(health) => Some(json!({ "data": health })),
                None => ok(controller.get_health().await)?,
            };
            print_json(data.as_ref());
            Ok(())
        }
        BleCommand::WaitReady { timeout, std } => {
            let seconds = js::js_number(&timeout);
            if !seconds.is_finite() || !(0.0..=60.0).contains(&seconds) {
                bail!("Timeout must be between 0 and 60 seconds");
            }
            let wait_ms = (seconds * 1000.0).round() as u64;
            let controller = create_ble_controller(&std).await?;
            let data = match controller.initial_health() {
                Some(health)
                    if health.get("connected").and_then(Value::as_bool) == Some(true)
                        || wait_ms == 0 =>
                {
                    Some(json!({ "data": health }))
                }
                _ => ok(controller.wait_ready(wait_ms).await)?,
            };
            let connected = data
                .as_ref()
                .and_then(|value| value.get("data"))
                .and_then(|value| value.get("connected"))
                .and_then(Value::as_bool)
                == Some(true);
            if !connected {
                let reason = data
                    .as_ref()
                    .and_then(|value| value.get("data"))
                    .and_then(|value| value.get("connection"))
                    .and_then(|value| value.get("lastError"))
                    .and_then(Value::as_str);
                match reason {
                    Some(reason) => {
                        bail!("BLE daemon is not connected after waiting {timeout}s: {reason}")
                    }
                    None => bail!("BLE daemon is not connected after waiting {timeout}s"),
                }
            }
            print_json(data.as_ref());
            Ok(())
        }
        BleCommand::CircadianTick(args) => {
            print_result(&args.std, async |c| c.trigger_circadian_tick().await).await
        }
        BleCommand::Disconnect { device, std } => {
            let controller = create_ble_controller(&std).await?;
            let result = async {
                match select_target(controller.devices(), Some(&device)) {
                    Target::One(target) => {
                        if target.get("device_type").and_then(Value::as_str) == Some("ble-group") {
                            bail!("Disconnect applies to a single physical fixture, not a group");
                        }
                        let id = nid(&target);
                        let data = ok(controller.disconnect_light(&id).await)?;
                        if std.json {
                            print_json(data.as_ref());
                        } else {
                            println!(
                                "{}",
                                crate::style::green(&format!(
                                    "✓ {} ({id}) marked disconnected (away)",
                                    device_name(&target)
                                ))
                            );
                        }
                        Ok(())
                    }
                    Target::All => bail!("Specify a single fixture to disconnect"),
                }
            }
            .await;
            report("disconnect fixture", result)
        }
        BleCommand::Reconnect { device, force, std } => {
            let controller = create_ble_controller(&std).await?;
            let result = async {
                match select_target(controller.devices(), Some(&device)) {
                    Target::One(target) => {
                        if target.get("device_type").and_then(Value::as_str) == Some("ble-group") {
                            bail!("Reconnect applies to a single physical fixture, not a group");
                        }
                        let id = nid(&target);
                        let data = ok(controller.reconnect_light(&id, force).await)?;
                        if std.json {
                            print_json(data.as_ref());
                        } else {
                            let suffix = if force {
                                "reconnected (forced; live BLE check skipped)"
                            } else {
                                "reconnected (verified over BLE)"
                            };
                            println!(
                                "{}",
                                crate::style::green(&format!(
                                    "✓ {} ({id}) {suffix}",
                                    device_name(&target)
                                ))
                            );
                        }
                        Ok(())
                    }
                    Target::All => bail!("Specify a single fixture to reconnect"),
                }
            }
            .await;
            report("reconnect fixture", result)
        }
        BleCommand::Dashboard { open, std } => {
            let controller = create_ble_controller(&std).await?;
            if controller.initial_health().is_none() {
                ok(controller.get_health().await)?;
            }
            let configured = load_config()?.and_then(|c| c.ble_url);
            let base = std
                .url
                .clone()
                .filter(|u| !u.is_empty())
                .or(configured)
                .unwrap_or_else(|| DEFAULT_BLE_URL.to_string());
            let url = format!("{}/dashboard", trim_trailing_slashes(&base));
            if open {
                let opener = if cfg!(target_os = "macos") {
                    "open"
                } else if cfg!(windows) {
                    "explorer.exe"
                } else {
                    "xdg-open"
                };
                let _ = std::process::Command::new(opener)
                    .arg(&url)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            println!("{url}");
            Ok(())
        }
        BleCommand::ImportDesktop {
            database,
            apply,
            replace,
            allow_partial,
            prefix,
            std,
        } => {
            let controller = create_ble_controller(&std).await?;
            let database = realpath(&database)?;
            let data = ok(controller
                .import_desktop(&database, apply, replace, allow_partial, &prefix)
                .await)?;
            print_json(data.as_ref());
            Ok(())
        }
        BleCommand::Mesh { command } => match command {
            MeshCommand::Discover(args) => {
                print_result(&args.std, async |c| c.discover_unprovisioned().await).await
            }
            MeshCommand::Inspect(args) => {
                print_result(&args.std, async |c| c.inspect_mesh().await).await
            }
            MeshCommand::Template { key, dir, debug } => {
                let directory = ble_directory(dir);
                let adapter = amaran_ble::daemon::default_adapter()?;
                let plan =
                    amaran_ble::provision::inspect_template(adapter, &directory, &key, debug)
                        .await?;
                println!("{}", serde_json::to_string_pretty(&plan)?);
                Ok(())
            }
            MeshCommand::Provision {
                uuid,
                key,
                name,
                model,
                template,
                address,
                mac,
                groups,
                reserve,
                dir,
                debug,
            } => {
                let model: amaran_mesh::LightModel =
                    serde_json::from_value(json!(model)).map_err(|_| {
                        anyhow!("Unknown model {model}; use 200x, 200x-s, 150c or ray-120c")
                    })?;
                let groups = groups
                    .map(|text| {
                        text.split(',')
                            .map(|g| {
                                let g = g.trim().trim_start_matches("0x");
                                u16::from_str_radix(g, 16)
                                    .map_err(|_| anyhow!("Invalid group address {g}"))
                            })
                            .collect::<Result<Vec<u16>>>()
                    })
                    .transpose()?;
                let directory = ble_directory(dir);
                let adapter = amaran_ble::daemon::default_adapter()?;
                let report = amaran_ble::provision::provision(
                    adapter,
                    &directory,
                    amaran_ble::provision::ProvisionOptions {
                        uuid,
                        key,
                        name,
                        model,
                        mac,
                        address,
                        template,
                        groups,
                        reserved: reserve,
                        debug,
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                Ok(())
            }
            MeshCommand::ImportKeys { database, std } => {
                let controller = create_ble_controller(&std).await?;
                let database = realpath(&database)?;
                print_json(ok(controller.import_device_keys(&database).await)?.as_ref());
                Ok(())
            }
        },
        BleCommand::Transition {
            action,
            seconds,
            targets,
            args,
            std,
        } => {
            let controller = create_ble_controller(&std).await?;
            let args = parse_json_object(&args)?;
            let data = ok(controller
                .transition(
                    split_targets(&targets),
                    &action,
                    Value::Object(args),
                    js::js_number(&seconds),
                )
                .await)?;
            print_json(data.as_ref());
            Ok(())
        }
        BleCommand::Override {
            action,
            targets,
            minutes,
            std,
        } => {
            if !matches!(action.as_str(), "hold" | "resume" | "status") {
                bail!("Override action must be hold, resume or status");
            }
            let controller = create_ble_controller(&std).await?;
            let minutes = match action.as_str() {
                "status" => None,
                "resume" => Some(json!(0)),
                _ => {
                    let trimmed = minutes.trim().to_ascii_lowercase();
                    if matches!(
                        trimmed.as_str(),
                        "never" | "none" | "indefinite" | "forever"
                    ) {
                        Some(Value::String("never".into()))
                    } else {
                        let value = js::js_number(&minutes);
                        if !value.is_finite()
                            || !(1.0..=amaran_ble::controller::MAX_OVERRIDE_MINUTES)
                                .contains(&value)
                        {
                            bail!(
                                "Hold duration must be between 1 and 525600 minutes, or \"never\""
                            );
                        }
                        Some(js::num(value))
                    }
                }
            };
            print_json(ok(controller.overrides(split_targets(&targets), minutes).await)?.as_ref());
            Ok(())
        }
        BleCommand::Info(args) => {
            let controller = create_ble_controller(&args.std).await?;
            let result = async {
                match select_target(controller.devices(), args.device.as_deref()) {
                    Target::One(device) => {
                        print_json(ok(controller.get_product_info(&nid(&device)).await)?.as_ref());
                    }
                    Target::All => {
                        let lights: Vec<_> = controller
                            .devices()
                            .iter()
                            .filter(|d| {
                                d.get("device_type").and_then(Value::as_str) == Some("ble-light")
                                    && d.get("disconnected") != Some(&Value::Bool(true))
                            })
                            .cloned()
                            .collect();
                        let controller_ref = &controller;
                        let mut ordered = stream::iter(lights)
                            .map(|device| async move {
                                let id = nid(&device);
                                let res = controller_ref.get_product_info(&id).await;
                                (device, res)
                            })
                            .buffered(6);
                        while let Some((device, res)) = ordered.next().await {
                            let data = ok(res)?;
                            println!(
                                "{} {}",
                                to_js_string(device.get("node_id")),
                                js::stringify_pretty(data.as_ref())
                            );
                        }
                    }
                }
                Ok(())
            }
            .await;
            report("read product information", result)
        }
        BleCommand::Gm { device, value, std } => {
            let controller = create_ble_controller(&std).await?;
            let result = async {
                match select_target(controller.devices(), Some(&device)) {
                    Target::One(d) => {
                        print_json(
                            ok(controller.set_gm(&nid(&d), js::js_number(&value)).await)?.as_ref(),
                        );
                        Ok(())
                    }
                    Target::All => bail!("Select the 150c; the 200x S fixtures do not support G/M"),
                }
            }
            .await;
            report("adjust G/M", result)
        }
        BleCommand::Batch {
            action,
            targets,
            args,
            broadcast,
            std,
        } => {
            let controller = create_ble_controller(&std).await?;
            let args = parse_json_object(&args)?;
            let data = ok(controller
                .batch(
                    split_targets(&targets),
                    &action,
                    Value::Object(args),
                    broadcast,
                )
                .await)?;
            print_json(data.as_ref());
            Ok(())
        }
        BleCommand::Fade {
            brightness,
            seconds,
            targets,
            std,
        } => {
            let controller = create_ble_controller(&std).await?;
            let data = ok(controller
                .fade(
                    split_targets(&targets),
                    js::js_number(&brightness),
                    js::js_number(&seconds),
                )
                .await)?;
            print_json(data.as_ref());
            Ok(())
        }
        BleCommand::Program { file, program } => {
            let text = std::fs::read_to_string(&file).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    anyhow!("ENOENT: no such file or directory, open '{file}'")
                }
                _ => anyhow!("{e}"),
            })?;
            let mut body = parse_json_object(&text)?;
            body.insert("kind".into(), json!("timeline"));
            let targets = match &program.targets {
                None => defined(body.get("targets"))
                    .cloned()
                    .unwrap_or_else(|| json!("all")),
                Some(t) => program_targets(Some(t)),
            };
            body.insert("targets".into(), targets);
            let restore = if program.no_restore {
                json!(false)
            } else {
                defined(body.get("restore")).cloned().unwrap_or(json!(true))
            };
            body.insert("restore".into(), restore);
            run_program(&program, body).await
        }
        BleCommand::Audio {
            file,
            media,
            program,
        } => {
            let file = realpath(&file)?;
            let mut body = Map::new();
            body.insert("kind".into(), json!("audio"));
            body.insert(
                "targets".into(),
                program_targets(program.targets.as_deref()),
            );
            body.insert(
                "source".into(),
                json!({ "kind": "audio-file", "file": file }),
            );
            body.insert("duration".into(), js::num(js::js_number(&media.seconds)));
            body.insert("maxBrightness".into(), js::num(js::js_number(&media.max)));
            body.insert("gain".into(), js::num(js::js_number(&media.gain)));
            body.insert("restore".into(), json!(!program.no_restore));
            run_program(&program, body).await
        }
        BleCommand::Microphone {
            device,
            media,
            program,
        } => {
            let device = device
                .as_deref()
                .map_or(json!(0), |d| js::num(js::js_number(d)));
            let mut body = Map::new();
            body.insert("kind".into(), json!("audio"));
            body.insert(
                "targets".into(),
                program_targets(program.targets.as_deref()),
            );
            body.insert(
                "source".into(),
                json!({ "kind": "microphone", "device": device }),
            );
            body.insert("duration".into(), js::num(js::js_number(&media.seconds)));
            body.insert("maxBrightness".into(), js::num(js::js_number(&media.max)));
            body.insert("gain".into(), js::num(js::js_number(&media.gain)));
            body.insert("restore".into(), json!(!program.no_restore));
            run_program(&program, body).await
        }
        BleCommand::Picker {
            targets,
            image,
            camera,
            region,
            seconds,
            max,
            background,
            no_restore,
            std,
        } => {
            let image = image.filter(|i| !i.is_empty());
            if image.is_some() && camera.as_deref().is_some_and(|c| !c.is_empty()) {
                bail!("Choose an image or a camera, not both");
            }
            let region = match region {
                None => None,
                Some(raw) => {
                    let values: Vec<&str> = raw.split(',').map(str::trim).collect();
                    if values.len() != 4
                        || values
                            .iter()
                            .any(|v| v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()))
                    {
                        bail!("Region must be x,y,width,height integers");
                    }
                    let n = |i: usize| js::num(js::js_number(values[i]));
                    Some(json!({ "x": n(0), "y": n(1), "width": n(2), "height": n(3) }))
                }
            };
            let mut source = Map::new();
            match image {
                Some(image) => {
                    source.insert("kind".into(), json!("image-file"));
                    source.insert("file".into(), json!(realpath(&image)?));
                }
                None => {
                    let device = camera
                        .as_deref()
                        .filter(|c| !c.is_empty())
                        .map_or(json!(0), |c| js::num(js::js_number(c)));
                    source.insert("kind".into(), json!("camera"));
                    source.insert("device".into(), device);
                }
            }
            if let Some(region) = region {
                source.insert("region".into(), region);
            }
            let mut body = Map::new();
            body.insert("kind".into(), json!("picker"));
            body.insert("targets".into(), program_targets(Some(&targets)));
            body.insert("source".into(), Value::Object(source));
            body.insert("duration".into(), js::num(js::js_number(&seconds)));
            body.insert("maxBrightness".into(), js::num(js::js_number(&max)));
            body.insert("restore".into(), json!(!no_restore));
            let program = ProgramOpts {
                targets: Some(targets),
                background,
                no_restore,
                std,
            };
            run_program(&program, body).await
        }
        BleCommand::Jobs { action, id, std } => {
            if !matches!(action.as_str(), "list" | "status" | "stop")
                || (action != "list" && id.is_none())
            {
                bail!("Use jobs list, jobs status ID, or jobs stop ID");
            }
            let controller = create_ble_controller(&std).await?;
            let data = ok(match action.as_str() {
                "stop" => {
                    controller
                        .stop_program(id.as_deref().unwrap_or_default())
                        .await
                }
                "list" => controller.get_programs(None).await,
                _ => controller.get_programs(id.as_deref()).await,
            })?;
            print_json(data.as_ref());
            Ok(())
        }
        BleCommand::Mqtt {
            broker,
            username,
            password,
            mqtt_client_id,
            topic_prefix,
            discovery_prefix,
            poll_seconds,
            std,
        } => {
            let env_nonempty = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
            let broker = broker
                .filter(|v| !v.is_empty())
                .or_else(|| env_nonempty("AMARAN_MQTT_BROKER"))
                .ok_or_else(|| {
                    anyhow!("MQTT broker address is required (--broker or AMARAN_MQTT_BROKER)")
                })?;
            let username = username.or_else(|| env_nonempty("AMARAN_MQTT_USERNAME"));
            let password = password.or_else(|| env_nonempty("AMARAN_MQTT_PASSWORD"));
            let config = load_config()?.unwrap_or_default();
            let ble_url = std
                .url
                .clone()
                .filter(|u| !u.is_empty())
                .or(config.ble_url)
                .unwrap_or_else(|| DEFAULT_BLE_URL.to_string());
            crate::mqtt::run_mqtt_bridge(crate::mqtt::MqttBridgeOptions {
                broker,
                username,
                password,
                client_id: mqtt_client_id,
                topic_prefix,
                discovery_prefix,
                poll_seconds,
                ble_url,
                ble_api_key: config.ble_api_key,
            })
            .await
        }
        BleCommand::Service { action } => {
            if !cfg!(any(target_os = "macos", target_os = "linux")) {
                bail!("BLE service management is supported on macOS (launchd) and Linux (systemd)");
            }
            let action = amaran_ble::service::ServiceAction::parse(&action)?;
            let exe = std::env::current_exe()?;
            let program = vec![
                exe.to_string_lossy().into_owned(),
                "ble".to_string(),
                "serve".to_string(),
                "--service-mode".to_string(),
            ];
            amaran_ble::service::manage_service(action, &program, &crate::config::config_dir())
                .await?;
            Ok(())
        }
        BleCommand::Import { config, source } => {
            let source = js::js_number(&source);
            if source.fract() != 0.0 || !(0.0..=f64::from(u16::MAX)).contains(&source) {
                bail!("source: Number must be an integer between 2 and 32767");
            }
            let directory = amaran_ble::daemon::mesh_directory(&crate::config::config_dir());
            let (output, count) = amaran_ble::setup::import_mesh(
                std::path::Path::new(&config),
                source as u16,
                &directory,
            )?;
            println!(
                "Imported {count} fixtures to {}. Keep this private; back up its sequence state with it.",
                output.display()
            );
            Ok(())
        }
        BleCommand::Serve {
            port,
            dashboard_dir,
            debug,
        } => {
            let port = js::js_number(&port);
            if port.fract() != 0.0 || !(1.0..=65535.0).contains(&port) {
                bail!("Port must be an integer from 1 to 65535");
            }
            let code = crate::ble_daemon::serve(port as u16, debug, dashboard_dir).await?;
            // Exit like `process.exit`: a stuck native stack must not hold the process open
            // through runtime shutdown.
            std::process::exit(code);
        }
    }
}

/// `z.object({ data: Status }).parse(result).data` with zod's passthrough key order.
fn program_status(data: Option<&Value>) -> Result<Map<String, Value>> {
    let Some(Value::Object(status)) = data.and_then(|d| d.get("data")) else {
        bail!("Invalid program status from BLE daemon");
    };
    let id_ok = status.get("id").is_some_and(Value::is_string);
    let state_ok = matches!(
        status.get("state").and_then(Value::as_str),
        Some("preparing" | "running" | "restoring" | "completed" | "cancelled" | "failed")
    );
    let error_ok = status.get("error").is_none_or(Value::is_string);
    if !(id_ok && state_ok && error_ok) {
        bail!("Invalid program status from BLE daemon");
    }
    let mut out = Map::new();
    for key in ["id", "state", "error"] {
        if let Some(v) = status.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    for (k, v) in status {
        if !out.contains_key(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(out)
}

fn state_of(status: &Map<String, Value>) -> &str {
    status
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn id_of(status: &Map<String, Value>) -> String {
    status
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Captures `source` with ffmpeg and posts the latest sample to the daemon's
/// job until the job ends, the capture ends, or the CLI is interrupted.
async fn stream_samples(
    controller: &BleHttp,
    source: &MediaSource,
    status: &mut Map<String, Value>,
    interrupted: &Arc<AtomicBool>,
) -> Result<()> {
    let capture = Signal::new();
    let watcher = {
        let (capture, interrupted) = (capture.clone(), interrupted.clone());
        tokio::spawn(async move {
            while !interrupted.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            capture.abort_with(BleError::msg("CLI capture interrupted"));
        })
    };
    let result = async {
        let mut process = MediaProcess::spawn(source).map_err(|error| anyhow!("{error}"))?;
        let streamed = async {
            if !matches!(state_of(status), "preparing" | "running") {
                return Ok(());
            }
            let id = id_of(status);
            while let Some(sample) = process
                .next(&capture)
                .await
                .map_err(|error| anyhow!("{error}"))?
            {
                let sample = serde_json::to_value(sample)?;
                if let Err(error) = ok(controller.program_sample(&id, sample).await) {
                    *status =
                        program_status(ok(controller.get_programs(Some(&id)).await)?.as_ref())?;
                    if !matches!(state_of(status), "preparing" | "running") {
                        break;
                    }
                    return Err(error);
                }
            }
            Ok(())
        };
        // Ctrl-C must not wait for a stalled daemon request to time out.
        let streamed = tokio::select! {
            result = streamed => result,
            () = capture.cancelled() => Err(anyhow!("CLI capture interrupted")),
        };
        process.stop().await;
        streamed
    }
    .await;
    watcher.abort();
    result
}

fn watch_interrupts() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    let sigint = flag.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            sigint.store(true, Ordering::SeqCst);
        }
    });
    #[cfg(unix)]
    {
        let sigterm = flag.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut stream) = signal(SignalKind::terminate()) {
                stream.recv().await;
                sigterm.store(true, Ordering::SeqCst);
            }
        });
    }
    flag
}

/// `run()` from program.ts. Timelines and media files run in the daemon; live
/// camera and microphone capture runs here, and the daemon gets the samples.
async fn run_program(options: &ProgramOpts, mut body: Map<String, Value>) -> Result<()> {
    let source = body
        .get("source")
        .filter(|source| !source.is_null())
        .map(MediaSource::from_json)
        .transpose()
        .map_err(|error| anyhow!("{error}"))?;
    let local = source.filter(|source| {
        matches!(
            source,
            MediaSource::Camera { .. } | MediaSource::Microphone { .. }
        )
    });
    if local.is_some() && options.background {
        bail!(
            "Live camera/microphone capture stays with this CLI; use files or timelines for background jobs"
        );
    }
    if let Some(local) = &local {
        // Check the capture before starting the job: starting it replaces any
        // program already running on the targets.
        MediaProcess::check(local).map_err(|error| anyhow!("{error}"))?;
        let media = if matches!(local, MediaSource::Camera { .. }) {
            "image"
        } else {
            "audio"
        };
        body.insert(
            "source".into(),
            json!({ "kind": "samples", "media": media }),
        );
    }
    let controller = create_ble_controller(&options.std).await?;
    let interrupted = watch_interrupts();
    let mut status =
        program_status(ok(controller.start_program(Value::Object(body)).await)?.as_ref())?;
    if interrupted.load(Ordering::SeqCst) {
        ok(controller.stop_program(&id_of(&status)).await)?;
        set_exit_code(130);
        return Ok(());
    }
    if options.background {
        print_json(Some(&Value::Object(status)));
        return Ok(());
    }
    if let Some(local) = local {
        let result = stream_samples(&controller, &local, &mut status, &interrupted).await;
        if let Err(error) = result
            && !interrupted.load(Ordering::SeqCst)
        {
            ok(controller.stop_program(&id_of(&status)).await)?;
            return Err(error);
        }
    }
    while matches!(state_of(&status), "preparing" | "running" | "restoring") {
        if interrupted.load(Ordering::SeqCst) {
            status = program_status(ok(controller.stop_program(&id_of(&status)).await)?.as_ref())?;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        status =
            program_status(ok(controller.get_programs(Some(&id_of(&status))).await)?.as_ref())?;
    }
    print_json(Some(&Value::Object(status.clone())));
    match state_of(&status) {
        "failed" => {
            let message = status
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Program failed");
            bail!("{message}")
        }
        "cancelled" => set_exit_code(if interrupted.load(Ordering::SeqCst) {
            130
        } else {
            1
        }),
        _ => {}
    }
    Ok(())
}
