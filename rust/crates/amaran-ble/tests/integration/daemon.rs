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

#[tokio::test]
async fn shuts_down_immediately_with_open_sse_and_health_wait_clients() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = temp_dir();
    prepare(&dir);
    let ble = FakeBle::new();
    let (stop, stopped) = oneshot::channel::<()>();
    let (bound, address) = oneshot::channel();
    let daemon = tokio::spawn(run(
        options(&dir, ble, false),
        async move {
            let _ = stopped.await;
        },
        move |addr| {
            let _ = bound.send(addr);
        },
    ));
    let address = address.await.unwrap();

    // Open an SSE /events stream and wait for the initial connected frame.
    let mut sse = tokio::net::TcpStream::connect(address).await.unwrap();
    sse.write_all(
        format!(
            "GET /events HTTP/1.1\r\nHost: {address}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut sse_buf = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(2), sse.read(&mut sse_buf))
        .await
        .unwrap()
        .unwrap();
    assert!(n > 0);
    let initial = String::from_utf8_lossy(&sse_buf[..n]);
    assert!(
        initial.contains("text/event-stream"),
        "expected SSE response headers: {initial}"
    );

    // Open a pending GET /health?wait=30000 while BLE is offline.
    let mut wait_conn = tokio::net::TcpStream::connect(address).await.unwrap();
    wait_conn
        .write_all(
            format!(
                "GET /health?wait=30000 HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let started = std::time::Instant::now();
    stop.send(()).unwrap();
    let exit = tokio::time::timeout(Duration::from_secs(2), daemon)
        .await
        .expect("daemon must shut down well under the 5s drain limit")
        .unwrap()
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(exit, DaemonExit::Stopped);
    assert!(
        elapsed < Duration::from_millis(500),
        "shutdown with open SSE + /health?wait= took {elapsed:?}, expected <500ms"
    );

    // SSE stream terminates cleanly at EOF.
    let mut sse_tail = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), sse.read_to_end(&mut sse_tail))
        .await
        .expect("SSE stream should close immediately")
        .unwrap();

    // Pending /health?wait=30000 receives a complete 200 OK JSON response immediately.
    let mut wait_resp = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(1),
        wait_conn.read_to_end(&mut wait_resp),
    )
    .await
    .expect("/health?wait= should finish immediately on shutdown")
    .unwrap();
    let wait_text = String::from_utf8_lossy(&wait_resp);
    assert!(
        wait_text.starts_with("HTTP/1.1 200 OK") && wait_text.contains("\"ok\":true"),
        "unexpected /health?wait= response: {wait_text}"
    );
}

#[tokio::test]
async fn graceful_shutdown_waits_for_inflight_mutation_while_closing_sse() {
    use std::future::IntoFuture;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use amaran_ble::controller::VerifiedController;
    use amaran_ble::library::LocalLibrary;
    use amaran_ble::link::MeshLink;
    use amaran_ble::server::{BleServer, ServerOptions};
    use amaran_ble::shared_config;

    struct SlowSendLink {
        inner: Arc<FakeLink>,
        send_started: Arc<tokio::sync::Notify>,
        send_delay: Duration,
    }

    #[async_trait::async_trait]
    impl MeshLink for SlowSendLink {
        fn ready(&self) -> bool {
            self.inner.ready()
        }
        async fn connect(&self) -> amaran_ble::Result<()> {
            self.inner.connect().await
        }
        async fn disconnect(&self) {
            self.inner.disconnect().await
        }
        async fn send(&self, address: u16, payload: &[u8]) -> amaran_ble::Result<()> {
            self.send_started.notify_one();
            tokio::time::sleep(self.send_delay).await;
            self.inner.send(address, payload).await
        }
        async fn read_state(&self, address: u16) -> amaran_ble::Result<amaran_mesh::FixtureState> {
            self.inner.read_state(address).await
        }
    }

    let cfg = config();
    let send_started = Arc::new(tokio::sync::Notify::new());
    let link = Arc::new(SlowSendLink {
        inner: FakeLink::new(&cfg),
        send_started: send_started.clone(),
        send_delay: Duration::from_millis(150),
    });
    let library = Arc::new(LocalLibrary::in_memory());
    let controller = VerifiedController::new(shared_config(cfg), link, Some(library.clone()));
    let server = BleServer::new(controller, library, ServerOptions::default()).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let srv = server.clone();
    let serve_task = tokio::spawn(
        axum::serve(listener, server.router())
            .with_graceful_shutdown(async move {
                let _ = stop_rx.await;
                srv.stop_monitoring();
            })
            .into_future(),
    );

    // 1. Open SSE /events client.
    let mut sse = tokio::net::TcpStream::connect(addr).await.unwrap();
    sse.write_all(
        format!("GET /events HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = [0u8; 256];
    let n = sse.read(&mut buf).await.unwrap();
    assert!(n > 0);

    // 2. Start an in-flight mutation that takes ~150ms.
    let mut post = tokio::net::TcpStream::connect(addr).await.unwrap();
    post.write_all(
        format!(
            "POST /lights/desk/on HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), send_started.notified())
        .await
        .expect("mutation should enter send()");

    // 3. Trigger graceful shutdown while both SSE and POST are active.
    let shutdown_at = std::time::Instant::now();
    stop_tx.send(()).unwrap();

    // SSE closes immediately without waiting for the 150ms mutation.
    let mut sse_tail = Vec::new();
    tokio::time::timeout(Duration::from_millis(100), sse.read_to_end(&mut sse_tail))
        .await
        .expect("SSE should close immediately when shutdown begins")
        .unwrap();

    // In-flight POST completes cleanly with 200 OK verified:true.
    let mut post_resp = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), post.read_to_end(&mut post_resp))
        .await
        .expect("in-flight mutation should finish cleanly")
        .unwrap();
    let post_text = String::from_utf8_lossy(&post_resp);
    assert!(
        post_text.starts_with("HTTP/1.1 200 OK") && post_text.contains("\"verified\":true"),
        "expected verified mutation response: {post_text}"
    );

    tokio::time::timeout(Duration::from_secs(1), serve_task)
        .await
        .expect("axum::serve should exit right after mutation completes")
        .unwrap()
        .unwrap();
    assert!(shutdown_at.elapsed() < Duration::from_secs(1));
}
