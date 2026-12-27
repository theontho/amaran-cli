//! Read-only access to an Amaran Desktop SQLite database using embedded `rusqlite`.
//! Device-Key import; the library import (`desktopLibrary.ts`) is in
//! [`crate::desktop_library`].

use std::path::Path;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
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

/// Runs a read-only SQLite query directly in-process (no external `sqlite3` binary required).
pub fn desktop_rows(database: &Path, query: &str) -> Result<Vec<Value>> {
    let database = std::fs::canonicalize(database)?;
    let conn = Connection::open_with_flags(
        &database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| BleError::msg(format!("Unable to open Desktop database: {error}")))?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")
        .map_err(|error| {
            BleError::msg(format!(
                "Unable to configure SQLite read-only mode: {error}"
            ))
        })?;
    let mut stmt = conn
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

pub(crate) fn compact_mac(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect::<String>()
        .to_uppercase()
}

#[derive(Deserialize)]
struct MeshRow {
    net_key: String,
    app_key: String,
}

#[derive(Deserialize)]
struct FixtureRow {
    mac_address: String,
    node_address: f64,
    device_key: String,
}

/// Returns `config` with each light's Device Key from a matching Desktop database.
pub fn desktop_device_keys(database: &Path, config: &MeshConfig) -> Result<MeshConfig> {
    let meshes: Vec<MeshRow> = serde_json::from_value(Value::Array(desktop_rows(
        database,
        "SELECT net_key, app_key FROM mesh",
    )?))?;
    if !meshes.iter().any(|mesh| {
        mesh.net_key.eq_ignore_ascii_case(&config.net_key)
            && mesh.app_key.eq_ignore_ascii_case(&config.app_key)
    }) {
        return Err(BleError::msg(
            "Desktop database does not match the configured mesh keys",
        ));
    }
    let rows: Vec<FixtureRow> = serde_json::from_value(Value::Array(desktop_rows(
        database,
        "SELECT mac_address, node_address, device_key FROM fixtures",
    )?))?;
    if rows.iter().any(|row| {
        row.device_key.len() != 32 || !row.device_key.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(BleError::msg("Invalid Device Key in Desktop database"));
    }
    let mut next = config.clone();
    for light in &mut next.lights {
        let row = rows
            .iter()
            .find(|row| {
                compact_mac(&row.mac_address) == compact_mac(&light.mac)
                    && row.node_address == f64::from(light.address)
            })
            .ok_or_else(|| BleError::msg(format!("No matching Device Key for {}", light.name)))?;
        light.device_key = Some(row.device_key.clone());
    }
    Ok(next)
}
