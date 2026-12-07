//! One-time mesh import (port of `setup.ts`).

use std::path::Path;

use serde::Deserialize;
use serde_json::json;

use amaran_mesh::crypto::MeshCrypto;
use amaran_mesh::storage::{MESH_FILE, SEQUENCE_FILE, atomic_json};
use amaran_mesh::{LightModel, MeshConfig, MeshLight};

use crate::error::{BleError, Result};

/// Default controller source address (`0x7ffe`).
pub const DEFAULT_SOURCE: u16 = 0x7ffe;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldLight {
    key: String,
    name: String,
    mac: String,
    address: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OldConfig {
    net_key: String,
    app_key: String,
    lights: Vec<OldLight>,
}

/// Imports an exported mesh (`netKey`, `appKey`, `lights`) into `directory`
/// as `mesh.json` plus a fresh `sequence.json`. Refuses to overwrite either,
/// since resetting the sequence on a provisioned network would replay numbers.
/// Returns the path written and the fixture count.
pub fn import_mesh(
    filename: &Path,
    source: u16,
    directory: &Path,
) -> Result<(std::path::PathBuf, usize)> {
    let output = directory.join(MESH_FILE);
    if output.exists() || directory.join(SEQUENCE_FILE).exists() {
        return Err(BleError::msg(
            "BLE configuration already exists. Do not reset sequence state on a provisioned network.",
        ));
    }
    let old: OldConfig = serde_json::from_str(&std::fs::read_to_string(filename)?)?;
    let lights = old
        .lights
        .into_iter()
        .map(|light| {
            let name = light.name.to_lowercase();
            let model = if name.contains("ray") && name.contains("120c") {
                LightModel::AmaranRay120c
            } else if name.contains("150c") {
                LightModel::Amaran150c
            } else if name.contains("200x") {
                LightModel::Amaran200xS
            } else {
                return Err(BleError::msg(format!(
                    "Unrecognized fixture model for \"{}\"; only 200x/200x S, 150c and Ray 120c are supported",
                    light.name
                )));
            };
            Ok(MeshLight {
                key: light.key,
                name: light.name,
                mac: light.mac,
                address: light.address,
                model,
                device_key: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let config = MeshConfig {
        net_key: old.net_key,
        app_key: old.app_key,
        source,
        lights,
    };
    config.validate()?;
    let crypto = MeshCrypto::new(&config.net_key, &config.app_key)?;
    atomic_json(
        &directory.join(SEQUENCE_FILE),
        &json!({ "networkId": crate::transport::hex(crypto.network_id()), "source": source, "next": 0 }),
    )?;
    atomic_json(&output, &config)?;
    Ok((output, config.lights.len()))
}
