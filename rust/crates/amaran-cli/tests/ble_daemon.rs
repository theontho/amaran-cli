//! `ble serve` wiring end to end: the `amaran-ble` daemon with the in-daemon circadian
//! scheduler, over a Bluetooth adapter that is always powered off (no real Bluetooth).
//!
//! This file holds a single test because it points `AMARAN_CLI_CONFIG_DIR` at a temp dir for
//! the whole test process.

use std::sync::Arc;
use std::time::Duration;

use amaran_ble::backend::{Advertisement, BleAdapter, BlePeripheral};
use amaran_ble::daemon::{DaemonExit, DaemonOptions, run};
use amaran_ble::{BleError, Result as BleResult};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

struct PoweredOff;

#[async_trait]
impl BleAdapter for PoweredOff {
    async fn wait_powered_on(&self) -> BleResult<()> {
        Err(BleError::msg("Bluetooth is poweredOff"))
    }
    async fn powered_on(&self) -> bool {
        false
    }
    async fn start_scan(&self, _service: u16) -> BleResult<mpsc::UnboundedReceiver<Advertisement>> {
        Err(BleError::msg("Bluetooth is poweredOff"))
    }
    async fn stop_scan(&self) -> BleResult<()> {
        Ok(())
    }
    async fn peripheral(&self, _id: &str) -> BleResult<Arc<dyn BlePeripheral>> {
        Err(BleError::msg("Bluetooth is poweredOff"))
    }
}

async fn request(port: u16, method: &str, path: &str, body: Option<&Value>) -> Value {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let body = body.map(Value::to_string).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    let (_, body) = text.split_once("\r\n\r\n").unwrap();
    serde_json::from_str(body).unwrap_or_else(|_| panic!("{text}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn serves_circadian_status_and_settings_from_the_in_daemon_scheduler() {
    let root = std::env::var_os("AMARAN_TEST_TMP").map_or_else(std::env::temp_dir, Into::into);
    std::fs::create_dir_all(&root).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("amaran-ble-daemon-")
        .tempdir_in(root)
        .unwrap();
    let config_dir = dir.path().join("config");
    // SAFETY: the only test in this process; set before any thread reads the environment.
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
    let lights = dir.path().join("lights.json");
    std::fs::write(
        &lights,
        json!({
            "netKey": "00112233445566778899aabbccddeeff",
            "appKey": "ffeeddccbbaa99887766554433221100",
            "lights": [
                { "key": "desk", "name": "200x desk", "mac": "", "address": 6 },
                { "key": "back", "name": "150c back", "mac": "", "address": 10 },
            ],
        })
        .to_string(),
    )
    .unwrap();
    amaran_ble::setup::import_mesh(&lights, 32766, &config_dir.join("ble")).unwrap();

    let (stop, stopped) = oneshot::channel::<()>();
    let (bound, address) = oneshot::channel();
    let daemon = tokio::spawn(run(
        DaemonOptions {
            port: 0,
            adapter: Some(Arc::new(PoweredOff)),
            monitor: false,
            circadian: Some(amaran_cli::ble_daemon::circadian_factory()),
            ..DaemonOptions::default()
        },
        async move {
            let _ = stopped.await;
        },
        move |addr| {
            let _ = bound.send(addr);
        },
    ));
    let port = address.await.unwrap().port();

    let health = request(port, "GET", "/health", None).await;
    assert_eq!(health["features"]["circadianDashboard"], true, "{health}");
    assert_eq!(health["features"]["circadianSettings"], true, "{health}");

    let status = request(port, "GET", "/dashboard/circadian", None).await;
    let service = &status["result"]["service"];
    assert_eq!(service["runner"], "daemon", "{status}");
    assert_eq!(service["loaded"], false);
    assert_eq!(status["result"]["schedule"]["intervalMinutes"], 15);

    // Enabling from the dashboard saves the config and runs promptly; every light fails
    // because Bluetooth is off, and the failure is reported instead of stopping the loop.
    let updated = request(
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

    let rejected = request(
        port,
        "POST",
        "/dashboard/circadian/settings",
        Some(&json!({ "circadianMaxByLight": { "nope": 10 } })),
    )
    .await;
    assert_eq!(rejected["ok"], false, "{rejected}");

    // The status is cached for 30 s; wait for the run through the scheduler's own state.
    let mut last = Value::Null;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        // Bypass the cache: a settings update refreshes it.
        last = request(
            port,
            "POST",
            "/dashboard/circadian/settings",
            Some(&json!({})),
        )
        .await;
        if last["result"]["service"]["lastRunAt"].is_string() {
            break;
        }
    }
    let service = &last["result"]["service"];
    assert!(service["lastRunAt"].is_string(), "{last}");
    // Enabling from the dashboard saves the config and runs promptly; when Bluetooth is off,
    // the scheduler breaks early after the unavailable error and records it instead of stopping.
    assert!(
        service["lastError"]
            .as_str()
            .is_some_and(|e| e.starts_with("desk: ") && e.contains("Bluetooth is poweredOff")),
        "{last}"
    );

    stop.send(()).unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(10), daemon)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(exit, DaemonExit::Stopped);
}
