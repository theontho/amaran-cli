//! Read-only access to an Amaran Desktop SQLite database (port of `desktop.ts`).
//! Only Device-Key import is supported; the Desktop library import
//! (`desktopLibrary.ts`) is not ported.

use std::path::Path;
use std::process::Command;

use serde::Deserialize;
use serde_json::Value;

use amaran_mesh::MeshConfig;

use crate::error::{BleError, Result};

/// Runs a read-only query through the `sqlite3` command-line tool.
pub fn desktop_rows(database: &Path, query: &str) -> Result<Vec<Value>> {
    let database = std::fs::canonicalize(database)?;
    let output = Command::new("sqlite3")
        .arg("-readonly")
        .arg("-json")
        .arg(&database)
        .arg(format!(
            "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; {query}"
        ))
        .output()
        .map_err(|error| BleError::msg(format!("Unable to run sqlite3: {error}")))?;
    if !output.status.success() {
        return Err(BleError::msg(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    Ok(serde_json::from_str(if text.is_empty() {
        "[]"
    } else {
        text
    })?)
}

fn mac(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect::<String>()
        .to_lowercase()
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
                mac(&row.mac_address) == mac(&light.mac)
                    && row.node_address == f64::from(light.address)
            })
            .ok_or_else(|| BleError::msg(format!("No matching Device Key for {}", light.name)))?;
        light.device_key = Some(row.device_key.clone());
    }
    Ok(next)
}
