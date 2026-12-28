//! The Amaran Desktop (WebSocket) backend: a port of `src/deviceControl/lightControl.ts` and
//! `lightControlCommands.ts`, plus the Desktop half of `createController` in `cli.ts`.
//!
//! Like the TypeScript `LightController`, a connection keeps a map of callbacks keyed by
//! `<type>_<node_id>` (or `<type>`), answers them in FIFO order as responses arrive, and fetches
//! `get_device_list` once on connect without sending unsolicited scene or node-config requests.
//!
//! Unlike `LightController`, a command is never left unanswered: callbacks still pending when
//! the wait for replies times out, when the connection closes, or that are sent after it closed,
//! fail with [`TIMED_OUT`] or [`DISCONNECTED`].

pub mod autostart;
pub mod discovery;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::ble_http::{CmdResult, Data, Device};
use crate::js::{self, to_js_string, truthy};
use crate::style::{blue, green, red, yellow};

/// `DEVICE_DEFAULTS.commandThrottleDelay`.
const COMMAND_THROTTLE: Duration = Duration::from_millis(250);
pub(crate) fn command_throttle() -> Duration {
    std::env::var("AMARAN_DESKTOP_THROTTLE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(COMMAND_THROTTLE, Duration::from_millis)
}
/// `connectWithUrl`'s timeout in `cli.ts`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// `disconnect()` waits this long for outstanding callbacks.
const PENDING_TIMEOUT: Duration = Duration::from_millis(5000);
fn pending_timeout() -> Duration {
    std::env::var("AMARAN_DESKTOP_PENDING_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(PENDING_TIMEOUT, Duration::from_millis)
}
/// How long `disconnect()` waits for the server's close frame before giving up.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// The URL used when nothing is configured and discovery finds nothing.
pub const DEFAULT_WS_URL: &str = "ws://localhost:60124";
/// `requireBleController`'s error.
pub const REQUIRES_BLE: &str = "This operation requires --backend ble";
/// The failure of a command whose reply never arrived before the connection closed.
pub const DISCONNECTED: &str = "Disconnected from WebSocket server";
/// The failure of a command still unanswered when the wait for outstanding replies ends.
pub const TIMED_OUT: &str = "Timed out waiting for a reply from Amaran Desktop";

/// A server reply as seen by a `CommandCallback`: `(success, message, data)`.
#[derive(Debug, Clone)]
pub struct Reply {
    pub success: bool,
    pub message: Option<Value>,
    pub data: Data,
}

impl Reply {
    /// `commandCallbackResult`: resolve with `data`, or reject with `new Error(message)`.
    pub fn into_result(self) -> CmdResult {
        if self.success {
            Ok(self.data)
        } else {
            Err(match self.message {
                None => String::new(),
                Some(message) => to_js_string(Some(&message)),
            })
        }
    }
}

type Callback = Box<dyn FnOnce(Reply) + Send>;
/// A callback shared by every light of an `...ForAllLights` call.
pub type AllCallback = Arc<dyn Fn(CmdResult) + Send + Sync>;

#[derive(Default)]
struct State {
    open: bool,
    /// Pending callbacks per key, each tagged with its send order.
    callbacks: HashMap<String, VecDeque<(u64, Callback)>>,
    sent: u64,
    device_list: Vec<Value>,
    node_configs: HashMap<String, Value>,
}

struct Inner {
    state: Mutex<State>,
    pending_notify: Notify,
    tx: mpsc::UnboundedSender<Message>,
    client_id: String,
    debug: bool,
    url: String,
}

/// A connected Amaran Desktop controller.
#[derive(Clone)]
pub struct Desktop {
    inner: Arc<Inner>,
    devices: Vec<Device>,
    reader: Arc<Mutex<Option<JoinHandle<()>>>>,
}

/// `/^[A-Z0-9]+-[A-Z0-9]+$/i`.
pub fn is_light_node_id(id: &str) -> bool {
    match id.split_once('-') {
        Some((a, b)) => {
            let ok = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric());
            ok(a) && ok(b)
        }
        None => false,
    }
}

/// `console.log(a, b)` / `console.error(a, b)` formatting of a non-string second argument.
pub fn console_arg(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => js::inspect(other),
    }
}

/// `a || b`.
fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) { a } else { b }
}

fn field<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    value.and_then(|v| v.as_object()).and_then(|m| m.get(key))
}

/// The `(\S+:\d+)` match the TypeScript uses to shorten connection errors.
pub fn address_port(message: &str) -> Option<String> {
    for token in message.split_whitespace() {
        let bytes = token.as_bytes();
        let mut best = None;
        for (i, b) in bytes.iter().enumerate() {
            if *b == b':' && i > 0 && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                best = Some(i);
            }
        }
        if let Some(colon) = best {
            let end = bytes[colon + 1..]
                .iter()
                .position(|b| !b.is_ascii_digit())
                .map_or(bytes.len(), |p| colon + 1 + p);
            return Some(token[..end].to_string());
        }
    }
    None
}

/// `new URL(url).href` for the URLs this backend accepts (adds the root path).
fn href(url: &str) -> String {
    match url.split_once("://") {
        Some((_, rest)) if !rest.contains('/') => format!("{url}/"),
        _ => url.to_string(),
    }
}

fn failure(message: &str) -> Reply {
    Reply {
        success: false,
        message: Some(json!(message)),
        data: None,
    }
}

impl Inner {
    fn log(&self, message: &str) {
        if self.debug {
            println!("{message}");
        }
    }

    /// `sendCommand`. Returns the registered `(key, seq)` callback handle if any.
    fn send_command(
        &self,
        node_id: Option<&str>,
        kind: &str,
        args: Option<Value>,
        callback: Option<Callback>,
    ) -> Option<(String, u64)> {
        let mut state = self.state.lock().unwrap();
        if !state.open {
            drop(state);
            self.log(&format!("Queued command (socket not open yet): {kind}"));
            // `LightController` queues it for a reconnect that never comes; fail it instead.
            if let Some(callback) = callback {
                callback(failure(DISCONNECTED));
            }
            return None;
        }
        let mut command = Map::new();
        command.insert("version".into(), json!(1));
        command.insert("client_id".into(), json!(self.client_id));
        command.insert("type".into(), json!(kind));
        command.insert("action".into(), json!(kind));
        if let Some(node_id) = node_id {
            command.insert("node_id".into(), json!(node_id));
        }
        if let Some(args) = args {
            command.insert("args".into(), args);
        }
        command.insert("request".into(), json!({ "type": kind }));
        let key = node_id.map_or_else(|| kind.to_string(), |n| format!("{kind}_{n}"));
        let seq = state.sent;
        state.sent += 1;
        let handle = if let Some(callback) = callback {
            state
                .callbacks
                .entry(key.clone())
                .or_default()
                .push_back((seq, callback));
            Some((key.clone(), seq))
        } else {
            None
        };
        drop(state);
        let text = Message::Text(Value::Object(command).to_string().into());
        if self.tx.send(text).is_err() {
            // The writer has stopped, so no reply can come.
            if let Some(callback) = self.remove_callback(&key, seq) {
                callback(failure(DISCONNECTED));
            }
            return None;
        }
        self.log(&format!("Sent command: {kind}"));
        handle
    }

    fn pop_callback(&self, key: &str) -> Option<Callback> {
        let mut state = self.state.lock().unwrap();
        let queue = state.callbacks.get_mut(key)?;
        let callback = queue.pop_front().map(|(_, callback)| callback);
        let cleared = if queue.is_empty() {
            state.callbacks.remove(key);
            state.callbacks.is_empty()
        } else {
            false
        };
        drop(state);
        if cleared {
            self.pending_notify.notify_waiters();
        }
        callback
    }

    fn remove_callback(&self, key: &str, seq: u64) -> Option<Callback> {
        let Ok(mut state) = self.state.lock() else {
            return None;
        };
        let queue = state.callbacks.get_mut(key)?;
        let index = queue.iter().position(|(s, _)| *s == seq)?;
        let callback = queue.remove(index).map(|(_, callback)| callback);
        let cleared = if queue.is_empty() {
            state.callbacks.remove(key);
            state.callbacks.is_empty()
        } else {
            false
        };
        drop(state);
        if cleared {
            self.pending_notify.notify_waiters();
        }
        callback
    }

    /// Fails every outstanding callback with `message`, in the order the commands were sent.
    fn fail_pending(&self, message: &str) {
        let callbacks = std::mem::take(&mut self.state.lock().unwrap().callbacks);
        self.pending_notify.notify_waiters();
        let mut callbacks: Vec<(u64, Callback)> = callbacks.into_values().flatten().collect();
        callbacks.sort_by_key(|(seq, _)| *seq);
        for (_, callback) in callbacks {
            callback(failure(message));
        }
    }

    fn has_callback(&self, key: &str) -> bool {
        self.state.lock().unwrap().callbacks.contains_key(key)
    }

    /// `handleMessage`.
    fn handle_message(&self, text: &str) {
        let parsed: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("Error parsing message: SyntaxError: {error}");
                return;
            }
        };
        if self.debug {
            println!("Received message from server: {}", js::inspect(&parsed));
        }
        let root = Some(&parsed);
        let action = or(field(root, "action"), field(field(root, "request"), "type")).cloned();
        let node_id = or(
            or(
                field(root, "node_id"),
                field(field(root, "request"), "node_id"),
            ),
            field(field(root, "data"), "node_id"),
        )
        .cloned();

        let mut key = None;
        if truthy(action.as_ref()) && truthy(node_id.as_ref()) {
            let candidate = format!(
                "{}_{}",
                to_js_string(action.as_ref()),
                to_js_string(node_id.as_ref())
            );
            if self.has_callback(&candidate) {
                key = Some(candidate);
            }
        }
        if key.is_none() && truthy(action.as_ref()) {
            let candidate = to_js_string(action.as_ref());
            if self.has_callback(&candidate) {
                key = Some(candidate);
            }
        }

        let message = field(root, "message").cloned();
        let code_ok = field(root, "code")
            .and_then(Value::as_f64)
            .is_some_and(|c| c == 0.0);
        if !code_ok {
            eprintln!("Error from server: {}", console_arg(message.as_ref()));
            if key.is_none() && truthy(action.as_ref()) && !truthy(node_id.as_ref()) {
                let prefix = format!("{}_", to_js_string(action.as_ref()));
                let state = self.state.lock().unwrap();
                key = state
                    .callbacks
                    .iter()
                    .filter(|(k, q)| k.starts_with(&prefix) && !q.is_empty())
                    .min_by_key(|(_, q)| q.front().map_or(u64::MAX, |(seq, _)| *seq))
                    .map(|(k, _)| k.clone());
            }
            if let Some(callback) = key.and_then(|k| self.pop_callback(&k)) {
                callback(Reply {
                    success: false,
                    message,
                    data: None,
                });
            }
            return;
        }
        let data = field(root, "data").cloned();
        if let Some(callback) = key.and_then(|k| self.pop_callback(&k)) {
            callback(Reply {
                success: true,
                message,
                data: data.clone(),
            });
        }
        if truthy(action.as_ref()) {
            self.process_response_type(&to_js_string(action.as_ref()), data, node_id);
        }
    }

    /// `processResponseType`.
    fn process_response_type(&self, kind: &str, data: Data, node_id: Option<Value>) {
        match kind {
            "get_device_list" | "get_fixture_list" => self.handle_device_list(data),
            "get_scene_list" => self.handle_scene_list(data),
            "get_node_config" => self.handle_node_config(node_id, data),
            _ => self.log(&format!("Response type processed: {kind}")),
        }
    }

    /// `data.data`, reporting the TypeError the TypeScript handler hit for a missing payload.
    fn list_of(data: Option<&Value>) -> Option<Option<Value>> {
        match data {
            None => {
                eprintln!(
                    "Error parsing message: TypeError: Cannot read properties of undefined (reading 'data')"
                );
                None
            }
            Some(Value::Null) => {
                eprintln!(
                    "Error parsing message: TypeError: Cannot read properties of null (reading 'data')"
                );
                None
            }
            Some(value) => Some(field(Some(value), "data").cloned()),
        }
    }

    fn handle_device_list(&self, data: Data) {
        let Some(list) = Self::list_of(data.as_ref()) else {
            return;
        };
        let devices = match &list {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        self.state.lock().unwrap().device_list = devices;
        self.log(&format!(
            "Device List: {}",
            js::stringify_pretty(list.as_ref())
        ));
    }

    fn handle_scene_list(&self, data: Data) {
        let Some(list) = Self::list_of(data.as_ref()) else {
            return;
        };
        self.log(&format!(
            "Scene List: {}",
            js::stringify_pretty(list.as_ref())
        ));
    }

    fn handle_node_config(&self, node_id: Option<Value>, data: Data) {
        let id = or(node_id.as_ref(), field(data.as_ref(), "node_id")).cloned();
        if !truthy(id.as_ref()) {
            return;
        }
        let mut config = data;
        if let Some(Value::Object(map)) = &config
            && map.contains_key("data")
            && (map.contains_key("node_id") || map.contains_key("id"))
        {
            config = map.get("data").cloned();
        }
        if let Some(Value::Object(map)) = config.as_mut() {
            for (product, plain) in [
                ("product_cct_min", "cct_min"),
                ("product_cct_max", "cct_max"),
            ] {
                if let Some(value) = map.get(product).cloned()
                    && !map.contains_key(plain)
                {
                    map.insert(plain.into(), value);
                }
            }
        }
        let (gathered, total) = {
            let mut state = self.state.lock().unwrap();
            state.node_configs.insert(
                to_js_string(id.as_ref()),
                config.clone().unwrap_or(Value::Null),
            );
            (state.node_configs.len(), state.device_list.len())
        };
        self.log(&format!(
            "Node Config: {}",
            js::stringify_pretty(config.as_ref())
        ));
        if gathered == total {
            self.log("All node configurations have been gathered");
        }
    }

    fn pending(&self) -> usize {
        self.state.lock().unwrap().callbacks.len()
    }

    /// `waitForPendingCommands`, except that callbacks still pending at the timeout fail with
    /// [`TIMED_OUT`] (`LightController` dropped them and reported success).
    async fn wait_for_pending(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.pending_notify.notified();
            if self.pending() == 0 {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
        self.fail_pending(TIMED_OUT);
    }

    /// The `error` handlers of `LightController` and `connectWithUrl`, which both report.
    fn report_error(&self, message: &str, candidate_url: Option<&str>) {
        let lines = [Some(href(&self.url)), candidate_url.map(str::to_string)];
        for fallback in lines.into_iter().flatten() {
            if self.debug {
                eprintln!("WebSocket error: Error: {message}");
            } else {
                let address = address_port(message).unwrap_or(fallback);
                eprintln!(
                    "{}",
                    red(&format!("WebSocket connection failed to {address}"))
                );
            }
        }
    }
}

/// Opens a TCP connection the way Node's `net.connect` reports failures.
async fn tcp_connect(host: &str, port: u16) -> Result<TcpStream, String> {
    let lookup_host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<std::net::SocketAddr> = match tokio::net::lookup_host((lookup_host, port)).await
    {
        Ok(addrs) => addrs.collect(),
        Err(_) => return Err(format!("getaddrinfo ENOTFOUND {lookup_host}")),
    };
    if addrs.is_empty() {
        return Err(format!("getaddrinfo ENOTFOUND {lookup_host}"));
    }
    let mut last = String::new();
    for addr in &addrs {
        match TcpStream::connect(addr).await {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(error) => {
                let code = match error.kind() {
                    std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED".to_string(),
                    std::io::ErrorKind::TimedOut => "ETIMEDOUT".to_string(),
                    _ => error.to_string(),
                };
                last = format!("connect {code} {}:{}", addr.ip(), addr.port());
            }
        }
    }
    // Node tries every address family and reports an AggregateError with an empty message.
    Err(if addrs.len() > 1 { String::new() } else { last })
}

/// `ws` accepts http(s) URLs as aliases of ws(s).
fn websocket_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if let Some(rest) = url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else {
        url.to_string()
    }
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// Opens the WebSocket (TCP connect, TLS for `wss:`, then the handshake), returning Node-style
/// error messages. `wss:` verifies the server against the system's root certificates.
pub async fn open_socket(url: &str) -> Result<Socket, String> {
    let request = websocket_url(url)
        .into_client_request()
        .map_err(|e| format!("Invalid URL: {url} ({e})"))?;
    let uri = request.uri().clone();
    let port = match uri.scheme_str() {
        Some("ws") => 80,
        Some("wss") => {
            // The same ring provider as the HTTP clients (`ble_http.rs`).
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            443
        }
        _ => {
            return Err(format!(
                "The URL's protocol must be one of \"ws:\", \"wss:\", \"http:\", or \"https:\" ({url})"
            ));
        }
    };
    let host = uri.host().unwrap_or("localhost").to_string();
    let port = uri.port_u16().unwrap_or(port);
    let stream = tcp_connect(&host, port).await?;
    match tokio_tungstenite::client_async_tls_with_config(request, stream, None, None).await {
        Ok((socket, _)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => Err(format!(
            "Unexpected server response: {}",
            response.status().as_u16()
        )),
        Err(error) => Err(error.to_string()),
    }
}

/// What a command sends to every light in `applyToAllLights`.
#[derive(Debug, Clone)]
pub enum AllLights {
    On,
    Off,
    Toggle,
    Intensity(f64),
    IncrementIntensity(f64),
    Cct {
        cct: f64,
        intensity: Option<f64>,
    },
    IncrementCct {
        delta: f64,
        intensity: Option<f64>,
    },
    Hsi {
        hue: f64,
        sat: f64,
        intensity: f64,
    },
    Color {
        color: String,
        intensity: Option<f64>,
    },
    SystemEffect {
        name: String,
        intensity: Option<f64>,
    },
}

fn with_intensity(mut args: Map<String, Value>, intensity: Option<f64>) -> Value {
    if let Some(intensity) = intensity {
        args.insert("intensity".into(), js::num(intensity));
    }
    Value::Object(args)
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn at_percent(intensity: Option<f64>) -> String {
    intensity.map_or_else(String::new, |i| format!(" at {}%", js::fmt_num(i / 10.0)))
}

fn signed(value: f64) -> String {
    format!(
        "{}{}",
        if value > 0.0 { "+" } else { "" },
        js::fmt_num(value)
    )
}

impl AllLights {
    /// The command name, display suffix and `(type, args)` of each per-light command.
    fn describe(&self) -> (&'static str, String, &'static str, Option<Value>) {
        match self {
            Self::On => (
                "Turning on",
                String::new(),
                "set_sleep",
                Some(json!({ "sleep": false })),
            ),
            Self::Off => (
                "Turning off",
                String::new(),
                "set_sleep",
                Some(json!({ "sleep": true })),
            ),
            Self::Toggle => ("Toggling", String::new(), "toggle_sleep", None),
            Self::Intensity(i) => (
                "Setting intensity",
                format!(" to {}%", js::fmt_num(i / 10.0)),
                "set_intensity",
                Some(json!({ "intensity": js::num(*i) })),
            ),
            Self::IncrementIntensity(delta) => (
                "Incrementing intensity",
                format!(" by {}%", signed(delta / 10.0)),
                "increase_intensity",
                Some(json!({ "delta": js::num(*delta) })),
            ),
            Self::Cct { cct, intensity } => (
                "Setting CCT",
                format!(" to {}K{}", js::fmt_num(*cct), at_percent(*intensity)),
                "set_cct",
                Some(with_intensity(
                    object(json!({ "cct": js::num(*cct) })),
                    *intensity,
                )),
            ),
            Self::IncrementCct { delta, intensity } => (
                "Incrementing CCT",
                format!(" by {}K{}", signed(*delta), at_percent(*intensity)),
                "increase_cct",
                Some(with_intensity(
                    object(json!({ "delta": js::num(*delta) })),
                    *intensity,
                )),
            ),
            Self::Hsi {
                hue,
                sat,
                intensity,
            } => (
                "Setting HSI",
                format!(
                    " to H:{} S:{} I:{}%",
                    js::fmt_num(*hue),
                    js::fmt_num(*sat),
                    js::fmt_num(intensity / 10.0)
                ),
                "set_hsi",
                Some(json!({
                    "hue": js::num(*hue),
                    "sat": js::num(*sat),
                    "intensity": js::num(*intensity),
                })),
            ),
            Self::Color { color, intensity } => (
                "Setting color",
                format!(" to {color}{}", at_percent(*intensity)),
                "set_color",
                Some(with_intensity(
                    object(json!({ "color": color })),
                    *intensity,
                )),
            ),
            Self::SystemEffect { name, intensity } => (
                "Setting effect",
                format!(" to {name}{}", at_percent(*intensity)),
                "set_system_effect",
                Some(with_intensity(
                    object(json!({ "effect_type": name })),
                    *intensity,
                )),
            ),
        }
    }
}

/// Connection settings resolved by `create_controller`.
pub struct ConnectOptions {
    pub url: String,
    pub client_id: String,
    pub debug: bool,
}

impl Desktop {
    /// `connectWithUrl`: opens the socket and resolves once the device list arrives.
    pub async fn connect(options: &ConnectOptions) -> Result<Self, String> {
        match tokio::time::timeout(CONNECT_TIMEOUT, Self::connect_inner(options)).await {
            Ok(result) => result,
            Err(_) => Err("Connection timeout".into()),
        }
    }

    async fn connect_inner(options: &ConnectOptions) -> Result<Self, String> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let inner = Arc::new(Inner {
            state: Mutex::new(State::default()),
            pending_notify: Notify::new(),
            tx,
            client_id: options.client_id.clone(),
            debug: options.debug,
            url: options.url.clone(),
        });
        inner.log("Queued command (socket not open yet): get_device_list");
        let socket = match open_socket(&options.url).await {
            Ok(socket) => socket,
            Err(message) => {
                inner.report_error(&message, Some(&options.url));
                inner.log("Disconnected from WebSocket server");
                return Err(format!("WebSocket connection failed: {message}"));
            }
        };
        let (mut sink, mut stream) = socket.split();
        let writer = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                let close = matches!(message, Message::Close(_));
                if sink.send(message).await.is_err() || close {
                    break;
                }
            }
        });
        inner.state.lock().unwrap().open = true;
        inner.log("Connected to WebSocket server");

        // Fetch the device list once on connect (no duplicate `get_device_list` or unsolicited
        // scene/node-config fan-out).
        let (reply_tx, reply_rx) = oneshot::channel();
        inner.send_command(
            None,
            "get_device_list",
            Some(json!({})),
            Some(Box::new(move |reply| {
                let _ = reply_tx.send(reply);
            })),
        );

        let reader_inner = inner.clone();
        let reader = tokio::spawn(async move {
            while let Some(message) = stream.next().await {
                match message {
                    Ok(Message::Text(text)) => reader_inner.handle_message(text.as_str()),
                    Ok(Message::Binary(bytes)) => {
                        reader_inner.handle_message(&String::from_utf8_lossy(&bytes));
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(error) => {
                        let open = reader_inner.state.lock().unwrap().open;
                        if open {
                            reader_inner.report_error(&error.to_string(), None);
                        }
                        break;
                    }
                }
            }
            reader_inner.state.lock().unwrap().open = false;
            reader_inner.fail_pending(DISCONNECTED);
            reader_inner.log("Disconnected from WebSocket server");
        });

        struct ConnectGuard {
            inner: Arc<Inner>,
            writer: Option<JoinHandle<()>>,
            reader: Option<JoinHandle<()>>,
        }
        impl Drop for ConnectGuard {
            fn drop(&mut self) {
                if let Some(reader) = self.reader.take() {
                    self.inner.state.lock().unwrap().open = false;
                    reader.abort();
                }
                if let Some(writer) = self.writer.take() {
                    writer.abort();
                }
            }
        }
        let mut guard = ConnectGuard {
            inner: inner.clone(),
            writer: Some(writer),
            reader: Some(reader),
        };

        let reply = reply_rx.await.map_err(|_| {
            "WebSocket connection closed before the device list arrived".to_string()
        })?;
        if !reply.success {
            let message = reply.message.filter(|m| truthy(Some(m)));
            return Err(message.map_or_else(
                || "Failed to fetch device list".into(),
                |m| to_js_string(Some(&m)),
            ));
        }
        let devices: Vec<Device> = field(reply.data.as_ref(), "data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|d| d.as_object().cloned())
                    .collect()
            })
            .unwrap_or_default();
        {
            let mut st = inner.state.lock().unwrap();
            if st.device_list.is_empty() && !devices.is_empty() {
                st.device_list = devices.iter().cloned().map(Value::Object).collect();
            }
        }
        let reader = guard.reader.take();
        guard.writer.take();
        if options.debug {
            println!("{}", green("✓ Connected (device list received)"));
        }
        Ok(Self {
            inner,
            devices,
            reader: Arc::new(Mutex::new(reader)),
        })
    }

    pub fn devices(&self) -> &[Device] {
        &self.devices
    }

    /// `disconnect`.
    pub async fn disconnect(&self) {
        if !self.inner.state.lock().unwrap().open {
            eprintln!("WebSocket is not open or already closed");
            return;
        }
        self.inner.wait_for_pending(pending_timeout()).await;
        self.inner.state.lock().unwrap().open = false;
        let _ = self.inner.tx.send(Message::Close(None));
        self.inner.log("WebSocket connection closed");
        let reader = self.reader.lock().unwrap().take();
        if let Some(reader) = reader
            && tokio::time::timeout(CLOSE_TIMEOUT, reader).await.is_err()
        {
            self.inner.log("Disconnected from WebSocket server");
        }
    }

    /// Sends one command and waits for its callback.
    async fn call(&self, node_id: Option<&str>, kind: &str, args: Option<Value>) -> CmdResult {
        self.reply(node_id, kind, args).await.into_result()
    }

    async fn reply(&self, node_id: Option<&str>, kind: &str, args: Option<Value>) -> Reply {
        struct CallbackGuard {
            inner: Arc<Inner>,
            entry: Option<(String, u64)>,
        }
        impl Drop for CallbackGuard {
            fn drop(&mut self) {
                if let Some((key, seq)) = self.entry.take() {
                    self.inner.remove_callback(&key, seq);
                }
            }
        }
        let (tx, rx) = oneshot::channel();
        let entry = self.inner.send_command(
            node_id,
            kind,
            args,
            Some(Box::new(move |reply| {
                let _ = tx.send(reply);
            })),
        );
        let mut guard = CallbackGuard {
            inner: self.inner.clone(),
            entry,
        };
        let reply = rx.await.unwrap_or_else(|_| failure(DISCONNECTED));
        guard.entry = None;
        reply
    }

    /// `applyToAllLights`, followed by the wait `disconnect()` does for outstanding callbacks.
    /// `callback` runs once per light, with a failure for a light that never answered. Returns
    /// the number of lights the command went to.
    pub async fn apply_to_all_lights(&self, op: &AllLights, callback: AllCallback) -> usize {
        let devices: Vec<Value> = self.inner.state.lock().unwrap().device_list.clone();
        if devices.is_empty() {
            self.inner.log("No devices found");
            return 0;
        }
        let lights: Vec<&Value> = devices
            .iter()
            .filter(|d| {
                field(Some(d), "node_id")
                    .and_then(Value::as_str)
                    .is_some_and(is_light_node_id)
            })
            .collect();
        if lights.is_empty() {
            self.inner.log("No light devices found");
            return 0;
        }
        let (name, suffix, kind, args) = op.describe();
        self.inner
            .log(&format!("{name} for {} light(s)", lights.len()));
        for (index, device) in lights.iter().enumerate() {
            let node_id = to_js_string(field(Some(device), "node_id"));
            let display = ["device_name", "name", "node_id"]
                .iter()
                .map(|k| field(Some(device), k))
                .find(|v| truthy(*v))
                .flatten()
                .map_or_else(|| "Unknown".to_string(), |v| to_js_string(Some(v)));
            println!("  {name} {display} ({node_id}){suffix}");
            let callback = callback.clone();
            self.inner.send_command(
                Some(&node_id),
                kind,
                args.clone(),
                Some(Box::new(move |reply| callback(reply.into_result()))),
            );
            let throttle = command_throttle();
            if index + 1 < lights.len() && !throttle.is_zero() {
                tokio::time::sleep(throttle).await;
            }
        }
        self.inner.wait_for_pending(pending_timeout()).await;
        lights.len()
    }

    /// `setSystemEffectForAllLights` awaited as one result: sends to every light, then reports
    /// the first failure (or the first reply).
    pub async fn set_system_effect_for_all_lights(
        &self,
        name: &str,
        intensity: Option<f64>,
    ) -> CmdResult {
        let results: Arc<Mutex<Vec<CmdResult>>> = Arc::default();
        let sink = results.clone();
        let sent = self
            .apply_to_all_lights(
                &AllLights::SystemEffect {
                    name: name.to_string(),
                    intensity,
                },
                Arc::new(move |result| sink.lock().unwrap().push(result)),
            )
            .await;
        let results = std::mem::take(&mut *results.lock().unwrap());
        if let Some(error) = results.iter().find_map(|r| r.as_ref().err()) {
            return Err(error.clone());
        }
        if results.len() < sent {
            return Err(TIMED_OUT.into());
        }
        results.into_iter().next().unwrap_or(Ok(None))
    }

    pub async fn get_node_config(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "get_node_config", Some(json!({})))
            .await
    }
    pub async fn get_light_sleep_status(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "get_sleep", Some(json!({}))).await
    }
    pub async fn get_intensity(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "get_intensity", Some(json!({})))
            .await
    }
    pub async fn get_cct(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "get_cct", Some(json!({}))).await
    }
    pub async fn turn_light_on(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "set_sleep", Some(json!({ "sleep": false })))
            .await
    }
    pub async fn turn_light_off(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "set_sleep", Some(json!({ "sleep": true })))
            .await
    }
    pub async fn toggle_light(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "toggle_sleep", None).await
    }
    pub async fn set_intensity(&self, node_id: &str, intensity: f64) -> CmdResult {
        self.call(
            Some(node_id),
            "set_intensity",
            Some(json!({ "intensity": js::num(intensity) })),
        )
        .await
    }
    pub async fn increment_intensity(&self, node_id: &str, delta: f64) -> CmdResult {
        self.call(
            Some(node_id),
            "increase_intensity",
            Some(json!({ "delta": js::num(delta) })),
        )
        .await
    }
    pub async fn set_cct(&self, node_id: &str, cct: f64, intensity: Option<f64>) -> CmdResult {
        self.set_cct_reply(node_id, cct, intensity)
            .await
            .into_result()
    }
    /// `setCCT` with the callback message, for `auto-cct`.
    pub async fn set_cct_with_message(
        &self,
        node_id: &str,
        cct: f64,
        intensity: f64,
    ) -> Result<(String, Data), String> {
        let reply = self.set_cct_reply(node_id, cct, Some(intensity)).await;
        let message = to_js_string(reply.message.as_ref());
        reply.into_result().map(|data| (message, data))
    }
    async fn set_cct_reply(&self, node_id: &str, cct: f64, intensity: Option<f64>) -> Reply {
        let args = with_intensity(object(json!({ "cct": js::num(cct) })), intensity);
        self.reply(Some(node_id), "set_cct", Some(args)).await
    }
    pub async fn increment_cct(
        &self,
        node_id: &str,
        delta: f64,
        intensity: Option<f64>,
    ) -> CmdResult {
        let args = with_intensity(object(json!({ "delta": js::num(delta) })), intensity);
        self.call(Some(node_id), "increase_cct", Some(args)).await
    }
    pub async fn set_hsi(&self, node_id: &str, hue: f64, sat: f64, intensity: f64) -> CmdResult {
        let args = json!({
            "hue": js::num(hue),
            "sat": js::num(sat),
            "intensity": js::num(intensity),
        });
        self.call(Some(node_id), "set_hsi", Some(args)).await
    }
    pub async fn set_color(&self, node_id: &str, color: &str, intensity: Option<f64>) -> CmdResult {
        let args = with_intensity(object(json!({ "color": color })), intensity);
        self.call(Some(node_id), "set_color", Some(args)).await
    }
    pub async fn get_scene_list(&self) -> CmdResult {
        self.call(None, "get_scene_list", Some(json!({}))).await
    }
    pub async fn save_scene(&self, name: &str) -> CmdResult {
        self.call(None, "save_scene", Some(json!({ "name": name })))
            .await
    }
    pub async fn delete_scene(&self, id: &str) -> CmdResult {
        self.call(None, "delete_scene", Some(json!({ "id": id })))
            .await
    }
    pub async fn recall_scene(&self, id: &str) -> CmdResult {
        self.call(None, "recall_scene", Some(json!({ "id": id })))
            .await
    }
    pub async fn update_scene(&self, id: &str, name: Option<&str>) -> CmdResult {
        let mut args = object(json!({ "id": id }));
        if let Some(name) = name {
            args.insert("name".into(), json!(name));
        }
        self.call(None, "update_scene", Some(Value::Object(args)))
            .await
    }
    pub async fn get_preset_list(&self) -> CmdResult {
        self.call(None, "get_preset_list", Some(json!({}))).await
    }
    pub async fn recall_preset(&self, node_id: &str, preset_id: &str) -> CmdResult {
        self.call(
            Some(node_id),
            "recall_preset",
            Some(json!({ "id": preset_id })),
        )
        .await
    }
    pub async fn get_quickshot_list(&self) -> CmdResult {
        self.call(None, "get_quickshot_list", Some(json!({}))).await
    }
    pub async fn set_quickshot(&self, id: &str) -> CmdResult {
        self.call(None, "set_quickshot", Some(json!({ "quickshot_id": id })))
            .await
    }
    pub async fn get_group_list(&self) -> CmdResult {
        self.call(None, "get_group_list", Some(json!({}))).await
    }
    pub async fn create_group(&self, name: &str) -> CmdResult {
        self.call(None, "create_group", Some(json!({ "name": name })))
            .await
    }
    pub async fn delete_group(&self, id: &str) -> CmdResult {
        self.call(None, "delete_group", Some(json!({ "id": id })))
            .await
    }
    pub async fn add_to_group(&self, group_id: &str, node_id: &str) -> CmdResult {
        self.call(
            None,
            "add_to_group",
            Some(json!({ "group_id": group_id, "node_id": node_id })),
        )
        .await
    }
    pub async fn remove_from_group(&self, group_id: &str, node_id: &str) -> CmdResult {
        self.call(
            None,
            "remove_from_group",
            Some(json!({ "group_id": group_id, "node_id": node_id })),
        )
        .await
    }
    pub async fn get_system_effect_list(&self) -> CmdResult {
        self.call(None, "get_system_effect_list", Some(json!({})))
            .await
    }
    pub async fn set_system_effect(
        &self,
        node_id: &str,
        name: &str,
        intensity: Option<f64>,
    ) -> CmdResult {
        let args = with_intensity(object(json!({ "effect_type": name })), intensity);
        self.call(Some(node_id), "set_system_effect", Some(args))
            .await
    }
    pub async fn set_effect(
        &self,
        node_id: &str,
        name: &str,
        args: &Map<String, Value>,
    ) -> CmdResult {
        let mut combined = object(json!({ "name": name }));
        for (key, value) in args {
            combined.insert(key.clone(), value.clone());
        }
        self.call(Some(node_id), "set_effect", Some(Value::Object(combined)))
            .await
    }
    pub async fn set_effect_speed(&self, node_id: &str, speed: f64) -> CmdResult {
        self.call(
            Some(node_id),
            "set_effect_speed",
            Some(json!({ "speed": js::num(speed) })),
        )
        .await
    }
    pub async fn set_effect_intensity(&self, node_id: &str, intensity: f64) -> CmdResult {
        self.call(
            Some(node_id),
            "set_effect_intensity",
            Some(json!({ "intensity": js::num(intensity) })),
        )
        .await
    }
    pub async fn get_fan_mode(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "get_fan_mode", Some(json!({})))
            .await
    }
    pub async fn get_fan_speed(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "get_fan_speed", Some(json!({})))
            .await
    }
    pub async fn set_fan_mode(&self, node_id: &str, mode: u8) -> CmdResult {
        self.call(Some(node_id), "set_fan_mode", Some(json!({ "mode": mode })))
            .await
    }
    pub async fn update_firmware(&self, node_id: &str) -> CmdResult {
        self.call(Some(node_id), "update_firmware", Some(json!({})))
            .await
    }
}

/// Connections opened by this process, disconnected when the command finishes (the `finally`
/// blocks of the TypeScript handlers).
static OPEN: Mutex<Vec<Desktop>> = Mutex::new(Vec::new());

fn register(controller: &Desktop) {
    OPEN.lock().unwrap().push(controller.clone());
}

/// Disconnects every Desktop connection this command opened.
pub async fn disconnect_all() {
    let open = std::mem::take(&mut *OPEN.lock().unwrap());
    for controller in open {
        controller.disconnect().await;
    }
}

/// The Desktop branch of `createController` in `cli.ts`: discovery when no URL is known, then a
/// connection attempt; on failure autostart, rediscovery and one retry.
pub async fn create_controller(
    url: Option<String>,
    client_id: String,
    debug: bool,
    save_ws_url: impl Fn(&str) -> anyhow::Result<()>,
) -> anyhow::Result<Desktop> {
    let mut url = url;
    if url.is_none() {
        match discovery::discover_local_websocket(debug).await {
            Some(found) => {
                if debug {
                    println!(
                        "{}",
                        green(&format!(
                            "✓ Discovered WebSocket at {} (process: {})",
                            found.url, found.process
                        ))
                    );
                }
                save_ws_url(&found.url)?;
                url = Some(found.url);
            }
            None => {
                if debug {
                    println!(
                        "{}",
                        yellow(&format!(
                            "⚠︎ Discovery failed, falling back to {DEFAULT_WS_URL}"
                        ))
                    );
                }
                url = Some(DEFAULT_WS_URL.to_string());
            }
        }
    }
    let url = url.unwrap_or_default();
    let options = |url: &str| ConnectOptions {
        url: url.to_string(),
        client_id: client_id.clone(),
        debug,
    };
    let error = match Desktop::connect(&options(&url)).await {
        Ok(controller) => {
            register(&controller);
            return Ok(controller);
        }
        Err(error) => error,
    };

    let config = crate::config::load_config()?;
    let auto_start = config.as_ref().and_then(|c| c.auto_start_app) != Some(false);
    if auto_start {
        println!("{}", blue("🚀 Amaran desktop app not running, starting..."));
    }
    if debug {
        println!(
            "{}",
            yellow(&format!(
                "Initial connection to {url} failed; attempting autostart and discovery..."
            ))
        );
    }
    let started = autostart::handle_autostart(debug).await;
    let found = if started {
        if debug {
            println!("{}", blue("Waiting for app to initialize..."));
        }
        autostart::wait_for_desktop_websocket(
            || discovery::discover_local_websocket(debug),
            Duration::from_secs(5),
        )
        .await
    } else {
        discovery::discover_local_websocket(debug).await
    };
    if let Some(found) = found {
        if debug {
            println!(
                "{}",
                green(&format!("✓ Discovered fallback WebSocket at {}", found.url))
            );
        }
        save_ws_url(&found.url)?;
        let controller = Desktop::connect(&options(&found.url))
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        register(&controller);
        return Ok(controller);
    }
    if !auto_start {
        println!(
            "{}",
            yellow("Amaran desktop app is not running and autostart is disabled.")
        );
        println!(
            "{}",
            yellow("Enable autostart with: amaran config --auto-start-app true")
        );
    } else if !started {
        println!(
            "{}",
            yellow(
                "Could not start Amaran desktop app. Please ensure it is installed and try again."
            )
        );
    } else {
        println!(
            "{}",
            yellow("Amaran desktop app started but connection still failed. Please try again.")
        );
    }
    Err(anyhow::anyhow!(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_port_matches_the_typescript_regex() {
        assert_eq!(
            address_port("connect ECONNREFUSED 127.0.0.1:60124").as_deref(),
            Some("127.0.0.1:60124")
        );
        assert_eq!(
            address_port("connect ECONNREFUSED ::1:60124").as_deref(),
            Some("::1:60124")
        );
        assert_eq!(address_port("Unexpected server response: 404"), None);
        assert_eq!(address_port(""), None);
    }

    #[test]
    fn href_adds_the_root_path() {
        assert_eq!(href("ws://localhost:60124"), "ws://localhost:60124/");
        assert_eq!(href("ws://localhost:60124/x"), "ws://localhost:60124/x");
    }

    #[test]
    fn light_node_ids() {
        assert!(is_light_node_id("400J5-F2C008"));
        assert!(!is_light_node_id("ALL"));
        assert!(!is_light_node_id("a-b-c"));
    }

    #[tokio::test]
    async fn dropped_reply_cleans_up_callback_so_disconnect_is_instant_and_handles_missing_node_id_error()
     {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                let kind = parsed["type"].as_str().unwrap_or("");
                let node_id = parsed.get("node_id").and_then(Value::as_str);
                if kind == "get_device_list" {
                    let reply = json!({
                        "code": 0,
                        "action": "get_device_list",
                        "message": "OK",
                        "data": { "data": [
                            { "node_id": "400J5-ERR001", "device_name": "Error Light" },
                            { "node_id": "400J5-DEAD01", "device_name": "Dead Light" }
                        ]}
                    });
                    let _ = ws.send(Message::Text(reply.to_string().into())).await;
                } else if kind == "get_sleep" && node_id == Some("400J5-ERR001") {
                    // Error reply missing node_id.
                    let reply = json!({
                        "code": -1,
                        "action": "get_sleep",
                        "message": "Device offline"
                    });
                    let _ = ws.send(Message::Text(reply.to_string().into())).await;
                }
                // Deliberately ignore get_sleep for 400J5-DEAD01.
            }
        });

        let desktop = Desktop::connect(&ConnectOptions {
            url: format!("ws://127.0.0.1:{}", addr.port()),
            client_id: "test".into(),
            debug: false,
        })
        .await
        .unwrap();

        // Error reply missing node_id resolves cleanly with Err("Device offline").
        let err = desktop
            .get_light_sleep_status("400J5-ERR001")
            .await
            .unwrap_err();
        assert_eq!(err, "Device offline");

        // Timed-out get_sleep drops the reply future; CallbackGuard removes it immediately.
        let timed_out = tokio::time::timeout(
            Duration::from_millis(50),
            desktop.get_light_sleep_status("400J5-DEAD01"),
        )
        .await;
        assert!(timed_out.is_err());
        assert_eq!(desktop.inner.pending(), 0);

        let start = std::time::Instant::now();
        desktop.disconnect().await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "disconnect should not wait 5000ms for dropped callback (took {elapsed:?})"
        );
        server.abort();
    }
}
