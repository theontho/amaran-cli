//! Loopback HTTP API and dashboard (port of `server.ts`).
//!
//! Routes, methods, JSON shapes and status codes match the TypeScript daemon
//! so the CLI's HTTP client and the dashboard work unchanged: `{ok:true,
//! result}` on success (`verified:true` for read-back results), `{ok:false,
//! error}` with 400, 503 (+`retry-after`) when Bluetooth is unavailable or a
//! deadline passed, 403 for cross-origin browser requests and 404 for
//! unknown routes.

use std::convert::Infallible;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use flate2::Compression;
use flate2::write::GzEncoder;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, watch};

use amaran_mesh::capabilities::{Capabilities, capabilities};
use amaran_mesh::programs::Targets;
use amaran_mesh::telink::{parse_fan_mode_value, validate_fan_rpm};
use amaran_mesh::{FanMode, FixtureState, LightModel};

use crate::availability::ConnectionStatus;
use crate::circadian::CircadianService;
use crate::clock::{Signal, deadline, iso_now};
use crate::controller::{
    Args, AutomaticTarget, MAX_OVERRIDE_MINUTES, NO_EXPIRY, NativeAction, VerifiedController,
};
use crate::dashboard::{
    CachedDashboardAsset, DashboardStatus, DashboardStore, JsNumber, LuxCalibration, LuxSettings,
    estimate_lux, read_dashboard_asset_entry, read_dashboard_binary_asset_entry,
    simulated_cct_for_state,
};
use crate::desktop_library::plan_desktop_import;
use crate::error::{BleError, Result};
use crate::library::{Collection, LightingGroup, LocalLibrary, NativeStatus};
use crate::programs::{Programs, TargetResolver};

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; media-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";
const GZIP_MIN_BYTES: usize = 1024;
const DASHBOARD_READBACK_TIMEOUT_MS: u64 = 2000;
const MAX_HEALTH_WAIT_MS: u64 = 60_000;
const MAX_PROGRAM_WAIT_MS: u64 = 60_000;
/// Maximum age of a live status snapshot served when a `/dashboard/status` poll
/// hits the 2 s HTTP wait while the BLE queue is busy (e.g. during a circadian tick).
const DASHBOARD_FRESH_STATUS_MS: u64 = 15_000;
/// Keep background 10s monitor polling active for 60s after a `/dashboard/*` HTTP read.
const DASHBOARD_ACTIVITY_WINDOW_MS: u64 = 60_000;

pub use crate::controller::PersistMesh;

#[derive(Default)]
pub struct ServerOptions {
    pub persist_mesh: Option<PersistMesh>,
    /// Dashboard store; defaults to an in-memory store.
    pub dashboard: Option<Arc<DashboardStore>>,
    pub lux: LuxSettings,
    pub circadian: Option<Arc<dyn CircadianService>>,
    /// Refresh the dashboard status in the background (`monitor` in TypeScript).
    pub monitor: bool,
    /// When set, API routes require `Authorization: Bearer <key>`. The
    /// TypeScript daemon never enforced the key the CLI sends; leave unset
    /// for parity (and for the dashboard, which cannot send it).
    pub api_key: Option<String>,
    /// Optional directory containing static dashboard files (overrides `AMARAN_DASHBOARD_DIR`).
    pub dashboard_dir: Option<PathBuf>,
}

type SharedStatus = Shared<BoxFuture<'static, Result<DashboardStatus>>>;

#[derive(Default)]
struct LiveRefreshState {
    generation: u64,
    in_flight_mutations: usize,
    last_live_at: Option<tokio::time::Instant>,
}

struct MutationGuard {
    state: Arc<AppState>,
}

const SESSION_COOKIE: &str = "amaran_session";
const SSE_KEEPALIVE_SECS: u64 = 25;

#[derive(Debug, Clone)]
struct SseEvent {
    frame: Bytes,
}

impl SseEvent {
    fn from_frame(frame: Bytes) -> Self {
        Self { frame }
    }

    fn changed(topic: &'static str) -> Self {
        Self {
            frame: Bytes::from(format!(
                "event: changed\ndata: {{\"topic\":\"{topic}\"}}\n\n"
            )),
        }
    }

    fn frame(&self) -> Bytes {
        self.frame.clone()
    }
}

#[derive(PartialEq, Eq)]
struct HealthCacheKey {
    connected: bool,
    connection: Option<ConnectionStatus>,
    supports_configuration: bool,
    circadian_present: bool,
    circadian_settings: bool,
    circadian_tick: bool,
    controller_generation: u64,
    library_generation: u64,
}

struct CachedHealth {
    key: HealthCacheKey,
    bytes: Bytes,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthFeatures {
    state: bool,
    verified_commands: bool,
    toggle: bool,
    gm: bool,
    fan: bool,
    fan_targets: bool,
    fan_manual_rpm: bool,
    automatic_cct: bool,
    automatic_cct_batch: bool,
    product_info: bool,
    transitions: bool,
    effect_trigger: bool,
    mesh_config: bool,
    desktop_import: bool,
    programs: bool,
    effects: bool,
    color: bool,
    relative: bool,
    batch: bool,
    library: bool,
    fade: bool,
    dashboard: bool,
    dashboard_status: bool,
    events: bool,
    circadian_dashboard: bool,
    circadian_table: bool,
    circadian_settings: bool,
    circadian_tick: bool,
    device_disconnect: bool,
    effect_animation_speed: bool,
    saved_target_selection: bool,
    preset_batch_recall: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthLight<'a> {
    key: &'a str,
    name: &'a str,
    mac: &'a str,
    address: u16,
    model: LightModel,
    disconnected: bool,
    capabilities: Capabilities,
    #[serde(skip_serializing_if = "Option::is_none")]
    lux_calibration: Option<&'a LuxCalibration>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthPayload<'a> {
    ok: bool,
    daemon: bool,
    protocol_version: u8,
    connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    connection: Option<ConnectionStatus>,
    features: HealthFeatures,
    lights: Vec<HealthLight<'a>>,
    groups: Vec<LightingGroup>,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn session_token_for(api_key: &str) -> String {
    let salt = amaran_mesh::crypto::cmac(&[0u8; 16], b"amaran-dashboard-session-v1");
    let mac = amaran_mesh::crypto::cmac(&salt, api_key.as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in mac {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for raw in headers.get_all(header::COOKIE) {
        let Ok(text) = raw.to_str() else { continue };
        for part in text.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

impl Drop for MutationGuard {
    fn drop(&mut self) {
        let mut live = self.state.live_refresh.lock().unwrap();
        live.generation = live.generation.wrapping_add(1);
        live.in_flight_mutations = live.in_flight_mutations.saturating_sub(1);
        live.last_live_at = None;
        drop(live);
        self.state.broadcast_changed("status");
    }
}

struct AppState {
    controller: VerifiedController,
    library: Arc<LocalLibrary>,
    programs: Arc<Programs>,
    dashboard: Arc<DashboardStore>,
    options: ServerOptions,
    session_token: Option<String>,
    status_refresh: Mutex<Option<SharedStatus>>,
    live_refresh: Arc<Mutex<LiveRefreshState>>,
    health_cache: Mutex<Option<CachedHealth>>,
    monitoring: AtomicBool,
    monitor_stop: Notify,
    monitor_wake: Notify,
    has_initial_status: AtomicBool,
    sse_clients: AtomicUsize,
    last_dashboard_read_at: Mutex<Option<tokio::time::Instant>>,
    ready_notify: Notify,
    events: broadcast::Sender<SseEvent>,
    events_stop: watch::Sender<bool>,
}

struct SseClientGuard {
    state: Arc<AppState>,
}

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        self.state.sse_clients.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The HTTP API. Clone handles share state.
#[derive(Clone)]
pub struct BleServer {
    state: Arc<AppState>,
}

fn resolve_targets(
    controller: &VerifiedController,
    library: &LocalLibrary,
    targets: &Targets,
    include_disconnected: bool,
) -> Result<Vec<String>> {
    match targets {
        Targets::All(_) => {
            let keys = if include_disconnected {
                controller.light_keys()
            } else {
                controller.connected_light_keys()
            };
            if !include_disconnected && keys.is_empty() && !controller.light_keys().is_empty() {
                return Err(BleError::msg(
                    "All fixtures are marked disconnected (away); reconnect a fixture first",
                ));
            }
            Ok(keys)
        }
        Targets::Keys(keys) => {
            let mut out: Vec<String> = Vec::new();
            for key in keys {
                let members = if key.starts_with("group:") {
                    let group = library.group(key)?;
                    if include_disconnected {
                        group.members
                    } else {
                        let connected: Vec<String> = group
                            .members
                            .iter()
                            .filter(|member| !controller.is_disconnected(member))
                            .cloned()
                            .collect();
                        if !group.members.is_empty() && connected.is_empty() {
                            return Err(BleError::msg(format!(
                                "All fixtures in group {} are marked disconnected (away); reconnect a fixture first",
                                group.name
                            )));
                        }
                        connected
                    }
                } else {
                    vec![key.clone()]
                };
                for member in members {
                    if !out.contains(&member) {
                        out.push(member);
                    }
                }
            }
            Ok(out)
        }
    }
}

impl BleServer {
    pub fn new(
        controller: VerifiedController,
        library: Arc<LocalLibrary>,
        mut options: ServerOptions,
    ) -> Result<Self> {
        let dashboard = match options.dashboard.take() {
            Some(dashboard) => dashboard,
            None => Arc::new(DashboardStore::new(None, &controller.light_keys())?),
        };
        let resolver: TargetResolver = {
            let (controller, library) = (controller.clone(), library.clone());
            Arc::new(move |targets: &Targets| {
                resolve_targets(&controller, &library, targets, false)
            })
        };
        let live_refresh = Arc::new(Mutex::new(LiveRefreshState::default()));
        let on_program_mutation = {
            let live_refresh = live_refresh.clone();
            Arc::new(move || {
                let mut live = live_refresh.lock().unwrap();
                live.generation = live.generation.wrapping_add(1);
                live.last_live_at = None;
            })
        };
        let programs = Arc::new(Programs::with_mutation_hook(
            controller.clone(),
            resolver,
            Some(on_program_mutation),
        ));
        let (events, _) = broadcast::channel(64);
        let (events_stop, _) = watch::channel(false);
        let session_token = options
            .api_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .map(session_token_for);
        Ok(Self {
            state: Arc::new(AppState {
                controller,
                library,
                programs,
                dashboard,
                options,
                session_token,
                status_refresh: Mutex::new(None),
                live_refresh,
                health_cache: Mutex::new(None),
                monitoring: AtomicBool::new(false),
                monitor_stop: Notify::new(),
                monitor_wake: Notify::new(),
                has_initial_status: AtomicBool::new(false),
                sse_clients: AtomicUsize::new(0),
                last_dashboard_read_at: Mutex::new(None),
                ready_notify: Notify::new(),
                events,
                events_stop,
            }),
        })
    }

    pub fn router(&self) -> Router {
        Router::new()
            .fallback(handle)
            .with_state(self.state.clone())
    }

    pub fn programs(&self) -> &Arc<Programs> {
        &self.state.programs
    }

    pub fn dashboard(&self) -> &Arc<DashboardStore> {
        &self.state.dashboard
    }

    /// Starts background readback if `monitor` was requested (call once listening).
    pub fn start_monitoring(&self) {
        if !self.state.options.monitor || self.state.monitoring.swap(true, Ordering::SeqCst) {
            return;
        }
        let state = self.state.clone();
        tokio::spawn(async move {
            let mut ready_rx = state.controller.link().subscribe_ready();
            while state.monitoring.load(Ordering::SeqCst) {
                let should_poll = !state.has_initial_status.load(Ordering::SeqCst)
                    || !state.controller.link().ready()
                    || state.has_active_dashboard();
                if should_poll {
                    if let Err(error) = refresh_status(&state, false).await {
                        eprintln!("BLE background readback unavailable: {error}");
                    }
                    state.ready_notify.notify_waiters();
                    if !state.monitoring.load(Ordering::SeqCst) {
                        break;
                    }
                }
                let still_should_poll = !state.has_initial_status.load(Ordering::SeqCst)
                    || !state.controller.link().ready()
                    || state.has_active_dashboard();
                if !still_should_poll {
                    // Idle with connected proxy and initial cache warm: park with zero BLE traffic
                    // until an SSE client connects, a /dashboard/* read arrives, or the proxy drops.
                    if let Some(rx) = ready_rx.as_mut() {
                        tokio::select! {
                            () = state.monitor_stop.notified() => break,
                            () = state.monitor_wake.notified() => continue,
                            changed = rx.changed() => {
                                if changed.is_err() {
                                    ready_rx = None;
                                }
                                continue;
                            }
                        }
                    } else {
                        tokio::select! {
                            () = state.monitor_stop.notified() => break,
                            () = state.monitor_wake.notified() => continue,
                            () = tokio::time::sleep(Duration::from_secs(10)) => continue,
                        }
                    }
                }
                let next_retry = state
                    .controller
                    .link()
                    .connection_status()
                    .map_or(0, |status| status.next_retry_at);
                let wait = 10_000.max(crate::transport::retry_remaining(next_retry)) as u64;
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(wait)) => {}
                    () = state.monitor_wake.notified() => {}
                    () = state.monitor_stop.notified() => break,
                }
            }
        });
    }

    pub fn stop_monitoring(&self) {
        self.state.monitoring.store(false, Ordering::SeqCst);
        self.state.monitor_stop.notify_waiters();
        let _ = self.state.events_stop.send(true);
        self.state.ready_notify.notify_waiters();
    }

    pub async fn stop_programs(&self) {
        self.state.programs.close().await;
    }
}

fn refresh_status(state: &Arc<AppState>, wake: bool) -> SharedStatus {
    if wake {
        state.controller.link().wake();
    }
    let mut slot = state.status_refresh.lock().unwrap();
    if let Some(refresh) = slot.as_ref() {
        return refresh.clone();
    }
    let owner = state.clone();
    let task = tokio::spawn(async move {
        let result = refresh_once(&owner, wake).await;
        *owner.status_refresh.lock().unwrap() = None;
        result
    });
    let refresh = async move {
        task.await
            .unwrap_or_else(|error| Err(BleError::msg(error.to_string())))
    }
    .boxed()
    .shared();
    *slot = Some(refresh.clone());
    refresh
}

async fn refresh_once(state: &AppState, wake: bool) -> Result<DashboardStatus> {
    let generation = state.live_refresh.lock().unwrap().generation;
    let observed_at = tokio::time::Instant::now();
    let signal = Signal::timeout(15_000);
    let controller = &state.controller;
    let keys = controller.connected_light_keys();
    let (lighting, fans) = if keys.is_empty() {
        (IndexMap::new(), IndexMap::new())
    } else if wake {
        controller
            .dashboard_snapshot(Some(keys), Some(signal))
            .await?
    } else {
        controller
            .dashboard_snapshot_background(Some(keys), Some(signal))
            .await?
    };
    let config = controller.config();
    let mut simulated_cct = IndexMap::new();
    let mut estimated_lux = IndexMap::new();
    for light in &config.lights {
        let caps = capabilities(light);
        let state_of = lighting.get(&light.key);
        let simulated = state_of.and_then(|state| {
            simulated_cct_for_state(state, caps.cct_min, caps.cct_max, Some(light.model))
        });
        simulated_cct.insert(light.key.clone(), simulated);
        let lux = state_of.and_then(|s| {
            estimate_lux(
                state
                    .options
                    .lux
                    .for_fixture(&light.key, light.model.as_str()),
                s,
                simulated,
            )
        });
        estimated_lux.insert(light.key.clone(), lux.map(JsNumber));
    }
    let saved = state.dashboard.save_status(DashboardStatus {
        version: 1,
        updated_at: iso_now(),
        connected: controller.link().ready(),
        lighting,
        fans,
        simulated_cct,
        estimated_lux,
    })?;
    state.has_initial_status.store(true, Ordering::SeqCst);
    if saved.connected {
        let mut live = state.live_refresh.lock().unwrap();
        if live.in_flight_mutations == 0 && live.generation == generation {
            live.last_live_at = Some(observed_at);
        }
    }
    if state.events.receiver_count() > 0
        && let Some(frame) = state.dashboard.status_sse_frame()
    {
        state.broadcast(SseEvent::from_frame(frame));
    }
    state.ready_notify.notify_waiters();
    Ok(saved)
}

async fn wait_for_ready(state: &AppState, wait_ms: u64) {
    if wait_ms == 0 || state.controller.link().ready() || *state.events_stop.borrow() {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    let mut rx = state.controller.link().subscribe_ready();
    let mut stop = state.events_stop.subscribe();
    loop {
        if state.controller.link().ready() || *stop.borrow() {
            return;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        match rx.as_mut() {
            Some(watch_rx) => {
                tokio::select! {
                    biased;
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() {
                            return;
                        }
                    }
                    changed = watch_rx.changed() => {
                        if changed.is_err() {
                            rx = None;
                        }
                    }
                    () = state.ready_notify.notified() => {}
                    () = tokio::time::sleep(remaining) => return,
                }
            }
            None => {
                let step = remaining.min(Duration::from_millis(25));
                tokio::select! {
                    biased;
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() {
                            return;
                        }
                    }
                    () = state.ready_notify.notified() => {}
                    () = tokio::time::sleep(step) => {}
                }
            }
        }
    }
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    for raw in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(text) = raw.to_str() else { continue };
        for part in text.split(',') {
            let mut segments = part.trim().split(';');
            let encoding = segments.next().unwrap_or("").trim();
            if !encoding.eq_ignore_ascii_case("gzip") && !encoding.eq_ignore_ascii_case("x-gzip") {
                continue;
            }
            let mut q = 1.0f64;
            let mut valid = true;
            for param in segments {
                let param = param.trim();
                if param.is_empty() {
                    continue;
                }
                let Some((k, v)) = param.split_once('=') else {
                    continue;
                };
                if k.trim().eq_ignore_ascii_case("q") {
                    match v.trim().parse::<f64>() {
                        Ok(parsed) if parsed.is_finite() && (0.0..=1.0).contains(&parsed) => {
                            q = parsed;
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                }
            }
            if valid && q > 0.0 {
                return true;
            }
        }
    }
    false
}

fn strip_weak_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/")
        .or_else(|| tag.strip_prefix("w/"))
        .unwrap_or(tag)
}

fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    let target = strip_weak_prefix(etag);
    for raw in headers.get_all(header::IF_NONE_MATCH) {
        let Ok(text) = raw.to_str() else { continue };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "*" {
            return true;
        }
        for candidate in trimmed.split(',').map(str::trim) {
            if candidate.is_empty() {
                continue;
            }
            if candidate == "*" || strip_weak_prefix(candidate) == target {
                return true;
            }
        }
    }
    false
}

fn respond_static(
    request_headers: &HeaderMap,
    content_type: &str,
    asset: &CachedDashboardAsset,
    cache: &str,
    compressible: bool,
) -> Response {
    if etag_matches(request_headers, &asset.etag) {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        let headers = response.headers_mut();
        let set = |headers: &mut HeaderMap, name: header::HeaderName, value: &str| {
            if let Ok(value) = HeaderValue::from_str(value) {
                headers.insert(name, value);
            }
        };
        set(headers, header::CACHE_CONTROL, cache);
        set(headers, header::ETAG, &asset.etag);
        if compressible {
            set(headers, header::VARY, "Accept-Encoding");
        }
        set(headers, header::CONTENT_SECURITY_POLICY, CSP);
        set(headers, header::REFERRER_POLICY, "no-referrer");
        set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
        set(headers, header::X_FRAME_OPTIONS, "DENY");
        return response;
    }
    let use_gzip = compressible && accepts_gzip(request_headers) && asset.gzip.is_some();
    let body = if use_gzip {
        asset.gzip.as_ref().unwrap().to_vec()
    } else {
        asset.bytes.to_vec()
    };
    let mut response = respond_bytes(StatusCode::OK, content_type, body, cache);
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&asset.etag) {
        headers.insert(header::ETAG, value);
    }
    if compressible {
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if use_gzip {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}

async fn maybe_compress_json(response: Response, client_accepts_gzip: bool) -> Response {
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    if !is_json || response.headers().contains_key(header::CONTENT_ENCODING) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    parts
        .headers
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if !client_accepts_gzip {
        return Response::from_parts(parts, body);
    }
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return Response::from_parts(parts, Body::empty());
    };
    if bytes.len() >= GZIP_MIN_BYTES {
        let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 2), Compression::fast());
        if encoder.write_all(&bytes).is_ok()
            && let Ok(compressed) = encoder.finish()
            && compressed.len() < bytes.len()
        {
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            return Response::from_parts(parts, Body::from(compressed));
        }
    }
    Response::from_parts(parts, Body::from(bytes))
}

fn respond_bytes(
    status: StatusCode,
    content_type: &str,
    body: impl Into<Body>,
    cache: &str,
) -> Response {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name: header::HeaderName, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    };
    set(headers, header::CONTENT_TYPE, content_type);
    set(headers, header::CACHE_CONTROL, cache);
    set(headers, header::CONTENT_SECURITY_POLICY, CSP);
    set(headers, header::REFERRER_POLICY, "no-referrer");
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(headers, header::X_FRAME_OPTIONS, "DENY");
    response
}

fn respond_json_bytes(status: StatusCode, body: Bytes) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

fn reply(status: StatusCode, value: Value) -> Response {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    respond_json_bytes(status, Bytes::from(body))
}

#[derive(Serialize)]
struct OkEnvelope<'a, T: Serialize + ?Sized> {
    ok: bool,
    result: &'a T,
}

#[derive(Serialize)]
struct VerifiedEnvelope<'a, T: Serialize + ?Sized> {
    ok: bool,
    verified: bool,
    result: &'a T,
}

fn ok_status(status: StatusCode, result: impl Serialize) -> Result<Response> {
    let body = serde_json::to_vec(&OkEnvelope {
        ok: true,
        result: &result,
    })?;
    Ok(respond_json_bytes(status, Bytes::from(body)))
}

fn ok(result: impl Serialize) -> Result<Response> {
    ok_status(StatusCode::OK, result)
}

fn verified_flag(verified: bool, result: impl Serialize) -> Result<Response> {
    let body = serde_json::to_vec(&VerifiedEnvelope {
        ok: true,
        verified,
        result: &result,
    })?;
    Ok(respond_json_bytes(StatusCode::OK, Bytes::from(body)))
}

fn verified(result: impl Serialize) -> Result<Response> {
    verified_flag(true, result)
}

fn decode_component(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = value
                .get(i + 1..i + 3)
                .ok_or_else(|| BleError::msg("URI malformed"))?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| BleError::msg("URI malformed"))?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| BleError::msg("URI malformed"))
}

/// Request body reader with the TypeScript size limits.
struct BodyReader(Option<Body>);

impl BodyReader {
    async fn object(&mut self, maximum: usize) -> Result<Args> {
        let body = self.0.take().unwrap_or_default();
        let bytes = axum::body::to_bytes(body, maximum)
            .await
            .map_err(|_| BleError::msg(format!("Request body exceeds {maximum} bytes")))?;
        if bytes.is_empty() {
            return Ok(Args::new());
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err(BleError::msg("Expected a JSON object")),
            Err(error) => Err(BleError::msg(format!("Invalid JSON: {error}"))),
        }
    }
}

// ----- zod-style body validation -----

fn strict(body: &Args, allowed: &[&str]) -> Result<()> {
    let unknown: Vec<String> = body
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .map(|key| format!("'{key}'"))
        .collect();
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(BleError::msg(format!(
            "Unrecognized key(s) in object: {}",
            unknown.join(", ")
        )))
    }
}

fn targets_field(body: &Args, key: &str) -> Result<Targets> {
    match body.get(key) {
        Some(Value::String(all)) if all == "all" => {
            Ok(Targets::All(amaran_mesh::programs::AllTargets::All))
        }
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(Targets::Keys)
            .ok_or_else(|| BleError::msg(format!("{key}: Expected string"))),
        Some(Value::Array(_)) => Err(BleError::msg(format!(
            "{key}: Array must contain at least 1 element(s)"
        ))),
        _ => Err(BleError::msg(format!(
            "{key}: Expected \"all\" or an array of fixture keys"
        ))),
    }
}

fn optional_number(
    body: &Args,
    key: &str,
    min: f64,
    max: f64,
    integer: bool,
) -> Result<Option<f64>> {
    match body.get(key) {
        None => Ok(None),
        Some(Value::Number(number)) => {
            let value = number.as_f64().unwrap_or(f64::NAN);
            if !(min..=max).contains(&value) || (integer && value.fract() != 0.0) {
                return Err(BleError::msg(format!(
                    "{key}: Number must be {}between {min} and {max}",
                    if integer { "an integer " } else { "" }
                )));
            }
            Ok(Some(value))
        }
        Some(_) => Err(BleError::msg(format!("{key}: Expected number"))),
    }
}

fn required_number(body: &Args, key: &str, min: f64, max: f64) -> Result<f64> {
    optional_number(body, key, min, max, false)?
        .ok_or_else(|| BleError::msg(format!("{key}: Required")))
}

fn optional_string(body: &Args, key: &str) -> Result<Option<String>> {
    match body.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(BleError::msg(format!("{key}: Expected string"))),
    }
}

fn required_string(body: &Args, key: &str) -> Result<String> {
    optional_string(body, key)?.ok_or_else(|| BleError::msg(format!("{key}: Required")))
}

fn optional_bool(body: &Args, key: &str) -> Result<Option<bool>> {
    match body.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(BleError::msg(format!("{key}: Expected boolean"))),
    }
}

fn record(body: &Args, key: &str) -> Result<Args> {
    match body.get(key) {
        Some(Value::Object(map)) => Ok(map.clone()),
        _ => Err(BleError::msg(format!("{key}: Expected object"))),
    }
}

fn fan_mode_field(body: &Args) -> Result<Option<Value>> {
    match body.get("mode") {
        None => Ok(None),
        Some(value @ (Value::String(_) | Value::Number(_))) => Ok(Some(value.clone())),
        Some(_) => Err(BleError::msg("mode: Expected string or number")),
    }
}

impl AppState {
    fn broadcast(&self, event: SseEvent) {
        if self.events.receiver_count() > 0 {
            let _ = self.events.send(event);
        }
    }

    fn broadcast_changed(&self, topic: &'static str) {
        if self.events.receiver_count() > 0 {
            let _ = self.events.send(SseEvent::changed(topic));
        }
    }

    fn has_active_dashboard(&self) -> bool {
        if self.sse_clients.load(Ordering::SeqCst) > 0 {
            return true;
        }
        self.last_dashboard_read_at
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() <= Duration::from_millis(DASHBOARD_ACTIVITY_WINDOW_MS))
    }

    fn note_dashboard_read(&self) {
        let was_active = self.has_active_dashboard();
        *self.last_dashboard_read_at.lock().unwrap() = Some(tokio::time::Instant::now());
        if !was_active {
            self.monitor_wake.notify_one();
        }
    }

    fn begin_mutation(self: &Arc<Self>) -> MutationGuard {
        let mut live = self.live_refresh.lock().unwrap();
        live.generation = live.generation.wrapping_add(1);
        live.in_flight_mutations += 1;
        live.last_live_at = None;
        MutationGuard {
            state: self.clone(),
        }
    }

    fn fresh_live_status(&self) -> Option<DashboardStatus> {
        if !self.controller.link().ready() {
            return None;
        }
        let fresh = {
            let live = self.live_refresh.lock().unwrap();
            live.in_flight_mutations == 0
                && live.last_live_at.is_some_and(|at| {
                    at.elapsed() <= Duration::from_millis(DASHBOARD_FRESH_STATUS_MS)
                })
        };
        if !fresh {
            return None;
        }
        self.dashboard.status().filter(|status| status.connected)
    }

    fn keys(&self, targets: &Targets) -> Result<Vec<String>> {
        resolve_targets(&self.controller, &self.library, targets, false)
    }

    fn all_keys(&self, targets: &Targets) -> Result<Vec<String>> {
        resolve_targets(&self.controller, &self.library, targets, true)
    }

    async fn manual(&self, keys: &[String], action: &str, args: &Args) -> Result<()> {
        self.controller
            .validate_manual_targets(keys, action, args)?;
        self.programs.cancel_targets(keys).await;
        Ok(())
    }

    async fn stop_for_fan(
        &self,
        keys: &[String],
        mode: Option<&Value>,
        rpm: Option<f64>,
    ) -> Result<()> {
        let Some(mode) = mode else { return Ok(()) };
        let selected = parse_fan_mode_value(mode)?;
        validate_fan_rpm(selected, rpm)?;
        if selected != FanMode::Off && !(selected == FanMode::Manual && rpm == Some(0.0)) {
            return Ok(());
        }
        if !self.programs.has_active_targets(keys) {
            return Ok(());
        }
        let states = self
            .controller
            .fans(keys.to_vec(), None, None, None)
            .await?;
        for (key, state) in &states {
            if !state.supported.supports(selected) {
                return Err(BleError::msg(format!(
                    "{key} does not advertise {selected} fan mode"
                )));
            }
            if state.high_temperature {
                return Err(BleError::msg(format!(
                    "{key}: Thermal protection is active"
                )));
            }
        }
        self.programs.cancel_targets(keys).await;
        Ok(())
    }

    fn health_cache_key(&self) -> HealthCacheKey {
        let link = self.controller.link();
        let circadian = self.options.circadian.as_ref();
        HealthCacheKey {
            connected: link.ready(),
            connection: link.connection_status(),
            supports_configuration: link.supports_configuration(),
            circadian_present: circadian.is_some(),
            circadian_settings: circadian.is_some_and(|c| c.supports_settings()),
            circadian_tick: circadian.is_some_and(|c| c.supports_tick()),
            controller_generation: self.controller.health_generation(),
            library_generation: self.library.health_generation(),
        }
    }

    fn health_json(&self) -> Result<Bytes> {
        let key = self.health_cache_key();
        if let Some(cached) = self.health_cache.lock().unwrap().as_ref()
            && cached.key == key
        {
            return Ok(cached.bytes.clone());
        }
        let config = self.controller.config();
        let groups = self.library.groups();
        let lights: Vec<HealthLight<'_>> = config
            .lights
            .iter()
            .map(|light| HealthLight {
                key: &light.key,
                name: &light.name,
                mac: &light.mac,
                address: light.address,
                model: light.model,
                disconnected: self.controller.is_disconnected(&light.key),
                capabilities: capabilities(light),
                lux_calibration: self
                    .options
                    .lux
                    .for_fixture(&light.key, light.model.as_str()),
            })
            .collect();
        let payload = HealthPayload {
            ok: true,
            daemon: true,
            protocol_version: 2,
            connected: key.connected,
            connection: key.connection.clone(),
            features: HealthFeatures {
                state: true,
                verified_commands: true,
                toggle: true,
                gm: true,
                fan: true,
                fan_targets: true,
                fan_manual_rpm: true,
                automatic_cct: true,
                automatic_cct_batch: true,
                product_info: true,
                transitions: true,
                effect_trigger: true,
                mesh_config: key.supports_configuration,
                desktop_import: true,
                programs: true,
                effects: true,
                color: true,
                relative: true,
                batch: true,
                library: true,
                fade: true,
                dashboard: true,
                dashboard_status: true,
                events: true,
                circadian_dashboard: key.circadian_present,
                circadian_table: key.circadian_present,
                circadian_settings: key.circadian_settings,
                circadian_tick: key.circadian_tick,
                device_disconnect: true,
                effect_animation_speed: true,
                saved_target_selection: true,
                preset_batch_recall: true,
            },
            lights,
            groups,
        };
        let bytes = Bytes::from(serde_json::to_vec(&payload)?);
        let after_key = self.health_cache_key();
        if after_key == key {
            *self.health_cache.lock().unwrap() = Some(CachedHealth {
                key,
                bytes: bytes.clone(),
            });
        }
        Ok(bytes)
    }
}

fn configured_api_key(state: &AppState) -> Option<&str> {
    state
        .options
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty())
}

fn has_valid_credentials(api_key: &str, session_token: Option<&str>, headers: &HeaderMap) -> bool {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        && let Some(token) = auth.strip_prefix("Bearer ")
        && constant_time_eq(token.as_bytes(), api_key.as_bytes())
    {
        return true;
    }
    if let Some(cookie) = cookie_value(headers, SESSION_COOKIE) {
        if let Some(expected) = session_token {
            if constant_time_eq(cookie.as_bytes(), expected.as_bytes()) {
                return true;
            }
        } else {
            let expected = session_token_for(api_key);
            if constant_time_eq(cookie.as_bytes(), expected.as_bytes()) {
                return true;
            }
        }
    }
    false
}

fn authorized(state: &AppState, method: &Method, route: &str, headers: &HeaderMap) -> bool {
    let Some(key) = configured_api_key(state) else {
        return true;
    };
    if route == "/dashboard/auth" {
        return true;
    }
    if method == Method::GET
        && [
            "/",
            "/dashboard",
            "/dashboard.css",
            "/dashboard.js",
            "/favicon.svg",
            "/fonts/atkinson-hyperlegible-next-latin-400.woff2",
            "/fonts/atkinson-hyperlegible-next-latin-700.woff2",
        ]
        .contains(&route)
    {
        return true;
    }
    has_valid_credentials(key, state.session_token.as_deref(), headers)
}

fn sse_response(state: &Arc<AppState>) -> Response {
    let rx = state.events.subscribe();
    let stop = state.events_stop.subscribe();
    let prev = state.sse_clients.fetch_add(1, Ordering::SeqCst);
    let guard = SseClientGuard {
        state: state.clone(),
    };
    if prev == 0 {
        state.monitor_wake.notify_one();
    }
    let initial = state
        .dashboard
        .status_sse_frame()
        .unwrap_or_else(|| Bytes::from_static(b": connected\n\n"));
    let stream = futures::stream::unfold(
        (Some(initial), rx, stop, guard),
        |(mut initial, mut rx, mut stop, guard)| async move {
            if *stop.borrow() {
                return None;
            }
            if let Some(chunk) = initial.take() {
                return Some((Ok::<Bytes, Infallible>(chunk), (None, rx, stop, guard)));
            }
            loop {
                tokio::select! {
                    biased;
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() {
                            return None;
                        }
                    }
                    received = rx.recv() => {
                        match received {
                            Ok(event) => return Some((Ok(event.frame()), (None, rx, stop, guard))),
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                return Some((Ok(SseEvent::changed("status").frame()), (None, rx, stop, guard)));
                            }
                            Err(broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                    () = tokio::time::sleep(Duration::from_secs(SSE_KEEPALIVE_SECS)) => {
                        return Some((Ok(Bytes::from_static(b": keepalive\n\n")), (None, rx, stop, guard)));
                    }
                }
            }
        },
    );
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name: header::HeaderName, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    };
    set(
        headers,
        header::CONTENT_TYPE,
        "text/event-stream; charset=utf-8",
    );
    set(headers, header::CACHE_CONTROL, "no-cache");
    set(headers, header::CONTENT_SECURITY_POLICY, CSP);
    set(headers, header::REFERRER_POLICY, "no-referrer");
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(headers, header::X_FRAME_OPTIONS, "DENY");
    if let Ok(value) = HeaderValue::from_str("no") {
        headers.insert(header::HeaderName::from_static("x-accel-buffering"), value);
    }
    response
}

async fn handle(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let client_accepts_gzip = accepts_gzip(&parts.headers);
    let signal = Signal::new();
    let guard = signal.abort_on_drop("HTTP client disconnected");
    let route = parts
        .uri
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |pq| pq.as_str().to_owned());
    let mut body = BodyReader(Some(body));
    let response = match dispatch(
        &state,
        &parts.method,
        &route,
        &parts.headers,
        &mut body,
        &signal,
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            eprintln!("BLE API request failed: {error}");
            let status = if error.is_service_unavailable() {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_REQUEST
            };
            let mut response = reply(status, json!({ "ok": false, "error": error.to_string() }));
            if let Some(seconds) = error.retry_after_seconds() {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
            }
            response
        }
    };
    let response = maybe_compress_json(response, client_accepts_gzip).await;
    guard.disarm();
    response
}

fn captures<'a>(route: &'a str, prefix: &str) -> Option<Vec<&'a str>> {
    route
        .strip_prefix(prefix)
        .map(|rest| rest.split('/').collect())
}

fn parse_query_params(query: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let mut map = std::collections::BTreeMap::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode_component(&k.replace('+', " "))?;
        let value = decode_component(&v.replace('+', " "))?;
        map.insert(key, value);
    }
    Ok(map)
}

fn is_program_sample_route(route: &str) -> bool {
    matches!(
        captures(route, "/programs/").as_deref(),
        Some([id, "sample"]) if !id.is_empty()
    )
}

#[allow(clippy::too_many_lines)]
async fn dispatch(
    state: &Arc<AppState>,
    method: &Method,
    route: &str,
    headers: &HeaderMap,
    body: &mut BodyReader,
    signal: &Signal,
) -> Result<Response> {
    let (route_path, route_query) = route.split_once('?').unwrap_or((route, ""));
    let header_text =
        |name: header::HeaderName| headers.get(name).and_then(|value| value.to_str().ok());
    let origin = header_text(header::ORIGIN);
    let fetch_site = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok());
    let scheme = if headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|proto| proto.split(',').next())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
    {
        "https"
    } else {
        "http"
    };
    let expected_origin = header_text(header::HOST).map(|host| format!("{scheme}://{host}"));
    if origin.is_some_and(|origin| expected_origin.as_deref() != Some(origin))
        || fetch_site.is_some_and(|site| site != "same-origin" && site != "none")
    {
        return Ok(reply(
            StatusCode::FORBIDDEN,
            json!({ "ok": false, "error": "Browser-origin requests are not permitted" }),
        ));
    }
    if !authorized(state, method, route, headers) {
        let mut response = reply(
            StatusCode::UNAUTHORIZED,
            json!({
                "ok": false,
                "error": "Missing or invalid BLE API key",
                "authRequired": true
            }),
        );
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return Ok(response);
    }
    let get = method == Method::GET;
    let post = method == Method::POST;
    let delete = method == Method::DELETE;
    if route == "/dashboard/auth" {
        if get {
            let required = configured_api_key(state).is_some();
            let authenticated = configured_api_key(state).is_none_or(|key| {
                has_valid_credentials(key, state.session_token.as_deref(), headers)
            });
            return ok(json!({
                "authRequired": required,
                "authenticated": authenticated
            }));
        }
        if post {
            let Some(expected) = configured_api_key(state) else {
                return ok(json!({ "authRequired": false, "authenticated": true }));
            };
            let value = body.object(4096).await?;
            strict(&value, &["apiKey"])?;
            let provided = required_string(&value, "apiKey")?;
            if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                let mut response = reply(
                    StatusCode::UNAUTHORIZED,
                    json!({
                        "ok": false,
                        "error": "Missing or invalid BLE API key",
                        "authRequired": true
                    }),
                );
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                return Ok(response);
            }
            let computed;
            let token = match state.session_token.as_deref() {
                Some(token) => token,
                None => {
                    computed = session_token_for(expected);
                    &computed
                }
            };
            let secure = if scheme == "https" { "; Secure" } else { "" };
            let cookie =
                format!("{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/{secure}");
            let mut response = ok(json!({ "authRequired": true, "authenticated": true }))?;
            if let Ok(val) = HeaderValue::from_str(&cookie) {
                response.headers_mut().insert(header::SET_COOKIE, val);
            }
            return Ok(response);
        }
        if delete {
            let cookie = format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
            let mut response = ok(json!({ "authenticated": false }))?;
            if let Ok(val) = HeaderValue::from_str(&cookie) {
                response.headers_mut().insert(header::SET_COOKIE, val);
            }
            return Ok(response);
        }
    }
    if route == "/events" && get {
        return Ok(sse_response(state));
    }
    let _mutation_guard = ((post || delete)
        && !route.starts_with("/dashboard/")
        && route != "/overrides"
        && !(post && is_program_sample_route(route)))
    .then(|| state.begin_mutation());
    let accepts_html =
        header_text(header::ACCEPT).is_some_and(|accept| accept.contains("text/html"));
    if get && (route == "/dashboard" || (route == "/" && accepts_html)) {
        state.note_dashboard_read();
        let asset =
            read_dashboard_asset_entry(state.options.dashboard_dir.as_deref(), "dashboard.html")?;
        return Ok(respond_static(
            headers,
            "text/html; charset=utf-8",
            &asset,
            "no-store",
            true,
        ));
    }
    if get && route == "/dashboard.css" {
        let asset =
            read_dashboard_asset_entry(state.options.dashboard_dir.as_deref(), "dashboard.css")?;
        return Ok(respond_static(
            headers,
            "text/css; charset=utf-8",
            &asset,
            "no-store",
            true,
        ));
    }
    if get && route == "/dashboard.js" {
        let asset =
            read_dashboard_asset_entry(state.options.dashboard_dir.as_deref(), "dashboard.js")?;
        return Ok(respond_static(
            headers,
            "text/javascript; charset=utf-8",
            &asset,
            "no-store",
            true,
        ));
    }
    if get && route == "/favicon.svg" {
        let asset =
            read_dashboard_asset_entry(state.options.dashboard_dir.as_deref(), "favicon.svg")?;
        return Ok(respond_static(
            headers,
            "image/svg+xml; charset=utf-8",
            &asset,
            "public, max-age=86400",
            true,
        ));
    }
    if get
        && matches!(
            route,
            "/fonts/atkinson-hyperlegible-next-latin-400.woff2"
                | "/fonts/atkinson-hyperlegible-next-latin-700.woff2"
        )
    {
        let asset = read_dashboard_binary_asset_entry(
            state.options.dashboard_dir.as_deref(),
            route.trim_start_matches('/'),
        )?;
        return Ok(respond_static(
            headers,
            "font/woff2",
            &asset,
            "public, max-age=31536000, immutable",
            false,
        ));
    }
    let controller = &state.controller;
    if route == "/dashboard/settings" {
        if get {
            return Ok(respond_json_bytes(
                StatusCode::OK,
                state.dashboard.settings_ok_json()?,
            ));
        }
        if post {
            let value = body.object(4096).await?;
            return ok(state
                .dashboard
                .update_settings(&value, &controller.light_keys())?);
        }
    }
    if route == "/dashboard/status-cache" && get {
        state.note_dashboard_read();
        let cached = state
            .dashboard
            .status_ok_json()?
            .ok_or_else(|| BleError::msg("No dashboard status has been observed yet"))?;
        return Ok(respond_json_bytes(StatusCode::OK, cached));
    }
    if route_path == "/dashboard/circadian/table" && get {
        let circadian = state
            .options
            .circadian
            .as_ref()
            .ok_or_else(|| BleError::msg("Circadian schedule table is unavailable"))?;
        let params = parse_query_params(route_query)?;
        let bytes = circadian.schedule_table_envelope(&params).await?;
        return Ok(respond_bytes(
            StatusCode::OK,
            "application/json",
            bytes,
            "no-store",
        ));
    }
    if route == "/dashboard/circadian" && get {
        let circadian = state
            .options
            .circadian
            .as_ref()
            .ok_or_else(|| BleError::msg("Circadian dashboard status is unavailable"))?;
        let bytes = circadian.status_envelope().await?;
        return Ok(respond_bytes(
            StatusCode::OK,
            "application/json",
            bytes,
            "no-store",
        ));
    }
    if route == "/dashboard/circadian/settings" && post {
        let circadian = state
            .options
            .circadian
            .as_ref()
            .filter(|circadian| circadian.supports_settings())
            .ok_or_else(|| BleError::msg("Circadian settings are unavailable"))?;
        let value = body.object(4096).await?;
        let updated = circadian.update_settings(value).await?;
        state.broadcast_changed("circadian");
        return ok(updated);
    }
    if route == "/dashboard/circadian/tick" && post {
        let circadian = state
            .options
            .circadian
            .as_ref()
            .filter(|circadian| circadian.supports_tick())
            .ok_or_else(|| BleError::msg("Circadian tick is unavailable"))?;
        controller.link().wake();
        let updated = circadian.tick().await?;
        state.broadcast_changed("circadian");
        return ok(updated);
    }
    if route == "/dashboard/status" && get {
        state.note_dashboard_read();
        let refresh = refresh_status(state, true);
        match deadline(refresh, DASHBOARD_READBACK_TIMEOUT_MS, "Dashboard readback").await {
            Ok(result) => return verified(result),
            Err(error) => {
                if matches!(&error, BleError::Deadline { label } if label == "Dashboard readback")
                    && let Some(cached) = state.fresh_live_status()
                {
                    return verified(cached);
                }
                return Err(error);
            }
        }
    }
    if get && (route == "/" || route == "/lights" || route_path == "/health") {
        if route_path == "/health" {
            let params = parse_query_params(route_query)?;
            if let Some(raw_wait) = params.get("wait") {
                let parsed: u64 = raw_wait.parse().map_err(|_| {
                    BleError::msg("wait must be a non-negative integer in milliseconds")
                })?;
                let wait_ms = parsed.min(MAX_HEALTH_WAIT_MS);
                wait_for_ready(state, wait_ms).await;
            }
        }
        return Ok(respond_json_bytes(StatusCode::OK, state.health_json()?));
    }
    if route == "/effects" && get {
        let mut effects = Vec::new();
        for light in &controller.config().lights {
            for effect in capabilities(light).effects {
                if !effects.contains(&effect) {
                    effects.push(effect);
                }
            }
        }
        return ok(effects);
    }
    if route == "/programs" {
        if get {
            return ok(state.programs.list());
        }
        if post {
            let value = body.object(65536).await?;
            let status = state.programs.start(&Value::Object(value)).await?;
            return ok_status(StatusCode::ACCEPTED, status);
        }
    }
    if let Some(parts) = captures(route_path, "/programs/") {
        if let ([id, "sample"], true) = (parts.as_slice(), post)
            && !id.is_empty()
        {
            let value = body.object(4096).await?;
            state
                .programs
                .sample(&decode_component(id)?, &Value::Object(value))?;
            return ok(json!({ "accepted": true }));
        }
        if let [id] = parts.as_slice()
            && !id.is_empty()
        {
            if get {
                let id = decode_component(id)?;
                let params = parse_query_params(route_query)?;
                if let Some(raw_wait) = params.get("wait") {
                    let parsed: u64 = raw_wait.parse().map_err(|_| {
                        BleError::msg("wait must be a non-negative integer in milliseconds")
                    })?;
                    let wait_ms = parsed.min(MAX_PROGRAM_WAIT_MS);
                    let stop = state.events_stop.subscribe();
                    return ok(state
                        .programs
                        .wait(&id, wait_ms, Some(signal), Some(stop))
                        .await?);
                }
                return ok(state.programs.get(&id)?);
            }
            if delete {
                return ok(state.programs.stop(&decode_component(id)?).await?);
            }
        }
    }
    if route == "/desktop/import" && post {
        let value = body.object(4096).await?;
        strict(
            &value,
            &["database", "prefix", "apply", "replace", "allowPartial"],
        )?;
        let database = PathBuf::from(required_string(&value, "database")?);
        let prefix = optional_string(&value, "prefix")?;
        let apply = optional_bool(&value, "apply")?.unwrap_or(false);
        let replace = optional_bool(&value, "replace")?.unwrap_or(false);
        let allow_partial = optional_bool(&value, "allowPartial")?.unwrap_or(false);
        let config = controller.config();
        let mut report = tokio::task::spawn_blocking(move || {
            plan_desktop_import(&database, &config, prefix.as_deref())
        })
        .await
        .map_err(|error| BleError::msg(error.to_string()))??;
        if apply && !report.errors.is_empty() && !allow_partial {
            return Err(BleError::msg(format!(
                "Import has unresolved entries: {}",
                report.errors.join("; ")
            )));
        }
        let changes = match state.library.import_library(&report.plan, apply, replace) {
            Ok(changes) => Some(changes),
            Err(error) if !apply => {
                report.errors.push(error.to_string());
                None
            }
            Err(error) => return Err(error),
        };
        let mut result = serde_json::to_value(&report)?;
        result["valid"] = json!(report.errors.is_empty());
        if let Some(changes) = changes {
            result["changes"] = serde_json::to_value(changes)?;
        }
        return ok(result);
    }
    if route == "/mesh/inspect" && get {
        return verified(
            controller
                .native_group(
                    state.library.clone(),
                    None,
                    NativeAction::Inspect,
                    None,
                    None,
                )
                .await?,
        );
    }
    if route == "/mesh/discover" && get {
        return ok(controller.discover_unprovisioned().await?);
    }
    if route == "/mesh/keys" && post {
        let persist = state
            .options
            .persist_mesh
            .clone()
            .ok_or_else(|| BleError::msg("Private mesh persistence is unavailable"))?;
        let value = body.object(4096).await?;
        strict(&value, &["database"])?;
        let database = PathBuf::from(required_string(&value, "database")?);
        let imported = controller.import_device_keys(&database, persist).await?;
        return ok(json!({ "imported": imported }));
    }
    if route == "/overrides" && post {
        let value = body.object(4096).await?;
        strict(&value, &["targets", "minutes"])?;
        let keys = state.all_keys(&targets_field(&value, "targets")?)?;
        let raw = match value.get("minutes") {
            None => controller.override_status(&keys)?,
            Some(Value::Null) => {
                let _mutation_guard = state.begin_mutation();
                state.programs.cancel_targets(&keys).await;
                controller
                    .override_hold(keys, None, Some(signal.clone()))
                    .await?
            }
            Some(Value::String(s)) if s == "never" => {
                let _mutation_guard = state.begin_mutation();
                state.programs.cancel_targets(&keys).await;
                controller
                    .override_hold(keys, None, Some(signal.clone()))
                    .await?
            }
            Some(_) => {
                let minutes = optional_number(&value, "minutes", 0.0, MAX_OVERRIDE_MINUTES, false)?;
                let _mutation_guard = state.begin_mutation();
                state.programs.cancel_targets(&keys).await;
                controller
                    .override_hold(keys, minutes, Some(signal.clone()))
                    .await?
            }
        };
        let serialized: IndexMap<String, Value> = raw
            .into_iter()
            .map(|(k, ms)| {
                (
                    k,
                    if ms >= NO_EXPIRY {
                        Value::String("never".into())
                    } else {
                        json!(ms)
                    },
                )
            })
            .collect();
        if value.contains_key("minutes") {
            state.broadcast_changed("overrides");
        }
        return ok(serialized);
    }
    if route == "/transition" && post {
        let value = body.object(4096).await?;
        strict(&value, &["targets", "action", "args", "seconds"])?;
        let targets = targets_field(&value, "targets")?;
        let action = required_string(&value, "action")?;
        if !["cct", "hsi", "brightness"].contains(&action.as_str()) {
            return Err(BleError::msg(
                "action: Expected 'cct' | 'hsi' | 'brightness'",
            ));
        }
        let args = record(&value, "args")?;
        let seconds = required_number(&value, "seconds", 0.5, 20.0)?;
        let keys = state.keys(&targets)?;
        state.manual(&keys, &action, &args).await?;
        return verified(
            controller
                .transition(keys, &action, args, seconds, Some(signal.clone()))
                .await?,
        );
    }
    if route == "/auto-cct" && post {
        let value = body.object(65536).await?;
        strict(&value, &["targets"])?;
        let raw_targets = match value.get("targets") {
            Some(Value::Array(items)) if !items.is_empty() => items,
            Some(Value::Array(_)) => {
                return Err(BleError::msg(
                    "targets: Array must contain at least 1 element(s)",
                ));
            }
            _ => return Err(BleError::msg("targets: Expected array")),
        };
        let mut targets = Vec::with_capacity(raw_targets.len());
        for entry in raw_targets {
            let Value::Object(map) = entry else {
                return Err(BleError::msg("targets: Expected object"));
            };
            strict(map, &["key", "kelvin", "brightness", "gm"])?;
            let key = required_string(map, "key")?;
            if key.is_empty() {
                return Err(BleError::msg(
                    "key: String must contain at least 1 character(s)",
                ));
            }
            let kelvin = match map.get("kelvin").and_then(Value::as_f64) {
                Some(v) => v,
                None => return Err(BleError::msg("kelvin: Expected number")),
            };
            let brightness = match map.get("brightness") {
                None => None,
                Some(Value::Number(n)) => Some(n.as_f64().unwrap_or(f64::NAN)),
                Some(_) => return Err(BleError::msg("brightness: Expected number")),
            };
            let gm = match map.get("gm") {
                None => None,
                Some(Value::Number(n)) => Some(n.as_f64().unwrap_or(f64::NAN)),
                Some(_) => return Err(BleError::msg("gm: Expected number")),
            };
            targets.push(AutomaticTarget {
                key,
                kelvin,
                brightness,
                gm,
            });
        }
        let results = controller
            .automatic_cct_batch(targets, Some(signal.clone()))
            .await?;
        let applied = results.values().any(|item| item.is_applied());
        return Ok(reply(
            StatusCode::OK,
            json!({
                "ok": true,
                "verified": applied,
                "result": { "results": results }
            }),
        ));
    }
    if let Some(parts) = captures(route, "/lights/") {
        if let [key, "disconnect"] = parts.as_slice()
            && post
            && !key.is_empty()
        {
            let value = body.object(4096).await?;
            strict(&value, &[])?;
            let key = decode_component(key)?;
            state
                .programs
                .cancel_targets(std::slice::from_ref(&key))
                .await;
            let result = controller.disconnect_light(&key)?;
            state.broadcast_changed("metadata");
            return ok(result);
        }
        if let [key, "reconnect"] = parts.as_slice()
            && post
            && !key.is_empty()
        {
            let value = body.object(4096).await?;
            strict(&value, &["force"])?;
            let force = optional_bool(&value, "force")?.unwrap_or(false);
            let key = decode_component(key)?;
            let result = controller
                .reconnect_light(&key, force, Some(signal.clone()))
                .await?;
            state.broadcast_changed("metadata");
            return verified_flag(result.verified, result);
        }
        if let [key, "auto-cct"] = parts.as_slice()
            && post
            && !key.is_empty()
        {
            let value = body.object(4096).await?;
            controller.link().wake();
            let result = controller
                .automatic_cct(&decode_component(key)?, value, Some(signal.clone()))
                .await?;
            return verified_flag(!result.skipped, result);
        }
        if let [key, "info"] = parts.as_slice()
            && get
            && !key.is_empty()
        {
            let key = decode_component(key)?;
            if key == "all" || key.starts_with("group:") {
                let targets = if key == "all" {
                    Targets::All(amaran_mesh::programs::AllTargets::All)
                } else {
                    Targets::Keys(vec![key.clone()])
                };
                let keys = state.keys(&targets)?;
                if keys.is_empty() {
                    return Err(BleError::msg(if key == "all" {
                        "No fixtures configured"
                    } else {
                        "Group has no fixtures"
                    }));
                }
                return verified(
                    controller
                        .product_info_batch(keys, Some(signal.clone()))
                        .await?,
                );
            }
            return verified(controller.product_info(&key).await?);
        }
    }
    if route == "/fans" && (get || post) {
        let (targets, mode, rpm) = if get {
            (
                Targets::All(amaran_mesh::programs::AllTargets::All),
                None,
                None,
            )
        } else {
            let value = body.object(4096).await?;
            strict(&value, &["targets", "mode", "rpm"])?;
            (
                targets_field(&value, "targets")?,
                fan_mode_field(&value)?,
                optional_number(&value, "rpm", 0.0, 65535.0, true)?,
            )
        };
        let keys = state.keys(&targets)?;
        state.stop_for_fan(&keys, mode.as_ref(), rpm).await?;
        let states = controller
            .fans(keys, mode, Some(signal.clone()), rpm)
            .await?;
        return verified(json!({ "states": states }));
    }
    if route == "/batch" && post {
        let value = body.object(4096).await?;
        strict(&value, &["targets", "action", "args", "broadcast"])?;
        let keys = state.keys(&targets_field(&value, "targets")?)?;
        let action = required_string(&value, "action")?;
        let args = record(&value, "args")?;
        let broadcast = optional_bool(&value, "broadcast")?.unwrap_or(false);
        state.manual(&keys, &action, &args).await?;
        return verified(
            controller
                .batch(keys, &action, args, broadcast, Some(signal.clone()), None)
                .await?,
        );
    }
    if route == "/fade" && post {
        let value = body.object(4096).await?;
        strict(&value, &["targets", "brightness", "seconds"])?;
        let keys = state.keys(&targets_field(&value, "targets")?)?;
        let brightness = required_number(&value, "brightness", 0.0, 100.0)?;
        let seconds = required_number(&value, "seconds", 0.5, 20.0)?;
        let args = Args::from_iter([("value".to_owned(), json!(brightness))]);
        state.manual(&keys, "brightness", &args).await?;
        return verified(
            controller
                .fade(keys, brightness, seconds, Some(signal.clone()))
                .await?,
        );
    }
    if let Some(response) = library_route(state, method, route, body, signal).await? {
        return Ok(response);
    }
    if let Some(response) = group_route(state, method, route, body).await? {
        return Ok(response);
    }
    light_route(state, method, route, body, signal).await
}

async fn library_route(
    state: &Arc<AppState>,
    method: &Method,
    route: &str,
    body: &mut BodyReader,
    signal: &Signal,
) -> Result<Option<Response>> {
    let Some(parts) = captures(route, "/library/") else {
        return Ok(None);
    };
    let (collection, key, recall) = match parts.as_slice() {
        [collection] => (*collection, None, false),
        [collection, key] if !key.is_empty() => (*collection, Some(*key), false),
        [collection, key, "recall"] if !key.is_empty() => (*collection, Some(*key), true),
        _ => return Ok(None),
    };
    let Some(collection) = Collection::parse(collection) else {
        return Ok(None);
    };
    let key = key.map(decode_component).transpose()?;
    let library = &state.library;
    let controller = &state.controller;
    if method == Method::GET {
        return Ok(Some(match &key {
            Some(key) => ok(library.find(collection, key)?)?,
            None => respond_json_bytes(StatusCode::OK, library.list_ok_json(collection)?),
        }));
    }
    if let (Some(key), true) = (&key, method == Method::DELETE) {
        library.delete(collection, key)?;
        return Ok(Some(ok(json!({ "deleted": key }))?));
    }
    if method != Method::POST {
        return Ok(None);
    }
    if let (Some(key), true) = (&key, recall) {
        let value = body.object(4096).await?;
        strict(&value, &["target", "targets", "seconds"])?;
        let target = optional_string(&value, "target")?;
        let targets = match value.get("targets") {
            None => None,
            Some(Value::Array(items)) if !items.is_empty() => Some(
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| BleError::msg("targets: Expected string"))?,
            ),
            Some(Value::Array(_)) => {
                return Err(BleError::msg(
                    "targets: Array must contain at least 1 element(s)",
                ));
            }
            Some(_) => return Err(BleError::msg("targets: Expected array of fixture keys")),
        };
        if target.is_some() && targets.is_some() {
            return Err(BleError::msg("Specify either target or targets, not both"));
        }
        let seconds = optional_number(&value, "seconds", 0.5, 20.0, false)?;
        let saved = library.find(collection, key)?;
        if (target.is_some() || targets.is_some())
            && (collection != Collection::Presets || saved.states.len() != 1)
        {
            return Err(BleError::msg(
                "Only a single-fixture preset can be retargeted",
            ));
        }
        let states: IndexMap<String, FixtureState> = match (target, targets) {
            (Some(target), None) => IndexMap::from_iter([(target, saved.states[0].clone())]),
            (None, Some(targets)) => {
                let resolved = state.keys(&Targets::Keys(targets))?;
                if resolved.is_empty() {
                    return Err(BleError::msg("Preset recall requires at least one target"));
                }
                let preset_state = saved.states[0].clone();
                resolved
                    .into_iter()
                    .map(|target_key| (target_key, preset_state.clone()))
                    .collect()
            }
            (None, None) if saved.states.len() > 1 => {
                let connected: IndexMap<String, FixtureState> = saved
                    .states
                    .into_iter()
                    .filter(|(k, _)| !controller.is_disconnected(k))
                    .collect();
                if connected.is_empty() {
                    return Err(BleError::msg(format!(
                        "All fixtures in {} are marked disconnected (away); reconnect a fixture first",
                        saved.name
                    )));
                }
                connected
            }
            (None, None) => saved.states,
            (Some(_), Some(_)) => unreachable!(),
        };
        controller.validate_recall(&states, seconds)?;
        let keys: Vec<String> = states.keys().cloned().collect();
        state.programs.cancel_targets(&keys).await;
        return Ok(Some(match seconds {
            None => verified(controller.restore(states, Some(signal.clone())).await?)?,
            Some(seconds) => verified(
                controller
                    .transition_scene(states, seconds, Some(signal.clone()))
                    .await?,
            )?,
        }));
    }
    let value = body.object(4096).await?;
    strict(&value, &["name", "keys"])?;
    let name = optional_string(&value, "name")?;
    let keys = match value.get("keys") {
        None => None,
        Some(_) => Some(targets_field(&value, "keys")?),
    };
    let existing = key
        .as_deref()
        .map(|key| library.find(collection, key))
        .transpose()?;
    let targets = match (&keys, &existing) {
        (Some(keys), _) => Some(state.keys(keys)?),
        (None, Some(existing)) => Some(existing.states.keys().cloned().collect()),
        (None, None) => None,
    };
    let states = controller.snapshot(targets, true, None).await?;
    signal.check()?;
    let name = name.or_else(|| existing.as_ref().map(|entry| entry.name.clone()));
    let result = library.save(collection, name.as_deref(), states, key.as_deref())?;
    Ok(Some(ok(result)?))
}

async fn group_route(
    state: &Arc<AppState>,
    method: &Method,
    route: &str,
    body: &mut BodyReader,
) -> Result<Option<Response>> {
    let parts: Vec<&str> = if route == "/groups" {
        Vec::new()
    } else if let Some(parts) = captures(route, "/groups/") {
        parts
    } else {
        return Ok(None);
    };
    let (key, suffix) = match parts.as_slice() {
        [] => (None, None),
        [key] if !key.is_empty() => (Some(*key), None),
        [key, suffix @ ("members" | "rename" | "native")] if !key.is_empty() => {
            (Some(*key), Some(*suffix))
        }
        _ => return Ok(None),
    };
    let key = key.map(decode_component).transpose()?;
    let library = &state.library;
    let controller = &state.controller;
    if method == Method::GET {
        return Ok(Some(match &key {
            Some(key) => ok(library.group(key)?)?,
            None => respond_json_bytes(StatusCode::OK, library.groups_ok_json()?),
        }));
    }
    if let (Some(key), true) = (&key, method == Method::DELETE) {
        if library.group(key)?.native.is_some() {
            controller
                .native_group(
                    library.clone(),
                    Some(key.clone()),
                    NativeAction::Disable,
                    None,
                    None,
                )
                .await?;
        }
        library.delete_group(key)?;
        return Ok(Some(ok(json!({ "deleted": key }))?));
    }
    if method != Method::POST {
        return Ok(None);
    }
    if let (Some(key), Some("native")) = (&key, suffix) {
        let value = body.object(4096).await?;
        strict(&value, &["action", "address"])?;
        let action = match required_string(&value, "action")?.as_str() {
            "enable" => NativeAction::Enable,
            "sync" => NativeAction::Sync,
            "disable" => NativeAction::Disable,
            _ => {
                return Err(BleError::msg(
                    "action: Expected 'enable' | 'sync' | 'disable'",
                ));
            }
        };
        let address = optional_number(&value, "address", 49152.0, 65279.0, true)?.map(|a| a as u16);
        let result = controller
            .native_group(library.clone(), Some(key.clone()), action, address, None)
            .await?;
        return Ok(Some(verified(result)?));
    }
    if let (Some(key), Some("members")) = (&key, suffix) {
        let value = body.object(4096).await?;
        strict(&value, &["member", "remove"])?;
        let member = required_string(&value, "member")?;
        let remove = optional_bool(&value, "remove")?.unwrap_or(false);
        if controller.light(&member).is_err() {
            return Err(BleError::msg(format!("Unknown fixture: {member}")));
        }
        if library.group(key)?.native.is_some() {
            let action = if remove {
                NativeAction::Remove
            } else {
                NativeAction::Add
            };
            controller
                .native_group(
                    library.clone(),
                    Some(key.clone()),
                    action,
                    None,
                    Some(member),
                )
                .await?;
        } else {
            library.update_group(key, &member, remove)?;
        }
        return Ok(Some(ok(library.group(key)?)?));
    }
    let value = body.object(4096).await?;
    strict(&value, &["name"])?;
    let name = required_string(&value, "name")?;
    let lower = name.trim().to_lowercase();
    let config = controller.config();
    if lower == "all"
        || config
            .lights
            .iter()
            .any(|light| light.key.to_lowercase() == lower || light.name.to_lowercase() == lower)
    {
        return Err(BleError::msg(
            "Group names must be distinct from all and physical fixture names/keys",
        ));
    }
    let result = match (&key, suffix) {
        (Some(key), Some("rename")) => library.rename_group(key, &name)?,
        _ => library.create_group(&name)?,
    };
    Ok(Some(ok(result)?))
}

async fn light_route(
    state: &Arc<AppState>,
    method: &Method,
    route: &str,
    body: &mut BodyReader,
    signal: &Signal,
) -> Result<Response> {
    let not_found = || {
        Ok(reply(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "error": "Unknown BLE API route" }),
        ))
    };
    let Some(parts) = captures(route, "/lights/") else {
        return not_found();
    };
    let [key, action] = parts.as_slice() else {
        return not_found();
    };
    if key.is_empty()
        || action.is_empty()
        || !action.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    {
        return not_found();
    }
    let readable = ["state", "fan"].contains(action);
    if method != Method::POST && !(method == Method::GET && readable) {
        return not_found();
    }
    let value = if method == Method::GET {
        Args::new()
    } else {
        body.object(4096).await?
    };
    let key = decode_component(key)?;
    let controller = &state.controller;
    if !readable {
        let keys = state.keys(&Targets::Keys(vec![key.clone()]))?;
        state.manual(&keys, action, &value).await?;
    }
    if *action == "fan" {
        strict(&value, &["mode", "rpm"])?;
        let mode = fan_mode_field(&value)?;
        let rpm = optional_number(&value, "rpm", 0.0, 65535.0, true)?;
        let keys = state.keys(&Targets::Keys(vec![key.clone()]))?;
        state.stop_for_fan(&keys, mode.as_ref(), rpm).await?;
        if key.starts_with("group:") {
            let states = controller
                .fans(keys, mode, Some(signal.clone()), rpm)
                .await?;
            #[derive(Serialize)]
            struct FanStatesEnvelope<T> {
                states: T,
            }
            verified(FanStatesEnvelope { states })
        } else {
            verified(
                controller
                    .fan(&key, mode, Some(signal.clone()), rpm)
                    .await?,
            )
        }
    } else if key.starts_with("group:") {
        let group = state.library.group(&key)?;
        let members = state.keys(&Targets::Keys(vec![key.clone()]))?;
        if *action == "state" {
            verified(controller.snapshot(Some(members), false, None).await?)
        } else {
            let address = group
                .native
                .as_ref()
                .filter(|native| native.status == NativeStatus::Ready)
                .map(|native| native.address);
            verified(
                controller
                    .batch(members, action, value, false, Some(signal.clone()), address)
                    .await?,
            )
        }
    } else {
        verified(
            controller
                .execute(&key, action, value, Some(signal.clone()))
                .await?,
        )
    }
}
