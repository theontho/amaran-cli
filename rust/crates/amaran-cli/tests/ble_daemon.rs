//! `ble serve` wiring end to end: the `amaran-ble` daemon with the in-daemon circadian
//! scheduler, over a Bluetooth adapter that is always powered off (no real Bluetooth).
//!
//! This file holds a single test because it points `AMARAN_CLI_CONFIG_DIR` at a temp dir for
//! the whole test process.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use amaran_ble::circadian::{CircadianFactory, CircadianService};
use amaran_ble::daemon::DaemonExit;
use amaran_cli::ble_daemon::DaemonCircadian;
use common::{daemon_request, import_two_light_mesh, spawn_powered_off_daemon};
use serde_json::{Value, json};

#[test]
fn serves_circadian_status_and_settings_from_the_in_daemon_scheduler() {
    let root = std::env::var_os("AMARAN_TEST_TMP").map_or_else(std::env::temp_dir, Into::into);
    std::fs::create_dir_all(&root).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("amaran-ble-daemon-")
        .tempdir_in(root)
        .unwrap();
    let config_dir = dir.path().join("config");
    // SAFETY: the only test in this process; set before creating the Tokio runtime or spawning threads.
    unsafe {
        std::env::set_var("AMARAN_CLI_CONFIG_DIR", &config_dir);
        std::env::set_var("HOME", dir.path().join("home"));
    }
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.json"),
        json!({
            "backend": "ble",
            "latitude": 37.8,
            "longitude": -122.4,
            "circadianDaemon": { "enabled": false, "intervalSeconds": 60 },
        })
        .to_string(),
    )
    .unwrap();
    import_two_light_mesh(dir.path(), &config_dir.join("ble"));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let scheduler_slot = Arc::new(Mutex::new(None));
        let slot = scheduler_slot.clone();
        let factory: CircadianFactory = Box::new(move |context| {
            let service = Arc::new(DaemonCircadian::new(context));
            *slot.lock().unwrap() = Some(service.scheduler().clone());
            service as Arc<dyn CircadianService>
        });
        let (port, stop, daemon) = spawn_powered_off_daemon(None, Some(factory)).await;
        let scheduler = scheduler_slot.lock().unwrap().clone().unwrap();

        let health = daemon_request(port, "GET", "/health", None).await;
        assert_eq!(health["features"]["circadianDashboard"], true, "{health}");
        assert_eq!(health["features"]["circadianSettings"], true, "{health}");

        let status = daemon_request(port, "GET", "/dashboard/circadian", None).await;
        let service = &status["result"]["service"];
        assert_eq!(service["runner"], "daemon", "{status}");
        assert_eq!(service["loaded"], false);
        assert_eq!(status["result"]["schedule"]["intervalMinutes"], 15);

        // Enabling from the dashboard saves the config and runs promptly; every light fails
        // because Bluetooth is off, and the failure is reported instead of stopping the loop.
        let updated = daemon_request(
            port,
            "POST",
            "/dashboard/circadian/settings",
            Some(&json!({ "enabled": true, "intervalSeconds": 120 })),
        )
        .await;
        assert_eq!(updated["ok"], true, "{updated}");
        assert_eq!(updated["result"]["settings"]["enabled"], true);
        assert_eq!(updated["result"]["settings"]["intervalSeconds"], 120);
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(config_dir.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(
            saved["circadianDaemon"],
            json!({ "enabled": true, "intervalSeconds": 120 })
        );

        let rejected = daemon_request(
            port,
            "POST",
            "/dashboard/circadian/settings",
            Some(&json!({ "circadianMaxByLight": { "nope": 10 } })),
        )
        .await;
        assert_eq!(rejected["ok"], false, "{rejected}");

        // Wait for the run on the scheduler's own state without mutating settings in a loop,
        // then invalidate the 30s status cache once to verify the HTTP payload.
        let mut completed = false;
        for _ in 0..200 {
            if scheduler.state().last_run_at.is_some() {
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(completed, "scheduler did not complete a run in time");
        let last = daemon_request(
            port,
            "POST",
            "/dashboard/circadian/settings",
            Some(&json!({})),
        )
        .await;
        let service = &last["result"]["service"];
        assert!(service["lastRunAt"].is_string(), "{last}");
        assert!(
            service["lastError"]
                .as_str()
                .is_some_and(|e| e.contains("Bluetooth is poweredOff")),
            "{last}"
        );

        stop.send(()).unwrap();
        let exit = tokio::time::timeout(Duration::from_secs(10), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(exit, DaemonExit::Stopped);
    });
}
