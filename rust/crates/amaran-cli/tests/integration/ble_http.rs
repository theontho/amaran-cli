//! Ports of `bleHttpControl.test.ts` and `intensityApi.test.ts`, driven through the binary
//! against an in-process fake daemon.

use crate::common;
use common::{Cli, FakeDaemon, Request, Response, basic_daemon, health};
use serde_json::{Value, json};

fn post(url: &str, body: Value, auth: Option<&str>) -> Request {
    Request {
        method: "POST".into(),
        url: url.into(),
        body: Some(body),
        authorization: auth.map(str::to_string),
        content_type: Some("application/json".into()),
    }
}

fn get(url: &str) -> Request {
    Request {
        method: "GET".into(),
        url: url.into(),
        body: None,
        authorization: None,
        content_type: None,
    }
}

#[test]
fn loads_ble_daemon_lights_as_cli_light_devices() {
    let daemon = basic_daemon(json!({ "library": true }));
    let run = Cli::new().run(&["list", "--url", &daemon.url]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(
        run.stdout,
        "Available lights:\n1. Key Light (key)\n   Type: ble-light\n2. Back Light (back)\n   Type: ble-light\n"
    );
    assert!(
        Cli::new()
            .run(&["ls", "-u", &daemon.url])
            .stdout
            .contains("2. Back Light (back)")
    );
}

#[test]
fn exposes_daemon_health_and_detailed_local_records() {
    let daemon = basic_daemon(json!({ "library": true, "meshConfig": true, "effects": true }));
    let cli = Cli::new();
    let health = cli.run(&["ble", "health", "--url", &daemon.url]);
    assert_eq!(health.status, 0, "{}", health.output());
    let parsed: Value = serde_json::from_str(&health.stdout).unwrap();
    assert_eq!(parsed["data"]["protocolVersion"], 2);
    assert_eq!(parsed["data"]["features"]["meshConfig"], true);

    let group = cli.run(&["group", "show", "group:work", "--url", &daemon.url]);
    assert_eq!(group.stdout, "{\n  \"data\": \"ok\"\n}\n");
    let scene = cli.run(&["scene", "show", "Evening", "--url", &daemon.url]);
    assert_eq!(scene.stdout, "{\n  \"data\": \"ok\"\n}\n");

    let requests = daemon.requests();
    assert!(requests.contains(&get("/groups/group%3Awork")));
    assert!(requests.contains(&get("/library/scenes/Evening")));
}

#[test]
fn sends_supported_commands_with_the_configured_api_key() {
    let daemon = basic_daemon(json!({}));
    let cli = Cli::new();
    cli.write_config(&json!({ "bleUrl": daemon.url, "bleApiKey": "test-key" }));

    let cct = cli.run(&["cct", "5600", "all", "--intensity", "75"]);
    assert_eq!(cct.status, 0, "{}", cct.output());
    assert_eq!(
        cct.output(),
        "",
        "all-light success is silent in the TypeScript CLI"
    );
    let intensity = cli.run(&["intensity", "25", "key"]);
    assert_eq!(intensity.stdout, "✓ Key Light intensity set to 25%\n");
    let off = cli.run(&["off", "key"]);
    assert_eq!(off.status, 0, "204 responses count as ok: {}", off.output());
    assert_eq!(off.stdout, "✓ Key Light turned off\n");

    let requests = daemon.requests();
    let auth = Some("Bearer test-key");
    assert!(requests.contains(&post(
        "/lights/key/cct",
        json!({ "kelvin": 5600, "brightness": 75 }),
        auth
    )));
    assert!(requests.contains(&post(
        "/lights/back/cct",
        json!({ "kelvin": 5600, "brightness": 75 }),
        auth
    )));
    assert!(requests.contains(&post(
        "/lights/key/brightness",
        json!({ "value": 25 }),
        auth
    )));
    assert!(requests.contains(&post("/lights/key/off", json!({}), auth)));
    assert!(requests.iter().all(|r| r.authorization.as_deref() == auth));
}

#[test]
fn routes_effect_animation_target_selection_and_saved_state_transitions() {
    let daemon = basic_daemon(json!({ "library": true, "effects": true }));
    let cli = Cli::new();
    for args in [
        vec!["effect", "animation-speed", "back", "4"],
        vec!["scene", "save", "Work", "--targets", "key"],
        vec!["quickshot", "update", "Workday", "--targets", "all"],
        vec!["preset", "recall", "back", "Portrait", "--fade", "2"],
    ] {
        let mut args = args.clone();
        args.extend(["--url", &daemon.url]);
        let run = cli.run(&args);
        assert_eq!(run.status, 0, "{args:?}: {}", run.output());
    }
    let requests = daemon.requests();
    assert!(requests.contains(&post(
        "/lights/back/effect-animation-speed",
        json!({ "value": 4 }),
        None
    )));
    assert!(requests.contains(&post(
        "/library/scenes",
        json!({ "name": "Work", "keys": ["key"] }),
        None
    )));
    assert!(requests.contains(&post(
        "/library/quickshots/Workday",
        json!({ "keys": "all" }),
        None
    )));
    assert!(requests.contains(&post(
        "/library/presets/Portrait/recall",
        json!({ "target": "back", "seconds": 2 }),
        None
    )));
}

#[test]
fn surfaces_a_friendly_error_when_the_daemon_is_unreachable() {
    let run = Cli::new().run(&["list", "--url", "http://127.0.0.1:1"]);
    assert_eq!(run.status, 1);
    assert_eq!(
        run.stderr,
        "Error: Unable to reach BLE backend at http://127.0.0.1:1/. Make sure the BLE service is running.\n"
    );
}

#[test]
fn reports_daemon_errors_and_invalid_json() {
    let daemon = FakeDaemon::start(|req| match req.url.as_str() {
        "/" => Response::json(health(json!({}))),
        "/lights/key/on" => Response::status(400, r#"{"ok":false,"error":"Readback mismatch"}"#),
        "/lights/back/on" => Response::status(200, "not json"),
        _ => Response::status(500, ""),
    });
    let cli = Cli::new();
    let run = cli.run(&["on", "key", "-u", &daemon.url]);
    assert_eq!(run.status, 1);
    assert_eq!(
        run.stderr,
        "✗ Failed to turn on light: Readback mismatch\nError: Readback mismatch\n"
    );
    let run = cli.run(&["on", "back", "-u", &daemon.url]);
    assert!(run.stderr.starts_with(&format!(
        "✗ Failed to turn on light: Invalid JSON response from BLE backend (200) at {}/lights/back/on: ",
        daemon.url
    )));
    // All-light failures are reported per fixture and only set the exit code.
    let run = cli.run(&["on", "-u", &daemon.url]);
    assert_eq!(run.status, 1);
    assert!(run.stderr.starts_with(
        "✗ Failed to turn on light: Key Light: Readback mismatch; Back Light: Invalid JSON"
    ));
    assert!(!run.stderr.contains("Error:"));
}

#[test]
fn rejects_unverified_commands_when_the_daemon_requires_verification() {
    let daemon = FakeDaemon::start(|req| match req.url.as_str() {
        "/" => Response::json(health(json!({ "verifiedCommands": true }))),
        _ => Response::json(json!({ "ok": true, "verified": false })),
    });
    let run = Cli::new().run(&["on", "key", "-u", &daemon.url]);
    assert_eq!(run.status, 1);
    assert!(
        run.stderr
            .contains("BLE daemon did not verify this command")
    );
}

#[test]
fn unknown_devices_and_unsupported_features_fail() {
    let daemon = basic_daemon(json!({}));
    let cli = Cli::new();
    let run = cli.run(&["on", "desk", "-u", &daemon.url]);
    assert_eq!(
        (run.status, run.stderr.as_str()),
        (1, "Device \"desk\" not found\n")
    );
    let run = cli.run(&["toggle", "key", "-u", &daemon.url]);
    assert_eq!(run.status, 1);
    assert_eq!(
        run.stderr,
        "✗ Failed to toggle light: Command is not supported by the BLE backend\nError: Command is not supported by the BLE backend\n"
    );
    // Device matching falls back to a case-insensitive name substring.
    let run = cli.run(&["on", "BACK", "-u", &daemon.url]);
    assert_eq!(run.stdout, "✓ Back Light turned on\n");
}

#[test]
fn intensity_maps_percent_to_the_api_for_all_lights_through_batch() {
    let daemon = basic_daemon(json!({ "batch": true, "color": true }));
    let cli = Cli::new();
    let cases: Vec<(Vec<&str>, &str, Value)> = vec![
        (
            vec!["intensity", "25", "all"],
            "brightness",
            json!({ "value": 25 }),
        ),
        (
            vec!["intensity", "0", "all"],
            "brightness",
            json!({ "value": 0 }),
        ),
        (
            vec!["intensity", "100"],
            "brightness",
            json!({ "value": 100 }),
        ),
        (
            vec!["cct", "3000", "--intensity", "30", "all"],
            "cct",
            json!({ "kelvin": 3000, "brightness": 30 }),
        ),
        (
            vec!["hsi", "120", "50", "40", "all"],
            "hsi",
            json!({ "brightness": 40, "hue": 120, "saturation": 50 }),
        ),
        (
            vec!["color", "red", "--intensity", "12", "all"],
            "color",
            json!({ "color": "red", "brightness": 12 }),
        ),
    ];
    for (args, action, body) in cases {
        let mut full = args.clone();
        full.extend(["-u", &daemon.url]);
        let run = cli.run(&full);
        assert_eq!(run.status, 0, "{args:?}: {}", run.output());
        let last = daemon.commands().pop().unwrap();
        assert_eq!(
            last,
            post(
                "/batch",
                json!({ "targets": "all", "action": action, "args": body, "broadcast": false }),
                None
            ),
            "{args:?}"
        );
    }
}

#[test]
fn validates_values_before_connecting() {
    let cli = Cli::new();
    let cases = [
        (
            vec!["intensity", "101", "key"],
            "Intensity must be a number between 0 and 100",
        ),
        (
            vec!["intensity", "-101", "--relative"],
            "Relative intensity must be between -100 and 100",
        ),
        (
            vec!["intensity"],
            "Error: value is required unless using --get",
        ),
        (
            vec!["cct", "999"],
            "Temperature must be between 1000K and 20000K",
        ),
        (
            vec!["cct", "5000", "-i", "x"],
            "Intensity must be a number between 0 and 100",
        ),
        (
            vec!["hsi", "361", "1", "1"],
            "Hue must be between 0 and 360",
        ),
        (
            vec!["hsi", "1"],
            "Hue, saturation, and intensity are required unless using --get",
        ),
        (vec!["color"], "error: missing required argument 'color'"),
    ];
    for (args, message) in cases {
        let run = cli.run(&args);
        assert_eq!(
            (run.status, run.stderr.trim_end()),
            (1, message),
            "{args:?}"
        );
    }
}

#[test]
fn relative_and_applied_values_come_from_daemon_readback() {
    let daemon = FakeDaemon::start(|req| match req.url.as_str() {
        "/" => Response::json(health(json!({ "relative": true }))),
        "/lights/key/cct" => {
            Response::json(json!({ "ok": true, "result": { "cct": 5610, "intensity": 300 } }))
        }
        "/lights/key/increment-brightness" => {
            Response::json(json!({ "ok": true, "result": { "intensity": 450 } }))
        }
        _ => Response::json(json!({ "ok": true })),
    });
    let cli = Cli::new();
    let run = cli.run(&["cct", "5604", "key", "-i", "30", "-u", &daemon.url]);
    assert_eq!(
        run.stdout,
        "✓ Key Light temperature set to 5610K (rounded from 5604K) at 30% intensity\n"
    );
    let run = cli.run(&["intensity", "-10", "key", "--relative", "-u", &daemon.url]);
    assert_eq!(
        run.stdout,
        "✓ Key Light intensity adjusted to 45% (relative request -10%)\n"
    );
    assert!(daemon.requests().contains(&post(
        "/lights/key/increment-brightness",
        json!({ "delta": -10 }),
        None
    )));
}

fn state_daemon() -> FakeDaemon {
    FakeDaemon::start(|req| {
        let mut base = health(json!({ "state": true }));
        base["lights"][0]["capabilities"] =
            json!({ "cct_support": true, "cct_min": 2500, "cct_max": 7500, "gm_support": true });
        base["groups"] =
            json!([{ "id": "group:desk", "name": "Desk", "members": ["key", "back"] }]);
        let key = json!({ "sleep": false, "intensity": 455, "mode": "cct", "cct": 5600, "gm": 10, "observedAt": "t" });
        let back = json!({ "sleep": true, "intensity": 200, "mode": "hsi", "hue": 120, "sat": 80, "observedAt": "t" });
        match req.url.as_str() {
            "/" => Response::json(base),
            "/lights/key/state" => Response::json(json!({ "ok": true, "result": key })),
            "/lights/back/state" => Response::json(json!({ "ok": true, "result": back })),
            "/lights/group%3Adesk/state" => {
                Response::json(json!({ "ok": true, "result": { "key": key, "back": back } }))
            }
            _ => Response::status(404, r#"{"ok":false,"error":"not found"}"#),
        }
    })
}

#[test]
fn getters_read_daemon_state() {
    let daemon = state_daemon();
    let cli = Cli::new();
    let url = daemon.url.as_str();
    assert_eq!(
        cli.run(&["on", "-g", "-u", url]).stdout,
        "✓ Key Light: ON\n✓ Back Light: OFF\n"
    );
    assert_eq!(
        cli.run(&["intensity", "-g", "key", "-u", url]).stdout,
        "✓ Key Light: 45.5%\n"
    );
    assert_eq!(
        cli.run(&["cct", "-g", "-u", url]).stdout,
        "✓ Key Light: 5600K at 45.5% intensity\n✓ Back Light: unknownK at 20% intensity\n"
    );
    assert_eq!(
        cli.run(&["hsi", "-g", "back", "-u", url]).stdout,
        "✓ Back Light: H:120 S:80 I:20\n"
    );
    assert_eq!(
        cli.run(&["color", "-g", "-u", url]).stdout,
        "✓ Key Light: CCT: 5600K, Intensity: 45.5%\n✓ Back Light: HSI(120, 80, 20)\n"
    );
    let group = cli.run(&["on", "-g", "desk", "-u", url]);
    assert_eq!(group.status, 0);
    assert_eq!(
        group.stderr,
        "✗ Desk: Failed to get status: A group has separate fixture states; use status <group> to inspect its members\n"
    );
}

#[test]
fn status_prints_fixture_and_group_state() {
    let daemon = state_daemon();
    let cli = Cli::new();
    let run = cli.run(&["status", "-u", &daemon.url]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(
        run.stdout,
        "Fetching status for 2 light(s)...\n\
         Status for Key Light (key):\n  State: On\n  Mode: cct\n  Intensity: 45.5%\n  Temperature: 5600K\n  G/M: +10\n\n\
         Status for Back Light (back):\n  State: Off\n  Mode: hsi\n  Intensity: 20%\n  HSI: Hue:120° Sat:80%\n\n"
    );
    let run = cli.run(&["status", "desk", "-u", &daemon.url]);
    assert_eq!(
        run.stdout,
        "Status for Desk (group:desk):\n\
         Status for key (key):\n  State: On\n  Mode: cct\n  Intensity: 45.5%\n  Temperature: 5600K\n  G/M: +10\n\
         Status for back (back):\n  State: Off\n  Mode: hsi\n  Intensity: 20%\n  HSI: Hue:120° Sat:80%\n"
    );
}

#[test]
fn info_prints_capabilities() {
    let daemon = state_daemon();
    let run = Cli::new().run(&["info", "key", "-u", &daemon.url]);
    assert_eq!(
        run.stdout,
        "Capabilities for Key Light (key):\n\nLighting Support:\n  Correlated Color Temperature (CCT): Yes (2500K - 7500K)\n  \
         Hue, Saturation, Intensity (HSI):   No\n  Red, Green, Blue (RGB):             No\n  \
         Green-Magenta (GM):                 Yes (undefined - undefined)\n\nAdvanced Features:\n  \
         CCT Extension:      No\n  Advanced HSI:       No\n  GM v2 Support:      No\n"
    );
}

#[test]
fn library_lists_and_callback_style_failures() {
    let daemon = FakeDaemon::start(|req| match (req.method.as_str(), req.url.as_str()) {
        ("GET", "/") => Response::json(health(json!({ "library": true }))),
        ("GET", "/library/scenes") => Response::json(
            json!({ "ok": true, "result": [{ "id": "s1", "name": "Evening" }, { "scene_id": "s2" }] }),
        ),
        ("GET", "/groups") => Response::json(json!({ "ok": true, "result": [] })),
        ("POST", "/groups") => Response::json(
            json!({ "ok": true, "result": { "id": "group:x", "name": "X", "members": [] } }),
        ),
        _ => Response::status(400, r#"{"ok":false,"error":"nope"}"#),
    });
    let cli = Cli::new();
    let url = daemon.url.as_str();
    assert_eq!(
        cli.run(&["scene", "list", "-u", url]).stdout,
        "Saved Scenes:\n1. Evening (s1)\n2. Unnamed (s2)\n"
    );
    assert_eq!(
        cli.run(&["group", "list", "-u", url]).stdout,
        "No groups found\n"
    );
    assert_eq!(
        cli.run(&["group", "create", "X", "-u", url]).stdout,
        "Group \"X\" created successfully\nData: { data: { id: 'group:x', name: 'X', members: [] } }\n"
    );
    let run = cli.run(&["scene", "delete", "s1", "-u", url]);
    assert_eq!(
        (run.status, run.stderr.as_str()),
        (1, "Error deleting scene: nope\n")
    );
}

#[test]
fn fan_info_prints_parsed_states() {
    let daemon = FakeDaemon::start(|req| match req.url.as_str() {
        "/" => Response::json(health(json!({ "fan": true }))),
        "/lights/key/fan" => Response::json(json!({ "ok": true, "result": {
            "mode": 1, "speed": 0, "temperature": 31, "highTemperature": false, "modeName": "smart",
            "allowedModes": ["smart", "medium"], "extra": true,
            "supported": { "silent": false, "low": false, "medium": true, "high": false, "off": false, "max": false, "smart": true, "manual": false }
        } })),
        _ => Response::status(404, r#"{"ok":false}"#),
    });
    let cli = Cli::new();
    let run = cli.run(&["fan", "info", "key", "-u", &daemon.url]);
    assert_eq!(
        run.stdout,
        "Fan Information for Key Light:\n  Mode: smart (1)\n  Reported RPM: 0 (zero reported; not a confirmed fan fault)\n  \
         Reported temperature: 31\n  Thermal protection: not active\n  Available profiles: smart, medium\n  \
         Not advertised by this fixture: manual, max, off, high, low, silent\n"
    );
    let json_run = cli.run(&["fan", "info", "key", "--json", "-u", &daemon.url]);
    let parsed: Value = serde_json::from_str(&json_run.stdout).unwrap();
    assert!(
        parsed["states"]["key"].get("extra").is_none(),
        "unknown keys are stripped like zod"
    );
    let run = cli.run(&["fan", "info", "-u", &daemon.url]);
    assert!(
        run.stderr
            .contains("Fan group/all control requires the updated BLE daemon")
    );
    let run = cli.run(&["fan", "mode", "key", "manual"]);
    assert_eq!(
        run.stderr,
        "Error: Manual fan mode requires an explicit RPM setting (--rpm)\n"
    );
}

#[test]
fn programs_poll_until_completion_or_return_in_background() {
    let daemon = FakeDaemon::start(|req| match (req.method.as_str(), req.url.as_str()) {
        ("GET", "/") => Response::json(health(json!({ "programs": true }))),
        ("POST", "/programs") => Response::json(
            json!({ "ok": true, "result": { "frames": 0, "state": "running", "id": "job-1" } }),
        ),
        ("GET", "/programs/job-1") => Response::json(
            json!({ "ok": true, "result": { "id": "job-1", "frames": 4, "state": "completed" } }),
        ),
        _ => Response::status(404, r#"{"ok":false}"#),
    });
    let cli = Cli::new();
    let file = cli.dir.path().join("timeline.json");
    std::fs::write(
        &file,
        r#"{"cues":[{"at":0,"action":"brightness","args":{"value":10}}],"restore":false}"#,
    )
    .unwrap();
    let file = file.to_str().unwrap();

    let run = cli.run(&[
        "ble",
        "program",
        file,
        "--targets",
        "key, back",
        "-u",
        &daemon.url,
    ]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(
        run.stdout,
        "{\n  \"id\": \"job-1\",\n  \"state\": \"completed\",\n  \"frames\": 4\n}\n"
    );
    let start = daemon
        .commands()
        .into_iter()
        .find(|r| r.url == "/programs")
        .unwrap();
    assert_eq!(
        start.body.unwrap(),
        json!({ "cues": [{ "at": 0, "action": "brightness", "args": { "value": 10 } }], "restore": false, "kind": "timeline", "targets": ["key", "back"] })
    );

    let run = cli.run(&[
        "ble",
        "program",
        file,
        "--background",
        "--no-restore",
        "-u",
        &daemon.url,
    ]);
    assert_eq!(
        run.stdout,
        "{\n  \"id\": \"job-1\",\n  \"state\": \"running\",\n  \"frames\": 0\n}\n"
    );

    let run = cli.run(&["ble", "jobs", "status"]);
    assert_eq!(
        run.stderr,
        "Error: Use jobs list, jobs status ID, or jobs stop ID\n"
    );
}

#[test]
fn ble_status_skips_hsi_double_read_and_uses_bulk_dashboard_status() {
    // 1. Without dashboardStatus: 1 GET /lights/:id/state per light, even for HSI (no fallback getCCT double-read).
    let daemon = state_daemon();
    let cli = Cli::new();
    let run = cli.run(&["status", "-u", &daemon.url]);
    assert_eq!(run.status, 0, "{}", run.output());
    let urls: Vec<String> = daemon.requests().into_iter().map(|r| r.url).collect();
    assert_eq!(urls.len(), 3, "expected 1 health + 2 state reads: {urls:?}");
    assert_eq!(urls[0], "/");
    assert!(urls.contains(&"/lights/key/state".to_string()));
    assert!(urls.contains(&"/lights/back/state".to_string()));

    // 2. With dashboardStatus: 1 GET / + 1 GET /dashboard/status total (0 per-light state reads).
    let bulk_daemon = FakeDaemon::start(|req| {
        let mut base = health(json!({ "state": true, "dashboardStatus": true }));
        base["lights"][0]["capabilities"] =
            json!({ "cct_support": true, "cct_min": 2500, "cct_max": 7500, "gm_support": true });
        let key = json!({ "sleep": false, "intensity": 455, "mode": "cct", "cct": 5600, "gm": 10, "observedAt": "t" });
        let back = json!({ "sleep": true, "intensity": 200, "mode": "hsi", "hue": 120, "sat": 80, "observedAt": "t" });
        match req.url.as_str() {
            "/" => Response::json(base),
            "/dashboard/status" => Response::json(json!({
                "ok": true,
                "verified": true,
                "result": {
                    "version": 1,
                    "updatedAt": "t",
                    "connected": true,
                    "lighting": { "key": key, "back": back },
                    "fans": {},
                    "simulatedCct": {},
                    "estimatedLux": {},
                }
            })),
            _ => Response::status(404, r#"{"ok":false,"error":"not found"}"#),
        }
    });
    let bulk_run = cli.run(&["status", "-u", &bulk_daemon.url]);
    assert_eq!(bulk_run.status, 0, "{}", bulk_run.output());
    assert_eq!(bulk_run.stdout, run.stdout);
    let bulk_urls: Vec<String> = bulk_daemon.requests().into_iter().map(|r| r.url).collect();
    assert_eq!(bulk_urls, vec!["/", "/dashboard/status"]);
}

#[test]
fn ble_info_performs_zero_live_ble_reads() {
    let daemon = state_daemon();
    let cli = Cli::new();
    let run = cli.run(&["info", "-u", &daemon.url]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert!(run.stdout.contains("Capabilities for Key Light (key):"));
    assert!(run.stdout.contains("Capabilities for Back Light (back):"));
    let urls: Vec<String> = daemon.requests().into_iter().map(|r| r.url).collect();
    assert_eq!(urls, vec!["/"]);
}

#[test]
fn ble_health_dashboard_and_wait_ready_reuse_initial_health_request() {
    let daemon = basic_daemon(json!({ "library": true }));
    let cli = Cli::new();

    let health = cli.run(&["ble", "health", "-u", &daemon.url]);
    assert_eq!(health.status, 0, "{}", health.output());
    assert_eq!(
        daemon
            .requests()
            .into_iter()
            .map(|r| r.url)
            .collect::<Vec<_>>(),
        vec!["/"]
    );

    let daemon2 = basic_daemon(json!({ "library": true }));
    let dash = cli.run(&["ble", "dashboard", "-u", &daemon2.url]);
    assert_eq!(dash.status, 0, "{}", dash.output());
    assert_eq!(
        daemon2
            .requests()
            .into_iter()
            .map(|r| r.url)
            .collect::<Vec<_>>(),
        vec!["/"]
    );

    let daemon3 = basic_daemon(json!({ "library": true }));
    let ready = cli.run(&["ble", "wait-ready", "-u", &daemon3.url]);
    assert_eq!(ready.status, 0, "{}", ready.output());
    assert_eq!(
        daemon3
            .requests()
            .into_iter()
            .map(|r| r.url)
            .collect::<Vec<_>>(),
        vec!["/"]
    );
}

#[test]
fn ble_status_skips_bulk_for_single_light_and_falls_back_when_bulk_errors() {
    let key = json!({ "sleep": false, "intensity": 455, "mode": "cct", "cct": 5600, "gm": 10, "observedAt": "t" });
    let back = json!({ "sleep": true, "intensity": 200, "mode": "hsi", "hue": 120, "sat": 80, "observedAt": "t" });

    // 1. Single connected light skips /dashboard/status and uses /lights/:id/state directly.
    let single_key = key.clone();
    let single_daemon = FakeDaemon::start(move |req| {
        let mut base = health(json!({ "state": true, "dashboardStatus": true }));
        base["lights"] = json!([base["lights"][0]]);
        match req.url.as_str() {
            "/" => Response::json(base),
            "/lights/key/state" => {
                Response::json(json!({ "ok": true, "verified": true, "result": single_key }))
            }
            _ => Response::status(500, r#"{"ok":false,"error":"unexpected request"}"#),
        }
    });
    let single_run = Cli::new().run(&["status", "-u", &single_daemon.url]);
    assert_eq!(single_run.status, 0, "{}", single_run.output());
    let single_urls: Vec<String> = single_daemon
        .requests()
        .into_iter()
        .map(|r| r.url)
        .collect();
    assert_eq!(single_urls, vec!["/", "/lights/key/state"]);

    // 2. Multi-light /dashboard/status HTTP 503 falls back cleanly to per-light state reads.
    let fallback_daemon = FakeDaemon::start(move |req| {
        let base = health(json!({ "state": true, "dashboardStatus": true }));
        match req.url.as_str() {
            "/" => Response::json(base),
            "/dashboard/status" => Response::status(
                503,
                r#"{"ok":false,"error":"Dashboard readback timed out"}"#,
            ),
            "/lights/key/state" => {
                Response::json(json!({ "ok": true, "verified": true, "result": key }))
            }
            "/lights/back/state" => {
                Response::json(json!({ "ok": true, "verified": true, "result": back }))
            }
            _ => Response::status(404, r#"{"ok":false,"error":"not found"}"#),
        }
    });
    let fallback_run = Cli::new().run(&["status", "-u", &fallback_daemon.url]);
    assert_eq!(fallback_run.status, 0, "{}", fallback_run.output());
    let mut fallback_urls: Vec<String> = fallback_daemon
        .requests()
        .into_iter()
        .map(|r| r.url)
        .collect();
    assert_eq!(fallback_urls[0], "/");
    assert_eq!(fallback_urls[1], "/dashboard/status");
    let mut rest = fallback_urls.split_off(2);
    rest.sort();
    assert_eq!(rest, vec!["/lights/back/state", "/lights/key/state"]);
}

#[test]
fn toggle_all_routes_through_batch_when_supported() {
    let daemon = basic_daemon(json!({ "batch": true, "toggle": true }));
    let run = Cli::new().run(&["toggle", "all", "-u", &daemon.url]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(
        daemon.commands(),
        vec![post(
            "/batch",
            json!({ "targets": "all", "action": "toggle", "args": {}, "broadcast": false }),
            None
        )]
    );
}

#[test]
fn get_all_commands_use_bulk_dashboard_status_and_skip_disconnected() {
    let daemon = FakeDaemon::start(|req| match req.url.as_str() {
        "/" => Response::json(json!({
            "ok": true,
            "daemon": true,
            "protocolVersion": 2,
            "connected": true,
            "features": { "state": true, "dashboardStatus": true },
            "lights": [
                { "key": "key", "name": "Key Light", "model": "200x-s" },
                { "key": "away", "name": "Away Light", "model": "200x-s", "disconnected": true },
                { "key": "back", "name": "Back Light", "model": "150c" }
            ],
            "groups": []
        })),
        "/dashboard/status" => Response::json(json!({
            "ok": true,
            "verified": true,
            "result": {
                "version": 1,
                "updatedAt": "2026-01-01T00:00:00Z",
                "connected": true,
                "lighting": {
                    "key": { "sleep": false, "intensity": 500, "mode": "cct", "cct": 4800, "observedAt": "2026-01-01T00:00:00Z" },
                    "back": { "sleep": true, "intensity": 400, "mode": "effect", "effect": "fire", "observedAt": "2026-01-01T00:00:00Z" }
                },
                "fans": {}
            }
        })),
        _ => Response::status(500, r#"{"ok":false,"error":"unexpected per-light read"}"#),
    });

    let cli = Cli::new();
    for (args, expected) in [
        (vec!["cct", "--get", "all"], "4800K at 50% intensity"),
        (vec!["intensity", "--get", "all"], "50%"),
        (vec!["on", "--get", "all"], "Key Light: ON"),
        (vec!["off", "--get", "all"], "Back Light: OFF"),
        (vec!["hsi", "--get", "all"], "Intensity: 50% (HSI unknown)"),
        (vec!["color", "--get", "all"], "Back Light: Intensity: 40%"),
    ] {
        let mut full = args.clone();
        full.extend(["-u", &daemon.url]);
        let run = cli.run(&full);
        assert_eq!(run.status, 0, "{args:?}: {}", run.output());
        assert!(run.stdout.contains(expected), "{args:?}: {}", run.stdout);
        assert!(
            run.stdout.contains("Away Light: Disconnected (away)"),
            "{args:?}: {}",
            run.stdout
        );
    }
    let urls: Vec<String> = daemon.requests().into_iter().map(|r| r.url).collect();
    // 6 commands * (GET / + GET /dashboard/status) = 12 requests total, zero per-light reads
    assert_eq!(urls.len(), 12, "{urls:?}");
    assert!(urls.iter().all(|u| u == "/" || u == "/dashboard/status"));
}

#[test]
fn effect_speed_animation_speed_and_intensity_all_route_through_batch() {
    let daemon = basic_daemon(json!({ "batch": true, "effects": true }));
    let cli = Cli::new();
    for args in [
        vec!["effect", "speed", "all", "6"],
        vec!["effect", "animation-speed", "all", "4"],
        vec!["effect", "intensity", "all", "500"],
    ] {
        let mut full = args.clone();
        full.extend(["-u", &daemon.url]);
        let run = cli.run(&full);
        assert_eq!(run.status, 0, "{args:?}: {}", run.output());
    }
    assert_eq!(
        daemon.commands(),
        vec![
            post(
                "/batch",
                json!({ "targets": "all", "action": "effect-speed", "args": { "value": 6 }, "broadcast": false }),
                None
            ),
            post(
                "/batch",
                json!({ "targets": "all", "action": "effect-animation-speed", "args": { "value": 4 }, "broadcast": false }),
                None
            ),
            post(
                "/batch",
                json!({ "targets": "all", "action": "effect-intensity", "args": { "value": 50 }, "broadcast": false }),
                None
            ),
        ]
    );
}

#[test]
fn ble_info_all_preserves_device_order() {
    let daemon = FakeDaemon::start(|req| match req.url.as_str() {
        "/" => Response::json(json!({
            "ok": true,
            "daemon": true,
            "protocolVersion": 2,
            "connected": true,
            "features": { "productInfo": true },
            "lights": [
                { "key": "l1", "name": "L1" },
                { "key": "l2", "name": "L2" },
                { "key": "l3", "name": "L3" },
                { "key": "l4", "name": "L4" }
            ],
            "groups": []
        })),
        url if url.starts_with("/lights/") && url.ends_with("/info") => {
            let key = &url["/lights/".len()..url.len() - "/info".len()];
            Response::json(json!({ "ok": true, "result": { "key": key } }))
        }
        _ => Response::status(404, r#"{"ok":false,"error":"not found"}"#),
    });
    let run = Cli::new().run(&["ble", "info", "-u", &daemon.url]);
    assert_eq!(run.status, 0, "{}", run.output());
    let headers: Vec<&str> = run
        .stdout
        .lines()
        .filter(|line| !line.starts_with(' ') && line.ends_with(" {"))
        .collect();
    assert_eq!(headers, vec!["l1 {", "l2 {", "l3 {", "l4 {"]);
}

#[tokio::test]
async fn ble_http_plain_http_skips_system_tls_roots_and_https_stays_intact() {
    use amaran_cli::ble_http::BleHttp;

    let daemon = basic_daemon(json!({ "state": true }));
    let http_client = BleHttp::connect(Some(&daemon.url), None).await.unwrap();
    assert_eq!(http_client.devices().len(), 2);

    // Plain-HTTP client works repeatedly for health reads.
    let health = http_client.get_health().await.unwrap().unwrap();
    assert_eq!(health["data"]["ok"], true);

    // HTTPS URLs (mixed/lower case) still construct a full platform-verifier TLS client cleanly.
    let https_lower = BleHttp::new("https://127.0.0.1:2708", None);
    let https_upper = BleHttp::new("HTTPS://127.0.0.1:2708/", None);
    assert!(https_lower.devices().is_empty());
    assert!(https_upper.devices().is_empty());
}

#[test]
fn ble_info_all_uses_batch_endpoint_and_falls_back_on_legacy_daemons() {
    use std::sync::{Arc, Mutex};

    // 1. Modern daemon (features.productInfo && features.batch) -> 1 GET /lights/all/info call!
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = seen.clone();
    let daemon = FakeDaemon::start(move |req| {
        seen_c.lock().unwrap().push(req.url.clone());
        match req.url.as_str() {
            "/" => Response::json(json!({
                "ok": true,
                "daemon": true,
                "protocolVersion": 2,
                "connected": true,
                "features": { "productInfo": true, "batch": true },
                "lights": [
                    { "key": "l1", "name": "L1" },
                    { "key": "l2", "name": "L2", "disconnected": true },
                    { "key": "l3", "name": "L3" }
                ],
                "groups": []
            })),
            "/lights/all/info" => Response::json(json!({
                "ok": true,
                "verified": true,
                "result": {
                    "l1": { "key": "l1", "firmware": "2.0" },
                    "l3": { "key": "l3", "firmware": "2.0" }
                }
            })),
            _ => Response::status(404, r#"{"ok":false,"error":"not found"}"#),
        }
    });
    let run = Cli::new().run(&["ble", "info", "-u", &daemon.url]);
    assert_eq!(run.status, 0, "{}", run.output());
    assert_eq!(*seen.lock().unwrap(), vec!["/", "/lights/all/info"]);
    let headers: Vec<&str> = run
        .stdout
        .lines()
        .filter(|line| !line.starts_with(' ') && line.ends_with(" {"))
        .collect();
    assert_eq!(headers, vec!["l1 {", "l3 {"]);
    assert!(run.stdout.contains("\"firmware\": \"2.0\""));

    // 2. Legacy daemon returning 400 "Unknown fixture: all" or 404/405 falls back cleanly to per-light /lights/:id/info.
    for (status, err_msg) in [
        (404u16, "Unknown BLE API route"),
        (405u16, "Method not allowed"),
        (400u16, "Unknown fixture: all"),
    ] {
        let seen_fb = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_fb_c = seen_fb.clone();
        let legacy = FakeDaemon::start(move |req| {
            seen_fb_c.lock().unwrap().push(req.url.clone());
            match req.url.as_str() {
                "/" => Response::json(json!({
                    "ok": true,
                    "daemon": true,
                    "protocolVersion": 2,
                    "connected": true,
                    "features": { "productInfo": true, "batch": true },
                    "lights": [
                        { "key": "l1", "name": "L1" },
                        { "key": "l2", "name": "L2" }
                    ],
                    "groups": []
                })),
                "/lights/all/info" => {
                    Response::status(status, &format!(r#"{{"ok":false,"error":"{err_msg}"}}"#))
                }
                url if url.starts_with("/lights/") && url.ends_with("/info") => {
                    let key = &url["/lights/".len()..url.len() - "/info".len()];
                    Response::json(json!({ "ok": true, "result": { "key": key } }))
                }
                _ => Response::status(404, r#"{"ok":false,"error":"not found"}"#),
            }
        });
        let run = Cli::new().run(&["ble", "info", "-u", &legacy.url]);
        assert_eq!(run.status, 0, "status={status} {}", run.output());
        let seen = seen_fb.lock().unwrap().clone();
        assert_eq!(&seen[..2], &["/", "/lights/all/info"]);
        let mut fallback_reqs = seen[2..].to_vec();
        fallback_reqs.sort();
        assert_eq!(fallback_reqs, vec!["/lights/l1/info", "/lights/l2/info"]);
        let l1_pos = run.stdout.find("l1").unwrap_or(usize::MAX);
        let l2_pos = run.stdout.find("l2").unwrap_or(0);
        assert!(
            l1_pos < l2_pos,
            "expected deterministic CLI output order l1 before l2: {}",
            run.stdout
        );
    }

    // 3. Real 503 BLE unavailable propagates immediately without per-light fallback spam.
    let seen_503 = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_503_c = seen_503.clone();
    let offline = FakeDaemon::start(move |req| {
        seen_503_c.lock().unwrap().push(req.url.clone());
        match req.url.as_str() {
            "/" => Response::json(json!({
                "ok": true,
                "daemon": true,
                "protocolVersion": 2,
                "connected": false,
                "features": { "productInfo": true, "batch": true },
                "lights": [
                    { "key": "l1", "name": "L1" },
                    { "key": "l2", "name": "L2" }
                ],
                "groups": []
            })),
            "/lights/all/info" => {
                Response::status(503, r#"{"ok":false,"error":"Bluetooth is offline"}"#)
            }
            _ => Response::status(404, r#"{"ok":false,"error":"not found"}"#),
        }
    });
    let run = Cli::new().run(&["ble", "info", "-u", &offline.url]);
    assert_ne!(run.status, 0);
    assert_eq!(*seen_503.lock().unwrap(), vec!["/", "/lights/all/info"]);
}
