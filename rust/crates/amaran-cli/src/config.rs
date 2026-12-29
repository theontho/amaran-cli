//! Port of `src/config.ts`: platform config path resolution, legacy fallback, zod-compatible
//! schema validation (same rules, same issue JSON) and atomic writes that preserve unknown keys.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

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

fn try_home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(home));
    }
    #[allow(deprecated)]
    std::env::home_dir().filter(|p| !p.as_os_str().is_empty())
}

pub fn home_dir() -> PathBuf {
    try_home_dir().unwrap_or_default()
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = env_nonempty(CONFIG_DIR_ENV) {
        return PathBuf::from(dir);
    }
    if cfg!(target_os = "macos") {
        return try_home_dir().map_or_else(
            || std::env::temp_dir().join(APP_NAME),
            |home| {
                home.join("Library")
                    .join("Application Support")
                    .join(APP_NAME)
            },
        );
    }
    if cfg!(windows) {
        if let Some(appdata) = env_nonempty("APPDATA") {
            return PathBuf::from(appdata).join(APP_NAME);
        }
        return try_home_dir().map_or_else(
            || std::env::temp_dir().join(APP_NAME),
            |home| home.join("AppData").join("Roaming").join(APP_NAME),
        );
    }
    if let Some(xdg) = env_nonempty("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join(APP_NAME);
    }
    try_home_dir().map_or_else(
        || std::env::temp_dir().join(APP_NAME),
        |home| home.join(".config").join(APP_NAME),
    )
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
    if allow_legacy && let Some(home) = try_home_dir() {
        let legacy = home.join(".amaran-cli.json");
        if legacy.exists() {
            return Some(legacy);
        }
    }
    None
}

/// Whether `dir` is the default config directory, where the legacy file still applies.
pub fn is_default_config_dir(dir: &Path) -> bool {
    env_nonempty(CONFIG_DIR_ENV).is_none() && dir == config_dir()
}

const CONFIG_CACHE_MAX: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConfigFileStamp {
    modified: Option<SystemTime>,
    ctime: i64,
    ctime_nsec: i64,
    len: u64,
    ino: u64,
}

struct CachedConfigEntry {
    path: PathBuf,
    stamp: ConfigFileStamp,
    config: Arc<Config>,
}

fn config_cache() -> &'static Mutex<Vec<CachedConfigEntry>> {
    static CACHE: OnceLock<Mutex<Vec<CachedConfigEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Clears the in-process config file cache.
pub fn invalidate_config_cache() {
    config_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn invalidate_config_cache_path(path: &Path) {
    let mut cache = config_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|entry| entry.path != path);
}

fn config_file_stamp(path: &Path) -> Option<(ConfigFileStamp, bool)> {
    // Matches `Path::exists()` (`std::fs::metadata(path).is_ok()`), so non-existent files
    // and non-directory parent paths (`ENOTDIR`) return `None` identically.
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok();
    let racy = match modified {
        Some(mtime) => {
            let subsec = mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let window_ms: u128 = if subsec == 0 { 1100 } else { 25 };
            match SystemTime::now().duration_since(mtime) {
                Ok(elapsed) => elapsed.as_millis() < window_ms,
                Err(_) => true,
            }
        }
        None => true,
    };
    #[cfg(unix)]
    let (ino, ctime, ctime_nsec) = {
        use std::os::unix::fs::MetadataExt;
        (meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let (ino, ctime, ctime_nsec) = (0u64, 0i64, 0i64);
    Some((
        ConfigFileStamp {
            modified,
            ctime,
            ctime_nsec,
            len: meta.len(),
            ino,
        },
        racy,
    ))
}

fn config_read_target_with_legacy(
    dir: &Path,
    legacy: Option<&Path>,
) -> Option<(PathBuf, ConfigFileStamp, bool)> {
    let path = dir.join("config.json");
    if let Some((stamp, racy)) = config_file_stamp(&path) {
        return Some((path, stamp, racy));
    }
    invalidate_config_cache_path(&path);
    if let Some(legacy_path) = legacy {
        if let Some((stamp, racy)) = config_file_stamp(legacy_path) {
            return Some((legacy_path.to_path_buf(), stamp, racy));
        }
        invalidate_config_cache_path(legacy_path);
    }
    None
}

pub fn load_config_shared() -> anyhow::Result<Option<Arc<Config>>> {
    load_config_shared_in(&config_dir())
}

/// Loads `config.json` from `dir` (the legacy file only for the default directory) as a shared
/// `Arc<Config>` backed by a bounded `(path, ino, mtime, len)` cache with racy-mtime protection.
pub fn load_config_shared_in(dir: &Path) -> anyhow::Result<Option<Arc<Config>>> {
    let legacy = is_default_config_dir(dir)
        .then(try_home_dir)
        .flatten()
        .map(|home| home.join(".amaran-cli.json"));
    load_config_shared_with_legacy(dir, legacy.as_deref())
}

fn load_config_shared_with_legacy(
    dir: &Path,
    legacy: Option<&Path>,
) -> anyhow::Result<Option<Arc<Config>>> {
    let Some((path, stamp, racy)) = config_read_target_with_legacy(dir, legacy) else {
        return Ok(None);
    };
    if !racy {
        let mut cache = config_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = cache
            .iter()
            .position(|entry| entry.path == path && entry.stamp == stamp)
        {
            let entry = cache.remove(pos);
            let config = Arc::clone(&entry.config);
            cache.push(entry);
            return Ok(Some(config));
        }
    }
    let fail = |detail: String| {
        invalidate_config_cache_path(&path);
        anyhow::anyhow!("Failed to load config from {}: {detail}", path.display())
    };
    let text = std::fs::read_to_string(&path).map_err(|e| fail(e.to_string()))?;
    let raw: Value = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    let validated = validate(&raw).map_err(|e| fail(e.to_string()))?;
    let config = Arc::new(Config::from_validated(validated).map_err(|e| fail(e.to_string()))?);
    if !racy {
        let mut cache = config_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.retain(|entry| entry.path != path);
        if cache.len() >= CONFIG_CACHE_MAX {
            cache.remove(0);
        }
        cache.push(CachedConfigEntry {
            path,
            stamp,
            config: Arc::clone(&config),
        });
    } else {
        invalidate_config_cache_path(&path);
    }
    Ok(Some(config))
}

pub fn load_config() -> anyhow::Result<Option<Config>> {
    load_config_shared().map(|opt| opt.map(|arc| (*arc).clone()))
}

/// Loads `config.json` from `dir` (the legacy file only for the default directory).
pub fn load_config_in(dir: &Path) -> anyhow::Result<Option<Config>> {
    load_config_shared_in(dir).map(|opt| opt.map(|arc| (*arc).clone()))
}

pub fn save_config(config: &Config) -> anyhow::Result<()> {
    save_config_in(&config_dir(), config)
}

/// Atomically writes `config.json` in `dir`.
pub fn save_config_in(dir: &Path, config: &Config) -> anyhow::Result<()> {
    static NEXT_TEMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = dir.join("config.json");
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    create_private_dir(&dir)?;
    let validated = validate(&config.to_json())?;
    let text = format!("{}\n", js::stringify_pretty(Some(&validated)));
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = NEXT_TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = dir.join(format!(".config.{}.{millis}.{seq}.tmp", std::process::id()));
    let result =
        write_private_file(&temp, text.as_bytes()).and_then(|()| std::fs::rename(&temp, &path));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    invalidate_config_cache_path(&path);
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
    options.write(true).create_new(true);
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

pub(crate) fn parsed_type(value: &Value) -> &'static str {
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

pub(crate) enum NumCheck {
    Int,
    Min(f64, bool),
    Max(f64),
}

pub(crate) fn zod_type_issue(expected: &str, received: &str, path: &[Value]) -> Value {
    let message = if received == "undefined" {
        "Required".to_string()
    } else {
        format!("Expected {expected}, received {received}")
    };
    json!({
        "code": "invalid_type",
        "expected": expected,
        "received": received,
        "path": path,
        "message": message,
    })
}

pub(crate) fn number_issues(
    value: Option<&Value>,
    path: &[Value],
    checks: &[NumCheck],
    issues: &mut Vec<Value>,
) -> Option<f64> {
    let Some(n) = value.and_then(Value::as_f64) else {
        let received = value.map_or("undefined", parsed_type);
        issues.push(zod_type_issue("number", received, path));
        return None;
    };
    let before = issues.len();
    for check in checks {
        let issue = match *check {
            NumCheck::Int if n.fract() != 0.0 => Some(json!({
                "code": "invalid_type",
                "expected": "integer",
                "received": "float",
                "message": "Expected integer, received float",
                "path": path,
            })),
            NumCheck::Min(min, inclusive) if (inclusive && n < min) || (!inclusive && n <= min) => {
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
            issues.push(issue);
        }
    }
    (issues.len() == before).then_some(n)
}

impl Ctx {
    fn type_issue(&mut self, expected: &str, received: &str, path: &[Value]) -> Outcome {
        self.issues.push(zod_type_issue(expected, received, path));
        (Status::Aborted, Value::Null)
    }

    fn number(&mut self, value: &Value, path: &[Value], checks: &[NumCheck]) -> Outcome {
        if value.as_f64().is_none() {
            return self.type_issue("number", parsed_type(value), path);
        }
        let before = self.issues.len();
        number_issues(Some(value), path, checks, &mut self.issues);
        let status = if self.issues.len() == before {
            Status::Valid
        } else {
            Status::Dirty
        };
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
        match value {
            Value::Number(n) => {
                if n.as_f64().is_some_and(|f| f > 0.0) {
                    return Ok((Status::Valid, value.clone()));
                }
                let mut number_ctx = Ctx::default();
                let number = number_ctx.number(value, path, &[NumCheck::Min(0.0, false)]);
                if number.0 == Status::Dirty {
                    self.issues.extend(number_ctx.issues);
                    return Ok(number);
                }
                let mut record_ctx = Ctx::default();
                record_ctx.type_issue("object", "number", path);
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
            Value::Object(map) => {
                if map
                    .values()
                    .all(|entry| entry.as_f64().is_some_and(|f| f > 0.0))
                {
                    let mut normalized = Map::with_capacity(map.len());
                    for (key, entry) in map {
                        let kelvin = js::js_number(key);
                        if !kelvin.is_finite() {
                            return Err(ValidationError::Plain(format!(
                                "Invalid maxLux color temperature: {key}"
                            )));
                        }
                        normalized.insert(js::fmt_num(kelvin), entry.clone());
                    }
                    return Ok((Status::Valid, Value::Object(normalized)));
                }
                let mut record_ctx = Ctx::default();
                let record = record_ctx.positive_record(value, path);
                if record.0 == Status::Dirty {
                    self.issues.extend(record_ctx.issues);
                    return Ok(record);
                }
                let mut number_ctx = Ctx::default();
                number_ctx.type_issue("number", "object", path);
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
            _ => {
                let mut number_ctx = Ctx::default();
                number_ctx.type_issue("number", parsed_type(value), path);
                let mut record_ctx = Ctx::default();
                record_ctx.type_issue("object", parsed_type(value), path);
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
        }
    }

    /// `z.record(z.string(), z.number().positive())`.
    fn positive_record(&mut self, value: &Value, path: &[Value]) -> Outcome {
        let Value::Object(map) = value else {
            return self.type_issue("object", parsed_type(value), path);
        };
        let mut status = Status::Valid;
        let mut out = Map::with_capacity(map.len());
        for (key, entry) in map {
            if entry.as_f64().is_some_and(|f| f > 0.0) {
                out.insert(key.clone(), entry.clone());
                continue;
            }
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
        let mut out = Map::with_capacity(map.len());
        for (key, entry) in map {
            let trimmed = key.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            if !trimmed.is_empty()
                && entry
                    .as_f64()
                    .is_some_and(|n| n.fract() == 0.0 && (0.0..=100.0).contains(&n))
            {
                out.insert(trimmed.to_owned(), entry.clone());
                continue;
            }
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
        let mut out = Map::with_capacity(map.len());
        for (key, entry) in map {
            let trimmed = key.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            if !trimmed.is_empty() {
                match entry {
                    Value::Number(n) if n.as_f64().is_some_and(|f| f > 0.0) => {
                        out.insert(trimmed.to_owned(), entry.clone());
                        continue;
                    }
                    Value::Object(curve)
                        if curve.values().all(|v| v.as_f64().is_some_and(|f| f > 0.0)) =>
                    {
                        let mut normalized = Map::with_capacity(curve.len());
                        for (ck, cv) in curve {
                            let kelvin = js::js_number(ck);
                            if !kelvin.is_finite() {
                                return Err(ValidationError::Plain(format!(
                                    "Invalid maxLux color temperature: {ck}"
                                )));
                            }
                            normalized.insert(js::fmt_num(kelvin), cv.clone());
                        }
                        out.insert(trimmed.to_owned(), Value::Object(normalized));
                        continue;
                    }
                    _ => {}
                }
            }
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
        let mut out = Map::with_capacity(map.len());
        for (key, entry) in map {
            let trimmed_k = key.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            if !trimmed_k.is_empty()
                && let Value::String(s) = entry
            {
                let trimmed_v = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
                if !trimmed_v.is_empty() {
                    out.insert(trimmed_k.to_owned(), Value::String(trimmed_v.to_owned()));
                    continue;
                }
            }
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
// Helpers shared with the `config` command.
// ---------------------------------------------------------------------------------------------

pub const DEFAULT_CURVE: &str = "cie-daylight";

pub use amaran_circadian::format_coordinate;

/// Validates a curve name (case-insensitive, including the `wider-middle` alias).
pub fn parse_curve_type(curve: &str) -> Result<(), String> {
    amaran_circadian::parse_curve_type(curve)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Parses a `"CCT:LUX,CCT:LUX"` calibration map into a normalized JSON object, rejecting
/// non-finite values so JSON serialization never turns `Infinity` into `null`.
pub fn parse_max_lux_map(input: &str) -> Option<Map<String, Value>> {
    let amaran_circadian::MaxLux::Map(points) = amaran_circadian::parse_max_lux_map(input)? else {
        return None;
    };
    let mut map = Map::new();
    for (cct, lux) in points {
        if !cct.is_finite() || !lux.is_finite() {
            return None;
        }
        map.insert(js::fmt_num(cct), js::num(lux));
    }
    (!map.is_empty()).then(|| js::normalize_object(map))
}

pub fn parse_strict_number(value: &str, label: &str) -> Result<f64, String> {
    amaran_circadian::parse_strict_number(value, label).map_err(|e| e.to_string())
}

pub fn parse_strict_integer(value: &str, label: &str) -> Result<f64, String> {
    let trimmed = value.trim();
    let b = trimmed.strip_prefix('-').unwrap_or(trimmed);
    if b.is_empty() || !b.bytes().all(|c| c.is_ascii_digit()) {
        return Err(format!("{label} must be an integer"));
    }
    Ok(js::js_number(trimmed))
}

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
        assert!(parse_max_lux_map("2700:Infinity").is_none());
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

    #[test]
    fn config_cache_hits_shared_arc_guards_racy_same_size_edits_and_evicts_at_16() {
        use std::io::Write;
        use std::time::Duration;

        invalidate_config_cache();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("primary");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        // Same-size immediate external edit within racy window must NOT serve stale cache.
        let v1 = r#"{"cctMin":2700}"#;
        let v2 = r#"{"cctMin":3200}"#;
        assert_eq!(v1.len(), v2.len());
        std::fs::write(&path, v1).unwrap();
        assert_eq!(
            load_config_shared_in(&dir).unwrap().unwrap().cct_min,
            Some(2700.0)
        );
        std::fs::write(&path, v2).unwrap();
        assert_eq!(
            load_config_shared_in(&dir).unwrap().unwrap().cct_min,
            Some(3200.0)
        );

        // Age file past racy window -> load_config_shared_in returns identical Arc pointer.
        let past = SystemTime::now() - Duration::from_secs(5);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(past))
            .unwrap();
        drop(file);
        let first = load_config_shared_in(&dir).unwrap().unwrap();
        let second = load_config_shared_in(&dir).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        // Owned load_config_in returns equal value without breaking shared cache.
        let owned = load_config_in(&dir).unwrap().unwrap();
        assert_eq!(owned, *first);

        // save_config_in invalidates cached entry immediately.
        let mut updated = owned;
        updated.cct_min = Some(4000.0);
        save_config_in(&dir, &updated).unwrap();
        assert_eq!(
            load_config_shared_in(&dir).unwrap().unwrap().cct_min,
            Some(4000.0)
        );

        // Bounded 16-entry cache handles >16 directories cleanly.
        for i in 0..20usize {
            let sub = tmp.path().join(format!("sub-{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            let sub_path = sub.join("config.json");
            let mut f = std::fs::File::create(&sub_path).unwrap();
            write!(f, r#"{{"cctMin":{}}}"#, 2700 + i * 100).unwrap();
            f.set_times(std::fs::FileTimes::new().set_modified(past))
                .unwrap();
            assert_eq!(
                load_config_shared_in(&sub).unwrap().unwrap().cct_min,
                Some((2700 + i * 100) as f64)
            );
        }
        assert!(config_cache().lock().unwrap().len() <= CONFIG_CACHE_MAX);

        // Deleting config.json immediately yields None.
        std::fs::remove_file(&path).unwrap();
        assert!(load_config_shared_in(&dir).unwrap().is_none());

        // Legacy fallback when primary config.json is absent, created, and deleted.
        let legacy_path = tmp.path().join(".amaran-cli.json");
        let mut lf = std::fs::File::create(&legacy_path).unwrap();
        write!(lf, r#"{{"cctMin":2800}}"#).unwrap();
        lf.set_times(std::fs::FileTimes::new().set_modified(past))
            .unwrap();
        let leg1 = load_config_shared_with_legacy(&dir, Some(&legacy_path))
            .unwrap()
            .unwrap();
        let leg2 = load_config_shared_with_legacy(&dir, Some(&legacy_path))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&leg1, &leg2));
        assert_eq!(leg1.cct_min, Some(2800.0));

        let mut pf = std::fs::File::create(&path).unwrap();
        write!(pf, r#"{{"cctMin":3500}}"#).unwrap();
        pf.set_times(std::fs::FileTimes::new().set_modified(past))
            .unwrap();
        assert_eq!(
            load_config_shared_with_legacy(&dir, Some(&legacy_path))
                .unwrap()
                .unwrap()
                .cct_min,
            Some(3500.0)
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            load_config_shared_with_legacy(&dir, Some(&legacy_path))
                .unwrap()
                .unwrap()
                .cct_min,
            Some(2800.0)
        );
    }

    #[test]
    fn max_lux_fast_path_preserves_all_error_variants() {
        let valid = validate(&json!({
            "maxLux": { "2700": 4650, "5600": 6700 },
            "maxLuxByLight": {
                "desk": { "2700": 4650, "5600": 6700 },
                "back": 5000
            },
            "circadianMaxByLight": { "desk": 80 },
            "modifierByLight": { "desk": "hyper-reflector" }
        }))
        .unwrap();
        assert_eq!(valid["maxLux"]["2700"], json!(4650));

        let neg_num = issues(json!({ "maxLux": -5 }));
        assert!(neg_num.contains("\"code\": \"too_small\""));
        let neg_rec = issues(json!({ "maxLux": { "2700": -5 } }));
        assert!(neg_rec.contains("\"code\": \"too_small\""));
        let bad_val = issues(json!({ "maxLux": { "2700": "oops" } }));
        assert!(bad_val.contains("invalid_union"));
        let bad_key =
            validate(&json!({ "maxLuxByLight": { "desk": { "nope": 10 } } })).unwrap_err();
        assert_eq!(
            bad_key,
            ValidationError::Plain("Invalid maxLux color temperature: nope".into())
        );
    }
}
