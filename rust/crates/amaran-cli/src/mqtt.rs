//! MQTT + Home Assistant autodiscovery bridge for the local verified BLE daemon.
//!
//! Talks to the daemon over loopback HTTP (`/health`, `/dashboard/status`, `/lights/:key/*`),
//! so it automatically inherits verified BLE readback, circadian overrides and cooling safety.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rumqttc::{AsyncClient, Event, Incoming, LastWill, MqttOptions, QoS, Transport};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, Semaphore, mpsc, watch};
use tokio::time::Instant;

use crate::ble_http::{BleHttp, DEFAULT_BLE_URL, SseConnectError};

const SSE_RECONNECT_BASE: Duration = Duration::from_millis(500);
const SSE_RECONNECT_MAX: Duration = Duration::from_secs(5);
const SSE_INITIAL_RECONCILE_GRACE: Duration = Duration::from_millis(150);
const SSE_MAX_LINE_BYTES: usize = 1_048_576;
const SSE_MAX_DATA_LINES: usize = 1024;
const MQTT_MAX_CONCURRENT_COMMANDS: usize = 12;
const MQTT_MAX_PENDING_PER_LIGHT: usize = 8;

/// Parsed Server-Sent Event frame from `/events`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Incremental UTF-8-safe Server-Sent Events parser.
#[derive(Debug, Default)]
pub struct SseParser {
    raw: Vec<u8>,
    event_name: String,
    data_lines: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        if self.raw.len() + chunk.len() > SSE_MAX_LINE_BYTES && !chunk.contains(&b'\n') {
            self.raw.clear();
            self.event_name.clear();
            self.data_lines.clear();
            return Vec::new();
        }
        self.raw.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(nl) = self.raw.iter().position(|&b| b == b'\n') {
            let mut line_bytes = self.raw.drain(..=nl).collect::<Vec<u8>>();
            if line_bytes.len() > SSE_MAX_LINE_BYTES {
                self.event_name.clear();
                self.data_lines.clear();
                continue;
            }
            line_bytes.pop(); // trailing '\n'
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if line.is_empty() {
                if !self.data_lines.is_empty() {
                    let event = if self.event_name.is_empty() {
                        "message".to_owned()
                    } else {
                        std::mem::take(&mut self.event_name)
                    };
                    let data = std::mem::take(&mut self.data_lines).join("\n");
                    events.push(SseEvent { event, data });
                } else {
                    self.event_name.clear();
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line.as_ref(), ""),
            };
            if field == "event" {
                self.event_name = value.to_owned();
            } else if field == "data" && self.data_lines.len() < SSE_MAX_DATA_LINES {
                self.data_lines.push(value.to_owned());
            }
        }
        if self.raw.len() > SSE_MAX_LINE_BYTES {
            self.raw.clear();
            self.event_name.clear();
            self.data_lines.clear();
        }
        events
    }
}

/// Parsed broker connection settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerEndpoint {
    pub host: String,
    pub port: u16,
    pub use_tls: bool,
}

impl BrokerEndpoint {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("MQTT broker address is required (--broker or AMARAN_MQTT_BROKER)");
        }
        let (use_tls, rest) = if let Some(r) = trimmed.strip_prefix("mqtts://") {
            (true, r)
        } else if let Some(r) = trimmed.strip_prefix("mqtt://") {
            (false, r)
        } else if let Some(r) = trimmed.strip_prefix("ssl://") {
            (true, r)
        } else if let Some(r) = trimmed.strip_prefix("tcp://") {
            (false, r)
        } else {
            (false, trimmed)
        };
        let rest = rest.split('/').next().unwrap_or(rest);
        let default_port = if use_tls { 8883 } else { 1883 };
        let (host, port) = if let Some(idx) = rest.rfind(':') {
            let port_str = &rest[idx + 1..];
            let host_part = rest[..idx].trim_matches(|c| c == '[' || c == ']');
            let port: u16 = port_str
                .parse()
                .with_context(|| format!("Invalid MQTT port: {port_str}"))?;
            (host_part.to_owned(), port)
        } else {
            (rest.to_owned(), default_port)
        };
        if host.is_empty() {
            bail!("Invalid MQTT broker host: {raw}");
        }
        Ok(Self {
            host,
            port,
            use_tls,
        })
    }
}

/// Bridge configuration.
#[derive(Debug, Clone)]
pub struct MqttBridgeOptions {
    pub broker: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub client_id: String,
    pub topic_prefix: String,
    pub discovery_prefix: String,
    pub poll_seconds: u64,
    pub ble_url: String,
    pub ble_api_key: Option<String>,
}

/// Light metadata extracted from daemon `/health`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeLight {
    pub key: String,
    pub name: String,
    pub model: String,
    pub cct_min: u32,
    pub cct_max: u32,
    pub hsi_support: bool,
}

impl BridgeLight {
    pub fn from_health_entry(value: &Value) -> Option<Self> {
        let key = value.get("key")?.as_str()?.to_owned();
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&key)
            .to_owned();
        let model = value
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("amaran")
            .to_owned();
        let caps = value.get("capabilities")?;
        let cct_min = caps.get("cct_min").and_then(Value::as_u64).unwrap_or(2700) as u32;
        let cct_max = caps.get("cct_max").and_then(Value::as_u64).unwrap_or(6500) as u32;
        let hsi_support = caps
            .get("hsi_support")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Some(Self {
            key,
            name,
            model,
            cct_min,
            cct_max,
            hsi_support,
        })
    }
}

/// Home Assistant MQTT Light JSON-schema discovery topic & payload.
pub fn discovery_config(
    light: &BridgeLight,
    topic_prefix: &str,
    discovery_prefix: &str,
) -> (String, Value) {
    let prefix = topic_prefix.trim_matches('/');
    let disc = discovery_prefix.trim_matches('/');
    let unique_id = format!("amaran_{}", light.key);
    let topic = format!("{disc}/light/{unique_id}/config");
    let color_modes = if light.hsi_support {
        json!(["color_temp", "hs"])
    } else {
        json!(["color_temp"])
    };
    let payload = json!({
        "unique_id": unique_id,
        "name": light.name,
        "state_topic": format!("{prefix}/{}/state", light.key),
        "command_topic": format!("{prefix}/{}/set", light.key),
        "availability_topic": format!("{prefix}/status"),
        "payload_available": "online",
        "payload_not_available": "offline",
        "schema": "json",
        "brightness": true,
        "brightness_scale": 100,
        "supported_color_modes": color_modes,
        "color_temp_kelvin": true,
        "min_kelvin": light.cct_min,
        "max_kelvin": light.cct_max,
        "device": {
            "identifiers": [unique_id],
            "manufacturer": "Aputure Amaran",
            "model": light.model,
            "name": light.name,
        }
    });
    (topic, payload)
}

/// Converts a daemon fixture state JSON object to a Home Assistant JSON light state payload.
pub fn state_payload(state: &Value) -> Value {
    let sleep = state.get("sleep").and_then(Value::as_bool).unwrap_or(true);
    let intensity_tenths = state
        .get("intensity")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let brightness = (intensity_tenths / 10.0).round().clamp(0.0, 100.0) as u32;
    let mode = state.get("mode").and_then(Value::as_str).unwrap_or("cct");

    let mut out = json!({
        "state": if sleep { "OFF" } else { "ON" },
        "brightness": brightness,
    });
    if mode == "hsi" {
        out["color_mode"] = json!("hs");
        let h = state.get("hue").and_then(Value::as_f64).unwrap_or(0.0);
        let s = state.get("sat").and_then(Value::as_f64).unwrap_or(100.0);
        out["color"] = json!({ "h": h, "s": s });
    } else {
        out["color_mode"] = json!("color_temp");
        if let Some(cct) = state.get("cct").and_then(Value::as_u64) {
            out["color_temp_kelvin"] = json!(cct);
        }
    }
    out
}

/// Daemon HTTP action planned from an incoming Home Assistant JSON light command.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedDaemonCall {
    pub action: &'static str,
    pub body: Value,
}

/// Translates a Home Assistant MQTT JSON light payload into a verified daemon action.
pub fn plan_daemon_command(payload: &Value, light: &BridgeLight) -> Result<PlannedDaemonCall> {
    let Some(obj) = payload.as_object() else {
        bail!("Expected JSON object command payload");
    };
    let state_str = obj
        .get("state")
        .and_then(Value::as_str)
        .map(str::to_ascii_uppercase);
    if state_str.as_deref() == Some("OFF") {
        return Ok(PlannedDaemonCall {
            action: "off",
            body: json!({}),
        });
    }
    let brightness = obj
        .get("brightness")
        .and_then(Value::as_f64)
        .map(|b| b.round().clamp(0.0, 100.0));

    if let Some(color) = obj.get("color").and_then(Value::as_object)
        && let (Some(h), Some(s)) = (
            color.get("h").and_then(Value::as_f64),
            color.get("s").and_then(Value::as_f64),
        )
    {
        if !light.hsi_support {
            bail!("{} does not support HSI color", light.key);
        }
        let mut body = json!({
            "hue": h.rem_euclid(360.0).round(),
            "saturation": s.clamp(0.0, 100.0).round(),
        });
        if let Some(b) = brightness {
            body["brightness"] = json!(b);
        }
        return Ok(PlannedDaemonCall {
            action: "hsi",
            body,
        });
    }

    let kelvin = obj
        .get("color_temp_kelvin")
        .and_then(Value::as_f64)
        .or_else(|| {
            obj.get("color_temp")
                .and_then(Value::as_f64)
                .filter(|m| *m > 0.0)
                .map(|mireds| (1_000_000.0 / mireds).round())
        });
    if let Some(k) = kelvin {
        let clamped = k.clamp(f64::from(light.cct_min), f64::from(light.cct_max));
        let mut body = json!({ "kelvin": clamped });
        if let Some(b) = brightness {
            body["brightness"] = json!(b);
        }
        return Ok(PlannedDaemonCall {
            action: "cct",
            body,
        });
    }

    if let Some(b) = brightness {
        return Ok(PlannedDaemonCall {
            action: "brightness",
            body: json!({ "value": b }),
        });
    }

    if state_str.as_deref() == Some("ON") {
        return Ok(PlannedDaemonCall {
            action: "on",
            body: json!({}),
        });
    }

    bail!("MQTT command had no actionable state, brightness, color_temp, or color fields")
}

struct StatePublisher {
    client: AsyncClient,
    daemon: Arc<BleHttp>,
    prefix: String,
    lights_by_key: Arc<HashMap<String, BridgeLight>>,
    last_published: Arc<Mutex<HashMap<String, String>>>,
    last_command_at: Arc<Mutex<HashMap<String, Instant>>>,
    sync_lock: Mutex<()>,
}

impl StatePublisher {
    async fn publish_lighting(
        &self,
        lighting: &serde_json::Map<String, Value>,
        observed_after: Instant,
    ) {
        let mut to_publish = Vec::new();
        {
            let cmd_times = self.last_command_at.lock().await;
            let mut cache = self.last_published.lock().await;
            for (key, state) in lighting {
                if !self.lights_by_key.contains_key(key) {
                    continue;
                }
                if cmd_times
                    .get(key)
                    .is_some_and(|cmd_at| observed_after < *cmd_at)
                {
                    continue;
                }
                let payload = state_payload(state).to_string();
                if cache.get(key) != Some(&payload) {
                    cache.insert(key.clone(), payload.clone());
                    to_publish.push((format!("{}/{key}/state", self.prefix), payload));
                }
            }
        }
        for (topic, payload) in to_publish {
            let _ = self
                .client
                .publish(topic, QoS::AtLeastOnce, true, payload)
                .await;
        }
    }

    async fn sync_states(&self) -> bool {
        let _guard = self.sync_lock.lock().await;
        let started_at = Instant::now();
        match self.daemon.get_dashboard_status().await {
            Ok(Some(status)) => {
                if let Some(lighting) = status.get("lighting").and_then(Value::as_object) {
                    self.publish_lighting(lighting, started_at).await;
                }
                true
            }
            Ok(None) => false,
            Err(err) => {
                eprintln!("MQTT state poll failed: {err}");
                false
            }
        }
    }
}

async fn sleep_or_shutdown(duration: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    if *shutdown_rx.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        changed = shutdown_rx.changed() => changed.is_err() || *shutdown_rx.borrow(),
        () = tokio::time::sleep(duration) => false,
    }
}

async fn run_polling_only_loop(
    publisher: Arc<StatePublisher>,
    poll_interval: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    publisher.sync_states().await;
    loop {
        if sleep_or_shutdown(poll_interval, shutdown_rx).await {
            break;
        }
        publisher.sync_states().await;
    }
}

async fn run_sse_state_loop(
    publisher: Arc<StatePublisher>,
    supports_events: bool,
    poll_interval: Duration,
    mut connected_rx: watch::Receiver<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    // Wait until the MQTT broker has accepted the connection.
    while !*connected_rx.borrow() {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
            }
            changed = connected_rx.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }

    if !supports_events {
        run_polling_only_loop(publisher, poll_interval, &mut shutdown_rx).await;
        return;
    }

    let mut backoff = SSE_RECONNECT_BASE;
    let mut has_synced_once = false;
    let mut last_fallback_poll: Option<Instant> = None;

    // Single-flight background sync trigger for SSE `changed` events.
    let changed_notify = Arc::new(Notify::new());
    let synced_on_stream = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let changed_task = {
        let publisher = publisher.clone();
        let notify = changed_notify.clone();
        let synced_flag = synced_on_stream.clone();
        let mut stop = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    res = stop.changed() => {
                        if res.is_err() || *stop.borrow() {
                            break;
                        }
                    }
                    () = notify.notified() => {
                        if *stop.borrow() {
                            break;
                        }
                        if publisher.sync_states().await {
                            synced_flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                }
            }
        })
    };

    while !*shutdown_rx.borrow() {
        let mut stream_delivered = false;
        synced_on_stream.store(false, std::sync::atomic::Ordering::Release);
        match publisher.daemon.open_events_stream().await {
            Ok(mut response) => {
                let mut parser = SseParser::new();
                let mut received_initial_status = false;
                let reconcile_deadline = Instant::now() + SSE_INITIAL_RECONCILE_GRACE;
                let mut reconcile_pending = true;

                loop {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                changed_task.abort();
                                return;
                            }
                        }
                        () = tokio::time::sleep_until(reconcile_deadline), if reconcile_pending => {
                            reconcile_pending = false;
                            if !received_initial_status {
                                has_synced_once = true;
                                changed_notify.notify_one();
                            }
                        }
                        chunk = response.chunk() => {
                            match chunk {
                                Ok(Some(bytes)) => {
                                    for ev in parser.feed_bytes(&bytes) {
                                        if ev.event == "status" || ev.event == "message" {
                                            if let Ok(parsed) = serde_json::from_str::<Value>(&ev.data) {
                                                let lighting = parsed
                                                    .get("lighting")
                                                    .or_else(|| parsed.get("result").and_then(|r| r.get("lighting")))
                                                    .and_then(Value::as_object);
                                                if let Some(lighting) = lighting {
                                                    received_initial_status = true;
                                                    reconcile_pending = false;
                                                    has_synced_once = true;
                                                    stream_delivered = true;
                                                    backoff = SSE_RECONNECT_BASE;
                                                    last_fallback_poll = Some(Instant::now());
                                                    publisher.publish_lighting(lighting, Instant::now()).await;
                                                }
                                            }
                                        } else if ev.event == "changed" {
                                            let is_status = serde_json::from_str::<Value>(&ev.data)
                                                .ok()
                                                .and_then(|v| v.get("topic").and_then(Value::as_str).map(str::to_owned))
                                                .is_none_or(|topic| topic == "status");
                                            if is_status {
                                                changed_notify.notify_one();
                                            }
                                        }
                                    }
                                }
                                Ok(None) => {
                                    if !*shutdown_rx.borrow() {
                                        eprintln!("MQTT SSE stream closed by daemon; reconnecting...");
                                    }
                                    break;
                                }
                                Err(err) => {
                                    if !*shutdown_rx.borrow() {
                                        eprintln!("MQTT SSE stream error: {err}; reconnecting...");
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Err(SseConnectError::Unsupported(_)) => {
                changed_task.abort();
                run_polling_only_loop(publisher, poll_interval, &mut shutdown_rx).await;
                return;
            }
            Err(SseConnectError::Transient(err)) => {
                if !*shutdown_rx.borrow() {
                    eprintln!("MQTT SSE connect failed: {err}; retrying with fallback polling...");
                }
            }
        }

        if *shutdown_rx.borrow() {
            break;
        }
        if synced_on_stream.load(std::sync::atomic::Ordering::Acquire) {
            stream_delivered = true;
            backoff = SSE_RECONNECT_BASE;
            last_fallback_poll = Some(Instant::now());
        }
        let should_poll_now = !has_synced_once
            || (!stream_delivered
                && last_fallback_poll.is_none_or(|at| at.elapsed() >= poll_interval));
        if should_poll_now {
            if publisher.sync_states().await {
                has_synced_once = true;
            }
            last_fallback_poll = Some(Instant::now());
        }
        if sleep_or_shutdown(backoff, &mut shutdown_rx).await {
            break;
        }
        backoff = (backoff * 2).min(SSE_RECONNECT_MAX);
    }

    changed_task.abort();
}

/// Runs the foreground MQTT bridge until Ctrl-C / SIGTERM.
pub async fn run_mqtt_bridge(opts: MqttBridgeOptions) -> Result<()> {
    run_mqtt_bridge_until(opts, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

/// Runs the MQTT bridge until `shutdown` resolves.
pub async fn run_mqtt_bridge_until<F>(opts: MqttBridgeOptions, shutdown: F) -> Result<()>
where
    F: Future<Output = ()>,
{
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let endpoint = BrokerEndpoint::parse(&opts.broker)?;
    let ble_url = if opts.ble_url.is_empty() {
        DEFAULT_BLE_URL.to_owned()
    } else {
        opts.ble_url.clone()
    };
    let daemon = Arc::new(BleHttp::new(&ble_url, opts.ble_api_key.clone()));
    let health_envelope = daemon
        .get_health()
        .await
        .map_err(|e| anyhow::anyhow!(e))?
        .ok_or_else(|| anyhow::anyhow!("Daemon returned empty /health"))?;
    let health = health_envelope.get("data").unwrap_or(&health_envelope);
    let supports_events = health
        .get("features")
        .and_then(|f| f.get("events"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let lights: Vec<BridgeLight> = health
        .get("lights")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(BridgeLight::from_health_entry)
        .collect();
    if lights.is_empty() {
        bail!("No fixtures reported by BLE daemon at {ble_url}");
    }
    let lights = Arc::new(lights);
    let lights_by_key: Arc<HashMap<String, BridgeLight>> =
        Arc::new(lights.iter().cloned().map(|l| (l.key.clone(), l)).collect());

    let prefix = opts.topic_prefix.trim_matches('/').to_owned();
    let discovery_prefix = opts.discovery_prefix.clone();
    let availability_topic = format!("{prefix}/status");

    let mut mqtt_opts = MqttOptions::new(&opts.client_id, &endpoint.host, endpoint.port);
    mqtt_opts.set_keep_alive(Duration::from_secs(30));
    mqtt_opts.set_last_will(LastWill::new(
        &availability_topic,
        "offline",
        QoS::AtLeastOnce,
        true,
    ));
    if let Some(user) = opts.username.as_deref().filter(|u| !u.is_empty()) {
        mqtt_opts.set_credentials(user, opts.password.as_deref().unwrap_or(""));
    }
    if endpoint.use_tls {
        mqtt_opts.set_transport(Transport::tls_with_default_config());
    }

    let channel_cap = (lights.len().saturating_mul(4) + 64).clamp(128, 4096);
    let (client, mut eventloop) = AsyncClient::new(mqtt_opts, channel_cap);

    let last_published: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let last_command_at: Arc<Mutex<HashMap<String, Instant>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let cmd_semaphore = Arc::new(Semaphore::new(MQTT_MAX_CONCURRENT_COMMANDS));
    let mut per_light_tx: HashMap<String, mpsc::Sender<PlannedDaemonCall>> = HashMap::new();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (connected_tx, connected_rx) = watch::channel(false);

    let publisher = Arc::new(StatePublisher {
        client: client.clone(),
        daemon: daemon.clone(),
        prefix: prefix.clone(),
        lights_by_key: lights_by_key.clone(),
        last_published: last_published.clone(),
        last_command_at: last_command_at.clone(),
        sync_lock: Mutex::new(()),
    });

    let poll_interval = Duration::from_secs(opts.poll_seconds.max(2));
    let sse_task = tokio::spawn(run_sse_state_loop(
        publisher.clone(),
        supports_events,
        poll_interval,
        connected_rx,
        shutdown_rx.clone(),
    ));

    let mut announced_connect = false;
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            () = &mut shutdown => {
                let _ = shutdown_tx.send(true);
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    client.publish(&availability_topic, QoS::AtLeastOnce, true, "offline"),
                )
                .await;
                let _ = tokio::time::timeout(Duration::from_secs(2), client.disconnect()).await;
                break;
            }
            event = eventloop.poll() => {
                match event {
                    Ok(Event::Incoming(Incoming::Publish(msg))) => {
                        let Some(rest) = msg.topic.strip_prefix(&format!("{prefix}/")) else {
                            continue;
                        };
                        let Some(key) = rest.strip_suffix("/set") else {
                            continue;
                        };
                        let Some(light) = lights_by_key.get(key) else {
                            continue;
                        };
                        let parsed: Value = match serde_json::from_slice(&msg.payload) {
                            Ok(v) => v,
                            Err(err) => {
                                eprintln!("MQTT invalid JSON on {}: {err}", msg.topic);
                                continue;
                            }
                        };
                        match plan_daemon_command(&parsed, light) {
                            Ok(call) => {
                                let tx = per_light_tx.entry(key.to_owned()).or_insert_with(|| {
                                    let (tx, mut rx) = mpsc::channel::<PlannedDaemonCall>(
                                        MQTT_MAX_PENDING_PER_LIGHT,
                                    );
                                    let daemon = daemon.clone();
                                    let client = client.clone();
                                    let last_published = last_published.clone();
                                    let last_command_at = last_command_at.clone();
                                    let semaphore = cmd_semaphore.clone();
                                    let worker_key = key.to_owned();
                                    let state_topic = format!("{prefix}/{worker_key}/state");
                                    tokio::spawn(async move {
                                        while let Some(cmd) = rx.recv().await {
                                            let Ok(_permit) = semaphore.clone().acquire_owned().await
                                            else {
                                                break;
                                            };
                                            match daemon
                                                .post_light_action(&worker_key, cmd.action, cmd.body)
                                                .await
                                            {
                                                Ok(Some(verified)) => {
                                                    let done_at = Instant::now();
                                                    let payload =
                                                        state_payload(&verified).to_string();
                                                    {
                                                        let mut times =
                                                            last_command_at.lock().await;
                                                        times.insert(worker_key.clone(), done_at);
                                                    }
                                                    {
                                                        let mut cache = last_published.lock().await;
                                                        cache.insert(
                                                            worker_key.clone(),
                                                            payload.clone(),
                                                        );
                                                    }
                                                    let _ = client
                                                        .publish(
                                                            &state_topic,
                                                            QoS::AtLeastOnce,
                                                            true,
                                                            payload,
                                                        )
                                                        .await;
                                                }
                                                Ok(None) => {}
                                                Err(err) => eprintln!(
                                                    "MQTT command failed for {worker_key}: {err}"
                                                ),
                                            }
                                        }
                                    });
                                    tx
                                });
                                if let Err(err) = tx.try_send(call) {
                                    eprintln!("MQTT command queue full for {key}: {err}");
                                }
                            }
                            Err(err) => eprintln!("MQTT ignored command for {key}: {err}"),
                        }
                    }
                    Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                        if !announced_connect {
                            announced_connect = true;
                            println!(
                                "MQTT bridge connected to {}:{} for {} fixture(s) (prefix: {prefix}, discovery: {discovery_prefix})",
                                endpoint.host,
                                endpoint.port,
                                lights.len(),
                            );
                        } else {
                            last_published.lock().await.clear();
                        }
                        let _ = connected_tx.send(true);
                        let client = client.clone();
                        let lights = lights.clone();
                        let availability_topic = availability_topic.clone();
                        let prefix = prefix.clone();
                        let discovery_prefix = discovery_prefix.clone();
                        tokio::spawn(async move {
                            let _ = client
                                .publish(&availability_topic, QoS::AtLeastOnce, true, "online")
                                .await;
                            for light in lights.iter() {
                                let (disc_topic, disc_payload) =
                                    discovery_config(light, &prefix, &discovery_prefix);
                                let _ = client
                                    .publish(
                                        disc_topic,
                                        QoS::AtLeastOnce,
                                        true,
                                        disc_payload.to_string(),
                                    )
                                    .await;
                                let _ = client
                                    .subscribe(format!("{prefix}/{}/set", light.key), QoS::AtLeastOnce)
                                    .await;
                            }
                        });
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("MQTT connection error: {err}; retrying...");
                        let mut stop = shutdown_rx.clone();
                        tokio::select! {
                            () = &mut shutdown => {
                                let _ = shutdown_tx.send(true);
                                break;
                            }
                            _ = sleep_or_shutdown(Duration::from_secs(3), &mut stop) => {}
                        }
                    }
                }
            }
        }
    }

    sse_task.abort();
    let _ = sse_task.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ray() -> BridgeLight {
        BridgeLight {
            key: "ray".into(),
            name: "Ray 120c".into(),
            model: "ray-120c".into(),
            cct_min: 2300,
            cct_max: 10000,
            hsi_support: true,
        }
    }

    fn desk() -> BridgeLight {
        BridgeLight {
            key: "desk".into(),
            name: "200x desk".into(),
            model: "200x-s".into(),
            cct_min: 2700,
            cct_max: 6500,
            hsi_support: false,
        }
    }

    #[test]
    fn parses_broker_urls_and_defaults() {
        assert_eq!(
            BrokerEndpoint::parse("192.168.1.5").unwrap(),
            BrokerEndpoint {
                host: "192.168.1.5".into(),
                port: 1883,
                use_tls: false
            }
        );
        assert_eq!(
            BrokerEndpoint::parse("mqtts://broker.local:8884").unwrap(),
            BrokerEndpoint {
                host: "broker.local".into(),
                port: 8884,
                use_tls: true
            }
        );
    }

    #[test]
    fn generates_home_assistant_discovery_and_state() {
        let (topic, cfg) = discovery_config(&ray(), "amaran", "homeassistant");
        assert_eq!(topic, "homeassistant/light/amaran_ray/config");
        assert_eq!(cfg["supported_color_modes"], json!(["color_temp", "hs"]));
        assert_eq!(cfg["min_kelvin"], 2300);
        assert_eq!(cfg["max_kelvin"], 10000);

        let (_, bi_cfg) = discovery_config(&desk(), "amaran", "homeassistant");
        assert_eq!(bi_cfg["supported_color_modes"], json!(["color_temp"]));

        let st = state_payload(&json!({
            "sleep": false,
            "intensity": 550,
            "mode": "cct",
            "cct": 4300
        }));
        assert_eq!(
            st,
            json!({ "state": "ON", "brightness": 55, "color_mode": "color_temp", "color_temp_kelvin": 4300 })
        );
    }

    #[test]
    fn plans_daemon_commands_from_ha_payloads() {
        assert_eq!(
            plan_daemon_command(&json!({"state": "OFF"}), &desk()).unwrap(),
            PlannedDaemonCall {
                action: "off",
                body: json!({})
            }
        );
        assert_eq!(
            plan_daemon_command(
                &json!({"state": "ON", "color_temp_kelvin": 5600, "brightness": 40}),
                &desk()
            )
            .unwrap(),
            PlannedDaemonCall {
                action: "cct",
                body: json!({"kelvin": 5600.0, "brightness": 40.0})
            }
        );
        // Mired conversion (250 mireds = 4000K)
        assert_eq!(
            plan_daemon_command(&json!({"color_temp": 250}), &desk()).unwrap(),
            PlannedDaemonCall {
                action: "cct",
                body: json!({"kelvin": 4000.0})
            }
        );
        assert_eq!(
            plan_daemon_command(
                &json!({"color": {"h": 240, "s": 100}, "brightness": 25}),
                &ray()
            )
            .unwrap(),
            PlannedDaemonCall {
                action: "hsi",
                body: json!({"hue": 240.0, "saturation": 100.0, "brightness": 25.0})
            }
        );
        assert!(plan_daemon_command(&json!({"color": {"h": 240, "s": 100}}), &desk()).is_err());
    }

    #[test]
    fn sse_parser_handles_split_chunks_comments_and_crlf() {
        let mut parser = SseParser::new();
        assert!(
            parser
                .feed_bytes(b": connected\r\n\r\nevent: sta")
                .is_empty()
        );
        assert_eq!(
            parser.feed_bytes(b"tus\r\ndata: {\"lighting\":{}}\r\n\r\n"),
            vec![SseEvent {
                event: "status".into(),
                data: "{\"lighting\":{}}".into(),
            }]
        );
        assert_eq!(
            parser.feed_bytes(b"event: changed\ndata: a\ndata: b\n\n"),
            vec![SseEvent {
                event: "changed".into(),
                data: "a\nb".into(),
            }]
        );
    }

    // ---------------- Integration Test Harness ----------------

    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::{broadcast, mpsc};

    fn encode_rem_len(mut len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut digit = (len % 128) as u8;
            len /= 128;
            if len > 0 {
                digit |= 0x80;
            }
            out.push(digit);
            if len == 0 {
                break;
            }
        }
        out
    }

    fn encode_server_publish(topic: &str, payload: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
        body.extend_from_slice(topic.as_bytes());
        body.extend_from_slice(payload.as_bytes());
        let mut pkt = vec![0x30];
        pkt.extend_from_slice(&encode_rem_len(body.len()));
        pkt.extend_from_slice(&body);
        pkt
    }

    struct MockBroker {
        port: u16,
        pub_rx: mpsc::UnboundedReceiver<(String, String)>,
        sub_count: Arc<AtomicUsize>,
        inject_tx: broadcast::Sender<Vec<u8>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl MockBroker {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (pub_tx, pub_rx) = mpsc::unbounded_channel();
            let (inject_tx, _) = broadcast::channel::<Vec<u8>>(128);
            let sub_count = Arc::new(AtomicUsize::new(0));
            let sub_count_bg = sub_count.clone();
            let inject_tx_bg = inject_tx.clone();

            let task = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let pub_tx = pub_tx.clone();
                    let sub_count = sub_count_bg.clone();
                    let mut inject_rx = inject_tx_bg.subscribe();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        loop {
                            tokio::select! {
                                frame = inject_rx.recv() => {
                                    if let Ok(bytes) = frame
                                        && stream.write_all(&bytes).await.is_err()
                                    {
                                        break;
                                    }
                                }
                                read = stream.read(&mut tmp) => {
                                    let Ok(n) = read else { break };
                                    if n == 0 {
                                        break;
                                    }
                                    buf.extend_from_slice(&tmp[..n]);
                                    loop {
                                        if buf.len() < 2 {
                                            break;
                                        }
                                        let header = buf[0];
                                        let mut mult = 1usize;
                                        let mut rem = 0usize;
                                        let mut pos = 1usize;
                                        let mut complete = false;
                                        while pos < buf.len() && pos < 5 {
                                            let byte = buf[pos];
                                            pos += 1;
                                            rem += ((byte & 0x7f) as usize) * mult;
                                            if (byte & 0x80) == 0 {
                                                complete = true;
                                                break;
                                            }
                                            mult *= 128;
                                        }
                                        if !complete || pos + rem > buf.len() {
                                            break;
                                        }
                                        let body = buf[pos..pos + rem].to_vec();
                                        buf.drain(..pos + rem);
                                        let pkt_type = header >> 4;
                                        let flags = header & 0x0f;
                                        match pkt_type {
                                            1 => {
                                                let _ = stream.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                                            }
                                            3 => {
                                                let qos = (flags >> 1) & 0x03;
                                                let tlen = u16::from_be_bytes([body[0], body[1]]) as usize;
                                                let topic = String::from_utf8_lossy(&body[2..2 + tlen]).into_owned();
                                                let mut pstart = 2 + tlen;
                                                if qos > 0 {
                                                    let pid = [body[pstart], body[pstart + 1]];
                                                    pstart += 2;
                                                    if qos == 1 {
                                                        let _ = stream.write_all(&[0x40, 0x02, pid[0], pid[1]]).await;
                                                    }
                                                }
                                                let payload = String::from_utf8_lossy(&body[pstart..]).into_owned();
                                                let _ = pub_tx.send((topic, payload));
                                            }
                                            8 => {
                                                let pid = [body[0], body[1]];
                                                let mut p = 2;
                                                let mut count = 0usize;
                                                while p + 2 <= body.len() {
                                                    let tlen = u16::from_be_bytes([body[p], body[p + 1]]) as usize;
                                                    p += 2 + tlen + 1;
                                                    count += 1;
                                                }
                                                sub_count.fetch_add(count, Ordering::SeqCst);
                                                let mut ack = vec![0x90];
                                                ack.extend_from_slice(&encode_rem_len(2 + count));
                                                ack.extend_from_slice(&pid);
                                                ack.extend(std::iter::repeat_n(0x01u8, count));
                                                let _ = stream.write_all(&ack).await;
                                            }
                                            12 => {
                                                let _ = stream.write_all(&[0xd0, 0x00]).await;
                                            }
                                            14 => return,
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
            });

            Self {
                port,
                pub_rx,
                sub_count,
                inject_tx,
                task,
            }
        }

        fn send_publish(&self, topic: &str, payload: &str) {
            let _ = self.inject_tx.send(encode_server_publish(topic, payload));
        }

        async fn wait_publish<P>(&mut self, mut predicate: P, timeout: Duration) -> (String, String)
        where
            P: FnMut(&str, &str) -> bool,
        {
            tokio::time::timeout(timeout, async {
                while let Some((topic, payload)) = self.pub_rx.recv().await {
                    if predicate(&topic, &payload) {
                        return (topic, payload);
                    }
                }
                panic!("broker channel closed unexpectedly");
            })
            .await
            .expect("timed out waiting for MQTT publish")
        }
    }

    impl Drop for MockBroker {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    struct MockDaemonState {
        lights: Vec<Value>,
        lighting: Mutex<serde_json::Map<String, Value>>,
        health_calls: AtomicUsize,
        status_calls: AtomicUsize,
        events_calls: AtomicUsize,
        support_events: bool,
        slow_light: Option<(String, Duration)>,
        sse_tx: broadcast::Sender<String>,
        drop_sse_tx: broadcast::Sender<()>,
    }

    impl MockDaemonState {
        fn new(num_lights: usize, support_events: bool) -> Arc<Self> {
            let mut lights = Vec::new();
            let mut lighting = serde_json::Map::new();
            for i in 0..num_lights {
                let key = if num_lights == 1 {
                    "desk".to_owned()
                } else {
                    format!("light-{i}")
                };
                lights.push(json!({
                    "key": key,
                    "name": format!("Light {key}"),
                    "model": "200x-s",
                    "capabilities": { "cct_min": 2700, "cct_max": 6500, "hsi_support": false }
                }));
                lighting.insert(
                    key,
                    json!({ "sleep": false, "intensity": 500, "mode": "cct", "cct": 4500 }),
                );
            }
            let (sse_tx, _) = broadcast::channel(64);
            let (drop_sse_tx, _) = broadcast::channel(16);
            Arc::new(Self {
                lights,
                lighting: Mutex::new(lighting),
                health_calls: AtomicUsize::new(0),
                status_calls: AtomicUsize::new(0),
                events_calls: AtomicUsize::new(0),
                support_events,
                slow_light: None,
                sse_tx,
                drop_sse_tx,
            })
        }

        async fn status_json(&self) -> Value {
            let lighting = self.lighting.lock().await.clone();
            json!({
                "version": 1,
                "updatedAt": "2026-01-01T00:00:00Z",
                "connected": true,
                "lighting": Value::Object(lighting),
                "fans": {}
            })
        }
    }

    async fn spawn_mock_daemon(state: Arc<MockDaemonState>) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    let mut req_buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        req_buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };
                    let head = String::from_utf8_lossy(&req_buf[..header_end]).into_owned();
                    let first_line = head.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let content_len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while req_buf.len() < header_end + 4 + content_len {
                        let Ok(n) = stream.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&tmp[..n]);
                    }
                    let body_bytes = &req_buf[header_end + 4..];

                    if method == "GET" && (path == "/" || path == "/health") {
                        state.health_calls.fetch_add(1, Ordering::SeqCst);
                        let body = json!({
                            "ok": true,
                            "connected": true,
                            "features": {
                                "verifiedCommands": true,
                                "events": state.support_events
                            },
                            "lights": state.lights,
                            "groups": []
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if method == "GET" && path == "/events" {
                        state.events_calls.fetch_add(1, Ordering::SeqCst);
                        if !state.support_events {
                            let body = r#"{"ok":false,"error":"not found"}"#;
                            let resp = format!(
                                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                            return;
                        }
                        let mut sse_rx = state.sse_tx.subscribe();
                        let mut drop_rx = state.drop_sse_tx.subscribe();
                        let initial = state.status_json().await;
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\n\r\n";
                        if stream.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        let frame = format!("event: status\ndata: {initial}\n\n");
                        if stream.write_all(frame.as_bytes()).await.is_err() {
                            return;
                        }
                        loop {
                            tokio::select! {
                                _ = drop_rx.recv() => break,
                                msg = sse_rx.recv() => {
                                    match msg {
                                        Ok(frame) => {
                                            if stream.write_all(frame.as_bytes()).await.is_err() {
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                        }
                    } else if method == "GET" && path == "/dashboard/status" {
                        state.status_calls.fetch_add(1, Ordering::SeqCst);
                        let body = json!({
                            "ok": true,
                            "verified": true,
                            "result": state.status_json().await
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if method == "POST"
                        && let Some(rest) = path.strip_prefix("/lights/")
                        && let Some((key, action)) = rest.split_once('/')
                    {
                        if let Some((slow_key, delay)) = &state.slow_light
                            && slow_key == key
                        {
                            tokio::time::sleep(*delay).await;
                        }
                        let payload: Value =
                            serde_json::from_slice(body_bytes).unwrap_or_else(|_| json!({}));
                        let updated = {
                            let mut map = state.lighting.lock().await;
                            let entry = map
                                .entry(key.to_owned())
                                .or_insert_with(|| json!({"sleep": false, "intensity": 500, "mode": "cct", "cct": 4500}));
                            if action == "brightness"
                                && let Some(v) = payload.get("value").and_then(Value::as_f64)
                            {
                                entry["intensity"] = json!((v * 10.0).round() as u64);
                                entry["sleep"] = json!(false);
                            }
                            entry.clone()
                        };
                        let body =
                            json!({ "ok": true, "verified": true, "result": updated }).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });
        (port, task)
    }

    #[tokio::test]
    async fn mqtt_bridge_uses_sse_with_single_startup_health_and_reconnects_on_drop() {
        let mut broker = MockBroker::start().await;
        let state = MockDaemonState::new(1, true);
        let (daemon_port, daemon_task) = spawn_mock_daemon(state.clone()).await;

        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let opts = MqttBridgeOptions {
            broker: format!("127.0.0.1:{}", broker.port),
            username: None,
            password: None,
            client_id: "test-sse".into(),
            topic_prefix: "amaran".into(),
            discovery_prefix: "homeassistant".into(),
            poll_seconds: 10,
            ble_url: format!("http://127.0.0.1:{daemon_port}"),
            ble_api_key: None,
        };
        let bridge = tokio::spawn(run_mqtt_bridge_until(opts, async move {
            let _ = stop_rx.await;
        }));

        // Initial state arrives over SSE with exactly 1 startup health call and 0 /dashboard/status polls.
        broker
            .wait_publish(
                |t, p| t == "amaran/desk/state" && p.contains("\"brightness\":50"),
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(state.health_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.events_calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.status_calls.load(Ordering::SeqCst), 0);

        // External SSE push propagates immediately without polling /dashboard/status.
        {
            let mut map = state.lighting.lock().await;
            map["desk"]["intensity"] = json!(760);
        }
        let frame = format!("event: status\ndata: {}\n\n", state.status_json().await);
        let t0 = Instant::now();
        let _ = state.sse_tx.send(frame);
        broker
            .wait_publish(
                |t, p| t == "amaran/desk/state" && p.contains("\"brightness\":76"),
                Duration::from_secs(3),
            )
            .await;
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert_eq!(state.status_calls.load(Ordering::SeqCst), 0);

        // Drop SSE stream mid-flight, update state, verify automatic SSE reconnect & state sync.
        {
            let mut map = state.lighting.lock().await;
            map["desk"]["intensity"] = json!(890);
        }
        let _ = state.drop_sse_tx.send(());
        broker
            .wait_publish(
                |t, p| t == "amaran/desk/state" && p.contains("\"brightness\":89"),
                Duration::from_secs(5),
            )
            .await;
        assert!(state.events_calls.load(Ordering::SeqCst) >= 2);

        // Verify post-reconnect SSE push flows immediately with zero extra polls.
        {
            let mut map = state.lighting.lock().await;
            map["desk"]["intensity"] = json!(940);
        }
        let frame2 = format!("event: status\ndata: {}\n\n", state.status_json().await);
        let _ = state.sse_tx.send(frame2);
        broker
            .wait_publish(
                |t, p| t == "amaran/desk/state" && p.contains("\"brightness\":94"),
                Duration::from_secs(3),
            )
            .await;
        assert_eq!(state.status_calls.load(Ordering::SeqCst), 0);

        let _ = stop_tx.send(());
        bridge.await.unwrap().unwrap();
        daemon_task.abort();
    }

    #[tokio::test]
    async fn mqtt_bridge_handles_50_lights_without_deadlock_and_dispatches_commands_non_blocking() {
        let mut broker = MockBroker::start().await;
        let mut raw = Arc::try_unwrap(MockDaemonState::new(50, true))
            .ok()
            .unwrap();
        raw.slow_light = Some(("light-0".into(), Duration::from_millis(450)));
        let state = Arc::new(raw);
        let (daemon_port, daemon_task) = spawn_mock_daemon(state.clone()).await;

        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let opts = MqttBridgeOptions {
            broker: format!("127.0.0.1:{}", broker.port),
            username: None,
            password: None,
            client_id: "test-huge50".into(),
            topic_prefix: "amaran".into(),
            discovery_prefix: "homeassistant".into(),
            poll_seconds: 10,
            ble_url: format!("http://127.0.0.1:{daemon_port}"),
            ble_api_key: None,
        };
        let bridge = tokio::spawn(run_mqtt_bridge_until(opts, async move {
            let _ = stop_rx.await;
        }));

        // All 50 subscriptions must complete promptly without deadlocking the rumqttc channel.
        let deadline = Instant::now() + Duration::from_secs(5);
        while broker.sub_count.load(Ordering::SeqCst) < 50 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for 50 subscriptions (got {})",
                broker.sub_count.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Drain initial state messages briefly.
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Send a slow 450ms command to light-0, then immediately send fast commands to light-1..light-3.
        broker.send_publish("amaran/light-0/set", r#"{"brightness":80}"#);
        tokio::time::sleep(Duration::from_millis(15)).await;
        let t_fast = Instant::now();
        broker.send_publish("amaran/light-1/set", r#"{"brightness":61}"#);
        broker.send_publish("amaran/light-2/set", r#"{"brightness":62}"#);
        broker.send_publish("amaran/light-3/set", r#"{"brightness":63}"#);

        let mut seen = [false; 3];
        while !seen.iter().all(|&x| x) {
            let (topic, payload) = broker
                .wait_publish(
                    |t, p| {
                        (t == "amaran/light-1/state" && p.contains("\"brightness\":61"))
                            || (t == "amaran/light-2/state" && p.contains("\"brightness\":62"))
                            || (t == "amaran/light-3/state" && p.contains("\"brightness\":63"))
                    },
                    Duration::from_secs(3),
                )
                .await;
            if topic == "amaran/light-1/state" && payload.contains("\"brightness\":61") {
                seen[0] = true;
            } else if topic == "amaran/light-2/state" && payload.contains("\"brightness\":62") {
                seen[1] = true;
            } else if topic == "amaran/light-3/state" && payload.contains("\"brightness\":63") {
                seen[2] = true;
            }
        }
        // Fast lights must finish well before the 450ms slow light finishes!
        assert!(
            t_fast.elapsed() < Duration::from_millis(250),
            "fast commands were blocked by slow light-0 ({:?})",
            t_fast.elapsed()
        );

        // And slow light-0 still completes normally.
        broker
            .wait_publish(
                |t, p| t == "amaran/light-0/state" && p.contains("\"brightness\":80"),
                Duration::from_secs(3),
            )
            .await;

        let _ = stop_tx.send(());
        bridge.await.unwrap().unwrap();
        daemon_task.abort();
    }

    #[tokio::test]
    async fn mqtt_bridge_falls_back_to_polling_when_events_returns_404() {
        let mut broker = MockBroker::start().await;
        let state = MockDaemonState::new(1, false);
        let (daemon_port, daemon_task) = spawn_mock_daemon(state.clone()).await;

        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let opts = MqttBridgeOptions {
            broker: format!("127.0.0.1:{}", broker.port),
            username: None,
            password: None,
            client_id: "test-legacy-poll".into(),
            topic_prefix: "amaran".into(),
            discovery_prefix: "homeassistant".into(),
            poll_seconds: 2,
            ble_url: format!("http://127.0.0.1:{daemon_port}"),
            ble_api_key: None,
        };
        let bridge = tokio::spawn(run_mqtt_bridge_until(opts, async move {
            let _ = stop_rx.await;
        }));

        broker
            .wait_publish(
                |t, p| t == "amaran/desk/state" && p.contains("\"brightness\":50"),
                Duration::from_secs(5),
            )
            .await;
        assert!(state.status_calls.load(Ordering::SeqCst) >= 1);

        let _ = stop_tx.send(());
        bridge.await.unwrap().unwrap();
        daemon_task.abort();
    }
}
