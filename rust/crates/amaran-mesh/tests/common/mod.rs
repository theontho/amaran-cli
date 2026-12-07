#![allow(dead_code)]

use serde_json::Value;

pub fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

pub fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn s(value: &Value) -> &str {
    value.as_str().unwrap()
}

pub fn n(value: &Value) -> f64 {
    value.as_f64().unwrap()
}

/// Compares a Rust result with a TypeScript `{ok}` / `{error}` record.
pub fn check<T, F>(context: &str, actual: amaran_mesh::Result<T>, expected: &Value, to_json: F)
where
    F: FnOnce(T) -> Value,
{
    match (actual, expected.get("ok"), expected.get("error")) {
        (Ok(value), Some(ok), None) => assert_eq!(&to_json(value), ok, "{context}"),
        (Err(error), None, Some(message)) => {
            assert_eq!(error.to_string(), s(message), "{context}")
        }
        (Ok(value), _, _) => panic!("{context}: expected {expected}, got Ok({})", to_json(value)),
        (Err(error), _, _) => panic!("{context}: expected {expected}, got Err({error})"),
    }
}

/// Serializes a fixture state without its timestamp.
pub fn state_json(state: Option<amaran_mesh::FixtureState>) -> Value {
    match state {
        None => Value::Null,
        Some(state) => {
            let mut value = serde_json::to_value(state).unwrap();
            value.as_object_mut().unwrap().remove("observedAt");
            value
        }
    }
}
