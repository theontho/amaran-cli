//! [`BleAdapter`] over btleplug: BlueZ (D-Bus) on Linux, CoreBluetooth on
//! macOS, WinRT on Windows.
//!
//! Only live advertisement events count during a scan. BlueZ replays its
//! device cache as `DeviceDiscovered` events when a scan starts; treating
//! those as reachable proxies would turn an outage into repeated connect
//! timeouts and a false native-reset escalation, so only
//! `ServiceDataAdvertisement` and `RssiUpdate` events are used. Peripheral
//! handles are kept only for proxies seen in the latest scan.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use btleplug::api::Central as _;
use btleplug::api::bleuuid::{BleUuid, uuid_from_u16};
use btleplug::api::{
    CentralEvent, CentralState, CharPropFlags, Characteristic, Manager as _, Peripheral as _,
    ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral, PeripheralId};
use futures::FutureExt;
use futures::StreamExt;
use futures::future::{BoxFuture, Shared};
use tokio::sync::{OnceCell, mpsc, watch};

use crate::backend::{
    Advertisement, BleAdapter, BlePeripheral, MESH_PROVISIONING_DATA_IN,
    MESH_PROVISIONING_DATA_OUT, MESH_PROVISIONING_SERVICE, MESH_PROXY_DATA_IN, MESH_PROXY_DATA_OUT,
    MESH_PROXY_SERVICE, PeripheralState, ProxyCharacteristics,
};
use crate::error::{BleError, Result};

/// Most proxies remembered from one scan (a mesh rarely has more than a few).
const SCAN_PEERS: usize = 64;
/// Bound on foreign device IDs cached per scan to avoid unbounded growth in dense RF environments.
const MAX_REJECTED: usize = 4096;

/// Outcome of routing a live `CentralEvent::RssiUpdate` through [`ScanEventFilter`].
#[derive(Debug, PartialEq, Eq)]
enum RssiAction {
    /// Device was already checked and does not advertise the target service UUID.
    Skip,
    /// Device is an already-matched proxy; emit its cached advertisement with updated RSSI.
    EmitCached(Advertisement),
    /// Device has not been inspected in this scan yet; query `peripheral()` and `properties()`.
    QueryProperties,
}

/// Outcome of routing a `CentralEvent::ServiceDataAdvertisement` carrying the target UUID.
#[derive(Debug, PartialEq, Eq)]
enum ServiceDataAction {
    /// Device is already in `matched`; emit its cached advertisement with refreshed service data.
    EmitCached(Advertisement),
    /// Device is new (or was previously rejected); fetch its peripheral handle and properties.
    QueryProperties,
}

/// Per-scan event cache and foreign-device rejection filter.
///
/// Prevents BlueZ D-Bus `GetAll` storms and CoreBluetooth property clones on
/// repeated `RssiUpdate` ticks from foreign BLE devices and already-known proxies.
struct ScanEventFilter<Id> {
    rejected: HashSet<Id>,
    rejected_order: VecDeque<Id>,
    matched: HashMap<Id, Advertisement>,
    max_peers: usize,
}

impl<Id: Eq + Hash + Clone> ScanEventFilter<Id> {
    fn new(max_peers: usize) -> Self {
        Self {
            rejected: HashSet::new(),
            rejected_order: VecDeque::new(),
            matched: HashMap::new(),
            max_peers,
        }
    }

    fn remove_rejected(&mut self, id: &Id) {
        if self.rejected.remove(id)
            && let Some(pos) = self.rejected_order.iter().position(|x| x == id)
        {
            self.rejected_order.remove(pos);
        }
    }

    fn on_rssi_update(&mut self, id: &Id, rssi: i16) -> RssiAction {
        if self.rejected.contains(id) {
            return RssiAction::Skip;
        }
        if let Some(cached) = self.matched.get_mut(id) {
            cached.rssi = Some(rssi);
            return RssiAction::EmitCached(cached.clone());
        }
        RssiAction::QueryProperties
    }

    fn on_service_data(&mut self, id: &Id, updates: &[(u16, Vec<u8>)]) -> ServiceDataAction {
        // A matching service-data advertisement always overrides any prior rejection.
        self.remove_rejected(id);
        if let Some(cached) = self.matched.get_mut(id) {
            for (short, data) in updates {
                if let Some((_, existing)) =
                    cached.service_data.iter_mut().find(|(u, _)| u == short)
                {
                    existing.clone_from(data);
                } else {
                    cached.service_data.push((*short, data.clone()));
                }
            }
            return ServiceDataAction::EmitCached(cached.clone());
        }
        ServiceDataAction::QueryProperties
    }

    fn record_rejected(&mut self, id: Id) {
        if self.rejected.contains(&id) {
            return;
        }
        if self.rejected.len() >= MAX_REJECTED
            && let Some(oldest) = self.rejected_order.pop_front()
        {
            self.rejected.remove(&oldest);
        }
        self.rejected_order.push_back(id.clone());
        self.rejected.insert(id);
    }

    fn record_matched(&mut self, id: Id, adv: Advertisement) -> bool {
        if self.matched.len() < self.max_peers || self.matched.contains_key(&id) {
            self.remove_rejected(&id);
            self.matched.insert(id, adv);
            true
        } else {
            false
        }
    }
}

fn ble(error: btleplug::Error) -> BleError {
    if matches!(error, btleplug::Error::PermissionDenied) && cfg!(target_os = "macos") {
        return BleError::msg(
            "Bluetooth permission denied (grant Bluetooth access in macOS System Settings > Privacy & Security > Bluetooth)",
        );
    }
    BleError::msg(error.to_string())
}

#[derive(Default)]
struct ScanState {
    generation: u64,
    peers: HashMap<String, Peripheral>,
    task: Option<tokio::task::AbortHandle>,
}

impl ScanState {
    fn abort_task(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    fn bump_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }
}

type AdapterInit = Shared<BoxFuture<'static, Result<Adapter>>>;

/// The production Bluetooth stack.
#[derive(Default)]
pub struct BtleplugAdapter {
    adapter: OnceCell<Adapter>,
    init: Arc<Mutex<Option<AdapterInit>>>,
    scan: Arc<Mutex<ScanState>>,
}

impl Drop for BtleplugAdapter {
    fn drop(&mut self) {
        if let Ok(mut scan) = self.scan.lock() {
            scan.abort_task();
        }
    }
}

impl BtleplugAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    async fn adapter(&self) -> Result<&Adapter> {
        if let Some(adapter) = self.adapter.get() {
            return Ok(adapter);
        }
        // Run adapter creation on a detached task so a caller timeout (e.g.
        // while macOS waits on the Bluetooth permission dialog) does not drop
        // CoreBluetooth mid-init or spawn duplicate adapter threads on retry.
        let pending = {
            let mut slot = self.init.lock().unwrap();
            if let Some(adapter) = self.adapter.get() {
                return Ok(adapter);
            }
            if let Some(pending) = slot.as_ref() {
                pending.clone()
            } else {
                let slot_ref = self.init.clone();
                let handle = tokio::spawn(async move {
                    let result = async {
                        let manager = Manager::new().await.map_err(ble)?;
                        manager
                            .adapters()
                            .await
                            .map_err(ble)?
                            .into_iter()
                            .next()
                            .ok_or_else(|| {
                                BleError::msg("Bluetooth is unsupported: no adapter found")
                            })
                    }
                    .await;
                    if result.is_err() {
                        *slot_ref.lock().unwrap() = None;
                    }
                    result
                });
                let pending = async move {
                    handle
                        .await
                        .unwrap_or_else(|error| Err(BleError::msg(error.to_string())))
                }
                .boxed()
                .shared();
                *slot = Some(pending.clone());
                pending
            }
        };
        let adapter = pending.await?;
        {
            let mut slot = self.init.lock().unwrap();
            let _ = self.adapter.set(adapter);
            *slot = None;
        }
        Ok(self.adapter.get().unwrap())
    }
}

fn advertisement(id: String, properties: &btleplug::api::PeripheralProperties) -> Advertisement {
    Advertisement {
        id,
        rssi: properties.rssi,
        local_name: properties.local_name.clone(),
        service_data: properties
            .service_data
            .iter()
            .filter_map(|(uuid, data)| uuid.to_ble_u16().map(|short| (short, data.clone())))
            .collect(),
    }
}

#[async_trait]
impl BleAdapter for BtleplugAdapter {
    async fn wait_powered_on(&self) -> Result<()> {
        let adapter = self.adapter().await?;
        let mut events = adapter.events().await.map_err(ble)?;
        match adapter.adapter_state().await.map_err(ble)? {
            CentralState::PoweredOn => return Ok(()),
            CentralState::PoweredOff => return Err(BleError::msg("Bluetooth is poweredOff")),
            CentralState::Unknown => {}
        }
        while let Some(event) = events.next().await {
            match event {
                CentralEvent::StateUpdate(CentralState::PoweredOn) => return Ok(()),
                CentralEvent::StateUpdate(CentralState::PoweredOff) => {
                    return Err(BleError::msg("Bluetooth is poweredOff"));
                }
                _ => {}
            }
        }
        Err(BleError::msg("Bluetooth adapter events ended"))
    }

    async fn powered_on(&self) -> bool {
        // Do not initialize the adapter here: callers run `wait_powered_on`
        // under a deadline, whereas `powered_on` is an un-bounded fast check.
        match self.adapter.get() {
            Some(adapter) => matches!(adapter.adapter_state().await, Ok(CentralState::PoweredOn)),
            None => false,
        }
    }

    async fn start_scan(&self, service: u16) -> Result<mpsc::UnboundedReceiver<Advertisement>> {
        let adapter = self.adapter().await?.clone();
        let generation = {
            let mut scan = self.scan.lock().unwrap();
            scan.abort_task();
            scan.peers.clear();
            scan.bump_generation()
        };
        let mut events = adapter.events().await.map_err(ble)?;
        let uuid = uuid_from_u16(service);
        adapter
            .start_scan(ScanFilter {
                services: vec![uuid],
            })
            .await
            .map_err(ble)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let scan = self.scan.clone();
        let handle = tokio::spawn(async move {
            let mut filter = ScanEventFilter::<PeripheralId>::new(SCAN_PEERS);
            while let Some(event) = events.next().await {
                if scan.lock().unwrap().generation != generation || tx.is_closed() {
                    break;
                }
                let (id, rssi_override): (PeripheralId, Option<i16>) = match &event {
                    CentralEvent::ServiceDataAdvertisement { id, service_data }
                        if service_data.contains_key(&uuid) =>
                    {
                        let updates: Vec<(u16, Vec<u8>)> = service_data
                            .iter()
                            .filter_map(|(u, data)| {
                                u.to_ble_u16().map(|short| (short, data.clone()))
                            })
                            .collect();
                        match filter.on_service_data(id, &updates) {
                            ServiceDataAction::EmitCached(adv) => {
                                if tx.send(adv).is_err() {
                                    break;
                                }
                                continue;
                            }
                            ServiceDataAction::QueryProperties => (id.clone(), None),
                        }
                    }
                    CentralEvent::RssiUpdate { id, rssi } => match filter.on_rssi_update(id, *rssi)
                    {
                        RssiAction::Skip => continue,
                        RssiAction::EmitCached(adv) => {
                            if tx.send(adv).is_err() {
                                break;
                            }
                            continue;
                        }
                        RssiAction::QueryProperties => (id.clone(), Some(*rssi)),
                    },
                    _ => continue,
                };
                let Ok(peripheral) = adapter.peripheral(&id).await else {
                    continue;
                };
                let Ok(Some(properties)) = peripheral.properties().await else {
                    continue;
                };
                if !properties.service_data.contains_key(&uuid) {
                    filter.record_rejected(id);
                    continue;
                }
                let key = id.to_string();
                let mut adv = advertisement(key.clone(), &properties);
                if let Some(rssi) = rssi_override {
                    adv.rssi = Some(rssi);
                }
                {
                    let mut scan = scan.lock().unwrap();
                    if scan.generation != generation {
                        break;
                    }
                    if scan.peers.len() < SCAN_PEERS || scan.peers.contains_key(&key) {
                        scan.peers.insert(key, peripheral);
                    } else {
                        continue;
                    }
                }
                if !filter.record_matched(id, adv.clone()) {
                    continue;
                }
                if tx.send(adv).is_err() {
                    break;
                }
            }
        });
        let abort_handle = handle.abort_handle();
        {
            let mut scan = self.scan.lock().unwrap();
            if scan.generation == generation {
                scan.task = Some(abort_handle);
            } else {
                abort_handle.abort();
            }
        }
        Ok(rx)
    }

    async fn stop_scan(&self) -> Result<()> {
        {
            let mut scan = self.scan.lock().unwrap();
            scan.bump_generation();
            scan.abort_task();
        }
        match self.adapter.get() {
            Some(adapter) => adapter.stop_scan().await.map_err(ble),
            None => Ok(()),
        }
    }

    async fn clear_scan_cache(&self) {
        // BlueZ keeps its own bounded cache (clear_peripherals is a no-op);
        // CoreBluetooth clears and disconnects, so the transport only calls
        // this while no connection exists.
        if let Some(adapter) = self.adapter.get() {
            let _ = adapter.clear_peripherals().await;
        }
    }

    async fn peripheral(&self, id: &str) -> Result<Arc<dyn BlePeripheral>> {
        let peripheral = self
            .scan
            .lock()
            .unwrap()
            .peers
            .get(id)
            .cloned()
            .ok_or_else(|| {
                BleError::msg(format!("Bluetooth peripheral {id} is no longer known"))
            })?;
        let adapter = self.adapter().await?.clone();
        Ok(Arc::new(BtlePeripheral::new(adapter, peripheral)))
    }
}

struct Characteristics {
    data_in: Characteristic,
    data_out: Characteristic,
}

pub struct BtlePeripheral {
    adapter: Adapter,
    peripheral: Peripheral,
    state: Arc<Mutex<PeripheralState>>,
    closed: watch::Sender<bool>,
    characteristics: Mutex<Option<Characteristics>>,
}

impl BtlePeripheral {
    fn new(adapter: Adapter, peripheral: Peripheral) -> Self {
        Self {
            adapter,
            peripheral,
            state: Arc::new(Mutex::new(PeripheralState::Disconnected)),
            closed: watch::channel(true).0,
            characteristics: Mutex::new(None),
        }
    }

    fn set_state(&self, state: PeripheralState) {
        *self.state.lock().unwrap() = state;
    }

    async fn discover(
        &self,
        service: u16,
        input: u16,
        output: u16,
        label: &str,
    ) -> Result<ProxyCharacteristics> {
        self.peripheral.discover_services().await.map_err(ble)?;
        let service = uuid_from_u16(service);
        let find = |uuid: u16| {
            self.peripheral
                .characteristics()
                .into_iter()
                .find(|c| c.service_uuid == service && c.uuid == uuid_from_u16(uuid))
        };
        let (Some(data_in), Some(data_out)) = (find(input), find(output)) else {
            return Err(BleError::msg(format!(
                "{label} service or characteristics were not found"
            )));
        };
        let result = ProxyCharacteristics {
            supports_write_with_response: data_in.properties.contains(CharPropFlags::WRITE)
                && !data_in
                    .properties
                    .contains(CharPropFlags::WRITE_WITHOUT_RESPONSE),
        };
        *self.characteristics.lock().unwrap() = Some(Characteristics { data_in, data_out });
        Ok(result)
    }
}

#[async_trait]
impl BlePeripheral for BtlePeripheral {
    fn id(&self) -> String {
        self.peripheral.id().to_string()
    }

    fn state(&self) -> PeripheralState {
        *self.state.lock().unwrap()
    }

    async fn connect(&self) -> Result<()> {
        self.set_state(PeripheralState::Connecting);
        self.closed.send_replace(false);
        let mut events = self.adapter.events().await.map_err(ble)?;
        let id = self.peripheral.id();
        let (state, closed) = (self.state.clone(), self.closed.clone());
        let mut watching = closed.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = events.next() => match event {
                        Some(CentralEvent::DeviceDisconnected(gone)) if gone == id => break,
                        Some(_) => {}
                        None => break,
                    },
                    _ = watching.wait_for(|closed| *closed) => return,
                }
            }
            *state.lock().unwrap() = PeripheralState::Disconnected;
            closed.send_replace(true);
        });
        match self.peripheral.connect().await {
            Ok(()) if self.state() == PeripheralState::Connecting => {
                self.set_state(PeripheralState::Connected);
                Ok(())
            }
            Ok(()) => Err(BleError::msg("BLE connect was cancelled")),
            Err(error) => {
                self.set_state(PeripheralState::Disconnected);
                self.closed.send_replace(true);
                Err(ble(error))
            }
        }
    }

    fn cancel_connect(&self) {
        // btleplug has no cancel; disconnecting aborts a pending BlueZ
        // Connect() and CoreBluetooth cancelPeripheralConnection.
        self.set_state(PeripheralState::Disconnecting);
        let (peripheral, state, closed) = (
            self.peripheral.clone(),
            self.state.clone(),
            self.closed.clone(),
        );
        tokio::spawn(async move {
            let _ = peripheral.disconnect().await;
            *state.lock().unwrap() = PeripheralState::Disconnected;
            closed.send_replace(true);
        });
    }

    async fn discover_proxy(&self) -> Result<ProxyCharacteristics> {
        self.discover(
            MESH_PROXY_SERVICE,
            MESH_PROXY_DATA_IN,
            MESH_PROXY_DATA_OUT,
            "Mesh Proxy",
        )
        .await
    }

    async fn discover_provisioning(&self) -> Result<ProxyCharacteristics> {
        self.discover(
            MESH_PROVISIONING_SERVICE,
            MESH_PROVISIONING_DATA_IN,
            MESH_PROVISIONING_DATA_OUT,
            "Mesh Provisioning",
        )
        .await
    }

    async fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<Vec<u8>>> {
        let data_out = self
            .characteristics
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.data_out.clone())
            .ok_or_else(|| BleError::msg("Mesh Proxy characteristics are not discovered"))?;
        let mut notifications = self.peripheral.notifications().await.map_err(ble)?;
        self.peripheral.subscribe(&data_out).await.map_err(ble)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let mut closed = self.closed.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    notification = notifications.next() => match notification {
                        Some(n) if n.uuid == data_out.uuid => {
                            if tx.send(n.value).is_err() {
                                break;
                            }
                        }
                        Some(_) => {}
                        None => break,
                    },
                    _ = closed.wait_for(|closed| *closed) => break,
                }
            }
        });
        Ok(rx)
    }

    async fn write(&self, data: &[u8], without_response: bool) -> Result<()> {
        let data_in = self
            .characteristics
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.data_in.clone())
            .ok_or_else(|| BleError::msg("Mesh Proxy characteristics are not discovered"))?;
        let kind = if without_response {
            WriteType::WithoutResponse
        } else {
            WriteType::WithResponse
        };
        self.peripheral
            .write(&data_in, data, kind)
            .await
            .map_err(ble)
    }

    async fn disconnect(&self) -> Result<()> {
        self.set_state(PeripheralState::Disconnecting);
        let result = self.peripheral.disconnect().await.map_err(ble);
        self.set_state(PeripheralState::Disconnected);
        self.closed.send_replace(true);
        result
    }

    async fn disconnected(&self) {
        let mut closed = self.closed.subscribe();
        let _ = closed.wait_for(|closed| *closed).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_event_filter_eliminates_noisy_rf_rssi_lookup_storm_and_updates_cached_proxies() {
        let mut filter = ScanEventFilter::<u32>::new(SCAN_PEERS);
        let mut property_lookups = 0usize;
        let mut baseline_lookups = 0usize;

        // 500 foreign devices × 20 RSSI updates = 10,000 events (20,000 D-Bus calls baseline -> 1,000).
        for tick in 0..20i16 {
            for dev in 0..500u32 {
                baseline_lookups += 2; // peripheral() + properties()
                match filter.on_rssi_update(&dev, -80 - (tick % 10)) {
                    RssiAction::Skip => {}
                    RssiAction::QueryProperties => {
                        property_lookups += 2;
                        filter.record_rejected(dev);
                    }
                    RssiAction::EmitCached(_) => panic!("foreign device should never be cached"),
                }
            }
        }
        assert_eq!(baseline_lookups, 20_000);
        assert_eq!(property_lookups, 1_000);
        assert_eq!(baseline_lookups / property_lookups, 20);

        // A previously rejected device advertising the target service UUID overrides `rejected`.
        let late_proxy = 42u32;
        assert_eq!(filter.on_rssi_update(&late_proxy, -65), RssiAction::Skip);
        assert_eq!(
            filter.on_service_data(&late_proxy, &[(MESH_PROXY_SERVICE, vec![0x00, 0x01])]),
            ServiceDataAction::QueryProperties
        );
        let adv = Advertisement {
            id: "proxy-42".into(),
            rssi: Some(-65),
            local_name: Some("amaran".into()),
            service_data: vec![(MESH_PROXY_SERVICE, vec![0x00, 0x01])],
        };
        assert!(filter.record_matched(late_proxy, adv));

        // Subsequent RssiUpdates on the matched proxy update cached RSSI with 0 property queries.
        for tick in 0..20i16 {
            let expected_rssi = -60 + tick;
            match filter.on_rssi_update(&late_proxy, expected_rssi) {
                RssiAction::EmitCached(emitted) => {
                    assert_eq!(emitted.id, "proxy-42");
                    assert_eq!(emitted.rssi, Some(expected_rssi));
                }
                other => panic!("expected EmitCached for known proxy, got {other:?}"),
            }
        }

        // Subsequent ServiceDataAdvertisement refreshes service_data with 0 property queries.
        match filter.on_service_data(&late_proxy, &[(MESH_PROXY_SERVICE, vec![0x01, 0xaa, 0xbb])]) {
            ServiceDataAction::EmitCached(emitted) => {
                assert_eq!(
                    emitted.service(MESH_PROXY_SERVICE),
                    Some([0x01u8, 0xaa, 0xbb].as_slice())
                );
            }
            other => panic!("expected EmitCached on service data refresh, got {other:?}"),
        }
    }

    #[test]
    fn scan_event_filter_evicts_oldest_rejected_fifo_above_max_rejected() {
        let mut filter = ScanEventFilter::<u32>::new(SCAN_PEERS);
        let total = (MAX_REJECTED as u32) + 500;

        for dev in 0..total {
            assert_eq!(
                filter.on_rssi_update(&dev, -85),
                RssiAction::QueryProperties
            );
            filter.record_rejected(dev);
        }

        assert_eq!(filter.rejected.len(), MAX_REJECTED);
        assert_eq!(filter.rejected_order.len(), MAX_REJECTED);

        // Rotating random BLE IDs beyond MAX_REJECTED remain filtered (no degradation to QueryProperties).
        for dev in (MAX_REJECTED as u32)..total {
            assert_eq!(
                filter.on_rssi_update(&dev, -82),
                RssiAction::Skip,
                "foreign ID {dev} above MAX_REJECTED should still be filtered"
            );
        }
        // Recent pre-wrap foreign IDs are still retained in the bounded FIFO window.
        assert_eq!(
            filter.on_rssi_update(&(total - 1000), -80),
            RssiAction::Skip
        );
        // Oldest IDs were evicted to keep memory strictly O(1).
        assert_eq!(filter.on_rssi_update(&0, -80), RssiAction::QueryProperties);
    }

    #[tokio::test]
    async fn scan_state_aborts_spawned_scan_task_cleanly_on_stop_or_restart() {
        let mut state = ScanState::default();
        assert_eq!(state.bump_generation(), 1);
        assert_eq!(state.bump_generation(), 2);
        let handle = tokio::spawn(std::future::pending::<()>());
        state.task = Some(handle.abort_handle());
        assert!(!handle.is_finished());

        state.abort_task();
        let err = handle.await.unwrap_err();
        assert!(err.is_cancelled());
        assert!(state.task.is_none());
    }
}
