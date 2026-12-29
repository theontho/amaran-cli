//! Authenticated mesh proxy transport (port of `transport.ts`).
//!
//! Scans for a powered proxy of the configured network, connects, filters the
//! proxy to this controller's addresses, and exchanges encrypted Telink and
//! Device-Key configuration messages. Recovery behavior matches the
//! TypeScript daemon:
//!
//! - one shared connection attempt at a time (`connect` coalesces callers);
//! - offline backoff of 5 s doubling to 30 s, exposed as `nextRetryAt`;
//! - three native timeouts from an *advertised* proxy (connect, discovery,
//!   scan start/stop) or a disconnect that never completes set
//!   `resetRequired`, after which the daemon exits for its supervisor; missing
//!   advertisements alone never escalate;
//! - writes queued for an old connection are rejected, and late callbacks from
//!   an old proxy are ignored.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use indexmap::IndexMap;
use tokio::sync::{broadcast, watch};

use amaran_mesh::crypto::NetworkMessage;
use amaran_mesh::product::{ProductInfo, decode_product_info};
use amaran_mesh::proxy::{DEFAULT_FRAGMENT_SIZE, ProxyAssembler, proxy_fragments};
use amaran_mesh::telink::{
    decode_fan, decode_state, read_fan_packet, read_product_packet, read_state_packet,
};
use amaran_mesh::{FanState, FixtureState, MeshConfig, MeshCrypto, SequenceStore};

use crate::SharedConfig;
use crate::availability::{ConnectionState, ConnectionStatus};
use crate::backend::{BleAdapter, BlePeripheral, MESH_PROXY_SERVICE, PeripheralState};
use crate::clock::{Signal, deadline, monotonic_ms, now_ms, sleep};
use crate::error::{BleError, Result};
use crate::link::{Accept, MeshLink, UnprovisionedDevice};

pub(crate) const ADAPTER_LABEL: &str = "Bluetooth adapter initialization (check macOS Privacy & Security > Bluetooth permission for amaran-cli)";
/// Deadline labels that count as native stack failures of an advertised proxy.
const NATIVE_LABELS: [&str; 4] = [
    "BLE connect",
    "BLE service discovery",
    "Bluetooth scan start",
    "Bluetooth scan stop",
];
const SCAN_MS: u64 = 5000;
/// Minimum interval between explicit user wakeups of offline backoff.
const WAKE_COOLDOWN_MS: i64 = 2000;
const SCAN_SETTLE_MS: u64 = 300;
const BEACON_COLD_MS: u64 = 8000;
const BEACON_CACHED_IV_MS: u64 = 1000;
const FILTER_FIRST_MS: u64 = 2000;
const FILTER_RETRY_MS: u64 = 4000;
const FILTER_RETRY_DELAY_MS: u64 = 300;
const SEGMENT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PENDING_SEGMENTS: usize = 128;

type SegmentKey = (u16, u32, u16, bool);

#[derive(Debug, Clone)]
struct AccessMessage {
    source: u16,
    data: Vec<u8>,
    device_key: bool,
}

#[derive(Debug, Clone)]
enum Event {
    Beacon,
    Filter(Vec<u8>),
    Access(AccessMessage),
    Lost,
}

struct Segments {
    chunks: HashMap<u8, Vec<u8>>,
    count: u8,
    sequence: u32,
    mic: bool,
    started: Instant,
}

type SharedResult = Shared<BoxFuture<'static, Result<()>>>;

struct State {
    peripheral: Option<(u64, Arc<dyn BlePeripheral>)>,
    /// Identity of the current Data In characteristic (the connection generation).
    input: Option<u64>,
    without_response: bool,
    iv: Option<u32>,
    /// The IV index from the most recent authenticated beacon on any connection.
    last_iv: Option<u32>,
    assembler: ProxyAssembler,
    segments: IndexMap<SegmentKey, Segments>,
    received: HashMap<u16, (u32, u32)>,
    initialized: bool,
    closing: bool,
    failures: u32,
    native_failures: u32,
    candidate_offset: usize,
    next_retry_at: i64,
    last_scan_at: Option<i64>,
    last_error: Option<String>,
    last_logged_offline: Option<String>,
    reset_required: bool,
    abort: Option<Signal>,
    pending_connect: Option<SharedResult>,
    notify_task: Option<tokio::task::AbortHandle>,
}

struct Inner {
    config: SharedConfig,
    crypto: MeshCrypto,
    adapter: Arc<dyn BleAdapter>,
    sequences: Arc<Mutex<SequenceStore>>,
    debug: bool,
    state: Mutex<State>,
    events: broadcast::Sender<Event>,
    ready_tx: watch::Sender<bool>,
    write_lock: tokio::sync::Mutex<()>,
    connecting: Mutex<Option<SharedResult>>,
    generation: std::sync::atomic::AtomicU64,
}

/// The production [`MeshLink`]: a mesh proxy connection over a [`BleAdapter`].
#[derive(Clone)]
pub struct MeshTransport {
    inner: Arc<Inner>,
}

fn shared<F>(future: F) -> SharedResult
where
    F: std::future::Future<Output = Result<()>> + Send + 'static,
{
    let handle = tokio::spawn(future);
    async move {
        handle
            .await
            .unwrap_or_else(|error| Err(BleError::msg(error.to_string())))
    }
    .boxed()
    .shared()
}

impl MeshTransport {
    pub fn new(
        config: SharedConfig,
        sequences: Arc<Mutex<SequenceStore>>,
        adapter: Arc<dyn BleAdapter>,
        debug: bool,
    ) -> Result<Self> {
        let crypto = {
            let config = config.read().unwrap();
            MeshCrypto::new(&config.net_key, &config.app_key)?
        };
        let (events, _) = broadcast::channel(256);
        let (ready_tx, _) = watch::channel(false);
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                crypto,
                adapter,
                sequences,
                debug,
                events,
                ready_tx,
                state: Mutex::new(State {
                    peripheral: None,
                    input: None,
                    without_response: true,
                    iv: None,
                    last_iv: None,
                    assembler: ProxyAssembler::new(),
                    segments: IndexMap::new(),
                    received: HashMap::new(),
                    initialized: false,
                    closing: false,
                    failures: 0,
                    native_failures: 0,
                    candidate_offset: 0,
                    next_retry_at: 0,
                    last_scan_at: None,
                    last_error: None,
                    last_logged_offline: None,
                    reset_required: false,
                    abort: None,
                    pending_connect: None,
                    notify_task: None,
                }),
                write_lock: tokio::sync::Mutex::new(()),
                connecting: Mutex::new(None),
                generation: std::sync::atomic::AtomicU64::new(0),
            }),
        })
    }

    pub fn crypto(&self) -> &MeshCrypto {
        &self.inner.crypto
    }

    /// The IV index from the last authenticated secure network beacon.
    pub fn iv_index(&self) -> Option<u32> {
        self.inner.state.lock().unwrap().iv
    }

    pub fn status(&self) -> ConnectionStatus {
        let ready = self.inner.ready();
        let connecting = self.inner.connecting.lock().unwrap().is_some();
        let st = self.inner.state.lock().unwrap();
        ConnectionStatus {
            state: if st.reset_required {
                ConnectionState::Recovering
            } else if ready {
                ConnectionState::Connected
            } else if connecting {
                ConnectionState::Connecting
            } else {
                ConnectionState::Offline
            },
            next_retry_at: st.next_retry_at,
            last_error: st.last_error.clone(),
            reset_required: st.reset_required,
        }
    }
}

impl Inner {
    fn ready(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.initialized
            && st
                .peripheral
                .as_ref()
                .is_some_and(|(_, p)| p.state() == PeripheralState::Connected)
    }

    fn take_sequence(&self) -> Result<u32> {
        Ok(self.sequences.lock().unwrap().take()?)
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    async fn wait<T>(
        &self,
        mut events: broadcast::Receiver<Event>,
        until: tokio::time::Instant,
        name: &str,
        mut accept: impl FnMut(&Event) -> Result<Option<T>>,
    ) -> Result<T> {
        loop {
            tokio::select! {
                received = events.recv() => match received {
                    Ok(Event::Lost) | Err(broadcast::error::RecvError::Closed) => {
                        return Err(BleError::msg("BLE connection lost"));
                    }
                    Ok(event) => {
                        if let Some(value) = accept(&event)? {
                            return Ok(value);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                },
                () = tokio::time::sleep_until(until) => {
                    return Err(BleError::msg(format!("BLE {name} response timed out")));
                }
            }
        }
    }

    async fn connect(self: &Arc<Self>) -> Result<()> {
        if self.ready() {
            return Ok(());
        }
        let attempt = {
            let mut connecting = self.connecting.lock().unwrap();
            if let Some(attempt) = connecting.as_ref() {
                attempt.clone()
            } else {
                let abort = {
                    let mut st = self.state.lock().unwrap();
                    let remaining = retry_remaining(st.next_retry_at);
                    if st.reset_required || remaining > 0 {
                        return Err(BleError::unavailable(
                            st.last_error
                                .clone()
                                .unwrap_or_else(|| "Bluetooth is offline".into()),
                            remaining as u64,
                        ));
                    }
                    let abort = Signal::new();
                    st.abort = Some(abort.clone());
                    abort
                };
                let inner = self.clone();
                let attempt = shared(async move {
                    let result = inner.connect_once(&abort).await;
                    let result = inner.finish_connect(result);
                    *inner.connecting.lock().unwrap() = None;
                    result
                });
                *connecting = Some(attempt.clone());
                attempt
            }
        };
        attempt.await
    }

    fn finish_connect(&self, result: Result<()>) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        st.last_scan_at = Some(monotonic_ms());
        match result {
            Ok(()) => {
                st.failures = 0;
                st.native_failures = 0;
                st.next_retry_at = 0;
                st.last_error = None;
                st.last_logged_offline = None;
                Ok(())
            }
            Err(error) => {
                if let BleError::Deadline { label } = &error
                    && NATIVE_LABELS.contains(&label.as_str())
                {
                    st.native_failures += 1;
                    if st.native_failures >= 3 {
                        st.reset_required = true;
                    }
                }
                let message = error.to_string();
                st.last_error = Some(message.clone());
                let wait = (MAX_RETRY_MS as u64).min(5000 * 2u64.pow(st.failures.min(3)));
                st.failures += 1;
                st.next_retry_at = now_ms() + wait as i64;
                let log_line = format!("BLE offline; retrying in {}s: {message}", wait / 1000);
                if st.last_logged_offline.as_deref() != Some(log_line.as_str()) {
                    eprintln!("{log_line}");
                    st.last_logged_offline = Some(log_line);
                }
                Err(BleError::unavailable(message, wait))
            }
        }
    }

    async fn scan(
        &self,
        signal: &Signal,
        addresses: &[u16],
    ) -> Result<HashMap<String, crate::backend::Advertisement>> {
        signal.check()?;
        // Per-scan candidate map: only authenticated proxies of this network are
        // kept, and it is dropped when the attempt ends.
        let mut candidates = HashMap::new();
        if !self.adapter.powered_on().await {
            tokio::select! {
                () = signal.cancelled() => return Err(signal.reason()),
                result = deadline(self.adapter.wait_powered_on(), 10_000, ADAPTER_LABEL) => {
                    result?;
                }
            }
        }
        signal.check()?;
        let mut advertisements = tokio::select! {
            () = signal.cancelled() => return Err(signal.reason()),
            result = deadline(
                self.adapter.start_scan(MESH_PROXY_SERVICE),
                5000,
                "Bluetooth scan start",
            ) => result?,
        };
        let end = tokio::time::Instant::now() + Duration::from_millis(SCAN_MS);
        let target_count = addresses.len();
        let mut settle_end: Option<tokio::time::Instant> = None;
        let mut open = true;
        let collected = loop {
            let wait_until = settle_end.unwrap_or(end);
            tokio::select! {
                () = signal.cancelled() => break Err(signal.reason()),
                () = tokio::time::sleep_until(wait_until) => break Ok(candidates),
                advertisement = advertisements.recv(), if open => match advertisement {
                    Some(advertisement) => {
                        if advertisement
                            .service(MESH_PROXY_SERVICE)
                            .is_some_and(|data| self.crypto.matches_advertisement(data, addresses))
                        {
                            candidates.insert(advertisement.id.clone(), advertisement);
                            if target_count > 0 && candidates.len() >= target_count {
                                break Ok(candidates);
                            }
                            if settle_end.is_none() {
                                settle_end = Some(
                                    (tokio::time::Instant::now()
                                        + Duration::from_millis(SCAN_SETTLE_MS))
                                    .min(end),
                                );
                            }
                        }
                    }
                    None => open = false,
                },
            }
        };
        let stopped = deadline(self.adapter.stop_scan(), 3000, "Bluetooth scan stop").await;
        match (collected, stopped) {
            (Ok(candidates), Ok(())) => Ok(candidates),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    async fn connect_once(self: &Arc<Self>, signal: &Signal) -> Result<()> {
        signal.check()?;
        self.state.lock().unwrap().closing = false;
        // Nothing is connected here, so the stack's discovery cache can be dropped safely.
        self.adapter.clear_scan_cache().await;
        let config = self.config.read().unwrap().clone();
        let addresses: Vec<u16> = config.lights.iter().map(|light| light.address).collect();
        let candidates = self.scan(signal, &addresses).await?;
        if candidates.is_empty() {
            return Err(BleError::msg(
                "No powered mesh proxy found; lights may be disconnected from mains power.",
            ));
        }
        signal.check()?;
        let mut sorted: Vec<_> = candidates.into_values().collect();
        sorted.sort_by_key(|advertisement| std::cmp::Reverse(advertisement.rssi.unwrap_or(-127)));
        let chosen = {
            let mut st = self.state.lock().unwrap();
            let index = st.candidate_offset % sorted.len();
            st.candidate_offset = st.candidate_offset.wrapping_add(1);
            sorted.swap_remove(index)
        };
        eprintln!(
            "Connecting to mesh proxy {} ({} dBm)",
            chosen.id,
            chosen
                .rssi
                .map_or_else(|| "?".into(), |rssi| rssi.to_string())
        );
        let peripheral = self.adapter.peripheral(&chosen.id).await?;
        let generation = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.state.lock().unwrap().peripheral = Some((generation, peripheral.clone()));
        {
            let inner = Arc::downgrade(self);
            let watched = peripheral.clone();
            tokio::spawn(async move {
                watched.disconnected().await;
                if let Some(inner) = inner.upgrade() {
                    inner.on_disconnected(generation);
                }
            });
        }
        let result = self
            .establish(generation, &peripheral, signal, &config)
            .await;
        if result.is_err() {
            self.disconnect().await;
        }
        result
    }

    fn on_disconnected(&self, generation: u64) {
        {
            let mut st = self.state.lock().unwrap();
            if st.peripheral.as_ref().map(|(g, _)| *g) != Some(generation) {
                return;
            }
            st.initialized = false;
            st.input = None;
            if let Some(task) = st.notify_task.take() {
                task.abort();
            }
        }
        let _ = self.ready_tx.send(false);
        self.emit(Event::Lost);
    }

    async fn establish(
        self: &Arc<Self>,
        generation: u64,
        peripheral: &Arc<dyn BlePeripheral>,
        signal: &Signal,
        config: &MeshConfig,
    ) -> Result<()> {
        let pending = {
            let peripheral = peripheral.clone();
            shared(async move { peripheral.connect().await })
        };
        self.state.lock().unwrap().pending_connect = Some(pending.clone());
        deadline(pending, 10_000, "BLE connect").await?;
        self.state.lock().unwrap().pending_connect = None;
        signal.check()?;
        let characteristics =
            deadline(peripheral.discover_proxy(), 8000, "BLE service discovery").await?;
        signal.check()?;
        {
            let mut st = self.state.lock().unwrap();
            st.input = Some(generation);
            st.without_response = !characteristics.supports_write_with_response;
            st.iv = None;
            st.assembler = ProxyAssembler::new();
        }
        let beacon_events = self.events.subscribe();
        let beacon_timeout_ms = if self.state.lock().unwrap().last_iv.is_some() {
            BEACON_CACHED_IV_MS
        } else {
            BEACON_COLD_MS
        };
        let beacon_until = tokio::time::Instant::now() + Duration::from_millis(beacon_timeout_ms);
        let mut notifications = deadline(peripheral.subscribe(), 5000, "BLE subscribe").await?;
        let task = {
            let inner = Arc::downgrade(self);
            tokio::spawn(async move {
                while let Some(fragment) = notifications.recv().await {
                    let Some(inner) = inner.upgrade() else { break };
                    inner.notify(generation, &fragment);
                }
            })
        };
        {
            let mut st = self.state.lock().unwrap();
            if let Some(old) = st.notify_task.replace(task.abort_handle()) {
                old.abort();
            }
        }
        let beacon = self
            .wait(beacon_events, beacon_until, "beacon", |event| {
                Ok(matches!(event, Event::Beacon).then_some(()))
            })
            .await;
        if let Err(error) = beacon {
            // Some proxies (the Ray 120c) skip the beacon on a quick reconnect. An
            // IV index authenticated earlier in this run is still valid unless the
            // mesh has since updated it, which then shows up as access timeouts.
            let mut st = self.state.lock().unwrap();
            match (
                error.to_string().ends_with("response timed out"),
                st.last_iv,
            ) {
                (true, Some(iv)) => {
                    st.iv = Some(iv);
                    drop(st);
                    eprintln!(
                        "No beacon from proxy; continuing with IV {iv} from an earlier beacon"
                    );
                }
                _ => return Err(error),
            }
        }
        signal.check()?;
        self.configure_filter(&[0, 0], 0, signal).await?;
        let mut addresses = vec![1u8];
        addresses.extend_from_slice(&config.source.to_be_bytes());
        // Amaran firmware sends menu replies to the original provisioner, not the request source.
        addresses.extend_from_slice(&1u16.to_be_bytes());
        self.configure_filter(&addresses, 2, signal).await?;
        signal.check()?;
        let iv = {
            let mut st = self.state.lock().unwrap();
            st.initialized = true;
            st.iv
        };
        let _ = self.ready_tx.send(self.ready());
        eprintln!(
            "Authenticated mesh proxy ready (IV {}, source {})",
            iv.map_or_else(|| "undefined".into(), |iv| iv.to_string()),
            config.source
        );
        Ok(())
    }

    async fn configure_filter(&self, data: &[u8], count: u16, signal: &Signal) -> Result<()> {
        let send_once = |timeout_ms: u64| async move {
            let events = self.events.subscribe();
            let until = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            self.send_network(0, data, true, true).await?;
            self.wait(events, until, "filter", |event| {
                Ok(match event {
                    Event::Filter(value)
                        if value.len() == 4
                            && value[0] == 3
                            && value[1] == 0
                            && u16::from_be_bytes([value[2], value[3]]) == count =>
                    {
                        Some(())
                    }
                    _ => None,
                })
            })
            .await
        };
        match send_once(FILTER_FIRST_MS).await {
            Ok(()) => Ok(()),
            Err(error)
                if !signal.is_aborted()
                    && !self.state.lock().unwrap().closing
                    && error.to_string().ends_with("response timed out") =>
            {
                sleep(FILTER_RETRY_DELAY_MS, Some(signal)).await?;
                send_once(FILTER_RETRY_MS).await
            }
            Err(error) => Err(error),
        }
    }

    async fn write_fragments_locked(
        &self,
        input: Option<u64>,
        peripheral: Option<Arc<dyn BlePeripheral>>,
        without_response: bool,
        proxy: bool,
        data: &[u8],
    ) -> Result<()> {
        let disconnected = || {
            let st = self.state.lock().unwrap();
            input.is_none() || input != st.input || st.closing
        };
        let result = async {
            let Some(peripheral) = peripheral else {
                return Err(BleError::msg("BLE proxy is disconnected"));
            };
            if disconnected() {
                return Err(BleError::msg("BLE proxy is disconnected"));
            }
            for fragment in proxy_fragments(if proxy { 2 } else { 0 }, data, DEFAULT_FRAGMENT_SIZE)
            {
                if disconnected() {
                    return Err(BleError::msg("BLE proxy is disconnected"));
                }
                deadline(
                    peripheral.write(&fragment, without_response),
                    3000,
                    "BLE write",
                )
                .await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            eprintln!("BLE write failed: {error}");
        }
        result
    }

    async fn send_network(
        &self,
        destination: u16,
        transport: &[u8],
        control: bool,
        proxy: bool,
    ) -> Result<()> {
        let expected_input = {
            let st = self.state.lock().unwrap();
            if st.iv.is_none() {
                return Err(BleError::msg("No authenticated network beacon"));
            }
            st.input
        };
        let _writing = self.write_lock.lock().await;
        let (iv, input, peripheral, without_response) = {
            let st = self.state.lock().unwrap();
            if expected_input.is_none() || expected_input != st.input || st.closing {
                return Err(BleError::msg("BLE proxy is disconnected"));
            }
            let iv = st
                .iv
                .ok_or_else(|| BleError::msg("No authenticated network beacon"))?;
            (
                iv,
                st.input,
                st.peripheral.as_ref().map(|(_, p)| p.clone()),
                st.without_response,
            )
        };
        // Allocate sequence inside write_lock so concurrent packets never arrive out-of-order
        // and trip Bluetooth Mesh replay protection.
        let sequence = self.take_sequence()?;
        let source = self.config.read().unwrap().source;
        let data = self.crypto.network(
            &NetworkMessage {
                destination,
                transport: transport.to_vec(),
                control,
                sequence,
                source,
                iv,
            },
            proxy,
        )?;
        self.write_fragments_locked(input, peripheral, without_response, proxy, &data)
            .await
    }

    async fn send(&self, destination: u16, payload: &[u8]) -> Result<()> {
        let expected_input = {
            let st = self.state.lock().unwrap();
            let ready = st.initialized
                && st
                    .peripheral
                    .as_ref()
                    .is_some_and(|(_, p)| p.state() == PeripheralState::Connected);
            if !ready || st.iv.is_none() {
                return Err(BleError::msg("BLE proxy is not ready"));
            }
            st.input
        };
        let _writing = self.write_lock.lock().await;
        let (iv, input, peripheral, without_response) = {
            let st = self.state.lock().unwrap();
            if expected_input.is_none() || expected_input != st.input || st.closing {
                return Err(BleError::msg("BLE proxy is disconnected"));
            }
            let Some(iv) = st.iv else {
                return Err(BleError::msg("BLE proxy is disconnected"));
            };
            (
                iv,
                st.input,
                st.peripheral.as_ref().map(|(_, p)| p.clone()),
                st.without_response,
            )
        };
        let sequence = self.take_sequence()?;
        let mut access = vec![0x26];
        access.extend_from_slice(payload);
        let source = self.config.read().unwrap().source;
        let lower = self
            .crypto
            .access(&access, sequence, source, destination, iv)?;
        let data = self.crypto.network(
            &NetworkMessage {
                destination,
                transport: lower,
                control: false,
                sequence,
                source,
                iv,
            },
            false,
        )?;
        self.write_fragments_locked(input, peripheral, without_response, false, &data)
            .await
    }

    async fn read_packet<T>(
        &self,
        address: u16,
        query: &[u8],
        decode: fn(&[u8]) -> amaran_mesh::Result<Option<T>>,
    ) -> Result<T> {
        let events = self.events.subscribe();
        let until = tokio::time::Instant::now() + Duration::from_millis(3500);
        self.send(address, query).await?;
        self.wait(events, until, "access", |event| match event {
            Event::Access(message)
                if !message.device_key
                    && message.source == address
                    && matches!(message.data.first(), Some(0x26 | 0x27)) =>
            {
                Ok(decode(&message.data[1..])?)
            }
            _ => Ok(None),
        })
        .await
    }

    async fn configuration(
        self: &Arc<Self>,
        address: u16,
        request: &[u8],
        accept: Accept,
    ) -> Result<Vec<u8>> {
        if !self.ready() {
            self.connect().await?;
        }
        let (key, source) = {
            let config = self.config.read().unwrap();
            let key = config
                .lights
                .iter()
                .find(|light| light.address == address)
                .and_then(|light| light.device_key.clone());
            (key, config.source)
        };
        let key = key.ok_or_else(|| {
            BleError::msg("Device Key is unavailable; import matching Desktop keys first")
        })?;
        let expected_input = {
            let st = self.state.lock().unwrap();
            let ready = st.initialized
                && st
                    .peripheral
                    .as_ref()
                    .is_some_and(|(_, p)| p.state() == PeripheralState::Connected);
            if !ready || st.iv.is_none() {
                return Err(BleError::msg("BLE proxy is not ready"));
            }
            st.input
        };
        let events = self.events.subscribe();
        let until = tokio::time::Instant::now() + Duration::from_millis(5000);
        {
            let _writing = self.write_lock.lock().await;
            let (iv, input, peripheral, without_response) = {
                let st = self.state.lock().unwrap();
                if expected_input.is_none() || expected_input != st.input || st.closing {
                    return Err(BleError::msg("BLE proxy is disconnected"));
                }
                let Some(iv) = st.iv else {
                    return Err(BleError::msg("BLE proxy is disconnected"));
                };
                (
                    iv,
                    st.input,
                    st.peripheral.as_ref().map(|(_, p)| p.clone()),
                    st.without_response,
                )
            };
            let sequence = self.take_sequence()?;
            let pdus = if request.len() > 11 {
                // Segmented device-key message (e.g. Config AppKey Add): every
                // segment carries its own network sequence; the first is SeqAuth.
                let device_key = amaran_mesh::util::decode_hex_key(&key)
                    .ok_or_else(|| BleError::msg("Invalid Device Key"))?;
                let segments = amaran_mesh::provision::segment_device_access(
                    &device_key,
                    request,
                    sequence,
                    source,
                    address,
                    iv,
                )?;
                let mut pdus = Vec::with_capacity(segments.len());
                for (index, segment) in segments.into_iter().enumerate() {
                    let sequence = if index == 0 {
                        sequence
                    } else {
                        self.take_sequence()?
                    };
                    pdus.push((sequence, segment));
                }
                pdus
            } else {
                vec![(
                    sequence,
                    self.crypto
                        .device_access(&key, request, sequence, source, address, iv)?,
                )]
            };
            for (sequence, payload) in pdus {
                let data = self.crypto.network(
                    &NetworkMessage {
                        destination: address,
                        transport: payload,
                        control: false,
                        sequence,
                        source,
                        iv,
                    },
                    false,
                )?;
                self.write_fragments_locked(
                    input,
                    peripheral.clone(),
                    without_response,
                    false,
                    &data,
                )
                .await?;
            }
        }
        let debug = self.debug;
        self.wait(events, until, "access", |event| {
            Ok(match event {
                Event::Access(message) if message.device_key && message.source == address => {
                    let data = &message.data;
                    if debug
                        && data.first() == Some(&0x80)
                        && matches!(data.get(1), Some(0x1f | 0x2a | 0x2c))
                    {
                        eprintln!("Configuration status {address}: {}", hex(data));
                    }
                    accept(data).then(|| data.clone())
                }
                _ => None,
            })
        })
        .await
    }

    fn notify(self: &Arc<Self>, generation: u64, fragment: &[u8]) {
        if let Err(error) = self.try_notify(generation, fragment) {
            eprintln!("Rejected BLE notification: {error}");
        }
    }

    fn try_notify(self: &Arc<Self>, generation: u64, fragment: &[u8]) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if st.input != Some(generation) {
            return Ok(());
        }
        let Some(pdu) = st.assembler.push(fragment)? else {
            return Ok(());
        };
        if pdu.kind == 1 {
            let iv = self.crypto.read_beacon(&pdu.data)?;
            st.iv = Some(iv);
            st.last_iv = Some(iv);
            drop(st);
            self.emit(Event::Beacon);
            return Ok(());
        }
        let Some(iv) = st.iv else { return Ok(()) };
        if pdu.kind != 0 && pdu.kind != 2 {
            return Ok(());
        }
        let message = self.crypto.read_network(&pdu.data, iv, pdu.kind == 2)?;
        if pdu.kind == 2 {
            drop(st);
            self.emit(Event::Filter(message.transport));
            return Ok(());
        }
        if self.debug {
            eprintln!(
                "Mesh network RX source={} destination={} control={} transport={}",
                message.source,
                message.destination,
                message.control,
                hex(&message.transport)
            );
        }
        let config = self.config.read().unwrap();
        if message.control || ![config.source, 1].contains(&message.destination) {
            return Ok(());
        }
        let Some(light) = config
            .lights
            .iter()
            .find(|light| light.address == message.source)
        else {
            return Ok(());
        };
        let lower = &message.transport;
        let Some(&first) = lower.first() else {
            return Err(BleError::msg("Truncated mesh transport"));
        };
        let device_key = first & 0x40 == 0;
        let key = if device_key {
            light.device_key.clone()
        } else {
            None
        };
        drop(config);
        if device_key {
            if first & 63 != 0 || key.is_none() {
                return Ok(());
            }
        } else if first & 127 != 0x40 | self.crypto.aid() {
            return Ok(());
        }
        let decode = |data: &[u8], sequence: u32, mic: bool| -> Result<Vec<u8>> {
            Ok(match &key {
                Some(key) => self
                    .crypto
                    .read_device_access(key, data, &message, sequence, mic)?,
                None => self.crypto.read_access(data, &message, sequence, mic)?,
            })
        };
        if first & 128 == 0 {
            let data = decode(&lower[1..], message.sequence, false)?;
            drop(st);
            self.emit_access(&message, data, message.sequence, device_key);
            return Ok(());
        }
        if lower.len() < 5 {
            return Err(BleError::msg("Truncated segmented transport"));
        }
        let zero = (u32::from(lower[1] & 127) << 6) | u32::from(lower[2] >> 2);
        let index = ((lower[2] & 3) << 3) | (lower[3] >> 5);
        let count = (lower[3] & 31) + 1;
        if count == 0 || index >= count {
            return Err(BleError::msg("Inconsistent segmented transport"));
        }
        let now = Instant::now();
        while let Some((_, oldest)) = st.segments.first() {
            if now.duration_since(oldest.started) <= SEGMENT_TIMEOUT {
                break;
            }
            st.segments.shift_remove_index(0);
        }
        let segment_key: SegmentKey = (message.source, message.iv, zero as u16, device_key);
        let segments = if let Some(existing) = st.segments.get_mut(&segment_key) {
            if count != existing.count {
                return Err(BleError::msg("Inconsistent segmented transport"));
            }
            existing
        } else {
            while st.segments.len() >= MAX_PENDING_SEGMENTS {
                st.segments.shift_remove_index(0);
            }
            let mut sequence = (message.sequence & !8191) | zero;
            if sequence > message.sequence {
                sequence = sequence.wrapping_sub(8192) & 0xff_ffff;
            }
            st.segments.entry(segment_key).or_insert_with(|| Segments {
                chunks: HashMap::new(),
                count,
                sequence,
                mic: lower[1] & 128 != 0,
                started: now,
            })
        };
        segments.chunks.insert(index, lower[4..].to_vec());
        if segments.chunks.len() != usize::from(count) {
            return Ok(());
        }
        let encrypted: Vec<u8> = (0..count)
            .flat_map(|i| segments.chunks.get(&i).cloned().unwrap_or_default())
            .collect();
        let (sequence, mic) = (segments.sequence, segments.mic);
        let decoded = decode(&encrypted, sequence, mic)?;
        let mut ack = vec![0u8; 7];
        ack[1..3].copy_from_slice(&((zero << 2) as u16).to_be_bytes());
        let blocks: u32 = if count == 32 {
            u32::MAX
        } else {
            (1u32 << count) - 1
        };
        ack[3..7].copy_from_slice(&blocks.to_be_bytes());
        st.segments.shift_remove(&segment_key);
        drop(st);
        let inner = self.clone();
        let source = message.source;
        tokio::spawn(async move {
            if let Err(error) = inner.send_network(source, &ack, true, false).await {
                eprintln!("Segment acknowledgement failed: {error}");
            }
        });
        self.emit_access(&message, decoded, sequence, device_key);
        Ok(())
    }

    fn emit_access(
        &self,
        message: &NetworkMessage,
        data: Vec<u8>,
        sequence: u32,
        device_key: bool,
    ) {
        {
            let mut st = self.state.lock().unwrap();
            if let Some(&(iv, last)) = st.received.get(&message.source)
                && (message.iv < iv || (message.iv == iv && sequence <= last))
            {
                return;
            }
            st.received.insert(message.source, (message.iv, sequence));
        }
        if self.debug && !device_key {
            eprintln!(
                "Mesh RX source={} sequence={sequence} access={}",
                message.source,
                hex(&data)
            );
        }
        self.emit(Event::Access(AccessMessage {
            source: message.source,
            data,
            device_key,
        }));
    }

    async fn disconnect(&self) {
        let (abort, peripheral, pending) = {
            let mut st = self.state.lock().unwrap();
            st.closing = true;
            st.initialized = false;
            st.input = None;
            if let Some(task) = st.notify_task.take() {
                task.abort();
            }
            (
                st.abort.clone(),
                st.peripheral.as_ref().map(|(_, p)| p.clone()),
                st.pending_connect.clone(),
            )
        };
        if let Some(abort) = abort {
            abort.abort_with(BleError::unavailable("BLE connection cancelled", 0));
        }
        let _ = self.ready_tx.send(false);
        self.emit(Event::Lost);
        if let Some(peripheral) = peripheral
            && peripheral.state() != PeripheralState::Disconnected
        {
            let result = async {
                if peripheral.state() == PeripheralState::Connecting {
                    peripheral.cancel_connect();
                    if let Some(pending) = pending {
                        deadline(
                            async {
                                if let Err(error) = pending.await {
                                    eprintln!("BLE connection cancelled: {error}");
                                }
                                Ok(())
                            },
                            3000,
                            "BLE connect cancellation",
                        )
                        .await?;
                    }
                    sleep(200, None).await?;
                }
                if peripheral.state() != PeripheralState::Disconnected {
                    deadline(peripheral.disconnect(), 3000, "BLE disconnect").await?;
                }
                Ok::<(), BleError>(())
            }
            .await;
            if let Err(error) = result {
                eprintln!("{error}");
                let mut st = self.state.lock().unwrap();
                st.last_error = Some(error.to_string());
                st.reset_required = true;
            }
        }
        let mut st = self.state.lock().unwrap();
        st.pending_connect = None;
        st.peripheral = None;
        st.segments.clear();
    }
}

/// The longest reconnect backoff.
pub const MAX_RETRY_MS: i64 = 30_000;

/// Milliseconds until `next_retry_at` (an epoch time, as the API reports it),
/// capped at the longest backoff so a backward system-clock step cannot stall
/// reconnection.
pub fn retry_remaining(next_retry_at: i64) -> i64 {
    (next_retry_at - now_ms()).clamp(0, MAX_RETRY_MS)
}

pub(crate) fn hex(data: &[u8]) -> String {
    data.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[async_trait]
impl MeshLink for MeshTransport {
    fn ready(&self) -> bool {
        self.inner.ready()
    }
    fn subscribe_ready(&self) -> Option<watch::Receiver<bool>> {
        Some(self.inner.ready_tx.subscribe())
    }
    fn connection_status(&self) -> Option<ConnectionStatus> {
        Some(self.status())
    }
    fn wake(&self) {
        if self.inner.ready() || self.inner.connecting.lock().unwrap().is_some() {
            return;
        }
        let mut st = self.inner.state.lock().unwrap();
        if st.reset_required {
            return;
        }
        let now = monotonic_ms();
        if st
            .last_scan_at
            .is_none_or(|last| now - last >= WAKE_COOLDOWN_MS)
        {
            st.next_retry_at = 0;
        }
    }
    async fn connect(&self) -> Result<()> {
        self.inner.connect().await
    }
    async fn disconnect(&self) {
        self.inner.disconnect().await;
    }
    async fn send(&self, address: u16, payload: &[u8]) -> Result<()> {
        self.inner.send(address, payload).await
    }
    async fn read_state(&self, address: u16) -> Result<FixtureState> {
        self.inner
            .read_packet(address, &read_state_packet(), decode_state)
            .await
    }
    async fn read_fan(&self, address: u16) -> Result<FanState> {
        self.inner
            .read_packet(address, &read_fan_packet(), decode_fan)
            .await
    }
    async fn read_product_info(&self, address: u16) -> Result<ProductInfo> {
        self.inner
            .read_packet(address, &read_product_packet(), decode_product_info)
            .await
    }
    fn supports_configuration(&self) -> bool {
        true
    }
    async fn configuration(&self, address: u16, request: &[u8], accept: Accept) -> Result<Vec<u8>> {
        self.inner.configuration(address, request, accept).await
    }
    async fn discover_unprovisioned(&self) -> Result<Vec<UnprovisionedDevice>> {
        crate::provisioning::discover_unprovisioned(self.inner.adapter.as_ref()).await
    }
}

impl std::fmt::Debug for MeshTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeshTransport")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use crate::backend::{Advertisement, ProxyCharacteristics};
    use amaran_mesh::{LightModel, MeshLight};
    use tokio::sync::mpsc;

    struct DummyAdapter;

    #[async_trait]
    impl BleAdapter for DummyAdapter {
        async fn wait_powered_on(&self) -> Result<()> {
            Ok(())
        }
        async fn powered_on(&self) -> bool {
            true
        }
        async fn start_scan(
            &self,
            _service: u16,
        ) -> Result<mpsc::UnboundedReceiver<Advertisement>> {
            let (_tx, rx) = mpsc::unbounded_channel();
            Ok(rx)
        }
        async fn stop_scan(&self) -> Result<()> {
            Ok(())
        }
        async fn peripheral(&self, _id: &str) -> Result<Arc<dyn BlePeripheral>> {
            Err(BleError::msg("unused"))
        }
    }

    fn make_segmented_fragment(
        crypto: &MeshCrypto,
        source: u16,
        iv: u32,
        sequence: u32,
        zero: u32,
        (index, count): (u8, u8),
        payload: &[u8],
    ) -> Vec<u8> {
        let mut lower = vec![0u8; 4 + payload.len()];
        lower[0] = 0x80 | 0x40 | crypto.aid();
        lower[1] = ((zero >> 6) & 0x7f) as u8;
        lower[2] = (((zero & 0x3f) << 2) as u8) | ((index >> 3) & 3);
        lower[3] = ((index & 7) << 5) | ((count - 1) & 31);
        lower[4..].copy_from_slice(payload);
        let net = crypto
            .network(
                &NetworkMessage {
                    destination: 32766,
                    transport: lower,
                    control: false,
                    sequence,
                    source,
                    iv,
                },
                false,
            )
            .unwrap();
        proxy_fragments(0, &net, 64).into_iter().next().unwrap()
    }

    fn test_transport() -> (tempfile::TempDir, MeshTransport, u32) {
        let dir = tempfile::tempdir().unwrap();
        let iv = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        let net_key = "7dd7364cd842ad18c17c2b820c84c3d6";
        let app_key = "63964771734fbd76e3b40519d1d94a48";
        let crypto = MeshCrypto::new(net_key, app_key).unwrap();
        let net_id: String = crypto
            .network_id()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        amaran_mesh::storage::atomic_json(
            &dir.path().join("sequence.json"),
            &serde_json::json!({ "networkId": net_id, "source": 32766, "next": 128 }),
        )
        .unwrap();
        let sequences = SequenceStore::open(dir.path(), &net_id, 32766).unwrap();
        let cfg = MeshConfig {
            net_key: net_key.into(),
            app_key: app_key.into(),
            source: 32766,
            lights: vec![MeshLight {
                key: "desk".into(),
                name: "Desk".into(),
                mac: String::new(),
                address: 10,
                model: LightModel::Amaran200x,
                device_key: None,
            }],
        };
        let transport = MeshTransport::new(
            crate::shared_config(cfg),
            Arc::new(Mutex::new(sequences)),
            Arc::new(DummyAdapter),
            false,
        )
        .unwrap();
        {
            let mut st = transport.inner.state.lock().unwrap();
            st.input = Some(1);
            st.iv = Some(iv);
        }
        let _ = ProxyCharacteristics {
            supports_write_with_response: false,
        };
        (dir, transport, iv)
    }

    #[test]
    fn a_backward_clock_step_cannot_stretch_the_backoff() {
        assert_eq!(retry_remaining(0), 0);
        let remaining = retry_remaining(now_ms() + 5000);
        assert!((4900..=5000).contains(&remaining), "{remaining}");
        // A deadline an hour away can only come from a clock step.
        assert_eq!(retry_remaining(now_ms() + 3_600_000), MAX_RETRY_MS);
    }

    #[test]
    fn rejects_out_of_bounds_segment_before_inserting_into_map() {
        let (_dir, transport, iv) = test_transport();
        let bad = make_segmented_fragment(transport.crypto(), 10, iv, 5, 5, (3, 2), &[1u8; 12]);
        let err = transport.inner.try_notify(1, &bad).unwrap_err();
        assert!(err.to_string().contains("Inconsistent segmented transport"));
        assert_eq!(transport.inner.state.lock().unwrap().segments.len(), 0);
    }

    #[tokio::test]
    async fn caps_pending_segments_at_128_and_reassembles_newest_valid_message() {
        let (_dir, transport, iv) = test_transport();
        for i in 1u32..=200 {
            let frag =
                make_segmented_fragment(transport.crypto(), 10, iv, i, i, (0, 2), &[i as u8; 12]);
            transport.inner.try_notify(1, &frag).unwrap();
        }
        assert_eq!(
            transport.inner.state.lock().unwrap().segments.len(),
            MAX_PENDING_SEGMENTS
        );

        let mut events = transport.inner.events.subscribe();
        let seq_auth = 500u32;
        let plain: Vec<u8> = (0u8..11).map(|i| if i == 0 { 0x26 } else { i }).collect();
        let upper = transport
            .crypto()
            .access(&plain, seq_auth, 10, 32766, iv)
            .unwrap();
        let encrypted = &upper[1..];
        let seg0 = make_segmented_fragment(
            transport.crypto(),
            10,
            iv,
            seq_auth,
            seq_auth,
            (0, 2),
            &encrypted[..12],
        );
        let seg1 = make_segmented_fragment(
            transport.crypto(),
            10,
            iv,
            seq_auth + 1,
            seq_auth,
            (1, 2),
            &encrypted[12..],
        );

        transport.inner.try_notify(1, &seg0).unwrap();
        assert_eq!(
            transport.inner.state.lock().unwrap().segments.len(),
            MAX_PENDING_SEGMENTS
        );
        transport.inner.try_notify(1, &seg1).unwrap();
        assert_eq!(
            transport.inner.state.lock().unwrap().segments.len(),
            MAX_PENDING_SEGMENTS - 1
        );
        let event = events.recv().await.unwrap();
        match event {
            Event::Access(msg) => assert_eq!(msg.data, plain),
            other => panic!("expected Access event, got {other:?}"),
        }
    }

    #[test]
    fn expires_only_stale_prefix_entries_in_insertion_order() {
        let (_dir, transport, iv) = test_transport();
        let f1 = make_segmented_fragment(transport.crypto(), 10, iv, 1, 1, (0, 2), &[1u8; 12]);
        let f2 = make_segmented_fragment(transport.crypto(), 10, iv, 2, 2, (0, 2), &[2u8; 12]);
        transport.inner.try_notify(1, &f1).unwrap();
        transport.inner.try_notify(1, &f2).unwrap();
        {
            let mut st = transport.inner.state.lock().unwrap();
            let expired_at = Instant::now() - SEGMENT_TIMEOUT - Duration::from_secs(1);
            st.segments.get_mut(&(10, iv, 1, false)).unwrap().started = expired_at;
        }
        let f3 = make_segmented_fragment(transport.crypto(), 10, iv, 3, 3, (0, 2), &[3u8; 12]);
        transport.inner.try_notify(1, &f3).unwrap();
        let st = transport.inner.state.lock().unwrap();
        assert_eq!(st.segments.len(), 2);
        assert!(!st.segments.contains_key(&(10, iv, 1, false)));
        assert!(st.segments.contains_key(&(10, iv, 2, false)));
        assert!(st.segments.contains_key(&(10, iv, 3, false)));
    }
}
