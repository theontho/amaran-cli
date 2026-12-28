//! A daemon started with an explicit config directory keeps its circadian settings there,
//! never in the default directory, and serializes concurrent settings updates.
//!
//! This file holds a single test because it points `AMARAN_CLI_CONFIG_DIR` (the default
//! directory) at a temp dir for the whole test process.

mod common;

use std::time::Duration;

use common::{daemon_request, import_two_light_mesh, spawn_powered_off_daemon};
use serde_json::{Value, json};

#[test]
fn explicit_config_dir_is_isolated_and_settings_updates_do_not_race() {
    let root = std::env::var_os("AMARAN_TEST_TMP").map_or_else(std::env::temp_dir, Into::into);
    std::fs::create_dir_all(&root).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("amaran-ble-explicit-")
        .tempdir_in(root)
        .unwrap();
    let default_dir = dir.path().join("default");
    let explicit_dir = dir.path().join("explicit");
    // SAFETY: the only test in this process; set before creating the Tokio runtime or spawning threads.
    unsafe {
        std::env::set_var("AMARAN_CLI_CONFIG_DIR", &default_dir);
        std::env::set_var("HOME", dir.path().join("home"));
    }
    let config = |interval: u64| {
        json!({
            "backend": "ble",
            "latitude": 37.8,
            "longitude": -122.4,
            "circadianDaemon": { "enabled": false, "intervalSeconds": interval },
        })
        .to_string()
    };
    std::fs::create_dir_all(&default_dir).unwrap();
    std::fs::create_dir_all(&explicit_dir).unwrap();
    std::fs::write(default_dir.join("config.json"), config(300)).unwrap();
    std::fs::write(explicit_dir.join("config.json"), config(60)).unwrap();
    let default_before = std::fs::read_to_string(default_dir.join("config.json")).unwrap();
    import_two_light_mesh(dir.path(), &explicit_dir.join("ble"));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let (port, stop, daemon) = spawn_powered_off_daemon(
            Some(explicit_dir.clone()),
            Some(amaran_cli::ble_daemon::circadian_factory()),
        )
        .await;

        let status = daemon_request(port, "GET", "/dashboard/circadian", None).await;
        assert_eq!(
            status["result"]["settings"]["intervalSeconds"], 60,
            "status must come from the explicit directory: {status}"
        );

        // Two per-light cap edits at once must both survive the read-merge-save.
        let desk = json!({ "circadianMaxByLight": { "desk": 40 } });
        let back = json!({ "circadianMaxByLight": { "back": 60 } });
        let (first, second) = tokio::join!(
            daemon_request(port, "POST", "/dashboard/circadian/settings", Some(&desk)),
            daemon_request(port, "POST", "/dashboard/circadian/settings", Some(&back)),
        );
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(second["ok"], true, "{second}");
        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(explicit_dir.join("config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved["circadianMaxByLight"],
            json!({ "desk": 40, "back": 60 }),
            "{saved}"
        );
        assert_eq!(
            std::fs::read_to_string(default_dir.join("config.json")).unwrap(),
            default_before,
            "the default config directory must not be written"
        );

        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(10), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    });
}
