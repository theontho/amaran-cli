//! MQTT + Home Assistant autodiscovery bridge for the local verified BLE daemon.
//!
//! Talks to the daemon over loopback HTTP (`/health`, `/dashboard/status`, `/lights/:key/*`),
//! so it automatically inherits verified BLE readback, circadian overrides and cooling safety.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rumqttc::{AsyncClient, Event, Incoming, LastWill, MqttOptions, QoS, Transport};
use serde_json::{Value, json};

use crate::ble_http::{BleHttp, DEFAULT_BLE_URL};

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

/// Runs the foreground MQTT bridge until Ctrl-C / SIGTERM.
pub async fn run_mqtt_bridge(opts: MqttBridgeOptions) -> Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let endpoint = BrokerEndpoint::parse(&opts.broker)?;
    let ble_url = if opts.ble_url.is_empty() {
        DEFAULT_BLE_URL.to_owned()
    } else {
        opts.ble_url.clone()
    };
    let daemon = BleHttp::connect(Some(&ble_url), opts.ble_api_key.clone())
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let health_envelope = daemon
        .get_health()
        .await
        .map_err(|e| anyhow::anyhow!(e))?
        .ok_or_else(|| anyhow::anyhow!("Daemon returned empty /health"))?;
    let health = health_envelope.get("data").unwrap_or(&health_envelope);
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
    let lights_by_key: HashMap<String, BridgeLight> =
        lights.iter().cloned().map(|l| (l.key.clone(), l)).collect();

    let prefix = opts.topic_prefix.trim_matches('/').to_owned();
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

    let (client, mut eventloop) = AsyncClient::new(mqtt_opts, 64);

    // Publish availability + Home Assistant discovery + subscribe to command topics.
    client
        .publish(&availability_topic, QoS::AtLeastOnce, true, "online")
        .await?;
    for light in &lights {
        let (disc_topic, disc_payload) = discovery_config(light, &prefix, &opts.discovery_prefix);
        client
            .publish(disc_topic, QoS::AtLeastOnce, true, disc_payload.to_string())
            .await?;
        client
            .subscribe(format!("{prefix}/{}/set", light.key), QoS::AtLeastOnce)
            .await?;
    }
    println!(
        "MQTT bridge connected to {}:{} for {} fixture(s) (prefix: {prefix}, discovery: {})",
        endpoint.host,
        endpoint.port,
        lights.len(),
        opts.discovery_prefix
    );

    let poll_interval = Duration::from_secs(opts.poll_seconds.max(2));
    let mut ticker = tokio::time::interval(poll_interval);
    let mut last_published: HashMap<String, String> = HashMap::new();

    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                let _ = client
                    .publish(&availability_topic, QoS::AtLeastOnce, true, "offline")
                    .await;
                let _ = client.disconnect().await;
                break;
            }
            _ = ticker.tick() => {
                if let Ok(Some(status)) = daemon.get_dashboard_status().await
                    && let Some(lighting) = status.get("lighting").and_then(Value::as_object)
                {
                    for (key, state) in lighting {
                        if !lights_by_key.contains_key(key) {
                            continue;
                        }
                        let payload = state_payload(state).to_string();
                        if last_published.get(key) != Some(&payload) {
                            let topic = format!("{prefix}/{key}/state");
                            if client.publish(topic, QoS::AtLeastOnce, true, payload.clone()).await.is_ok() {
                                last_published.insert(key.clone(), payload);
                            }
                        }
                    }
                }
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
                                match daemon.post_light_action(key, call.action, call.body).await {
                                    Ok(Some(verified)) => {
                                        let payload = state_payload(&verified).to_string();
                                        let _ = client
                                            .publish(
                                                format!("{prefix}/{key}/state"),
                                                QoS::AtLeastOnce,
                                                true,
                                                payload.clone(),
                                            )
                                            .await;
                                        last_published.insert(key.to_owned(), payload);
                                    }
                                    Ok(None) => {}
                                    Err(err) => eprintln!("MQTT command failed for {key}: {err}"),
                                }
                            }
                            Err(err) => eprintln!("MQTT ignored command for {key}: {err}"),
                        }
                    }
                    Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                        let _ = client
                            .publish(&availability_topic, QoS::AtLeastOnce, true, "online")
                            .await;
                        for light in &lights {
                            let _ = client
                                .subscribe(format!("{prefix}/{}/set", light.key), QoS::AtLeastOnce)
                                .await;
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("MQTT connection error: {err}; retrying...");
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                }
            }
        }
    }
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
}
