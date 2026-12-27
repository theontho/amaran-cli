//! Daemon startup, shutdown and supervised-recovery exit (`daemon.ts`).

use crate::common;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::oneshot;

use amaran_ble::daemon::{DaemonExit, DaemonOptions, run};
use amaran_ble::dashboard::LuxSettings;
use amaran_ble::service::fetch_health;
use amaran_mesh::storage::atomic_json;
use common::*;

fn prepare(dir: &tempfile::TempDir) {
    let ble = dir.path().join("ble");
    atomic_json(&ble.join("mesh.json"), &config()).unwrap();
    atomic_json(
        &ble.join("sequence.json"),
        &json!({"networkId": NETWORK_ID, "source": 32766, "next": 0}),
    )
    .unwrap();
}

fn options(dir: &tempfile::TempDir, ble: Arc<FakeBle>, monitor: bool) -> DaemonOptions {
    DaemonOptions {
        config_dir: Some(dir.path().to_path_buf()),
        port: 0,
        lux: Some(LuxSettings::default()),
        adapter: Some(ble),
        monitor,
        ..DaemonOptions::default()
    }
}

#[tokio::test]
async fn serves_the_api_holds_the_state_lock_and_shuts_down_gracefully() {
    let dir = temp_dir();
    prepare(&dir);
    let ble = FakeBle::new();
    let (stop, stopped) = oneshot::channel::<()>();
    let (bound, address) = oneshot::channel();
    let daemon = tokio::spawn(run(
        options(&dir, ble.clone(), false),
        async move {
            let _ = stopped.await;
        },
        move |addr| {
            let _ = bound.send(addr);
        },
    ));
    let address = address.await.unwrap();
    assert!(address.ip().is_loopback());
    let lock = dir.path().join("ble/daemon.lock");
    assert!(lock.exists());
    let health = fetch_health(address.port(), 2000).await.unwrap();
    assert_eq!(health["daemon"], true);
    assert_eq!(health["connected"], false);
    assert_eq!(health["connection"]["state"], "offline");
    assert_eq!(health["lights"].as_array().unwrap().len(), 2);
    assert!(dir.path().join("ble/dashboard-settings.json").exists());

    let second = run(options(&dir, ble.clone(), false), async {}, |_| {}).await;
    assert!(
        second.is_err(),
        "a second daemon cannot take the state directory"
    );

    stop.send(()).unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(10), daemon)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(exit, DaemonExit::Stopped);
    assert!(!lock.exists(), "shutdown releases the state lock");
}

#[tokio::test(start_paused = true)]
async fn exits_for_supervised_recovery_after_repeated_native_connect_timeouts() {
    let dir = temp_dir();
    prepare(&dir);
    let ble = FakeBle::new();
    let proxy = FakePeripheral::new("proxy", &config(), Fixtures::new(&config()));
    *proxy.connect_behavior.lock().unwrap() = Behavior::Hang;
    ble.add(proxy.clone());
    let exit = tokio::time::timeout(
        Duration::from_secs(600),
        run(options(&dir, ble, true), std::future::pending(), |_| {}),
    )
    .await
    .expect("the daemon exits by itself")
    .unwrap();
    match exit {
        DaemonExit::ResetRequired(error) => {
            assert!(error.contains("BLE connect timed out"), "{error}")
        }
        other => panic!("unexpected exit {other:?}"),
    }
    assert_eq!(proxy.cancels.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert!(!dir.path().join("ble/daemon.lock").exists());
}

#[tokio::test]
async fn refuses_to_start_without_an_imported_mesh() {
    let dir = temp_dir();
    let error = run(options(&dir, FakeBle::new(), false), async {}, |_| {})
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("No such file") || error.to_string().contains("not found"),
        "{error}"
    );
}
