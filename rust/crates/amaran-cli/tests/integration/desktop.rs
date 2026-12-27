//! The Amaran Desktop (WebSocket) backend, driven through the binary against an in-process port
//! of `MockLightServer.ts`. Ports `integration.test.ts`, `newCommands.test.ts` and the
//! `lightControl.*.test.ts` suites; expected output was checked against the Node.js CLI.
//!
//! Every run sets `autoStartApp: false` and puts a fake `lsof` first on `PATH`, so no test can
//! start or discover a real Amaran Desktop.

use crate::common;
use crate::mock_light_server;
use std::path::PathBuf;

use common::{Cli, Run};
use mock_light_server::{CLOSE, LIGHT_1, LIGHT_2, MockLightServer, NO_REPLY};
use serde_json::{Value, json};

struct Desktop {
    cli: Cli,
    bin: PathBuf,
}

impl Desktop {
    fn new() -> Self {
        let cli = Cli::new();
        cli.write_config(&json!({ "autoStartApp": false }));
        let bin = cli.dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let desktop = Self { cli, bin };
        desktop.fake_lsof("");
        desktop
    }

    /// Installs an `lsof` that prints `output`.
    fn fake_lsof(&self, output: &str) {
        let path = self.bin.join("lsof");
        std::fs::write(&path, format!("#!/bin/sh\ncat <<'EOF'\n{output}\nEOF\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn path_env(&self) -> String {
        let system = std::env::var("PATH").unwrap_or_default();
        format!("{}:{system}", self.bin.display())
    }

    /// Runs a command as given.
    fn raw(&self, args: &[&str]) -> Run {
        let path = self.path_env();
        self.cli.run_env(args, &[("PATH", &path)], None)
    }

    /// Runs a command with `--backend desktop --url <server>`.
    fn run(&self, server: &MockLightServer, args: &[&str]) -> Run {
        self.run_with_env(server, args, &[("AMARAN_DESKTOP_THROTTLE_MS", "0")])
    }

    /// Runs a command with `--backend desktop --url <server>` and extra environment variables.
    fn run_with_env(
        &self,
        server: &MockLightServer,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Run {
        let url = server.url();
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["--backend", "desktop", "--url", &url]);
        let path = self.path_env();
        let mut env = vec![("PATH", path.as_str())];
        env.extend_from_slice(extra_env);
        self.cli.run_env(&full, &env, None)
    }
}

fn lsof_line(port: u16) -> String {
    format!(
        "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
         amaran   1 mac 10u IPv4 0x1 0t0 TCP 127.0.0.1:1 (LISTEN)\n\
         amaran   1 mac 11u IPv4 0x1 0t0 TCP 127.0.0.1:{port} (LISTEN)"
    )
}

fn assert_ok(run: &Run) {
    assert_eq!(run.status, 0, "{}", run.output());
}

#[test]
fn lists_lights_with_the_desktop_backend_and_its_aliases() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let expected =
        "Available lights:\n1. Test Light 1 (400J5-F2C008)\n2. Test Light 2 (400J5-F2C009)\n";
    let run = desktop.run(&server, &["list"]);
    assert_ok(&run);
    assert_eq!(run.stdout, expected);
    assert_eq!(run.stderr, "");

    let url = server.url();
    let alias = desktop.raw(&["ls", "--backend", "websocket", "-u", &url]);
    assert_eq!(alias.stdout, expected);

    desktop
        .cli
        .write_config(&json!({ "autoStartApp": false, "backend": "desktop", "wsUrl": url }));
    let configured = desktop.raw(&["list"]);
    assert_ok(&configured);
    assert_eq!(configured.stdout, expected);
}

#[test]
fn sends_the_typescript_command_envelope() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    assert_ok(&desktop.run(&server, &["intensity", "50", LIGHT_1, "-c", "test-cli"]));
    let commands = server.commands();
    assert_eq!(
        commands[0].to_string(),
        r#"{"version":1,"client_id":"test-cli","type":"get_device_list","action":"get_device_list","args":{},"request":{"type":"get_device_list"}}"#
    );
    assert_eq!(
        server.writes()[0].to_string(),
        r#"{"version":1,"client_id":"test-cli","type":"set_intensity","action":"set_intensity","node_id":"400J5-F2C008","args":{"intensity":500},"request":{"type":"set_intensity"}}"#
    );
    // The initialisation chain of `LightController`: device list (twice), scene list, configs.
    let kinds: Vec<&str> = commands.iter().filter_map(|c| c["type"].as_str()).collect();
    assert_eq!(&kinds[..2], ["get_device_list", "get_device_list"]);

    assert_ok(&desktop.run(&server, &["toggle", LIGHT_2]));
    let toggle = server.writes().pop().unwrap();
    assert_eq!(toggle["client_id"], "amaran-cli");
    assert!(toggle.get("args").is_none(), "toggle_sleep has no args");
}

#[test]
fn turns_lights_on_and_off() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let off = desktop.run(&server, &["off", LIGHT_1]);
    assert_ok(&off);
    assert_eq!(off.stdout, "✓ Test Light 1 turned off\n");
    assert_eq!(server.state(LIGHT_1)["sleep"], true);

    let on = desktop.run(&server, &["on", LIGHT_1]);
    assert_eq!(on.stdout, "✓ Test Light 1 turned on\n");
    assert_eq!(server.state(LIGHT_1)["sleep"], false);

    let toggle = desktop.run(&server, &["toggle", "Test Light 2"]);
    assert_eq!(toggle.stdout, "✓ Test Light 2 toggled\n");
    assert_eq!(server.state(LIGHT_2)["sleep"], true);

    let status = desktop.run(&server, &["on", "--get"]);
    assert_eq!(status.stdout, "✓ Test Light 1: ON\n✓ Test Light 2: OFF\n");
}

#[test]
fn applies_all_light_commands_light_by_light() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let off = desktop.run(&server, &["off", "all"]);
    assert_ok(&off);
    assert_eq!(
        off.stdout,
        "  Turning off Test Light 1 (400J5-F2C008)\n  Turning off Test Light 2 (400J5-F2C009)\n"
    );
    assert_eq!(server.state(LIGHT_1)["sleep"], true);
    assert_eq!(server.state(LIGHT_2)["sleep"], true);

    let intensity = desktop.run(&server, &["intensity", "40"]);
    assert_eq!(
        intensity.stdout,
        "  Setting intensity Test Light 1 (400J5-F2C008) to 40%\n  Setting intensity Test Light 2 (400J5-F2C009) to 40%\n"
    );
    assert_eq!(server.state(LIGHT_2)["intensity"], 400);

    let cct = desktop.run(&server, &["cct", "4000", "all", "-i", "20"]);
    assert_eq!(
        cct.stdout,
        "  Setting CCT Test Light 1 (400J5-F2C008) to 4000K at 20%\n  Setting CCT Test Light 2 (400J5-F2C009) to 4000K at 20%\n"
    );
    assert_eq!(server.state(LIGHT_2)["cct"], 4000);

    let hsi = desktop.run(&server, &["hsi", "120", "50", "30"]);
    assert_eq!(
        hsi.stdout,
        "  Setting HSI Test Light 1 (400J5-F2C008) to H:120 S:50 I:30%\n  Setting HSI Test Light 2 (400J5-F2C009) to H:120 S:50 I:30%\n"
    );
    let color = desktop.run(&server, &["color", "blue", "-i", "40"]);
    assert_eq!(
        color.stdout,
        "  Setting color Test Light 1 (400J5-F2C008) to blue at 40%\n  Setting color Test Light 2 (400J5-F2C009) to blue at 40%\n"
    );

    // Unlike the TypeScript CLI, which closed the socket after the first reply, every light
    // receives the effect.
    let effect = desktop.run(&server, &["effect", "set", "all", "lightning"]);
    assert_ok(&effect);
    assert_eq!(
        effect.stdout,
        "  Setting effect Test Light 1 (400J5-F2C008) to lightning\n  Setting effect Test Light 2 (400J5-F2C009) to lightning\nEffect lightning set on all\n"
    );
    assert_eq!(server.state(LIGHT_2)["effect_type"], "lightning");
}

#[test]
fn sets_and_reads_intensity_cct_hsi_and_color() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let intensity = desktop.run(&server, &["intensity", "50", LIGHT_1]);
    assert_eq!(intensity.stdout, "✓ Test Light 1 intensity set to 50%\n");
    assert_eq!(server.state(LIGHT_1)["intensity"], 500);
    let get = desktop.run(&server, &["intensity", "--get", "Test Light 1"]);
    assert_eq!(get.stdout, "✓ Test Light 1: 50%\n");

    let cct = desktop.run(&server, &["cct", "5600", LIGHT_1]);
    assert_eq!(cct.stdout, "✓ Test Light 1 temperature set to 5600K\n");
    assert_eq!(server.state(LIGHT_1)["work_mode"], "CCT");
    let cct = desktop.run(&server, &["cct", "3200", "-i", "80", LIGHT_1]);
    assert_eq!(
        cct.stdout,
        "✓ Test Light 1 temperature set to 3200K at 80% intensity\n"
    );
    assert_eq!(server.state(LIGHT_1)["intensity"], 800);
    let get = desktop.run(&server, &["cct", "--get", "Test Light 1"]);
    assert_eq!(get.stdout, "✓ Test Light 1: 3200K at 80% intensity\n");

    let hsi = desktop.run(&server, &["hsi", "240", "100", "50", LIGHT_1]);
    assert_eq!(hsi.stdout, "✓ Test Light 1 color set to H:240 S:100 I:50\n");
    let state = server.state(LIGHT_1);
    assert_eq!(
        (&state["hue"], &state["sat"], &state["work_mode"]),
        (&json!(240), &json!(100), &json!("HSI"))
    );
    let get = desktop.run(&server, &["hsi", "-g"]);
    assert_eq!(
        get.stdout,
        "✓ Test Light 1: H:240 S:100 I:50\n✓ Test Light 2: H:0 S:0 I:0\n"
    );

    let color = desktop.run(&server, &["color", "red", LIGHT_1]);
    assert_eq!(color.stdout, "✓ Test Light 1 color set to red\n");
    let get = desktop.run(&server, &["color", "-g", LIGHT_2]);
    assert_eq!(get.stdout, "✓ Test Light 2: HSI(0, 0, 0)\n");
}

#[test]
fn shows_status_and_capabilities() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let status = desktop.run(&server, &["status", LIGHT_1]);
    assert_ok(&status);
    assert_eq!(
        status.stdout,
        "Status for Test Light 1 (400J5-F2C008):\n  State: On\n  Mode: CCT\n  Intensity: 0%\n  Temperature: 3200K\n  HSI: Hue:0° Sat:0%\n"
    );
    let all = desktop.run(&server, &["status"]);
    assert!(
        all.stdout
            .starts_with("Fetching status for 2 light(s)...\nStatus for Test Light 1")
    );
    assert!(all.stdout.ends_with("  HSI: Hue:0° Sat:0%\n\n"));

    let info = desktop.run(&server, &["info", "Test Light 1"]);
    assert_eq!(
        info.stdout,
        "Capabilities for Test Light 1 (400J5-F2C008):\n\nLighting Support:\n  Correlated Color Temperature (CCT): No\n  Hue, Saturation, Intensity (HSI):   No\n  Red, Green, Blue (RGB):             No\n  Green-Magenta (GM):                 No\n\nAdvanced Features:\n  CCT Extension:      No\n  Advanced HSI:       No\n  GM v2 Support:      No\n"
    );

    let missing = desktop.run(&server, &["status", "nope"]);
    assert_eq!(missing.status, 1);
    assert_eq!(missing.stderr, "Device \"nope\" not found\n");
}

#[test]
fn manages_scenes_groups_presets_quickshots_and_effects() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let cases: &[(&[&str], &str)] = &[
        (&["scene", "list"], "No scenes found\n"),
        (
            &["scene", "save", "Evening"],
            "Scene \"Evening\" saved successfully\nData: { id: 'scene-123' }\n",
        ),
        (
            &["scene", "recall", "scene-1"],
            "Scene scene-1 recalled successfully\n",
        ),
        (
            &["scene", "update", "scene-1", "-n", "New"],
            "Scene scene-1 updated successfully\n",
        ),
        (
            &["scene", "delete", "scene-1"],
            "Scene scene-1 deleted successfully\n",
        ),
        (&["group", "list"], "No groups found\n"),
        (
            &["group", "create", "A"],
            "Group \"A\" created successfully\nData: { id: 'group-123', name: 'A' }\n",
        ),
        (
            &["group", "add", "g1", LIGHT_1],
            "Device 400J5-F2C008 added to group g1\n",
        ),
        (
            &["group", "remove", "g1", LIGHT_1],
            "Device 400J5-F2C008 removed from group g1\n",
        ),
        (
            &["group", "delete", "g1"],
            "Group g1 deleted successfully\n",
        ),
        (
            &["preset", "list"],
            "Available Presets:\n{\n  \"cct\": [],\n  \"color\": [],\n  \"effect\": []\n}\n",
        ),
        (
            &["preset", "recall", LIGHT_1, "p1"],
            "✓ Preset p1 recalled on Test Light 1\n",
        ),
        (
            &["quickshot", "list"],
            "Quickshots:\n1. Quickshot 1 (qs-123)\n",
        ),
        (
            &["quickshot", "set", "qs-999"],
            "Quickshot qs-999 applied successfully\n",
        ),
        (
            &["effect", "list"],
            "{\n  \"data\": [\n    \"fire\",\n    \"lightning\"\n  ]\n}\n",
        ),
        (
            &["effect", "set", LIGHT_1, "fire"],
            "Effect fire set on 400J5-F2C008\n",
        ),
        (
            &[
                "effect",
                "custom",
                LIGHT_1,
                "pulsing",
                "--params",
                r#"{"speed":3}"#,
            ],
            "Effect pulsing applied to 400J5-F2C008\n",
        ),
        (
            &["effect", "speed", LIGHT_1, "5"],
            "Effect speed applied to 400J5-F2C008\n",
        ),
        (
            &["effect", "intensity", "all", "500"],
            "Effect intensity applied to all\n",
        ),
        (
            &["fan", "mode", LIGHT_1, "1"],
            "Fan mode set to 1 (smart) on Test Light 1\n",
        ),
        (
            &["fan", "info", LIGHT_1],
            "Fan Information for Test Light 1:\n  Mode: 1\n  Reported RPM: undefined\n",
        ),
    ];
    for (args, expected) in cases {
        let run = desktop.run(&server, args);
        assert_eq!(run.status, 0, "{args:?}: {}", run.output());
        assert_eq!(run.stdout, *expected, "{args:?}");
        assert_eq!(run.stderr, "", "{args:?}");
    }
    let state = server.state(LIGHT_1);
    assert_eq!(state["effect_type"], "fire");
    assert_eq!(state["effect_name"], "pulsing");
    assert_eq!(state["effect_speed"], 5);
    assert_eq!(state["fan_mode"], 1);
    assert_eq!(server.state(LIGHT_2)["effect_intensity"], 500);
    let custom = server
        .writes()
        .into_iter()
        .find(|c| c["type"] == "set_effect")
        .unwrap();
    assert_eq!(custom["args"], json!({ "name": "pulsing", "speed": 3 }));
}

#[test]
fn ble_only_operations_fail_like_require_ble_controller() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let show = desktop.run(&server, &["scene", "show", "x"]);
    assert_eq!(show.status, 1);
    assert_eq!(show.stdout, "");
    assert_eq!(
        show.stderr,
        "Error: This operation requires --backend ble\n"
    );

    let stop = desktop.run(&server, &["effect", "stop", LIGHT_1]);
    assert_eq!(stop.status, 1);
    assert_eq!(
        stop.stderr,
        "✗ Failed to effect stop: This operation requires --backend ble\nError: This operation requires --backend ble\n"
    );

    let fan = desktop.run(&server, &["fan", "mode", LIGHT_1, "off"]);
    assert_eq!(
        fan.stderr,
        "✗ Failed to access fan settings: Extended fan modes require --backend ble for capability and safety checks\nError: Extended fan modes require --backend ble for capability and safety checks\n"
    );
}

/// A server that answers `kind` (for every node but `except`) with `code: 1`.
fn failing_server(kind: &'static str, except: Option<&'static str>) -> MockLightServer {
    MockLightServer::with_override(move |command| {
        let failing = command["type"] == kind
            && except.is_none_or(|id| command.get("node_id") != Some(&json!(id)));
        failing.then(|| {
            let mut reply = json!({
                "code": 1,
                "message": "boom",
                "request": { "type": kind },
            });
            if let Some(node) = command.get("node_id") {
                reply["node_id"] = node.clone();
            }
            reply
        })
    })
}

#[test]
fn reports_server_errors() {
    let server = failing_server("set_sleep", Some(LIGHT_1));
    let desktop = Desktop::new();
    let all = desktop.run(&server, &["on"]);
    assert_eq!(all.status, 1);
    assert_eq!(
        all.stdout,
        "  Turning on Test Light 1 (400J5-F2C008)\n  Turning on Test Light 2 (400J5-F2C009)\n"
    );
    assert_eq!(
        all.stderr,
        "Error from server: boom\n✗ Failed to turn on light: boom\n"
    );

    let one = desktop.run(&server, &["off", LIGHT_2]);
    assert_eq!(one.status, 1);
    assert_eq!(one.stdout, "");
    assert_eq!(
        one.stderr,
        "Error from server: boom\n✗ Failed to turn off light: boom\nError: boom\n"
    );

    // The background scene-list requests of the connection fail as well.
    let server = failing_server("get_scene_list", None);
    let scenes = desktop.run(&server, &["scene", "list"]);
    assert_eq!(scenes.status, 1);
    assert!(
        scenes
            .stderr
            .contains("Error from server: boom\nError getting scene list: boom\n"),
        "{}",
        scenes.stderr
    );
    assert!(
        scenes
            .stderr
            .lines()
            .all(|l| l == "Error from server: boom" || l == "Error getting scene list: boom"),
        "{}",
        scenes.stderr
    );
}

#[test]
fn starts_firmware_updates_only_through_the_desktop_namespace() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let url = server.url();
    let run = desktop.raw(&["desktop", "firmware", "update", LIGHT_1, "--url", &url]);
    assert_ok(&run);
    assert_eq!(
        run.stdout,
        "Firmware update started through Amaran Desktop: { status: 'updating' }\n"
    );
    assert_eq!(server.writes()[0]["type"], "update_firmware");

    let all = desktop.raw(&["desktop", "firmware", "update", "all", "--url", &url]);
    assert_ok(&all);
    assert_eq!(all.output(), "");
    let missing = desktop.raw(&["desktop", "firmware", "update", "nope", "--url", &url]);
    assert_eq!(missing.status, 1);
    assert_eq!(missing.stderr, "Device \"nope\" not found\n");
}

#[test]
fn auto_cct_updates_lights_that_are_on_and_skips_the_rest() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let args = [
        "auto-cct",
        "--lat",
        "40.7128",
        "--lon",
        "-74.0060",
        "--time",
        "2025-06-21T12:00:00-04:00",
    ];
    let run = desktop.run(&server, &args);
    assert_ok(&run);
    assert!(
        run.stdout.contains("  Updating 2 light(s)\n"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("  Setting Test Light 2 (400J5-F2C009) to 5321K at 98.8%\n")
    );
    let state = server.state(LIGHT_1);
    assert!(state["cct"].as_f64().unwrap() > 5000.0);
    assert!(state["intensity"].as_f64().unwrap() > 0.0);

    server.set_state(LIGHT_2, "sleep", json!(true));
    let run = desktop.run(&server, &args);
    assert!(
        run.stdout
            .contains("  Updating 1 light(s), skipped 1 off light(s)\n"),
        "{}",
        run.stdout
    );
    assert!(!run.stdout.contains("Test Light 2"));

    server.set_state(LIGHT_1, "sleep", json!(true));
    let run = desktop.run(&server, &args);
    assert!(run.stdout.ends_with(
        "All discovered lights are off; nothing to update.\n  Skipped 2 light(s) to avoid turning them on.\n"
    ));
}

#[test]
fn reports_connection_failures_without_autostart() {
    let desktop = Desktop::new();
    let refused = desktop.raw(&["list", "--backend", "desktop", "--url", "ws://127.0.0.1:1"]);
    assert_eq!(refused.status, 1);
    assert_eq!(
        refused.stdout,
        "Amaran desktop app is not running and autostart is disabled.\nEnable autostart with: amaran config --auto-start-app true\n"
    );
    assert_eq!(
        refused.stderr,
        "WebSocket connection failed to 127.0.0.1:1\nWebSocket connection failed to 127.0.0.1:1\nError: WebSocket connection failed: connect ECONNREFUSED 127.0.0.1:1\n"
    );

    // TLS URLs are accepted (`https:` as an alias of `wss:`), as in the Node.js backend.
    for url in ["wss://127.0.0.1:1", "https://127.0.0.1:1"] {
        let run = desktop.raw(&["list", "--backend", "desktop", "--url", url]);
        assert_eq!(run.status, 1);
        assert!(
            run.stderr.ends_with(
                "Error: WebSocket connection failed: connect ECONNREFUSED 127.0.0.1:1\n"
            ),
            "{url}: {}",
            run.stderr
        );
    }
}

#[test]
fn discovers_and_saves_the_desktop_url() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    let none = desktop.raw(&["desktop", "discover"]);
    assert_ok(&none);
    assert_eq!(
        none.stdout,
        "No local Amaran Desktop WebSocket found via lsof\n"
    );

    desktop.fake_lsof(&lsof_line(server.port));
    let found = desktop.raw(&["desktop", "discover", "-d"]);
    assert_ok(&found);
    let url = server.url();
    assert_eq!(
        found.stdout,
        format!(
            "[discovery] lsof candidates: [\n  {{ port: {port}, process: 'amaran', iface: '127.0.0.1' }},\n  {{ port: 1, process: 'amaran', iface: '127.0.0.1' }}\n]\nFound WebSocket: {url} (process: amaran)\nConfiguration saved successfully:\n  • WebSocket URL: {url}\nSaved to configuration.\n",
            port = server.port
        )
    );
    assert_eq!(
        desktop.cli.read_config(),
        json!({ "wsUrl": url, "autoStartApp": false })
    );

    // The saved URL is used without --url.
    desktop.fake_lsof("");
    let list = desktop.raw(&["list", "--backend", "desktop"]);
    assert_ok(&list);
    assert!(list.stdout.starts_with("Available lights:\n"));
}

#[test]
fn discovers_when_no_url_is_known_and_after_a_failed_connection() {
    let server = MockLightServer::start();
    let desktop = Desktop::new();
    desktop.fake_lsof(&lsof_line(server.port));
    let url = server.url();
    let saved = format!("Configuration saved successfully:\n  • WebSocket URL: {url}\n");

    let fresh = desktop.raw(&["list", "--backend", "desktop"]);
    assert_ok(&fresh);
    assert!(fresh.stdout.starts_with(&saved), "{}", fresh.stdout);

    let stale = desktop.raw(&["list", "--backend", "desktop", "--url", "ws://127.0.0.1:1"]);
    assert_ok(&stale);
    assert_eq!(
        stale.stderr,
        "WebSocket connection failed to 127.0.0.1:1\nWebSocket connection failed to 127.0.0.1:1\n"
    );
    assert!(stale.stdout.starts_with(&saved), "{}", stale.stdout);
    assert!(stale.stdout.ends_with("2. Test Light 2 (400J5-F2C009)\n"));
    assert_eq!(desktop.cli.read_config()["wsUrl"], Value::String(url));
}

/// A server that answers `kind` for `node` with `reply` ([`NO_REPLY`] or [`CLOSE`]).
fn withholding_server(
    kind: &'static str,
    node: &'static str,
    reply: &'static str,
) -> MockLightServer {
    MockLightServer::with_override(move |command| {
        (command["type"] == kind && command["node_id"] == node).then(|| json!(reply))
    })
}

#[test]
fn fails_all_light_commands_that_are_never_acknowledged() {
    let desktop = Desktop::new();
    let fast_timeout = [
        ("AMARAN_DESKTOP_PENDING_TIMEOUT_MS", "200"),
        ("AMARAN_DESKTOP_THROTTLE_MS", "0"),
    ];
    let server = withholding_server("set_sleep", LIGHT_2, NO_REPLY);
    let off = desktop.run_with_env(&server, &["off", "all"], &fast_timeout);
    assert_eq!(off.status, 1, "{}", off.output());
    assert_eq!(
        off.stdout,
        "  Turning off Test Light 1 (400J5-F2C008)\n  Turning off Test Light 2 (400J5-F2C009)\n"
    );
    assert_eq!(
        off.stderr,
        "✗ Failed to turn off light: Timed out waiting for a reply from Amaran Desktop\n"
    );
    assert_eq!(server.state(LIGHT_1)["sleep"], true);

    let server = withholding_server("set_system_effect", LIGHT_2, NO_REPLY);
    let effect = desktop.run_with_env(
        &server,
        &["effect", "set", "all", "lightning"],
        &fast_timeout,
    );
    assert_eq!(effect.status, 1, "{}", effect.output());
    // `LightController` resolved on the first reply and printed success.
    assert!(!effect.stdout.contains("set on all"), "{}", effect.stdout);
    assert_eq!(
        effect.stderr,
        "✗ Failed to set lightning: Timed out waiting for a reply from Amaran Desktop\nError: Timed out waiting for a reply from Amaran Desktop\n"
    );
}

#[test]
fn fails_pending_and_later_commands_when_desktop_disconnects() {
    let desktop = Desktop::new();
    let server = withholding_server("set_sleep", LIGHT_2, CLOSE);
    let off = desktop.run(&server, &["off", "all"]);
    assert_eq!(off.status, 1, "{}", off.output());
    assert_eq!(
        off.stdout,
        "  Turning off Test Light 1 (400J5-F2C008)\n  Turning off Test Light 2 (400J5-F2C009)\n"
    );
    assert_eq!(
        off.stderr,
        "✗ Failed to turn off light: Disconnected from WebSocket server\nWebSocket is not open or already closed\n"
    );

    // The connection closes on the first light, so the second light's command is sent after it.
    let server = withholding_server("set_system_effect", LIGHT_1, CLOSE);
    let effect = desktop.run_with_env(
        &server,
        &["effect", "set", "all", "lightning"],
        &[("AMARAN_DESKTOP_THROTTLE_MS", "250")],
    );
    assert_eq!(effect.status, 1, "{}", effect.output());
    assert!(!effect.stdout.contains("set on all"), "{}", effect.stdout);
    assert_eq!(
        effect.stderr,
        "✗ Failed to set lightning: Disconnected from WebSocket server\nWebSocket is not open or already closed\nError: Disconnected from WebSocket server\n"
    );
    let sent: Vec<Value> = server.writes();
    assert_eq!(sent.len(), 1, "{sent:?}");
}
