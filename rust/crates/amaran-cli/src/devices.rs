//! Device lookup helpers from `cli.ts` (`findDevice`) and `cmdUtils.ts` (`isLightDevice`, ...).

use serde_json::Value;

use crate::ble_http::Device;
use crate::js;

fn first_truthy<'a>(device: &'a Device, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .map(|k| device.get(*k))
        .find(|v| js::truthy(*v))
        .flatten()
}

/// `device.device_name || device.name || device.id || device.node_id || 'Unknown'`.
pub fn display_name(device: &Device) -> String {
    first_truthy(device, &["device_name", "name", "id", "node_id"])
        .map_or_else(|| "Unknown".to_string(), |v| js::to_js_string(Some(v)))
}

pub fn node_id(device: &Device) -> Option<&str> {
    device.get("node_id").and_then(Value::as_str)
}

fn is_light_node_id(id: &str) -> bool {
    match id.split_once('-') {
        Some((a, b)) => {
            let ok = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric());
            ok(a) && ok(b)
        }
        None => false,
    }
}

/// `isLightDevice`.
pub fn is_light_device(device: &Device) -> bool {
    let device_type = device.get("device_type").and_then(Value::as_str);
    if device_type == Some("ble-group") {
        return false;
    }
    node_id(device).is_some_and(is_light_node_id)
        || device.get("backend").and_then(Value::as_str) == Some("ble")
        || device_type == Some("ble-light")
}

pub fn light_devices(devices: &[Device]) -> Vec<Device> {
    devices
        .iter()
        .filter(|d| is_light_device(d))
        .cloned()
        .collect()
}

/// `findDevice`: exact node_id/id match first, then a case-insensitive name substring.
pub fn find_device(devices: &[Device], query: &str) -> Option<Device> {
    let exact = devices.iter().find(|d| {
        d.get("node_id").and_then(Value::as_str) == Some(query)
            || d.get("id").and_then(Value::as_str) == Some(query)
    });
    if let Some(device) = exact {
        return Some(device.clone());
    }
    let q = query.to_lowercase();
    devices
        .iter()
        .find(|d| {
            let name = first_truthy(d, &["device_name", "name"])
                .map_or_else(String::new, |v| js::to_js_string(Some(v)));
            name.to_lowercase().contains(&q)
        })
        .cloned()
}

/// `getAppliedNumber`: the value of `field` if every reported state agrees on it.
pub fn applied_number(data: Option<&Value>, field: &str) -> Option<f64> {
    let Some(Value::Object(map)) = data else {
        return None;
    };
    let states: Vec<&Value> = match map.get("states") {
        Some(Value::Object(states)) => states.values().collect(),
        Some(Value::Array(states)) => states.iter().collect(),
        _ => vec![data?],
    };
    let values: Vec<Option<f64>> = states
        .iter()
        .map(|s| {
            s.as_object()
                .and_then(|o| o.get(field))
                .and_then(|v| v.as_f64().filter(|_| v.is_number()))
        })
        .collect();
    let first = (*values.first()?)?;
    (first.is_finite() && values.iter().all(|v| *v == Some(first))).then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dev(v: Value) -> Device {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn classifies_and_finds_devices() {
        let light = dev(
            json!({"node_id": "key", "device_name": "Key Light", "device_type": "ble-light", "backend": "ble"}),
        );
        let group = dev(
            json!({"node_id": "group:all", "device_name": "All", "device_type": "ble-group", "backend": "ble"}),
        );
        let desktop = dev(json!({"node_id": "400J5-F2C008", "device_name": "Desk"}));
        assert!(is_light_device(&light));
        assert!(!is_light_device(&group));
        assert!(is_light_device(&desktop));
        let all = vec![light, group, desktop];
        assert_eq!(
            display_name(&find_device(&all, "key").unwrap()),
            "Key Light"
        );
        assert_eq!(display_name(&find_device(&all, "DESK").unwrap()), "Desk");
        assert!(find_device(&all, "nope").is_none());
    }

    #[test]
    fn applied_numbers_require_agreement() {
        assert_eq!(
            applied_number(Some(&json!({"cct": 5600})), "cct"),
            Some(5600.0)
        );
        assert_eq!(
            applied_number(
                Some(&json!({"states": {"a": {"cct": 5600}, "b": {"cct": 5600}}})),
                "cct"
            ),
            Some(5600.0)
        );
        assert_eq!(
            applied_number(
                Some(&json!({"states": {"a": {"cct": 5600}, "b": {"cct": 3200}}})),
                "cct"
            ),
            None
        );
        assert_eq!(applied_number(None, "cct"), None);
    }
}
