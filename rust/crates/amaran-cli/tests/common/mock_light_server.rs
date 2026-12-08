//! Port of `src/test/MockLightServer.ts`: an in-process Amaran Desktop WebSocket server with two
//! lights, enough state to answer the CLI's getters, and a log of every command received.

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Map, Value, json};
use tokio_tungstenite::tungstenite::{Message, accept};

pub const LIGHT_1: &str = "400J5-F2C008";
pub const LIGHT_2: &str = "400J5-F2C009";

/// Replaces the reply to a command (for example with a `code: 1` error) when it returns `Some`.
/// [`NO_REPLY`] and [`CLOSE`] make the server ignore the command or close the connection.
type Override = dyn Fn(&Value) -> Option<Value> + Send + Sync;

/// An override reply that leaves the command unanswered.
pub const NO_REPLY: &str = "__no_reply__";
/// An override reply that closes the connection instead of answering.
pub const CLOSE: &str = "__close__";

#[derive(Default)]
struct Shared {
    states: HashMap<String, Map<String, Value>>,
    configs: HashMap<String, Map<String, Value>>,
    commands: Vec<Value>,
}

pub struct MockLightServer {
    pub port: u16,
    shared: Arc<Mutex<Shared>>,
}

fn devices() -> Value {
    json!([
        { "node_id": LIGHT_1, "device_name": "Test Light 1" },
        { "node_id": LIGHT_2, "device_name": "Test Light 2" },
    ])
}

fn initial_state(shared: &mut Shared) {
    for id in [LIGHT_1, LIGHT_2] {
        let state = json!({
            "sleep": false, "intensity": 0, "cct": 3200, "hue": 0, "sat": 0, "work_mode": "CCT",
        });
        let config = json!({ "product_cct_min": 2700, "product_cct_max": 6500 });
        shared
            .states
            .insert(id.into(), state.as_object().unwrap().clone());
        shared
            .configs
            .insert(id.into(), config.as_object().unwrap().clone());
    }
}

impl MockLightServer {
    pub fn start() -> Self {
        Self::with_override(|_| None)
    }

    pub fn with_override(hook: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock light server");
        let port = listener.local_addr().unwrap().port();
        let mut shared = Shared::default();
        initial_state(&mut shared);
        let shared = Arc::new(Mutex::new(shared));
        let hook: Arc<Override> = Arc::new(hook);
        let server_shared = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = server_shared.clone();
                let hook = hook.clone();
                thread::spawn(move || serve(stream, &shared, &*hook));
            }
        });
        Self { port, shared }
    }

    pub fn url(&self) -> String {
        format!("ws://127.0.0.1:{}", self.port)
    }

    pub fn state(&self, node_id: &str) -> Map<String, Value> {
        self.shared.lock().unwrap().states[node_id].clone()
    }

    pub fn set_state(&self, node_id: &str, key: &str, value: Value) {
        self.shared
            .lock()
            .unwrap()
            .states
            .get_mut(node_id)
            .unwrap()
            .insert(key.into(), value);
    }

    /// Every command received so far, in order.
    pub fn commands(&self) -> Vec<Value> {
        self.shared.lock().unwrap().commands.clone()
    }

    /// Commands other than the initialisation chain (device list, scene list, node configs).
    pub fn writes(&self) -> Vec<Value> {
        self.commands()
            .into_iter()
            .filter(|c| {
                !matches!(
                    c["type"].as_str(),
                    Some("get_device_list" | "get_scene_list" | "get_node_config")
                )
            })
            .collect()
    }
}

fn serve(stream: TcpStream, shared: &Mutex<Shared>, hook: &Override) {
    let Ok(mut socket) = accept(stream) else {
        return;
    };
    while let Ok(message) = socket.read() {
        let text = match message {
            Message::Text(text) => text.to_string(),
            Message::Close(_) => break,
            _ => continue,
        };
        let command: Value = serde_json::from_str(&text).expect("command is JSON");
        let response = hook(&command).unwrap_or_else(|| handle(shared, &command));
        if response == NO_REPLY || response == CLOSE {
            shared.lock().unwrap().commands.push(command);
            if response == CLOSE {
                let _ = socket.close(None);
                while socket.read().is_ok() {}
                break;
            }
            continue;
        }
        if socket.send(Message::text(response.to_string())).is_err() {
            break;
        }
    }
}

fn arg<'a>(command: &'a Value, key: &str) -> Option<&'a Value> {
    command.get("args").and_then(|a| a.get(key))
}

fn number(value: Option<&Value>) -> f64 {
    value.and_then(Value::as_f64).unwrap_or(0.0)
}

/// `handleCommand`.
fn handle(shared: &Mutex<Shared>, command: &Value) -> Value {
    let mut shared = shared.lock().unwrap();
    shared.commands.push(command.clone());
    let kind = command["type"].as_str().unwrap_or_default().to_string();
    let node_id = command.get("node_id").and_then(Value::as_str);

    if let Some(state) = node_id.and_then(|id| shared.states.get_mut(id)) {
        fn set(state: &mut Map<String, Value>, command: &Value, key: &str, arg_key: &str) {
            if let Some(v) = arg(command, arg_key) {
                state.insert(key.into(), v.clone());
            }
        }
        match kind.as_str() {
            "set_sleep" => set(state, command, "sleep", "sleep"),
            "set_intensity" => set(state, command, "intensity", "intensity"),
            "set_fan_mode" => set(state, command, "fan_mode", "mode"),
            "set_fan_speed" => set(state, command, "fan_speed", "speed"),
            "set_effect_speed" => set(state, command, "effect_speed", "speed"),
            "set_effect_intensity" => set(state, command, "effect_intensity", "intensity"),
            "set_cct" => {
                set(state, command, "cct", "cct");
                set(state, command, "intensity", "intensity");
                state.insert("work_mode".into(), json!("CCT"));
            }
            "set_hsi" => {
                set(state, command, "hue", "hue");
                set(state, command, "sat", "sat");
                set(state, command, "intensity", "intensity");
                state.insert("work_mode".into(), json!("HSI"));
            }
            "set_system_effect" => {
                set(state, command, "effect_type", "effect_type");
                state.insert("work_mode".into(), json!("EFFECT"));
            }
            "set_effect" => {
                set(state, command, "effect_name", "name");
                state.insert("work_mode".into(), json!("CUSTOM_EFFECT"));
            }
            "toggle_sleep" => {
                let sleep = state.get("sleep") == Some(&json!(true));
                state.insert("sleep".into(), json!(!sleep));
            }
            "increase_intensity" if arg(command, "delta").is_some_and(Value::is_number) => {
                let value = (number(state.get("intensity")) + number(arg(command, "delta")))
                    .clamp(0.0, 1000.0);
                state.insert("intensity".into(), json!(value));
            }
            "increase_cct" => {
                if arg(command, "delta").is_some_and(Value::is_number) {
                    let value = (number(state.get("cct")) + number(arg(command, "delta")))
                        .clamp(2700.0, 6500.0);
                    state.insert("cct".into(), json!(value));
                }
                set(state, command, "intensity", "intensity");
            }
            _ => {}
        }
    }

    let state = node_id.and_then(|id| shared.states.get(id)).cloned();
    let state_field = |key: &str| state.as_ref().and_then(|s| s.get(key)).cloned();
    let data = match kind.as_str() {
        "get_device_list" | "get_fixture_list" => Some(json!({ "data": devices() })),
        "get_device_info" => Some(json!({ "model": "Mock LED", "version": "1.0.0" })),
        "update_firmware" => Some(json!({ "status": "updating" })),
        "get_scene_list" | "get_group_list" => Some(json!({ "data": [] })),
        "save_scene" | "delete_scene" | "recall_scene" | "update_scene" => {
            Some(json!({ "id": "scene-123" }))
        }
        "get_preset_list" => Some(json!({ "data": { "cct": [], "color": [], "effect": [] } })),
        "recall_preset" | "set_preset" => Some(
            arg(command, "preset_id")
                .or(arg(command, "id"))
                .cloned()
                .map_or_else(|| json!({ "id": "preset-123" }), |id| json!({ "id": id })),
        ),
        "get_system_effect_list" => Some(json!({ "data": ["fire", "lightning"] })),
        "get_quickshot_list" => {
            Some(json!({ "data": [{ "id": "qs-123", "name": "Quickshot 1" }] }))
        }
        "set_quickshot" => arg(command, "quickshot_id").cloned(),
        "create_group" => Some(json!({ "id": "group-123", "name": arg(command, "name") })),
        "delete_group" => Some(json!({ "id": arg(command, "id") })),
        "add_to_group" | "remove_from_group" => Some(json!({
            "group_id": arg(command, "group_id"),
            "node_id": arg(command, "node_id"),
        })),
        "get_node_config" => {
            let mut merged = node_id
                .and_then(|id| shared.configs.get(id))
                .cloned()
                .unwrap_or_else(|| json!({ "config": "mock" }).as_object().unwrap().clone());
            for (k, v) in state.clone().unwrap_or_default() {
                merged.insert(k, v);
            }
            Some(json!({ "node_id": node_id, "data": merged }))
        }
        "get_sleep" => state.as_ref().map(|s| json!({ "sleep": s.get("sleep") })),
        "get_intensity" | "get_fan_mode" | "get_fan_speed" | "get_system_effect" | "get_effect" => {
            let key = match kind.as_str() {
                "get_intensity" => "intensity",
                "get_fan_mode" => "fan_mode",
                "get_fan_speed" => "fan_speed",
                "get_system_effect" => "effect_type",
                _ => "effect_name",
            };
            state_field(key)
        }
        "get_cct" | "get_hsi" | "get_rgb" | "get_xy" => {
            Some(Value::Object(state.clone().unwrap_or_default()))
        }
        _ => Some(json!({})),
    };
    // `JSON.stringify` drops an undefined node_id.
    let mut response = json!({ "code": 0, "message": "OK", "request": { "type": kind } });
    if let Some(node_id) = node_id {
        response["request"]["node_id"] = json!(node_id);
        response["node_id"] = json!(node_id);
    }
    if let Some(data) = data {
        response["data"] = data;
    }
    response
}
