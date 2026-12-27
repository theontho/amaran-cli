//! `schedule print|graph|simulate` (ports of `printSchedule.ts`, `graphSchedule.ts` and
//! `simulateSchedule.ts`).

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use amaran_circadian::js::{number_to_string as num, parse_float, parse_int, round};
use amaran_circadian::schedule::simulation_range;
use amaran_circadian::text_schedule::format_local_time;
use amaran_circadian::{
    CloudCoverInput, MakeScheduleOptions, Schedule, TextScheduleOptions, format_location,
    make_schedule, text_schedule,
};
use anyhow::{Result, anyhow};
use futures_util::future::try_join_all;

use crate::ble_http::Device;
use crate::circadian::{live_deps, load_settings, local_tz};
use crate::cli::{ScheduleCommand, StdOpts};
use crate::commands::{create_controller, exit_with, nid};
use crate::controller::Controller;
use crate::devices::{display_name, find_device, light_devices};
use crate::graph::{GraphOptions, Metrics, render_png};
use crate::style::{blue, color_enabled, cyan, gray, green, red, yellow};

/// `DEVICE_DEFAULTS.updateInterval`.
const UPDATE_INTERVAL_MS: u64 = 500;

pub async fn run(command: ScheduleCommand) -> Result<()> {
    match command {
        ScheduleCommand::Print {
            lat,
            lon,
            date,
            interval,
            curve,
            max_lux,
            csv,
            output,
            cloud_cover,
            precipitation,
            privacy_off,
        } => {
            let options = MakeScheduleOptions {
                lat,
                lon,
                date,
                interval_minutes: Some(parse_int(&interval)),
                curves: Some(curve),
                include_special_times: Some(true),
                cloud_cover: cloud_cover.as_deref().map(CloudCoverInput::from),
                precipitation,
                max_lux_limit: max_lux_limit(max_lux.as_deref()),
                ..Default::default()
            };
            print(options, csv, output, privacy_off, interval).await
        }
        ScheduleCommand::Graph {
            lat,
            lon,
            date,
            curve,
            max_lux,
            output,
            width,
            height,
            metrics,
            cloud_cover,
            precipitation,
        } => {
            let options = MakeScheduleOptions {
                lat,
                lon,
                date,
                interval_minutes: Some(1.0),
                curves: curve,
                include_special_times: Some(false),
                buffer_minutes: Some(30.0),
                cloud_cover: cloud_cover.as_deref().map(CloudCoverInput::from),
                precipitation,
                max_lux_limit: max_lux_limit(max_lux.as_deref()),
                ..Default::default()
            };
            graph(options, output, &width, &height, &metrics).await
        }
        ScheduleCommand::Simulate {
            device,
            std,
            lat,
            lon,
            curve,
            max_lux,
            duration,
            cloud_cover,
            precipitation,
            privacy_off,
        } => {
            simulate(SimulateArgs {
                device,
                std,
                lat,
                lon,
                curve,
                max_lux,
                duration,
                cloud_cover,
                precipitation,
                privacy_off,
            })
            .await
        }
    }
}

/// `options.maxLux ? parseFloat(options.maxLux) : undefined`.
fn max_lux_limit(value: Option<&str>) -> Option<f64> {
    value.filter(|v| !v.is_empty()).map(parse_float)
}

async fn build(options: &MakeScheduleOptions) -> Schedule {
    let settings = match load_settings() {
        Ok((_, settings)) => settings,
        Err(error) => exit_with(&error.to_string()),
    };
    match make_schedule(options, &settings, &live_deps(), &local_tz()).await {
        Ok(schedule) => schedule,
        Err(error) => exit_with(&error.to_string()),
    }
}

async fn print(
    options: MakeScheduleOptions,
    csv: bool,
    output: Option<String>,
    privacy_off: bool,
    interval: String,
) -> Result<()> {
    let schedule = build(&options).await;
    let tz = local_tz();
    let text_options = TextScheduleOptions {
        csv,
        privacy_off,
        interval: Some(interval),
        color: color_enabled(),
    };
    match output.filter(|o| !o.is_empty()) {
        Some(file) => {
            let clean = text_schedule(
                &schedule,
                &TextScheduleOptions {
                    color: false,
                    ..text_options
                },
                &tz,
            );
            if let Err(error) = std::fs::write(&file, clean) {
                exit_with(&format!(
                    "Failed to write to file: {}",
                    node_fs_error(&error, "open", &file)
                ));
            }
            println!("{}", green(&format!("Schedule saved to {file}")));
        }
        None => println!("{}", text_schedule(&schedule, &text_options, &tz)),
    }
    Ok(())
}

/// Node's `fs` error message, e.g. `ENOENT: no such file or directory, open 'x'`.
fn node_fs_error(error: &std::io::Error, syscall: &str, path: &str) -> String {
    let (code, text) = match error.kind() {
        std::io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("EACCES", "permission denied"),
        std::io::ErrorKind::IsADirectory => ("EISDIR", "illegal operation on a directory"),
        std::io::ErrorKind::NotADirectory => ("ENOTDIR", "not a directory"),
        _ => return error.to_string(),
    };
    format!("{code}: {text}, {syscall} '{path}'")
}

async fn graph(
    options: MakeScheduleOptions,
    output: Option<String>,
    width: &str,
    height: &str,
    metrics: &str,
) -> Result<()> {
    let schedule = build(&options).await;
    let tz = local_tz();
    // `parseInt(x) || default` in the TypeScript renderer.
    let dimension = |value: &str, default: u32| {
        let n = parse_int(value);
        if (1.0..=16384.0).contains(&n) {
            n as u32
        } else {
            default
        }
    };
    let graph_options = GraphOptions {
        width: dimension(width, 1200),
        height: dimension(height, 600),
        metrics: Metrics::parse(metrics),
    };
    let png = match render_png(&schedule, &graph_options, &tz) {
        Ok(png) => png,
        Err(error) => {
            eprintln!("{} {error}", red("Error generating graph:"));
            std::process::exit(1);
        }
    };
    let mut filename = output.filter(|o| !o.is_empty()).unwrap_or_else(|| {
        let date = schedule.date.to_zoned(jiff::tz::TimeZone::UTC).date();
        format!("schedule-{date}.png")
    });
    if !filename.to_lowercase().ends_with(".png") {
        filename.push_str(".png");
    }
    let path = std::env::current_dir()
        .map(|cwd| cwd.join(&filename))
        .unwrap_or_else(|_| PathBuf::from(&filename));
    let path = normalize(&path);
    if let Err(error) = std::fs::write(&path, png) {
        eprintln!(
            "{} Error: {}",
            red("Error generating graph:"),
            node_fs_error(&error, "open", &path.display().to_string())
        );
        std::process::exit(1);
    }
    println!("{}", green(&format!("Graph saved to {}", path.display())));
    Ok(())
}

/// `path.resolve`: lexical normalisation of `.` and `..`.
fn normalize(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

struct SimulateArgs {
    device: String,
    std: StdOpts,
    lat: Option<String>,
    lon: Option<String>,
    curve: String,
    max_lux: Option<String>,
    duration: String,
    cloud_cover: Option<String>,
    precipitation: Option<String>,
    privacy_off: bool,
}

async fn simulate(args: SimulateArgs) -> Result<()> {
    let duration = parse_int(&args.duration);
    let limit = max_lux_limit(args.max_lux.as_deref());

    // The day's bounds come from a first schedule for today (nightEnd to night) ...
    let base = build(&MakeScheduleOptions {
        lat: args.lat.clone(),
        lon: args.lon.clone(),
        curves: Some(args.curve.clone()),
        cloud_cover: args.cloud_cover.as_deref().map(CloudCoverInput::from),
        precipitation: args.precipitation.clone(),
        max_lux_limit: limit,
        ..Default::default()
    })
    .await;
    let (start, end, interval_minutes) =
        simulation_range(&base.times, duration, UPDATE_INTERVAL_MS as f64)
            .unwrap_or_else(|error| exit_with(&error.to_string()));
    // ... then a smooth one across them. Like the TypeScript, this one has no weather.
    let schedule = build(&MakeScheduleOptions {
        lat: args.lat.clone(),
        lon: args.lon.clone(),
        curves: Some(args.curve.clone()),
        start_time: Some(start),
        end_time: Some(end),
        interval_minutes: Some(interval_minutes),
        include_special_times: Some(false),
        max_lux_limit: limit,
        ..Default::default()
    })
    .await;

    let controller = create_controller(&args.std, None).await?;
    let is_all = args.device.eq_ignore_ascii_case("all");
    let mut devices: Vec<Device> = if is_all {
        light_devices(controller.devices())
    } else {
        find_device(controller.devices(), &args.device)
            .into_iter()
            .collect()
    };
    let not_found = format!("Device \"{}\" not found", args.device);
    if devices.is_empty() || devices.iter().any(|d| !crate::js::truthy(d.get("node_id"))) {
        exit_with(&not_found);
    }
    let is_ble_all = is_all && controller.is_ble();
    if is_ble_all {
        devices.retain(|d| d.get("disconnected") != Some(&serde_json::Value::Bool(true)));
        if devices.is_empty() {
            exit_with("No connected BLE lights available");
        }
    }
    let label = if devices.len() == 1 {
        display_name(&devices[0])
    } else {
        format!("{} lights", devices.len())
    };

    println!(
        "{}",
        blue("\n═══════════════════════════════════════════════════════════")
    );
    println!("{}", blue("               CCT Schedule Simulation"));
    println!(
        "{}",
        blue("═══════════════════════════════════════════════════════════\n")
    );
    println!("{}", cyan(&format!("Device: {label}")));
    println!(
        "{}",
        cyan(&format!(
            "Location: {}",
            format_location(
                schedule.lat,
                schedule.lon,
                &schedule.source,
                args.privacy_off
            )
        ))
    );
    println!(
        "{}",
        cyan(&format!("Simulation Duration: {} second(s)", num(duration)))
    );
    println!(
        "{}",
        cyan(&format!("Update Interval: {UPDATE_INTERVAL_MS}ms"))
    );
    let curve = schedule.curves[0];
    println!("{}", cyan(&format!("Curve: {}\n", curve.key())));

    println!("{}", yellow(&format!("Turning on {label}...")));
    let ids: Vec<String> = devices.iter().map(nid).collect();
    if is_ble_all {
        controller
            .ble()?
            .turn_on_all_lights()
            .await
            .map_err(|message| anyhow!(message))?;
    } else {
        try_join_all(ids.iter().map(|id| controller.turn_light_on(id)))
            .await
            .map_err(|message| anyhow!(message))?;
    }

    tokio::select! {
        result = run_simulation(&controller, &schedule, &ids, &label, is_ble_all) => result?,
        _ = tokio::signal::ctrl_c() => {
            println!("{}", yellow("\n\nSimulation stopped by user"));
            std::process::exit(0);
        }
    }
    println!("{}", green("\nSimulation completed"));
    Ok(())
}

async fn run_simulation(
    controller: &Controller,
    schedule: &Schedule,
    ids: &[String],
    label: &str,
    is_ble_all: bool,
) -> Result<()> {
    let tz = local_tz();
    let curve = schedule.curves[0];
    let count = schedule.points.len();
    for (index, point) in schedule.points.iter().enumerate() {
        let Some(value) = point.values.get(&curve) else {
            continue;
        };
        let percent = round((value.intensity / 10.0) * 10.0) / 10.0;
        let progress = round(index as f64 / (count as f64 - 1.0) * 100.0);
        let time = format_local_time(point.time, &tz);
        print!(
            "\r{}{}          ",
            gray(&format!("[{}% | {time}] ", num(progress))),
            green(&format!(
                "Setting {label} to {}K at {}%",
                num(value.cct),
                num(percent)
            ))
        );
        let _ = std::io::stdout().flush();
        if is_ble_all {
            controller
                .ble()?
                .set_cct_and_intensity_for_all_lights(value.cct, Some(value.intensity))
                .await
                .map_err(|message| anyhow!(message))?;
        } else {
            try_join_all(
                ids.iter()
                    .map(|id| controller.set_cct(id, value.cct, Some(value.intensity))),
            )
            .await
            .map_err(|message| anyhow!(message))?;
        }
        if index + 1 < count {
            tokio::time::sleep(Duration::from_millis(UPDATE_INTERVAL_MS)).await;
        }
    }
    println!();
    Ok(())
}
