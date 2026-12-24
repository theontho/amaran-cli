//! Port of `src/config.ts`: platform config path resolution, legacy fallback, zod-compatible
//! schema validation (same rules, same issue JSON) and atomic writes that preserve unknown keys.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::js;

pub const CONFIG_DIR_ENV: &str = "AMARAN_CLI_CONFIG_DIR";
pub const APP_NAME: &str = "amaran-cli";

/// The persisted CLI configuration. Known keys are typed; every other key is kept in
/// `extra` so a load/save round trip never drops settings written by newer versions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ble_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ble_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub debug: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_curve: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cct_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cct_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extend_cct_below_native: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extend_cct_above_native: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intensity_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intensity_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circadian_max_by_light: Option<Map<String, Value>>,
    /// Manual override hold duration in minutes after manual fixture changes.
    /// `None` = unset (default 30 min); `Some(Value::Null)` = no expiry; `Some(Value::Number)` = minutes.
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_field",
        skip_serializing_if = "Option::is_none"
    )]
    pub circadian_manual_override_minutes: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circadian_daemon: Option<CircadianDaemon>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_start_app: Option<bool>,
    /// A positive number or a Kelvin -> lux map.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_lux: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_lux_by_model: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_lux_by_light: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modifier_by_light: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weather: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CircadianDaemon {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<f64>,
}

fn deserialize_nullable_field<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Value::deserialize(deserializer)?))
}

impl Config {
    /// Configured manual override hold in minutes (`None` = no expiry). Defaults to 30 when omitted.
    pub fn manual_override_minutes(&self) -> Option<f64> {
        match &self.circadian_manual_override_minutes {
            None => Some(amaran_ble::controller::DEFAULT_MANUAL_OVERRIDE_MINUTES),
            Some(Value::Null) => None,
            Some(v) => v.as_f64().or(Some(
                amaran_ble::controller::DEFAULT_MANUAL_OVERRIDE_MINUTES,
            )),
        }
    }

    /// The config as the JSON object TypeScript would hold after `ConfigSchema.parse`.
    pub fn to_json(&self) -> Value {
        js::normalize(serde_json::to_value(self).unwrap_or_else(|_| json!({})))
    }

    pub fn from_validated(value: Value) -> anyhow::Result<Self> {
        Ok(serde_json::from_value(value)?)
    }
}

/// A schema failure: either zod issues (rendered exactly like `ZodError.message`) or a plain
/// error thrown from a transform.
#[derive(Debug, Clone, PartialEq)]
pub enum ValidationError {
    Issues(Vec<Value>),
    Plain(String),
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Issues(issues) => {
                let text = serde_json::to_string_pretty(&Value::Array(issues.clone()))
                    .map_err(|_| fmt::Error)?;
                f.write_str(&text)
            }
            Self::Plain(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ValidationError {}

pub fn home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(home);
    }
    #[allow(deprecated)]
    std::env::home_dir().unwrap_or_default()
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = env_nonempty(CONFIG_DIR_ENV) {
        return PathBuf::from(dir);
    }
    if cfg!(target_os = "macos") {
        return home_dir()
            .join("Library")
            .join("Application Support")
            .join(APP_NAME);
    }
    if cfg!(windows) {
        let base = env_nonempty("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"));
        return base.join(APP_NAME);
    }
    let base = env_nonempty("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join(APP_NAME)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn legacy_config_path() -> PathBuf {
    home_dir().join(".amaran-cli.json")
}

/// The file `load_config` reads: the platform config, else (without an override) the legacy file.
pub fn config_read_path() -> Option<PathBuf> {
    config_read_path_in(&config_dir(), env_nonempty(CONFIG_DIR_ENV).is_none())
}

/// The file to read in `dir`; the legacy `~/.amaran-cli.json` is only a
/// fallback when `allow_legacy` (the default directory with no override).
fn config_read_path_in(dir: &Path, allow_legacy: bool) -> Option<PathBuf> {
    let path = dir.join("config.json");
    if path.exists() {
        return Some(path);
    }
    let legacy = legacy_config_path();
    if allow_legacy && legacy.exists() {
        return Some(legacy);
    }
    None
}

/// Whether `dir` is the default config directory, where the legacy file still applies.
pub fn is_default_config_dir(dir: &Path) -> bool {
    env_nonempty(CONFIG_DIR_ENV).is_none() && dir == config_dir()
}

pub fn load_config() -> anyhow::Result<Option<Config>> {
    load_config_in(&config_dir())
}

/// Loads `config.json` from `dir` (the legacy file only for the default directory).
pub fn load_config_in(dir: &Path) -> anyhow::Result<Option<Config>> {
    let Some(path) = config_read_path_in(dir, is_default_config_dir(dir)) else {
        return Ok(None);
    };
    let fail =
        |detail: String| anyhow::anyhow!("Failed to load config from {}: {detail}", path.display());
    let text = std::fs::read_to_string(&path).map_err(|e| fail(e.to_string()))?;
    let raw: Value = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    let validated = validate(&raw).map_err(|e| fail(e.to_string()))?;
    Config::from_validated(validated)
        .map(Some)
        .map_err(|e| fail(e.to_string()))
}

pub fn save_config(config: &Config) -> anyhow::Result<()> {
    save_config_in(&config_dir(), config)
}

/// Atomically writes `config.json` in `dir`.
pub fn save_config_in(dir: &Path, config: &Config) -> anyhow::Result<()> {
    let path = dir.join("config.json");
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    create_private_dir(&dir)?;
    let validated = validate(&config.to_json())?;
    let text = format!("{}\n", js::stringify_pretty(Some(&validated)));
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let temp = dir.join(format!(".config.{}.{millis}.tmp", std::process::id()));
    let result =
        write_private_file(&temp, text.as_bytes()).and_then(|()| std::fs::rename(&temp, &path));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.flush()
}

// ---------------------------------------------------------------------------------------------
// zod-compatible validation of ConfigSchema
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Valid,
    Dirty,
    Aborted,
}

type Outcome = (Status, Value);
type Path_ = Vec<Value>;

#[derive(Default)]
struct Ctx {
    issues: Vec<Value>,
}

fn parsed_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn path_with(path: &[Value], key: &str) -> Path_ {
    let mut p = path.to_vec();
    p.push(Value::String(key.to_string()));
    p
}

enum NumCheck {
    Int,
    Min(f64, bool),
    Max(f64),
}

impl Ctx {
    fn type_issue(&mut self, expected: &str, received: &str, path: &[Value]) -> Outcome {
        let message = if received == "undefined" {
            "Required".to_string()
        } else {
            format!("Expected {expected}, received {received}")
        };
        self.issues.push(json!({
            "code": "invalid_type",
            "expected": expected,
            "received": received,
            "path": path,
            "message": message,
        }));
        (Status::Aborted, Value::Null)
    }

    fn number(&mut self, value: &Value, path: &[Value], checks: &[NumCheck]) -> Outcome {
        let Some(n) = value.as_f64().filter(|_| value.is_number()) else {
            return self.type_issue("number", parsed_type(value), path);
        };
        let mut status = Status::Valid;
        for check in checks {
            let issue = match *check {
                NumCheck::Int if n.fract() != 0.0 => Some(json!({
                    "code": "invalid_type",
                    "expected": "integer",
                    "received": "float",
                    "message": "Expected integer, received float",
                    "path": path,
                })),
                NumCheck::Min(min, inclusive)
                    if (inclusive && n < min) || (!inclusive && n <= min) =>
                {
                    let message = if inclusive {
                        format!(
                            "Number must be greater than or equal to {}",
                            js::fmt_num(min)
                        )
                    } else {
                        format!("Number must be greater than {}", js::fmt_num(min))
                    };
                    Some(json!({
                        "code": "too_small",
                        "minimum": js::num(min),
                        "type": "number",
                        "inclusive": inclusive,
                        "exact": false,
                        "message": message,
                        "path": path,
                    }))
                }
                NumCheck::Max(max) if n > max => Some(json!({
                    "code": "too_big",
                    "maximum": js::num(max),
                    "type": "number",
                    "inclusive": true,
                    "exact": false,
                    "message": format!("Number must be less than or equal to {}", js::fmt_num(max)),
                    "path": path,
                })),
                _ => None,
            };
            if let Some(issue) = issue {
                self.issues.push(issue);
                status = Status::Dirty;
            }
        }
        (status, value.clone())
    }

    fn boolean(&mut self, value: &Value, path: &[Value]) -> Outcome {
        match value {
            Value::Bool(_) => (Status::Valid, value.clone()),
            other => self.type_issue("boolean", parsed_type(other), path),
        }
    }

    fn string(&mut self, value: &Value, path: &[Value]) -> Outcome {
        match value {
            Value::String(_) => (Status::Valid, value.clone()),
            other => self.type_issue("string", parsed_type(other), path),
        }
    }

    /// `z.string().trim().min(1)`.
    fn trimmed(&mut self, value: &Value, path: &[Value]) -> Outcome {
        let Value::String(s) = value else {
            return self.type_issue("string", parsed_type(value), path);
        };
        let trimmed = s
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
            .to_string();
        if trimmed.is_empty() {
            self.issues.push(json!({
                "code": "too_small",
                "minimum": 1,
                "type": "string",
                "inclusive": true,
                "exact": false,
                "message": "String must contain at least 1 character(s)",
                "path": path,
            }));
            return (Status::Dirty, Value::String(trimmed));
        }
        (Status::Valid, Value::String(trimmed))
    }

    fn backend(&mut self, value: &Value, path: &[Value]) -> Outcome {
        const OPTIONS: [&str; 3] = ["ble", "desktop", "websocket"];
        let joined = "'ble' | 'desktop' | 'websocket'";
        let Value::String(s) = value else {
            return self.type_issue(joined, parsed_type(value), path);
        };
        if OPTIONS.contains(&s.as_str()) {
            return (Status::Valid, value.clone());
        }
        self.issues.push(json!({
            "received": s,
            "code": "invalid_enum_value",
            "options": OPTIONS,
            "path": path,
            "message": format!("Invalid enum value. Expected {joined}, received '{s}'"),
        }));
        (Status::Aborted, Value::Null)
    }

    /// `MaxLuxCalibrationSchema`: a positive number, or a record of positive numbers whose keys
    /// are normalised through `String(Number(key))`.
    fn max_lux(&mut self, value: &Value, path: &[Value]) -> Result<Outcome, ValidationError> {
        let mut number_ctx = Ctx::default();
        let number = number_ctx.number(value, path, &[NumCheck::Min(0.0, false)]);
        if number.0 == Status::Valid {
            return Ok(number);
        }
        let mut record_ctx = Ctx::default();
        let record = record_ctx.positive_record(value, path);
        let record = match record {
            (Status::Valid, Value::Object(map)) => {
                let mut normalized = Map::new();
                for (key, entry) in map {
                    let kelvin = js::js_number(&key);
                    if !kelvin.is_finite() {
                        return Err(ValidationError::Plain(format!(
                            "Invalid maxLux color temperature: {key}"
                        )));
                    }
                    normalized.insert(js::fmt_num(kelvin), entry);
                }
                return Ok((Status::Valid, Value::Object(normalized)));
            }
            other => other,
        };
        if number.0 == Status::Dirty {
            self.issues.extend(number_ctx.issues);
            return Ok(number);
        }
        if record.0 == Status::Dirty {
            self.issues.extend(record_ctx.issues);
            return Ok(record);
        }
        self.issues.push(json!({
            "code": "invalid_union",
            "unionErrors": [
                { "issues": number_ctx.issues, "name": "ZodError" },
                { "issues": record_ctx.issues, "name": "ZodError" },
            ],
            "path": path,
            "message": "Invalid input",
        }));
        Ok((Status::Aborted, Value::Null))
    }

    /// `z.record(z.string(), z.number().positive())`.
    fn positive_record(&mut self, value: &Value, path: &[Value]) -> Outcome {
        let Value::Object(map) = value else {
            return self.type_issue("object", parsed_type(value), path);
        };
        let mut status = Status::Valid;
        let mut out = Map::new();
        for (key, entry) in map {
            let (value_status, value_out) =
                self.number(entry, &path_with(path, key), &[NumCheck::Min(0.0, false)]);
            status = status.max(value_status);
            out.insert(key.clone(), value_out);
        }
        if status == Status::Aborted {
            return (Status::Aborted, Value::Null);
        }
        (status, Value::Object(out))
    }

    fn circadian_max_by_light(&mut self, value: &Value, path: &[Value]) -> Outcome {
        let Value::Object(map) = value else {
            return self.type_issue("object", parsed_type(value), path);
        };
        let mut status = Status::Valid;
        let mut out = Map::new();
        for (key, entry) in map {
            let entry_path = path_with(path, key);
            let (key_status, key_out) = self.trimmed(&Value::String(key.clone()), &entry_path);
            let (value_status, value_out) = self.number(
                entry,
                &entry_path,
                &[
                    NumCheck::Int,
                    NumCheck::Min(0.0, true),
                    NumCheck::Max(100.0),
                ],
            );
            status = status.max(key_status).max(value_status);
            if let Value::String(k) = key_out {
                out.insert(k, value_out);
            }
        }
        if status == Status::Aborted {
            return (Status::Aborted, Value::Null);
        }
        (status, Value::Object(out))
    }

    fn unrecognized(&mut self, map: &Map<String, Value>, known: &[&str], path: &[Value]) -> Status {
        let keys: Vec<&String> = map
            .keys()
            .filter(|k| !known.contains(&k.as_str()))
            .collect();
        if keys.is_empty() {
            return Status::Valid;
        }
        let listed = keys
            .iter()
            .map(|k| format!("'{k}'"))
            .collect::<Vec<_>>()
            .join(", ");
        self.issues.push(json!({
            "code": "unrecognized_keys",
            "keys": keys,
            "path": path,
            "message": format!("Unrecognized key(s) in object: {listed}"),
        }));
        Status::Dirty
    }

    fn circadian_daemon(&mut self, value: &Value, path: &[Value]) -> Outcome {
        let Value::Object(map) = value else {
            return self.type_issue("object", parsed_type(value), path);
        };
        let mut out = Map::new();
        let enabled = match map.get("enabled") {
            None => self.type_issue("boolean", "undefined", &path_with(path, "enabled")),
            Some(v) => self.boolean(v, &path_with(path, "enabled")),
        };
        out.insert("enabled".into(), enabled.1);
        let mut status = enabled.0;
        if let Some(v) = map.get("intervalSeconds") {
            let interval = self.number(
                v,
                &path_with(path, "intervalSeconds"),
                &[
                    NumCheck::Int,
                    NumCheck::Min(10.0, true),
                    NumCheck::Max(86400.0),
                ],
            );
            status = status.max(interval.0);
            out.insert("intervalSeconds".into(), interval.1);
        }
        status = status.max(self.unrecognized(map, &["enabled", "intervalSeconds"], path));
        if status == Status::Aborted {
            return (Status::Aborted, Value::Null);
        }
        (status, Value::Object(out))
    }

    fn max_lux_by_model(
        &mut self,
        value: &Value,
        path: &[Value],
    ) -> Result<Outcome, ValidationError> {
        const MODELS: [&str; 4] = ["200x", "200x-s", "150c", "ray-120c"];
        let Value::Object(map) = value else {
            return Ok(self.type_issue("object", parsed_type(value), path));
        };
        let mut out = Map::new();
        let mut status = Status::Valid;
        for model in MODELS {
            if let Some(v) = map.get(model) {
                let (s, v) = self.max_lux(v, &path_with(path, model))?;
                status = status.max(s);
                out.insert(model.into(), v);
            }
        }
        status = status.max(self.unrecognized(map, &MODELS, path));
        if status == Status::Aborted {
            return Ok((Status::Aborted, Value::Null));
        }
        Ok((status, Value::Object(out)))
    }
    fn max_lux_by_light(
        &mut self,
        value: &Value,
        path: &Path_,
    ) -> Result<(Status, Value), ValidationError> {
        let Value::Object(map) = value else {
            self.type_issue("object", parsed_type(value), path);
            return Ok((Status::Aborted, Value::Null));
        };
        let mut status = Status::Valid;
        let mut out = Map::new();
        for (key, entry) in map {
            let p = path_with(path, key);
            let (ks, kv) = self.trimmed(&Value::String(key.clone()), &p);
            let (s, v) = self.max_lux(entry, &p)?;
            status = status.max(ks).max(s);
            if let Value::String(k) = kv {
                out.insert(k, v);
            }
        }
        if status == Status::Aborted {
            return Ok((Status::Aborted, Value::Null));
        }
        Ok((status, Value::Object(out)))
    }

    fn modifier_by_light(&mut self, value: &Value, path: &Path_) -> (Status, Value) {
        let Value::Object(map) = value else {
            self.type_issue("object", parsed_type(value), path);
            return (Status::Aborted, Value::Null);
        };
        let mut status = Status::Valid;
        let mut out = Map::new();
        for (key, entry) in map {
            let p = path_with(path, key);
            let (ks, kv) = self.trimmed(&Value::String(key.clone()), &p);
            let (s, v) = self.trimmed(entry, &p);
            status = status.max(ks).max(s);
            if let Value::String(k) = kv {
                out.insert(k, v);
            }
        }
        if status == Status::Aborted {
            return (Status::Aborted, Value::Null);
        }
        (status, Value::Object(out))
    }
}

const KNOWN_KEYS: [&str; 24] = [
    "backend",
    "wsUrl",
    "bleUrl",
    "bleApiKey",
    "clientId",
    "debug",
    "latitude",
    "longitude",
    "defaultCurve",
    "cctMin",
    "cctMax",
    "extendCctBelowNative",
    "extendCctAboveNative",
    "intensityMin",
    "intensityMax",
    "circadianMaxByLight",
    "circadianManualOverrideMinutes",
    "circadianDaemon",
    "autoStartApp",
    "maxLux",
    "maxLuxByModel",
    "maxLuxByLight",
    "modifierByLight",
    "weather",
];

/// `ConfigSchema.parse`: returns the transformed config (schema key order, trimmed strings,
/// normalised maxLux keys, unknown keys passed through) or the same issues zod reports.
pub fn validate(input: &Value) -> Result<Value, ValidationError> {
    let mut ctx = Ctx::default();
    let root: Path_ = Vec::new();
    let Value::Object(map) = input else {
        ctx.type_issue("object", parsed_type(input), &root);
        return Err(ValidationError::Issues(ctx.issues));
    };
    let mut out = Map::new();
    let mut status = Status::Valid;
    for key in KNOWN_KEYS {
        let Some(value) = map.get(key) else { continue };
        let path = path_with(&root, key);
        let (s, v) = match key {
            "backend" => ctx.backend(value, &path),
            "wsUrl" | "bleUrl" | "clientId" | "defaultCurve" => ctx.trimmed(value, &path),
            "bleApiKey" => ctx.string(value, &path),
            "debug"
            | "extendCctBelowNative"
            | "extendCctAboveNative"
            | "autoStartApp"
            | "weather" => ctx.boolean(value, &path),
            "latitude" => ctx.number(
                value,
                &path,
                &[NumCheck::Min(-90.0, true), NumCheck::Max(90.0)],
            ),
            "longitude" => ctx.number(
                value,
                &path,
                &[NumCheck::Min(-180.0, true), NumCheck::Max(180.0)],
            ),
            "cctMin" | "cctMax" => ctx.number(
                value,
                &path,
                &[NumCheck::Min(1000.0, true), NumCheck::Max(20000.0)],
            ),
            "intensityMin" | "intensityMax" => ctx.number(
                value,
                &path,
                &[NumCheck::Min(0.0, true), NumCheck::Max(100.0)],
            ),
            "circadianMaxByLight" => ctx.circadian_max_by_light(value, &path),
            "circadianManualOverrideMinutes" => {
                if value.is_null() {
                    (Status::Valid, Value::Null)
                } else {
                    ctx.number(
                        value,
                        &path,
                        &[
                            NumCheck::Min(0.0, true),
                            NumCheck::Max(amaran_ble::controller::MAX_OVERRIDE_MINUTES),
                        ],
                    )
                }
            }
            "circadianDaemon" => ctx.circadian_daemon(value, &path),
            "maxLux" => ctx.max_lux(value, &path)?,
            "maxLuxByModel" => ctx.max_lux_by_model(value, &path)?,
            "maxLuxByLight" => ctx.max_lux_by_light(value, &path)?,
            "modifierByLight" => ctx.modifier_by_light(value, &path),
            _ => (Status::Valid, value.clone()),
        };
        status = status.max(s);
        out.insert(key.to_string(), v);
    }
    for (key, value) in map {
        if !KNOWN_KEYS.contains(&key.as_str()) {
            out.insert(key.clone(), value.clone());
        }
    }
    if status != Status::Aborted {
        let num = |k: &str| out.get(k).and_then(Value::as_f64);
        if let (Some(min), Some(max)) = (num("cctMin"), num("cctMax"))
            && min > max
        {
            ctx.issues.push(json!({"code": "custom", "path": ["cctMin"], "message": "cctMin must be <= cctMax"}));
        }
        if let (Some(min), Some(max)) = (num("intensityMin"), num("intensityMax"))
            && min > max
        {
            ctx.issues.push(json!({
                "code": "custom",
                "path": ["intensityMin"],
                "message": "intensityMin must be <= intensityMax",
            }));
        }
    }
    if !ctx.issues.is_empty() {
        return Err(ValidationError::Issues(ctx.issues));
    }
    Ok(js::normalize(Value::Object(out)))
}

// ---------------------------------------------------------------------------------------------
// Helpers shared with the `config` command (ports of parseUtils / mathUtil / privacyUtil).
// ---------------------------------------------------------------------------------------------

pub const VALID_CURVES: [&str; 10] = [
    "hann",
    "wider-middle-small",
    "wider-middle-medium",
    "wider-middle-large",
    "cie-daylight",
    "sun-altitude",
    "perez-daylight",
    "physics",
    "blackbody",
    "hazy",
];

pub const DEFAULT_CURVE: &str = "cie-daylight";

pub fn curve_help_text() -> String {
    format!("Curve type ({})", VALID_CURVES.join(", "))
}

/// `parseCurveType`: accepts the curve names (case-insensitive) plus the `wider-middle` alias.
pub fn parse_curve_type(curve: &str) -> Result<(), String> {
    let normalized = curve.to_lowercase();
    if VALID_CURVES.contains(&normalized.as_str()) || normalized == "wider-middle" {
        Ok(())
    } else {
        Err(format!(
            "Invalid curve type. Use one of: {}",
            VALID_CURVES.join(", ")
        ))
    }
}

/// `parseMaxLuxMap`.
pub fn parse_max_lux_map(input: &str) -> Option<Map<String, Value>> {
    if input.is_empty() || !input.contains(':') {
        return None;
    }
    let mut map = Map::new();
    for pair in input.split(',') {
        let parts: Vec<&str> = pair.split(':').collect();
        if parts.len() != 2 {
            return None;
        }
        let cct = js::parse_int(parts[0].trim());
        let lux = parse_float(parts[1].trim());
        if cct.is_nan() || lux.is_nan() || cct <= 0.0 || lux <= 0.0 {
            return None;
        }
        map.insert(js::fmt_num(cct), js::num(lux));
    }
    if map.is_empty() {
        None
    } else {
        Some(js::normalize_object(map))
    }
}

/// `parseFloat`: the longest decimal prefix (or `Infinity`).
fn parse_float(input: &str) -> f64 {
    let s = input.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let bytes = s.as_bytes();
    let mut i = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    if s[i..].starts_with("Infinity") {
        return if bytes[0] == b'-' {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    let mut mantissa = digits(&mut i);
    if i < bytes.len() && bytes[i] == b'.' {
        let mut j = i + 1;
        let frac = digits(&mut j);
        if mantissa > 0 || frac > 0 {
            i = j;
            mantissa += frac;
        }
    }
    if mantissa == 0 {
        return f64::NAN;
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let mut j = i + 1;
        if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
            j += 1;
        }
        if digits(&mut j) > 0 {
            i = j;
        }
    }
    s[..i].parse::<f64>().unwrap_or(f64::NAN)
}

/// `formatCoordinate`.
pub fn format_coordinate(coord: f64, privacy_off: bool) -> String {
    if privacy_off {
        format!("{coord:.4}")
    } else {
        format!("{}.XXXX", js::fmt_num(js::round(coord)))
    }
}

/// `parseStrictNumber`.
pub fn parse_strict_number(value: &str, label: &str) -> Result<f64, String> {
    let trimmed = value.trim();
    let b = trimmed.strip_prefix('-').unwrap_or(trimmed);
    let ok = if let Some((int, frac)) = b.split_once('.') {
        int.bytes().all(|c| c.is_ascii_digit())
            && !frac.is_empty()
            && frac.bytes().all(|c| c.is_ascii_digit())
    } else {
        !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit())
    };
    if !ok {
        return Err(format!("{label} must be a number"));
    }
    Ok(js::js_number(trimmed))
}

/// `parseStrictInteger`.
pub fn parse_strict_integer(value: &str, label: &str) -> Result<f64, String> {
    let trimmed = value.trim();
    let b = trimmed.strip_prefix('-').unwrap_or(trimmed);
    if b.is_empty() || !b.bytes().all(|c| c.is_ascii_digit()) {
        return Err(format!("{label} must be an integer"));
    }
    Ok(js::js_number(trimmed))
}

/// `parseBooleanString`.
pub fn parse_boolean_string(value: &str, label: &str) -> Result<bool, String> {
    match value.trim().to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("{label} must be true or false")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issues(value: Value) -> String {
        validate(&value).unwrap_err().to_string()
    }

    #[test]
    fn matches_zod_messages() {
        let out = issues(json!({"latitude": 200}));
        assert!(out.contains("\"code\": \"too_big\""));
        assert!(out.contains("Number must be less than or equal to 90"));
        let out = issues(json!({"backend": "foo"}));
        assert!(out.contains(
            "Invalid enum value. Expected 'ble' | 'desktop' | 'websocket', received 'foo'"
        ));
        let out = issues(json!({"circadianDaemon": {"intervalSeconds": 5.5}}));
        assert!(out.contains("\"message\": \"Required\""));
        assert!(out.contains("Expected integer, received float"));
        assert!(out.contains("Number must be greater than or equal to 10"));
        let out = issues(json!({"maxLux": "x"}));
        assert!(out.contains("invalid_union"));
        assert_eq!(
            validate(&json!({"maxLux": {"abc": 5}})).unwrap_err(),
            ValidationError::Plain("Invalid maxLux color temperature: abc".into())
        );
        let out = issues(json!({"cctMin": 3000, "cctMax": 2000}));
        assert!(out.contains("cctMin must be <= cctMax"));
        let out = issues(json!([]));
        assert!(out.contains("Expected object, received array"));
    }

    #[test]
    fn exact_issue_json_for_a_type_error() {
        let expected = "[\n  {\n    \"code\": \"invalid_type\",\n    \"expected\": \"number\",\n    \"received\": \"string\",\n    \"path\": [\n      \"latitude\"\n    ],\n    \"message\": \"Expected number, received string\"\n  }\n]";
        assert_eq!(issues(json!({"latitude": "x"})), expected);
    }

    #[test]
    fn transforms_and_orders_like_zod() {
        let input: Value = serde_json::from_str(
            r#"{"zzz":1,"5":2,"latitude":5,"wsUrl":" a ","maxLux":{"02700":5,"100":3," ":2}}"#,
        )
        .unwrap();
        let out = validate(&input).unwrap();
        assert_eq!(
            js::stringify(&out),
            r#"{"5":2,"wsUrl":"a","latitude":5,"maxLux":{"0":2,"100":3,"2700":5},"zzz":1}"#
        );
    }

    #[test]
    fn parses_max_lux_maps() {
        let map = parse_max_lux_map("5600:10000,2700:8000.5").unwrap();
        assert_eq!(
            js::stringify(&Value::Object(map)),
            r#"{"2700":8000.5,"5600":10000}"#
        );
        assert!(parse_max_lux_map("2700").is_none());
        assert!(parse_max_lux_map("2700:0").is_none());
        assert!(parse_max_lux_map("a:1").is_none());
    }

    #[test]
    fn strict_parsers() {
        assert_eq!(parse_strict_number("-1.5", "x"), Ok(-1.5));
        assert!(parse_strict_number("1.", "x").is_err());
        assert_eq!(parse_strict_number(".5", "x"), Ok(0.5));
        assert!(parse_strict_integer("12.5", "Circadian service max").is_err());
        assert_eq!(format_coordinate(37.7749, false), "38.XXXX");
        assert_eq!(format_coordinate(-122.5, false), "-122.XXXX");
        assert_eq!(format_coordinate(37.7749, true), "37.7749");
    }
}
