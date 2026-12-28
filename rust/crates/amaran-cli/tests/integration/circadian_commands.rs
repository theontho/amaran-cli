//! `auto-cct`, `weather` and `schedule print|graph|simulate` through the binary, against a fake
//! BLE daemon (ports of autoCct.test.ts, autoCctMaxLux.test.ts, simulateSchedule.test.ts,
//! weatherCache.test.ts and the CLI smoke checks). No test reaches the network: locations are
//! given explicitly and weather comes from a pre-seeded cache.

use crate::common;
use common::{Cli, FakeDaemon, Request, Response, Run};
use serde_json::{Value, json};

const TZ: (&str, &str) = ("TZ", "America/New_York");
const NOON: &str = "2025-06-21T12:00:00-04:00";
const DUSK: &str = "2025-06-21T21:10:00-04:00";

fn auto_cct_result(skipped: bool) -> Value {
    if skipped {
        return json!({ "ok": true, "verified": true, "result": { "skipped": true, "reason": "light-off" } });
    }
    json!({
        "ok": true,
        "verified": true,
        "result": {
            "skipped": false,
            "strategy": "cct",
            "state": { "sleep": false, "intensity": 500, "mode": "cct", "cct": 5600, "observedAt": "t" },
        },
    })
}

/// A daemon with two lights and a group. `off` answers auto-cct with a skip.
fn daemon(features: Value) -> FakeDaemon {
    FakeDaemon::start(move |req: &Request| {
        if req.method == "GET" && req.url == "/" {
            return Response::json(json!({
                "ok": true,
                "features": features,
                "lights": [
                    { "key": "desk", "name": "Desk", "capabilities": { "cct_min": 2700, "cct_max": 5500 } },
                    { "key": "off", "name": "Sleepy" },
                ],
                "groups": [{ "id": "group:all", "name": "Everything", "members": ["desk", "off"] }],
            }));
        }
        if req.url.ends_with("/auto-cct") {
            return Response::json(auto_cct_result(req.url.starts_with("/lights/off/")));
        }
        if req.url == "/lights/off/cct" {
            return Response::status(400, r#"{"ok":false,"error":"Readback mismatch"}"#);
        }
        Response::json(json!({ "ok": true, "verified": true, "result": "ok" }))
    })
}

fn automatic() -> Value {
    json!({ "automaticCct": true, "verifiedCommands": true })
}

fn cli_for(daemon: &FakeDaemon, mut config: Value) -> Cli {
    let cli = Cli::new();
    config["bleUrl"] = json!(daemon.url);
    cli.write_config(&config);
    cli
}

fn auto_cct(cli: &Cli, extra: &[&str]) -> Run {
    let mut args = vec!["auto-cct"];
    args.extend_from_slice(extra);
    cli.run_env(&args, &[TZ], None)
}

fn bodies(daemon: &FakeDaemon) -> Vec<(String, Value)> {
    daemon
        .commands()
        .into_iter()
        .map(|r| (r.url, r.body.unwrap_or(Value::Null)))
        .collect()
}

#[test]
fn auto_cct_updates_every_light_and_reports_skips() {
    let daemon = daemon(automatic());
    let cli = cli_for(&daemon, json!({}));
    let run = auto_cct(&cli, &["--lat", "40.7", "--lon", "-74", "--time", NOON]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(
        run.stdout,
        "Setting CCT to 5322K at 98.8% for active lights\n  Location: 41.XXXX°, -74.XXXX° (manual)\n  Time: Saturday, June 21, 2025, 12:00:00 PM\n  Curve: cie_daylight\n  Mode: intensity curve\n  Updating 2 light(s)\n  Setting Desk (desk) to 5322K at 98.8%\n  Setting Sleepy (off) to 5322K at 98.8%\n  Sleepy: Skipped: light-off\n"
    );
    // Groups are not lights; each light gets the automatic endpoint.
    assert_eq!(
        bodies(&daemon),
        vec![
            (
                "/lights/desk/auto-cct".into(),
                json!({ "kelvin": 5322, "brightness": 98.8 })
            ),
            (
                "/lights/off/auto-cct".into(),
                json!({ "kelvin": 5322, "brightness": 98.8 })
            ),
        ]
    );
}

#[test]
fn auto_cct_targets_a_specific_device() {
    let daemon = daemon(automatic());
    let cli = cli_for(&daemon, json!({}));
    let run = auto_cct(
        &cli,
        &["Desk", "--lat", "40.7", "--lon", "-74", "--time", NOON],
    );
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(bodies(&daemon).len(), 1);
    assert_eq!(bodies(&daemon)[0].0, "/lights/desk/auto-cct");

    let run = auto_cct(
        &cli,
        &["nothing", "--lat", "40.7", "--lon", "-74", "--time", NOON],
    );
    assert_eq!(run.status, 1);
    assert_eq!(run.stderr, "Device \"nothing\" not found\n");

    // A group matches by name but is not a light.
    let run = auto_cct(
        &cli,
        &[
            "Everything",
            "--lat",
            "40.7",
            "--lon",
            "-74",
            "--time",
            NOON,
        ],
    );
    assert_eq!(run.status, 0);
    assert!(
        run.stdout
            .ends_with("No light devices found; skipping auto CCT update.\n")
    );
}

#[test]
fn auto_cct_applies_per_light_caps_and_the_global_maximum() {
    // autoCct.test.ts: [limit, globalMax] -> brightness, with the 98.8% noon target.
    for (limit, global_max, expected) in [
        (None, 100, 98.8),
        (Some(20), 100, 20.0),
        (Some(0), 100, 0.0),
        (Some(12), 100, 12.0),
        (Some(75), 100, 75.0),
        (Some(75), 30, 29.7),
    ] {
        let daemon = daemon(automatic());
        let caps = match limit {
            Some(limit) => json!({ "desk": limit, "other": 0 }),
            None => json!({ "other": 0 }),
        };
        let cli = cli_for(
            &daemon,
            json!({ "intensityMax": global_max, "circadianMaxByLight": caps }),
        );
        let run = auto_cct(
            &cli,
            &["desk", "--lat", "40.7", "--lon", "-74", "--time", NOON],
        );
        assert_eq!(run.status, 0, "{}", run.output());
        assert_eq!(
            bodies(&daemon)[0].1["brightness"].as_f64(),
            Some(expected),
            "{limit:?} {global_max}"
        );
        assert_eq!(bodies(&daemon)[0].1["kelvin"], json!(5322));
    }
}

#[test]
fn auto_cct_optionally_clamps_to_the_native_cct_range() {
    let daemon = daemon(automatic());
    let cli = cli_for(&daemon, json!({}));
    let run = auto_cct(
        &cli,
        &["desk", "--lat", "40.7", "--lon", "-74", "--time", DUSK],
    );
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(bodies(&daemon)[0].1["kelvin"], json!(1700));

    let daemon2 = self::daemon(automatic());
    let cli = cli_for(&daemon2, json!({ "extendCctBelowNative": false }));
    let run = auto_cct(
        &cli,
        &["desk", "--lat", "40.7", "--lon", "-74", "--time", DUSK],
    );
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(run.stdout.contains("Setting Desk (desk) to 2700K at 5%"));
    assert_eq!(
        bodies(&daemon2)[0].1,
        json!({ "kelvin": 2700, "brightness": 5 })
    );
}

#[test]
fn auto_cct_falls_back_to_plain_cct_and_stops_at_a_failed_light() {
    let daemon = daemon(json!({}));
    let cli = cli_for(&daemon, json!({}));
    let run = auto_cct(&cli, &["--lat", "40.7", "--lon", "-74", "--time", NOON]);
    assert_eq!(run.status, 1);
    assert_eq!(run.stderr, "Error: Readback mismatch\n");
    assert_eq!(
        bodies(&daemon)
            .into_iter()
            .map(|(url, _)| url)
            .collect::<Vec<_>>(),
        vec!["/lights/desk/cct", "/lights/off/cct"]
    );
}

#[test]
fn auto_cct_max_lux_from_the_command_line_and_config() {
    // autoCctMaxLux.test.ts: config capacity, CLI simulation peak, and the CLI peak over the config.
    let daemon = daemon(automatic());
    let cli = cli_for(&daemon, json!({ "maxLux": 10000 }));
    let run = auto_cct(
        &cli,
        &["desk", "--lat", "40.7", "--lon", "-74", "--time", NOON],
    );
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(
        run.stdout
            .contains("  Mode: max lux output of light system (10000 lux @ 5322K)\n"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("  Target Output: "));

    let run = auto_cct(
        &cli,
        &[
            "desk",
            "--lat",
            "40.7",
            "--lon",
            "-74",
            "--time",
            NOON,
            "--max-lux",
            "5000",
        ],
    );
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(
        run.stdout
            .contains("  Mode: circadian curve scaled to 5000 lux peak (capacity: 10000 lux)\n"),
        "{}",
        run.stdout
    );
    let scaled = bodies(&daemon)[1].1["brightness"].as_f64().unwrap();
    let full = bodies(&daemon)[0].1["brightness"].as_f64().unwrap();
    assert!(scaled < full, "{scaled} < {full}");

    let run = auto_cct(
        &cli,
        &[
            "--lat",
            "40.7",
            "--lon",
            "-74",
            "--time",
            NOON,
            "--max-lux",
            "-3",
        ],
    );
    assert_eq!(run.status, 1);
    assert!(run.stderr.contains("max-lux must be a positive number"));
}

#[test]
fn auto_cct_rejects_bad_input_before_contacting_the_daemon() {
    let daemon = daemon(automatic());
    let cli = cli_for(&daemon, json!({}));
    for (args, message) in [
        (
            vec!["--lat", "abc", "--lon", "1"],
            "Latitude must be a number\n",
        ),
        (
            vec!["--lat", "40.7", "--lon", "-74", "--time", "nope"],
            "Invalid time format. Use ISO 8601 format (e.g., 2025-10-26T14:30:00)\n",
        ),
        (
            vec!["--lat", "40.7", "--time", NOON],
            "Use both --lat and --lon to specify a manual location.\n",
        ),
        (
            vec!["--lat", "40.7", "--lon", "-74", "--cloud-cover", "2"],
            "cloud-cover must be between 0 and 1, or between 0% and 100%\n",
        ),
    ] {
        let run = auto_cct(&cli, &args);
        assert_eq!(run.status, 1, "{args:?}");
        assert_eq!(run.stderr, message, "{args:?}");
    }
    assert!(daemon.requests().is_empty());

    // Loopback IPs cannot be geolocated and should point the user at manual coordinates.
    let run = auto_cct(&cli, &["--ip", "127.0.0.1"]);
    assert_eq!(run.status, 1);
    assert!(run.stderr.contains("Use --lat and --lon"), "{}", run.stderr);
}

#[test]
fn service_mode_timestamps_every_console_line() {
    let daemon = daemon(automatic());
    let cli = cli_for(&daemon, json!({}));
    let run = cli.run_env(
        &[
            "--service-mode",
            "auto-cct",
            "--lat",
            "40.7",
            "--lon",
            "-74",
            "--time",
            NOON,
        ],
        &[TZ],
        None,
    );
    assert_eq!(run.status, 0, "{}", run.output());
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines.len(), 10, "{}", run.stdout);
    for line in &lines {
        let (stamp, rest) = line.split_once("] ").expect("timestamp");
        assert!(stamp.starts_with("[20") && stamp.ends_with('Z'), "{line}");
        assert_eq!(stamp.len(), 25, "{line}");
        assert!(!rest.is_empty());
    }
    assert!(lines[0].ends_with("] Circadian lighting service started"));
    assert!(lines[1].ends_with("] Setting CCT to 5322K at 98.8% for active lights"));
}

fn seed_weather(path: &std::path::Path, lat: f64, lon: f64, age_minutes: i64) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let data = json!({
        "current_condition": [{
            "weatherCode": "122", "temp_C": "12",
            "weatherDesc": [{ "value": "Overcast" }],
            "localObsDateTime": "2026-12-07 06:00 AM",
        }],
        "weather": [],
    });
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        json!({ "lat": lat, "lon": lon, "timestamp": now - age_minutes * 60_000, "data": data })
            .to_string(),
    )
    .unwrap();
}

#[test]
fn weather_reads_the_config_directory_cache() {
    let cli = Cli::new();
    seed_weather(
        &cli.config_dir().join("weather-cache.json"),
        37.8,
        -122.4,
        30,
    );
    let run = cli.run_env(
        &["weather", "--lat", "37.8", "--lon", "-122.4"],
        &[TZ],
        None,
    );
    assert_eq!(run.status, 0, "{}", run.output());
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines[0], "Weather for 38.XXXX°, -122.XXXX° (manual)");
    assert_eq!(lines[1], "  Current: Overcast, 12°C");
    assert!(lines[2].starts_with("  Current Time: "));
    assert_eq!(lines[3], "  Source: Cache (Current Condition)");
    assert_eq!(lines[4], "  Weather Time: 2026-12-07 06:00 AM (30m ago)");
    assert_eq!(lines[5], "  Lighting Parameters:");
    assert_eq!(lines[6], "    Cloud Cover: 100%");
    assert_eq!(lines[7], "    Precipitation: none");
}

#[test]
fn weather_still_reads_the_legacy_home_cache() {
    let cli = Cli::new();
    cli.write_config(&json!({ "latitude": 37.8, "longitude": -122.4 }));
    seed_weather(
        &cli.home().join(".amaran-cli-weather.json"),
        37.8,
        -122.4,
        10,
    );
    let run = cli.run_env(&["weather", "-d"], &[TZ], None);
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(
        run.stdout
            .starts_with("Using cached weather data\nWeather for 38.XXXX°, -122.XXXX° (config)\n")
    );
    assert!(
        run.stdout
            .contains("  Full data: {\n  \"weatherCode\": \"122\",")
    );
    assert!(!cli.config_dir().join("weather-cache.json").exists());
}

#[test]
fn weather_validates_coordinates() {
    let cli = Cli::new();
    let run = cli.run(&["weather", "--lat", "99", "--lon", "1"]);
    assert_eq!(run.status, 1);
    assert_eq!(run.stderr, "Latitude must be between -90 and 90\n");
    let run = cli.run(&["weather", "--ip", "127.0.0.1"]);
    assert_eq!(run.status, 1);
    assert_eq!(
        run.stderr,
        "Could not determine location. Use --lat and --lon or configure defaults.\n"
    );
}

#[test]
fn schedule_print_tables_csv_and_files() {
    let cli = Cli::new();
    let args = [
        "schedule",
        "print",
        "-y",
        "40.7",
        "-x",
        "-74",
        "-d",
        "2025-06-21",
    ];
    let run = cli.run_env(&args, &[TZ], None);
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(run.stdout.contains("41.XXXX°, -74.XXXX°"), "{}", run.stdout);
    assert!(run.stdout.contains("Every 30 minutes"), "{}", run.stdout);
    assert!(!run.stdout.contains('\u{1b}'));

    let mut csv = args.to_vec();
    csv.push("--csv");
    let run = cli.run_env(&csv, &[TZ], None);
    assert!(
        run.stdout.starts_with("DateTime,Location,Event"),
        "{}",
        run.stdout
    );

    // A file never gets colours, even when the console has them.
    let out = cli.dir.path().join("schedule.txt");
    let mut file = args.to_vec();
    file.extend(["-o", out.to_str().unwrap()]);
    let run = cli.run_env(&file, &[TZ, ("FORCE_COLOR", "1")], None);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(
        run.stdout,
        format!("\u{1b}[32mSchedule saved to {}\u{1b}[39m\n", out.display())
    );
    let plain = cli.run_env(&args, &[TZ], None).stdout;
    assert_eq!(std::fs::read_to_string(&out).unwrap() + "\n", plain);
    let colored = cli.run_env(&args, &[TZ, ("FORCE_COLOR", "1")], None).stdout;
    assert!(colored.contains('\u{1b}'));

    for (args, message) in [
        (
            vec!["schedule", "print", "-y", "95", "-x", "1"],
            "Latitude must be between -90 and 90\n",
        ),
        (
            vec!["schedule", "print", "-y", "1", "-x", "1", "-d", "bogus"],
            "Invalid date format. Use ISO format (e.g., 2025-10-26)\n",
        ),
    ] {
        let run = cli.run(&args);
        assert_eq!(run.status, 1, "{args:?}");
        assert_eq!(run.stderr, message);
    }
}

fn png_size(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let be = |i: usize| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
    (be(16), be(20))
}

#[test]
fn schedule_graph_writes_a_png() {
    let cli = Cli::new();
    let cwd = cli.dir.path();
    let run = cli.run_env(
        &[
            "schedule",
            "graph",
            "-y",
            "40.7",
            "-x",
            "-74",
            "-d",
            "2025-06-21",
        ],
        &[TZ],
        Some(cwd),
    );
    assert_eq!(run.status, 0, "{}", run.output());
    let default = cwd.canonicalize().unwrap().join("schedule-2025-06-21.png");
    assert_eq!(
        run.stdout,
        format!("Graph saved to {}\n", default.display())
    );
    assert_eq!(png_size(&std::fs::read(&default).unwrap()), (1200, 600));

    for metrics in ["cct", "intensity", "lux", "all"] {
        let run = cli.run_env(
            &[
                "schedule",
                "graph",
                "-y",
                "40.7",
                "-x",
                "-74",
                "-d",
                "2025-06-21",
                "-C",
                "hann,physics",
                "-m",
                metrics,
                "-W",
                "640",
                "-H",
                "320",
                "-o",
                metrics,
            ],
            &[TZ],
            Some(cwd),
        );
        assert_eq!(run.status, 0, "{}", run.output());
        let file = cwd.join(format!("{metrics}.png"));
        assert_eq!(png_size(&std::fs::read(file).unwrap()), (640, 320));
    }
}

#[test]
fn schedule_graph_title_matches_the_typescript() {
    use amaran_circadian::{MakeScheduleOptions, make_schedule};
    struct NoNetwork;
    impl amaran_circadian::CurrentCctDeps for NoNetwork {
        async fn fetch_json(&self, _: &str) -> Result<Value, amaran_circadian::DaylightError> {
            unreachable!()
        }
        fn location_from_ip(
            &self,
            _: Option<&str>,
        ) -> Result<Option<amaran_circadian::Location>, amaran_circadian::DaylightError> {
            unreachable!()
        }
        async fn weather_data(
            &self,
            _: f64,
            _: f64,
            _: jiff::Timestamp,
        ) -> Result<amaran_circadian::WeatherData, amaran_circadian::DaylightError> {
            unreachable!()
        }
    }
    let tz = jiff::tz::TimeZone::get("America/New_York").unwrap();
    let options = |curves: &str| MakeScheduleOptions {
        lat: Some("40.7".into()),
        lon: Some("-74".into()),
        date: Some("2025-06-21".into()),
        curves: Some(curves.into()),
        ..Default::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let schedule = |curves: &str| {
        runtime
            .block_on(make_schedule(
                &options(curves),
                &Default::default(),
                &NoNetwork,
                &tz,
            ))
            .unwrap()
    };
    assert_eq!(
        amaran_cli::graph::title(&schedule("cie-daylight"), &tz),
        "Schedule: Fri Jun 20 2025 (Lat: 40.70, Lon: -74.00) - Curve: CIE_DAYLIGHT"
    );
    assert_eq!(
        amaran_cli::graph::title(&schedule("hann,physics"), &tz),
        "Schedule: Fri Jun 20 2025 (Lat: 40.70, Lon: -74.00) - Curve: Multiple Curves"
    );
}

#[test]
fn schedule_simulate_turns_lights_on_and_plays_the_day() {
    let daemon = daemon(automatic());
    let cli = cli_for(&daemon, json!({}));
    let run = cli.run_env(
        &[
            "schedule",
            "simulate",
            "Desk",
            "--lat",
            "40.7",
            "--lon",
            "-74",
            "--duration",
            "1",
        ],
        &[TZ],
        None,
    );
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(run.stdout.contains("Device: Desk\n"));
    assert!(run.stdout.contains("Curve: CIE_DAYLIGHT\n"));
    assert!(run.stdout.contains("\r[0% | "));
    assert!(run.stdout.contains("\r[100% | "));
    assert!(run.stdout.ends_with("\nSimulation completed\n"));
    let commands = bodies(&daemon);
    assert_eq!(commands[0], ("/lights/desk/on".to_string(), json!({})));
    // One second at 500 ms per update: two steps across the day, three points.
    assert_eq!(commands.len(), 4, "{commands:?}");
    for (url, body) in &commands[1..] {
        assert_eq!(url, "/lights/desk/cct");
        assert!(body["kelvin"].is_number() && body["brightness"].is_number());
    }

    let run = cli.run(&[
        "schedule", "simulate", "nobody", "--lat", "40.7", "--lon", "-74",
    ]);
    assert_eq!(run.status, 1);
    assert_eq!(run.stderr, "Device \"nobody\" not found\n");
}

#[test]
fn version_matches_the_npm_package() {
    let cli = Cli::new();
    let package = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../package.json");
    let expected = match std::fs::read_to_string(package) {
        Ok(text) => serde_json::from_str::<Value>(&text).unwrap()["version"]
            .as_str()
            .unwrap()
            .to_string(),
        // Outside the repository the crate version is used.
        Err(_) => env!("CARGO_PKG_VERSION").to_string(),
    };
    let run = cli.run(&["--version"]);
    assert_eq!(run.status, 0);
    assert_eq!(run.stdout, format!("{expected}\n"));
}

#[test]
fn auto_cct_skips_inter_light_sleep_on_ble_backend() {
    let daemon = FakeDaemon::start(move |req: &Request| {
        if req.method == "GET" && req.url == "/" {
            return Response::json(json!({
                "ok": true,
                "features": automatic(),
                "lights": [
                    { "key": "l1", "name": "Light 1" },
                    { "key": "l2", "name": "Light 2" },
                    { "key": "l3", "name": "Light 3" },
                    { "key": "l4", "name": "Light 4" },
                    { "key": "l5", "name": "Light 5" },
                ],
                "groups": [],
            }));
        }
        Response::json(auto_cct_result(false))
    });
    let cli = cli_for(&daemon, json!({}));
    let start = std::time::Instant::now();
    let run = auto_cct(&cli, &["--lat", "40.7", "--lon", "-74", "--time", NOON]);
    let elapsed = start.elapsed();
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(bodies(&daemon).len(), 5);
    // 5 lights * 250ms = 1000ms of sleep previously; without sleep it completes well under 600ms.
    assert!(
        elapsed < std::time::Duration::from_millis(600),
        "BLE auto-cct should not sleep 250ms between lights (took {elapsed:?})"
    );
}

#[test]
fn auto_cct_uses_batch_endpoint_and_skips_disconnected_ble_lights() {
    let daemon = FakeDaemon::start(move |req: &Request| {
        if req.method == "GET" && req.url == "/" {
            return Response::json(json!({
                "ok": true,
                "features": { "automaticCct": true, "automaticCctBatch": true, "verifiedCommands": true },
                "lights": [
                    { "key": "l1", "name": "Light 1" },
                    { "key": "l2", "name": "Light 2" },
                    { "key": "l3", "name": "Away Light", "disconnected": true },
                ],
                "groups": [],
            }));
        }
        if req.method == "POST" && req.url == "/auto-cct" {
            return Response::json(json!({
                "ok": true,
                "verified": true,
                "result": {
                    "results": {
                        "l1": {
                            "skipped": false,
                            "strategy": "cct",
                            "state": { "sleep": false, "intensity": 990, "mode": "cct", "cct": 5300, "observedAt": "t" }
                        },
                        "l2": { "skipped": true, "reason": "light-off" }
                    }
                }
            }));
        }
        Response::status(404, r#"{"ok":false,"error":"unexpected route"}"#)
    });
    let cli = cli_for(&daemon, json!({}));
    let run = auto_cct(&cli, &["--lat", "40.7", "--lon", "-74", "--time", NOON]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(
        run.stdout.contains("skipped 1 disconnected light(s)"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("Light 2: Skipped: light-off"),
        "{}",
        run.stdout
    );
    let cmds = bodies(&daemon);
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].0, "/auto-cct");
    let targets = cmds[0].1["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["key"], "l1");
    assert_eq!(targets[1]["key"], "l2");
}

#[test]
fn schedule_simulate_all_uses_batch_endpoint_on_ble_with_20_lights_and_disconnected() {
    let daemon = FakeDaemon::start(move |req: &Request| {
        if req.method == "GET" && req.url == "/" {
            let lights: Vec<Value> = (1..=20)
                .map(|i| {
                    json!({
                        "key": format!("l{i}"),
                        "name": format!("Light {i}"),
                        "disconnected": i == 20,
                    })
                })
                .collect();
            return Response::json(json!({
                "ok": true,
                "features": { "batch": true, "verifiedCommands": true },
                "lights": lights,
                "groups": [],
            }));
        }
        if req.method == "POST" && req.url == "/batch" {
            return Response::json(json!({
                "ok": true,
                "verified": true,
                "result": { "delivery": "batched-unicast", "states": {} }
            }));
        }
        Response::status(400, r#"{"ok":false,"error":"should have used /batch"}"#)
    });
    let cli = cli_for(&daemon, json!({ "cctMin": 2700, "cctMax": 6500 }));
    let run = cli.run_env(
        &[
            "schedule",
            "simulate",
            "all",
            "--lat",
            "40.7",
            "--lon",
            "-74",
            "--duration",
            "1",
        ],
        &[TZ],
        None,
    );
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(run.stdout.contains("Device: 19 lights\n"), "{}", run.stdout);
    let cmds = bodies(&daemon);
    assert_eq!(cmds.len(), 4, "{cmds:?}");
    assert_eq!(cmds[0].0, "/batch");
    assert_eq!(cmds[0].1["action"], "on");
    assert_eq!(cmds[0].1["targets"], "all");
    for (url, body) in &cmds[1..] {
        assert_eq!(url, "/batch");
        assert_eq!(body["action"], "cct");
        assert_eq!(body["targets"], "all");
    }
}
