//! Port of `src/deviceControl/bleHttpControl.ts`: the client for the BLE daemon's loopback
//! HTTP API. Every TypeScript callback `(success, message, data)` becomes a
//! [`CmdResult`]: `Ok(data)` or `Err(message)`, where `None` data means `undefined`.

use std::collections::HashMap;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::js::{self, encode_uri_component as enc};

pub type Device = Map<String, Value>;
pub type Data = Option<Value>;
pub type CmdResult = Result<Data, String>;

#[derive(Debug, Clone)]
pub struct AutomaticBatchTarget {
    pub key: String,
    pub cct: f64,
    pub intensity: f64,
}

#[derive(Debug, Clone)]
pub struct AutomaticBatchEntry {
    pub ok: bool,
    pub message: String,
    pub data: Data,
}

/// Result of attempting to open the daemon's `/events` SSE stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseConnectError {
    /// Endpoint returned 404/405 (older daemon without SSE support).
    Unsupported(u16),
    /// Transient transport, timeout, or HTTP error.
    Transient(String),
}

/// Outcome of a `POST /batch` call used by the MQTT bridge for fine-grained fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchPostError {
    /// Some lights may already have changed on the mesh (`Partial batch failure` or delivery interrupted).
    PartialOrInterrupted(String),
    /// Rejected before mesh delivery (e.g. a single fixture disconnected or invalid for action).
    PreDelivery(String),
    /// Daemon unavailable, timed out, or queue full.
    Unavailable(String),
}

impl std::fmt::Display for BatchPostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PartialOrInterrupted(m) | Self::PreDelivery(m) | Self::Unavailable(m) => {
                f.write_str(m)
            }
        }
    }
}

/// Outcome of `GET /programs/:id?wait=<ms>` preserving HTTP status for legacy-daemon fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitProgramError {
    Http { status: u16, message: String },
    Other(String),
}

impl std::fmt::Display for WaitProgramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { message, .. } | Self::Other(message) => f.write_str(message),
        }
    }
}

pub const DEFAULT_BLE_URL: &str = "http://localhost:2708";
const REQUEST_TIMEOUT_MS: u64 = 60_000;
pub const UNSUPPORTED_MESSAGE: &str = "Command is not supported by the BLE backend";

/// Fan profiles in `FAN_MODES` order.
pub const FAN_MODES: [(&str, u8); 8] = [
    ("manual", 0),
    ("smart", 1),
    ("max", 2),
    ("off", 3),
    ("high", 4),
    ("medium", 5),
    ("low", 6),
    ("silent", 7),
];

/// Saved-state collections in the daemon library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Collection {
    Scenes,
    Presets,
    Quickshots,
}

impl Collection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scenes => "scenes",
            Self::Presets => "presets",
            Self::Quickshots => "quickshots",
        }
    }
}

pub fn trim_trailing_slashes(value: &str) -> &str {
    value.trim_end_matches('/')
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|m| m.get(key))
}

fn ok_true(value: &Value) -> bool {
    field(value, "ok") == Some(&Value::Bool(true))
}

fn error_or(value: &Value, fallback: &str) -> String {
    let error = field(value, "error");
    if js::truthy(error) {
        js::to_js_string(error)
    } else {
        fallback.to_string()
    }
}

fn is_plain_http_loopback(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    parsed.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
    })
}

pub struct BleHttp {
    base_url: String,
    api_key: Option<String>,
    client: reqwest::Client,
    devices: Vec<Device>,
    features: Map<String, Value>,
    initial_health: Option<Value>,
}

impl BleHttp {
    pub fn new(base_url: &str, api_key: Option<String>) -> Self {
        let base_url = trim_trailing_slashes(base_url).to_string();
        // The daemon is plain HTTP on loopback; TLS only matters for https or non-loopback
        // http:// reverse proxies that may redirect to https://.
        // ring keeps the binary small and builds without a C toolchain (aws-lc-rs needs one).
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        // Node's fetch ignores proxy environment variables; so does this client.
        // Skip system TLS root loading only for plain-HTTP loopback URLs.
        let mut builder = reqwest::Client::builder().no_proxy();
        if is_plain_http_loopback(&base_url) {
            builder = builder.tls_certs_only([]);
        }
        let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url,
            api_key,
            client,
            devices: Vec::new(),
            features: Map::new(),
            initial_health: None,
        }
    }

    pub async fn connect(base_url: Option<&str>, api_key: Option<String>) -> Result<Self, String> {
        let mut controller = Self::new(base_url.unwrap_or(DEFAULT_BLE_URL), api_key);
        controller.refresh_devices().await?;
        Ok(controller)
    }

    pub fn devices(&self) -> &[Device] {
        &self.devices
    }

    pub fn initial_health(&self) -> Option<&Value> {
        self.initial_health.as_ref()
    }

    fn has(&self, feature: &str) -> bool {
        self.features.get(feature) == Some(&Value::Bool(true))
    }

    pub fn has_feature(&self, feature: &str) -> bool {
        self.has(feature)
    }

    // -----------------------------------------------------------------------------------------
    // Transport
    // -----------------------------------------------------------------------------------------

    async fn request(
        &self,
        path: &str,
        method: Method,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        self.request_with_timeout(path, method, body, REQUEST_TIMEOUT_MS)
            .await
    }

    async fn request_with_status(
        &self,
        path: &str,
        method: Method,
        body: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<(u16, Value), (Option<u16>, String)> {
        let url = format!("{}{}", self.base_url, path);
        let mut builder = self.client.request(method, &url);
        if let Some(body) = body {
            builder = builder
                .header("content-type", "application/json")
                .body(js::stringify(body));
        }
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            builder = builder.header("authorization", format!("Bearer {key}"));
        }
        let exchange = async {
            let response = builder.send().await?;
            let status = response.status();
            let text = response.text().await?;
            Ok::<_, reqwest::Error>((status, text))
        };
        let (status, raw) = match tokio::time::timeout(Duration::from_millis(timeout_ms), exchange)
            .await
        {
            Err(_) => {
                return Err((
                    None,
                    format!("BLE backend request timed out after {timeout_ms}ms: {url}"),
                ));
            }
            Ok(Err(error)) if error.is_builder() => {
                return Err((
                    None,
                    format!("Unable to reach BLE backend at {url}: Failed to parse URL from {url}"),
                ));
            }
            Ok(Err(_)) => {
                return Err((
                    None,
                    format!(
                        "Unable to reach BLE backend at {url}. Make sure the BLE service is running."
                    ),
                ));
            }
            Ok(Ok(pair)) => pair,
        };
        let code = status.as_u16();
        let raw = if code == 204 && raw.is_empty() {
            "{\"ok\":true}".to_string()
        } else {
            raw
        };
        if raw.is_empty() {
            return Err((
                Some(code),
                format!("Empty JSON response from BLE backend ({code}) at {url}"),
            ));
        }
        let data = js::parse_json(&raw).map_err(|error| {
            (
                Some(code),
                format!("Invalid JSON response from BLE backend ({code}) at {url}: {error}"),
            )
        })?;
        if !status.is_success() {
            return Err((
                Some(code),
                error_or(&data, &format!("BLE backend HTTP {code}")),
            ));
        }
        Ok((code, data))
    }

    async fn request_with_timeout(
        &self,
        path: &str,
        method: Method,
        body: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        self.request_with_status(path, method, body, timeout_ms)
            .await
            .map(|(_, data)| data)
            .map_err(|(_, msg)| msg)
    }

    async fn refresh_devices(&mut self) -> Result<(), String> {
        let response = self.request("/", Method::GET, None).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        let lights = match field(&response, "lights") {
            Some(Value::Array(items)) => items.clone(),
            other => return Err(zod_type_error("array", other, &[])),
        };
        let mut devices = Vec::new();
        for (index, light) in lights.into_iter().enumerate() {
            let Value::Object(mut light) = light else {
                return Err(zod_type_error("object", Some(&light), &[json!(index)]));
            };
            for key in ["key", "name"] {
                match light.get(key) {
                    Some(Value::String(s)) if !s.is_empty() => {}
                    Some(Value::String(_)) => {
                        return Err(zod_simple("String must contain at least 1 character(s)"));
                    }
                    other => {
                        return Err(zod_type_error("string", other, &[json!(index), json!(key)]));
                    }
                }
            }
            let key = light["key"].clone();
            let name = light["name"].clone();
            light.insert("id".into(), key.clone());
            light.insert("node_id".into(), key);
            light.insert("device_name".into(), name.clone());
            light.insert("name".into(), name);
            light.insert("device_type".into(), json!("ble-light"));
            light.insert("backend".into(), json!("ble"));
            devices.push(light);
        }
        let features = match field(&response, "features") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) if map.values().all(Value::is_boolean) => map.clone(),
            other => return Err(zod_type_error("boolean", other, &[])),
        };
        let groups = match field(&response, "groups") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            other => return Err(zod_type_error("array", other, &[])),
        };
        for group in groups {
            let valid = field(&group, "id").is_some_and(Value::is_string)
                && field(&group, "name").is_some_and(Value::is_string)
                && field(&group, "members")
                    .and_then(Value::as_array)
                    .is_some_and(|m| m.iter().all(Value::is_string));
            if !valid {
                return Err(zod_simple("Invalid BLE group in daemon response"));
            }
            let mut entry = Map::new();
            entry.insert("id".into(), group["id"].clone());
            entry.insert("name".into(), group["name"].clone());
            entry.insert("members".into(), group["members"].clone());
            entry.insert("node_id".into(), group["id"].clone());
            entry.insert("device_name".into(), group["name"].clone());
            entry.insert("device_type".into(), json!("ble-group"));
            entry.insert("backend".into(), json!("ble"));
            devices.push(entry);
        }
        self.features = features;
        self.devices = devices;
        self.initial_health = Some(response);
        Ok(())
    }

    async fn execute_command(&self, path: &str, body: &Value) -> CmdResult {
        let feature = match path {
            "/transition" => Some("transitions"),
            "/batch" => Some("batch"),
            "/fade" => Some("fade"),
            "/fans" => Some("fanTargets"),
            p if p.starts_with("/library/") => Some("library"),
            _ => None,
        };
        if feature.is_some_and(|f| !self.has(f)) {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        let response = self.request(path, Method::POST, Some(body)).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        if self.has("verifiedCommands") && field(&response, "verified") != Some(&Value::Bool(true))
        {
            return Err("BLE daemon did not verify this command".into());
        }
        Ok(field(&response, "result").cloned())
    }

    async fn library_request(&self, path: &str, method: Method, body: Option<Value>) -> CmdResult {
        let feature = if path.starts_with("/programs") {
            "programs"
        } else if path == "/desktop/import" {
            "desktopImport"
        } else if path.starts_with("/mesh/") {
            "meshConfig"
        } else if path == "/effects" {
            "effects"
        } else if path == "/overrides" {
            "automaticCct"
        } else if path.starts_with("/lights/") && path.ends_with("/info") {
            "productInfo"
        } else {
            "library"
        };
        if !self.has(feature) {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        let response = self.request(path, method, body.as_ref()).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE library operation failed"));
        }
        let mut data = Map::new();
        if let Some(result) = field(&response, "result") {
            data.insert("data".into(), result.clone());
        }
        Ok(Some(Value::Object(data)))
    }

    fn supports_command(&self, command: &str) -> bool {
        let feature = match command {
            "gm" => "gm",
            "fan" => "fan",
            "color" => "color",
            "effect"
            | "effect-speed"
            | "effect-animation-speed"
            | "effect-intensity"
            | "effect-stop" => "effects",
            "effect-trigger" => "effectTrigger",
            "increment-cct" | "increment-brightness" => "relative",
            _ => return true,
        };
        self.has(feature)
    }

    async fn post_light_command(&self, node_id: &str, command: &str, body: Value) -> CmdResult {
        if !self.supports_command(command) {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        self.execute_command(&format!("/lights/{}/{command}", enc(node_id)), &body)
            .await
    }

    async fn post_each_light_command(&self, command: &str, body: Value) -> CmdResult {
        if !self.supports_command(command) {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        if self.has("batch") {
            if command != "toggle" {
                return self.batch(json!("all"), command, body, false).await;
            }
            match self.batch(json!("all"), command, body.clone(), false).await {
                Ok(data) => return Ok(data),
                Err(message) => {
                    if message.contains("delivery interrupted")
                        || message.contains("Partial batch failure")
                        || message.starts_with("Unable to reach BLE backend")
                        || message.starts_with("BLE backend request timed out")
                    {
                        return Err(message);
                    }
                }
            }
        }
        let targets: Vec<(String, String)> = self
            .devices
            .iter()
            .filter(|d| {
                d.get("device_type").and_then(Value::as_str) != Some("ble-group")
                    && d.get("disconnected") != Some(&Value::Bool(true))
            })
            .filter_map(|d| {
                let node = d
                    .get("node_id")
                    .or_else(|| d.get("id"))
                    .and_then(Value::as_str)?;
                Some((node.to_string(), crate::devices::display_name(d)))
            })
            .collect();
        if targets.is_empty() {
            return Err("No connected BLE lights available".into());
        }
        let mut failures = Vec::new();
        for (node, name) in targets {
            if let Err(message) = self
                .execute_command(&format!("/lights/{}/{command}", enc(&node)), &body)
                .await
            {
                failures.push(format!("{name}: {message}"));
            }
        }
        if failures.is_empty() {
            Ok(None)
        } else {
            Err(failures.join("; "))
        }
    }

    // -----------------------------------------------------------------------------------------
    // Public API (mirrors BleHttpController)
    // -----------------------------------------------------------------------------------------

    pub async fn get_device_list(&mut self) -> CmdResult {
        self.refresh_devices().await?;
        Ok(Some(json!({ "data": self.devices })))
    }

    pub async fn get_health(&self) -> CmdResult {
        let response = self.request("/", Method::GET, None).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        Ok(Some(json!({ "data": response })))
    }

    pub async fn wait_ready(&self, wait_ms: u64) -> CmdResult {
        let bounded = wait_ms.min(60_000);
        let timeout_ms = REQUEST_TIMEOUT_MS.max(bounded + 5_000);
        let response = self
            .request_with_timeout(
                &format!("/health?wait={bounded}"),
                Method::GET,
                None,
                timeout_ms,
            )
            .await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        Ok(Some(json!({ "data": response })))
    }

    pub async fn trigger_circadian_tick(&self) -> CmdResult {
        let response = self
            .request("/dashboard/circadian/tick", Method::POST, Some(&json!({})))
            .await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        Ok(response.get("result").cloned())
    }

    pub async fn get_dashboard_status(&self) -> CmdResult {
        let response = self.request("/dashboard/status", Method::GET, None).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        Ok(response.get("result").cloned())
    }

    pub async fn open_events_stream(&self) -> Result<reqwest::Response, SseConnectError> {
        let url = format!("{}/events", self.base_url);
        let mut builder = self
            .client
            .get(&url)
            .header("accept", "text/event-stream")
            .header("cache-control", "no-cache");
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            builder = builder.header("authorization", format!("Bearer {key}"));
        }
        let response = tokio::time::timeout(Duration::from_secs(10), builder.send())
            .await
            .map_err(|_| {
                SseConnectError::Transient(format!(
                    "Timed out connecting to BLE SSE stream at {url}"
                ))
            })?
            .map_err(|err| {
                SseConnectError::Transient(format!(
                    "Unable to connect to BLE SSE stream at {url}: {err}"
                ))
            })?;
        let status = response.status();
        if status.as_u16() == 404 || status.as_u16() == 405 {
            return Err(SseConnectError::Unsupported(status.as_u16()));
        }
        if !status.is_success() {
            return Err(SseConnectError::Transient(format!(
                "BLE SSE stream HTTP {}",
                status.as_u16()
            )));
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !content_type
            .to_ascii_lowercase()
            .contains("text/event-stream")
        {
            return Err(SseConnectError::Transient(format!(
                "BLE SSE stream unexpected content-type: {content_type}"
            )));
        }
        Ok(response)
    }

    pub async fn post_light_action(&self, key: &str, action: &str, body: Value) -> CmdResult {
        let path = format!("/lights/{}/{action}", enc(key));
        let response = self.request(&path, Method::POST, Some(&body)).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        Ok(response.get("result").cloned())
    }

    pub async fn post_batch(
        &self,
        targets: &[String],
        action: &str,
        args: Value,
        broadcast: bool,
    ) -> Result<Data, BatchPostError> {
        let body = json!({
            "targets": targets,
            "action": action,
            "args": args,
            "broadcast": broadcast,
        });
        match self
            .request_with_status("/batch", Method::POST, Some(&body), REQUEST_TIMEOUT_MS)
            .await
        {
            Ok((_, response)) => {
                if !ok_true(&response) {
                    let msg = error_or(&response, "BLE backend returned an error");
                    if msg.contains("Partial batch failure")
                        || msg.contains("Batch delivery interrupted")
                    {
                        return Err(BatchPostError::PartialOrInterrupted(msg));
                    }
                    return Err(BatchPostError::PreDelivery(msg));
                }
                Ok(response.get("result").cloned())
            }
            Err((status, msg)) => {
                if msg.contains("Partial batch failure")
                    || msg.contains("Batch delivery interrupted")
                {
                    Err(BatchPostError::PartialOrInterrupted(msg))
                } else if matches!(status, Some(400 | 404 | 405))
                    && !msg.contains("BLE command queue is full")
                {
                    Err(BatchPostError::PreDelivery(msg))
                } else {
                    Err(BatchPostError::Unavailable(msg))
                }
            }
        }
    }

    pub async fn disconnect_light(&self, node_id: &str) -> CmdResult {
        if !self.has("deviceDisconnect") {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        let path = format!("/lights/{}/disconnect", enc(node_id));
        let response = self.request(&path, Method::POST, Some(&json!({}))).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        Ok(field(&response, "result").cloned())
    }

    pub async fn reconnect_light(&self, node_id: &str, force: bool) -> CmdResult {
        if !self.has("deviceDisconnect") {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        let path = format!("/lights/{}/reconnect", enc(node_id));
        let body = if force {
            json!({ "force": true })
        } else {
            json!({})
        };
        let response = self.request(&path, Method::POST, Some(&body)).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE backend returned an error"));
        }
        if !force
            && self.has("verifiedCommands")
            && field(&response, "verified") != Some(&Value::Bool(true))
        {
            return Err("BLE daemon did not verify reconnect".into());
        }
        Ok(field(&response, "result").cloned())
    }

    pub async fn turn_light_on(&self, node_id: &str) -> CmdResult {
        self.post_light_command(node_id, "on", json!({})).await
    }
    pub async fn turn_light_off(&self, node_id: &str) -> CmdResult {
        self.post_light_command(node_id, "off", json!({})).await
    }
    pub async fn turn_on_all_lights(&self) -> CmdResult {
        self.post_each_light_command("on", json!({})).await
    }
    pub async fn turn_off_all_lights(&self) -> CmdResult {
        self.post_each_light_command("off", json!({})).await
    }
    pub async fn toggle_light(&self, node_id: &str) -> CmdResult {
        if !self.has("toggle") {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        self.post_light_command(node_id, "toggle", json!({})).await
    }
    pub async fn toggle_all_lights(&self) -> CmdResult {
        if !self.has("toggle") {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        self.post_each_light_command("toggle", json!({})).await
    }

    pub async fn set_intensity(&self, node_id: &str, intensity: f64) -> CmdResult {
        let value = api_intensity_to_percent(intensity)?;
        self.post_light_command(node_id, "brightness", json!({ "value": js::num(value) }))
            .await
    }
    pub async fn set_intensity_for_all_lights(&self, intensity: f64) -> CmdResult {
        let value = api_intensity_to_percent(intensity)?;
        self.post_each_light_command("brightness", json!({ "value": js::num(value) }))
            .await
    }
    pub async fn increment_intensity(&self, node_id: &str, delta: f64) -> CmdResult {
        self.post_light_command(
            node_id,
            "increment-brightness",
            json!({ "delta": js::num(delta / 10.0) }),
        )
        .await
    }
    pub async fn increment_intensity_for_all_lights(&self, delta: f64) -> CmdResult {
        self.post_each_light_command(
            "increment-brightness",
            json!({ "delta": js::num(delta / 10.0) }),
        )
        .await
    }

    pub async fn set_cct(&self, node_id: &str, cct: f64, intensity: Option<f64>) -> CmdResult {
        let body = cct_body(cct, intensity)?;
        self.post_light_command(node_id, "cct", body).await
    }
    /// `setAutomaticCCT`: the circadian write, which the daemon may skip (manual override, light
    /// off, thermal protection) or render with HSI/off outside the native CCT range. Falls back to
    /// `set_cct` on daemons without the `automaticCct` feature. Returns the callback message and
    /// data.
    pub async fn set_automatic_cct(
        &self,
        node_id: &str,
        cct: f64,
        intensity: f64,
    ) -> Result<(String, Data), String> {
        if !self.has("automaticCct") {
            return self
                .set_cct(node_id, cct, Some(intensity))
                .await
                .map(|data| ("OK".to_string(), data));
        }
        let body = cct_body(cct, Some(intensity))?;
        let response = self
            .request(
                &format!("/lights/{}/auto-cct", enc(node_id)),
                Method::POST,
                Some(&body),
            )
            .await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "Automatic CCT failed"));
        }
        let result = field(&response, "result");
        let message = parse_automatic_result(result)?;
        let skipped = result.and_then(|r| field(r, "skipped")) == Some(&Value::Bool(true));
        if !skipped {
            if field(&response, "verified") != Some(&Value::Bool(true)) {
                return Err("Automatic CCT was not verified".into());
            }
            let result = result.cloned().unwrap_or(Value::Null);
            let state = state_record(field(&result, "state"))?;
            let strategy = field(&result, "strategy").and_then(Value::as_str);
            let mode = state.get("mode").and_then(Value::as_str);
            let is_num = |k: &str| state.get(k).is_some_and(Value::is_number);
            let invalid = match strategy {
                Some("cct") => mode != Some("cct") || !is_num("cct"),
                Some("hsi") => mode != Some("hsi") || !is_num("hue") || !is_num("sat"),
                Some("off") => state.get("sleep") != Some(&Value::Bool(true)),
                _ => false,
            };
            if invalid {
                return Err("Automatic color-temperature control returned invalid state".into());
            }
        }
        Ok((message, result.cloned()))
    }

    /// Batched circadian write via `POST /auto-cct` when the daemon advertises
    /// `features.automaticCctBatch`. Returns `Ok(None)` on older daemons so
    /// callers can fall back to per-light `/lights/:id/auto-cct`.
    pub async fn apply_automatic_cct_batch(
        &self,
        targets: &[AutomaticBatchTarget],
    ) -> Result<Option<HashMap<String, AutomaticBatchEntry>>, String> {
        if !self.has("automaticCctBatch") || targets.is_empty() {
            return Ok(None);
        }
        let mut payload_targets = Vec::with_capacity(targets.len());
        for target in targets {
            let mut item = obj(cct_body(target.cct, Some(target.intensity))?);
            item.insert("key".into(), json!(target.key));
            payload_targets.push(Value::Object(item));
        }
        let body = json!({ "targets": payload_targets });
        let response = self.request("/auto-cct", Method::POST, Some(&body)).await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "Automatic CCT batch failed"));
        }
        let results_map = field(&response, "result")
            .and_then(|r| field(r, "results"))
            .and_then(Value::as_object)
            .ok_or_else(|| zod_type_error("object", field(&response, "result"), &[]))?;

        let has_applied = results_map.values().any(|entry| {
            entry.get("error").is_none() && entry.get("skipped") == Some(&Value::Bool(false))
        });
        if has_applied && field(&response, "verified") != Some(&Value::Bool(true)) {
            return Err("Automatic CCT was not verified".into());
        }

        let mut out = HashMap::with_capacity(targets.len());
        for target in targets {
            let Some(entry) = results_map.get(&target.key) else {
                out.insert(
                    target.key.clone(),
                    AutomaticBatchEntry {
                        ok: false,
                        message: format!("Missing automatic CCT result for {}", target.key),
                        data: None,
                    },
                );
                continue;
            };
            if let Some(error) = entry.get("error").and_then(Value::as_str) {
                out.insert(
                    target.key.clone(),
                    AutomaticBatchEntry {
                        ok: false,
                        message: error.to_string(),
                        data: None,
                    },
                );
                continue;
            }
            let message = parse_automatic_result(Some(entry))?;
            let skipped = entry.get("skipped") == Some(&Value::Bool(true));
            if !skipped {
                let state = state_record(entry.get("state"))?;
                let strategy = entry.get("strategy").and_then(Value::as_str);
                let mode = state.get("mode").and_then(Value::as_str);
                let is_num = |k: &str| state.get(k).is_some_and(Value::is_number);
                let invalid = match strategy {
                    Some("cct") => mode != Some("cct") || !is_num("cct"),
                    Some("hsi") => mode != Some("hsi") || !is_num("hue") || !is_num("sat"),
                    Some("off") => state.get("sleep") != Some(&Value::Bool(true)),
                    _ => false,
                };
                if invalid {
                    return Err("Automatic color-temperature control returned invalid state".into());
                }
            }
            out.insert(
                target.key.clone(),
                AutomaticBatchEntry {
                    ok: true,
                    message,
                    data: Some(entry.clone()),
                },
            );
        }
        Ok(Some(out))
    }

    pub async fn set_cct_and_intensity_for_all_lights(
        &self,
        cct: f64,
        intensity: Option<f64>,
    ) -> CmdResult {
        let body = cct_body(cct, intensity)?;
        self.post_each_light_command("cct", body).await
    }
    pub async fn increment_cct(
        &self,
        node_id: &str,
        delta: f64,
        intensity: Option<f64>,
    ) -> CmdResult {
        let body = with_brightness(json!({ "delta": js::num(delta) }), intensity)?;
        self.post_light_command(node_id, "increment-cct", body)
            .await
    }
    pub async fn increment_cct_for_all_lights(
        &self,
        delta: f64,
        intensity: Option<f64>,
    ) -> CmdResult {
        let body = with_brightness(json!({ "delta": js::num(delta) }), intensity)?;
        self.post_each_light_command("increment-cct", body).await
    }

    pub async fn set_hsi(&self, node_id: &str, hue: f64, sat: f64, intensity: f64) -> CmdResult {
        let body = hsi_body(hue, sat, intensity)?;
        self.post_light_command(node_id, "hsi", body).await
    }
    pub async fn set_hsi_for_all_lights(&self, hue: f64, sat: f64, intensity: f64) -> CmdResult {
        let body = hsi_body(hue, sat, intensity)?;
        self.post_each_light_command("hsi", body).await
    }

    pub async fn set_color(&self, node_id: &str, color: &str, intensity: Option<f64>) -> CmdResult {
        let body = with_brightness(json!({ "color": color }), intensity)?;
        self.post_light_command(node_id, "color", body).await
    }
    pub async fn set_color_for_all_lights(&self, color: &str, intensity: Option<f64>) -> CmdResult {
        let body = with_brightness(json!({ "color": color }), intensity)?;
        self.post_each_light_command("color", body).await
    }

    pub fn get_device_capabilities(&self, node_id: &str) -> CmdResult {
        let Some(device) = self.devices.iter().find(|d| {
            d.get("node_id").and_then(Value::as_str) == Some(node_id)
                || d.get("id").and_then(Value::as_str) == Some(node_id)
        }) else {
            return Err(format!("Device \"{node_id}\" not found"));
        };
        let mut merged = device.clone();
        if let Some(Value::Object(caps)) = device.get("capabilities") {
            for (k, v) in caps {
                merged.insert(k.clone(), v.clone());
            }
        }
        Ok(Some(json!({ "data": merged })))
    }

    pub async fn get_bulk_node_configs(
        &self,
        devices: &[Device],
    ) -> Result<Option<HashMap<String, Map<String, Value>>>, String> {
        let active_count = devices
            .iter()
            .filter(|device| {
                device.get("disconnected") != Some(&Value::Bool(true))
                    && device
                        .get("node_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty())
            })
            .count();
        if !self.has("state") || !self.has("dashboardStatus") || active_count <= 1 {
            return Ok(None);
        }
        let status = match self.request("/dashboard/status", Method::GET, None).await {
            Ok(response) => {
                if !ok_true(&response) {
                    return Ok(None);
                }
                response.get("result").cloned()
            }
            Err(message) => {
                if message.starts_with("Unable to reach BLE backend")
                    || message.starts_with("BLE backend request timed out")
                {
                    return Err(message);
                }
                return Ok(None);
            }
        };
        let lighting = status
            .as_ref()
            .and_then(|value| field(value, "lighting"))
            .and_then(Value::as_object);
        let mut configs = HashMap::new();

        for device in devices {
            if device.get("disconnected") == Some(&Value::Bool(true)) {
                continue;
            }
            let Some(node_id) = device
                .get("node_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            if let Some(raw_state) = lighting.and_then(|map| map.get(node_id)) {
                let mut merged = device.clone();
                if let Some(Value::Object(caps)) = device.get("capabilities") {
                    for (k, v) in caps {
                        merged.insert(k.clone(), v.clone());
                    }
                }
                for (k, v) in state_record(Some(raw_state))? {
                    merged.insert(k, v);
                }
                configs.insert(node_id.to_string(), merged);
            }
        }

        Ok(Some(configs))
    }

    pub async fn get_node_config(&self, node_id: &str) -> CmdResult {
        let Some(device) = self.devices.iter().find(|d| {
            d.get("node_id").and_then(Value::as_str) == Some(node_id)
                || d.get("id").and_then(Value::as_str) == Some(node_id)
        }) else {
            return Err(format!("Device \"{node_id}\" not found"));
        };
        let mut merged = device.clone();
        if let Some(Value::Object(caps)) = device.get("capabilities") {
            for (k, v) in caps {
                merged.insert(k.clone(), v.clone());
            }
        }
        if self.has("state") {
            let state = self.read_state(node_id, true).await?;
            for (k, v) in obj(state.unwrap_or(Value::Null)) {
                merged.insert(k, v);
            }
        }
        Ok(Some(json!({ "data": merged })))
    }

    /// getLightSleepStatus / getIntensity / getCCT / getHSI / getSystemEffect / getEffect.
    pub async fn get_state(&self, node_id: &str) -> CmdResult {
        self.read_state(node_id, false).await
    }

    async fn read_state(&self, node_id: &str, allow_group: bool) -> CmdResult {
        if !self.has("state") {
            return Err("State readback is not available from this BLE daemon".into());
        }
        let group = self
            .devices
            .iter()
            .find(|d| d.get("node_id").and_then(Value::as_str) == Some(node_id))
            .is_some_and(|d| d.get("device_type").and_then(Value::as_str) == Some("ble-group"));
        if group && !allow_group {
            return Err(
                "A group has separate fixture states; use status <group> to inspect its members"
                    .into(),
            );
        }
        let response = self
            .request(
                &format!("/lights/{}/state", enc(node_id)),
                Method::GET,
                None,
            )
            .await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE state query failed"));
        }
        let result = field(&response, "result").cloned();
        if group {
            let Some(Value::Object(entries)) = result else {
                return Err(zod_type_error("object", result.as_ref(), &[]));
            };
            let mut members = Map::new();
            for (key, value) in entries {
                let device = self
                    .devices
                    .iter()
                    .find(|d| d.get("node_id").and_then(Value::as_str) == Some(key.as_str()));
                let mut member = match device.and_then(|d| d.get("capabilities")) {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(caps)) => caps.clone(),
                    Some(other) => return Err(zod_type_error("object", Some(other), &[])),
                };
                for (k, v) in state_record(Some(&value))? {
                    member.insert(k, v);
                }
                members.insert(key, Value::Object(member));
            }
            return Ok(Some(
                json!({ "work_mode": "group", "member_states": members }),
            ));
        }
        Ok(Some(Value::Object(state_record(result.as_ref())?)))
    }

    pub async fn get_scene_list(&self) -> CmdResult {
        self.library_request("/library/scenes", Method::GET, None)
            .await
    }
    pub async fn save_scene(&self, name: &str) -> CmdResult {
        self.library_request(
            "/library/scenes",
            Method::POST,
            Some(json!({ "name": name })),
        )
        .await
    }
    pub async fn delete_scene(&self, id: &str) -> CmdResult {
        self.library_request(
            &format!("/library/scenes/{}", enc(id)),
            Method::DELETE,
            None,
        )
        .await
    }
    pub async fn recall_scene(&self, id: &str) -> CmdResult {
        self.execute_command(&format!("/library/scenes/{}/recall", enc(id)), &json!({}))
            .await
    }
    pub async fn update_scene(&self, id: &str, name: Option<&str>) -> CmdResult {
        let mut body = Map::new();
        if let Some(name) = name {
            body.insert("name".into(), json!(name));
        }
        self.library_request(
            &format!("/library/scenes/{}", enc(id)),
            Method::POST,
            Some(Value::Object(body)),
        )
        .await
    }
    pub async fn transition_scene(&self, key: &str, seconds: f64) -> CmdResult {
        self.recall_saved(Collection::Scenes, key, None, Some(seconds))
            .await
    }

    pub async fn get_preset_list(&self) -> CmdResult {
        self.library_request("/library/presets", Method::GET, None)
            .await
    }
    pub async fn recall_preset(&self, node_id: &str, preset_id: &str) -> CmdResult {
        self.recall_saved(Collection::Presets, preset_id, Some(node_id), None)
            .await
    }
    pub async fn save_preset(&self, node_id: &str, name: &str) -> CmdResult {
        self.library_request(
            "/library/presets",
            Method::POST,
            Some(json!({ "name": name, "keys": [node_id] })),
        )
        .await
    }

    pub async fn get_quickshot_list(&self) -> CmdResult {
        self.library_request("/library/quickshots", Method::GET, None)
            .await
    }
    pub async fn set_quickshot(&self, id: &str) -> CmdResult {
        self.recall_saved(Collection::Quickshots, id, None, None)
            .await
    }

    pub async fn update_saved(
        &self,
        collection: Collection,
        key: &str,
        name: Option<&str>,
    ) -> CmdResult {
        self.replace_saved(collection, key, name, None).await
    }
    pub async fn replace_saved(
        &self,
        collection: Collection,
        key: &str,
        name: Option<&str>,
        keys: Option<Value>,
    ) -> CmdResult {
        let mut body = Map::new();
        if let Some(name) = name {
            body.insert("name".into(), json!(name));
        }
        if let Some(keys) = keys {
            body.insert("keys".into(), keys);
        }
        let path = format!("/library/{}/{}", collection.as_str(), enc(key));
        self.library_request(&path, Method::POST, Some(Value::Object(body)))
            .await
    }
    pub async fn save_saved(
        &self,
        collection: Collection,
        name: &str,
        keys: Option<Value>,
    ) -> CmdResult {
        let mut body = Map::new();
        body.insert("name".into(), json!(name));
        if let Some(keys) = keys {
            body.insert("keys".into(), keys);
        }
        let path = format!("/library/{}", collection.as_str());
        self.library_request(&path, Method::POST, Some(Value::Object(body)))
            .await
    }
    pub async fn get_saved(&self, collection: Collection, key: &str) -> CmdResult {
        let path = format!("/library/{}/{}", collection.as_str(), enc(key));
        self.library_request(&path, Method::GET, None).await
    }
    pub async fn delete_saved(&self, collection: Collection, key: &str) -> CmdResult {
        let path = format!("/library/{}/{}", collection.as_str(), enc(key));
        self.library_request(&path, Method::DELETE, None).await
    }
    pub async fn recall_saved(
        &self,
        collection: Collection,
        key: &str,
        target: Option<&str>,
        seconds: Option<f64>,
    ) -> CmdResult {
        let mut body = Map::new();
        if let Some(target) = target {
            body.insert("target".into(), json!(target));
        }
        if let Some(seconds) = seconds {
            body.insert("seconds".into(), js::num(seconds));
        }
        let path = format!("/library/{}/{}/recall", collection.as_str(), enc(key));
        self.execute_command(&path, &Value::Object(body)).await
    }

    pub async fn get_group_list(&self) -> CmdResult {
        self.library_request("/groups", Method::GET, None).await
    }
    pub async fn create_group(&self, name: &str) -> CmdResult {
        self.library_request("/groups", Method::POST, Some(json!({ "name": name })))
            .await
    }
    pub async fn delete_group(&self, id: &str) -> CmdResult {
        self.library_request(&format!("/groups/{}", enc(id)), Method::DELETE, None)
            .await
    }
    pub async fn add_to_group(&self, group_id: &str, node_id: &str) -> CmdResult {
        let path = format!("/groups/{}/members", enc(group_id));
        self.library_request(&path, Method::POST, Some(json!({ "member": node_id })))
            .await
    }
    pub async fn remove_from_group(&self, group_id: &str, node_id: &str) -> CmdResult {
        let path = format!("/groups/{}/members", enc(group_id));
        self.library_request(
            &path,
            Method::POST,
            Some(json!({ "member": node_id, "remove": true })),
        )
        .await
    }
    pub async fn rename_group(&self, id: &str, name: &str) -> CmdResult {
        let path = format!("/groups/{}/rename", enc(id));
        self.library_request(&path, Method::POST, Some(json!({ "name": name })))
            .await
    }
    pub async fn get_group(&self, id: &str) -> CmdResult {
        self.library_request(&format!("/groups/{}", enc(id)), Method::GET, None)
            .await
    }
    pub async fn native_group(&self, id: &str, action: &str, address: Option<f64>) -> CmdResult {
        let mut body = Map::new();
        body.insert("action".into(), json!(action));
        if let Some(address) = address {
            body.insert("address".into(), js::num(address));
        }
        let path = format!("/groups/{}/native", enc(id));
        self.library_request(&path, Method::POST, Some(Value::Object(body)))
            .await
    }

    pub async fn get_system_effect_list(&self) -> CmdResult {
        self.library_request("/effects", Method::GET, None).await
    }
    pub async fn set_system_effect(
        &self,
        node_id: &str,
        name: &str,
        intensity: Option<f64>,
    ) -> CmdResult {
        let body = with_brightness(json!({ "name": name }), intensity)?;
        self.post_light_command(node_id, "effect", body).await
    }
    pub async fn set_system_effect_for_all_lights(
        &self,
        name: &str,
        intensity: Option<f64>,
    ) -> CmdResult {
        let body = with_brightness(json!({ "name": name }), intensity)?;
        self.post_each_light_command("effect", body).await
    }
    pub async fn set_effect(
        &self,
        node_id: &str,
        name: &str,
        args: &Map<String, Value>,
    ) -> CmdResult {
        let mut body = args.clone();
        body.insert("name".into(), json!(name));
        self.post_light_command(node_id, "effect", Value::Object(body))
            .await
    }
    pub async fn set_effect_speed(&self, node_id: &str, speed: f64) -> CmdResult {
        self.post_light_command(node_id, "effect-speed", json!({ "value": js::num(speed) }))
            .await
    }
    pub async fn set_effect_animation_speed(&self, node_id: &str, speed: f64) -> CmdResult {
        self.post_light_command(
            node_id,
            "effect-animation-speed",
            json!({ "value": js::num(speed) }),
        )
        .await
    }
    pub async fn set_effect_intensity(&self, node_id: &str, intensity: f64) -> CmdResult {
        let value = api_intensity_to_percent(intensity)?;
        self.post_light_command(
            node_id,
            "effect-intensity",
            json!({ "value": js::num(value) }),
        )
        .await
    }
    pub async fn stop_effect(&self, node_id: &str) -> CmdResult {
        self.post_light_command(node_id, "effect-stop", json!({}))
            .await
    }
    pub async fn trigger_effect(&self, node_id: &str) -> CmdResult {
        self.post_light_command(node_id, "effect-trigger", json!({}))
            .await
    }

    pub async fn set_gm(&self, node_id: &str, value: f64) -> CmdResult {
        self.post_light_command(node_id, "gm", json!({ "value": js::num(value) }))
            .await
    }

    async fn get_fan_info(&self, node_id: &str) -> CmdResult {
        if node_id.starts_with("group:") {
            return self.fan_states(json!([node_id]), None, None).await;
        }
        if !self.has("fan") {
            return Err(UNSUPPORTED_MESSAGE.into());
        }
        let response = self
            .request(&format!("/lights/{}/fan", enc(node_id)), Method::GET, None)
            .await?;
        if !ok_true(&response) {
            return Err(error_or(&response, "BLE fan query failed"));
        }
        Ok(Some(parse_fan_state(field(&response, "result"))?))
    }

    /// `fanStates(targets, mode, callback, rpm)`; `mode` is a profile name or numeric code.
    pub async fn fan_states(
        &self,
        targets: Value,
        mode: Option<Value>,
        rpm: Option<f64>,
    ) -> CmdResult {
        if mode.is_none() && rpm.is_some() {
            return Err("RPM requires manual fan mode".into());
        }
        if let Some(mode) = &mode {
            let parsed = parse_fan_mode(mode)?;
            validate_fan_rpm(parsed, rpm.map_or(RpmInput::Missing, RpmInput::Number))?;
        }
        if rpm.is_some() && !self.has("fanManualRpm") {
            return Err("Manual RPM control requires the updated BLE daemon".into());
        }
        if !self.has("fanTargets") {
            let single = targets
                .as_array()
                .filter(|t| t.len() == 1)
                .and_then(|t| t[0].as_str())
                .filter(|t| !t.starts_with("group:"));
            let Some(target) = single else {
                return Err("Fan group/all control requires the updated BLE daemon".into());
            };
            let state = if let Some(mode) = mode {
                let mut body = Map::new();
                body.insert("mode".into(), mode);
                if let Some(rpm) = rpm {
                    body.insert("rpm".into(), js::num(rpm));
                }
                self.post_light_command(target, "fan", Value::Object(body))
                    .await?
            } else {
                Box::pin(self.get_fan_info(target)).await?
            };
            let parsed = parse_fan_state(state.as_ref())?;
            let mut states = Map::new();
            states.insert(target.to_string(), parsed);
            return Ok(Some(json!({ "states": states })));
        }
        let mut body = Map::new();
        body.insert("targets".into(), targets);
        if let Some(mode) = mode {
            body.insert("mode".into(), mode);
        }
        if let Some(rpm) = rpm {
            body.insert("rpm".into(), js::num(rpm));
        }
        let data = self.execute_command("/fans", &Value::Object(body)).await?;
        Ok(Some(parse_fan_states(data.as_ref())?))
    }

    pub async fn batch(
        &self,
        targets: Value,
        action: &str,
        args: Value,
        broadcast: bool,
    ) -> CmdResult {
        let body =
            json!({ "targets": targets, "action": action, "args": args, "broadcast": broadcast });
        self.execute_command("/batch", &body).await
    }
    pub async fn fade(&self, targets: Value, brightness: f64, seconds: f64) -> CmdResult {
        let body = json!({ "targets": targets, "brightness": js::num(brightness), "seconds": js::num(seconds) });
        self.execute_command("/fade", &body).await
    }
    pub async fn transition(
        &self,
        targets: Value,
        action: &str,
        args: Value,
        seconds: f64,
    ) -> CmdResult {
        let body = json!({ "targets": targets, "action": action, "args": args, "seconds": js::num(seconds) });
        self.execute_command("/transition", &body).await
    }
    pub async fn overrides(&self, targets: Value, minutes: Option<Value>) -> CmdResult {
        let mut body = Map::new();
        body.insert("targets".into(), targets);
        if let Some(minutes) = minutes {
            body.insert("minutes".into(), minutes);
        }
        self.library_request("/overrides", Method::POST, Some(Value::Object(body)))
            .await
    }
    pub async fn get_product_info(&self, node_id: &str) -> CmdResult {
        self.library_request(&format!("/lights/{}/info", enc(node_id)), Method::GET, None)
            .await
    }
    pub async fn get_all_product_info(
        &self,
        device_ids: &[String],
    ) -> Result<Option<Map<String, Value>>, String> {
        if device_ids.is_empty() || !self.has("productInfo") || !self.has("batch") {
            return Ok(None);
        }
        let response = match self
            .request_with_status("/lights/all/info", Method::GET, None, REQUEST_TIMEOUT_MS)
            .await
        {
            Ok((_, data)) => data,
            Err((Some(404 | 405), _)) => return Ok(None),
            Err((Some(400), msg)) if msg.contains("Unknown fixture") => return Ok(None),
            Err((_, msg)) => return Err(msg),
        };
        if !ok_true(&response) {
            let msg = error_or(&response, "BLE library operation failed");
            if msg.contains("Unknown fixture") {
                return Ok(None);
            }
            return Err(msg);
        }
        let Some(Value::Object(map)) = field(&response, "result") else {
            return Ok(None);
        };
        for id in device_ids {
            if !map.get(id).is_some_and(Value::is_object) {
                return Ok(None);
            }
        }
        Ok(Some(map.clone()))
    }
    pub async fn inspect_mesh(&self) -> CmdResult {
        self.library_request("/mesh/inspect", Method::GET, None)
            .await
    }
    pub async fn discover_unprovisioned(&self) -> CmdResult {
        self.library_request("/mesh/discover", Method::GET, None)
            .await
    }
    pub async fn import_device_keys(&self, database: &str) -> CmdResult {
        self.library_request(
            "/mesh/keys",
            Method::POST,
            Some(json!({ "database": database })),
        )
        .await
    }
    pub async fn import_desktop(
        &self,
        database: &str,
        apply: bool,
        replace: bool,
        allow_partial: bool,
        prefix: &str,
    ) -> CmdResult {
        let body = json!({
            "database": database,
            "apply": apply,
            "replace": replace,
            "allowPartial": allow_partial,
            "prefix": prefix,
        });
        self.library_request("/desktop/import", Method::POST, Some(body))
            .await
    }
    pub async fn start_program(&self, program: Value) -> CmdResult {
        self.library_request("/programs", Method::POST, Some(program))
            .await
    }
    pub async fn get_programs(&self, id: Option<&str>) -> CmdResult {
        let path = id.map_or_else(
            || "/programs".to_string(),
            |id| format!("/programs/{}", enc(id)),
        );
        self.library_request(&path, Method::GET, None).await
    }
    pub async fn wait_program(&self, id: &str, wait_ms: u64) -> Result<Data, WaitProgramError> {
        if !self.has("programs") {
            return Err(WaitProgramError::Other(UNSUPPORTED_MESSAGE.into()));
        }
        let bounded = wait_ms.min(60_000);
        let timeout_ms = REQUEST_TIMEOUT_MS.max(bounded + 5_000);
        let (status, response) = self
            .request_with_status(
                &format!("/programs/{}?wait={bounded}", enc(id)),
                Method::GET,
                None,
                timeout_ms,
            )
            .await
            .map_err(|(status, message)| match status {
                Some(status) => WaitProgramError::Http { status, message },
                None => WaitProgramError::Other(message),
            })?;
        if !ok_true(&response) {
            return Err(WaitProgramError::Http {
                status,
                message: error_or(&response, "BLE library operation failed"),
            });
        }
        let mut data = Map::new();
        if let Some(result) = field(&response, "result") {
            data.insert("data".into(), result.clone());
        }
        Ok(Some(Value::Object(data)))
    }
    pub async fn program_sample(&self, id: &str, sample: Value) -> CmdResult {
        self.library_request(
            &format!("/programs/{}/sample", enc(id)),
            Method::POST,
            Some(sample),
        )
        .await
    }
    pub async fn stop_program(&self, id: &str) -> CmdResult {
        self.library_request(&format!("/programs/{}", enc(id)), Method::DELETE, None)
            .await
    }
}

fn api_intensity_to_percent(intensity: f64) -> Result<f64, String> {
    if !intensity.is_finite() || !(0.0..=1000.0).contains(&intensity) {
        return Err("Intensity must be between 0 and 1000".into());
    }
    Ok(intensity / 10.0)
}

fn with_brightness(body: Value, intensity: Option<f64>) -> Result<Value, String> {
    let mut map = obj(body);
    if let Some(intensity) = intensity {
        map.insert(
            "brightness".into(),
            js::num(api_intensity_to_percent(intensity)?),
        );
    }
    Ok(Value::Object(map))
}

fn cct_body(cct: f64, intensity: Option<f64>) -> Result<Value, String> {
    with_brightness(json!({ "kelvin": js::num(cct) }), intensity)
}

fn hsi_body(hue: f64, sat: f64, intensity: f64) -> Result<Value, String> {
    Ok(json!({
        "brightness": js::num(api_intensity_to_percent(intensity)?),
        "hue": js::num(hue),
        "saturation": js::num(sat),
    }))
}

// ---------------------------------------------------------------------------------------------
// Response schemas (zod equivalents). Messages approximate zod's issue JSON.
// ---------------------------------------------------------------------------------------------

fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn zod_type_error(expected: &str, value: Option<&Value>, path: &[Value]) -> String {
    let got = received(value);
    let message = if got == "undefined" {
        "Required".to_string()
    } else {
        format!("Expected {expected}, received {got}")
    };
    js::stringify_pretty(Some(&json!([{
        "code": "invalid_type",
        "expected": expected,
        "received": got,
        "path": path,
        "message": message,
    }])))
}

fn zod_simple(message: &str) -> String {
    js::stringify_pretty(Some(
        &json!([{ "code": "custom", "path": [], "message": message }]),
    ))
}

/// `stateRecord`: validates a fixture state and adds the legacy aliases the commands read.
fn state_record(value: Option<&Value>) -> Result<Map<String, Value>, String> {
    let Some(Value::Object(state)) = value else {
        return Err(zod_type_error("object", value, &[]));
    };
    let mut out = Map::new();
    let require = |key: &str, ok: bool| -> Result<(), String> {
        if ok {
            Ok(())
        } else {
            Err(zod_type_error(key, state.get(key), &[json!(key)]))
        }
    };
    require("sleep", state.get("sleep").is_some_and(Value::is_boolean))?;
    out.insert("sleep".into(), state["sleep"].clone());
    let intensity = state.get("intensity").and_then(Value::as_f64);
    require(
        "intensity",
        intensity.is_some_and(|i| (0.0..=1000.0).contains(&i)),
    )?;
    out.insert("intensity".into(), state["intensity"].clone());
    let mode = state.get("mode").and_then(Value::as_str);
    require("mode", matches!(mode, Some("cct" | "hsi" | "effect")))?;
    out.insert("mode".into(), state["mode"].clone());
    for key in [
        "cct",
        "gm",
        "hue",
        "sat",
        "effect",
        "frequency",
        "speed",
        "palette",
    ] {
        if let Some(v) = js::defined(state.get(key)) {
            let ok = if key == "effect" {
                v.is_string()
            } else {
                v.is_number()
            };
            require(key, ok)?;
            out.insert(key.into(), v.clone());
        }
    }
    require(
        "observedAt",
        state.get("observedAt").is_some_and(Value::is_string),
    )?;
    out.insert("observedAt".into(), state["observedAt"].clone());
    out.insert("work_mode".into(), state["mode"].clone());
    if let Some(effect) = out.get("effect").cloned() {
        out.insert("effect_type".into(), effect.clone());
        out.insert("effect_name".into(), effect);
    }
    Ok(out)
}

/// The discriminated union `setAutomaticCCT` parses the daemon result with; returns the
/// callback message.
fn parse_automatic_result(result: Option<&Value>) -> Result<String, String> {
    let Some(Value::Object(map)) = result else {
        return Err(zod_type_error("object", result, &[]));
    };
    let enum_issue = |key: &str, options: &[&str]| -> String {
        let got = map.get(key);
        js::stringify_pretty(Some(&json!([{
            "received": got.cloned().unwrap_or(Value::Null),
            "code": "invalid_enum_value",
            "options": options,
            "path": [key],
            "message": format!(
                "Invalid enum value. Expected {}, received '{}'",
                options.iter().map(|o| format!("'{o}'")).collect::<Vec<_>>().join(" | "),
                js::to_js_string(got)
            ),
        }])))
    };
    match map.get("skipped") {
        Some(Value::Bool(true)) => {
            let reasons = [
                "disconnected",
                "manual-override",
                "light-off",
                "thermal-protection",
                "stopped-cooling",
            ];
            match map.get("reason").and_then(Value::as_str) {
                Some(reason) if reasons.contains(&reason) => Ok(format!("Skipped: {reason}")),
                _ => Err(enum_issue("reason", &reasons)),
            }
        }
        Some(Value::Bool(false)) => {
            let strategies = ["cct", "hsi", "off"];
            match map.get("strategy").and_then(Value::as_str) {
                Some("hsi") => Ok("OK: simulated with HSI".into()),
                Some("off") => Ok("OK: turned off below native CCT range".into()),
                Some("cct") => Ok("OK".into()),
                _ => Err(enum_issue("strategy", &strategies)),
            }
        }
        _ => Err(js::stringify_pretty(Some(&json!([{
            "code": "invalid_union_discriminator",
            "options": [true, false],
            "path": ["skipped"],
            "message": "Invalid discriminator value. Expected true | false",
        }])))),
    }
}

fn type_issue(expected: &str, value: Option<&Value>, path: &[Value]) -> Value {
    let got = received(value);
    let message = if got == "undefined" {
        "Required".to_string()
    } else {
        format!("Expected {expected}, received {got}")
    };
    json!({ "code": "invalid_type", "expected": expected, "received": got, "path": path, "message": message })
}

/// `z.number().int().min(0).max(max)` issues, in zod's order.
fn int_issues(value: Option<&Value>, max: f64, path: &[Value], issues: &mut Vec<Value>) -> bool {
    let Some(n) = value.and_then(Value::as_f64) else {
        issues.push(type_issue("number", value, path));
        return false;
    };
    let before = issues.len();
    if n.fract() != 0.0 {
        issues.push(json!({
            "code": "invalid_type", "expected": "integer", "received": "float",
            "message": "Expected integer, received float", "path": path,
        }));
    }
    if n < 0.0 {
        issues.push(json!({
            "code": "too_small", "minimum": 0, "type": "number", "inclusive": true, "exact": false,
            "message": "Number must be greater than or equal to 0", "path": path,
        }));
    }
    if n > max {
        issues.push(json!({
            "code": "too_big", "maximum": js::num(max), "type": "number", "inclusive": true, "exact": false,
            "message": format!("Number must be less than or equal to {}", js::fmt_num(max)), "path": path,
        }));
    }
    issues.len() == before
}

/// `FanStateSchema.parse`: strips unknown keys, returns schema key order and reports every
/// issue the way zod does.
pub fn parse_fan_state(value: Option<&Value>) -> Result<Value, String> {
    let Some(Value::Object(state)) = value else {
        return Err(js::stringify_pretty(Some(&json!([type_issue(
            "object",
            value,
            &[]
        )]))));
    };
    let mut issues = Vec::new();
    let mut out = Map::new();
    for (key, max) in [("mode", 255.0), ("speed", 65535.0), ("temperature", 255.0)] {
        if int_issues(state.get(key), max, &[json!(key)], &mut issues) {
            out.insert(key.into(), state[key].clone());
        }
    }
    match state.get("highTemperature") {
        Some(Value::Bool(b)) => {
            out.insert("highTemperature".into(), json!(b));
        }
        other => issues.push(type_issue("boolean", other, &[json!("highTemperature")])),
    }
    match state.get("supported") {
        Some(Value::Object(supported)) => {
            let mut flags = Map::new();
            for key in [
                "silent", "low", "medium", "high", "off", "max", "smart", "manual",
            ] {
                match supported.get(key) {
                    Some(Value::Bool(b)) => {
                        flags.insert(key.into(), json!(b));
                    }
                    other => issues.push(type_issue(
                        "boolean",
                        other,
                        &[json!("supported"), json!(key)],
                    )),
                }
            }
            out.insert("supported".into(), Value::Object(flags));
        }
        other => issues.push(type_issue("object", other, &[json!("supported")])),
    }
    if let Some(modes) = state.get("allowedModes") {
        match modes.as_array() {
            Some(items) => {
                for (index, item) in items.iter().enumerate() {
                    if !item
                        .as_str()
                        .is_some_and(|s| FAN_MODES.iter().any(|(n, _)| *n == s))
                    {
                        issues.push(json!({
                            "code": "custom", "message": "Unknown fan mode", "path": ["allowedModes", index],
                        }));
                    }
                }
                out.insert("allowedModes".into(), modes.clone());
            }
            None => issues.push(type_issue("array", Some(modes), &[json!("allowedModes")])),
        }
    }
    if let Some(name) = state.get("modeName") {
        if name.is_string() {
            out.insert("modeName".into(), name.clone());
        } else {
            issues.push(type_issue("string", Some(name), &[json!("modeName")]));
        }
    }
    if let Some(status) = state.get("rpmStatus") {
        if matches!(status.as_str(), Some("zero-reported" | "rotation-reported")) {
            out.insert("rpmStatus".into(), status.clone());
        } else {
            let received = js::to_js_string(Some(status));
            issues.push(json!({
                "received": status, "code": "invalid_enum_value", "options": ["zero-reported", "rotation-reported"],
                "path": ["rpmStatus"],
                "message": format!("Invalid enum value. Expected 'zero-reported' | 'rotation-reported', received '{received}'"),
            }));
        }
    }
    if !issues.is_empty() {
        return Err(js::stringify_pretty(Some(&Value::Array(issues))));
    }
    Ok(Value::Object(out))
}

/// `FanStatesSchema.parse`.
pub fn parse_fan_states(value: Option<&Value>) -> Result<Value, String> {
    let states = match value.and_then(|v| field(v, "states")) {
        Some(Value::Object(states)) => states,
        other => return Err(zod_type_error("object", other, &[json!("states")])),
    };
    if states.is_empty() {
        return Err(zod_simple("No fan states returned"));
    }
    let mut out = Map::new();
    for (key, state) in states {
        out.insert(key.clone(), parse_fan_state(Some(state))?);
    }
    Ok(json!({ "states": out }))
}

/// `parseFanMode`: accepts a profile name or its numeric code.
pub fn parse_fan_mode(value: &Value) -> Result<&'static str, String> {
    let error = || {
        "Unknown fan mode. Use manual=0, smart=1, max=2, off=3, high=4, medium=5, low=6 or silent=7.".to_string()
    };
    let code = match value {
        Value::String(s) => {
            let normalized = s.trim().to_lowercase();
            if !normalized.is_empty() && normalized.bytes().all(|b| b.is_ascii_digit()) {
                normalized.parse::<f64>().ok()
            } else {
                return FAN_MODES
                    .iter()
                    .find(|(n, _)| *n == normalized)
                    .map(|(n, _)| *n)
                    .ok_or_else(error);
            }
        }
        Value::Number(n) => n.as_f64(),
        _ => None,
    };
    code.and_then(|c| FAN_MODES.iter().find(|(_, m)| f64::from(*m) == c))
        .map(|(n, _)| *n)
        .ok_or_else(error)
}

/// An RPM option as commander delivers it: absent, a number, or a raw (blank) string.
#[derive(Clone, Debug)]
pub enum RpmInput {
    Missing,
    Number(f64),
    Text,
}

/// `validateFanRpm`.
pub fn validate_fan_rpm(mode: &str, rpm: RpmInput) -> Result<Option<f64>, String> {
    if mode != "manual" {
        return match rpm {
            RpmInput::Missing => Ok(None),
            _ => Err("RPM is only valid with manual fan mode".into()),
        };
    }
    let value = match rpm {
        RpmInput::Missing => {
            return Err("Manual fan mode requires an explicit RPM setting (--rpm)".into());
        }
        RpmInput::Number(v) if v.is_finite() && (0.0..=65535.0).contains(&v) => v,
        _ => return Err("Manual fan RPM must be a finite number between 0 and 65535".into()),
    };
    if value.fract() != 0.0 {
        return Err("Manual fan RPM must be an integer".into());
    }
    Ok(Some(value))
}

/// `numberInRange` from `ble/packets.ts`.
pub fn number_in_range(value: f64, name: &str, min: f64, max: f64) -> Result<f64, String> {
    if !value.is_finite() || value < min || value > max {
        return Err(format!(
            "{name} must be a finite number between {} and {}",
            js::fmt_num(min),
            js::fmt_num(max)
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_trailing_slashes() {
        assert_eq!(
            trim_trailing_slashes("http://localhost:2708/"),
            "http://localhost:2708"
        );
        assert_eq!(
            trim_trailing_slashes("http://localhost:2708///"),
            "http://localhost:2708"
        );
        assert_eq!(
            trim_trailing_slashes("http://localhost:2708"),
            "http://localhost:2708"
        );
        assert_eq!(trim_trailing_slashes(""), "");
    }

    #[test]
    fn parses_fan_modes_and_rpm() {
        assert_eq!(parse_fan_mode(&json!(" Smart ")), Ok("smart"));
        assert_eq!(parse_fan_mode(&json!("7")), Ok("silent"));
        assert!(parse_fan_mode(&json!("turbo")).is_err());
        assert_eq!(
            validate_fan_rpm("manual", RpmInput::Number(1200.0)),
            Ok(Some(1200.0))
        );
        assert!(
            validate_fan_rpm("manual", RpmInput::Missing)
                .unwrap_err()
                .contains("--rpm")
        );
        assert!(
            validate_fan_rpm("manual", RpmInput::Number(1.5))
                .unwrap_err()
                .contains("integer")
        );
        assert!(
            validate_fan_rpm("smart", RpmInput::Number(1.0))
                .unwrap_err()
                .contains("only valid")
        );
        assert!(
            validate_fan_rpm("manual", RpmInput::Text)
                .unwrap_err()
                .contains("finite number")
        );
    }

    #[test]
    fn fan_state_is_stripped_and_ordered() {
        let state = json!({
            "extra": 1, "rpmStatus": "zero-reported", "speed": 0, "mode": 1, "temperature": 30,
            "highTemperature": false,
            "supported": {"manual": false, "smart": true, "silent": false, "low": false, "medium": true,
                           "high": false, "off": false, "max": false},
        });
        let parsed = parse_fan_state(Some(&state)).unwrap();
        assert_eq!(
            js::stringify(&parsed),
            r#"{"mode":1,"speed":0,"temperature":30,"highTemperature":false,"supported":{"silent":false,"low":false,"medium":true,"high":false,"off":false,"max":false,"smart":true,"manual":false},"rpmStatus":"zero-reported"}"#
        );
    }

    #[test]
    fn state_record_adds_aliases() {
        let state = json!({"sleep": false, "intensity": 500, "mode": "effect", "effect": "fire", "observedAt": "t"});
        let record = state_record(Some(&state)).unwrap();
        assert_eq!(record["work_mode"], json!("effect"));
        assert_eq!(record["effect_type"], json!("fire"));
        assert!(state_record(Some(&json!({"sleep": false}))).is_err());
    }

    #[test]
    fn detects_plain_http_loopback_urls() {
        for loopback in [
            "http://localhost",
            "http://localhost:2708",
            "HTTP://LOCALHOST:2708/api",
            "  http://127.0.0.1:2708 ",
            "http://127.0.0.1",
            "http://[::1]",
            "http://[::1]:2708",
            "http://[0:0:0:0:0:0:0:1]:2708",
        ] {
            assert!(
                is_plain_http_loopback(loopback),
                "expected loopback for {loopback}"
            );
        }
        for non_loopback in [
            "https://localhost:2708",
            "HTTPS://127.0.0.1:2708",
            "https://[::1]:2708",
            "http://proxy.example.com",
            "http://proxy.example.com:2708",
            "http://192.168.1.50:2708",
            "http://localhost.example.com:2708",
            "http://127.0.0.1.example.com:2708",
            "http://localhost@evil.example.com:2708",
            "not-a-url",
            "",
        ] {
            assert!(
                !is_plain_http_loopback(non_loopback),
                "expected non-loopback for {non_loopback}"
            );
        }
    }
}
