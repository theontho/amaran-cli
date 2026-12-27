//! Read-only access to an Amaran Desktop SQLite database using embedded `rusqlite`.
//! Device-Key import; the library import (`desktopLibrary.ts`) is in
//! [`crate::desktop_library`].

use std::collections::HashMap;
use std::path::Path;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row};
use serde_json::{Map, Number, Value};

use amaran_mesh::MeshConfig;

use crate::error::{BleError, Result};

fn sqlite_cell_to_json(cell: ValueRef<'_>) -> Value {
    match cell {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Number(Number::from(i)),
        ValueRef::Real(f) => Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
    }
}

/// A read-only handle to an Amaran Desktop SQLite database.
pub struct DesktopDb {
    conn: Connection,
}

impl DesktopDb {
    /// Opens `database` in read-only mode with `query_only = ON` and
    /// `trusted_schema = OFF`.
    pub fn open(database: &Path) -> Result<Self> {
        let database = std::fs::canonicalize(database)?;
        let conn = Connection::open_with_flags(
            &database,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| BleError::msg(format!("Unable to open Desktop database: {error}")))?;
        conn.execute_batch(
            "PRAGMA query_only = ON; PRAGMA trusted_schema = OFF; PRAGMA cache_size = -64000; PRAGMA temp_store = MEMORY;",
        )
        .map_err(|error| {
            BleError::msg(format!(
                "Unable to configure SQLite read-only mode: {error}"
            ))
        })?;
        // Best-effort read-only mmap optimization (no-op or ignored if unsupported by VFS/platform).
        let _ = conn.execute_batch("PRAGMA mmap_size = 268435456;");
        Ok(Self { conn })
    }

    /// Runs a read-only SQLite query and maps each row directly without JSON boxing.
    pub fn query_map<T>(
        &self,
        query: &str,
        mut map: impl FnMut(usize, &Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut stmt = self
            .conn
            .prepare(query)
            .map_err(|error| BleError::msg(format!("SQLite query error: {error}")))?;
        let mut rows = stmt
            .query([])
            .map_err(|error| BleError::msg(format!("SQLite query error: {error}")))?;
        let mut out = Vec::new();
        let mut index = 0usize;
        while let Some(row) = rows
            .next()
            .map_err(|error| BleError::msg(format!("SQLite row read error: {error}")))?
        {
            out.push(map(index, row)?);
            index += 1;
        }
        Ok(out)
    }

    /// Runs a read-only SQLite query and returns each row as a JSON object.
    pub fn rows(&self, query: &str) -> Result<Vec<Value>> {
        let mut stmt = self
            .conn
            .prepare(query)
            .map_err(|error| BleError::msg(format!("SQLite query error: {error}")))?;
        let columns: Vec<String> = stmt.column_names().map(str::to_owned).collect();
        let mut rows = stmt
            .query([])
            .map_err(|error| BleError::msg(format!("SQLite query error: {error}")))?;
        let mut out = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| BleError::msg(format!("SQLite row read error: {error}")))?
        {
            let mut obj = Map::with_capacity(columns.len());
            for (idx, col) in columns.iter().enumerate() {
                let cell = row
                    .get_ref(idx)
                    .map_err(|error| BleError::msg(format!("SQLite cell read error: {error}")))?;
                obj.insert(col.clone(), sqlite_cell_to_json(cell));
            }
            out.push(Value::Object(obj));
        }
        Ok(out)
    }
}

/// Runs a read-only SQLite query directly in-process (no external `sqlite3` binary required).
pub fn desktop_rows(database: &Path, query: &str) -> Result<Vec<Value>> {
    DesktopDb::open(database)?.rows(query)
}

fn mac(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect::<String>()
        .to_lowercase()
}

fn cell_string(row: &Row<'_>, idx: usize, field: &str) -> Result<String> {
    let cell = row
        .get_ref(idx)
        .map_err(|error| BleError::msg(format!("SQLite cell read error: {error}")))?;
    match cell {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Ok(String::from_utf8_lossy(bytes).into_owned())
        }
        other => Err(BleError::msg(format!(
            "Invalid {field} in Desktop database: expected string, got {:?}",
            other.data_type()
        ))),
    }
}

fn cell_number(row: &Row<'_>, idx: usize, field: &str) -> Result<f64> {
    let cell = row
        .get_ref(idx)
        .map_err(|error| BleError::msg(format!("SQLite cell read error: {error}")))?;
    match cell {
        ValueRef::Integer(i) => Ok(i as f64),
        ValueRef::Real(f) if f.is_finite() => Ok(f),
        other => Err(BleError::msg(format!(
            "Invalid {field} in Desktop database: expected number, got {:?}",
            other.data_type()
        ))),
    }
}

struct MeshRow {
    net_key: String,
    app_key: String,
}

struct FixtureRow {
    mac_address: String,
    node_address: f64,
    device_key: String,
}

/// Returns `config` with each light's Device Key from a matching Desktop database.
pub fn desktop_device_keys(database: &Path, config: &MeshConfig) -> Result<MeshConfig> {
    let db = DesktopDb::open(database)?;
    let meshes = db.query_map("SELECT net_key, app_key FROM mesh", |_, row| {
        Ok(MeshRow {
            net_key: cell_string(row, 0, "net_key")?,
            app_key: cell_string(row, 1, "app_key")?,
        })
    })?;
    if !meshes.iter().any(|mesh| {
        mesh.net_key.eq_ignore_ascii_case(&config.net_key)
            && mesh.app_key.eq_ignore_ascii_case(&config.app_key)
    }) {
        return Err(BleError::msg(
            "Desktop database does not match the configured mesh keys",
        ));
    }
    let rows = db.query_map(
        "SELECT mac_address, node_address, device_key FROM fixtures",
        |_, row| {
            Ok(FixtureRow {
                mac_address: cell_string(row, 0, "mac_address")?,
                node_address: cell_number(row, 1, "node_address")?,
                device_key: cell_string(row, 2, "device_key")?,
            })
        },
    )?;
    if rows.iter().any(|row| {
        row.device_key.len() != 32 || !row.device_key.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(BleError::msg("Invalid Device Key in Desktop database"));
    }
    let mut by_fixture: HashMap<(String, u16), &str> = HashMap::with_capacity(rows.len());
    for row in &rows {
        if row.node_address.fract() == 0.0
            && (0.0..=f64::from(u16::MAX)).contains(&row.node_address)
        {
            by_fixture
                .entry((mac(&row.mac_address), row.node_address as u16))
                .or_insert(&row.device_key);
        }
    }
    let mut next = config.clone();
    for light in &mut next.lights {
        let device_key = by_fixture
            .get(&(mac(&light.mac), light.address))
            .ok_or_else(|| BleError::msg(format!("No matching Device Key for {}", light.name)))?;
        light.device_key = Some((*device_key).to_owned());
    }
    Ok(next)
}
