//! Ports of `cli.config.test.ts` and `cli.smoke.test.ts`, plus config compatibility checks.

use crate::common;
use common::Cli;
use serde_json::{Value, json};

#[test]
fn shows_help_and_version() {
    let cli = Cli::new();
    let help = cli.run(&["--help"]);
    assert_eq!(help.status, 0);
    assert!(help.stdout.contains("Amaran Light Control CLI - v"));
    assert!(help.stdout.contains("Usage: amaran-cli"));
    let version = cli.run(&["--version"]);
    assert_eq!(version.status, 0);
    let v = version.stdout.trim();
    assert!(
        v.split('.').count() == 3 && v.split('.').all(|p| p.parse::<u32>().is_ok()),
        "{v}"
    );
    assert_eq!(cli.run(&["-v"]).stdout, version.stdout);
    let bare = cli.run(&[]);
    assert_eq!(bare.status, 1);
    assert!(bare.stderr.contains("Usage: amaran-cli"));
}

#[test]
fn documents_ble_dashboard_import_lux_effects_and_presets() {
    let cli = Cli::new();
    let help = |args: &[&str]| {
        let mut all = args.to_vec();
        all.push("--help");
        let run = cli.run(&all);
        assert_eq!(run.status, 0, "{args:?}");
        run.stdout
    };
    let root = help(&[]);
    assert!(root.contains("amaran-cli ble dashboard --open"));
    assert!(root.contains("amaran-cli list --backend desktop"));
    assert!(root.lines().any(|l| l.starts_with("  desktop ")));
    assert!(
        !root
            .lines()
            .any(|l| l.starts_with("  discover ") || l.starts_with("  firmware "))
    );
    assert!(!root.contains("amaran-cli power on"));

    let desktop = help(&["desktop"]);
    assert!(desktop.contains("desktop discover"));
    assert!(desktop.contains("desktop firmware update desk"));
    assert!(desktop.contains("explicitly require Amaran Desktop"));
    assert!(
        help(&["desktop", "firmware", "update"]).contains("always uses the Amaran Desktop backend")
    );
    let dashboard = help(&["ble", "dashboard"]);
    assert!(dashboard.contains("maxLuxByModel") && dashboard.contains("loopback-only"));
    assert!(dashboard.contains("interactive daily schedule"));
    let import = help(&["ble", "import-desktop"]);
    assert!(import.contains("Preview is the default") && import.contains("Faulty Bulb"));
    let effect = help(&["effect"]);
    assert!(
        effect.contains("frequency and animation speed are separate")
            && effect.contains("\"speed\":4")
    );
    assert!(help(&["preset"]).contains("may be retargeted at recall"));
    let via_help = cli.run(&["help", "config"]);
    assert_eq!(via_help.status, 0);
    assert!(via_help.stdout.contains("2700:8000,5600:10000"));
}

#[test]
fn saves_configuration_to_an_isolated_platform_config_file() {
    let cli = Cli::new();
    let run = cli.run(&[
        "config",
        "--lat",
        "37.7749",
        "--lon",
        "-122.4194",
        "--debug",
        "true",
    ]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(
        run.stdout,
        "Configuration saved successfully:\n  • Debug mode: enabled\n  • Latitude: 37.7749\n  • Longitude: -122.4194\n"
    );
    let text = std::fs::read_to_string(cli.config_path()).unwrap();
    assert_eq!(
        text,
        "{\n  \"debug\": true,\n  \"latitude\": 37.7749,\n  \"longitude\": -122.4194\n}\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(cli.config_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn saves_ble_backend_configuration() {
    let cli = Cli::new();
    let run = cli.run(&[
        "config",
        "--backend",
        "ble",
        "--ble-url",
        "http://localhost:2708",
        "--ble-api-key",
        "test-key",
    ]);
    assert_eq!(run.status, 0);
    assert!(run.stdout.contains("Backend: ble"));
    assert!(run.stdout.contains("BLE HTTP URL: http://localhost:2708"));
    assert!(run.stdout.contains("BLE HTTP API key: configured"));
    assert_eq!(
        cli.read_config(),
        json!({ "backend": "ble", "bleUrl": "http://localhost:2708", "bleApiKey": "test-key" })
    );
}

#[test]
fn persists_and_merges_per_light_circadian_caps() {
    let cli = Cli::new();
    let first = cli.run(&[
        "config",
        "--intensity-max",
        "50",
        "--circadian-service-max",
        "desk=25",
        "front=40",
    ]);
    assert_eq!(first.status, 0, "{}", first.output());
    let next = cli.run(&["config", "--circadian-service-max", "desk=0", "back=12"]);
    assert_eq!(next.status, 0);
    assert_eq!(
        cli.read_config(),
        json!({ "intensityMax": 50, "circadianMaxByLight": { "desk": 0, "front": 40, "back": 12 } })
    );
}

#[test]
fn rejects_invalid_circadian_caps_without_saving() {
    for value in [
        "desk=101",
        "desk=-1",
        "desk=12.5",
        "desk=25junk",
        "desk",
        "=25",
    ] {
        let cli = Cli::new();
        let run = cli.run(&["config", "--circadian-service-max", value]);
        assert_ne!(run.status, 0, "{value}");
        assert!(
            run.stderr.to_lowercase().contains("circadian service max"),
            "{value}: {}",
            run.stderr
        );
        assert!(!cli.config_path().exists());
    }
}

#[test]
fn switches_the_circadian_runner() {
    let cli = Cli::new();
    let daemon = cli.run(&[
        "config",
        "--circadian-runner",
        "daemon",
        "--circadian-interval",
        "120",
    ]);
    assert_eq!(daemon.status, 0, "{}", daemon.output());
    assert!(daemon.stdout.contains("amaran-circadian.timer"));
    assert_eq!(
        cli.read_config()["circadianDaemon"],
        json!({ "enabled": true, "intervalSeconds": 120 })
    );
    let service = cli.run(&["config", "--circadian-runner", "service"]);
    assert_eq!(service.status, 0);
    assert!(cli.read_config().get("circadianDaemon").is_none());
}

#[test]
fn rejects_invalid_circadian_runner_options() {
    let cases: [(&[&str], &str); 3] = [
        (&["--circadian-runner", "cron"], "daemon\" or \"service"),
        (
            &["--circadian-interval", "60"],
            "--circadian-runner daemon first",
        ),
        (
            &["--circadian-runner", "daemon", "--circadian-interval", "5"],
            "between 10 and 86400",
        ),
    ];
    for (args, message) in cases {
        let cli = Cli::new();
        let mut all = vec!["config"];
        all.extend(args);
        let run = cli.run(&all);
        assert_ne!(run.status, 0);
        assert!(run.stderr.contains(message), "{args:?}: {}", run.stderr);
        assert!(!cli.config_path().exists());
    }
}

#[test]
fn uses_the_configured_or_default_ble_backend() {
    let cli = Cli::new();
    cli.write_config(&json!({ "backend": "ble", "wsUrl": "ws://127.0.0.1:1", "bleUrl": "http://127.0.0.1:1", "autoStartApp": false }));
    assert!(
        cli.run(&["list"])
            .output()
            .contains("Unable to reach BLE backend at http://127.0.0.1:1/")
    );
    cli.write_config(&json!({ "bleUrl": "http://127.0.0.1:1", "autoStartApp": false }));
    let output = cli.run(&["list"]).output();
    assert!(output.contains("Unable to reach BLE backend at http://127.0.0.1:1/"));
    assert!(!output.contains("WebSocket connection failed"));
}

#[test]
fn desktop_backend_is_selected_by_the_flag() {
    let cli = Cli::new();
    cli.write_config(&json!({
        "backend": "ble",
        "bleUrl": "http://127.0.0.1:2",
        "autoStartApp": false,
    }));
    // A fake `lsof` keeps discovery away from a real Amaran Desktop.
    let bin = cli.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("lsof"), "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(bin.join("lsof"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run = cli.run_env(
        &["list", "--backend", "desktop", "--url", "ws://127.0.0.1:2"],
        &[("PATH", &path)],
        None,
    );
    assert_eq!(run.status, 1);
    assert!(
        run.stderr
            .ends_with("Error: WebSocket connection failed: connect ECONNREFUSED 127.0.0.1:2\n"),
        "{}",
        run.stderr
    );
    assert!(!run.output().contains("Unable to reach BLE backend"));
    let run = cli.run(&["list", "--backend", "bogus"]);
    assert_eq!(
        run.stderr,
        "Error: Backend must be \"ble\" or \"desktop\" (\"websocket\" remains an alias)\n"
    );

    let persisted = Cli::new();
    assert_eq!(persisted.run(&["config", "--backend", "desktop"]).status, 0);
    assert_eq!(persisted.read_config()["backend"], "desktop");
}

#[test]
fn fails_fast_on_invalid_persisted_configuration() {
    let cli = Cli::new();
    cli.write_config(&json!({ "latitude": 200 }));
    let run = cli.run(&["config", "--show"]);
    assert_eq!(run.status, 1);
    assert!(run.stderr.contains("Failed to load config"));
    assert!(
        run.stderr
            .contains("Number must be less than or equal to 90")
    );
}

#[test]
fn exits_non_zero_when_config_save_fails() {
    let cli = Cli::new();
    let file = cli.dir.path().join("not-a-directory");
    std::fs::write(&file, "x").unwrap();
    let run = cli.run_with_config_dir(&["config", "--debug", "true"], &file);
    assert_eq!(run.status, 1);
    assert!(run.stderr.contains("Error saving configuration"));
}

#[test]
fn preserves_unknown_keys_and_normalises_like_zod_on_round_trip() {
    let cli = Cli::new();
    std::fs::create_dir_all(cli.config_dir()).unwrap();
    std::fs::write(
        cli.config_path(),
        r#"{"futureSetting":{"nested":[1,2.0]},"wsUrl":"  ws://x  ","maxLux":{"5600":10000,"2700":8000},"latitude":1.5}"#,
    )
    .unwrap();
    let run = cli.run(&["config", "--weather", "yes"]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(
        std::fs::read_to_string(cli.config_path()).unwrap(),
        "{\n  \"wsUrl\": \"ws://x\",\n  \"latitude\": 1.5,\n  \"maxLux\": {\n    \"2700\": 8000,\n    \"5600\": 10000\n  },\n  \"weather\": true,\n  \"futureSetting\": {\n    \"nested\": [\n      1,\n      2\n    ]\n  }\n}\n"
    );
}

#[test]
fn shows_configuration_with_redacted_coordinates() {
    let cli = Cli::new();
    cli.write_config(&json!({ "latitude": 37.7749, "longitude": -122.4194, "bleUrl": "http://x" }));
    let run = cli.run(&["config"]);
    assert_eq!(
        run.stdout,
        format!(
            "Current configuration:\nConfig path: {}\n{{\n  \"bleUrl\": \"http://x\",\n  \"latitude\": \"38.XXXX\",\n  \"longitude\": \"-122.XXXX\"\n}}\n",
            cli.config_path().display()
        )
    );
    assert!(
        cli.run(&["config", "--show", "--privacy-off"])
            .stdout
            .contains("\"latitude\": \"37.7749\"")
    );
}

#[test]
fn reads_the_legacy_file_and_writes_the_platform_path() {
    let cli = Cli::new();
    std::fs::create_dir_all(cli.home()).unwrap();
    std::fs::write(
        cli.home().join(".amaran-cli.json"),
        r#"{"bleUrl":"http://legacy:2708","custom":1}"#,
    )
    .unwrap();
    let show = cli.run_platform(&["config", "--show"]);
    assert_eq!(show.status, 0, "{}", show.output());
    assert!(show.stdout.contains(".amaran-cli.json"));
    assert!(
        show.stdout
            .contains("Run any config update to migrate this file to")
    );
    assert!(show.stdout.contains("\"bleUrl\": \"http://legacy:2708\""));

    assert_eq!(
        cli.run_platform(&["config", "--client-id", "rust"]).status,
        0
    );
    let platform = if cfg!(target_os = "macos") {
        cli.home()
            .join("Library/Application Support/amaran-cli/config.json")
    } else {
        cli.home().join(".config/amaran-cli/config.json")
    };
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(platform).unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({ "bleUrl": "http://legacy:2708", "clientId": "rust", "custom": 1 })
    );
    // The legacy file is left alone, and the override disables the legacy fallback entirely.
    assert!(cli.home().join(".amaran-cli.json").exists());
    let isolated = cli.run(&["config", "--show"]);
    assert!(isolated.stdout.ends_with("{}\n"));
}

#[test]
fn validates_config_option_values() {
    let cases: [(&[&str], &str); 6] = [
        (&["--lat", "abc"], "Latitude must be a number"),
        (&["--lat", "91"], "Latitude must be between -90 and 90"),
        (&["--debug", "maybe"], "debug must be true or false"),
        (
            &["--default-curve", "spline"],
            "Invalid curve type. Use one of: hann,",
        ),
        (
            &["--max-lux", "abc"],
            "max-lux must be a positive number OR",
        ),
        (
            &["--cct-min", "5000", "--cct-max", "3000"],
            "cct-min must be <= cct-max",
        ),
    ];
    for (args, message) in cases {
        let cli = Cli::new();
        let mut all = vec!["config"];
        all.extend(args);
        let run = cli.run(&all);
        assert_eq!(run.status, 1, "{args:?}");
        assert!(run.stderr.contains(message), "{args:?}: {}", run.stderr);
    }
    let cli = Cli::new();
    let run = cli.run(&[
        "config",
        "--max-lux",
        "5600:10000,2700:8000",
        "--cct-min",
        "500",
    ]);
    assert!(
        run.stdout
            .contains("Max Lux Map: {\"2700\":8000,\"5600\":10000}"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("CCT minimum: 1000K"));
}

#[test]
fn service_mode_timestamps_console_lines() {
    let cli = Cli::new();
    // Service mode prefixes every console line with an ISO timestamp (enableGlobalTimestamps).
    let run = cli.run(&["--service-mode", "auto-cct", "--lat", "abc", "--lon", "1"]);
    assert_eq!(run.status, 1);
    assert!(
        run.stdout.starts_with('[')
            && run
                .stdout
                .contains("Z] Circadian lighting service started\n"),
        "{}",
        run.stdout
    );
    assert!(
        run.stderr.starts_with('[') && run.stderr.ends_with("Z] Latitude must be a number\n"),
        "{}",
        run.stderr
    );
}

#[test]
fn live_capture_stays_with_the_cli() {
    // Never the default port, where a real daemon may be running.
    const UNREACHABLE: &str = "http://127.0.0.1:1";
    let cli = Cli::new();
    for args in [
        vec!["ble", "microphone", "--background"],
        vec![
            "ble",
            "picker",
            "--targets",
            "ray",
            "--camera",
            "0",
            "--background",
        ],
    ] {
        let mut args = args;
        args.extend(["--url", UNREACHABLE]);
        let run = cli.run(&args);
        assert_eq!(run.status, 1, "{args:?}");
        assert!(
            run.stderr.contains(
                "Live camera/microphone capture stays with this CLI; use files or timelines for background jobs"
            ),
            "{args:?}: {}",
            run.stderr
        );
    }
    // The device index is validated before anything is started.
    let run = cli.run(&["ble", "microphone", "65", "--url", UNREACHABLE]);
    assert_eq!(run.status, 1);
    assert!(!run.stderr.is_empty());
    // So is the camera crop: starting a job would replace programs already
    // running on the targets, so a bad crop must fail before the daemon is reached.
    let run = cli.run(&[
        "ble",
        "picker",
        "--targets",
        "ray",
        "--camera",
        "0",
        "--region",
        "1270,0,20,20",
        "--url",
        UNREACHABLE,
    ]);
    assert_eq!(run.status, 1);
    assert!(
        run.stderr
            .contains("Camera crop is outside the 1280x720 capture"),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("Unable to reach"), "{}", run.stderr);
    // A timeline with `"source": null` has no media source; it goes to the daemon.
    let timeline = cli.dir.path().join("timeline.json");
    std::fs::write(&timeline, r#"{"cues":[],"source":null}"#).unwrap();
    let run = cli.run(&[
        "ble",
        "program",
        timeline.to_str().unwrap(),
        "--url",
        UNREACHABLE,
    ]);
    assert_eq!(run.status, 1);
    assert!(run.stderr.contains("Unable to reach"), "{}", run.stderr);
}

#[test]
fn ble_serve_validates_the_port_and_needs_an_imported_mesh() {
    let cli = Cli::new();
    for port in ["0", "65536", "1.5", "abc"] {
        let run = cli.run(&["ble", "serve", "--port", port]);
        assert_eq!(run.status, 1, "{port}");
        assert_eq!(
            run.stderr, "Error: Port must be an integer from 1 to 65535\n",
            "{port}"
        );
    }
    // Without ble/mesh.json the daemon stops before touching Bluetooth.
    let run = cli.run(&["ble", "serve", "--port", "2799"]);
    assert_eq!(run.status, 1);
    assert_eq!(
        run.stderr,
        format!(
            "Error: ENOENT: no such file or directory, open '{}'\n",
            cli.config_dir().join("ble").join("mesh.json").display()
        )
    );
    assert!(run.stdout.is_empty(), "{}", run.stdout);
}

#[test]
fn ble_import_writes_the_mesh_and_a_fresh_sequence_once() {
    let cli = Cli::new();
    let old = cli.dir.path().join("lights.json");
    std::fs::write(
        &old,
        json!({
            "netKey": "00112233445566778899aabbccddeeff",
            "appKey": "ffeeddccbbaa99887766554433221100",
            "lights": [
                { "key": "desk", "name": "Amaran 200x desk", "mac": "A4:C1:38:00:00:01", "address": 2 },
                { "key": "back", "name": "amaran 150c back", "mac": "A4:C1:38:00:00:02", "address": 10 },
            ],
        })
        .to_string(),
    )
    .unwrap();
    let old = old.to_string_lossy().into_owned();
    let run = cli.run(&["ble", "import", &old]);
    assert_eq!(run.status, 0, "{}", run.stderr);
    let mesh = cli.config_dir().join("ble").join("mesh.json");
    assert_eq!(
        run.stdout,
        format!(
            "Imported 2 fixtures to {}. Keep this private; back up its sequence state with it.\n",
            mesh.display()
        )
    );
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&mesh).unwrap()).unwrap();
    assert_eq!(saved["source"], 32766);
    assert_eq!(saved["lights"][0]["model"], "200x-s");
    assert_eq!(saved["lights"][1]["model"], "150c");
    let sequence: Value = serde_json::from_str(
        &std::fs::read_to_string(cli.config_dir().join("ble").join("sequence.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(sequence["next"], 0);
    assert_eq!(sequence["source"], 32766);

    let again = cli.run(&["ble", "import", &old, "--source", "100"]);
    assert_eq!(again.status, 1);
    assert_eq!(
        again.stderr,
        "Error: BLE configuration already exists. Do not reset sequence state on a provisioned network.\n"
    );
    let bad = Cli::new();
    let run = bad.run(&["ble", "import", &old, "--source", "1.5"]);
    assert_eq!(run.status, 1);
    assert!(run.stderr.contains("source"), "{}", run.stderr);
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn ble_service_requires_macos_or_linux() {
    let cli = Cli::new();
    let run = cli.run(&["ble", "service", "status"]);
    assert_eq!(run.status, 1);
    assert_eq!(
        run.stderr,
        "Error: BLE service management is supported on macOS (launchd) and Linux (systemd)\n"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn ble_service_rejects_unknown_actions_before_calling_service_manager() {
    let cli = Cli::new();
    let run = cli.run(&["ble", "service", "restart"]);
    assert_eq!(run.status, 1);
    assert_eq!(
        run.stderr,
        "Error: Service action must be install, start, stop, status or uninstall\n"
    );
}
