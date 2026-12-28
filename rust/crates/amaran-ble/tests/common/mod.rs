//! Test doubles: a fixture model, a `MeshLink` fake (like the TypeScript
//! `fakeLink`) and a Bluetooth adapter fake that speaks real mesh PDUs
//! through amaran-mesh cryptography (like the mocked noble peripherals).
#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{mpsc, watch};

use amaran_ble::availability::ConnectionStatus;
use amaran_ble::backend::{
    Advertisement, BleAdapter, BlePeripheral, MESH_PROXY_SERVICE, PeripheralState,
    ProxyCharacteristics,
};
use amaran_ble::link::{Accept, MeshLink};
use amaran_ble::{BleError, Result};
use amaran_mesh::crypto::{Mic, cmac, encrypt, nonce};
use amaran_mesh::packets::{Packet, packet, packet_bits};
use amaran_mesh::product::{ProductInfo, decode_product_info};
use amaran_mesh::proxy::{DEFAULT_FRAGMENT_SIZE, ProxyAssembler, proxy_fragments};
use amaran_mesh::telink::{cct_packet, decode_fan, decode_state, hsi_packet};
use amaran_mesh::util::decode_hex_key;
use amaran_mesh::{
    FanMode, FanState, FixtureState, LightModel, MeshConfig, MeshCrypto, MeshLight, Mode,
    NetworkMessage,
};

// Public Bluetooth Mesh specification test keys; never real fixture credentials.
pub const NET_KEY: &str = "7dd7364cd842ad18c17c2b820c84c3d6";
pub const APP_KEY: &str = "63964771734fbd76e3b40519d1d94a48";
pub const DEVICE_KEY: &str = "2b7e151628aed2a6abf7158809cf4f3c";
pub const NETWORK_ID: &str = "3ecaff672f673370";

pub fn light(key: &str, name: &str, address: u16, model: LightModel) -> MeshLight {
    MeshLight {
        key: key.into(),
        name: name.into(),
        mac: String::new(),
        address,
        model,
        device_key: None,
    }
}

/// The TypeScript bleStack configuration: a 200x S desk light and a 150c back light.
pub fn config() -> MeshConfig {
    MeshConfig {
        net_key: NET_KEY.into(),
        app_key: APP_KEY.into(),
        source: 32766,
        lights: vec![
            light("desk", "200x desk", 6, LightModel::Amaran200xS),
            light("back", "150c back", 10, LightModel::Amaran150c),
        ],
    }
}

/// A fresh scratch directory under `TMPDIR` (never the real user config).
pub fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("amaran-ble-")
        .tempdir()
        .unwrap()
}

/// Converts a command packet into the matching status reply.
pub fn reply_of(command: &[u8]) -> Packet {
    let mut reply: Packet = command.try_into().unwrap();
    reply[9] &= 127;
    reply[1] |= 1;
    reply[0] = reply[1..]
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    reply
}

fn with_bits(kind: u8, update: impl FnOnce(u128) -> u128, raw: &Packet) -> Packet {
    packet(kind, update(packet_bits(raw)))
}

/// Encodes a steady state as the fixture's status reply.
pub fn encode_state(state: &FixtureState) -> Packet {
    let intensity = f64::from(state.intensity);
    let command = match state.mode {
        Mode::Hsi => hsi_packet(
            f64::from(state.hue.unwrap_or(0)),
            f64::from(state.sat.unwrap_or(0)),
            intensity,
        )
        .unwrap(),
        _ => cct_packet(
            f64::from(state.cct.unwrap_or(3200)),
            intensity,
            f64::from(state.gm.unwrap_or(0)),
        )
        .unwrap(),
    };
    let reply = reply_of(&command);
    with_bits(
        reply[9],
        |bits| {
            if state.sleep {
                bits & !(1 << 8)
            } else {
                bits | 1 << 8
            }
        },
        &reply,
    )
}

/// Encodes fan telemetry (the inverse of `decode_fan`).
pub fn encode_fan(fan: &FanState) -> Packet {
    let s = &fan.supported;
    let mut bits = u128::from(fan.temperature) << 40
        | u128::from(fan.speed) << 48
        | u128::from(fan.mode) << 64;
    for (bit, on) in [
        (28, s.silent),
        (29, s.low),
        (30, s.medium),
        (31, s.high),
        (32, s.off),
        (33, s.max),
        (34, s.smart),
        (35, s.manual),
    ] {
        if on {
            bits |= 1 << bit;
        }
    }
    if fan.high_temperature {
        bits |= 1 << 36;
    }
    packet(9, bits)
}

/// A product information reply (driver 3/1, controller 5/2, protocol 4, 2500-7500 K).
pub fn product_packet() -> Packet {
    let bits = 3u128 << 10
        | 1 << 16
        | 5 << 22
        | 2 << 28
        | 1 << 34
        | 1 << 38
        | 75 << 43
        | 25 << 50
        | 4 << 66;
    packet(0, bits)
}

pub fn initial_state() -> FixtureState {
    FixtureState {
        sleep: true,
        intensity: 10,
        mode: Mode::Cct,
        cct: Some(3200),
        gm: Some(0),
        observed_at: "2026-01-01T12:00:00.000Z".into(),
        ..FixtureState::default()
    }
}

pub fn initial_fan() -> FanState {
    let mut fan = decode_fan(&packet(9, 0)).unwrap().unwrap();
    fan.mode = 1;
    fan.speed = 1000;
    fan.temperature = 35;
    fan.supported.smart = true;
    fan.supported.medium = true;
    fan
}

type FanHook = Box<dyn FnMut(u16, &mut FanState) + Send>;

/// Fixtures keyed by unicast address, holding raw status replies.
pub struct Fixtures {
    pub states: Mutex<HashMap<u16, Packet>>,
    pub fans: Mutex<HashMap<u16, FanState>>,
    /// Runs after each fan command (to simulate mismatches or thermal trips).
    pub fan_hook: Mutex<Option<FanHook>>,
    /// Ignore commands (writes that never change the fixture).
    pub frozen: AtomicBool,
    addresses: Vec<u16>,
}

impl Fixtures {
    pub fn new(config: &MeshConfig) -> Arc<Self> {
        let addresses: Vec<u16> = config.lights.iter().map(|light| light.address).collect();
        Arc::new(Self {
            states: Mutex::new(
                addresses
                    .iter()
                    .map(|a| (*a, encode_state(&initial_state())))
                    .collect(),
            ),
            fans: Mutex::new(addresses.iter().map(|a| (*a, initial_fan())).collect()),
            fan_hook: Mutex::new(None),
            frozen: AtomicBool::new(false),
            addresses,
        })
    }

    pub fn state(&self, address: u16) -> FixtureState {
        let raw = self.states.lock().unwrap()[&address];
        decode_state(&raw).unwrap().unwrap()
    }

    pub fn set_state(&self, address: u16, state: &FixtureState) {
        self.states
            .lock()
            .unwrap()
            .insert(address, encode_state(state));
    }

    pub fn fan(&self, address: u16) -> FanState {
        self.fans.lock().unwrap()[&address].clone()
    }

    pub fn update_fan(&self, address: u16, update: impl FnOnce(&mut FanState)) {
        update(self.fans.lock().unwrap().get_mut(&address).unwrap());
    }

    /// Applies a Telink command; returns a status reply for read requests.
    pub fn handle(&self, address: u16, payload: &[u8]) -> Result<Option<Packet>> {
        let kind = payload[9];
        if matches!(kind, 0x0e | 0x09 | 0x00) && !self.addresses.contains(&address) {
            return Ok(None);
        }
        match kind {
            0x0e => return Ok(Some(self.states.lock().unwrap()[&address])),
            0x09 => return Ok(Some(encode_fan(&self.fan(address)))),
            0x00 => return Ok(Some(product_packet())),
            _ => {}
        }
        if self.frozen.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let targets = if address == 0xffff {
            self.addresses.clone()
        } else if self.addresses.contains(&address) {
            vec![address]
        } else if address >= 0xc000 {
            // Group addresses: the fixtures here have no subscriptions.
            return Ok(None);
        } else {
            return Err(BleError::msg("Unknown fake fixture"));
        };
        for target in targets {
            let mut states = self.states.lock().unwrap();
            let raw = states[&target];
            let next = match kind {
                0x8c => with_bits(
                    raw[9],
                    |bits| (bits & !(1 << 8)) | if payload[8] != 0 { 1 << 8 } else { 0 },
                    &raw,
                ),
                0x8f => {
                    let intensity = (packet_bits(payload) >> 62) & 1023;
                    let offset = if raw[9] & 127 == 7 && matches!(raw[8], 6..=9) {
                        46
                    } else if raw[9] & 127 == 7 {
                        54
                    } else {
                        62
                    };
                    with_bits(
                        raw[9],
                        |bits| (bits & !(1023 << offset)) | intensity << offset,
                        &raw,
                    )
                }
                0x82 | 0x81 | 0x87 => reply_of(payload),
                0x89 => {
                    drop(states);
                    let mut fans = self.fans.lock().unwrap();
                    let fan = fans.get_mut(&target).unwrap();
                    fan.mode = payload[8];
                    fan.speed = if fan.mode == FanMode::Manual.code() {
                        u16::from_le_bytes([payload[6], payload[7]])
                    } else if fan.mode == FanMode::Off.code() {
                        0
                    } else {
                        1500
                    };
                    if let Some(hook) = self.fan_hook.lock().unwrap().as_mut() {
                        hook(target, fan);
                    }
                    continue;
                }
                _ => raw,
            };
            states.insert(target, next);
        }
        Ok(None)
    }
}

/// A `MeshLink` over [`Fixtures`], with injectable failures.
pub struct FakeLink {
    pub fixtures: Arc<Fixtures>,
    pub ready: AtomicBool,
    pub ready_tx: watch::Sender<bool>,
    pub sends: Mutex<Vec<(u16, Vec<u8>)>>,
    pub connects: AtomicUsize,
    pub disconnects: AtomicUsize,
    pub state_reads: AtomicUsize,
    pub fan_reads: AtomicUsize,
    /// Fail this many upcoming state reads.
    pub fail_state_reads: AtomicUsize,
    /// Fail this many upcoming state reads with `BLE write timed out`.
    pub read_write_timeouts: AtomicUsize,
    /// Fail this many upcoming sends with `BLE write timed out`.
    pub send_write_timeouts: AtomicUsize,
    /// Fail this many upcoming fan reads.
    pub fail_fan_reads: AtomicUsize,
    /// Fail this many upcoming product info reads.
    pub fail_product_reads: AtomicUsize,
    /// Errors returned by upcoming connects (front first).
    pub connect_errors: Mutex<VecDeque<BleError>>,
    pub status: Mutex<Option<ConnectionStatus>>,
    /// Device-key configuration responder.
    pub configuration: Mutex<Option<ConfigResponder>>,
    /// Drop this many upcoming sends without delivering them.
    pub drop_sends: AtomicUsize,
    /// After the next send, fail every state read.
    pub fail_reads_after_send: AtomicBool,
    /// Blocks state reads until notified (for coalescing tests).
    pub read_gate: Mutex<Option<watch::Receiver<bool>>>,
    /// Fixtures that never answer (switched off at the wall).
    pub silent: Mutex<std::collections::HashSet<u16>>,
    /// Addresses of state reads, in order.
    pub read_order: Mutex<Vec<u16>>,
    pub wakes: AtomicUsize,
}

pub type ConfigResponder = Box<dyn FnMut(u16, &[u8]) -> Result<Vec<u8>> + Send>;

impl FakeLink {
    pub fn new(config: &MeshConfig) -> Arc<Self> {
        Self::with_fixtures(Fixtures::new(config))
    }

    pub fn with_fixtures(fixtures: Arc<Fixtures>) -> Arc<Self> {
        let (ready_tx, _) = watch::channel(true);
        Arc::new(Self {
            fixtures,
            ready: AtomicBool::new(true),
            ready_tx,
            sends: Mutex::new(Vec::new()),
            connects: AtomicUsize::new(0),
            disconnects: AtomicUsize::new(0),
            state_reads: AtomicUsize::new(0),
            fan_reads: AtomicUsize::new(0),
            fail_state_reads: AtomicUsize::new(0),
            read_write_timeouts: AtomicUsize::new(0),
            send_write_timeouts: AtomicUsize::new(0),
            fail_fan_reads: AtomicUsize::new(0),
            fail_product_reads: AtomicUsize::new(0),
            connect_errors: Mutex::new(VecDeque::new()),
            status: Mutex::new(None),
            configuration: Mutex::new(None),
            drop_sends: AtomicUsize::new(0),
            fail_reads_after_send: AtomicBool::new(false),
            read_gate: Mutex::new(None),
            silent: Mutex::new(std::collections::HashSet::new()),
            read_order: Mutex::new(Vec::new()),
            wakes: AtomicUsize::new(0),
        })
    }

    pub fn sent_kinds(&self) -> Vec<u8> {
        self.sends
            .lock()
            .unwrap()
            .iter()
            .map(|(_, payload)| payload[9])
            .collect()
    }

    pub fn clear_sends(&self) {
        self.sends.lock().unwrap().clear();
    }

    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::SeqCst);
        let _ = self.ready_tx.send(ready);
    }

    /// Decrements `counter` unless it is zero. A compare-exchange loop works on
    /// every supported toolchain (`fetch_update` is deprecated in newer Rust).
    fn take(counter: &AtomicUsize) -> bool {
        let mut current = counter.load(Ordering::SeqCst);
        while let Some(next) = current.checked_sub(1) {
            match counter.compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
        false
    }
}

#[async_trait]
impl MeshLink for FakeLink {
    fn ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }
    fn subscribe_ready(&self) -> Option<watch::Receiver<bool>> {
        Some(self.ready_tx.subscribe())
    }
    fn connection_status(&self) -> Option<ConnectionStatus> {
        self.status.lock().unwrap().clone()
    }
    fn wake(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
    async fn connect(&self) -> Result<()> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.connect_errors.lock().unwrap().pop_front() {
            return Err(error);
        }
        self.set_ready(true);
        Ok(())
    }
    async fn disconnect(&self) {
        self.disconnects.fetch_add(1, Ordering::SeqCst);
        self.set_ready(false);
    }
    async fn send(&self, address: u16, payload: &[u8]) -> Result<()> {
        self.sends.lock().unwrap().push((address, payload.to_vec()));
        if Self::take(&self.send_write_timeouts) {
            return Err(BleError::deadline("BLE write"));
        }
        if Self::take(&self.drop_sends) {
            return Ok(());
        }
        self.fixtures.handle(address, payload)?;
        if self.fail_reads_after_send.load(Ordering::SeqCst) {
            self.fail_state_reads
                .store(usize::MAX / 2, Ordering::SeqCst);
        }
        Ok(())
    }
    async fn read_state(&self, address: u16) -> Result<FixtureState> {
        self.state_reads.fetch_add(1, Ordering::SeqCst);
        self.read_order.lock().unwrap().push(address);
        if Self::take(&self.read_write_timeouts) {
            return Err(BleError::deadline("BLE write"));
        }
        let gate = self.read_gate.lock().unwrap().clone();
        if let Some(mut gate) = gate {
            let _ = gate.wait_for(|open| *open).await;
        }
        if Self::take(&self.fail_state_reads) || self.silent.lock().unwrap().contains(&address) {
            return Err(BleError::msg("BLE access response timed out"));
        }
        if !self.fixtures.states.lock().unwrap().contains_key(&address) {
            return Err(BleError::msg("Missing fixture"));
        }
        Ok(self.fixtures.state(address))
    }
    async fn read_fan(&self, address: u16) -> Result<FanState> {
        self.fan_reads.fetch_add(1, Ordering::SeqCst);
        if Self::take(&self.fail_fan_reads) {
            return Err(BleError::msg("BLE access response timed out"));
        }
        Ok(decode_fan(&encode_fan(&self.fixtures.fan(address)))?.unwrap())
    }
    async fn read_product_info(&self, _address: u16) -> Result<ProductInfo> {
        if Self::take(&self.fail_product_reads) {
            return Err(BleError::msg("BLE access response timed out"));
        }
        Ok(decode_product_info(&product_packet())?.unwrap())
    }
    fn supports_configuration(&self) -> bool {
        self.configuration.lock().unwrap().is_some()
    }
    async fn configuration(&self, address: u16, request: &[u8], accept: Accept) -> Result<Vec<u8>> {
        let response = {
            let mut responder = self.configuration.lock().unwrap();
            let responder = responder
                .as_mut()
                .ok_or_else(|| BleError::msg("Native configuration transport is unavailable"))?;
            responder(address, request)?
        };
        if !accept(&response) {
            return Err(BleError::msg("Configuration response was not accepted"));
        }
        Ok(response)
    }
}

// ----- Bluetooth adapter fake speaking real mesh PDUs -----

pub fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

/// A Secure Network Beacon for IV index `iv` (key derivation per Mesh Profile 3.8.6.3.4).
pub fn beacon(net_key: &str, iv: u32) -> Vec<u8> {
    let s1 = |m: &[u8]| cmac(&[0u8; 16], m);
    let raw_key = decode_hex_key(net_key).unwrap();
    let crypto = MeshCrypto::new(net_key, APP_KEY).unwrap();
    let beacon_key = cmac(&cmac(&s1(b"nkbk"), &raw_key), b"id128\x01");
    let mut data = vec![1u8, 0];
    data.extend(crypto.network_id());
    data.extend(iv.to_be_bytes());
    let signature = cmac(&beacon_key, &data[1..14]);
    data.extend(&signature[..8]);
    data
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    Normal,
    /// Never completes (until cancelled, for connects).
    Hang,
    /// Completes without emitting a disconnect event.
    Silent,
}

/// One fake proxy peripheral.
pub struct FakePeripheral {
    pub id: String,
    pub rssi: i16,
    state: Mutex<PeripheralState>,
    closed: watch::Sender<bool>,
    cancel: watch::Sender<u64>,
    notify: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    assembler: Mutex<ProxyAssembler>,
    crypto: MeshCrypto,
    config: MeshConfig,
    fixtures: Arc<Fixtures>,
    sequence: AtomicUsize,
    pub connect_behavior: Mutex<Behavior>,
    pub disconnect_behavior: Mutex<Behavior>,
    pub connects: AtomicUsize,
    pub cancels: AtomicUsize,
    pub disconnects: AtomicUsize,
    pub writes: Mutex<Vec<Vec<u8>>>,
    /// The next write blocks until this receiver sees `true`.
    pub write_gate: Mutex<Option<watch::Receiver<bool>>>,
    /// Skip the secure network beacon on connect (as the Ray 120c does on quick reconnects).
    pub skip_beacon: AtomicBool,
    /// Device-key configuration responder (replies may need segmentation).
    pub configuration: Mutex<Option<ConfigResponder>>,
    /// Segment acknowledgements received.
    pub acks: AtomicUsize,
}

impl FakePeripheral {
    pub fn new(id: &str, config: &MeshConfig, fixtures: Arc<Fixtures>) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            rssi: -50,
            state: Mutex::new(PeripheralState::Disconnected),
            closed: watch::channel(false).0,
            cancel: watch::channel(0).0,
            notify: Mutex::new(None),
            assembler: Mutex::new(ProxyAssembler::new()),
            crypto: MeshCrypto::new(&config.net_key, &config.app_key).unwrap(),
            config: config.clone(),
            fixtures,
            sequence: AtomicUsize::new(1),
            connect_behavior: Mutex::new(Behavior::Normal),
            disconnect_behavior: Mutex::new(Behavior::Normal),
            connects: AtomicUsize::new(0),
            cancels: AtomicUsize::new(0),
            disconnects: AtomicUsize::new(0),
            writes: Mutex::new(Vec::new()),
            write_gate: Mutex::new(None),
            skip_beacon: AtomicBool::new(false),
            configuration: Mutex::new(None),
            acks: AtomicUsize::new(0),
        })
    }

    pub fn advertisement(&self) -> Advertisement {
        let mut data = vec![0u8];
        data.extend(self.crypto.network_id());
        Advertisement {
            id: self.id.clone(),
            rssi: Some(self.rssi),
            local_name: None,
            service_data: vec![(MESH_PROXY_SERVICE, data)],
        }
    }

    /// Emits a remote disconnect.
    pub fn drop_link(&self) {
        *self.state.lock().unwrap() = PeripheralState::Disconnected;
        self.closed.send_replace(true);
    }

    pub fn subscribed(&self) -> bool {
        self.notify
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|tx| !tx.is_closed())
    }

    fn next_sequence(&self) -> u32 {
        self.sequence.fetch_add(1, Ordering::SeqCst) as u32
    }

    fn emit(&self, kind: u8, data: &[u8]) {
        if let Some(tx) = self.notify.lock().unwrap().as_ref() {
            for fragment in proxy_fragments(kind, data, DEFAULT_FRAGMENT_SIZE) {
                let _ = tx.send(fragment);
            }
        }
    }

    fn emit_network(
        &self,
        source: u16,
        destination: u16,
        control: bool,
        transport: Vec<u8>,
        proxy: bool,
    ) {
        let message = NetworkMessage {
            source,
            destination,
            sequence: self.next_sequence(),
            iv: 0,
            control,
            transport,
        };
        let data = self.crypto.network(&message, proxy).unwrap();
        self.emit(if proxy { 2 } else { 0 }, &data);
    }

    fn device_reply(&self, key: &str, source: u16, destination: u16, data: &[u8]) {
        if data.len() <= 11 {
            let sequence = self.next_sequence();
            let lower = self
                .crypto
                .device_access(key, data, sequence, source, destination, 0)
                .unwrap();
            let message = NetworkMessage {
                source,
                destination,
                sequence,
                iv: 0,
                control: false,
                transport: lower,
            };
            let encoded = self.crypto.network(&message, false).unwrap();
            self.emit(0, &encoded);
            return;
        }
        // Segmented access message: SZMIC 0, AKF 0, 12-byte segments.
        let sequence = self.next_sequence();
        let upper = encrypt(
            &decode_hex_key(key).unwrap(),
            &nonce(2, 0, sequence, source, destination, 0),
            data,
            Mic::Small,
        );
        let chunks: Vec<&[u8]> = upper.chunks(12).collect();
        let last = (chunks.len() - 1) as u32;
        let zero = sequence & 8191;
        for (index, chunk) in chunks.iter().enumerate() {
            let header = 0x8000_0000u32 | zero << 10 | (index as u32) << 5 | last;
            let mut lower = header.to_be_bytes().to_vec();
            lower.extend_from_slice(chunk);
            let message = NetworkMessage {
                source,
                destination,
                sequence: if index == 0 {
                    sequence
                } else {
                    self.next_sequence()
                },
                iv: 0,
                control: false,
                transport: lower,
            };
            let encoded = self.crypto.network(&message, false).unwrap();
            self.emit(0, &encoded);
        }
    }

    fn receive(&self, kind: u8, data: &[u8]) {
        match kind {
            2 => {
                let message = self.crypto.read_network(data, 0, true).unwrap();
                let count = match message.transport.first() {
                    Some(0) => 0u16,
                    Some(1) => ((message.transport.len() - 1) / 2) as u16,
                    _ => return,
                };
                let mut reply = vec![3u8, 0];
                reply.extend(count.to_be_bytes());
                self.emit_network(1, 0, true, reply, true);
            }
            0 => {
                let message = self.crypto.read_network(data, 0, false).unwrap();
                let lower = &message.transport;
                if message.control {
                    if lower.first() == Some(&0) {
                        self.acks.fetch_add(1, Ordering::SeqCst);
                    }
                    return;
                }
                if lower[0] & 0x40 != 0 {
                    let access = self
                        .crypto
                        .read_access(&lower[1..], &message, message.sequence, false)
                        .unwrap();
                    assert_eq!(access[0], 0x26, "Telink access opcode");
                    let address = message.destination;
                    if let Some(reply) = self.fixtures.handle(address, &access[1..]).unwrap() {
                        let mut data = vec![0x26];
                        data.extend_from_slice(&reply);
                        let sequence = self.next_sequence();
                        let lower = self
                            .crypto
                            .access(&data, sequence, address, message.source, 0)
                            .unwrap();
                        let reply = NetworkMessage {
                            source: address,
                            destination: message.source,
                            sequence,
                            iv: 0,
                            control: false,
                            transport: lower,
                        };
                        self.emit(0, &self.crypto.network(&reply, false).unwrap());
                    }
                } else {
                    let address = message.destination;
                    let Some(key) = self
                        .config
                        .lights
                        .iter()
                        .find(|light| light.address == address)
                        .and_then(|light| light.device_key.clone())
                    else {
                        return;
                    };
                    let request = self
                        .crypto
                        .read_device_access(&key, &lower[1..], &message, message.sequence, false)
                        .unwrap();
                    let response = self
                        .configuration
                        .lock()
                        .unwrap()
                        .as_mut()
                        .map(|r| r(address, &request));
                    if let Some(Ok(response)) = response {
                        self.device_reply(&key, address, message.source, &response);
                    }
                }
            }
            _ => {}
        }
    }
}

#[async_trait]
impl BlePeripheral for FakePeripheral {
    fn state(&self) -> PeripheralState {
        *self.state.lock().unwrap()
    }
    async fn connect(&self) -> Result<()> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        *self.state.lock().unwrap() = PeripheralState::Connecting;
        let behavior = *self.connect_behavior.lock().unwrap();
        if behavior == Behavior::Hang {
            let mut cancel = self.cancel.subscribe();
            let _ = cancel.changed().await;
            return Err(BleError::msg("connection cancelled"));
        }
        *self.state.lock().unwrap() = PeripheralState::Connected;
        self.closed.send_replace(false);
        *self.assembler.lock().unwrap() = ProxyAssembler::new();
        Ok(())
    }
    fn cancel_connect(&self) {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        *self.state.lock().unwrap() = PeripheralState::Disconnected;
        self.cancel.send_modify(|n| *n += 1);
        self.closed.send_replace(true);
    }
    async fn discover_proxy(&self) -> Result<ProxyCharacteristics> {
        Ok(ProxyCharacteristics {
            supports_write_with_response: true,
        })
    }
    async fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<Vec<u8>>> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.notify.lock().unwrap() = Some(tx);
        if !self.skip_beacon.load(Ordering::SeqCst) {
            self.emit(1, &beacon(&self.config.net_key, 0));
        }
        Ok(rx)
    }
    async fn write(&self, data: &[u8], _without_response: bool) -> Result<()> {
        let gate = self.write_gate.lock().unwrap().take();
        if let Some(mut gate) = gate {
            let _ = gate.wait_for(|open| *open).await;
        }
        self.writes.lock().unwrap().push(data.to_vec());
        let pdu = self.assembler.lock().unwrap().push(data)?;
        if let Some(pdu) = pdu {
            self.receive(pdu.kind, &pdu.data);
        }
        Ok(())
    }
    async fn disconnect(&self) -> Result<()> {
        self.disconnects.fetch_add(1, Ordering::SeqCst);
        let behavior = *self.disconnect_behavior.lock().unwrap();
        match behavior {
            Behavior::Hang => std::future::pending::<()>().await,
            Behavior::Silent => *self.state.lock().unwrap() = PeripheralState::Disconnected,
            Behavior::Normal => self.drop_link(),
        }
        *self.notify.lock().unwrap() = None;
        Ok(())
    }
    async fn disconnected(&self) {
        let mut closed = self.closed.subscribe();
        let _ = closed.wait_for(|closed| *closed).await;
    }
}

/// A fake adapter advertising the configured proxies.
pub struct FakeBle {
    pub proxies: Mutex<Vec<Arc<FakePeripheral>>>,
    pub scans: AtomicUsize,
    pub stops: AtomicUsize,
    pub powered: AtomicBool,
    pub unprovisioned: Mutex<Vec<Advertisement>>,
    scan_tx: Mutex<Option<mpsc::UnboundedSender<Advertisement>>>,
}

impl FakeBle {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            proxies: Mutex::new(Vec::new()),
            scans: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            powered: AtomicBool::new(true),
            unprovisioned: Mutex::new(Vec::new()),
            scan_tx: Mutex::new(None),
        })
    }

    pub fn add(&self, peripheral: Arc<FakePeripheral>) {
        self.proxies.lock().unwrap().push(peripheral);
    }

    pub fn clear(&self) {
        self.proxies.lock().unwrap().clear();
    }
}

#[async_trait]
impl BleAdapter for FakeBle {
    async fn wait_powered_on(&self) -> Result<()> {
        if self.powered.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(BleError::msg("Bluetooth is poweredOff"))
        }
    }
    async fn powered_on(&self) -> bool {
        self.powered.load(Ordering::SeqCst)
    }
    async fn start_scan(&self, service: u16) -> Result<mpsc::UnboundedReceiver<Advertisement>> {
        self.scans.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::unbounded_channel();
        if service == MESH_PROXY_SERVICE {
            for proxy in self.proxies.lock().unwrap().iter() {
                let _ = tx.send(proxy.advertisement());
            }
        } else {
            for advertisement in self.unprovisioned.lock().unwrap().iter() {
                let _ = tx.send(advertisement.clone());
            }
        }
        *self.scan_tx.lock().unwrap() = Some(tx);
        Ok(rx)
    }
    async fn stop_scan(&self) -> Result<()> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        *self.scan_tx.lock().unwrap() = None;
        Ok(())
    }
    async fn peripheral(&self, id: &str) -> Result<Arc<dyn BlePeripheral>> {
        self.proxies
            .lock()
            .unwrap()
            .iter()
            .find(|proxy| proxy.id == id)
            .cloned()
            .map(|proxy| proxy as Arc<dyn BlePeripheral>)
            .ok_or_else(|| BleError::msg("unknown peripheral"))
    }
}
