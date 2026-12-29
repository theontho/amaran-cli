//! Mesh transport outage recovery (port of `bleTransportRecovery.test.ts`)
//! plus end-to-end mesh PDU exchanges through the fake Bluetooth adapter.

use crate::common;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use amaran_ble::availability::ConnectionState;
use amaran_ble::link::MeshLink;
use amaran_ble::native_groups::read_composition;
use amaran_ble::transport::MeshTransport;
use amaran_ble::{BleError, shared_config};
use amaran_mesh::storage::{SequenceStore, atomic_json};
use amaran_mesh::telink::{brightness_packet, power_packet};
use amaran_mesh::{LightModel, MeshConfig};
use common::*;
use serde_json::json;

fn transport_config() -> MeshConfig {
    MeshConfig {
        net_key: NET_KEY.into(),
        app_key: APP_KEY.into(),
        source: 32766,
        lights: vec![light("desk", "desk", 6, LightModel::Amaran200xS)],
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    link: MeshTransport,
    ble: Arc<FakeBle>,
    fixtures: Arc<Fixtures>,
    config: MeshConfig,
}

impl Rig {
    fn new(config: MeshConfig) -> Self {
        let dir = temp_dir();
        atomic_json(
            &dir.path().join("sequence.json"),
            &json!({ "networkId": NETWORK_ID, "source": config.source, "next": 128 }),
        )
        .unwrap();
        let sequences = SequenceStore::open(dir.path(), NETWORK_ID, config.source).unwrap();
        let ble = FakeBle::new();
        let link = MeshTransport::new(
            shared_config(config.clone()),
            Arc::new(Mutex::new(sequences)),
            ble.clone(),
            false,
        )
        .unwrap();
        let fixtures = Fixtures::new(&config);
        Self {
            _dir: dir,
            link,
            ble,
            fixtures,
            config,
        }
    }

    fn proxy(&self, id: &str) -> Arc<FakePeripheral> {
        let proxy = FakePeripheral::new(id, &self.config, self.fixtures.clone());
        self.ble.add(proxy.clone());
        proxy
    }
}

fn assert_err(result: amaran_ble::Result<()>, text: &str) -> BleError {
    let error = result.expect_err("expected failure");
    assert!(
        error.to_string().contains(text),
        "{error} does not contain {text}"
    );
    error
}

#[tokio::test(start_paused = true)]
async fn coalesces_scans_and_stays_offline_without_restart_storms() {
    let rig = Rig::new(transport_config());
    for _cycle in 0..3 {
        rig.ble.clear();
        let scans = rig.ble.scans.load(Ordering::SeqCst);
        let (first, second) = tokio::join!(rig.link.connect(), rig.link.connect());
        let error = assert_err(first, "No powered mesh proxy");
        assert!(error.is_unavailable());
        assert_err(second, "No powered mesh proxy");
        assert_eq!(
            rig.ble.scans.load(Ordering::SeqCst),
            scans + 1,
            "attempts are coalesced"
        );
        let status = rig.link.status();
        assert_eq!(status.state, ConnectionState::Offline);
        assert!(!status.reset_required);
        assert_err(rig.link.connect().await, "No powered mesh proxy");
        assert_eq!(
            rig.ble.scans.load(Ordering::SeqCst),
            scans + 1,
            "backoff blocks scans"
        );
        tokio::time::advance(Duration::from_secs(30 * 60)).await;
        let proxy = rig.proxy("proxy");
        rig.link.connect().await.unwrap();
        assert!(rig.link.ready());
        let status = rig.link.status();
        assert_eq!(status.state, ConnectionState::Connected);
        assert_eq!(status.next_retry_at, 0);
        assert!(!status.reset_required);
        rig.link.disconnect().await;
        assert!(!proxy.subscribed());
        assert!(!rig.link.ready());
    }
}

#[tokio::test(start_paused = true)]
async fn backoff_doubles_and_is_capped() {
    let rig = Rig::new(transport_config());
    let mut waits = Vec::new();
    for _ in 0..5 {
        let _ = rig.link.connect().await;
        let status = rig.link.status();
        waits.push((status.next_retry_at - amaran_ble::clock::now_ms() + 500) / 1000);
        tokio::time::advance(Duration::from_millis(
            (status.next_retry_at - amaran_ble::clock::now_ms()).max(0) as u64,
        ))
        .await;
    }
    assert_eq!(waits, [5, 10, 20, 30, 30]);
}

#[tokio::test(start_paused = true)]
async fn cancels_timed_out_connection_attempts_before_trying_another_proxy() {
    let rig = Rig::new(transport_config());
    let proxy = rig.proxy("proxy");
    *proxy.connect_behavior.lock().unwrap() = Behavior::Hang;
    assert_err(rig.link.connect().await, "BLE connect timed out");
    assert_eq!(proxy.cancels.load(Ordering::SeqCst), 1);
    assert_eq!(proxy.disconnects.load(Ordering::SeqCst), 0);
    assert!(!rig.link.status().reset_required);
}

#[tokio::test(start_paused = true)]
async fn requests_supervised_recovery_when_a_native_disconnect_never_completes() {
    let rig = Rig::new(transport_config());
    let proxy = rig.proxy("proxy");
    rig.link.connect().await.unwrap();
    *proxy.disconnect_behavior.lock().unwrap() = Behavior::Hang;
    rig.link.disconnect().await;
    let status = rig.link.status();
    assert_eq!(status.state, ConnectionState::Recovering);
    assert!(status.reset_required);
    assert_err(rig.link.connect().await, "BLE disconnect timed out");
}

#[tokio::test(start_paused = true)]
async fn escalates_repeated_advertised_proxy_native_timeouts_but_not_missing_advertisements() {
    let rig = Rig::new(transport_config());
    // Missing advertisements never escalate.
    for _ in 0..4 {
        let _ = rig.link.connect().await;
        let wait = rig.link.status().next_retry_at - amaran_ble::clock::now_ms();
        tokio::time::advance(Duration::from_millis(wait.max(0) as u64)).await;
    }
    assert!(!rig.link.status().reset_required);
    let proxy = rig.proxy("proxy");
    *proxy.connect_behavior.lock().unwrap() = Behavior::Hang;
    for _ in 0..3 {
        let wait = rig.link.status().next_retry_at - amaran_ble::clock::now_ms();
        tokio::time::advance(Duration::from_millis(wait.max(0) as u64)).await;
        assert_err(rig.link.connect().await, "BLE connect timed out");
    }
    let status = rig.link.status();
    assert!(status.reset_required);
    assert_eq!(status.state, ConnectionState::Recovering);
    let scans = rig.ble.scans.load(Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_err(rig.link.connect().await, "BLE connect timed out");
    assert_eq!(rig.ble.scans.load(Ordering::SeqCst), scans);
}

#[tokio::test(start_paused = true)]
async fn late_callbacks_and_queued_fragments_from_an_old_proxy_do_not_affect_a_new_connection() {
    let rig = Rig::new(transport_config());
    let old = rig.proxy("old-proxy");
    rig.link.connect().await.unwrap();
    *old.disconnect_behavior.lock().unwrap() = Behavior::Silent;
    let (open, gate) = tokio::sync::watch::channel(false);
    *old.write_gate.lock().unwrap() = Some(gate);
    let first = {
        let link = rig.link.clone();
        tokio::spawn(async move { link.send(6, &[0u8; 10]).await })
    };
    tokio::task::yield_now().await;
    let queued = {
        let link = rig.link.clone();
        tokio::spawn(async move { link.send(6, &[0u8; 10]).await })
    };
    tokio::time::sleep(Duration::from_millis(1)).await;
    rig.link.disconnect().await;
    rig.ble.clear();
    let fresh = rig.proxy("new-proxy");
    rig.link.connect().await.unwrap();
    assert!(first.await.unwrap().is_err());
    let queued = queued
        .await
        .unwrap()
        .expect_err("queued fragments are dropped");
    assert!(
        queued.to_string().contains("BLE proxy is disconnected"),
        "{queued}"
    );
    open.send_replace(true);
    old.drop_link();
    tokio::task::yield_now().await;
    assert!(rig.link.ready());
    // The new proxy only received proxy configuration PDUs.
    assert!(
        fresh
            .writes
            .lock()
            .unwrap()
            .iter()
            .all(|fragment| fragment[0] & 63 == 2)
    );
}

#[tokio::test(start_paused = true)]
async fn remote_disconnects_mark_the_link_not_ready() {
    let rig = Rig::new(transport_config());
    let proxy = rig.proxy("proxy");
    rig.link.connect().await.unwrap();
    proxy.drop_link();
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(!rig.link.ready());
    rig.link.connect().await.unwrap();
    assert!(rig.link.ready());
}

#[tokio::test(start_paused = true)]
async fn reconnects_without_a_beacon_using_the_iv_from_an_earlier_one() {
    let rig = Rig::new(transport_config());
    let proxy = rig.proxy("proxy");
    // The first connection has no earlier beacon to fall back on.
    proxy.skip_beacon.store(true, Ordering::SeqCst);
    assert_err(rig.link.connect().await, "beacon response timed out");
    proxy.skip_beacon.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(6)).await; // past the offline backoff
    rig.link.connect().await.unwrap();
    rig.link.disconnect().await;
    // A quick reconnect without a beacon keeps the authenticated IV index.
    proxy.skip_beacon.store(true, Ordering::SeqCst);
    rig.link.connect().await.unwrap();
    assert_eq!(rig.link.iv_index(), Some(0));
    assert!(rig.link.read_state(6).await.unwrap().sleep);
}

#[tokio::test(start_paused = true)]
async fn exchanges_authenticated_telink_traffic_with_the_fixture() {
    let rig = Rig::new(transport_config());
    rig.proxy("proxy");
    rig.link.connect().await.unwrap();
    let state = rig.link.read_state(6).await.unwrap();
    assert!(state.sleep);
    rig.link.send(6, &power_packet(true)).await.unwrap();
    rig.link
        .send(6, &brightness_packet(420.0).unwrap())
        .await
        .unwrap();
    let state = rig.link.read_state(6).await.unwrap();
    assert!(!state.sleep);
    assert_eq!(state.intensity, 420);
    let fan = rig.link.read_fan(6).await.unwrap();
    assert_eq!((fan.mode, fan.speed, fan.temperature), (1, 1000, 35));
    let info = rig.link.read_product_info(6).await.unwrap();
    assert_eq!((info.cct_min, info.cct_max), (2500, 7500));
}

#[tokio::test(start_paused = true)]
async fn reads_time_out_when_the_fixture_does_not_answer() {
    let rig = Rig::new(transport_config());
    rig.proxy("proxy");
    rig.link.connect().await.unwrap();
    let error = rig.link.read_state(99).await.expect_err("no fixture at 99");
    assert!(error.to_string().contains("response timed out"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn device_key_configuration_reassembles_segmented_replies_and_acknowledges_them() {
    let mut config = transport_config();
    config.lights[0].device_key = Some(DEVICE_KEY.into());
    let rig = Rig::new(config);
    let proxy = rig.proxy("proxy");
    let composition =
        "020011020102333369000A0000000A01000002000300001002100410061007100013011311020000";
    let bytes: Vec<u8> = (0..composition.len() / 2)
        .map(|i| u8::from_str_radix(&composition[i * 2..i * 2 + 2], 16).unwrap())
        .collect();
    *proxy.configuration.lock().unwrap() = Some(Box::new(move |_address, request| {
        assert_eq!(request, [0x80, 0x08, 0x00]);
        Ok(bytes.clone())
    }));
    assert!(rig.link.supports_configuration());
    let result = read_composition(&rig.link, 6).await.unwrap();
    assert_eq!(result.company, 0x0211);
    assert_eq!(result.models.len(), 11);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(proxy.acks.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn configuration_requires_a_device_key() {
    let rig = Rig::new(transport_config());
    rig.proxy("proxy");
    let error = read_composition(&rig.link, 6)
        .await
        .expect_err("no device key");
    assert!(
        error.to_string().contains("Device Key is unavailable"),
        "{error}"
    );
}

#[tokio::test(start_paused = true)]
async fn discovers_unprovisioned_devices_without_connecting() {
    let rig = Rig::new(transport_config());
    let mut data = vec![0xabu8; 16];
    data.extend([0x00, 0x20]);
    rig.ble
        .unprovisioned
        .lock()
        .unwrap()
        .push(amaran_ble::backend::Advertisement {
            id: "new-light".into(),
            rssi: Some(127),
            local_name: Some("Amaran".into()),
            service_data: vec![(amaran_ble::backend::MESH_PROVISIONING_SERVICE, data)],
        });
    let devices = rig.link.discover_unprovisioned().await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].uuid, "ab".repeat(16));
    assert_eq!(devices[0].oob_information, "0020");
    assert_eq!(devices[0].rssi, None, "127 means unknown RSSI");
    assert!(!rig.link.ready());
}

#[tokio::test(start_paused = true)]
async fn unprovisioned_discovery_initializes_an_uninitialized_adapter() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct LazyBle {
        ready: AtomicBool,
        inner: Arc<FakeBle>,
    }

    #[async_trait::async_trait]
    impl amaran_ble::backend::BleAdapter for LazyBle {
        async fn wait_powered_on(&self) -> amaran_ble::Result<()> {
            self.ready.store(true, Ordering::SeqCst);
            self.inner.wait_powered_on().await
        }
        async fn powered_on(&self) -> bool {
            self.ready.load(Ordering::SeqCst) && self.inner.powered_on().await
        }
        async fn start_scan(
            &self,
            service: u16,
        ) -> amaran_ble::Result<
            tokio::sync::mpsc::UnboundedReceiver<amaran_ble::backend::Advertisement>,
        > {
            self.inner.start_scan(service).await
        }
        async fn stop_scan(&self) -> amaran_ble::Result<()> {
            self.inner.stop_scan().await
        }
        async fn peripheral(
            &self,
            id: &str,
        ) -> amaran_ble::Result<Arc<dyn amaran_ble::backend::BlePeripheral>> {
            self.inner.peripheral(id).await
        }
    }

    let inner = FakeBle::new();
    let mut data = vec![0xcd; 16];
    data.extend([0x00, 0x00]);
    inner
        .unprovisioned
        .lock()
        .unwrap()
        .push(amaran_ble::backend::Advertisement {
            id: "lazy-light".into(),
            rssi: Some(-55),
            local_name: Some("Amaran".into()),
            service_data: vec![(amaran_ble::backend::MESH_PROVISIONING_SERVICE, data)],
        });
    let adapter = LazyBle {
        ready: AtomicBool::new(false),
        inner,
    };
    let devices = amaran_ble::provisioning::discover_unprovisioned(&adapter)
        .await
        .unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].uuid, "cd".repeat(16));
    assert!(adapter.ready.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn adapter_init_timeout_does_not_call_stop_scan_or_trigger_native_reset() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct HangingAdapter {
        stop_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl amaran_ble::backend::BleAdapter for HangingAdapter {
        async fn wait_powered_on(&self) -> amaran_ble::Result<()> {
            std::future::pending::<()>().await;
            Ok(())
        }
        async fn powered_on(&self) -> bool {
            false
        }
        async fn start_scan(
            &self,
            _service: u16,
        ) -> amaran_ble::Result<
            tokio::sync::mpsc::UnboundedReceiver<amaran_ble::backend::Advertisement>,
        > {
            unreachable!("start_scan must not run before adapter powers on")
        }
        async fn stop_scan(&self) -> amaran_ble::Result<()> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
            Ok(())
        }
        async fn peripheral(
            &self,
            _id: &str,
        ) -> amaran_ble::Result<Arc<dyn amaran_ble::backend::BlePeripheral>> {
            unreachable!()
        }
    }

    let dir = temp_dir();
    let cfg = config();
    atomic_json(
        &dir.path().join("sequence.json"),
        &json!({ "networkId": NETWORK_ID, "source": cfg.source, "next": 128 }),
    )
    .unwrap();
    let sequences = Arc::new(Mutex::new(
        SequenceStore::open(dir.path(), NETWORK_ID, cfg.source).unwrap(),
    ));
    let adapter = Arc::new(HangingAdapter {
        stop_calls: AtomicUsize::new(0),
    });
    let transport = MeshTransport::new(
        Arc::new(std::sync::RwLock::new(cfg)),
        sequences,
        adapter.clone(),
        false,
    )
    .unwrap();

    for _ in 0..4 {
        let err = transport.connect().await.unwrap_err();
        assert!(
            err.to_string().contains("Bluetooth adapter initialization"),
            "expected adapter init timeout, got: {err}"
        );
        assert_eq!(adapter.stop_calls.load(Ordering::SeqCst), 0);
        assert!(!transport.status().reset_required);
        tokio::time::advance(Duration::from_secs(35)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn fast_connect_early_settle_cached_iv_reconnect_and_monotonic_concurrent_sequences() {
    // 4-light config where only 1 proxy advertises -> settles at 300ms (not 5000ms!),
    // and cold connect finishes well under 500ms (no unconditional 500ms sleep!).
    let mut cfg = transport_config();
    for i in 1..4 {
        cfg.lights.push(light(
            &format!("light-{i}"),
            &format!("Light {i}"),
            10 + i as u16,
            LightModel::Amaran150c,
        ));
    }
    let rig = Rig::new(cfg.clone());
    let proxy = rig.proxy("proxy-1");
    let start_cold = tokio::time::Instant::now();
    rig.link.connect().await.unwrap();
    let cold_elapsed = start_cold.elapsed();
    assert!(
        cold_elapsed < Duration::from_millis(500),
        "partial-proxy cold connect should settle at ~300ms (got {cold_elapsed:?})"
    );
    assert!(rig.link.ready());

    // Concurrent read_state + read_fan to the SAME fixture must transmit strictly monotonic sequences!
    let (state_res, fan_res) = tokio::join!(rig.link.read_state(6), rig.link.read_fan(6));
    assert!(state_res.is_ok());
    assert!(fan_res.is_ok());
    let writes = proxy.writes.lock().unwrap().clone();
    let iv_index = rig.link.iv_index().expect("connected link has IV index");
    let mut assembler = amaran_mesh::proxy::ProxyAssembler::new();
    let mut seqs = Vec::new();
    for frag in &writes {
        if let Some(pdu) = assembler.push(frag).unwrap()
            && pdu.kind == 0
        {
            let msg = rig
                .link
                .crypto()
                .read_network(&pdu.data, iv_index, false)
                .unwrap();
            seqs.push(msg.sequence);
        }
    }
    assert!(seqs.len() >= 2, "expected at least 2 network PDUs");
    for pair in seqs.windows(2) {
        assert!(
            pair[1] > pair[0],
            "wire sequences must be strictly increasing, got {seqs:?}"
        );
    }

    // Ray 120c reconnect (no beacon, cached last_iv) finishes in ~1300ms (300ms settle + 1000ms beacon wait), not 13500ms!
    rig.link.disconnect().await;
    proxy.skip_beacon.store(true, Ordering::SeqCst);
    let start_reconnect = tokio::time::Instant::now();
    rig.link.connect().await.unwrap();
    let reconnect_elapsed = start_reconnect.elapsed();
    assert!(
        reconnect_elapsed < Duration::from_millis(1800),
        "cached-IV Ray 120c reconnect should complete in ~1.3s (got {reconnect_elapsed:?})"
    );
    assert_eq!(rig.link.iv_index(), Some(0));
}

#[tokio::test(start_paused = true)]
async fn wake_clears_offline_backoff_after_cooldown_and_respects_reset_required() {
    let rig = Rig::new(transport_config());
    // Hit 30s backoff via missing advertisements.
    for _ in 0..4 {
        let wait = amaran_ble::transport::retry_remaining(rig.link.status().next_retry_at);
        if wait > 0 {
            tokio::time::advance(Duration::from_millis(wait as u64)).await;
        }
        assert_err(rig.link.connect().await, "No powered mesh proxy");
    }
    assert!(amaran_ble::transport::retry_remaining(rig.link.status().next_retry_at) >= 29_000);

    // Rapid wake within 2000ms cooldown does NOT clear backoff or spam scans.
    let scans_before = rig.ble.scans.load(Ordering::SeqCst);
    tokio::time::advance(Duration::from_millis(500)).await;
    rig.link.wake();
    assert!(amaran_ble::transport::retry_remaining(rig.link.status().next_retry_at) > 0);
    assert_err(rig.link.connect().await, "No powered mesh proxy");
    assert_eq!(rig.ble.scans.load(Ordering::SeqCst), scans_before);

    // After >= 2000ms cooldown, wake() clears next_retry_at and reconnects immediately when proxy returns.
    tokio::time::advance(Duration::from_millis(1600)).await;
    let proxy = rig.proxy("proxy");
    rig.link.wake();
    assert_eq!(rig.link.status().next_retry_at, 0);
    rig.link.connect().await.unwrap();
    assert!(rig.link.ready());

    // wake() never clears backoff when reset_required is set.
    *proxy.disconnect_behavior.lock().unwrap() = Behavior::Hang;
    rig.link.disconnect().await;
    assert!(rig.link.status().reset_required);
    tokio::time::advance(Duration::from_secs(10)).await;
    rig.link.wake();
    assert_err(rig.link.connect().await, "BLE disconnect timed out");
}
