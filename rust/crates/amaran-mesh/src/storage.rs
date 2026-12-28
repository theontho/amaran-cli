//! `mesh.json` schema, atomic JSON writes and the persistent mesh sequence
//! store (port of `src/ble/storage.ts`).
//!
//! The on-disk formats and the `daemon.lock` protocol are shared with the
//! TypeScript implementation, which may use the same directory during the
//! migration.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::util::is_hex_key;

/// Supported fixture models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LightModel {
    #[serde(rename = "200x")]
    Amaran200x,
    #[serde(rename = "200x-s")]
    Amaran200xS,
    #[serde(rename = "150c")]
    Amaran150c,
    #[serde(rename = "ray-120c")]
    AmaranRay120c,
}

impl LightModel {
    pub fn as_str(self) -> &'static str {
        match self {
            LightModel::Amaran200x => "200x",
            LightModel::Amaran200xS => "200x-s",
            LightModel::Amaran150c => "150c",
            LightModel::AmaranRay120c => "ray-120c",
        }
    }

    /// Full-colour fixtures (HSI, G/M and colour effects).
    pub fn is_color(self) -> bool {
        matches!(self, LightModel::Amaran150c | LightModel::AmaranRay120c)
    }
}

impl std::fmt::Display for LightModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A provisioned fixture. Each fixture occupies two element addresses
/// (`address` and `address + 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshLight {
    pub key: String,
    pub name: String,
    pub mac: String,
    pub address: u16,
    pub model: LightModel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
}

/// Contents of `ble/mesh.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "RawMeshConfig")]
pub struct MeshConfig {
    pub net_key: String,
    pub app_key: String,
    pub source: u16,
    pub lights: Vec<MeshLight>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeshLight {
    key: String,
    name: String,
    mac: String,
    address: f64,
    model: LightModel,
    #[serde(default)]
    device_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeshConfig {
    net_key: String,
    app_key: String,
    source: f64,
    lights: Vec<RawMeshLight>,
}

fn unicast(value: f64) -> Option<u16> {
    (value.fract() == 0.0 && (2.0..=f64::from(0x7fff)).contains(&value)).then_some(value as u16)
}

fn valid_light_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl TryFrom<RawMeshConfig> for MeshConfig {
    type Error = Error;

    fn try_from(raw: RawMeshConfig) -> Result<Self> {
        let mut issues = Vec::new();
        if !is_hex_key(&raw.net_key) {
            issues.push("netKey: Invalid".to_owned());
        }
        if !is_hex_key(&raw.app_key) {
            issues.push("appKey: Invalid".to_owned());
        }
        let source = unicast(raw.source);
        if source.is_none() {
            issues.push("source: Number must be an integer between 2 and 32767".to_owned());
        }
        if raw.lights.is_empty() {
            issues.push("lights: Array must contain at least 1 element(s)".to_owned());
        }
        let mut lights = Vec::with_capacity(raw.lights.len());
        for (index, light) in raw.lights.into_iter().enumerate() {
            if !valid_light_key(&light.key) {
                issues.push(format!("lights.{index}.key: Invalid"));
            }
            if light.name.is_empty() {
                issues.push(format!(
                    "lights.{index}.name: String must contain at least 1 character(s)"
                ));
            }
            if light
                .device_key
                .as_deref()
                .is_some_and(|key| !is_hex_key(key))
            {
                issues.push(format!("lights.{index}.deviceKey: Invalid"));
            }
            let address = unicast(light.address);
            if address.is_none() {
                issues.push(format!(
                    "lights.{index}.address: Number must be an integer between 2 and 32767"
                ));
            }
            lights.push(MeshLight {
                key: light.key,
                name: light.name,
                mac: light.mac,
                address: address.unwrap_or(0),
                model: light.model,
                device_key: light.device_key,
            });
        }
        if !issues.is_empty() {
            return Err(Error::Schema(issues));
        }
        let config = MeshConfig {
            net_key: raw.net_key,
            app_key: raw.app_key,
            source: source.expect("validated source"),
            lights,
        };
        config.check_addresses()?;
        Ok(config)
    }
}

impl MeshConfig {
    /// Parses and validates `mesh.json` contents.
    pub fn from_json_str(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }

    /// Parses and validates a JSON value.
    pub fn from_json(value: &serde_json::Value) -> Result<Self> {
        Ok(serde_json::from_value(value.clone())?)
    }

    /// Re-runs every schema rule on an in-memory config (e.g. after edits).
    pub fn validate(&self) -> Result<()> {
        let mut issues = Vec::new();
        if !is_hex_key(&self.net_key) {
            issues.push("netKey: Invalid".to_owned());
        }
        if !is_hex_key(&self.app_key) {
            issues.push("appKey: Invalid".to_owned());
        }
        if !(2..=0x7fff).contains(&self.source) {
            issues.push("source: Number must be an integer between 2 and 32767".to_owned());
        }
        if self.lights.is_empty() {
            issues.push("lights: Array must contain at least 1 element(s)".to_owned());
        }
        for (index, light) in self.lights.iter().enumerate() {
            if !valid_light_key(&light.key) {
                issues.push(format!("lights.{index}.key: Invalid"));
            }
            if light.name.is_empty() {
                issues.push(format!(
                    "lights.{index}.name: String must contain at least 1 character(s)"
                ));
            }
            if light
                .device_key
                .as_deref()
                .is_some_and(|key| !is_hex_key(key))
            {
                issues.push(format!("lights.{index}.deviceKey: Invalid"));
            }
            if !(2..=0x7fff).contains(&light.address) {
                issues.push(format!(
                    "lights.{index}.address: Number must be an integer between 2 and 32767"
                ));
            }
        }
        if !issues.is_empty() {
            return Err(Error::Schema(issues));
        }
        self.check_addresses()
    }

    /// The overlap and duplicate rules (`superRefine` in TypeScript).
    fn check_addresses(&self) -> Result<()> {
        let mut issues = Vec::new();
        let source = u32::from(self.source);
        if self.lights.iter().any(|light| {
            let a = u32::from(light.address);
            a == source || a + 1 == source
        }) {
            issues.push("Controller source overlaps a fixture element".to_owned());
        }
        let n = self.lights.len();
        if n <= 16 {
            let mut overlap = false;
            let mut dup_key = false;
            for (i, light) in self.lights.iter().enumerate() {
                let ai = u32::from(light.address);
                let ki = light.key.as_str();
                for other in &self.lights[(i + 1)..] {
                    let aj = u32::from(other.address);
                    if !overlap && (ai == aj || ai + 1 == aj || ai == aj + 1) {
                        overlap = true;
                    }
                    if !dup_key && ki == other.key.as_str() {
                        dup_key = true;
                    }
                    if overlap && dup_key {
                        break;
                    }
                }
                if overlap && dup_key {
                    break;
                }
            }
            if overlap {
                issues.push("Overlapping fixture elements".to_owned());
            }
            if dup_key {
                issues.push("Duplicate fixture keys".to_owned());
            }
        } else {
            let mut addresses: Vec<u16> = self.lights.iter().map(|light| light.address).collect();
            addresses.sort_unstable();
            if addresses
                .windows(2)
                .any(|pair| u32::from(pair[1]) <= u32::from(pair[0]) + 1)
            {
                issues.push("Overlapping fixture elements".to_owned());
            }
            let mut keys: Vec<&str> = self.lights.iter().map(|light| light.key.as_str()).collect();
            keys.sort_unstable();
            if keys.windows(2).any(|pair| pair[0] == pair[1]) {
                issues.push("Duplicate fixture keys".to_owned());
            }
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(Error::Schema(issues))
        }
    }

    /// Looks up a fixture by key.
    pub fn light(&self, key: &str) -> Option<&MeshLight> {
        self.lights.iter().find(|light| light.key == key)
    }
}

/// File name of the mesh configuration inside the BLE directory.
pub const MESH_FILE: &str = "mesh.json";
/// File name of the sequence reservation inside the BLE directory.
pub const SEQUENCE_FILE: &str = "sequence.json";
/// File name of the daemon lock inside the BLE directory.
pub const LOCK_FILE: &str = "daemon.lock";

/// Loads and validates `<directory>/mesh.json`.
pub fn load_mesh_config(directory: &Path) -> Result<MeshConfig> {
    MeshConfig::from_json_str(&fs::read_to_string(directory.join(MESH_FILE))?)
}

fn create_dir_private(directory: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
}

fn create_new_private(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Serializes like `JSON.stringify(data, null, 2) + "\n"`.
pub fn to_json_text<T: Serialize + ?Sized>(data: &T) -> Result<String> {
    let mut text = serde_json::to_string_pretty(data)?;
    text.push('\n');
    Ok(text)
}

fn parent_dir(filename: &Path) -> &Path {
    match filename.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Atomically replaces `filename` with `bytes`: writes a unique
/// `<filename>.<pid>.<seq>.tmp` (mode 0600, must not exist), fsyncs it,
/// renames it over the target and fsyncs the directory. Parent directories
/// are created with mode 0700.
pub fn atomic_write(filename: &Path, bytes: &[u8]) -> Result<()> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let directory = parent_dir(filename);
    create_dir_private(directory)?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut temporary = filename.as_os_str().to_owned();
    temporary.push(format!(".{}.{}.tmp", std::process::id(), seq));
    let temporary = PathBuf::from(temporary);
    let mut file = create_new_private(&temporary)?;
    let mut guard = TempFileGuard(Some(temporary.clone()));
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, filename)?;
    guard.disarm();
    File::open(directory)?.sync_all()?;
    Ok(())
}

/// Atomically replaces `filename` with pretty JSON: writes
/// `<filename>.<pid>.<seq>.tmp` (mode 0600, must not exist), fsyncs it,
/// renames it over the target and fsyncs the directory. Parent directories are
/// created with mode 0700.
pub fn atomic_json<T: Serialize + ?Sized>(filename: &Path, data: &T) -> Result<()> {
    let text = to_json_text(data)?;
    atomic_write(filename, text.as_bytes())
}

/// Highest value `next` may take: one past the last 24-bit sequence number.
const SEQUENCE_LIMIT: u32 = 0x100_0000;
/// Sequence numbers reserved on disk per write.
pub const SEQUENCE_BLOCK: u32 = 128;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedSequence {
    network_id: String,
    source: f64,
    next: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SequenceRecord<'a> {
    network_id: &'a str,
    source: u16,
    next: u32,
}

/// Outcome of probing a PID from the lock file.
enum PidStatus {
    Alive,
    Missing,
}

#[cfg(unix)]
fn probe_pid(pid: u64) -> std::io::Result<PidStatus> {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        // Any value above pid_t::MAX cannot identify a live OS process.
        return Ok(PidStatus::Missing);
    };
    // SAFETY: kill with signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(PidStatus::Alive);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(PidStatus::Missing)
    } else {
        Err(error)
    }
}

#[cfg(not(unix))]
fn probe_pid(_pid: u64) -> std::io::Result<PidStatus> {
    // Without a portable liveness probe, never steal a lock.
    Ok(PidStatus::Alive)
}

fn read_lock_text(lock: &Path) -> std::io::Result<String> {
    Ok(fs::read_to_string(lock)?.trim().to_owned())
}

/// Parses lock contents the way `Number(text)` + `Number.isInteger(pid) && pid > 0` does
/// for the decimal PIDs both implementations write.
fn lock_pid(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok().filter(|pid| *pid > 0)
}

/// Exclusive owner of the BLE state directory and its mesh sequence counter.
///
/// Opening creates `daemon.lock` (exclusively, containing the PID), removing
/// a stale lock only when its PID no longer exists. Sequence numbers are
/// reserved on disk in blocks of [`SEQUENCE_BLOCK`] before any is handed out,
/// so a crash never causes reuse. Dropping the store releases the lock.
#[derive(Debug)]
pub struct SequenceStore {
    next: u32,
    end: u32,
    filename: PathBuf,
    lock: PathBuf,
    network_id: String,
    source: u16,
    closed: bool,
}

impl SequenceStore {
    /// Locks `directory` and loads `sequence.json`, which must exist and
    /// match `network_id` and `source`.
    pub fn open(directory: &Path, network_id: &str, source: u16) -> Result<Self> {
        create_dir_private(directory)?;
        let filename = directory.join(SEQUENCE_FILE);
        let lock = directory.join(LOCK_FILE);
        match read_lock_text(&lock) {
            Ok(text) => {
                if let Some(pid) = lock_pid(&text)
                    && matches!(probe_pid(pid)?, PidStatus::Missing)
                {
                    match read_lock_text(&lock) {
                        Ok(current) if current == text => match fs::remove_file(&lock) {
                            Ok(()) => {}
                            Err(err) if err.kind() == ErrorKind::NotFound => {}
                            Err(err) => return Err(err.into()),
                        },
                        Ok(_) => {}
                        Err(err) if err.kind() == ErrorKind::NotFound => {}
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let mut file = create_new_private(&lock).map_err(|_| Error::Locked(lock.clone()))?;
        let mut store = Self {
            next: 0,
            end: 0,
            filename,
            lock,
            network_id: network_id.to_owned(),
            source,
            closed: false,
        };
        if let Err(error) = file
            .write_all(format!("{}\n", std::process::id()).as_bytes())
            .map_err(Error::from)
            .and_then(|()| store.load())
        {
            store.close()?;
            return Err(error);
        }
        Ok(store)
    }

    fn load(&mut self) -> Result<()> {
        if !self.filename.exists() {
            return Err(Error::SequenceMissing);
        }
        let saved: SavedSequence = serde_json::from_str(&fs::read_to_string(&self.filename)?)?;
        let next_valid =
            saved.next.fract() == 0.0 && (0.0..=f64::from(SEQUENCE_LIMIT)).contains(&saved.next);
        if saved.source.fract() != 0.0 || !next_valid {
            return Err(Error::Schema(vec![
                "Invalid mesh sequence state".to_owned(),
            ]));
        }
        if saved.network_id != self.network_id || saved.source != f64::from(self.source) {
            return Err(Error::SequenceIdentityChanged);
        }
        self.next = saved.next as u32;
        self.end = self.next;
        Ok(())
    }

    /// Returns the next unused sequence number, persisting a new reservation
    /// block first when the current one is used up.
    pub fn take(&mut self) -> Result<u32> {
        if self.closed {
            return Err(Error::SequenceClosed);
        }
        if self.next >= SEQUENCE_LIMIT {
            return Err(Error::SequenceExhausted);
        }
        if self.next == self.end {
            let end = (self.next + SEQUENCE_BLOCK).min(SEQUENCE_LIMIT);
            atomic_json(
                &self.filename,
                &SequenceRecord {
                    network_id: &self.network_id,
                    source: self.source,
                    next: end,
                },
            )?;
            // Only advance after the reservation is durable.
            self.end = end;
        }
        let sequence = self.next;
        self.next += 1;
        Ok(sequence)
    }

    /// Releases `daemon.lock`. Idempotent.
    pub fn close(&mut self) -> Result<()> {
        if !self.closed {
            self.closed = true;
            fs::remove_file(&self.lock)?;
        }
        Ok(())
    }

    /// The lock file path.
    pub fn lock_path(&self) -> &Path {
        &self.lock
    }
}

impl Drop for SequenceStore {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_dir_falls_back_to_dot_for_bare_relative_paths() {
        assert_eq!(parent_dir(Path::new("mesh.json")), Path::new("."));
        assert_eq!(parent_dir(Path::new("")), Path::new("."));
        assert_eq!(parent_dir(Path::new("sub/mesh.json")), Path::new("sub"));
    }
}
