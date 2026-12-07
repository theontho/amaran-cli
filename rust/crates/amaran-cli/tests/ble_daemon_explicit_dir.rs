//! A daemon started with an explicit config directory keeps its circadian settings there,
//! never in the default directory, and serializes concurrent settings updates.
//!
//! This file holds a single test because it points `AMARAN_CLI_CONFIG_DIR` (the default
//! directory) at a temp dir for the whole test process.

use std::sync::Arc;
use std::time::Duration;

use amaran_ble::backend::{Advertisement, BleAdapter, BlePeripheral};
use amaran_ble::daemon::{DaemonOptions, run};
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
async fn explicit_config_dir_is_isolated_and_settings_updates_do_not_race() {
    let root = std::env::var_os("AMARAN_TEST_TMP").map_or_else(std::env::temp_dir, Into::into);
    std::fs::create_dir_all(&root).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("amaran-ble-explicit-")
        .tempdir_in(root)
        .unwrap();
    let default_dir = dir.path().join("default");
    let explicit_dir = dir.path().join("explicit");
    // SAFETY: the only test in this process; set before any thread reads the environment.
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
    amaran_ble::setup::import_mesh(&lights, 32766, &explicit_dir.join("ble")).unwrap();

    let (stop, stopped) = oneshot::channel::<()>();
    let (bound, address) = oneshot::channel();
    let daemon = tokio::spawn(run(
        DaemonOptions {
            port: 0,
            adapter: Some(Arc::new(PoweredOff)),
            monitor: false,
            config_dir: Some(explicit_dir.clone()),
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

    let status = request(port, "GET", "/dashboard/circadian", None).await;
    assert_eq!(
        status["result"]["settings"]["intervalSeconds"], 60,
        "status must come from the explicit directory: {status}"
    );

    // Two per-light cap edits at once must both survive the read-merge-save.
    let desk = json!({ "circadianMaxByLight": { "desk": 40 } });
    let back = json!({ "circadianMaxByLight": { "back": 60 } });
    let (first, second) = tokio::join!(
        request(port, "POST", "/dashboard/circadian/settings", Some(&desk)),
        request(port, "POST", "/dashboard/circadian/settings", Some(&back)),
    );
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(second["ok"], true, "{second}");
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(explicit_dir.join("config.json")).unwrap())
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
}
