//! Helpers that reproduce the JavaScript value semantics the TypeScript CLI relied on
//! (number formatting, truthiness, `String()`, `Number()`, `parseInt`, `JSON.stringify`
//! key ordering and a close approximation of `util.inspect`), so output stays byte-compatible.

use serde_json::{Map, Value};

/// Largest integer JavaScript represents exactly.
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

/// Formats a number the way `Number.prototype.toString()` does.
pub fn fmt_num(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n.is_infinite() {
        return if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    if n == 0.0 {
        return "0".into();
    }
    let abs = n.abs();
    if (1e-6..1e21).contains(&abs) {
        return format!("{n}");
    }
    let s = format!("{n:e}");
    match s.split_once('e') {
        Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
        _ => s,
    }
}

/// Converts an `f64` to a JSON value the way `JSON.stringify` would emit it.
pub fn num(n: f64) -> Value {
    if !n.is_finite() {
        return Value::Null;
    }
    if n.fract() == 0.0 && n.abs() <= MAX_SAFE {
        // -0 serialises as 0 in JSON.stringify.
        return Value::from(n as i64);
    }
    serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
}

/// JavaScript truthiness of a (possibly missing) JSON value.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `value ?? fallback` semantics: `None` and `null` are nullish.
pub fn defined(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

/// `String(value)` for a possibly-undefined JSON value.
pub fn to_js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => fmt_num(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => to_js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// `Number(value)` for a JSON value (numeric coercion).
pub fn to_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_number(s),
        Some(Value::Array(items)) => match items.as_slice() {
            [] => 0.0,
            [one] => to_number(Some(one)),
            _ => f64::NAN,
        },
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// Returns the value as a finite-or-not number only when it is a JSON number (`typeof x === 'number'`).
pub fn as_number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

fn is_js_whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// `Number(string)`.
pub fn js_number(input: &str) -> f64 {
    let s = input.trim_matches(is_js_whitespace);
    if s.is_empty() {
        return 0.0;
    }
    let radix = |prefix: &[&str], radix: u32| -> Option<f64> {
        let body = prefix.iter().find_map(|p| s.strip_prefix(p))?;
        if body.is_empty() {
            return Some(f64::NAN);
        }
        let mut total = 0.0f64;
        for c in body.chars() {
            let digit = c.to_digit(radix)?;
            total = total * f64::from(radix) + f64::from(digit);
        }
        Some(total)
    };
    if let Some(v) = radix(&["0x", "0X"], 16) {
        return v;
    }
    if let Some(v) = radix(&["0o", "0O"], 8) {
        return v;
    }
    if let Some(v) = radix(&["0b", "0B"], 2) {
        return v;
    }
    if s.starts_with("0x") || s.starts_with("0X") || s.starts_with("0o") || s.starts_with("0b") {
        return f64::NAN;
    }
    let (sign, unsigned) = match s.as_bytes()[0] {
        b'-' => (-1.0, &s[1..]),
        b'+' => (1.0, &s[1..]),
        _ => (1.0, s),
    };
    if unsigned == "Infinity" {
        return sign * f64::INFINITY;
    }
    if !is_decimal_literal(unsigned) {
        return f64::NAN;
    }
    unsigned.parse::<f64>().map_or(f64::NAN, |v| sign * v)
}

fn is_decimal_literal(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - start;
    }
    if int_digits == 0 && frac_digits == 0 {
        return false;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == bytes.len()
}

/// `parseInt(string, 10)`.
pub fn parse_int(input: &str) -> f64 {
    let s = input.trim_start_matches(is_js_whitespace);
    let (sign, rest) = match s.as_bytes().first() {
        Some(b'-') => (-1.0, &s[1..]),
        Some(b'+') => (1.0, &s[1..]),
        _ => (1.0, s),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return f64::NAN;
    }
    digits.parse::<f64>().map_or(f64::NAN, |v| sign * v)
}

/// `Math.round`.
pub fn round(n: f64) -> f64 {
    (n + 0.5).floor()
}

fn is_array_index(key: &str) -> bool {
    if key == "0" {
        return true;
    }
    if key.is_empty() || key.starts_with('0') || !key.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    key.parse::<u64>().is_ok_and(|v| v < 4_294_967_295)
}

/// Normalises a parsed JSON value so it matches what a JavaScript round trip produces:
/// integral floats become integers and integer-like object keys move to the front in
/// ascending order (JavaScript property enumeration order).
pub fn normalize(value: Value) -> Value {
    match value {
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => num(f),
            _ => Value::Number(n),
        },
        Value::Array(items) => Value::Array(items.into_iter().map(normalize).collect()),
        Value::Object(map) => Value::Object(normalize_object(map)),
        other => other,
    }
}

pub fn normalize_object(map: Map<String, Value>) -> Map<String, Value> {
    let mut indexed: Vec<(u64, String, Value)> = Vec::new();
    let mut named: Vec<(String, Value)> = Vec::new();
    for (key, value) in map {
        let value = normalize(value);
        if is_array_index(&key) {
            indexed.push((key.parse().unwrap_or(0), key, value));
        } else {
            named.push((key, value));
        }
    }
    indexed.sort_by_key(|(index, _, _)| *index);
    indexed
        .into_iter()
        .map(|(_, key, value)| (key, value))
        .chain(named)
        .collect()
}

/// Parses JSON text into a JavaScript-normalised value.
pub fn parse_json(text: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str::<Value>(text).map(normalize)
}

/// `JSON.stringify(value, null, 2)`; `None` stands for `undefined`.
pub fn stringify_pretty(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(v) => serde_json::to_string_pretty(&normalize(v.clone()))
            .unwrap_or_else(|_| "undefined".into()),
    }
}

/// `JSON.stringify(value)` (compact).
pub fn stringify(value: &Value) -> String {
    serde_json::to_string(&normalize(value.clone())).unwrap_or_default()
}

/// `encodeURIComponent`.
pub fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn inspect_key(key: &str) -> String {
    let ident = !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if ident {
        key.to_string()
    } else {
        inspect_string(key)
    }
}

fn inspect_string(s: &str) -> String {
    let quote = if !s.contains('\'') {
        '\''
    } else if !s.contains('"') {
        '"'
    } else if !s.contains('`') {
        '`'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Approximates Node's `util.inspect` (as used by `console.log('Data:', data)`):
/// depth limit 2, single-line when short, otherwise one entry per line.
pub fn inspect(value: &Value) -> String {
    inspect_at(value, 0, 0)
}

fn inspect_at(value: &Value, depth: usize, indent: usize) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => fmt_num(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => inspect_string(s),
        Value::Array(items) => {
            if items.is_empty() {
                return "[]".into();
            }
            if depth > 2 {
                return "[Array]".into();
            }
            let parts: Vec<String> = items
                .iter()
                .map(|v| inspect_at(v, depth + 1, indent + 2))
                .collect();
            wrap("[", "]", &parts, indent)
        }
        Value::Object(map) => {
            if map.is_empty() {
                return "{}".into();
            }
            if depth > 2 {
                return "[Object]".into();
            }
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        inspect_key(k),
                        inspect_at(v, depth + 1, indent + 2)
                    )
                })
                .collect();
            wrap("{", "}", &parts, indent)
        }
    }
}

fn wrap(open: &str, close: &str, parts: &[String], indent: usize) -> String {
    // Node's isBelowBreakLength: entries + separators + indentation + brace + 10 <= 80.
    let total: usize = parts.iter().map(|p| p.chars().count()).sum::<usize>() + 2 * parts.len();
    if total + indent + open.len() + 10 <= 80 && !parts.iter().any(|p| p.contains('\n')) {
        format!("{open} {} {close}", parts.join(", "))
    } else {
        let pad = " ".repeat(indent + 2);
        format!(
            "{open}\n{pad}{}\n{}{close}",
            parts.join(&format!(",\n{pad}")),
            " ".repeat(indent)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats_numbers_like_javascript() {
        assert_eq!(fmt_num(25.0), "25");
        assert_eq!(fmt_num(7.5), "7.5");
        assert_eq!(fmt_num(-0.0), "0");
        assert_eq!(fmt_num(1e21), "1e+21");
        assert_eq!(fmt_num(1.5e-7), "1.5e-7");
        assert_eq!(fmt_num(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(fmt_num(f64::NAN), "NaN");
    }

    #[test]
    fn coerces_strings_like_number_and_parse_int() {
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number(" 12 "), 12.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("1e3"), 1000.0);
        assert_eq!(js_number(".5"), 0.5);
        assert_eq!(js_number("5."), 5.0);
        assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
        assert!(js_number("12abc").is_nan());
        assert!(js_number("e5").is_nan());
        assert_eq!(parse_int("30.5"), 30.0);
        assert_eq!(parse_int("  -12abc"), -12.0);
        assert!(parse_int("abc").is_nan());
    }

    #[test]
    fn normalizes_like_a_javascript_round_trip() {
        let value = parse_json(r#"{"b":1.0,"5":2,"a":[1.5,2.0],"2":{"10":1,"9":2}}"#).unwrap();
        assert_eq!(
            stringify(&value),
            r#"{"2":{"9":2,"10":1},"5":2,"b":1,"a":[1.5,2]}"#
        );
        assert_eq!(stringify_pretty(None), "undefined");
    }

    #[test]
    fn encodes_uri_components() {
        assert_eq!(encode_uri_component("group:work"), "group%3Awork");
        assert_eq!(encode_uri_component("a b/c~*'()"), "a%20b%2Fc~*'()");
        assert_eq!(encode_uri_component("é"), "%C3%A9");
    }

    #[test]
    fn inspects_like_node() {
        assert_eq!(
            inspect(&json!({"data": {"id": "x", "n": 1}})),
            "{ data: { id: 'x', n: 1 } }"
        );
        assert_eq!(
            inspect(&json!({"a": {"b": {"c": {"d": 1}}}})),
            "{ a: { b: { c: [Object] } } }"
        );
        assert_eq!(
            inspect(&json!({"group-id": "it's"})),
            "{ 'group-id': \"it's\" }"
        );
    }

    #[test]
    fn stringifies_values() {
        assert_eq!(to_js_string(Some(&json!([1, null, "a"]))), "1,,a");
        assert_eq!(to_js_string(None), "undefined");
        assert_eq!(to_js_string(Some(&json!({}))), "[object Object]");
        assert!(truthy(Some(&json!("x"))));
        assert!(!truthy(Some(&json!(0))));
    }
}
