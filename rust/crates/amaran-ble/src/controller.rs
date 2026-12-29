//! Verified fixture control (port of `VerifiedController` in `controller.ts`).
//!
//! Every lighting change is validated against the fixture model before any
//! traffic, serialized through one bounded queue, sent, and verified by
//! reading the fixture state back. Manual changes hold automatic CCT for 30
//! minutes; automatic CCT skips held, sleeping, overheating and stopped-fan
//! fixtures, and switches off white-only fixtures below their native range.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use futures::stream::{self, StreamExt};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value, json};

use amaran_mesh::capabilities::{capabilities, validate_action};
use amaran_mesh::colors::{SIMULATED_CCT_MAX, SIMULATED_CCT_MIN, color_to_hsi, kelvin_to_hsi_for};
use amaran_mesh::effects::Effect;
use amaran_mesh::effects::{EffectOptions, TRIGGER_EFFECTS, effect_name, effect_packet};
use amaran_mesh::fan::describe_fan;
use amaran_mesh::packets::{Packet, required_in_range};
use amaran_mesh::product::ProductInfo;
use amaran_mesh::telink::{
    FixtureFan, brightness_packet, cct_packet, fan_packet, hsi_packet, parse_fan_mode_value,
    power_packet, validate_fan_rpm,
};
use amaran_mesh::transitions::interpolate_state;
use amaran_mesh::util::js_round;
use amaran_mesh::{FanMode, FanState, FixtureState, LightModel, MeshConfig, MeshLight, Mode};

use crate::SharedConfig;
use crate::clock::{Signal, check, map_bounded, monotonic_ms, now_ms, sleep, try_map_bounded};
use crate::error::{BleError, Result};
use crate::library::{LightingGroup, LocalLibrary, RuntimeUpdate, validate_fan_setting};
use crate::link::{MeshLink, UnprovisionedDevice};
use crate::native_groups::{Inspection, NativeGroups, read_composition};

/// Persists the mesh configuration after a Device-Key import.
pub type PersistMesh = Arc<dyn Fn(&MeshConfig) -> Result<()> + Send + Sync>;

/// JSON action arguments.
pub type Args = Map<String, Value>;
/// Fixture-keyed results in request order.
pub type States<T> = IndexMap<String, T>;

/// `states` in the order of `lights` (reads may happen in another order).
fn in_order<T>(lights: &[MeshLight], mut states: States<T>) -> States<T> {
    let mut ordered = States::new();
    for light in lights {
        if let Some(state) = states.shift_remove(&light.key) {
            ordered.insert(light.key.clone(), state);
        }
    }
    ordered.extend(states);
    ordered
}

const QUEUE_LIMIT: usize = 16;
const QUEUE_EXPIRY_MS: i64 = 45_000;
/// Bounded number of distinct fixtures read/verified concurrently over the BLE proxy.
pub const MESH_PIPELINE_WIDTH: usize = 6;
/// Sentinel timestamp / remaining ms representing a manual override with no expiry.
pub const NO_EXPIRY: i64 = 9_007_199_254_740_991;
pub const DEFAULT_MANUAL_OVERRIDE_MINUTES: f64 = 30.0;
pub const MAX_OVERRIDE_MINUTES: f64 = 525_600.0;
const TINT_EFFECTS: [Effect; 6] = [
    Effect::Paparazzi,
    Effect::Lightning,
    Effect::FaultyBulb,
    Effect::Pulsing,
    Effect::Strobe,
    Effect::Explosion,
];
const SPEED_EFFECTS: [Effect; 3] = [Effect::Lightning, Effect::FaultyBulb, Effect::Pulsing];
const PALETTE_EFFECTS: [Effect; 4] = [Effect::Tv, Effect::Fire, Effect::Fireworks, Effect::CopCar];

/// A numeric argument with JavaScript nullish semantics: absent or `null` is
/// `None`, a non-number is NaN (so range checks fail like `numberInRange`).
fn arg(body: &Args, key: &str) -> Option<f64> {
    match body.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => number.as_f64(),
        Some(_) => Some(f64::NAN),
    }
}

fn range(value: Option<f64>, name: &str, min: f64, max: f64) -> Result<f64> {
    Ok(required_in_range(value, name, min, max)?)
}

fn object(value: Value) -> Args {
    match value {
        Value::Object(map) => map,
        _ => Args::new(),
    }
}

fn insert_some<T: Into<Value>>(body: &mut Args, key: &str, value: Option<T>) {
    if let Some(value) = value {
        body.insert(key.to_owned(), value.into());
    }
}

fn unique<T: Eq + std::hash::Hash>(items: &[T]) -> bool {
    items.iter().collect::<HashSet<_>>().len() == items.len()
}

/// The readback fields a command must produce.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Expected {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleep: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intensity: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<Effect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cct: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gm: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hue: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sat: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub palette: Option<u32>,
}

impl Expected {
    pub fn matches(&self, state: &FixtureState) -> bool {
        fn same<T: PartialEq>(expected: Option<T>, actual: Option<T>) -> bool {
            expected.is_none() || expected == actual
        }
        same(self.sleep, Some(state.sleep))
            && same(self.intensity, Some(state.intensity))
            && same(self.mode, Some(state.mode))
            && same(self.effect, state.effect)
            && same(self.frequency, state.frequency)
            && same(self.cct, state.cct)
            && same(self.gm, state.gm)
            && same(self.hue, state.hue)
            && same(self.sat, state.sat)
            && same(self.speed, state.speed)
            && same(self.trigger, state.trigger)
            && same(self.palette, state.palette)
    }

    /// `{...state, ...expected}`.
    fn apply_to(&self, state: &mut FixtureState) {
        if let Some(v) = self.sleep {
            state.sleep = v;
        }
        if let Some(v) = self.intensity {
            state.intensity = v;
        }
        if let Some(v) = self.mode {
            state.mode = v;
        }
        macro_rules! copy {
            ($($field:ident),*) => {$(if self.$field.is_some() { state.$field = self.$field; })*};
        }
        copy!(
            effect, frequency, cct, gm, hue, sat, speed, trigger, palette
        );
    }
}

#[derive(Debug, Clone)]
struct Prepared {
    light: MeshLight,
    payload: Packet,
    expected: Expected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriggerRequest {
    pub sent: bool,
    pub event_confirmed: bool,
}

const TRIGGER_SENT: TriggerRequest = TriggerRequest {
    sent: true,
    event_confirmed: false,
};

/// A single-fixture command result.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandState {
    #[serde(flatten)]
    pub state: FixtureState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_request: Option<TriggerRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Delivery {
    MeshBroadcast,
    NativeGroup,
    BatchedUnicast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchOptions {
    pub broadcast: bool,
    pub group_address: Option<u16>,
    pub persist_steady: bool,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            broadcast: false,
            group_address: None,
            persist_steady: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchResult {
    pub delivery: Delivery,
    pub states: States<FixtureState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_request: Option<TriggerRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkipReason {
    Disconnected,
    ManualOverride,
    LightOff,
    ThermalProtection,
    StoppedCooling,
}

/// Outcome of disconnecting (marking away) a fixture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisconnectResult {
    pub key: String,
    pub name: String,
    pub disconnected: bool,
}

/// Outcome of reconnecting a previously disconnected fixture.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconnectResult {
    pub key: String,
    pub name: String,
    pub disconnected: bool,
    pub verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<FixtureState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    Cct,
    Hsi,
    Off,
}

/// Outcome of an automatic (circadian) CCT request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutomaticResult {
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<SkipReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<Strategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<FixtureState>,
}

impl AutomaticResult {
    fn skipped(reason: SkipReason) -> Self {
        Self {
            skipped: true,
            reason: Some(reason),
            strategy: None,
            state: None,
        }
    }
    fn applied(strategy: Strategy, state: FixtureState) -> Self {
        Self {
            skipped: false,
            reason: None,
            strategy: Some(strategy),
            state: Some(state),
        }
    }
}

/// One target entry in a batched `POST /auto-cct` request.
#[derive(Debug, Clone)]
pub struct AutomaticTarget {
    pub key: String,
    pub kelvin: f64,
    pub brightness: Option<f64>,
    pub gm: Option<f64>,
}

/// Per-fixture outcome in a batched `POST /auto-cct` response.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum AutomaticBatchItem {
    Outcome(AutomaticResult),
    Error { error: String },
}

impl AutomaticBatchItem {
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Outcome(result) if !result.skipped)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeAction {
    Inspect,
    Enable,
    Sync,
    Disable,
    Add,
    Remove,
}

/// Result of [`VerifiedController::native_group`].
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum NativeResult {
    Inspection(Vec<Inspection>),
    Group(LightingGroup),
}

fn is_proxy_write_timeout(error: &BleError) -> bool {
    matches!(error, BleError::Deadline { label } if label == "BLE write")
}

fn thermal(light: &MeshLight) -> BleError {
    BleError::Thermal(format!(
        "{}: Thermal protection is active; allow the fixture to cool. No fan or light restart was attempted.",
        light.name
    ))
}

fn stopped_fan(mode: FanMode, rpm: Option<u32>) -> bool {
    mode == FanMode::Off || (mode == FanMode::Manual && rpm == Some(0))
}

fn fan_mode_code(state: &FanState, mode: FanMode) -> bool {
    state.mode == mode.code()
}

struct LightIndex {
    by_key: HashMap<String, usize>,
    ptr: usize,
    len: usize,
}

impl LightIndex {
    fn build(lights: &[MeshLight]) -> Self {
        let mut by_key = HashMap::with_capacity(lights.len());
        for (idx, light) in lights.iter().enumerate() {
            by_key.entry(light.key.clone()).or_insert(idx);
        }
        Self {
            by_key,
            ptr: lights.as_ptr() as usize,
            len: lights.len(),
        }
    }

    fn matches(&self, lights: &[MeshLight]) -> bool {
        self.ptr == lights.as_ptr() as usize && self.len == lights.len()
    }
}

fn model_bit(model: LightModel) -> u8 {
    match model {
        LightModel::Amaran200x => 1 << 0,
        LightModel::Amaran200xS => 1 << 1,
        LightModel::Amaran150c => 1 << 2,
        LightModel::AmaranRay120c => 1 << 3,
    }
}

struct Inner {
    config: SharedConfig,
    lights_index: RwLock<LightIndex>,
    link: Arc<dyn MeshLink>,
    history: Option<Arc<LocalLibrary>>,
    queue: tokio::sync::Mutex<()>,
    queued: AtomicUsize,
    stopping: AtomicBool,
    epoch: AtomicU64,
    steady: Mutex<HashMap<String, FixtureState>>,
    overrides: Mutex<HashMap<String, i64>>,
    default_manual_override_minutes: Mutex<Option<f64>>,
    automatic_off: Mutex<HashSet<String>>,
    disconnected: Mutex<HashSet<String>>,
    health_generation: AtomicU64,
    reach: Mutex<Reachability>,
}

/// How long a reply from another fixture proves that the current proxy relays.
/// Longer than the circadian cycle, since fixtures that are still powered may
/// only be heard once a cycle while silent ones time out.
const PROXY_PROVEN_MS: i64 = 300_000;
/// Minimum gap between reconnects forced by a fixture's silence.
const FORCED_GAP_MS: i64 = 60_000;
/// Cooldown for a fixture that stopped answering: doubles per miss, capped.
const SILENT_MIN_MS: i64 = 60_000;
const SILENT_MAX_MS: i64 = 120_000;

/// Tells a silent fixture (switched off at the wall, out of range) apart from
/// a broken proxy connection, so one dead fixture does not make the daemon
/// tear down the connection that every other fixture depends on.
#[derive(Default)]
struct Reachability {
    /// When each fixture last answered.
    heard_at: HashMap<u16, i64>,
    /// Fixtures that stopped answering: (cooldown end, consecutive misses).
    silent: HashMap<u16, (i64, u32)>,
    /// When a fixture's silence last replaced the proxy connection.
    forced_at: Option<i64>,
}

impl Reachability {
    fn heard(&mut self, address: u16, now: i64) {
        self.heard_at.insert(address, now);
        self.silent.remove(&address);
    }

    /// Records a miss. Misses during a cooldown do not extend it; a miss on the
    /// first attempt after it ends doubles the next one.
    fn missed(&mut self, address: u16, now: i64) {
        if self
            .silent
            .get(&address)
            .is_some_and(|(until, _)| now < *until)
        {
            return;
        }
        let misses = self.silent.get(&address).map_or(0, |(_, misses)| *misses) + 1;
        let cooldown = (SILENT_MIN_MS << (misses - 1).min(4)).min(SILENT_MAX_MS);
        self.silent.insert(address, (now + cooldown, misses));
    }

    /// A new proxy connection: replies through the previous one prove nothing
    /// about it. Cooldowns describe fixtures, not proxies, so they stay.
    fn connected(&mut self) {
        self.heard_at.clear();
    }

    fn forced(&mut self, now: i64) {
        self.forced_at = Some(now);
    }

    /// Whether a failure to reach `address` justifies replacing the proxy
    /// connection: not when another fixture answered recently (the proxy
    /// relays), not while `address` is cooling down after earlier misses, and
    /// at most once a minute, so the fixtures still powered get a chance to
    /// answer on the new connection before another one is tried.
    fn may_reconnect_for(&self, address: u16, now: i64) -> bool {
        if self
            .forced_at
            .is_some_and(|forced| now - forced < FORCED_GAP_MS)
        {
            return false;
        }
        let proven = self
            .heard_at
            .iter()
            .any(|(other, heard)| *other != address && now - heard < PROXY_PROVEN_MS);
        let cooling = self
            .silent
            .get(&address)
            .is_some_and(|(until, _)| now < *until);
        !proven && !cooling
    }
}

/// The verified controller. Cheap to clone; clones share one queue.
#[derive(Clone)]
pub struct VerifiedController {
    inner: Arc<Inner>,
}

struct QueueSlot(Arc<Inner>);
impl Drop for QueueSlot {
    fn drop(&mut self) {
        self.0.queued.fetch_sub(1, Ordering::SeqCst);
    }
}

impl VerifiedController {
    pub fn new(
        config: SharedConfig,
        link: Arc<dyn MeshLink>,
        history: Option<Arc<LocalLibrary>>,
    ) -> Self {
        let lights_index = {
            let cfg = config.read().unwrap();
            LightIndex::build(&cfg.lights)
        };
        Self {
            inner: Arc::new(Inner {
                config,
                lights_index: RwLock::new(lights_index),
                link,
                history,
                queue: tokio::sync::Mutex::new(()),
                queued: AtomicUsize::new(0),
                stopping: AtomicBool::new(false),
                epoch: AtomicU64::new(0),
                steady: Mutex::new(HashMap::new()),
                overrides: Mutex::new(HashMap::new()),
                default_manual_override_minutes: Mutex::new(Some(DEFAULT_MANUAL_OVERRIDE_MINUTES)),
                automatic_off: Mutex::new(HashSet::new()),
                disconnected: Mutex::new(HashSet::new()),
                health_generation: AtomicU64::new(1),
                reach: Mutex::new(Reachability::default()),
            }),
        }
    }

    pub fn link(&self) -> &Arc<dyn MeshLink> {
        &self.inner.link
    }

    /// Monotonic counter incremented on mesh config or fixture disconnect changes.
    pub fn health_generation(&self) -> u64 {
        self.inner.health_generation.load(Ordering::Acquire)
    }

    /// A snapshot of the mesh configuration.
    pub fn config(&self) -> MeshConfig {
        self.inner.config.read().unwrap().clone()
    }

    pub fn light_keys(&self) -> Vec<String> {
        self.inner
            .config
            .read()
            .unwrap()
            .lights
            .iter()
            .map(|light| light.key.clone())
            .collect()
    }

    fn sync_light_index(&self, lights: &[MeshLight]) {
        if self.inner.lights_index.read().unwrap().matches(lights) {
            return;
        }
        let mut index = self.inner.lights_index.write().unwrap();
        if !index.matches(lights) {
            *index = LightIndex::build(lights);
        }
    }

    fn rebuild_light_index(&self) {
        let cfg = self.inner.config.read().unwrap();
        *self.inner.lights_index.write().unwrap() = LightIndex::build(&cfg.lights);
    }

    pub fn light(&self, key: &str) -> Result<MeshLight> {
        let cfg = self.inner.config.read().unwrap();
        self.sync_light_index(&cfg.lights);
        let index = self.inner.lights_index.read().unwrap();
        if let Some(&pos) = index.by_key.get(key)
            && let Some(light) = cfg.lights.get(pos)
            && light.key == key
        {
            return Ok(light.clone());
        }
        drop(index);
        // Handle rare in-place replacement with identical backing pointer & length.
        let mut index = self.inner.lights_index.write().unwrap();
        *index = LightIndex::build(&cfg.lights);
        index
            .by_key
            .get(key)
            .and_then(|&pos| cfg.lights.get(pos))
            .cloned()
            .ok_or_else(|| BleError::msg(format!("Unknown fixture: {key}")))
    }

    fn lights(&self, keys: &[String]) -> Result<Vec<MeshLight>> {
        let cfg = self.inner.config.read().unwrap();
        self.sync_light_index(&cfg.lights);
        let mut index = self.inner.lights_index.read().unwrap();
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(&pos) = index.by_key.get(key.as_str())
                && let Some(light) = cfg.lights.get(pos)
                && light.key == *key
            {
                out.push(light.clone());
                continue;
            }
            drop(index);
            let mut writer = self.inner.lights_index.write().unwrap();
            *writer = LightIndex::build(&cfg.lights);
            drop(writer);
            index = self.inner.lights_index.read().unwrap();
            let light = index
                .by_key
                .get(key.as_str())
                .and_then(|&pos| cfg.lights.get(pos))
                .ok_or_else(|| BleError::msg(format!("Unknown fixture: {key}")))?;
            out.push(light.clone());
        }
        Ok(out)
    }

    /// Validates unique, known targets and per-model action arguments in `keys` order
    /// without cloning `MeshLight` values or repeating `validate_action` for already-validated models.
    pub fn validate_manual_targets(
        &self,
        keys: &[String],
        action: &str,
        args: &Args,
    ) -> Result<()> {
        if keys.is_empty() {
            return Err(BleError::msg(
                "Manual control requires unique, nonempty targets",
            ));
        }
        if keys.len() > 1 {
            let mut unique: HashSet<&str> = HashSet::with_capacity(keys.len());
            for key in keys {
                if !unique.insert(key.as_str()) {
                    return Err(BleError::msg(
                        "Manual control requires unique, nonempty targets",
                    ));
                }
            }
        }
        let cfg = self.inner.config.read().unwrap();
        self.sync_light_index(&cfg.lights);
        let mut index = self.inner.lights_index.read().unwrap();
        let mut validated_models: u8 = 0;
        let mut rebuilt = false;
        for key in keys {
            let light = match index
                .by_key
                .get(key.as_str())
                .and_then(|&pos| cfg.lights.get(pos))
                .filter(|light| light.key == *key)
            {
                Some(light) => light,
                None if !rebuilt => {
                    drop(index);
                    let mut writer = self.inner.lights_index.write().unwrap();
                    *writer = LightIndex::build(&cfg.lights);
                    drop(writer);
                    rebuilt = true;
                    index = self.inner.lights_index.read().unwrap();
                    index
                        .by_key
                        .get(key.as_str())
                        .and_then(|&pos| cfg.lights.get(pos))
                        .ok_or_else(|| BleError::msg(format!("Unknown fixture {key}")))?
                }
                None => return Err(BleError::msg(format!("Unknown fixture {key}"))),
            };
            let bit = model_bit(light.model);
            if validated_models & bit == 0 {
                validate_action(light, action, args)?;
                validated_models |= bit;
            }
        }
        Ok(())
    }

    pub fn is_disconnected(&self, key: &str) -> bool {
        match &self.inner.history {
            Some(history) => history.is_disconnected(key),
            None => self.inner.disconnected.lock().unwrap().contains(key),
        }
    }

    fn set_disconnected(&self, key: &str, disconnected: bool) -> Result<()> {
        {
            let mut set = self.inner.disconnected.lock().unwrap();
            if disconnected {
                set.insert(key.to_owned());
            } else {
                set.remove(key);
            }
        }
        if let Some(history) = &self.inner.history {
            history.set_disconnected(key, disconnected)?;
        }
        self.inner.health_generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn connected_light_keys(&self) -> Vec<String> {
        self.light_keys()
            .into_iter()
            .filter(|key| !self.is_disconnected(key))
            .collect()
    }

    pub fn disconnected_light_keys(&self) -> Vec<String> {
        self.light_keys()
            .into_iter()
            .filter(|key| self.is_disconnected(key))
            .collect()
    }

    fn ensure_connected(&self, light: &MeshLight) -> Result<()> {
        if self.is_disconnected(&light.key) {
            return Err(BleError::msg(format!(
                "{} ({}) is marked disconnected (away); reconnect it first",
                light.name, light.key
            )));
        }
        Ok(())
    }

    fn connected_lights(&self, keys: &[String]) -> Result<Vec<MeshLight>> {
        let lights = self.lights(keys)?;
        for light in &lights {
            self.ensure_connected(light)?;
        }
        Ok(lights)
    }

    fn clear_reach(&self, address: u16) {
        let mut reach = self.inner.reach.lock().unwrap();
        reach.silent.remove(&address);
        reach.heard_at.remove(&address);
    }

    /// Marks a fixture disconnected ("away") so polling, circadian and bulk
    /// commands skip it without generating BLE timeouts. Does not touch BLE.
    pub fn disconnect_light(&self, key: &str) -> Result<DisconnectResult> {
        let light = self.light(key)?;
        self.clear_reach(light.address);
        self.set_disconnected(&light.key, true)?;
        Ok(DisconnectResult {
            key: light.key,
            name: light.name,
            disconnected: true,
        })
    }

    /// Reconnects a fixture. Unless `force` is set, verifies that the fixture
    /// responds to a live BLE state readback before clearing its disconnected
    /// flag.
    pub async fn reconnect_light(
        &self,
        key: &str,
        force: bool,
        signal: Option<Signal>,
    ) -> Result<ReconnectResult> {
        let light = self.light(key)?;
        self.clear_reach(light.address);
        if force {
            self.set_disconnected(&light.key, false)?;
            return Ok(ReconnectResult {
                key: light.key,
                name: light.name,
                disconnected: false,
                verified: false,
                state: None,
            });
        }
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let state = this
                .read_state(light.address, task_signal.as_ref())
                .await
                .map_err(|error| {
                    if error.is_unavailable() {
                        error
                    } else {
                        BleError::msg(format!(
                            "Could not reach {} ({}) over BLE ({error}); make sure it is powered on and in range, or reconnect with --force",
                            light.name, light.key
                        ))
                    }
                })?;
            this.set_disconnected(&light.key, false)?;
            Ok(ReconnectResult {
                key: light.key,
                name: light.name,
                disconnected: false,
                verified: true,
                state: Some(state),
            })
        })
        .await
    }

    // ----- override and automatic-off bookkeeping -----

    fn stored_override(&self, key: &str) -> i64 {
        self.inner
            .history
            .as_ref()
            .and_then(|history| history.get_override(key))
            .or_else(|| self.inner.overrides.lock().unwrap().get(key).copied())
            .unwrap_or(0)
    }

    /// Default manual override hold in minutes (`None` = no expiry).
    pub fn manual_override_minutes(&self) -> Option<f64> {
        *self.inner.default_manual_override_minutes.lock().unwrap()
    }

    /// Sets the default manual override hold in minutes (`None` = no expiry).
    pub fn set_manual_override_minutes(&self, minutes: Option<f64>) -> Result<()> {
        if let Some(m) = minutes {
            range(
                Some(m),
                "manual override minutes",
                0.0,
                MAX_OVERRIDE_MINUTES,
            )?;
        }
        *self.inner.default_manual_override_minutes.lock().unwrap() = minutes;
        Ok(())
    }

    fn hold_manual(&self, keys: &[String]) -> Result<()> {
        self.hold(keys, self.manual_override_minutes(), false, true)
    }

    fn hold(
        &self,
        keys: &[String],
        minutes: Option<f64>,
        replace: bool,
        clear_automatic_off: bool,
    ) -> Result<()> {
        self.hold_with_steady(keys, minutes, replace, clear_automatic_off, IndexMap::new())
    }

    fn hold_with_steady(
        &self,
        keys: &[String],
        minutes: Option<f64>,
        replace: bool,
        clear_automatic_off: bool,
        steady: IndexMap<String, FixtureState>,
    ) -> Result<()> {
        let now = now_ms();
        let duration_ms = match minutes {
            None | Some(0.0) => 0,
            Some(m) => (m * 60_000.0).round() as i64,
        };
        let until = match minutes {
            None => NO_EXPIRY,
            Some(0.0) => 0,
            Some(_) => now + duration_ms,
        };
        let quantize_gap = if !replace && duration_ms > 0 {
            60_000i64.min(duration_ms / 4)
        } else {
            0
        };
        let mut patch = RuntimeUpdate::default();
        if !steady.is_empty() {
            patch.steady = steady.clone();
        }
        if clear_automatic_off {
            for key in keys {
                if self.is_automatic_off(key) {
                    patch.automatic_off.insert(key.clone(), false);
                }
            }
        }
        let mut next_overrides = IndexMap::with_capacity(keys.len());
        {
            let overrides = self.inner.overrides.lock().unwrap();
            for key in keys {
                let stored = self
                    .inner
                    .history
                    .as_ref()
                    .and_then(|history| history.get_override(key));
                let current = stored.or_else(|| overrides.get(key).copied()).unwrap_or(0);
                let expires = if replace {
                    until
                } else if minutes.is_none() {
                    NO_EXPIRY
                } else if duration_ms == 0 {
                    current
                } else if current == 0
                    || current < now
                    || until.saturating_sub(current) >= quantize_gap
                {
                    until.max(current)
                } else {
                    current
                };
                if replace || stored != Some(expires) {
                    patch.overrides.insert(key.clone(), expires);
                }
                next_overrides.insert(key.clone(), expires);
            }
        }
        if !patch.is_empty()
            && let Some(history) = &self.inner.history
        {
            history.update_runtime(patch)?;
        }
        if !steady.is_empty() {
            let mut steady_map = self.inner.steady.lock().unwrap();
            for (key, state) in steady {
                steady_map.insert(key, state);
            }
        }
        if clear_automatic_off {
            let mut auto_off = self.inner.automatic_off.lock().unwrap();
            for key in keys {
                auto_off.remove(key);
            }
        }
        {
            let mut overrides = self.inner.overrides.lock().unwrap();
            for (key, expires) in next_overrides {
                overrides.insert(key, expires);
            }
        }
        Ok(())
    }

    fn commit_runtime_batch(
        &self,
        steady: IndexMap<String, FixtureState>,
        automatic_off: IndexMap<String, bool>,
    ) -> Result<()> {
        if steady.is_empty() && automatic_off.is_empty() {
            return Ok(());
        }
        if let Some(history) = &self.inner.history {
            let patch = RuntimeUpdate {
                steady: steady.clone(),
                automatic_off: automatic_off.clone(),
                ..RuntimeUpdate::default()
            };
            history.update_runtime(patch)?;
        }
        if !steady.is_empty() {
            let mut steady_map = self.inner.steady.lock().unwrap();
            for (key, state) in steady {
                steady_map.insert(key, state);
            }
        }
        if !automatic_off.is_empty() {
            let mut set = self.inner.automatic_off.lock().unwrap();
            for (key, off) in automatic_off {
                if off {
                    set.insert(key);
                } else {
                    set.remove(&key);
                }
            }
        }
        Ok(())
    }

    fn persist_steady_batch(&self, steady: IndexMap<String, FixtureState>) -> Result<()> {
        if steady.is_empty() {
            return Ok(());
        }
        let next_steady = steady.clone();
        if let Some(history) = &self.inner.history {
            history.save_steady_batch(steady)?;
        }
        let mut steady_map = self.inner.steady.lock().unwrap();
        for (key, state) in next_steady {
            steady_map.insert(key, state);
        }
        Ok(())
    }

    fn is_automatic_off(&self, key: &str) -> bool {
        match &self.inner.history {
            Some(history) => history.get_automatic_off(key),
            None => self.inner.automatic_off.lock().unwrap().contains(key),
        }
    }

    fn set_automatic_off(&self, key: &str, off: bool) -> Result<()> {
        if self.is_automatic_off(key) == off {
            return Ok(());
        }
        if let Some(history) = &self.inner.history {
            history.set_automatic_off(key, off)?;
        }
        let mut set = self.inner.automatic_off.lock().unwrap();
        if off {
            set.insert(key.to_owned());
        } else {
            set.remove(key);
        }
        Ok(())
    }

    fn steady_state(&self, key: &str) -> Option<FixtureState> {
        self.inner
            .steady
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .or_else(|| {
                self.inner
                    .history
                    .as_ref()
                    .and_then(|history| history.get_steady(key))
            })
    }

    /// Remaining manual hold per fixture, in milliseconds (`NO_EXPIRY` = no expiry).
    pub fn override_status(&self, keys: &[String]) -> Result<States<i64>> {
        self.lights(keys)?;
        let now = now_ms();
        Ok(keys
            .iter()
            .map(|key| {
                let stored = self.stored_override(key);
                let remaining = if stored >= NO_EXPIRY {
                    NO_EXPIRY
                } else {
                    (stored - now).max(0)
                };
                (key.clone(), remaining)
            })
            .collect())
    }

    /// Holds (with `Some(0.0)` releasing, `None` holding with no expiry) automatic control.
    pub async fn override_hold(
        &self,
        keys: Vec<String>,
        minutes: Option<f64>,
        signal: Option<Signal>,
    ) -> Result<States<i64>> {
        if keys.is_empty() {
            return Err(BleError::msg("Override requires targets"));
        }
        self.lights(&keys)?;
        if let Some(m) = minutes {
            range(Some(m), "override minutes", 0.0, MAX_OVERRIDE_MINUTES)?;
        }
        self.serialize(signal, move |this| async move {
            this.hold(&keys, minutes, true, false)?;
            this.override_status(&keys)
        })
        .await
    }

    /// Restores per-fixture manual overrides in a single serialized operation and
    /// at most one disk commit.
    pub async fn restore_overrides(
        &self,
        overrides: States<Option<f64>>,
        signal: Option<Signal>,
    ) -> Result<States<i64>> {
        if overrides.is_empty() {
            return Err(BleError::msg("Override requires targets"));
        }
        let keys: Vec<String> = overrides.keys().cloned().collect();
        self.lights(&keys)?;
        for minutes in overrides.values().flatten() {
            range(
                Some(*minutes),
                "override minutes",
                0.0,
                MAX_OVERRIDE_MINUTES,
            )?;
        }
        self.serialize(signal, move |this| async move {
            let now = now_ms();
            let mut patch = RuntimeUpdate::default();
            for (key, minutes) in overrides {
                let expires = match minutes {
                    None => NO_EXPIRY,
                    Some(0.0) => 0,
                    Some(m) => now + (m * 60_000.0).round() as i64,
                };
                patch.overrides.insert(key, expires);
            }
            let next_overrides = patch.overrides.clone();
            if let Some(history) = &this.inner.history {
                history.update_runtime(patch)?;
            }
            {
                let mut map = this.inner.overrides.lock().unwrap();
                for (key, expires) in next_overrides {
                    map.insert(key, expires);
                }
            }
            this.override_status(&keys)
        })
        .await
    }

    pub async fn reserve_control(
        &self,
        keys: Vec<String>,
        minutes: f64,
        signal: Option<Signal>,
    ) -> Result<()> {
        if keys.is_empty() {
            return Err(BleError::msg("Control reservation requires targets"));
        }
        self.lights(&keys)?;
        range(
            Some(minutes),
            "control reservation minutes",
            1.0,
            MAX_OVERRIDE_MINUTES,
        )?;
        self.serialize(signal, move |this| async move {
            this.hold(&keys, Some(minutes), false, true)
        })
        .await
    }

    // ----- queue -----

    async fn serialize_explicit<T, F, Fut>(&self, signal: Option<Signal>, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(VerifiedController) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        if !self.inner.stopping.load(Ordering::SeqCst) {
            self.inner.link.wake();
        }
        self.serialize(signal, work).await
    }

    async fn serialize<T, F, Fut>(&self, signal: Option<Signal>, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(VerifiedController) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let inner = &self.inner;
        if inner.stopping.load(Ordering::SeqCst) {
            return Err(BleError::msg("BLE daemon is stopping"));
        }
        if let Some(status) = inner.link.connection_status() {
            let remaining = crate::transport::retry_remaining(status.next_retry_at);
            if status.reset_required || remaining > 0 {
                return Err(BleError::unavailable(
                    status
                        .last_error
                        .unwrap_or_else(|| "Bluetooth is offline".into()),
                    remaining as u64,
                ));
            }
        }
        if inner.queued.load(Ordering::SeqCst) >= QUEUE_LIMIT {
            return Err(BleError::msg("BLE command queue is full"));
        }
        let expires = monotonic_ms() + QUEUE_EXPIRY_MS;
        let epoch = inner.epoch.load(Ordering::SeqCst);
        inner.queued.fetch_add(1, Ordering::SeqCst);
        let slot = QueueSlot(inner.clone());
        let this = self.clone();
        let task = tokio::spawn(async move {
            let _slot = slot;
            let _turn = this.inner.queue.lock().await;
            if this.inner.stopping.load(Ordering::SeqCst) || monotonic_ms() > expires {
                return Err(BleError::msg("BLE command expired before execution"));
            }
            if epoch != this.inner.epoch.load(Ordering::SeqCst) {
                return Err(BleError::unavailable(
                    "BLE connection changed; submit a new request instead of replaying queued commands",
                    0,
                ));
            }
            check(signal.as_ref())?;
            let result = work(this.clone()).await;
            if let Err(error) = &result
                && (error.is_unavailable() || !this.inner.link.ready())
            {
                this.inner.epoch.fetch_add(1, Ordering::SeqCst);
            }
            result
        });
        task.await
            .unwrap_or_else(|error| Err(BleError::msg(format!("BLE command failed: {error}"))))
    }

    /// Rejects new work, drains the queue and disconnects.
    pub async fn stop(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        drop(self.inner.queue.lock().await);
        self.inner.link.disconnect().await;
    }

    // ----- telemetry -----

    fn heard(&self, address: u16) {
        self.inner
            .reach
            .lock()
            .unwrap()
            .heard(address, monotonic_ms());
    }

    fn missed(&self, address: u16) {
        self.inner
            .reach
            .lock()
            .unwrap()
            .missed(address, monotonic_ms());
    }

    /// `lights` in the order to read them: those that answered most recently
    /// first, never-silent before previously-silent, and those cooling down
    /// after a miss last. Reading a fixture that answers first proves the proxy
    /// before a silent one can time out.
    fn by_reach(&self, lights: &[MeshLight]) -> Vec<MeshLight> {
        let now = monotonic_ms();
        let reach = self.inner.reach.lock().unwrap();
        let mut ordered = lights.to_vec();
        ordered.sort_by_key(|light| {
            let cooling = reach
                .silent
                .get(&light.address)
                .is_some_and(|(until, _)| now < *until);
            let was_silent = reach.silent.contains_key(&light.address);
            let heard = reach.heard_at.get(&light.address).copied();
            (cooling, was_silent, std::cmp::Reverse(heard))
        });
        ordered
    }

    /// Orders fixture keys by reachability: reachable first, cooling-down
    /// silent fixtures last. Unknown keys are appended at the end.
    pub fn order_keys(&self, keys: &[String]) -> Vec<String> {
        let config = self.config();
        let by_key: HashMap<&str, &MeshLight> = config
            .lights
            .iter()
            .map(|light| (light.key.as_str(), light))
            .collect();
        let mut known = Vec::new();
        let mut unknown = Vec::new();
        for key in keys {
            if let Some(light) = by_key.get(key.as_str()) {
                known.push((*light).clone());
            } else {
                unknown.push(key.clone());
            }
        }
        let mut ordered: Vec<String> = self
            .by_reach(&known)
            .into_iter()
            .map(|light| light.key)
            .collect();
        ordered.extend(unknown);
        ordered
    }

    /// Whether a fixture is currently in silent-fixture cooldown after earlier misses.
    pub fn is_cooling(&self, key: &str) -> bool {
        self.light(key)
            .is_ok_and(|light| self.cooling(light.address))
    }

    /// Whether a fixture previously went silent and has not answered since.
    pub fn was_silent_key(&self, key: &str) -> bool {
        self.light(key)
            .is_ok_and(|light| self.was_silent(light.address))
    }

    fn cooling(&self, address: u16) -> bool {
        let now = monotonic_ms();
        self.inner
            .reach
            .lock()
            .unwrap()
            .silent
            .get(&address)
            .is_some_and(|(until, _)| now < *until)
    }

    fn was_silent(&self, address: u16) -> bool {
        self.inner
            .reach
            .lock()
            .unwrap()
            .silent
            .contains_key(&address)
    }

    fn may_reconnect_for(&self, address: u16) -> bool {
        self.inner
            .reach
            .lock()
            .unwrap()
            .may_reconnect_for(address, monotonic_ms())
    }

    async fn telemetry<T, F, Fut>(
        &self,
        address: u16,
        signal: Option<&Signal>,
        read: F,
    ) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let link = &self.inner.link;
        // A fixture cooling down after a miss gets a single attempt, so a few
        // fixtures without power don't hold up reads of the ones that answer.
        let attempts = if self.cooling(address) { 1 } else { 3 };
        for attempt in 0..attempts {
            check(signal)?;
            if !link.ready() {
                link.connect().await.map_err(|error| match error {
                    BleError::Unavailable { .. } => error,
                    other => BleError::unavailable(other.to_string(), 0),
                })?;
                self.inner.reach.lock().unwrap().connected();
            }
            let result = match check(signal) {
                Ok(()) => read().await,
                Err(error) => Err(error),
            };
            match result {
                Ok(value) => {
                    self.heard(address);
                    return Ok(value);
                }
                Err(error) => {
                    if signal.is_some_and(Signal::is_aborted) {
                        return Err(error);
                    }
                    let proxy_write_timeout = is_proxy_write_timeout(&error);
                    if attempt + 1 == attempts {
                        if !proxy_write_timeout {
                            self.missed(address);
                        }
                        return Err(error);
                    }
                    if attempt == 0 && link.ready() {
                        eprintln!("BLE telemetry read failed; retrying current proxy: {error}");
                        sleep(200, None).await?;
                    } else if link.ready()
                        && !proxy_write_timeout
                        && !self.may_reconnect_for(address)
                    {
                        // The proxy relays for other fixtures; this one is silent.
                        self.missed(address);
                        return Err(error);
                    } else {
                        eprintln!("BLE telemetry retry failed; reconnecting: {error}");
                        if link.ready() && !proxy_write_timeout {
                            self.inner.reach.lock().unwrap().forced(monotonic_ms());
                        }
                        link.disconnect().await;
                    }
                }
            }
        }
        Err(BleError::msg("BLE telemetry retries exhausted"))
    }

    async fn read_state(&self, address: u16, signal: Option<&Signal>) -> Result<FixtureState> {
        let link = self.inner.link.clone();
        self.telemetry(address, signal, || link.read_state(address))
            .await
    }

    async fn read_fan(&self, address: u16, signal: Option<&Signal>) -> Result<FanState> {
        let link = self.inner.link.clone();
        self.telemetry(address, signal, || async {
            Ok(describe_fan(&link.read_fan(address).await?))
        })
        .await
    }

    async fn ensure_link_ready(&self) -> Result<()> {
        let link = &self.inner.link;
        if !link.ready() {
            link.connect().await.map_err(|error| match error {
                BleError::Unavailable { .. } => error,
                other => BleError::unavailable(other.to_string(), 0),
            })?;
            self.inner.reach.lock().unwrap().connected();
        }
        Ok(())
    }

    async fn probe_once<T, F, Fut>(
        &self,
        address: u16,
        timeout_ms: u64,
        signal: Option<&Signal>,
        read: F,
        record_reach: bool,
    ) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        check(signal)?;
        self.ensure_link_ready().await?;
        check(signal)?;
        match crate::clock::deadline(read(), timeout_ms, "Fixture readback").await {
            Ok(value) => {
                if record_reach {
                    self.heard(address);
                }
                Ok(value)
            }
            Err(error) => {
                if record_reach
                    && !signal.is_some_and(Signal::is_aborted)
                    && !error.is_unavailable()
                    && !is_proxy_write_timeout(&error)
                {
                    self.missed(address);
                }
                Err(error)
            }
        }
    }

    /// Best-effort readback for an explicit dashboard status request: wakes
    /// offline backoff when eligible, reads reachable fixtures first in bounded
    /// pipelined chunks (yielding the BLE queue between chunks so user commands
    /// preempt promptly), skips silent fixtures that are cooling down once at
    /// least one fixture answered, and succeeds as long as at least one fixture
    /// responds.
    pub async fn dashboard_snapshot(
        &self,
        keys: Option<Vec<String>>,
        signal: Option<Signal>,
    ) -> Result<(States<FixtureState>, States<FanState>)> {
        self.dashboard_snapshot_inner(keys, signal, true).await
    }

    /// Background-monitor variant of [`Self::dashboard_snapshot`] that preserves
    /// exponential offline backoff without waking the link.
    pub async fn dashboard_snapshot_background(
        &self,
        keys: Option<Vec<String>>,
        signal: Option<Signal>,
    ) -> Result<(States<FixtureState>, States<FanState>)> {
        self.dashboard_snapshot_inner(keys, signal, false).await
    }

    async fn dashboard_snapshot_inner(
        &self,
        keys: Option<Vec<String>>,
        signal: Option<Signal>,
        wake: bool,
    ) -> Result<(States<FixtureState>, States<FanState>)> {
        enum ChunkOutcome {
            Ok(Box<(MeshLight, FixtureState, Option<FanState>)>),
            Miss(BleError),
            WriteTimeout(BleError),
            Fatal(BleError),
        }

        let keys = keys.unwrap_or_else(|| self.connected_light_keys());
        if keys.is_empty() || !unique(&keys) {
            return Err(BleError::msg("Snapshot requires unique, nonempty targets"));
        }
        let lights = self.connected_lights(&keys)?;
        if wake && !self.inner.stopping.load(Ordering::SeqCst) {
            self.inner.link.wake();
        }
        let mut lighting = States::new();
        let mut fans = States::new();
        let mut last_error: Option<BleError> = None;
        let ordered = self.by_reach(&lights);
        let can_reconnect_before = ordered.iter().any(|l| self.may_reconnect_for(l.address));

        let mut non_silent = Vec::new();
        let mut expired_silent = Vec::new();
        let mut cooling_silent = Vec::new();
        for light in ordered {
            if !self.was_silent(light.address) {
                non_silent.push(light);
            } else if self.cooling(light.address) {
                cooling_silent.push(light);
            } else {
                expired_silent.push(light);
            }
        }

        let run_chunk = |chunk: Vec<MeshLight>,
                         timeout_ms: u64,
                         parallel_fan: bool,
                         signal: Option<Signal>| async move {
            let task_signal = signal.clone();
            self.serialize(signal, move |this| async move {
                let signal = task_signal.as_ref();
                this.ensure_link_ready().await?;
                let results: Vec<ChunkOutcome> =
                    futures::future::join_all(chunk.into_iter().map(|fixture| {
                        let this = this.clone();
                        async move {
                            let link = this.inner.link.clone();
                            let addr = fixture.address;
                            let (state_res, fan_opt) = if parallel_fan {
                                let link_state = link.clone();
                                let link_fan = link.clone();
                                let (state_res, fan_res) = tokio::join!(
                                    this.probe_once(
                                        addr,
                                        timeout_ms,
                                        signal,
                                        || link_state.read_state(addr),
                                        true,
                                    ),
                                    this.probe_once(
                                        addr,
                                        timeout_ms,
                                        signal,
                                        || async {
                                            Ok(describe_fan(&link_fan.read_fan(addr).await?))
                                        },
                                        false,
                                    )
                                );
                                (state_res, fan_res.ok())
                            } else {
                                let state_res = this
                                    .probe_once(
                                        addr,
                                        timeout_ms,
                                        signal,
                                        || link.read_state(addr),
                                        true,
                                    )
                                    .await;
                                let fan_opt = if state_res.is_ok() {
                                    this.probe_once(
                                        addr,
                                        2500,
                                        signal,
                                        || async { Ok(describe_fan(&link.read_fan(addr).await?)) },
                                        false,
                                    )
                                    .await
                                    .ok()
                                } else {
                                    None
                                };
                                (state_res, fan_opt)
                            };
                            match state_res {
                                Ok(mut state) => {
                                    if !capabilities(&fixture).gm_support {
                                        state.gm = None;
                                    }
                                    ChunkOutcome::Ok(Box::new((fixture, state, fan_opt)))
                                }
                                Err(error) => {
                                    if is_proxy_write_timeout(&error) {
                                        ChunkOutcome::WriteTimeout(error)
                                    } else if signal.is_some_and(Signal::is_aborted)
                                        || error.is_unavailable()
                                        || !this.inner.link.ready()
                                    {
                                        ChunkOutcome::Fatal(error)
                                    } else {
                                        ChunkOutcome::Miss(error)
                                    }
                                }
                            }
                        }
                    }))
                    .await;
                if let Some(ChunkOutcome::WriteTimeout(error)) = results
                    .iter()
                    .find(|item| matches!(item, ChunkOutcome::WriteTimeout(_)))
                {
                    let err_msg = error.to_string();
                    this.inner.link.disconnect().await;
                    return Err(if err_msg.contains("BLE write") {
                        BleError::Deadline {
                            label: "BLE write".into(),
                        }
                    } else {
                        BleError::msg(err_msg)
                    });
                }
                let ok_count = results
                    .iter()
                    .filter(|item| matches!(item, ChunkOutcome::Ok(_)))
                    .count();
                if ok_count == 0
                    && results
                        .iter()
                        .any(|item| matches!(item, ChunkOutcome::Fatal(_)))
                {
                    let fatal = results
                        .into_iter()
                        .find_map(|item| match item {
                            ChunkOutcome::Fatal(err) => Some(err),
                            _ => None,
                        })
                        .unwrap();
                    return Err(fatal);
                }
                Ok(results)
            })
            .await
        };

        let mut keep_going = true;
        for chunk in non_silent.chunks(MESH_PIPELINE_WIDTH) {
            if !keep_going {
                break;
            }
            check(signal.as_ref())?;
            match run_chunk(chunk.to_vec(), 2500, true, signal.clone()).await {
                Ok(outcomes) => {
                    for outcome in outcomes {
                        match outcome {
                            ChunkOutcome::Ok(boxed) => {
                                let (light, state, fan) = *boxed;
                                lighting.insert(light.key.clone(), state);
                                if let Some(fan) = fan {
                                    fans.insert(light.key, fan);
                                }
                            }
                            ChunkOutcome::Miss(error) => last_error = Some(error),
                            ChunkOutcome::Fatal(error) | ChunkOutcome::WriteTimeout(error) => {
                                last_error = Some(error);
                                keep_going = false;
                            }
                        }
                    }
                }
                Err(error) => {
                    last_error = Some(error);
                    if !lighting.is_empty() {
                        keep_going = false;
                    } else {
                        return Err(last_error.unwrap());
                    }
                }
            }
        }

        if keep_going && !expired_silent.is_empty() {
            if !lighting.is_empty() {
                check(signal.as_ref())?;
                match run_chunk(vec![expired_silent[0].clone()], 1200, false, signal.clone()).await
                {
                    Ok(outcomes) => {
                        for outcome in outcomes {
                            match outcome {
                                ChunkOutcome::Ok(boxed) => {
                                    let (light, state, fan) = *boxed;
                                    lighting.insert(light.key.clone(), state);
                                    if let Some(fan) = fan {
                                        fans.insert(light.key, fan);
                                    }
                                }
                                ChunkOutcome::Miss(error)
                                | ChunkOutcome::Fatal(error)
                                | ChunkOutcome::WriteTimeout(error) => {
                                    last_error = Some(error);
                                }
                            }
                        }
                    }
                    Err(error) => {
                        last_error = Some(error);
                        keep_going = false;
                    }
                }
            } else {
                for chunk in expired_silent.chunks(MESH_PIPELINE_WIDTH) {
                    if !keep_going || !lighting.is_empty() {
                        break;
                    }
                    check(signal.as_ref())?;
                    match run_chunk(chunk.to_vec(), 2500, false, signal.clone()).await {
                        Ok(outcomes) => {
                            for outcome in outcomes {
                                match outcome {
                                    ChunkOutcome::Ok(boxed) => {
                                        let (light, state, fan) = *boxed;
                                        lighting.insert(light.key.clone(), state);
                                        if let Some(fan) = fan {
                                            fans.insert(light.key, fan);
                                        }
                                    }
                                    ChunkOutcome::Miss(error) => last_error = Some(error),
                                    ChunkOutcome::Fatal(error)
                                    | ChunkOutcome::WriteTimeout(error) => {
                                        last_error = Some(error);
                                        keep_going = false;
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            last_error = Some(error);
                            if !lighting.is_empty() {
                                keep_going = false;
                            } else {
                                return Err(last_error.unwrap());
                            }
                        }
                    }
                }
            }
        }

        if keep_going && lighting.is_empty() && !cooling_silent.is_empty() {
            for chunk in cooling_silent.chunks(MESH_PIPELINE_WIDTH) {
                if !keep_going || !lighting.is_empty() {
                    break;
                }
                check(signal.as_ref())?;
                match run_chunk(chunk.to_vec(), 2500, false, signal.clone()).await {
                    Ok(outcomes) => {
                        for outcome in outcomes {
                            match outcome {
                                ChunkOutcome::Ok(boxed) => {
                                    let (light, state, fan) = *boxed;
                                    lighting.insert(light.key.clone(), state);
                                    if let Some(fan) = fan {
                                        fans.insert(light.key, fan);
                                    }
                                }
                                ChunkOutcome::Miss(error) => last_error = Some(error),
                                ChunkOutcome::Fatal(error) | ChunkOutcome::WriteTimeout(error) => {
                                    last_error = Some(error);
                                    keep_going = false;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        last_error = Some(error);
                        if !lighting.is_empty() {
                            keep_going = false;
                        } else {
                            return Err(last_error.unwrap());
                        }
                    }
                }
            }
        }

        if lighting.is_empty() {
            let can_force_gap = || {
                let reach = self.inner.reach.lock().unwrap();
                reach
                    .forced_at
                    .is_none_or(|forced| monotonic_ms() - forced >= FORCED_GAP_MS)
            };
            if self.inner.link.ready() && can_reconnect_before && can_force_gap() {
                let _ = self
                    .serialize(signal, move |this| async move {
                        let gap_ok = {
                            let reach = this.inner.reach.lock().unwrap();
                            reach
                                .forced_at
                                .is_none_or(|forced| monotonic_ms() - forced >= FORCED_GAP_MS)
                        };
                        if this.inner.link.ready() && can_reconnect_before && gap_ok {
                            this.inner.reach.lock().unwrap().forced(monotonic_ms());
                            this.inner.link.disconnect().await;
                        }
                        Ok(())
                    })
                    .await;
            }
            return Err(last_error.unwrap_or_else(|| BleError::msg("No fixtures responded")));
        }
        Ok((in_order(&lights, lighting), in_order(&lights, fans)))
    }

    // ----- commands -----

    async fn apply(&self, item: &Prepared, signal: Option<&Signal>) -> Result<FixtureState> {
        let link = &self.inner.link;
        let mut last_error = BleError::msg("No attempt");
        for attempt in 0..3 {
            check(signal)?;
            let result = async {
                if !link.ready() {
                    link.connect().await?;
                    self.inner.reach.lock().unwrap().connected();
                }
                check(signal)?;
                link.send(item.light.address, &item.payload).await?;
                sleep(200, None).await?;
                let state = link.read_state(item.light.address).await?;
                if item.expected.matches(&state) {
                    return Ok(state);
                }
                Err(BleError::msg(format!(
                    "Fixture readback mismatch: wanted {}, observed {}",
                    serde_json::to_string(&item.expected).unwrap_or_default(),
                    serde_json::to_string(&state).unwrap_or_default()
                )))
            }
            .await;
            match result {
                Ok(state) => {
                    self.heard(item.light.address);
                    return Ok(state);
                }
                Err(error) => {
                    if signal.is_some_and(Signal::is_aborted) || error.is_unavailable() {
                        return Err(error);
                    }
                    eprintln!(
                        "{} attempt {}/3 failed: {error}",
                        item.light.name,
                        attempt + 1
                    );
                    let mismatch = error.to_string().starts_with("Fixture readback mismatch");
                    let proxy_write_timeout = is_proxy_write_timeout(&error);
                    last_error = error;
                    if attempt < 2 {
                        if attempt > 0
                            && link.ready()
                            && !mismatch
                            && !proxy_write_timeout
                            && !self.may_reconnect_for(item.light.address)
                        {
                            // The proxy relays for other fixtures; this one is silent.
                            break;
                        }
                        if attempt > 0 || !link.ready() {
                            if link.ready() && !proxy_write_timeout {
                                self.inner.reach.lock().unwrap().forced(monotonic_ms());
                            }
                            link.disconnect().await;
                        }
                        sleep(300, None).await?;
                    }
                }
            }
        }
        if !last_error
            .to_string()
            .starts_with("Fixture readback mismatch")
            && !is_proxy_write_timeout(&last_error)
        {
            self.missed(item.light.address);
        }
        Err(BleError::msg(format!(
            "Unable to verify {}: {last_error}",
            item.light.name
        )))
    }

    fn remember_steady(&self, light: &MeshLight, previous: &FixtureState) -> Result<()> {
        if previous.mode == Mode::Effect {
            return Ok(());
        }
        if let Some(history) = &self.inner.history {
            history.save_steady(&light.key, previous)?;
        }
        self.inner
            .steady
            .lock()
            .unwrap()
            .insert(light.key.clone(), previous.clone());
        Ok(())
    }

    fn steady_args(light: &MeshLight, state: &FixtureState) -> Args {
        if state.mode == Mode::Hsi {
            let mut body = Args::new();
            insert_some(&mut body, "hue", state.hue);
            insert_some(&mut body, "saturation", state.sat);
            body.insert(
                "brightness".into(),
                json!(f64::from(state.intensity) / 10.0),
            );
            body
        } else {
            let mut body = Args::new();
            insert_some(&mut body, "kelvin", state.cct);
            body.insert(
                "brightness".into(),
                json!(f64::from(state.intensity) / 10.0),
            );
            if capabilities(light).gm_support {
                body.insert("gm".into(), json!(state.gm.unwrap_or(0)));
            }
            body
        }
    }

    fn prepare(
        &self,
        light: &MeshLight,
        action: &str,
        body: &Args,
        previous: &FixtureState,
    ) -> Result<Prepared> {
        self.remember_steady(light, previous)?;
        self.prepare_packet(light, action, body, previous)
    }

    fn prepare_packet(
        &self,
        light: &MeshLight,
        action: &str,
        body: &Args,
        previous: &FixtureState,
    ) -> Result<Prepared> {
        let caps = capabilities(light);
        let (cct_min, cct_max) = (f64::from(caps.cct_min), f64::from(caps.cct_max));
        match action {
            "effect-stop" => {
                let steady = self.steady_state(&light.key).ok_or_else(|| {
                    BleError::msg("Previous steady state is unavailable; explicitly select CCT or HSI to stop the effect")
                })?;
                let mode = if steady.mode == Mode::Hsi {
                    "hsi"
                } else {
                    "cct"
                };
                return self.prepare_packet(
                    light,
                    mode,
                    &Self::steady_args(light, &steady),
                    previous,
                );
            }
            "increment-brightness" => {
                let delta = range(arg(body, "delta"), "delta", -100.0, 100.0)?;
                let value = (f64::from(previous.intensity) / 10.0 + delta).clamp(0.0, 100.0);
                return self.prepare_packet(
                    light,
                    "brightness",
                    &object(json!({ "value": value })),
                    previous,
                );
            }
            "increment-cct" => {
                let (Mode::Cct, Some(cct)) = (previous.mode, previous.cct) else {
                    return Err(BleError::msg("Relative CCT requires an active CCT setting"));
                };
                let delta = range(arg(body, "delta"), "delta", -7500.0, 7500.0)?;
                let mut next =
                    object(json!({ "kelvin": (f64::from(cct) + delta).clamp(cct_min, cct_max) }));
                if let Some(brightness) = body.get("brightness") {
                    next.insert("brightness".into(), brightness.clone());
                }
                return self.prepare_packet(light, "cct", &next, previous);
            }
            "gm" => {
                if previous.mode != Mode::Cct {
                    return Err(BleError::msg(
                        "G/M adjustment is supported in CCT mode; advanced HSI tint is not supported by the 150c",
                    ));
                }
                let mut next = Args::new();
                insert_some(&mut next, "kelvin", previous.cct);
                next.insert(
                    "gm".into(),
                    body.get("value").cloned().unwrap_or(Value::Null),
                );
                return self.prepare_packet(light, "cct", &next, previous);
            }
            "simulated-cct" => {
                let kelvin = range(
                    arg(body, "kelvin"),
                    "simulated CCT",
                    SIMULATED_CCT_MIN,
                    SIMULATED_CCT_MAX,
                )?;
                if kelvin >= cct_min && kelvin <= cct_max {
                    return self.prepare_packet(light, "cct", body, previous);
                }
                let target = kelvin_to_hsi_for(kelvin, Some(light.model))?;
                let mut next =
                    object(json!({ "hue": target.hue, "saturation": target.saturation }));
                if let Some(brightness) = body.get("brightness") {
                    next.insert("brightness".into(), brightness.clone());
                }
                return self.prepare_packet(light, "hsi", &next, previous);
            }
            "color" => {
                let color = match body.get("color") {
                    Some(Value::String(color)) => color_to_hsi(color)?,
                    _ => return Err(BleError::msg("Color must be a name or #RRGGBB")),
                };
                let mut next = object(json!({ "hue": color.hue, "saturation": color.saturation }));
                if let Some(brightness) = body.get("brightness") {
                    next.insert("brightness".into(), brightness.clone());
                }
                return self.prepare_packet(light, "hsi", &next, previous);
            }
            "effect-speed" | "effect-animation-speed" | "effect-intensity" | "effect-trigger" => {
                let (Mode::Effect, Some(effect)) = (previous.mode, previous.effect) else {
                    return Err(BleError::msg("No native effect is active"));
                };
                if action == "effect-trigger"
                    && (previous.sleep || !TRIGGER_EFFECTS.contains(&effect))
                {
                    return Err(BleError::msg(
                        "Trigger requires an awake lightning, faulty-bulb, pulsing, strobe or explosion effect",
                    ));
                }
                if action == "effect-animation-speed" && !SPEED_EFFECTS.contains(&effect) {
                    return Err(BleError::msg(format!(
                        "{effect} has no animation speed parameter"
                    )));
                }
                let mut next = object(json!({ "name": effect.name() }));
                let pick = |own: &str, fallback: Option<Value>| {
                    if action == own {
                        body.get("value").cloned()
                    } else {
                        fallback
                    }
                };
                insert_some(
                    &mut next,
                    "frequency",
                    pick("effect-speed", previous.frequency.map(Value::from)),
                );
                insert_some(
                    &mut next,
                    "speed",
                    pick("effect-animation-speed", previous.speed.map(Value::from)),
                );
                insert_some(
                    &mut next,
                    "brightness",
                    pick(
                        "effect-intensity",
                        Some(json!(f64::from(previous.intensity) / 10.0)),
                    ),
                );
                insert_some(&mut next, "kelvin", previous.cct);
                insert_some(&mut next, "palette", previous.palette);
                insert_some(&mut next, "hue", previous.hue);
                insert_some(&mut next, "saturation", previous.sat);
                if action == "effect-trigger" {
                    next.insert("_trigger".into(), Value::Bool(true));
                }
                return self.prepare_packet(light, "effect", &next, previous);
            }
            _ => {}
        }
        let mut expected = Expected::default();
        let payload = match action {
            "on" | "off" | "toggle" => {
                let sleep = if action == "toggle" {
                    !previous.sleep
                } else {
                    action == "off"
                };
                expected.sleep = Some(sleep);
                power_packet(!sleep)
            }
            "brightness" => {
                let intensity =
                    js_round(range(arg(body, "value"), "brightness", 0.0, 100.0)?) as u32 * 10;
                expected.intensity = Some(intensity);
                brightness_packet(f64::from(intensity))?
            }
            "cct" | "hsi" | "effect" => {
                expected.sleep = Some(false);
                let intensity = if body.contains_key("brightness") {
                    js_round(range(arg(body, "brightness"), "brightness", 0.0, 100.0)?) as u32 * 10
                } else {
                    previous.intensity
                };
                expected.intensity = Some(intensity);
                let intensity_f = f64::from(intensity);
                match action {
                    "cct" => {
                        expected.mode = Some(Mode::Cct);
                        let cct =
                            js_round(range(arg(body, "kelvin"), "CCT", cct_min, cct_max)? / 100.0)
                                * 100.0;
                        expected.cct = Some(cct as u32);
                        let gm = if caps.gm_support {
                            let value =
                                arg(body, "gm").or(previous.gm.map(f64::from)).or(Some(0.0));
                            js_round(range(value, "G/M", -100.0, 100.0)? / 10.0) * 10.0
                        } else {
                            0.0
                        };
                        if caps.gm_support {
                            expected.gm = Some(gm as i32);
                        }
                        cct_packet(cct, intensity_f, gm)?
                    }
                    "hsi" => {
                        expected.mode = Some(Mode::Hsi);
                        let hue =
                            (js_round(range(arg(body, "hue"), "hue", 0.0, 360.0)?) as u32) % 360;
                        let sat =
                            js_round(range(arg(body, "saturation"), "saturation", 0.0, 100.0)?)
                                as u32;
                        expected.hue = Some(hue);
                        expected.sat = Some(sat);
                        hsi_packet(f64::from(hue), f64::from(sat), intensity_f)?
                    }
                    _ => self.prepare_effect(&caps, body, previous, intensity_f, &mut expected)?,
                }
            }
            _ => return Err(BleError::msg(format!("Unsupported action: {action}"))),
        };
        Ok(Prepared {
            light: light.clone(),
            payload,
            expected,
        })
    }

    fn prepare_effect(
        &self,
        caps: &amaran_mesh::Capabilities,
        body: &Args,
        previous: &FixtureState,
        intensity: f64,
        expected: &mut Expected,
    ) -> Result<Packet> {
        let effect = match body.get("name") {
            Some(Value::String(name)) => effect_name(name)?,
            _ => return Err(BleError::msg("Effect name is required")),
        };
        let or = |key: &str, fallback: Option<u32>, default: f64| {
            arg(body, key).or(fallback.map(f64::from)).or(Some(default))
        };
        let trigger = if body.get("_trigger") == Some(&Value::Bool(true)) {
            Some(1.0)
        } else if body.contains_key("trigger") {
            Some(js_round(range(
                arg(body, "trigger"),
                "trigger mode",
                0.0,
                2.0,
            )?))
        } else {
            None
        };
        let options = EffectOptions {
            effect,
            intensity,
            frequency: js_round(range(
                or("frequency", previous.frequency, 1.0),
                "frequency",
                1.0,
                10.0,
            )?),
            speed: js_round(range(
                or("speed", previous.speed, 0.0),
                "animation speed",
                0.0,
                10.0,
            )?),
            trigger,
            cct: js_round(
                range(
                    or("kelvin", previous.cct, 3200.0),
                    "CCT",
                    f64::from(caps.cct_min),
                    f64::from(caps.cct_max),
                )? / 100.0,
            ) * 100.0,
            gm: if caps.gm_support {
                let value = arg(body, "gm").or(previous.gm.map(f64::from)).or(Some(0.0));
                js_round(range(value, "G/M", -100.0, 100.0)? / 10.0) * 10.0
            } else {
                0.0
            },
            palette: js_round(range(
                or("palette", previous.palette, 0.0),
                "palette",
                0.0,
                2.0,
            )?),
            hue: if body.contains_key("hue") {
                Some(f64::from(
                    js_round(range(arg(body, "hue"), "hue", 0.0, 360.0)?) as u32 % 360,
                ))
            } else {
                None
            },
            saturation: if body.contains_key("saturation") {
                Some(js_round(range(
                    arg(body, "saturation"),
                    "saturation",
                    0.0,
                    100.0,
                )?))
            } else {
                None
            },
        };
        let payload = effect_packet(&options)?;
        expected.mode = Some(Mode::Effect);
        expected.effect = Some(effect);
        expected.frequency = Some(options.frequency as u32);
        if let Some(hue) = options.hue {
            expected.hue = Some(hue as u32);
            expected.sat = options.saturation.map(|s| s as u32);
        } else if TINT_EFFECTS.contains(&effect) {
            expected.cct = Some(options.cct as u32);
            if caps.gm_support {
                expected.gm = Some(options.gm as i32);
            }
        }
        if SPEED_EFFECTS.contains(&effect) {
            expected.speed = Some(options.speed as u32);
        }
        if let Some(trigger) = options.trigger {
            expected.trigger = Some(trigger as u8);
        }
        if PALETTE_EFFECTS.contains(&effect) {
            expected.palette = Some(options.palette as u32);
        }
        if effect == Effect::PartyLights {
            expected.sat = Some(options.saturation.unwrap_or(100.0) as u32);
        }
        Ok(payload)
    }

    /// Runs one verified action on one fixture.
    pub async fn execute(
        &self,
        key: &str,
        action: &str,
        body: Args,
        signal: Option<Signal>,
    ) -> Result<CommandState> {
        let light = self.light(key)?;
        self.ensure_connected(&light)?;
        validate_action(&light, action, &body)?;
        let action = action.to_owned();
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            let previous = this.read_state(light.address, signal).await?;
            let plain = |state| {
                Ok(CommandState {
                    state,
                    trigger_request: None,
                })
            };
            if action == "state" || (action == "effect-stop" && previous.mode != Mode::Effect) {
                return plain(previous);
            }
            let prepared = this.prepare_packet(&light, &action, &body, &previous)?;
            let mut steady = IndexMap::new();
            if previous.mode != Mode::Effect {
                steady.insert(light.key.clone(), previous.clone());
            }
            this.hold_with_steady(
                std::slice::from_ref(&light.key),
                this.manual_override_minutes(),
                false,
                true,
                steady,
            )?;
            if action == "effect-trigger" {
                check(signal)?;
                this.inner
                    .link
                    .send(light.address, &prepared.payload)
                    .await?;
                let observed = async {
                    let observed = this.read_state(light.address, signal).await?;
                    if !prepared.expected.matches(&observed) {
                        return Err(BleError::msg("Effect settings readback mismatch"));
                    }
                    Ok(observed)
                }
                .await
                .map_err(|error| {
                    BleError::msg(format!(
                        "Trigger may have been delivered; not retried: {error}"
                    ))
                })?;
                return Ok(CommandState {
                    state: observed,
                    trigger_request: Some(TRIGGER_SENT),
                });
            }
            let state = this.apply(&prepared, signal).await?;
            if action == "effect-stop"
                && this
                    .steady_state(&light.key)
                    .is_some_and(|steady| steady.sleep)
                && !state.sleep
            {
                let item = Prepared {
                    light: light.clone(),
                    payload: power_packet(false),
                    expected: Expected {
                        sleep: Some(true),
                        ..Expected::default()
                    },
                };
                return plain(this.apply(&item, signal).await?);
            }
            plain(state)
        })
        .await
    }

    fn needs_pre_read(light: &MeshLight, action: &str, body: &Args) -> bool {
        match action {
            "on" | "off" | "brightness" => false,
            "hsi" | "color" => !body.contains_key("brightness"),
            "cct" => {
                !body.contains_key("brightness")
                    || (capabilities(light).gm_support && !body.contains_key("gm"))
            }
            "simulated-cct" => {
                if !body.contains_key("brightness") {
                    return true;
                }
                let caps = capabilities(light);
                let kelvin = arg(body, "kelvin").unwrap_or(0.0);
                caps.gm_support
                    && !body.contains_key("gm")
                    && kelvin >= f64::from(caps.cct_min)
                    && kelvin <= f64::from(caps.cct_max)
            }
            _ => true,
        }
    }

    /// Applies one action to several fixtures, then verifies each.
    pub async fn batch(
        &self,
        keys: Vec<String>,
        action: &str,
        body: Args,
        broadcast: bool,
        signal: Option<Signal>,
        group_address: Option<u16>,
    ) -> Result<BatchResult> {
        self.batch_with_options(
            keys,
            action,
            body,
            signal,
            BatchOptions {
                broadcast,
                group_address,
                persist_steady: true,
            },
        )
        .await
    }

    /// Applies one action to several fixtures with explicit persistence options.
    pub async fn batch_with_options(
        &self,
        keys: Vec<String>,
        action: &str,
        body: Args,
        signal: Option<Signal>,
        options: BatchOptions,
    ) -> Result<BatchResult> {
        let broadcast = options.broadcast;
        let group_address = options.group_address;
        if keys.is_empty() || !unique(&keys) {
            return Err(BleError::msg(
                "Batch requires unique, nonempty fixture targets",
            ));
        }
        let lights = self.connected_lights(&keys)?;
        for light in &lights {
            validate_action(light, action, &body)?;
        }
        if action == "state" {
            return Err(BleError::msg("Use a snapshot for grouped state reads"));
        }
        if action == "effect-stop" {
            if broadcast {
                return Err(BleError::msg(
                    "Effect restoration cannot use one broadcast payload",
                ));
            }
            let states = self.stop_effects(keys, signal).await?;
            return Ok(BatchResult {
                delivery: Delivery::BatchedUnicast,
                states,
                trigger_request: None,
            });
        }
        if broadcast && lights.len() != self.connected_light_keys().len() {
            return Err(BleError::msg(
                "Broadcast addresses the whole mesh, not a subset group",
            ));
        }
        let persist_steady = options.persist_steady || action == "effect";
        let action = action.to_owned();
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            let dummy_previous = FixtureState {
                sleep: false,
                intensity: 0,
                mode: Mode::Cct,
                cct: None,
                gm: None,
                hue: None,
                sat: None,
                effect: None,
                frequency: None,
                speed: None,
                trigger: None,
                palette: None,
                observed_at: String::new(),
                fan: None,
            };
            let mut pre_read_lights = Vec::new();
            let mut skipped_keys = HashSet::new();
            for light in &lights {
                if Self::needs_pre_read(light, &action, &body) {
                    pre_read_lights.push(light.clone());
                } else {
                    skipped_keys.insert(light.key.clone());
                }
            }
            let mut previous_by_key = HashMap::with_capacity(pre_read_lights.len());
            let mut steady_batch = IndexMap::new();
            if !pre_read_lights.is_empty() {
                this.ensure_link_ready().await?;
                let mut futs = Vec::with_capacity(pre_read_lights.len());
                for light in &pre_read_lights {
                    let this = this.clone();
                    let light = light.clone();
                    futs.push(async move {
                        let state = this.read_state(light.address, signal).await?;
                        Ok::<_, BleError>((light.key, state))
                    });
                }
                let mut stream = stream::iter(futs).buffered(MESH_PIPELINE_WIDTH);
                while let Some(item) = stream.next().await {
                    let (key, state) = item?;
                    if persist_steady && state.mode != Mode::Effect {
                        steady_batch.insert(key.clone(), state.clone());
                    }
                    previous_by_key.insert(key, state);
                }
            }
            let mut prepared = Vec::with_capacity(lights.len());
            for light in &lights {
                let prev = previous_by_key.get(&light.key).unwrap_or(&dummy_previous);
                prepared.push(this.prepare_packet(light, &action, &body, prev)?);
            }
            let identical = prepared.iter().all(|item| item.payload == prepared[0].payload);
            if broadcast && !identical {
                return Err(BleError::msg(
                    "Broadcast needs identical applied settings; specify brightness and compatible parameters explicitly",
                ));
            }
            check(signal)?;
            let native = group_address.is_some() && identical;
            if let Some(address) = group_address
                && !(0xc000..=0xfeff).contains(&address)
            {
                return Err(BleError::msg("Invalid native group address"));
            }
            this.ensure_link_ready().await?;
            check(signal)?;

            let defer_hold = !skipped_keys.is_empty();
            if !defer_hold {
                this.hold_with_steady(
                    &keys,
                    this.manual_override_minutes(),
                    false,
                    true,
                    steady_batch.clone(),
                )?;
            }

            let mut attempted_send = false;
            let outcome: Result<(States<FixtureState>, Vec<String>)> = async {
                let link = &this.inner.link;
                let delivered = async {
                    if broadcast {
                        attempted_send = true;
                        link.send(0xffff, &prepared[0].payload).await
                    } else if let (true, Some(address)) = (native, group_address) {
                        attempted_send = true;
                        link.send(address, &prepared[0].payload).await
                    } else {
                        for item in &prepared {
                            check(signal)?;
                            attempted_send = true;
                            link.send(item.light.address, &item.payload).await?;
                        }
                        Ok(())
                    }
                }
                .await;
                delivered.map_err(|error| {
                    BleError::msg(format!(
                        "Batch delivery interrupted; some lights may have changed: {error}"
                    ))
                })?;
                sleep(200, signal).await?;
                let mut futs = Vec::with_capacity(prepared.len());
                for item in &prepared {
                    let this = this.clone();
                    let addr = item.light.address;
                    futs.push(async move {
                        if !this.inner.link.ready() {
                            return Ok(None);
                        }
                        match this.inner.link.read_state(addr).await {
                            Ok(observed) => {
                                this.heard(addr);
                                Ok(Some(observed))
                            }
                            Err(error) => {
                                if signal.is_some_and(Signal::is_aborted) {
                                    Err(error)
                                } else {
                                    Ok(None)
                                }
                            }
                        }
                    });
                }
                let fast_readbacks: Vec<Option<FixtureState>> = stream::iter(futs)
                    .buffered(MESH_PIPELINE_WIDTH)
                    .collect::<Vec<Result<Option<FixtureState>>>>()
                    .await
                    .into_iter()
                    .collect::<Result<Vec<_>>>()?;

                let mut states = States::new();
                let mut failures = Vec::new();
                for (item, fast) in prepared.iter().zip(fast_readbacks) {
                    let verified = async {
                        if let Some(observed) = fast {
                            let matches = item.expected.matches(&observed);
                            if matches {
                                return Ok(observed);
                            }
                            if action == "effect-trigger" {
                                return Err(BleError::msg(
                                    "Trigger settings mismatch; event not retried",
                                ));
                            }
                        } else if action == "effect-trigger" {
                            let observed = this.read_state(item.light.address, signal).await?;
                            if !item.expected.matches(&observed) {
                                return Err(BleError::msg(
                                    "Trigger settings mismatch; event not retried",
                                ));
                            }
                            return Ok(observed);
                        }
                        this.apply(item, signal).await
                    }
                    .await;
                    match verified {
                        Ok(state) => {
                            if persist_steady
                                && skipped_keys.contains(&item.light.key)
                                && state.mode != Mode::Effect
                            {
                                steady_batch.insert(item.light.key.clone(), state.clone());
                            }
                            states.insert(item.light.key.clone(), state);
                        }
                        Err(error) => failures.push(format!("{}: {error}", item.light.name)),
                    }
                }
                Ok((states, failures))
            }
            .await;

            if defer_hold && attempted_send {
                if outcome.is_ok() {
                    this.hold_with_steady(
                        &keys,
                        this.manual_override_minutes(),
                        false,
                        true,
                        steady_batch,
                    )?;
                } else {
                    let _ = this.hold_with_steady(
                        &keys,
                        this.manual_override_minutes(),
                        false,
                        true,
                        steady_batch,
                    );
                }
            }
            let (states, failures) = outcome?;
            if !failures.is_empty() {
                return Err(BleError::msg(format!(
                    "Partial batch failure (other lights may have changed): {}",
                    failures.join("; ")
                )));
            }
            Ok(BatchResult {
                delivery: if broadcast {
                    Delivery::MeshBroadcast
                } else if native {
                    Delivery::NativeGroup
                } else {
                    Delivery::BatchedUnicast
                },
                states,
                trigger_request: (action == "effect-trigger").then_some(TRIGGER_SENT),
            })
        })
        .await
    }

    /// Reads fixture states (and their fan profiles) for saving or display.
    pub async fn snapshot(
        &self,
        keys: Option<Vec<String>>,
        include_fans: bool,
        signal: Option<Signal>,
    ) -> Result<States<FixtureState>> {
        let keys = keys.unwrap_or_else(|| self.connected_light_keys());
        if keys.is_empty() || !unique(&keys) {
            return Err(BleError::msg("Snapshot requires unique, nonempty targets"));
        }
        let lights = self.connected_lights(&keys)?;
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            this.ensure_link_ready().await?;
            let ordered = this.by_reach(&lights);
            let mut stream = stream::iter(ordered.into_iter().map(|light| {
                let this = this.clone();
                async move {
                    let (mut state, fan) = if include_fans {
                        let (state, fan) = tokio::try_join!(
                            this.read_state(light.address, signal),
                            this.read_fan(light.address, signal),
                        )?;
                        (state, Some(fan))
                    } else {
                        (this.read_state(light.address, signal).await?, None)
                    };
                    if !capabilities(&light).gm_support {
                        state.gm = None;
                    }
                    if let Some(fan) = fan {
                        let mode = FanMode::from_code(fan.mode).ok_or_else(|| {
                            BleError::msg("Unknown fan mode. Use manual=0, smart=1, max=2, off=3, high=4, medium=5, low=6 or silent=7.")
                        })?;
                        if mode == FanMode::Manual {
                            return Err(BleError::msg(format!(
                                "{}: cannot infer a manual fan setpoint from current RPM",
                                light.name
                            )));
                        }
                        state.fan = Some(FixtureFan { mode, rpm: None });
                    }
                    Ok::<_, BleError>((light.key, state))
                }
            }))
            .buffered(MESH_PIPELINE_WIDTH);
            let mut result = States::new();
            while let Some(item) = stream.next().await {
                let (key, state) = item?;
                result.insert(key, state);
            }
            Ok(in_order(&lights, result))
        })
        .await
    }

    pub async fn stop_effects(
        &self,
        keys: Vec<String>,
        signal: Option<Signal>,
    ) -> Result<States<FixtureState>> {
        if keys.is_empty() || !unique(&keys) {
            return Err(BleError::msg("Effect stop requires unique targets"));
        }
        let lights = self.connected_lights(&keys)?;
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            let observed = try_map_bounded(lights.clone(), MESH_PIPELINE_WIDTH, |light| {
                let this = this.clone();
                let signal = task_signal.clone();
                async move { this.read_state(light.address, signal.as_ref()).await }
            })
            .await?;
            let mut states = States::new();
            let mut restore = States::new();
            for (light, state) in lights.iter().zip(observed) {
                let effect = state.mode == Mode::Effect;
                states.insert(light.key.clone(), state);
                if !effect {
                    continue;
                }
                let prior = this.steady_state(&light.key).ok_or_else(|| {
                    BleError::msg(format!(
                        "{}: no pre-effect state; explicitly select CCT or HSI",
                        light.key
                    ))
                })?;
                restore.insert(light.key.clone(), prior);
            }
            if restore.is_empty() {
                return Ok(states);
            }
            let restored = this.restore_now(restore, signal).await?;
            states.extend(restored);
            Ok(states)
        })
        .await
    }

    /// Restores saved fixture states (scene/preset recall).
    pub async fn restore(
        &self,
        states: States<FixtureState>,
        signal: Option<Signal>,
    ) -> Result<States<FixtureState>> {
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            this.restore_now(states, task_signal.as_ref()).await
        })
        .await
    }

    fn plan_restore(
        &self,
        states: &States<FixtureState>,
    ) -> Result<Vec<(MeshLight, &'static str, Args, FixtureState)>> {
        if states.is_empty() {
            return Err(BleError::msg("Saved lighting state is empty"));
        }
        let mut actions = Vec::new();
        for (key, state) in states {
            let light = self.light(key)?;
            self.ensure_connected(&light)?;
            if let Some(fan) = &state.fan {
                validate_fan_setting(fan.mode, fan.rpm)?;
                if stopped_fan(fan.mode, fan.rpm) && !state.sleep && state.intensity > 0 {
                    return Err(BleError::msg(format!(
                        "{}: saved stopped cooling is incompatible with emitting LEDs",
                        light.name
                    )));
                }
            }
            if !capabilities(&light).gm_support && state.gm.is_some_and(|gm| gm != 0) {
                return Err(BleError::msg(format!(
                    "{} cannot reproduce a preset with non-neutral G/M",
                    light.name
                )));
            }
            let brightness = json!(f64::from(state.intensity) / 10.0);
            let (action, mut body) = match state.mode {
                Mode::Hsi => {
                    let mut body = Args::new();
                    insert_some(&mut body, "hue", state.hue);
                    insert_some(&mut body, "saturation", state.sat);
                    body.insert("brightness".into(), brightness);
                    ("hsi", body)
                }
                Mode::Effect => {
                    let mut body = Args::new();
                    insert_some(&mut body, "name", state.effect.map(|effect| effect.name()));
                    body.insert("brightness".into(), brightness);
                    insert_some(&mut body, "frequency", state.frequency);
                    insert_some(&mut body, "speed", state.speed);
                    insert_some(&mut body, "trigger", state.trigger);
                    insert_some(&mut body, "kelvin", state.cct);
                    insert_some(&mut body, "palette", state.palette);
                    insert_some(&mut body, "hue", state.hue);
                    insert_some(&mut body, "saturation", state.sat);
                    ("effect", body)
                }
                Mode::Cct => {
                    let mut body = Args::new();
                    insert_some(&mut body, "kelvin", state.cct);
                    body.insert("brightness".into(), brightness);
                    ("cct", body)
                }
            };
            if light.model.is_color() && state.mode != Mode::Hsi {
                insert_some(&mut body, "gm", state.gm);
            }
            validate_action(&light, action, &body)?;
            actions.push((light, action, body, state.clone()));
        }
        Ok(actions)
    }

    /// Pre-validates fixture existence, connectedness, capabilities, and static fan
    /// constraints for a preset/scene recall before cancelling running programs.
    pub fn validate_recall(
        &self,
        states: &States<FixtureState>,
        seconds: Option<f64>,
    ) -> Result<()> {
        match seconds {
            None => {
                self.plan_restore(states)?;
                Ok(())
            }
            Some(seconds) => {
                range(Some(seconds), "transition seconds", 0.5, 20.0)?;
                let keys: Vec<String> = states.keys().cloned().collect();
                let lights = self.connected_lights(&keys)?;
                if lights.is_empty() {
                    return Err(BleError::msg("Scene transition requires targets"));
                }
                for light in &lights {
                    let to = &states[&light.key];
                    validate_action(
                        light,
                        Self::mode_action(to.mode),
                        &Self::steady_body(light, to)?,
                    )?;
                    if !capabilities(light).gm_support && to.gm.is_some_and(|gm| gm != 0) {
                        return Err(BleError::msg("Target fixture does not support G/M"));
                    }
                    if let Some(target_fan) = &to.fan {
                        validate_fan_setting(target_fan.mode, target_fan.rpm)?;
                        if stopped_fan(target_fan.mode, target_fan.rpm)
                            && !to.sleep
                            && to.intensity > 0
                        {
                            return Err(BleError::msg(
                                "Stopped fan cannot accompany an emitting scene",
                            ));
                        }
                    }
                }
                Ok(())
            }
        }
    }

    async fn restore_now(
        &self,
        states: States<FixtureState>,
        signal: Option<&Signal>,
    ) -> Result<States<FixtureState>> {
        let actions = self.plan_restore(&states)?;
        let fan_indices: Vec<usize> = actions
            .iter()
            .enumerate()
            .filter_map(|(idx, (_, _, _, state))| state.fan.is_some().then_some(idx))
            .collect();
        let mut initial_fans: HashMap<String, FanState> = HashMap::new();
        if !fan_indices.is_empty() {
            self.ensure_link_ready().await?;
            let fan_lights: Vec<MeshLight> = fan_indices
                .iter()
                .map(|&idx| actions[idx].0.clone())
                .collect();
            let sig = signal.cloned();
            let read_fans = try_map_bounded(fan_lights, MESH_PIPELINE_WIDTH, |light| {
                let this = self.clone();
                let sig = sig.clone();
                async move { this.read_fan(light.address, sig.as_ref()).await }
            })
            .await?;
            for (&idx, observed) in fan_indices.iter().zip(read_fans) {
                let (light, _, _, state) = &actions[idx];
                let fan = state.fan.as_ref().unwrap();
                if observed.high_temperature {
                    return Err(thermal(light));
                }
                if !observed.supported.supports(fan.mode) {
                    return Err(BleError::msg(format!(
                        "{} does not advertise {} fan mode",
                        light.name, fan.mode
                    )));
                }
                initial_fans.insert(light.key.clone(), observed);
            }
        }
        let keys: Vec<String> = states.keys().cloned().collect();
        self.hold_manual(&keys)?;

        let non_stopped_fans: Vec<(MeshLight, FanMode, Option<u32>)> = actions
            .iter()
            .filter_map(|(light, _, _, state)| {
                let fan = state.fan.as_ref()?;
                (!stopped_fan(fan.mode, fan.rpm)).then(|| (light.clone(), fan.mode, fan.rpm))
            })
            .collect();
        if !non_stopped_fans.is_empty() {
            self.apply_fans_batch(&non_stopped_fans, &initial_fans, signal, None)
                .await?;
        }

        let mut phase1 = Vec::with_capacity(actions.len());
        let mut pre_effect_steady = IndexMap::new();
        let effect_indices: Vec<usize> = actions
            .iter()
            .enumerate()
            .filter_map(|(idx, (_, _, _, state))| (state.mode == Mode::Effect).then_some(idx))
            .collect();
        let mut before_by_key: HashMap<String, FixtureState> = HashMap::new();
        let prepare_outcome: Result<()> = async {
            if !effect_indices.is_empty() {
                self.ensure_link_ready().await?;
                let effect_lights: Vec<MeshLight> = effect_indices
                    .iter()
                    .map(|&idx| actions[idx].0.clone())
                    .collect();
                let sig = signal.cloned();
                let before_states = try_map_bounded(effect_lights, MESH_PIPELINE_WIDTH, |light| {
                    let this = self.clone();
                    let sig = sig.clone();
                    async move { this.read_state(light.address, sig.as_ref()).await }
                })
                .await?;
                for (&idx, before) in effect_indices.iter().zip(before_states) {
                    let light = &actions[idx].0;
                    if before.mode != Mode::Effect {
                        self.inner
                            .steady
                            .lock()
                            .unwrap()
                            .insert(light.key.clone(), before.clone());
                        pre_effect_steady.insert(light.key.clone(), before.clone());
                    }
                    before_by_key.insert(light.key.clone(), before);
                }
            }
            for (light, action, body, state) in &actions {
                let previous = before_by_key.get(&light.key).unwrap_or(state);
                let mut body = body.clone();
                if state.sleep {
                    body.insert("brightness".into(), json!(0));
                }
                phase1.push(self.prepare_packet(light, action, &body, previous)?);
            }
            Ok(())
        }
        .await;
        let persisted = self.persist_steady_batch(pre_effect_steady);
        prepare_outcome?;
        persisted?;

        let mut result = self.apply_batch(&phase1, signal).await?;

        let mut power_items = Vec::new();
        for (light, _, _, state) in &actions {
            if result[&light.key].sleep != state.sleep {
                power_items.push(Prepared {
                    light: light.clone(),
                    payload: power_packet(!state.sleep),
                    expected: Expected {
                        sleep: Some(state.sleep),
                        ..Expected::default()
                    },
                });
            }
        }
        if !power_items.is_empty() {
            for (key, updated) in self.apply_batch(&power_items, signal).await? {
                result.insert(key, updated);
            }
        }

        let mut sleep_brightness_items = Vec::new();
        for (light, _, _, state) in &actions {
            if state.sleep && state.intensity != 0 {
                sleep_brightness_items.push(Prepared {
                    light: light.clone(),
                    payload: brightness_packet(f64::from(state.intensity))?,
                    expected: Expected {
                        sleep: Some(true),
                        intensity: Some(state.intensity),
                        ..Expected::default()
                    },
                });
            }
        }
        if !sleep_brightness_items.is_empty() {
            for (key, updated) in self.apply_batch(&sleep_brightness_items, signal).await? {
                result.insert(key, updated);
            }
        }

        let mut post_steady = IndexMap::new();
        for (light, _, _, state) in &actions {
            if state.mode != Mode::Effect
                && let Some(observed) = result.get(&light.key)
                && observed.mode != Mode::Effect
            {
                post_steady.insert(light.key.clone(), observed.clone());
            }
        }
        self.persist_steady_batch(post_steady)?;

        let stopped_fans: Vec<(MeshLight, FanMode, Option<u32>)> = actions
            .iter()
            .filter_map(|(light, _, _, state)| {
                let fan = state.fan.as_ref()?;
                stopped_fan(fan.mode, fan.rpm).then(|| (light.clone(), fan.mode, fan.rpm))
            })
            .collect();
        if !stopped_fans.is_empty() {
            for (light, _, _) in &stopped_fans {
                let Some(observed) = result.get(&light.key) else {
                    return Err(BleError::msg(format!(
                        "{}: switch the LEDs off or set brightness to zero before requesting stopped cooling",
                        light.name
                    )));
                };
                if !observed.sleep && observed.intensity > 0 {
                    return Err(BleError::msg(format!(
                        "{}: switch the LEDs off or set brightness to zero before requesting stopped cooling",
                        light.name
                    )));
                }
            }
            self.apply_fans_batch(&stopped_fans, &initial_fans, signal, Some(&result))
                .await?;
        }
        for (light, _, _, state) in &actions {
            if state.fan.is_some()
                && let Some(entry) = result.get_mut(&light.key)
            {
                entry.fan = state.fan.clone();
            }
        }
        let ordered_lights: Vec<MeshLight> = actions.into_iter().map(|(l, _, _, _)| l).collect();
        Ok(in_order(&ordered_lights, result))
    }

    async fn apply_batch(
        &self,
        items: &[Prepared],
        signal: Option<&Signal>,
    ) -> Result<States<FixtureState>> {
        if items.is_empty() {
            return Ok(States::new());
        }
        if items.len() == 1 {
            let mut states = States::new();
            states.insert(
                items[0].light.key.clone(),
                self.apply(&items[0], signal).await?,
            );
            return Ok(states);
        }
        let link = &self.inner.link;
        let mut sent_keys = HashSet::with_capacity(items.len());
        let burst: Result<()> = async {
            if !link.ready() {
                link.connect().await?;
                self.inner.reach.lock().unwrap().connected();
            }
            for item in items {
                check(signal)?;
                link.send(item.light.address, &item.payload).await?;
                sent_keys.insert(item.light.key.clone());
            }
            Ok(())
        }
        .await;
        if let Err(error) = burst
            && signal.is_some_and(Signal::is_aborted)
        {
            return Err(error);
        }
        if !sent_keys.is_empty() {
            sleep(200, signal).await?;
        }
        let mut futs = Vec::with_capacity(items.len());
        for item in items {
            let this = self.clone();
            let was_sent = sent_keys.contains(&item.light.key);
            let addr = item.light.address;
            let expected = item.expected.clone();
            futs.push(async move {
                if !was_sent || !this.inner.link.ready() {
                    return Ok(None);
                }
                match this.inner.link.read_state(addr).await {
                    Ok(observed) if expected.matches(&observed) => {
                        this.heard(addr);
                        Ok(Some(observed))
                    }
                    Ok(_) => Ok(None),
                    Err(error) => {
                        if signal.is_some_and(Signal::is_aborted) {
                            Err(error)
                        } else {
                            Ok(None)
                        }
                    }
                }
            });
        }
        let fast_verify: Vec<Option<FixtureState>> = stream::iter(futs)
            .buffered(MESH_PIPELINE_WIDTH)
            .collect::<Vec<Result<Option<FixtureState>>>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;

        let mut states = States::new();
        for (item, verified) in items.iter().zip(fast_verify) {
            check(signal)?;
            let final_state = match verified {
                Some(observed) => observed,
                None => self.apply(item, signal).await?,
            };
            states.insert(item.light.key.clone(), final_state);
        }
        Ok(states)
    }

    /// Host-paced brightness fade that preserves each fixture's power state.
    pub async fn fade(
        &self,
        keys: Vec<String>,
        brightness: f64,
        seconds: f64,
        signal: Option<Signal>,
    ) -> Result<BatchResult> {
        let target = js_round(range(Some(brightness), "brightness", 0.0, 100.0)?) as u32 * 10;
        let duration = range(Some(seconds), "fade duration in seconds", 0.5, 20.0)? * 1000.0;
        if keys.is_empty() || !unique(&keys) {
            return Err(BleError::msg("Fade requires unique, nonempty targets"));
        }
        let lights = self.connected_lights(&keys)?;
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            this.ensure_link_ready().await?;
            let mut starts = Vec::with_capacity(lights.len());
            let mut stream = stream::iter(lights.into_iter().map(|light| {
                let this = this.clone();
                async move {
                    let state = this.read_state(light.address, signal).await?;
                    Ok::<_, BleError>((light, state))
                }
            }))
            .buffered(MESH_PIPELINE_WIDTH);
            while let Some(item) = stream.next().await {
                let (light, state) = item?;
                if state.mode == Mode::Effect {
                    return Err(BleError::msg(
                        "Stop native effects before starting a brightness fade",
                    ));
                }
                starts.push((light, state));
            }
            let steps = (duration / 500.0).ceil() as u32;
            this.hold_manual(&keys)?;
            let start = monotonic_ms();
            let run = async {
                let mut states = States::new();
                for step in 1..=steps {
                    let at = start as f64 + duration * f64::from(step) / f64::from(steps);
                    sleep((at - monotonic_ms() as f64).max(0.0) as u64, signal).await?;
                    for (light, state) in &starts {
                        check(signal)?;
                        let from = f64::from(state.intensity);
                        let intensity = js_round(
                            (from
                                + (f64::from(target) - from) * f64::from(step) / f64::from(steps))
                                / 10.0,
                        ) * 10.0;
                        this.inner
                            .link
                            .send(light.address, &brightness_packet(intensity)?)
                            .await?;
                    }
                }
                let mut futs = Vec::with_capacity(starts.len());
                for (light, state) in &starts {
                    let this = this.clone();
                    let addr = light.address;
                    let expected = Expected {
                        intensity: Some(target),
                        sleep: Some(state.sleep),
                        ..Expected::default()
                    };
                    futs.push(async move {
                        if !this.inner.link.ready() {
                            return Ok((expected, None));
                        }
                        match this.inner.link.read_state(addr).await {
                            Ok(observed) if expected.matches(&observed) => {
                                this.heard(addr);
                                Ok((expected, Some(observed)))
                            }
                            Ok(_) => Ok((expected, None)),
                            Err(error) => {
                                if signal.is_some_and(Signal::is_aborted) {
                                    Err(error)
                                } else {
                                    Ok((expected, None))
                                }
                            }
                        }
                    });
                }
                let fast_verify: Vec<(Expected, Option<FixtureState>)> = stream::iter(futs)
                    .buffered(MESH_PIPELINE_WIDTH)
                    .collect::<Vec<Result<_>>>()
                    .await
                    .into_iter()
                    .collect::<Result<Vec<_>>>()?;

                for ((light, _), (expected, observed)) in starts.iter().zip(fast_verify) {
                    let final_state = match observed {
                        Some(state) => state,
                        None => {
                            let item = Prepared {
                                light: light.clone(),
                                payload: brightness_packet(f64::from(target))?,
                                expected,
                            };
                            this.apply(&item, signal).await?
                        }
                    };
                    states.insert(light.key.clone(), final_state);
                }
                Ok::<_, BleError>(states)
            }
            .await;
            let states = run.map_err(|error| {
                BleError::msg(format!(
                    "Fade interrupted; lights may be at intermediate brightness: {error}"
                ))
            })?;
            Ok(BatchResult {
                delivery: Delivery::BatchedUnicast,
                states,
                trigger_request: None,
            })
        })
        .await
    }

    /// Smoothly transitions CCT, HSI or brightness.
    pub async fn transition(
        &self,
        keys: Vec<String>,
        action: &str,
        body: Args,
        seconds: f64,
        signal: Option<Signal>,
    ) -> Result<BatchResult> {
        if !["cct", "hsi", "brightness"].contains(&action) {
            return Err(BleError::msg("Transitions support cct, hsi or brightness"));
        }
        if keys.is_empty() || !unique(&keys) {
            return Err(BleError::msg("Transition requires unique targets"));
        }
        let lights = self.connected_lights(&keys)?;
        for light in &lights {
            validate_action(light, action, &body)?;
        }
        let action = action.to_owned();
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            this.ensure_link_ready().await?;
            let mut starts = States::new();
            let mut targets = States::new();
            let mut futs = Vec::with_capacity(lights.len());
            for light in &lights {
                let this = this.clone();
                let light = light.clone();
                futs.push(async move {
                    let state = this.read_state(light.address, signal).await?;
                    Ok::<_, BleError>((light, state))
                });
            }
            let mut stream = stream::iter(futs).buffered(MESH_PIPELINE_WIDTH);
            while let Some(item) = stream.next().await {
                let (light, state) = item?;
                let mut target = state.clone();
                this.prepare_packet(&light, &action, &body, &state)?
                    .expected
                    .apply_to(&mut target);
                target.sleep = state.sleep;
                if !capabilities(&light).gm_support {
                    target.gm = None;
                }
                starts.insert(light.key.clone(), state);
                targets.insert(light.key.clone(), target);
            }
            this.transition_now(starts, targets, seconds, signal).await
        })
        .await
    }

    /// Transitions to saved scene states.
    pub async fn transition_scene(
        &self,
        targets: States<FixtureState>,
        seconds: f64,
        signal: Option<Signal>,
    ) -> Result<BatchResult> {
        let keys: Vec<String> = targets.keys().cloned().collect();
        let lights = self.connected_lights(&keys)?;
        if lights.is_empty() {
            return Err(BleError::msg("Scene transition requires targets"));
        }
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            this.ensure_link_ready().await?;
            let mut starts = States::new();
            let mut futs = Vec::with_capacity(lights.len());
            for light in &lights {
                let this = this.clone();
                let light = light.clone();
                futs.push(async move {
                    let state = this.read_state(light.address, signal).await?;
                    Ok::<_, BleError>((light.key, state))
                });
            }
            let mut stream = stream::iter(futs).buffered(MESH_PIPELINE_WIDTH);
            while let Some(item) = stream.next().await {
                let (key, state) = item?;
                starts.insert(key, state);
            }
            this.transition_now(starts, targets, seconds, signal).await
        })
        .await
    }

    fn steady_body(light: &MeshLight, state: &FixtureState) -> Result<Args> {
        if state.mode == Mode::Effect {
            return Err(BleError::msg("Stop native effects before a transition"));
        }
        Ok(Self::steady_args(light, state))
    }

    fn mode_action(mode: Mode) -> &'static str {
        match mode {
            Mode::Cct => "cct",
            Mode::Hsi => "hsi",
            Mode::Effect => "effect",
        }
    }

    async fn transition_now(
        &self,
        starts: States<FixtureState>,
        targets: States<FixtureState>,
        seconds: f64,
        signal: Option<&Signal>,
    ) -> Result<BatchResult> {
        let duration = range(Some(seconds), "transition seconds", 0.5, 20.0)? * 1000.0;
        let keys: Vec<String> = targets.keys().cloned().collect();
        let lights = self.lights(&keys)?;
        for light in &lights {
            let (from, to) = (&starts[&light.key], &targets[&light.key]);
            validate_action(
                light,
                Self::mode_action(to.mode),
                &Self::steady_body(light, to)?,
            )?;
            Self::steady_body(light, from)?;
            if from.mode != to.mode && duration < 1000.0 {
                return Err(BleError::msg(
                    "Cross-mode transitions require at least one second",
                ));
            }
            if !capabilities(light).gm_support && to.gm.is_some_and(|gm| gm != 0) {
                return Err(BleError::msg("Target fixture does not support G/M"));
            }
            if let Some(target_fan) = &to.fan {
                validate_fan_setting(target_fan.mode, target_fan.rpm)?;
                if stopped_fan(target_fan.mode, target_fan.rpm) && !to.sleep && to.intensity > 0 {
                    return Err(BleError::msg(
                        "Stopped fan cannot accompany an emitting scene",
                    ));
                }
            }
        }
        self.ensure_link_ready().await?;
        let mut fan_futs = Vec::with_capacity(lights.len());
        for light in &lights {
            let this = self.clone();
            let addr = light.address;
            fan_futs.push(async move { this.read_fan(addr, signal).await });
        }
        let observed_fans: Vec<FanState> = stream::iter(fan_futs)
            .buffered(MESH_PIPELINE_WIDTH)
            .collect::<Vec<Result<FanState>>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;

        let mut initial_fans: HashMap<String, FanState> = HashMap::new();
        for (light, fan) in lights.iter().zip(observed_fans) {
            let (from, to) = (&starts[&light.key], &targets[&light.key]);
            if fan.high_temperature {
                return Err(thermal(light));
            }
            if let Some(target_fan) = &to.fan
                && !fan.supported.supports(target_fan.mode)
            {
                return Err(BleError::msg(format!(
                    "{} does not advertise {} fan mode",
                    light.name, target_fan.mode
                )));
            }
            let cooling_stopped = fan_mode_code(&fan, FanMode::Off)
                || (fan_mode_code(&fan, FanMode::Manual) && fan.speed == 0);
            let emitting = (!from.sleep && from.intensity > 0) || (!to.sleep && to.intensity > 0);
            let target_stops = to.fan.as_ref().is_none_or(|f| stopped_fan(f.mode, f.rpm));
            if cooling_stopped && emitting && target_stops {
                return Err(BleError::msg(format!(
                    "{}: select a cooling profile before increasing output",
                    light.name
                )));
            }
            initial_fans.insert(light.key.clone(), fan);
        }
        check(signal)?;
        let mut steady_starts = IndexMap::new();
        for light in &lights {
            let from = &starts[&light.key];
            if from.mode != Mode::Effect {
                steady_starts.insert(light.key.clone(), from.clone());
            }
        }
        self.hold_with_steady(
            &keys,
            self.manual_override_minutes(),
            false,
            true,
            steady_starts,
        )?;
        let non_stopped_fans: Vec<(MeshLight, FanMode, Option<u32>)> = lights
            .iter()
            .filter_map(|light| {
                let fan = targets[&light.key].fan.as_ref()?;
                (!stopped_fan(fan.mode, fan.rpm)).then(|| (light.clone(), fan.mode, fan.rpm))
            })
            .collect();
        if !non_stopped_fans.is_empty() {
            self.apply_fans_batch(&non_stopped_fans, &initial_fans, signal, None)
                .await?;
        }
        let steps = (duration / 500.0).ceil() as u32;
        let start = monotonic_ms();
        let run = async {
            let mut final_prepared = Vec::with_capacity(lights.len());
            for light in &lights {
                let to = &targets[&light.key];
                let mut body = Self::steady_body(light, to)?;
                if to.sleep {
                    body.insert("brightness".into(), json!(0));
                }
                final_prepared.push(self.prepare_packet(
                    light,
                    Self::mode_action(to.mode),
                    &body,
                    &starts[&light.key],
                )?);
            }
            for step in 1..=steps {
                let at = start as f64 + duration * f64::from(step) / f64::from(steps);
                sleep((at - monotonic_ms() as f64).max(0.0) as u64, signal).await?;
                for (index, light) in lights.iter().enumerate() {
                    check(signal)?;
                    let payload = if step == steps {
                        final_prepared[index].payload
                    } else {
                        let frame = interpolate_state(
                            &starts[&light.key],
                            &targets[&light.key],
                            f64::from(step) / f64::from(steps),
                        )?;
                        self.prepare_packet(
                            light,
                            Self::mode_action(frame.mode),
                            &Self::steady_body(light, &frame)?,
                            &starts[&light.key],
                        )?
                        .payload
                    };
                    self.inner.link.send(light.address, &payload).await?;
                }
            }
            // Direct verify tail: final step already sent the target steady frame.
            sleep(200, signal).await?;
            let mut verify_futs = Vec::with_capacity(final_prepared.len());
            for item in &final_prepared {
                let this = self.clone();
                let addr = item.light.address;
                let expected = item.expected.clone();
                verify_futs.push(async move {
                    if !this.inner.link.ready() {
                        return Ok(None);
                    }
                    match this.inner.link.read_state(addr).await {
                        Ok(observed) if expected.matches(&observed) => {
                            this.heard(addr);
                            Ok(Some(observed))
                        }
                        Ok(_) => Ok(None),
                        Err(error) => {
                            if signal.is_some_and(Signal::is_aborted) {
                                Err(error)
                            } else {
                                Ok(None)
                            }
                        }
                    }
                });
            }
            let fast_verify: Vec<Option<FixtureState>> = stream::iter(verify_futs)
                .buffered(MESH_PIPELINE_WIDTH)
                .collect::<Vec<Result<Option<FixtureState>>>>()
                .await
                .into_iter()
                .collect::<Result<Vec<_>>>()?;

            let mut result = States::new();
            for (item, verified) in final_prepared.iter().zip(fast_verify) {
                let final_state = match verified {
                    Some(observed) => observed,
                    None => self.apply(item, signal).await?,
                };
                result.insert(item.light.key.clone(), final_state);
            }

            let mut power_items = Vec::new();
            for light in &lights {
                let to = &targets[&light.key];
                if result[&light.key].sleep != to.sleep {
                    power_items.push(Prepared {
                        light: light.clone(),
                        payload: power_packet(!to.sleep),
                        expected: Expected {
                            sleep: Some(to.sleep),
                            ..Expected::default()
                        },
                    });
                }
            }
            if !power_items.is_empty() {
                for (key, updated) in self.apply_batch(&power_items, signal).await? {
                    result.insert(key, updated);
                }
            }

            let mut sleep_brightness_items = Vec::new();
            for light in &lights {
                let to = &targets[&light.key];
                if to.sleep && to.intensity != 0 {
                    sleep_brightness_items.push(Prepared {
                        light: light.clone(),
                        payload: brightness_packet(f64::from(to.intensity))?,
                        expected: Expected {
                            sleep: Some(true),
                            intensity: Some(to.intensity),
                            ..Expected::default()
                        },
                    });
                }
            }
            if !sleep_brightness_items.is_empty() {
                for (key, updated) in self.apply_batch(&sleep_brightness_items, signal).await? {
                    result.insert(key, updated);
                }
            }

            let stopped_fans: Vec<(MeshLight, FanMode, Option<u32>)> = lights
                .iter()
                .filter_map(|light| {
                    let fan = targets[&light.key].fan.as_ref()?;
                    stopped_fan(fan.mode, fan.rpm).then(|| (light.clone(), fan.mode, fan.rpm))
                })
                .collect();
            if !stopped_fans.is_empty() {
                for (light, _, _) in &stopped_fans {
                    let Some(observed) = result.get(&light.key) else {
                        return Err(BleError::msg(format!(
                            "{}: switch the LEDs off or set brightness to zero before requesting stopped cooling",
                            light.name
                        )));
                    };
                    if !observed.sleep && observed.intensity > 0 {
                        return Err(BleError::msg(format!(
                            "{}: switch the LEDs off or set brightness to zero before requesting stopped cooling",
                            light.name
                        )));
                    }
                }
                // Re-read fan telemetry after the transition fade (up to 20s) so thermal
                // protection activated mid-fade blocks stopped cooling before any fan write.
                let mut fresh_futs = Vec::with_capacity(stopped_fans.len());
                for (light, _, _) in &stopped_fans {
                    let this = self.clone();
                    let addr = light.address;
                    let key = light.key.clone();
                    fresh_futs.push(async move {
                        let fan = this.read_fan(addr, signal).await?;
                        Ok::<_, BleError>((key, fan))
                    });
                }
                let fresh_fans: HashMap<String, FanState> = stream::iter(fresh_futs)
                    .buffered(MESH_PIPELINE_WIDTH)
                    .collect::<Vec<Result<(String, FanState)>>>()
                    .await
                    .into_iter()
                    .collect::<Result<HashMap<_, _>>>()?;
                self.apply_fans_batch(&stopped_fans, &fresh_fans, signal, Some(&result))
                    .await?;
            }
            for light in &lights {
                let to = &targets[&light.key];
                if to.fan.is_some()
                    && let Some(entry) = result.get_mut(&light.key)
                {
                    entry.fan = to.fan.clone();
                }
            }
            Ok::<_, BleError>(in_order(&lights, result))
        }
        .await;
        let states = run.map_err(|error| {
            BleError::msg(format!(
                "Transition interrupted; fixtures may be at intermediate settings: {error}"
            ))
        })?;
        Ok(BatchResult {
            delivery: Delivery::BatchedUnicast,
            states,
            trigger_request: None,
        })
    }

    // ----- fans -----

    /// Reads (`mode` = None) or sets one fixture's fan profile.
    pub async fn fan(
        &self,
        key: &str,
        mode: Option<Value>,
        signal: Option<Signal>,
        rpm: Option<f64>,
    ) -> Result<FanState> {
        let mut states = self.fans(vec![key.to_owned()], mode, signal, rpm).await?;
        states
            .shift_remove(key)
            .ok_or_else(|| BleError::msg("No fan state returned"))
    }

    pub async fn fans(
        &self,
        keys: Vec<String>,
        mode: Option<Value>,
        signal: Option<Signal>,
        rpm: Option<f64>,
    ) -> Result<States<FanState>> {
        if keys.is_empty() || !unique(&keys) {
            return Err(BleError::msg(
                "Fan control requires unique, nonempty targets",
            ));
        }
        let lights = self.connected_lights(&keys)?;
        let desired = mode.as_ref().map(parse_fan_mode_value).transpose()?;
        let speed = match desired {
            None if rpm.is_some() => return Err(BleError::msg("RPM requires manual fan mode")),
            None => None,
            Some(desired) => validate_fan_rpm(desired, rpm)?.map(u32::from),
        };
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            this.ensure_link_ready().await?;
            let reads = if desired.is_some() {
                lights.clone()
            } else {
                this.by_reach(&lights)
            };
            let needs_stop_check = desired.is_some_and(|d| stopped_fan(d, speed));
            let pre_reads: Vec<(MeshLight, FanState, Option<FixtureState>)> =
                stream::iter(reads.into_iter().map(|light| {
                    let this = this.clone();
                    async move {
                        let (fan, lighting) = if needs_stop_check {
                            let (fan, lighting) = tokio::try_join!(
                                this.read_fan(light.address, signal),
                                this.read_state(light.address, signal),
                            )?;
                            (fan, Some(lighting))
                        } else {
                            (this.read_fan(light.address, signal).await?, None)
                        };
                        Ok::<_, BleError>((light, fan, lighting))
                    }
                }))
                .buffered(MESH_PIPELINE_WIDTH)
                .collect::<Vec<Result<_>>>()
                .await
                .into_iter()
                .collect::<Result<Vec<_>>>()?;

            let mut states = States::new();
            for (light, fan, lighting) in pre_reads {
                if let Some(desired) = desired {
                    if fan.high_temperature {
                        return Err(thermal(&light));
                    }
                    if !fan.supported.supports(desired) {
                        return Err(BleError::msg(format!(
                            "{} does not advertise {desired} fan mode",
                            light.name
                        )));
                    }
                    if needs_stop_check
                        && lighting
                            .as_ref()
                            .is_some_and(|l| !l.sleep && l.intensity > 0)
                    {
                        return Err(BleError::msg(format!(
                            "{}: switch the LEDs off or set brightness to zero before requesting stopped cooling",
                            light.name
                        )));
                    }
                }
                states.insert(light.key, fan);
            }
            let Some(desired) = desired else {
                return Ok(in_order(&lights, states));
            };

            let to_change: Vec<MeshLight> = lights
                .iter()
                .filter(|light| {
                    desired == FanMode::Manual
                        || !Self::fan_matches(&states[&light.key], desired, speed)
                })
                .cloned()
                .collect();
            if to_change.is_empty() {
                return Ok(in_order(&lights, states));
            }

            let packet_bytes = fan_packet(desired, speed.map(f64::from))?;
            let to_change_keys: HashSet<String> =
                to_change.iter().map(|l| l.key.clone()).collect();
            let mut verified: HashSet<String> = lights
                .iter()
                .filter(|l| !to_change_keys.contains(&l.key))
                .map(|l| l.key.clone())
                .collect();
            let wrap_error = |light: &MeshLight, error: BleError, verified: &HashSet<String>| {
                if lights.len() == 1 {
                    return error;
                }
                let done: Vec<&str> = lights
                    .iter()
                    .filter(|l| verified.contains(&l.key))
                    .map(|l| l.key.as_str())
                    .collect();
                BleError::msg(format!(
                    "Fan batch stopped at {}; verified targets: {}. Some profiles may have changed. {error}",
                    light.key,
                    if done.is_empty() {
                        "none".to_owned()
                    } else {
                        done.join(", ")
                    }
                ))
            };

            let mut sent: Vec<MeshLight> = Vec::with_capacity(to_change.len());
            let mut send_failure: Option<(MeshLight, BleError, bool)> = None;
            for light in &to_change {
                if let Err(abort_err) = check(signal) {
                    let target = sent.last().cloned().unwrap_or_else(|| light.clone());
                    send_failure = Some((target, abort_err, true));
                    break;
                }
                match this.inner.link.send(light.address, &packet_bytes).await {
                    Ok(()) => sent.push(light.clone()),
                    Err(error) => {
                        let aborted = signal.is_some_and(Signal::is_aborted);
                        send_failure = Some((light.clone(), error, aborted));
                        break;
                    }
                }
            }

            if let Some((ref target, ref err, true)) = send_failure {
                let mut first_err: Option<(MeshLight, BleError)> = None;
                for light in &sent {
                    match this
                        .recover_fan_after_failure(light, desired, speed, err.clone(), signal)
                        .await
                    {
                        Ok(state) => {
                            states.insert(light.key.clone(), state);
                            verified.insert(light.key.clone());
                        }
                        Err(recovered_err) => {
                            if matches!(recovered_err, BleError::Thermal(_)) {
                                return Err(wrap_error(light, recovered_err, &verified));
                            }
                            if first_err.is_none() {
                                first_err = Some((light.clone(), recovered_err));
                            }
                        }
                    }
                }
                if let Some((light, error)) = first_err {
                    return Err(wrap_error(&light, error, &verified));
                }
                return Err(wrap_error(target, err.clone(), &verified));
            }

            let sent_count = sent.len();
            let mut pending = sent;
            let mut first_failure: Option<(MeshLight, BleError)> = None;
            for _ in 0..5 {
                if pending.is_empty() {
                    break;
                }
                if let Err(error) = sleep(300, signal).await {
                    first_failure = Some((pending[0].clone(), error));
                    break;
                }
                let mut rb_futs = Vec::with_capacity(pending.len());
                for light in &pending {
                    let this = this.clone();
                    let light = light.clone();
                    rb_futs.push(async move {
                        let res = this.read_fan(light.address, signal).await;
                        (light, res)
                    });
                }
                let readbacks: Vec<(MeshLight, Result<FanState>)> = stream::iter(rb_futs)
                    .buffered(MESH_PIPELINE_WIDTH)
                    .collect()
                    .await;
                let mut next_pending = Vec::new();
                for (light, res) in readbacks {
                    match res {
                        Err(error) => {
                            if first_failure.is_none() {
                                first_failure = Some((light.clone(), error));
                            }
                            next_pending.push(light);
                        }
                        Ok(observed) => {
                            if observed.high_temperature {
                                return Err(wrap_error(&light, thermal(&light), &verified));
                            }
                            if Self::fan_matches(&observed, desired, speed) {
                                states.insert(light.key.clone(), observed);
                                verified.insert(light.key.clone());
                            } else {
                                next_pending.push(light);
                            }
                        }
                    }
                }
                pending = next_pending;
                if first_failure.is_some() {
                    break;
                }
            }

            if let Some((failed_light, send_err, false)) = send_failure {
                let mut first_pending_err: Option<(MeshLight, BleError)> = None;
                for light in pending.drain(..) {
                    let err = match &first_failure {
                        Some((f_light, f_err)) if f_light.key == light.key => f_err.clone(),
                        _ => BleError::msg(format!(
                            "{} fan {} did not verify",
                            light.name,
                            if desired == FanMode::Manual {
                                "mode/RPM"
                            } else {
                                "mode"
                            }
                        )),
                    };
                    match this
                        .recover_fan_after_failure(&light, desired, speed, err, signal)
                        .await
                    {
                        Ok(state) => {
                            states.insert(light.key.clone(), state);
                            verified.insert(light.key.clone());
                        }
                        Err(recovered_err) => {
                            if matches!(recovered_err, BleError::Thermal(_)) {
                                return Err(wrap_error(&light, recovered_err, &verified));
                            }
                            if first_pending_err.is_none() {
                                first_pending_err = Some((light, recovered_err));
                            }
                        }
                    }
                }
                match this
                    .recover_fan_after_failure(
                        &failed_light,
                        desired,
                        speed,
                        send_err.clone(),
                        signal,
                    )
                    .await
                {
                    Ok(state) => {
                        states.insert(failed_light.key.clone(), state);
                        verified.insert(failed_light.key.clone());
                    }
                    Err(recovered_err) => {
                        return Err(wrap_error(&failed_light, recovered_err, &verified));
                    }
                }
                if let Some((err_light, err)) = first_pending_err {
                    return Err(wrap_error(&err_light, err, &verified));
                }
                let unsent_keys: Vec<&str> = to_change[sent_count + 1..]
                    .iter()
                    .map(|l| l.key.as_str())
                    .collect();
                if !unsent_keys.is_empty() {
                    return Err(wrap_error(
                        &failed_light,
                        BleError::msg(format!(
                            "{send_err}; remaining targets were not updated: {}",
                            unsent_keys.join(", ")
                        )),
                        &verified,
                    ));
                }
            }

            if !pending.is_empty() {
                let (target, cause) = match first_failure {
                    Some((light, err)) => (light, err),
                    None => {
                        let light = pending[0].clone();
                        let err = BleError::msg(format!(
                            "{} fan {} did not verify",
                            light.name,
                            if desired == FanMode::Manual {
                                "mode/RPM"
                            } else {
                                "mode"
                            }
                        ));
                        (light, err)
                    }
                };
                let mut target_err: Option<BleError> = None;
                let mut first_other_err: Option<(MeshLight, BleError)> = None;
                for light in &pending {
                    let err = if light.key == target.key {
                        cause.clone()
                    } else {
                        BleError::msg(format!(
                            "{} fan {} did not verify",
                            light.name,
                            if desired == FanMode::Manual {
                                "mode/RPM"
                            } else {
                                "mode"
                            }
                        ))
                    };
                    match this
                        .recover_fan_after_failure(light, desired, speed, err, signal)
                        .await
                    {
                        Ok(state) => {
                            states.insert(light.key.clone(), state);
                            verified.insert(light.key.clone());
                        }
                        Err(recovered_err) => {
                            if matches!(recovered_err, BleError::Thermal(_)) {
                                return Err(wrap_error(light, recovered_err, &verified));
                            }
                            if light.key == target.key {
                                target_err = Some(recovered_err);
                            } else if first_other_err.is_none() {
                                first_other_err = Some((light.clone(), recovered_err));
                            }
                        }
                    }
                }
                if let Some(err) = target_err {
                    return Err(wrap_error(&target, err, &verified));
                }
                if let Some((light, err)) = first_other_err {
                    return Err(wrap_error(&light, err, &verified));
                }
                if let Some(unverified) = pending.iter().find(|l| !verified.contains(&l.key)) {
                    let err = if unverified.key == target.key {
                        cause
                    } else {
                        BleError::msg(format!(
                            "{} fan {} did not verify",
                            unverified.name,
                            if desired == FanMode::Manual {
                                "mode/RPM"
                            } else {
                                "mode"
                            }
                        ))
                    };
                    return Err(wrap_error(unverified, err, &verified));
                }
            }
            Ok(in_order(&lights, states))
        })
        .await
    }

    async fn recover_fan_after_failure(
        &self,
        light: &MeshLight,
        desired: FanMode,
        rpm: Option<u32>,
        error: BleError,
        signal: Option<&Signal>,
    ) -> Result<FanState> {
        if matches!(error, BleError::Thermal(_)) {
            return Err(error);
        }
        let link = &self.inner.link;
        let recovery = async {
            let mut recovery = self.read_fan(light.address, None).await?;
            if recovery.high_temperature {
                return Err(thermal(light));
            }
            if Self::fan_matches(&recovery, desired, rpm) && !signal.is_some_and(Signal::is_aborted)
            {
                return Ok(Some(recovery));
            }
            if !recovery.supported.smart {
                return Err(BleError::msg("Smart recovery is not advertised"));
            }
            if recovery.mode != FanMode::Smart.code() {
                link.send(light.address, &fan_packet(FanMode::Smart, None)?)
                    .await?;
                sleep(300, None).await?;
                recovery = self.read_fan(light.address, None).await?;
                if recovery.high_temperature {
                    return Err(thermal(light));
                }
                if recovery.mode != FanMode::Smart.code() {
                    return Err(BleError::msg("Smart cooling readback mismatch"));
                }
            }
            Ok(None)
        }
        .await;
        match recovery {
            Ok(Some(state)) => Ok(state),
            Ok(None) => Err(BleError::msg(format!(
                "{error}; Smart automatic cooling is confirmed"
            ))),
            Err(failure @ BleError::Thermal(_)) => Err(failure),
            Err(_) => Err(BleError::msg(format!(
                "{}: fan change and recovery could not be verified; inspect the fixture",
                light.name
            ))),
        }
    }

    async fn validate_fan(
        &self,
        light: &MeshLight,
        desired: FanMode,
        state: &FanState,
        rpm: Option<u32>,
        signal: Option<&Signal>,
    ) -> Result<()> {
        if state.high_temperature {
            return Err(thermal(light));
        }
        if !state.supported.supports(desired) {
            return Err(BleError::msg(format!(
                "{} does not advertise {desired} fan mode",
                light.name
            )));
        }
        if stopped_fan(desired, rpm) {
            let lighting = self.read_state(light.address, signal).await?;
            if !lighting.sleep && lighting.intensity > 0 {
                return Err(BleError::msg(format!(
                    "{}: switch the LEDs off or set brightness to zero before requesting stopped cooling",
                    light.name
                )));
            }
        }
        Ok(())
    }

    fn fan_matches(state: &FanState, desired: FanMode, rpm: Option<u32>) -> bool {
        state.mode == desired.code()
            && (desired != FanMode::Manual || Some(u32::from(state.speed)) == rpm)
    }

    async fn recover_fan_to_smart(
        &self,
        light: &MeshLight,
        desired: FanMode,
        rpm: Option<u32>,
        error: BleError,
        signal: Option<&Signal>,
    ) -> Result<FanState> {
        if matches!(error, BleError::Thermal(_)) {
            return Err(error);
        }
        let link = &self.inner.link;
        let recovery = async {
            let mut recovery = self.read_fan(light.address, None).await?;
            if recovery.high_temperature {
                return Err(thermal(light));
            }
            if Self::fan_matches(&recovery, desired, rpm) && !signal.is_some_and(Signal::is_aborted)
            {
                return Ok(Some(recovery));
            }
            if !recovery.supported.smart {
                return Err(BleError::msg("Smart recovery is not advertised"));
            }
            if recovery.mode != FanMode::Smart.code() {
                link.send(light.address, &fan_packet(FanMode::Smart, None)?)
                    .await?;
                sleep(300, None).await?;
                recovery = self.read_fan(light.address, None).await?;
                if recovery.high_temperature {
                    return Err(thermal(light));
                }
                if recovery.mode != FanMode::Smart.code() {
                    return Err(BleError::msg("Smart cooling readback mismatch"));
                }
            }
            Ok(None)
        }
        .await;
        match recovery {
            Ok(Some(state)) => Ok(state),
            Ok(None) => Err(BleError::msg(format!(
                "{error}; Smart automatic cooling is confirmed"
            ))),
            Err(failure @ BleError::Thermal(_)) => Err(failure),
            Err(_) => Err(BleError::msg(format!(
                "{}: fan change and recovery could not be verified; inspect the fixture",
                light.name
            ))),
        }
    }

    async fn apply_fans_batch(
        &self,
        items: &[(MeshLight, FanMode, Option<u32>)],
        initial_fans: &HashMap<String, FanState>,
        signal: Option<&Signal>,
        verified_lighting: Option<&States<FixtureState>>,
    ) -> Result<States<FanState>> {
        if items.is_empty() {
            return Ok(States::new());
        }
        let mut verified = States::new();
        let mut changing: Vec<(MeshLight, FanMode, Option<u32>)> = Vec::new();
        for (light, desired, rpm) in items {
            let initial = match initial_fans.get(&light.key) {
                Some(fan) => fan.clone(),
                None => self.read_fan(light.address, signal).await?,
            };
            if initial.high_temperature {
                return Err(thermal(light));
            }
            if !initial.supported.supports(*desired) {
                return Err(BleError::msg(format!(
                    "{} does not advertise {desired} fan mode",
                    light.name
                )));
            }
            if stopped_fan(*desired, *rpm) {
                match verified_lighting.and_then(|states| states.get(&light.key)) {
                    Some(observed) => {
                        if !observed.sleep && observed.intensity > 0 {
                            return Err(BleError::msg(format!(
                                "{}: switch the LEDs off or set brightness to zero before requesting stopped cooling",
                                light.name
                            )));
                        }
                    }
                    None => {
                        self.validate_fan(light, *desired, &initial, *rpm, signal)
                            .await?;
                    }
                }
            }
            if *desired != FanMode::Manual && Self::fan_matches(&initial, *desired, None) {
                verified.insert(light.key.clone(), initial);
            } else {
                changing.push((light.clone(), *desired, *rpm));
            }
        }
        if changing.is_empty() {
            return Ok(verified);
        }
        let mut prepared = Vec::with_capacity(changing.len());
        for (light, desired, rpm) in changing {
            let packet = fan_packet(desired, rpm.map(f64::from))?;
            prepared.push((light, desired, rpm, packet));
        }
        check(signal)?;
        let link = &self.inner.link;
        if !link.ready() {
            link.connect().await?;
            self.inner.reach.lock().unwrap().connected();
        }
        let mut sent_keys = HashSet::with_capacity(prepared.len());
        let mut send_errors: HashMap<String, BleError> = HashMap::new();
        let mut read_errors: HashMap<String, BleError> = HashMap::new();
        let mut retry_errors: HashMap<String, BleError> = HashMap::new();
        let mut thermal_keys: HashSet<String> = HashSet::new();
        let mut thermal_err: Option<BleError> = None;
        let mut aborted_err: Option<BleError> = None;
        let mut first_err: Option<BleError> = None;

        for (light, _, _, packet) in &prepared {
            if let Err(error) = check(signal) {
                aborted_err = Some(error);
                break;
            }
            match link.send(light.address, packet).await {
                Ok(()) => {
                    sent_keys.insert(light.key.clone());
                }
                Err(error) => {
                    let aborted = signal.is_some_and(Signal::is_aborted);
                    if aborted && aborted_err.is_none() {
                        aborted_err = Some(error.clone());
                    }
                    send_errors.insert(light.key.clone(), error);
                    if aborted {
                        break;
                    }
                }
            }
        }
        if aborted_err.is_none()
            && !sent_keys.is_empty()
            && let Err(error) = sleep(300, signal).await
        {
            aborted_err = Some(error);
        }
        if aborted_err.is_none() && !sent_keys.is_empty() {
            let sent_items: Vec<(MeshLight, FanMode, Option<u32>)> = prepared
                .iter()
                .filter(|(light, _, _, _)| sent_keys.contains(&light.key))
                .map(|(light, desired, rpm, _)| (light.clone(), *desired, *rpm))
                .collect();
            let sig = signal.cloned();
            let reads = map_bounded(sent_items, MESH_PIPELINE_WIDTH, |(light, desired, rpm)| {
                let this = self.clone();
                let sig = sig.clone();
                async move {
                    let res = this.read_fan(light.address, sig.as_ref()).await;
                    (light, desired, rpm, res)
                }
            })
            .await;
            for (light, desired, rpm, res) in reads {
                match res {
                    Ok(state) => {
                        if state.high_temperature {
                            thermal_keys.insert(light.key.clone());
                            if thermal_err.is_none() {
                                thermal_err = Some(thermal(&light));
                            }
                        } else if Self::fan_matches(&state, desired, rpm) {
                            verified.insert(light.key, state);
                        }
                    }
                    Err(error) => {
                        if signal.is_some_and(Signal::is_aborted) {
                            if aborted_err.is_none() {
                                aborted_err = Some(error);
                            }
                        } else {
                            read_errors.insert(light.key, error);
                        }
                    }
                }
            }
        }
        if aborted_err.is_none() && thermal_err.is_none() {
            for (light, desired, rpm, _) in &prepared {
                if verified.contains_key(&light.key)
                    || thermal_keys.contains(&light.key)
                    || !sent_keys.contains(&light.key)
                    || send_errors.contains_key(&light.key)
                    || read_errors.contains_key(&light.key)
                {
                    continue;
                }
                let retry = async {
                    for _ in 1..5 {
                        sleep(300, signal).await?;
                        let state = self.read_fan(light.address, signal).await?;
                        if state.high_temperature {
                            return Err(thermal(light));
                        }
                        if Self::fan_matches(&state, *desired, *rpm) {
                            return Ok(state);
                        }
                    }
                    Err(BleError::msg(format!(
                        "{} fan {} did not verify",
                        light.name,
                        if *desired == FanMode::Manual {
                            "mode/RPM"
                        } else {
                            "mode"
                        }
                    )))
                }
                .await;
                match retry {
                    Ok(state) => {
                        verified.insert(light.key.clone(), state);
                    }
                    Err(error @ BleError::Thermal(_)) => {
                        thermal_keys.insert(light.key.clone());
                        if thermal_err.is_none() {
                            thermal_err = Some(error);
                        }
                        break;
                    }
                    Err(error) if signal.is_some_and(Signal::is_aborted) => {
                        if aborted_err.is_none() {
                            aborted_err = Some(error);
                        }
                        break;
                    }
                    Err(error) => {
                        retry_errors.insert(light.key.clone(), error);
                    }
                }
            }
        }
        for (light, desired, rpm, _) in &prepared {
            if verified.contains_key(&light.key) || thermal_keys.contains(&light.key) {
                continue;
            }
            if !sent_keys.contains(&light.key) && !send_errors.contains_key(&light.key) {
                continue;
            }
            let cause = send_errors
                .remove(&light.key)
                .or_else(|| read_errors.remove(&light.key))
                .or_else(|| retry_errors.remove(&light.key))
                .or_else(|| aborted_err.clone())
                .unwrap_or_else(|| {
                    BleError::msg(format!(
                        "{} fan {} did not verify",
                        light.name,
                        if *desired == FanMode::Manual {
                            "mode/RPM"
                        } else {
                            "mode"
                        }
                    ))
                });
            match self
                .recover_fan_to_smart(light, *desired, *rpm, cause, signal)
                .await
            {
                Ok(state) => {
                    verified.insert(light.key.clone(), state);
                }
                Err(error @ BleError::Thermal(_)) => {
                    if thermal_err.is_none() {
                        thermal_err = Some(error);
                    }
                }
                Err(error) => {
                    if first_err.is_none() {
                        first_err = Some(error);
                    }
                }
            }
        }
        if let Some(error) = thermal_err {
            return Err(error);
        }
        if let Some(error) = first_err {
            return Err(error);
        }
        if let Some(error) = aborted_err {
            return Err(error);
        }
        Ok(verified)
    }

    // ----- automatic CCT, product info, configuration -----

    async fn reconcile_partial_sent(
        &self,
        sent_items: &[&Prepared],
        fatal_error: &BleError,
        waited_settle: bool,
        on_reconciled: &mut impl FnMut(&str, Option<&FixtureState>),
    ) {
        if sent_items.is_empty() {
            return;
        }
        if !fatal_error.is_unavailable() && self.inner.link.ready() {
            if !waited_settle {
                let _ = sleep(200, None).await;
            }
            let sent_owned: Vec<Prepared> = sent_items.iter().map(|item| (*item).clone()).collect();
            let reads = map_bounded(sent_owned, MESH_PIPELINE_WIDTH, |item| {
                let this = self.clone();
                async move {
                    if !this.inner.link.ready() {
                        return (item, Err(BleError::msg("BLE proxy is disconnected")));
                    }
                    let res = crate::clock::deadline(
                        this.inner.link.read_state(item.light.address),
                        1500,
                        "Cleanup readback",
                    )
                    .await;
                    (item, res)
                }
            })
            .await;
            for (item, res) in reads {
                match res {
                    Ok(observed) if item.expected.matches(&observed) => {
                        self.heard(item.light.address);
                        on_reconciled(&item.light.key, Some(&observed));
                    }
                    Ok(_) => {}
                    Err(_) => on_reconciled(&item.light.key, None),
                }
            }
        } else {
            for item in sent_items {
                on_reconciled(&item.light.key, None);
            }
        }
    }

    async fn apply_prepared_batch_isolated(
        &self,
        items: &[Prepared],
        signal: Option<&Signal>,
        propagate_unavailable: bool,
        reconcile_partial: bool,
        mut on_reconciled: impl FnMut(&str, Option<&FixtureState>),
    ) -> Result<IndexMap<String, Result<FixtureState>>> {
        let mut outcomes: IndexMap<String, Result<FixtureState>> = IndexMap::new();
        if items.is_empty() {
            return Ok(outcomes);
        }
        let should_rethrow = |error: &BleError| {
            signal.is_some_and(Signal::is_aborted)
                || (propagate_unavailable && error.is_unavailable())
        };
        if items.len() == 1 {
            let item = &items[0];
            match self.apply(item, signal).await {
                Ok(state) => {
                    on_reconciled(&item.light.key, Some(&state));
                    outcomes.insert(item.light.key.clone(), Ok(state));
                }
                Err(error) if should_rethrow(&error) => return Err(error),
                Err(error) => {
                    outcomes.insert(item.light.key.clone(), Err(error));
                }
            }
            return Ok(outcomes);
        }
        let mut sent_keys = HashSet::with_capacity(items.len());
        let mut sent_items: Vec<&Prepared> = Vec::with_capacity(items.len());
        let burst: Result<()> = async {
            self.ensure_link_ready().await?;
            for item in items {
                check(signal)?;
                self.inner
                    .link
                    .send(item.light.address, &item.payload)
                    .await?;
                sent_keys.insert(item.light.key.clone());
                sent_items.push(item);
            }
            Ok(())
        }
        .await;
        if let Err(error) = burst
            && should_rethrow(&error)
        {
            if reconcile_partial {
                self.reconcile_partial_sent(&sent_items, &error, false, &mut on_reconciled)
                    .await;
            }
            return Err(error);
        }
        if !sent_keys.is_empty()
            && let Err(error) = sleep(200, signal).await
        {
            if reconcile_partial {
                self.reconcile_partial_sent(&sent_items, &error, true, &mut on_reconciled)
                    .await;
            }
            return Err(error);
        }
        let mut verify_futs = Vec::with_capacity(items.len());
        for item in items {
            let this = self.clone();
            let was_sent = sent_keys.contains(&item.light.key);
            let addr = item.light.address;
            let expected = item.expected.clone();
            verify_futs.push(async move {
                if !was_sent || !this.inner.link.ready() {
                    return Ok(None);
                }
                match this.inner.link.read_state(addr).await {
                    Ok(observed) if expected.matches(&observed) => {
                        this.heard(addr);
                        Ok(Some(observed))
                    }
                    Ok(_) => Ok(None),
                    Err(error) if should_rethrow(&error) => Err(error),
                    Err(_) => Ok(None),
                }
            });
        }
        let fast_verify_results: Vec<Result<Option<FixtureState>>> = stream::iter(verify_futs)
            .buffered(MESH_PIPELINE_WIDTH)
            .collect()
            .await;

        let mut first_err: Option<BleError> = None;
        let mut retry_items = Vec::new();
        for (item, res) in items.iter().zip(fast_verify_results) {
            match res {
                Ok(Some(observed)) => {
                    on_reconciled(&item.light.key, Some(&observed));
                    outcomes.insert(item.light.key.clone(), Ok(observed));
                }
                Ok(None) => retry_items.push(item),
                Err(error) => {
                    if first_err.is_none() {
                        first_err = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_err {
            return Err(error);
        }
        for item in retry_items {
            match self.apply(item, signal).await {
                Ok(applied) => {
                    on_reconciled(&item.light.key, Some(&applied));
                    outcomes.insert(item.light.key.clone(), Ok(applied));
                }
                Err(error) if should_rethrow(&error) => return Err(error),
                Err(error) => {
                    outcomes.insert(item.light.key.clone(), Err(error));
                }
            }
        }
        Ok(outcomes)
    }

    async fn apply_automatic_white_off_batch(
        &self,
        items: Vec<(MeshLight, Args, FixtureState)>,
        pending_steady: &mut IndexMap<String, FixtureState>,
        pending_auto_off: &mut IndexMap<String, bool>,
        signal: Option<&Signal>,
        propagate_unavailable: bool,
    ) -> Result<IndexMap<String, Result<AutomaticResult>>> {
        struct Entry {
            light: MeshLight,
            latest: FixtureState,
            was_awake: bool,
            needs_park_from_sleep: bool,
            cct_error: Option<BleError>,
            failed: bool,
        }

        let mut outcomes: IndexMap<String, Result<AutomaticResult>> = IndexMap::new();
        if items.is_empty() {
            return Ok(outcomes);
        }

        let mut entries = Vec::with_capacity(items.len());
        let mut park_prepared = Vec::new();
        let mut park_index: HashMap<String, usize> = HashMap::new();

        for (light, body, state) in items {
            let caps = capabilities(&light);
            let min = f64::from(caps.cct_min);
            let needs_min_cct = state.mode != Mode::Cct || state.cct != Some(caps.cct_min);
            let was_awake = !state.sleep;
            let zero_brightness = body.get("brightness").and_then(Value::as_f64) == Some(0.0);
            let needs_park_from_sleep =
                state.sleep && needs_min_cct && (state.intensity == 0 || zero_brightness);
            let idx = entries.len();
            let mut entry = Entry {
                light: light.clone(),
                latest: state.clone(),
                was_awake,
                needs_park_from_sleep,
                cct_error: None,
                failed: false,
            };

            if was_awake && needs_min_cct {
                let current = f64::from(state.intensity) / 10.0;
                let brightness = body
                    .get("brightness")
                    .and_then(Value::as_f64)
                    .map_or(current, |requested| requested.min(current));
                if state.mode != Mode::Effect {
                    pending_steady.insert(light.key.clone(), state.clone());
                }
                let mut next = body.clone();
                next.insert("kelvin".into(), json!(min));
                next.insert("brightness".into(), json!(brightness));
                match self.prepare_packet(&light, "cct", &next, &state) {
                    Ok(prepared) => {
                        park_index.insert(light.key.clone(), idx);
                        park_prepared.push(prepared);
                    }
                    Err(error) => {
                        entry.cct_error = Some(error);
                    }
                }
            } else if needs_park_from_sleep {
                if state.mode != Mode::Effect {
                    pending_steady.insert(light.key.clone(), state.clone());
                }
                let mut next = body.clone();
                next.insert("kelvin".into(), json!(min));
                next.insert("brightness".into(), json!(0));
                match self.prepare_packet(&light, "cct", &next, &state) {
                    Ok(prepared) => {
                        park_index.insert(light.key.clone(), idx);
                        park_prepared.push(prepared);
                    }
                    Err(error) => {
                        entry.failed = true;
                        outcomes.insert(light.key.clone(), Err(error));
                    }
                }
            }
            entries.push(entry);
        }

        if !park_prepared.is_empty() {
            let park_results = self
                .apply_prepared_batch_isolated(
                    &park_prepared,
                    signal,
                    propagate_unavailable,
                    false,
                    |_, _| {},
                )
                .await?;
            for (key, res) in park_results {
                let Some(&idx) = park_index.get(&key) else {
                    continue;
                };
                let entry = &mut entries[idx];
                match res {
                    Ok(state) => {
                        entry.latest = state;
                    }
                    Err(error) if entry.was_awake => {
                        entry.cct_error = Some(error);
                    }
                    Err(error) => {
                        entry.failed = true;
                        outcomes.insert(key, Err(error));
                    }
                }
            }
        }

        let mut off_prepared = Vec::new();
        let mut off_index: HashMap<String, usize> = HashMap::new();
        for (idx, entry) in entries.iter().enumerate() {
            if entry.failed {
                continue;
            }
            if entry.was_awake || entry.needs_park_from_sleep {
                if entry.latest.mode != Mode::Effect {
                    pending_steady.insert(entry.light.key.clone(), entry.latest.clone());
                }
                let prepared =
                    self.prepare_packet(&entry.light, "off", &Args::new(), &entry.latest)?;
                off_index.insert(entry.light.key.clone(), idx);
                off_prepared.push(prepared);
            }
        }

        if !off_prepared.is_empty() {
            let off_results = self
                .apply_prepared_batch_isolated(
                    &off_prepared,
                    signal,
                    propagate_unavailable,
                    true,
                    |key, _| {
                        if !self.is_automatic_off(key) {
                            pending_auto_off.insert(key.to_owned(), true);
                        }
                    },
                )
                .await?;
            for (key, res) in off_results {
                let Some(&idx) = off_index.get(&key) else {
                    continue;
                };
                let entry = &mut entries[idx];
                match res {
                    Ok(mut state) => {
                        state.sleep = true;
                        entry.latest = state.clone();
                        if !self.is_automatic_off(&key) {
                            pending_auto_off.insert(key.clone(), true);
                        }
                        if let Some(error) = entry.cct_error.take() {
                            outcomes.insert(key, Err(error));
                        } else {
                            outcomes
                                .insert(key, Ok(AutomaticResult::applied(Strategy::Off, state)));
                        }
                    }
                    Err(error) => {
                        outcomes.insert(key, Err(error));
                    }
                }
            }
        }

        for entry in entries {
            if entry.failed || off_index.contains_key(&entry.light.key) {
                continue;
            }
            if !self.is_automatic_off(&entry.light.key) {
                pending_auto_off.insert(entry.light.key.clone(), true);
            }
            let mut final_state = entry.latest;
            final_state.sleep = true;
            outcomes.insert(
                entry.light.key,
                Ok(AutomaticResult::applied(Strategy::Off, final_state)),
            );
        }

        Ok(outcomes)
    }

    async fn apply_automatic_white_off(
        &self,
        light: &MeshLight,
        body: &Args,
        state: FixtureState,
        signal: Option<&Signal>,
    ) -> Result<AutomaticResult> {
        let caps = capabilities(light);
        let min = f64::from(caps.cct_min);
        let mut latest = state;
        let needs_min_cct = latest.mode != Mode::Cct || latest.cct != Some(caps.cct_min);
        let zero_brightness = body.get("brightness").and_then(Value::as_f64) == Some(0.0);
        if !latest.sleep {
            let mut cct_error = None;
            if needs_min_cct {
                let current = f64::from(latest.intensity) / 10.0;
                let brightness = body
                    .get("brightness")
                    .and_then(Value::as_f64)
                    .map_or(current, |requested| requested.min(current));
                let mut next = body.clone();
                next.insert("kelvin".into(), json!(min));
                next.insert("brightness".into(), json!(brightness));
                match self.prepare(light, "cct", &next, &latest) {
                    Ok(prepared) => match self.apply(&prepared, signal).await {
                        Ok(state) => latest = state,
                        Err(error) => cct_error = Some(error),
                    },
                    Err(error) => cct_error = Some(error),
                }
            }
            latest = self
                .apply(&self.prepare(light, "off", &Args::new(), &latest)?, signal)
                .await?;
            if let Some(error) = cct_error {
                self.set_automatic_off(&light.key, true)?;
                return Err(error);
            }
        } else if needs_min_cct && (latest.intensity == 0 || zero_brightness) {
            let mut next = body.clone();
            next.insert("kelvin".into(), json!(min));
            next.insert("brightness".into(), json!(0));
            latest = self
                .apply(&self.prepare(light, "cct", &next, &latest)?, signal)
                .await?;
            latest = self
                .apply(&self.prepare(light, "off", &Args::new(), &latest)?, signal)
                .await?;
        }
        self.set_automatic_off(&light.key, true)?;
        latest.sleep = true;
        Ok(AutomaticResult::applied(Strategy::Off, latest))
    }

    fn plan_automatic_target(
        &self,
        light: &MeshLight,
        kelvin: f64,
        body: &Args,
        state: &FixtureState,
    ) -> Result<(Strategy, Expected, Prepared)> {
        let caps = capabilities(light);
        let (min, max) = (f64::from(caps.cct_min), f64::from(caps.cct_max));
        let strategy = if caps.hsi_support && (kelvin < min || kelvin > max) {
            Strategy::Hsi
        } else {
            Strategy::Cct
        };
        let target_intensity = if body.contains_key("brightness") {
            js_round(range(arg(body, "brightness"), "brightness", 0.0, 100.0)?) as u32 * 10
        } else {
            state.intensity
        };
        let mut expected = Expected {
            sleep: Some(false),
            intensity: Some(target_intensity),
            ..Expected::default()
        };
        let mut hsi_target = None;
        if strategy == Strategy::Hsi {
            let target = kelvin_to_hsi_for(kelvin, Some(light.model))?;
            expected.mode = Some(Mode::Hsi);
            expected.hue = Some(
                (js_round(range(Some(f64::from(target.hue)), "hue", 0.0, 360.0)?) as u32) % 360,
            );
            expected.sat = Some(js_round(range(
                Some(f64::from(target.saturation)),
                "saturation",
                0.0,
                100.0,
            )?) as u32);
            hsi_target = Some(target);
        } else {
            expected.mode = Some(Mode::Cct);
            let cct = js_round(range(Some(kelvin.min(max)), "CCT", min, max)? / 100.0) * 100.0;
            expected.cct = Some(cct as u32);
            if caps.gm_support {
                let gm_val = arg(body, "gm").or(state.gm.map(f64::from)).or(Some(0.0));
                let gm = js_round(range(gm_val, "G/M", -100.0, 100.0)? / 10.0) * 10.0;
                expected.gm = Some(gm as i32);
            }
        }
        let prepared = if strategy == Strategy::Hsi {
            let target = hsi_target.unwrap();
            let mut next = object(json!({ "hue": target.hue, "saturation": target.saturation }));
            if let Some(brightness) = body.get("brightness") {
                next.insert("brightness".into(), brightness.clone());
            }
            self.prepare_packet(light, "hsi", &next, state)?
        } else {
            let mut next = body.clone();
            next.insert("kelvin".into(), json!(kelvin.min(max)));
            self.prepare_packet(light, "cct", &next, state)?
        };
        Ok((strategy, expected, prepared))
    }

    /// Applies a circadian target unless the fixture is held, off, overheating
    /// or has stopped cooling. White-only fixtures are switched off below their
    /// native range; the 150c simulates out-of-range CCT through HSI.
    pub async fn automatic_cct(
        &self,
        key: &str,
        body: Args,
        signal: Option<Signal>,
    ) -> Result<AutomaticResult> {
        let light = self.light(key)?;
        let kelvin = range(
            arg(&body, "kelvin"),
            "simulated CCT",
            SIMULATED_CCT_MIN,
            SIMULATED_CCT_MAX,
        )?;
        if body.contains_key("brightness") {
            range(arg(&body, "brightness"), "brightness", 0.0, 100.0)?;
        }
        if self.is_disconnected(&light.key) {
            return Ok(AutomaticResult::skipped(SkipReason::Disconnected));
        }
        let key = key.to_owned();
        let task_signal = signal.clone();
        self.serialize(signal, move |this| async move {
            let signal = task_signal.as_ref();
            if this.override_status(std::slice::from_ref(&key))?[&key] > 0 {
                return Ok(AutomaticResult::skipped(SkipReason::ManualOverride));
            }
            let state = this.read_state(light.address, signal).await?;
            let was_automatic_off = this.is_automatic_off(&key);
            if state.sleep && !was_automatic_off {
                return Ok(AutomaticResult::skipped(SkipReason::LightOff));
            }
            let caps = capabilities(&light);
            if kelvin < f64::from(caps.cct_min) && !caps.hsi_support {
                return this
                    .apply_automatic_white_off(&light, &body, state, signal)
                    .await;
            }
            let fan = this.read_fan(light.address, signal).await?;
            if fan.high_temperature {
                return Ok(AutomaticResult::skipped(SkipReason::ThermalProtection));
            }
            if fan_mode_code(&fan, FanMode::Off)
                || (fan_mode_code(&fan, FanMode::Manual) && fan.speed == 0)
            {
                return Ok(AutomaticResult::skipped(SkipReason::StoppedCooling));
            }
            let (strategy, expected, prepared) =
                this.plan_automatic_target(&light, kelvin, &body, &state)?;
            if expected.matches(&state) {
                this.remember_steady(&light, &state)?;
                this.set_automatic_off(&key, false)?;
                return Ok(AutomaticResult::applied(strategy, state));
            }
            this.remember_steady(&light, &state)?;
            let applied = this.apply(&prepared, signal).await?;
            this.set_automatic_off(&key, false)?;
            Ok(AutomaticResult::applied(strategy, applied))
        })
        .await
    }

    /// Batched circadian automatic-CCT update: pipelines state+fan pre-reads,
    /// commits steady-state history in one disk write, burst-sends changing
    /// fixtures, shares one 200 ms settle sleep, and pipelines verification
    /// readbacks while isolating per-fixture failures.
    pub async fn automatic_cct_scheduled_batch(
        &self,
        targets: Vec<(String, Args)>,
        signal: Option<Signal>,
    ) -> Result<IndexMap<String, Result<AutomaticResult>>> {
        if targets.is_empty() {
            return Ok(IndexMap::new());
        }
        let mut outcomes: IndexMap<String, Result<AutomaticResult>> = IndexMap::new();
        let mut active: Vec<(MeshLight, f64, Args)> = Vec::new();
        for (key, body) in targets {
            let parsed = (|| -> Result<(MeshLight, f64)> {
                let light = self.light(&key)?;
                let kelvin = range(
                    arg(&body, "kelvin"),
                    "simulated CCT",
                    SIMULATED_CCT_MIN,
                    SIMULATED_CCT_MAX,
                )?;
                if body.contains_key("brightness") {
                    range(arg(&body, "brightness"), "brightness", 0.0, 100.0)?;
                }
                Ok((light, kelvin))
            })();
            match parsed {
                Err(error) => {
                    outcomes.insert(key, Err(error));
                }
                Ok((light, kelvin)) => {
                    if self.is_disconnected(&light.key) {
                        outcomes
                            .insert(key, Ok(AutomaticResult::skipped(SkipReason::Disconnected)));
                    } else {
                        active.push((light, kelvin, body));
                    }
                }
            }
        }
        if active.is_empty() {
            return Ok(outcomes);
        }
        let task_signal = signal.clone();
        let batch_outcomes = self
            .serialize(signal, move |this| async move {
                let signal = task_signal.as_ref();
                let mut results: IndexMap<String, Result<AutomaticResult>> = IndexMap::new();
                let mut to_probe: Vec<(MeshLight, f64, Args)> = Vec::new();
                for (light, kelvin, body) in active {
                    if this.override_status(std::slice::from_ref(&light.key))?[&light.key] > 0 {
                        results.insert(
                            light.key,
                            Ok(AutomaticResult::skipped(SkipReason::ManualOverride)),
                        );
                    } else {
                        to_probe.push((light, kelvin, body));
                    }
                }
                if to_probe.is_empty() {
                    return Ok(results);
                }
                check(signal)?;
                if let Err(error) = this.ensure_link_ready().await {
                    let first_key = to_probe[0].0.key.clone();
                    results.insert(first_key, Err(error));
                    for (light, _, _) in to_probe.into_iter().skip(1) {
                        results.insert(
                            light.key,
                            Err(BleError::unavailable("BLE is unavailable", 0)),
                        );
                    }
                    return Ok(results);
                }

                enum PreRead {
                    Ok(FixtureState, Option<FanState>),
                    Err(BleError),
                }
                let mut pre_futs = Vec::with_capacity(to_probe.len());
                for (light, kelvin, _) in &to_probe {
                    let this = this.clone();
                    let light = light.clone();
                    let kelvin = *kelvin;
                    pre_futs.push(async move {
                        let caps = capabilities(&light);
                        let needs_white_off = kelvin < f64::from(caps.cct_min) && !caps.hsi_support;
                        if needs_white_off {
                            let state_res = match signal {
                                Some(sig) => {
                                    sig.check()?;
                                    tokio::select! {
                                        res = this.read_state(light.address, Some(sig)) => res,
                                        () = sig.cancelled() => Err(sig.reason()),
                                    }
                                }
                                None => this.read_state(light.address, None).await,
                            };
                            match state_res {
                                Ok(state) => Ok(PreRead::Ok(state, None)),
                                Err(error) if signal.is_some_and(Signal::is_aborted) => Err(error),
                                Err(error) => Ok(PreRead::Err(error)),
                            }
                        } else {
                            let link_fan = this.inner.link.clone();
                            let addr = light.address;
                            let state_fut = async {
                                match signal {
                                    Some(sig) => {
                                        sig.check()?;
                                        tokio::select! {
                                            res = this.read_state(addr, Some(sig)) => res,
                                            () = sig.cancelled() => Err(sig.reason()),
                                        }
                                    }
                                    None => this.read_state(addr, None).await,
                                }
                            };
                            let fan_fut = async {
                                let raw = match signal {
                                    Some(sig) => {
                                        sig.check()?;
                                        tokio::select! {
                                            res = link_fan.read_fan(addr) => res?,
                                            () = sig.cancelled() => return Err(sig.reason()),
                                        }
                                    }
                                    None => link_fan.read_fan(addr).await?,
                                };
                                Ok::<_, BleError>(describe_fan(&raw))
                            };
                            let (state_res, fan_res) = tokio::join!(state_fut, fan_fut);
                            if let Some(sig) = signal
                                && sig.is_aborted()
                            {
                                return Err(sig.reason());
                            }
                            match state_res {
                                Ok(state) => Ok(PreRead::Ok(state, fan_res.ok())),
                                Err(error) if signal.is_some_and(Signal::is_aborted) => Err(error),
                                Err(error) => Ok(PreRead::Err(error)),
                            }
                        }
                    });
                }
                let mut pre_reads = Vec::with_capacity(to_probe.len());
                let mut pre_stream = stream::iter(pre_futs).buffered(MESH_PIPELINE_WIDTH);
                while let Some(item) = pre_stream.next().await {
                    pre_reads.push(item?);
                }

                let mut patch = RuntimeUpdate::default();
                let mut to_apply: Vec<(MeshLight, Strategy, Prepared)> = Vec::new();
                let mut white_off_items: Vec<(MeshLight, Args, FixtureState)> = Vec::new();

                for ((light, kelvin, body), pre) in to_probe.into_iter().zip(pre_reads) {
                    let (state, fan_opt) = match pre {
                        PreRead::Ok(state, fan_opt) => (state, fan_opt),
                        PreRead::Err(error) => {
                            results.insert(light.key, Err(error));
                            continue;
                        }
                    };
                    let was_automatic_off = this.is_automatic_off(&light.key);
                    if state.sleep && !was_automatic_off {
                        results.insert(
                            light.key,
                            Ok(AutomaticResult::skipped(SkipReason::LightOff)),
                        );
                        continue;
                    }
                    let caps = capabilities(&light);
                    if kelvin < f64::from(caps.cct_min) && !caps.hsi_support {
                        white_off_items.push((light, body, state));
                        continue;
                    }
                    let fan = match fan_opt {
                        Some(fan) => fan,
                        None => {
                            let fan_res = match signal {
                                Some(sig) => {
                                    sig.check()?;
                                    tokio::select! {
                                        res = this.read_fan(light.address, Some(sig)) => res,
                                        () = sig.cancelled() => Err(sig.reason()),
                                    }
                                }
                                None => this.read_fan(light.address, None).await,
                            };
                            match fan_res {
                                Ok(fan) => fan,
                                Err(error) if signal.is_some_and(Signal::is_aborted) => {
                                    return Err(error);
                                }
                                Err(error) => {
                                    results.insert(light.key, Err(error));
                                    continue;
                                }
                            }
                        }
                    };
                    if fan.high_temperature {
                        results.insert(
                            light.key,
                            Ok(AutomaticResult::skipped(SkipReason::ThermalProtection)),
                        );
                        continue;
                    }
                    if fan_mode_code(&fan, FanMode::Off)
                        || (fan_mode_code(&fan, FanMode::Manual) && fan.speed == 0)
                    {
                        results.insert(
                            light.key,
                            Ok(AutomaticResult::skipped(SkipReason::StoppedCooling)),
                        );
                        continue;
                    }
                    let (strategy, expected, prepared) =
                        match this.plan_automatic_target(&light, kelvin, &body, &state) {
                            Ok(plan) => plan,
                            Err(error) => {
                                results.insert(light.key, Err(error));
                                continue;
                            }
                        };
                    if state.mode != Mode::Effect {
                        patch.steady.insert(light.key.clone(), state.clone());
                    }
                    if expected.matches(&state) {
                        if was_automatic_off {
                            patch.automatic_off.insert(light.key.clone(), false);
                        }
                        results.insert(light.key, Ok(AutomaticResult::applied(strategy, state)));
                        continue;
                    }
                    to_apply.push((light, strategy, prepared));
                }

                if !patch.steady.is_empty() || !patch.automatic_off.is_empty() {
                    let steady_copy = patch.steady.clone();
                    let clear_keys: Vec<String> = patch.automatic_off.keys().cloned().collect();
                    if let Some(history) = &this.inner.history {
                        history.update_runtime(patch)?;
                    }
                    if !steady_copy.is_empty() {
                        let mut steady_map = this.inner.steady.lock().unwrap();
                        for (k, v) in steady_copy {
                            steady_map.insert(k, v);
                        }
                    }
                    if !clear_keys.is_empty() {
                        let mut auto_off = this.inner.automatic_off.lock().unwrap();
                        for k in clear_keys {
                            auto_off.remove(&k);
                        }
                    }
                }

                let mut post_steady: IndexMap<String, FixtureState> = IndexMap::new();
                let mut post_auto_off: IndexMap<String, bool> = IndexMap::new();
                let post_outcome: Result<()> = async {
                    if !to_apply.is_empty() {
                        let mut sent = HashSet::with_capacity(to_apply.len());
                        let burst: Result<()> = async {
                            this.ensure_link_ready().await?;
                            for (light, _, prepared) in &to_apply {
                                check(signal)?;
                                this.inner
                                    .link
                                    .send(light.address, &prepared.payload)
                                    .await?;
                                sent.insert(light.key.clone());
                            }
                            Ok(())
                        }
                        .await;
                        if let Err(error) = burst
                            && signal.is_some_and(Signal::is_aborted)
                        {
                            return Err(error);
                        }
                        if !sent.is_empty() {
                            sleep(200, signal).await?;
                        }
                        let mut verify_futs = Vec::with_capacity(to_apply.len());
                        for (light, _, prepared) in &to_apply {
                            let this = this.clone();
                            let was_sent = sent.contains(&light.key);
                            let addr = light.address;
                            let expected = prepared.expected.clone();
                            verify_futs.push(async move {
                                if !was_sent || !this.inner.link.ready() {
                                    return Ok(None);
                                }
                                match this.inner.link.read_state(addr).await {
                                    Ok(observed) if expected.matches(&observed) => {
                                        this.heard(addr);
                                        Ok(Some(observed))
                                    }
                                    Ok(_) => Ok(None),
                                    Err(error) if signal.is_some_and(Signal::is_aborted) => {
                                        Err(error)
                                    }
                                    Err(_) => Ok(None),
                                }
                            });
                        }
                        let fast_verify: Vec<Option<FixtureState>> = stream::iter(verify_futs)
                            .buffered(MESH_PIPELINE_WIDTH)
                            .collect::<Vec<Result<Option<FixtureState>>>>()
                            .await
                            .into_iter()
                            .collect::<Result<Vec<_>>>()?;

                        for ((light, strategy, prepared), verified) in
                            to_apply.into_iter().zip(fast_verify)
                        {
                            match verified {
                                Some(observed) => {
                                    if this.is_automatic_off(&light.key) {
                                        post_auto_off.insert(light.key.clone(), false);
                                    }
                                    results.insert(
                                        light.key,
                                        Ok(AutomaticResult::applied(strategy, observed)),
                                    );
                                }
                                None => match this.apply(&prepared, signal).await {
                                    Ok(applied) => {
                                        if this.is_automatic_off(&light.key) {
                                            post_auto_off.insert(light.key.clone(), false);
                                        }
                                        results.insert(
                                            light.key,
                                            Ok(AutomaticResult::applied(strategy, applied)),
                                        );
                                    }
                                    Err(error) if signal.is_some_and(Signal::is_aborted) => {
                                        return Err(error);
                                    }
                                    Err(error) => {
                                        results.insert(light.key, Err(error));
                                    }
                                },
                            }
                        }
                    }

                    if !white_off_items.is_empty() {
                        let white_outcomes = this
                            .apply_automatic_white_off_batch(
                                white_off_items,
                                &mut post_steady,
                                &mut post_auto_off,
                                signal,
                                false,
                            )
                            .await?;
                        results.extend(white_outcomes);
                    }
                    Ok(())
                }
                .await;
                let committed = this.commit_runtime_batch(post_steady, post_auto_off);
                post_outcome?;
                committed?;
                Ok(results)
            })
            .await?;
        outcomes.extend(batch_outcomes);
        Ok(outcomes)
    }

    /// Applies circadian targets across multiple fixtures in a single serialized
    /// turn: pipelined state/fan reads (`W=6`), burst-sent writes with one shared
    /// 200 ms settle sleep, pipelined verify, and a single batched disk commit.
    pub async fn automatic_cct_batch(
        &self,
        targets: Vec<AutomaticTarget>,
        signal: Option<Signal>,
    ) -> Result<States<AutomaticBatchItem>> {
        if targets.is_empty() {
            return Err(BleError::msg(
                "Automatic CCT batch requires nonempty targets",
            ));
        }
        let mut seen = HashSet::with_capacity(targets.len());
        let mut validated = Vec::with_capacity(targets.len());
        for target in targets {
            if !seen.insert(target.key.clone()) {
                return Err(BleError::msg(format!(
                    "Duplicate automatic CCT target: {}",
                    target.key
                )));
            }
            let light = self.light(&target.key)?;
            let kelvin = range(
                Some(target.kelvin),
                "simulated CCT",
                SIMULATED_CCT_MIN,
                SIMULATED_CCT_MAX,
            )?;
            let brightness = match target.brightness {
                Some(b) => Some(range(Some(b), "brightness", 0.0, 100.0)?),
                None => None,
            };
            let gm = match target.gm {
                Some(g) => Some(range(Some(g), "G/M", -100.0, 100.0)?),
                None => None,
            };
            validated.push((light, kelvin, brightness, gm));
        }
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let signal = task_signal.as_ref();
            let target_lights: Vec<MeshLight> = validated
                .iter()
                .map(|(light, _, _, _)| light.clone())
                .collect();
            let all_keys: Vec<String> = target_lights.iter().map(|l| l.key.clone()).collect();
            let overrides = this.override_status(&all_keys)?;

            let mut results: States<AutomaticBatchItem> = States::new();
            let mut pending_steady: IndexMap<String, FixtureState> = IndexMap::new();
            let mut pending_auto_off: IndexMap<String, bool> = IndexMap::new();
            let mut eligible = Vec::new();
            for item in validated {
                let key = &item.0.key;
                if this.is_disconnected(key) {
                    results.insert(
                        key.clone(),
                        AutomaticBatchItem::Outcome(AutomaticResult::skipped(
                            SkipReason::Disconnected,
                        )),
                    );
                } else if overrides[key] > 0 {
                    results.insert(
                        key.clone(),
                        AutomaticBatchItem::Outcome(AutomaticResult::skipped(
                            SkipReason::ManualOverride,
                        )),
                    );
                } else {
                    eligible.push(item);
                }
            }
            if eligible.is_empty() {
                return Ok(in_order(&target_lights, results));
            }

            if !this.inner.link.ready() {
                this.inner
                    .link
                    .connect()
                    .await
                    .map_err(|error| match error {
                        BleError::Unavailable { .. } => error,
                        other => BleError::unavailable(other.to_string(), 0),
                    })?;
                this.inner.reach.lock().unwrap().connected();
            }

            let outcome: Result<()> = async {
                // Phase 1: pipelined state reads ordered by reachability.
                let eligible_lights: Vec<MeshLight> =
                    eligible.iter().map(|(l, _, _, _)| l.clone()).collect();
                let ordered_lights = this.by_reach(&eligible_lights);
                let state_reads = map_bounded(ordered_lights, MESH_PIPELINE_WIDTH, |light| {
                    let this = this.clone();
                    let sig = task_signal.clone();
                    async move {
                        let res = this.read_state(light.address, sig.as_ref()).await;
                        (light.key, res)
                    }
                })
                .await;
                let mut state_by_key: HashMap<String, FixtureState> = HashMap::new();
                for (key, res) in state_reads {
                    match res {
                        Ok(state) => {
                            state_by_key.insert(key, state);
                        }
                        Err(error) => {
                            if signal.is_some_and(Signal::is_aborted) || error.is_unavailable() {
                                return Err(error);
                            }
                            results.insert(
                                key,
                                AutomaticBatchItem::Error {
                                    error: error.to_string(),
                                },
                            );
                        }
                    }
                }

                let mut off_queue = Vec::new();
                let mut fan_read_queue = Vec::new();
                for (light, kelvin, brightness, gm) in eligible {
                    let Some(state) = state_by_key.remove(&light.key) else {
                        continue;
                    };
                    let was_automatic_off = this.is_automatic_off(&light.key);
                    if state.sleep && !was_automatic_off {
                        results.insert(
                            light.key,
                            AutomaticBatchItem::Outcome(AutomaticResult::skipped(
                                SkipReason::LightOff,
                            )),
                        );
                        continue;
                    }
                    let caps = capabilities(&light);
                    if kelvin < f64::from(caps.cct_min) && !caps.hsi_support {
                        off_queue.push((light, kelvin, brightness, gm, state));
                    } else {
                        fan_read_queue.push((light, kelvin, brightness, gm, state));
                    }
                }

                // Phase 2: pipelined fan reads.
                let mut fan_by_key: HashMap<String, FanState> = HashMap::new();
                if !fan_read_queue.is_empty() {
                    let fan_lights: Vec<MeshLight> = fan_read_queue
                        .iter()
                        .map(|(l, _, _, _, _)| l.clone())
                        .collect();
                    let fan_reads = map_bounded(fan_lights, MESH_PIPELINE_WIDTH, |light| {
                        let this = this.clone();
                        let sig = task_signal.clone();
                        async move {
                            let res = this.read_fan(light.address, sig.as_ref()).await;
                            (light.key, res)
                        }
                    })
                    .await;
                    for (key, res) in fan_reads {
                        match res {
                            Ok(fan) => {
                                fan_by_key.insert(key, fan);
                            }
                            Err(error) => {
                                if signal.is_some_and(Signal::is_aborted) || error.is_unavailable()
                                {
                                    return Err(error);
                                }
                                results.insert(
                                    key,
                                    AutomaticBatchItem::Error {
                                        error: error.to_string(),
                                    },
                                );
                            }
                        }
                    }
                }

                let mut write_queue: Vec<(Strategy, Prepared)> = Vec::new();
                for (light, kelvin, brightness, gm, state) in fan_read_queue {
                    let Some(fan) = fan_by_key.remove(&light.key) else {
                        continue;
                    };
                    if fan.high_temperature {
                        results.insert(
                            light.key,
                            AutomaticBatchItem::Outcome(AutomaticResult::skipped(
                                SkipReason::ThermalProtection,
                            )),
                        );
                        continue;
                    }
                    if fan_mode_code(&fan, FanMode::Off)
                        || (fan_mode_code(&fan, FanMode::Manual) && fan.speed == 0)
                    {
                        results.insert(
                            light.key,
                            AutomaticBatchItem::Outcome(AutomaticResult::skipped(
                                SkipReason::StoppedCooling,
                            )),
                        );
                        continue;
                    }
                    let caps = capabilities(&light);
                    let (min, max) = (f64::from(caps.cct_min), f64::from(caps.cct_max));
                    let strategy = if caps.hsi_support && (kelvin < min || kelvin > max) {
                        Strategy::Hsi
                    } else {
                        Strategy::Cct
                    };
                    let target_intensity = match brightness {
                        Some(b) => js_round(b) as u32 * 10,
                        None => state.intensity,
                    };
                    let mut expected = Expected {
                        sleep: Some(false),
                        intensity: Some(target_intensity),
                        ..Expected::default()
                    };
                    let mut hsi_target = None;
                    if strategy == Strategy::Hsi {
                        let target = kelvin_to_hsi_for(kelvin, Some(light.model))?;
                        expected.mode = Some(Mode::Hsi);
                        expected.hue = Some(
                            (js_round(range(Some(f64::from(target.hue)), "hue", 0.0, 360.0)?)
                                as u32)
                                % 360,
                        );
                        expected.sat = Some(js_round(range(
                            Some(f64::from(target.saturation)),
                            "saturation",
                            0.0,
                            100.0,
                        )?) as u32);
                        hsi_target = Some(target);
                    } else {
                        expected.mode = Some(Mode::Cct);
                        let cct = js_round(range(Some(kelvin.min(max)), "CCT", min, max)? / 100.0)
                            * 100.0;
                        expected.cct = Some(cct as u32);
                        if caps.gm_support {
                            let gm_val = gm.or(state.gm.map(f64::from)).or(Some(0.0));
                            let gm_rounded =
                                js_round(range(gm_val, "G/M", -100.0, 100.0)? / 10.0) * 10.0;
                            expected.gm = Some(gm_rounded as i32);
                        }
                    }
                    if expected.matches(&state) {
                        if state.mode != Mode::Effect {
                            pending_steady.insert(light.key.clone(), state.clone());
                        }
                        if this.is_automatic_off(&light.key) {
                            pending_auto_off.insert(light.key.clone(), false);
                        }
                        results.insert(
                            light.key,
                            AutomaticBatchItem::Outcome(AutomaticResult::applied(strategy, state)),
                        );
                        continue;
                    }
                    if state.mode != Mode::Effect {
                        pending_steady.insert(light.key.clone(), state.clone());
                    }
                    let prepared = if strategy == Strategy::Hsi {
                        let target = hsi_target.unwrap();
                        let mut next =
                            object(json!({ "hue": target.hue, "saturation": target.saturation }));
                        if let Some(b) = brightness {
                            next.insert("brightness".into(), json!(b));
                        }
                        this.prepare_packet(&light, "hsi", &next, &state)?
                    } else {
                        let mut next = Args::new();
                        next.insert("kelvin".into(), json!(kelvin.min(max)));
                        if let Some(b) = brightness {
                            next.insert("brightness".into(), json!(b));
                        }
                        if let Some(g) = gm {
                            next.insert("gm".into(), json!(g));
                        }
                        this.prepare_packet(&light, "cct", &next, &state)?
                    };
                    write_queue.push((strategy, prepared));
                }

                // Phase 3: white-only fixtures below native CCT range (batched park + power off).
                if !off_queue.is_empty() {
                    let white_items: Vec<(MeshLight, Args, FixtureState)> = off_queue
                        .into_iter()
                        .map(|(light, kelvin, brightness, gm, state)| {
                            let mut body = Args::new();
                            body.insert("kelvin".into(), json!(kelvin));
                            if let Some(b) = brightness {
                                body.insert("brightness".into(), json!(b));
                            }
                            if let Some(g) = gm {
                                body.insert("gm".into(), json!(g));
                            }
                            (light, body, state)
                        })
                        .collect();
                    let white_outcomes = this
                        .apply_automatic_white_off_batch(
                            white_items,
                            &mut pending_steady,
                            &mut pending_auto_off,
                            signal,
                            true,
                        )
                        .await?;
                    for (key, res) in white_outcomes {
                        match res {
                            Ok(applied) => {
                                results.insert(key, AutomaticBatchItem::Outcome(applied));
                            }
                            Err(error) => {
                                results.insert(
                                    key,
                                    AutomaticBatchItem::Error {
                                        error: error.to_string(),
                                    },
                                );
                            }
                        }
                    }
                }

                // Phase 4: burst-send changing targets + 1 shared 200ms settle + pipelined verify.
                if write_queue.len() == 1 {
                    let (strategy, prepared) = write_queue.remove(0);
                    let key = prepared.light.key.clone();
                    match this.apply(&prepared, signal).await {
                        Ok(applied) => {
                            if this.is_automatic_off(&key) {
                                pending_auto_off.insert(key.clone(), false);
                            }
                            results.insert(
                                key,
                                AutomaticBatchItem::Outcome(AutomaticResult::applied(
                                    strategy, applied,
                                )),
                            );
                        }
                        Err(error) => {
                            if signal.is_some_and(Signal::is_aborted) || error.is_unavailable() {
                                return Err(error);
                            }
                            results.insert(
                                key,
                                AutomaticBatchItem::Error {
                                    error: error.to_string(),
                                },
                            );
                        }
                    }
                } else if write_queue.len() > 1 {
                    let mut sent_keys = HashSet::with_capacity(write_queue.len());
                    let burst: Result<()> = async {
                        if !this.inner.link.ready() {
                            this.inner.link.connect().await?;
                            this.inner.reach.lock().unwrap().connected();
                        }
                        for (_, prepared) in &write_queue {
                            check(signal)?;
                            this.inner
                                .link
                                .send(prepared.light.address, &prepared.payload)
                                .await?;
                            sent_keys.insert(prepared.light.key.clone());
                        }
                        Ok(())
                    }
                    .await;
                    if let Err(error) = burst
                        && (signal.is_some_and(Signal::is_aborted) || error.is_unavailable())
                    {
                        return Err(error);
                    }
                    if !sent_keys.is_empty() {
                        sleep(200, signal).await?;
                    }
                    let sent_items: Vec<Prepared> = write_queue
                        .iter()
                        .filter(|(_, p)| sent_keys.contains(&p.light.key))
                        .map(|(_, p)| p.clone())
                        .collect();
                    let mut verified_map: HashMap<String, FixtureState> = HashMap::new();
                    if !sent_items.is_empty() {
                        let reads = map_bounded(sent_items, MESH_PIPELINE_WIDTH, |item| {
                            let this = this.clone();
                            let sig = task_signal.clone();
                            async move {
                                let res = this.read_state(item.light.address, sig.as_ref()).await;
                                (item, res)
                            }
                        })
                        .await;
                        for (item, res) in reads {
                            match res {
                                Ok(observed) if item.expected.matches(&observed) => {
                                    verified_map.insert(item.light.key, observed);
                                }
                                Err(error)
                                    if signal.is_some_and(Signal::is_aborted)
                                        || error.is_unavailable() =>
                                {
                                    return Err(error);
                                }
                                _ => {}
                            }
                        }
                    }
                    for (strategy, prepared) in write_queue {
                        let key = prepared.light.key.clone();
                        if let Some(observed) = verified_map.remove(&key) {
                            if this.is_automatic_off(&key) {
                                pending_auto_off.insert(key.clone(), false);
                            }
                            results.insert(
                                key,
                                AutomaticBatchItem::Outcome(AutomaticResult::applied(
                                    strategy, observed,
                                )),
                            );
                        } else {
                            match this.apply(&prepared, signal).await {
                                Ok(applied) => {
                                    if this.is_automatic_off(&key) {
                                        pending_auto_off.insert(key.clone(), false);
                                    }
                                    results.insert(
                                        key,
                                        AutomaticBatchItem::Outcome(AutomaticResult::applied(
                                            strategy, applied,
                                        )),
                                    );
                                }
                                Err(error) => {
                                    if signal.is_some_and(Signal::is_aborted)
                                        || error.is_unavailable()
                                    {
                                        return Err(error);
                                    }
                                    results.insert(
                                        key,
                                        AutomaticBatchItem::Error {
                                            error: error.to_string(),
                                        },
                                    );
                                }
                            }
                        }
                    }
                }

                Ok(())
            }
            .await;

            // Phase 5: single batched disk commit (always persisted even on early abort/unavailable).
            let committed = this.commit_runtime_batch(pending_steady, pending_auto_off);
            outcome?;
            committed?;
            Ok(in_order(&target_lights, results))
        })
        .await
    }

    pub async fn product_info(&self, key: &str) -> Result<ProductInfo> {
        let light = self.light(key)?;
        self.ensure_connected(&light)?;
        self.serialize_explicit(None, move |this| async move {
            let link = this.inner.link.clone();
            this.telemetry(light.address, None, || {
                link.read_product_info(light.address)
            })
            .await
        })
        .await
    }

    pub async fn product_info_batch(
        &self,
        keys: Vec<String>,
        signal: Option<Signal>,
    ) -> Result<States<ProductInfo>> {
        if keys.is_empty() || !unique(&keys) {
            return Err(BleError::msg(
                "Product information batch requires unique, nonempty targets",
            ));
        }
        let lights = self.connected_lights(&keys)?;
        let task_signal = signal.clone();
        self.serialize_explicit(signal, move |this| async move {
            let ordered = this.by_reach(&lights);
            let entries = try_map_bounded(ordered, MESH_PIPELINE_WIDTH, |light| {
                let this = this.clone();
                let sig = task_signal.clone();
                async move {
                    let link = this.inner.link.clone();
                    let info = this
                        .telemetry(light.address, sig.as_ref(), || {
                            link.read_product_info(light.address)
                        })
                        .await?;
                    Ok((light.key, info))
                }
            })
            .await?;
            let result: States<ProductInfo> = entries.into_iter().collect();
            Ok(in_order(&lights, result))
        })
        .await
    }

    pub async fn discover_unprovisioned(&self) -> Result<Vec<UnprovisionedDevice>> {
        self.serialize_explicit(None, |this| async move {
            this.inner.link.discover_unprovisioned().await
        })
        .await
    }

    /// Imports Device Keys from a Desktop database after verifying each by an
    /// authenticated composition read, then persists the mesh configuration.
    pub async fn import_device_keys(&self, database: &Path, persist: PersistMesh) -> Result<usize> {
        let database = database.to_path_buf();
        self.serialize_explicit(None, move |this| async move {
            if !this.inner.link.supports_configuration() {
                return Err(BleError::msg(
                    "Native configuration transport is unavailable",
                ));
            }
            let candidate = crate::desktop::desktop_device_keys(&database, &this.config())?;
            let previous = std::mem::replace(
                &mut this.inner.config.write().unwrap().lights,
                candidate.lights.clone(),
            );
            this.rebuild_light_index();
            this.inner.health_generation.fetch_add(1, Ordering::AcqRel);
            let verified = async {
                let link = this.inner.link.clone();
                try_map_bounded(candidate.lights.clone(), MESH_PIPELINE_WIDTH, |light| {
                    let link = link.clone();
                    async move { read_composition(link.as_ref(), light.address).await }
                })
                .await?;
                persist(&this.config())
            }
            .await;
            if let Err(error) = verified {
                this.inner.config.write().unwrap().lights = previous;
                this.rebuild_light_index();
                this.inner.health_generation.fetch_add(1, Ordering::AcqRel);
                return Err(error);
            }
            Ok(candidate.lights.len())
        })
        .await
    }

    /// Native group configuration (`inspect` ignores `key`).
    pub async fn native_group(
        &self,
        library: Arc<LocalLibrary>,
        key: Option<String>,
        action: NativeAction,
        address: Option<u16>,
        member: Option<String>,
    ) -> Result<NativeResult> {
        self.serialize_explicit(None, move |this| async move {
            if !this.inner.link.supports_configuration() {
                return Err(BleError::msg(
                    "Native configuration transport is unavailable",
                ));
            }
            let config = this.config();
            let groups = NativeGroups {
                config: &config,
                link: this.inner.link.as_ref(),
                library: &library,
            };
            if action == NativeAction::Inspect {
                return Ok(NativeResult::Inspection(groups.inspect().await?));
            }
            let key = key.ok_or_else(|| BleError::msg("Native group ID is required"))?;
            let group = match action {
                NativeAction::Enable => groups.enable(&key, address).await?,
                NativeAction::Disable => groups.disable(&key).await?,
                NativeAction::Add | NativeAction::Remove => {
                    let member = member.ok_or_else(|| BleError::msg("Member key is required"))?;
                    groups
                        .member(&key, &member, action == NativeAction::Remove)
                        .await?
                }
                _ => groups.sync(&key, None).await?,
            };
            Ok(NativeResult::Group(group))
        })
        .await
    }
}
