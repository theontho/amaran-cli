//! Configuration-model messages (port of the pure parts of
//! `src/ble/configuration.ts` and `src/ble/nativeGroups.ts`).
//!
//! Requests are built here and responses parsed here; sending them over the
//! mesh (with retries and readback verification) belongs to the transport.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// The vendor model that carries Amaran native group subscriptions.
pub const NATIVE_GROUP_MODEL: u16 = 0x1000;
/// First address tried when allocating a native group.
pub const DEFAULT_GROUP_ADDRESS: u16 = 0xc100;
pub const GROUP_ADDRESS_MIN: u16 = 0xc000;
pub const GROUP_ADDRESS_MAX: u16 = 0xfeff;

/// A model on an element. `company` is `None` for SIG models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MeshModel {
    pub element: u16,
    pub model: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub company: Option<u16>,
}

/// Composition data page 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Composition {
    pub company: u16,
    pub product: u16,
    pub version: u16,
    pub features: u16,
    pub models: Vec<MeshModel>,
}

fn status(response: &[u8], minimum: usize) -> Result<u8> {
    if response.len() < minimum.max(3) {
        return Err(Error::invalid("Truncated configuration response"));
    }
    Ok(response[2])
}

fn u16_le(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

/// Parses a Composition Data Status (opcode `0x02`, page 0). Element
/// addresses are assigned consecutively starting at `primary`.
pub fn composition(data: &[u8], primary: u16) -> Result<Composition> {
    if data.len() < 12 || data[0] != 2 || data[1] != 0 {
        return Err(Error::invalid("Invalid composition status"));
    }
    let mut models = Vec::new();
    let mut offset = 12;
    let mut element = primary;
    while offset < data.len() {
        if offset + 4 > data.len() {
            return Err(Error::invalid("Truncated composition element"));
        }
        let sig = usize::from(data[offset + 2]);
        let vendor = usize::from(data[offset + 3]);
        offset += 4;
        if offset + sig * 2 + vendor * 4 > data.len() {
            return Err(Error::invalid("Truncated composition model list"));
        }
        for _ in 0..sig {
            models.push(MeshModel {
                element,
                model: u16_le(data, offset),
                company: None,
            });
            offset += 2;
        }
        for _ in 0..vendor {
            models.push(MeshModel {
                element,
                company: Some(u16_le(data, offset)),
                model: u16_le(data, offset + 2),
            });
            offset += 4;
        }
        element = element.wrapping_add(1);
    }
    Ok(Composition {
        company: u16_le(data, 2),
        product: u16_le(data, 4),
        version: u16_le(data, 6),
        features: u16_le(data, 10),
        models,
    })
}

/// Model identifier bytes: 2 bytes for SIG models, company + model for vendor models.
pub fn model_bytes(model: &MeshModel) -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    if let Some(company) = model.company {
        out.extend_from_slice(&company.to_le_bytes());
    }
    out.extend_from_slice(&model.model.to_le_bytes());
    out
}

/// Config Composition Data Get, page 0.
pub fn composition_request() -> Vec<u8> {
    vec![0x80, 0x08, 0]
}

/// Accepts a Composition Data Status response.
pub fn accepts_composition(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] == 2 && data[1] == 0
}

fn model_request(opcode: u8, model: &MeshModel) -> Vec<u8> {
    let mut out = vec![0x80, opcode];
    out.extend_from_slice(&model.element.to_le_bytes());
    out.extend(model_bytes(model));
    out
}

fn accepts_model_list(opcode: u8, model: &MeshModel, data: &[u8]) -> bool {
    let id = model_bytes(model);
    data.len() >= 5 + id.len()
        && data[0] == 0x80
        && data[1] == opcode + 1
        && u16_le(data, 3) == model.element
        && data[5..5 + id.len()] == id[..]
}

fn app_opcode(model: &MeshModel) -> u8 {
    if model.company.is_none() { 0x4b } else { 0x4d }
}
fn subscription_opcode(model: &MeshModel) -> u8 {
    if model.company.is_none() { 0x29 } else { 0x2b }
}

/// Config SIG/Vendor Model App Get.
pub fn model_bindings_request(model: &MeshModel) -> Vec<u8> {
    model_request(app_opcode(model), model)
}

/// Accepts the matching SIG/Vendor Model App List.
pub fn accepts_model_bindings(model: &MeshModel, data: &[u8]) -> bool {
    accepts_model_list(app_opcode(model), model, data)
}

/// Parses the bound application key indexes from a Model App List.
pub fn parse_model_bindings(model: &MeshModel, response: &[u8]) -> Result<Vec<u16>> {
    let mut offset = 5 + model_bytes(model).len();
    let code = status(response, offset)?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "App binding read failed with mesh status {code}"
        )));
    }
    let mut indexes = Vec::new();
    while offset < response.len() {
        if offset + 2 > response.len() {
            return Err(Error::invalid("Truncated app index list"));
        }
        indexes.push(u16_le(response, offset) & 0xfff);
        if offset + 3 <= response.len() {
            indexes.push(u16_le(response, offset + 1) >> 4);
        }
        offset += 3;
    }
    Ok(indexes)
}

/// Config SIG/Vendor Model Subscription Get.
pub fn subscriptions_request(model: &MeshModel) -> Vec<u8> {
    model_request(subscription_opcode(model), model)
}

/// Accepts the matching SIG/Vendor Model Subscription List.
pub fn accepts_subscriptions(model: &MeshModel, data: &[u8]) -> bool {
    accepts_model_list(subscription_opcode(model), model, data)
}

/// Parses subscribed addresses from a Model Subscription List.
pub fn parse_subscriptions(model: &MeshModel, response: &[u8]) -> Result<Vec<u16>> {
    let start = 5 + model_bytes(model).len();
    let code = status(response, start)?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "Subscription read failed with mesh status {code}"
        )));
    }
    if !(response.len() - start).is_multiple_of(2) {
        return Err(Error::invalid("Truncated subscription addresses"));
    }
    Ok(response[start..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect())
}

/// Validates a native group address (`0xc000..=0xfeff`).
pub fn check_group_address(group: u16) -> Result<()> {
    if !(GROUP_ADDRESS_MIN..=GROUP_ADDRESS_MAX).contains(&group) {
        return Err(Error::invalid("Group address must be 0xc000-0xfeff"));
    }
    Ok(())
}

/// Config Model Subscription Add (or Delete when `remove`).
pub fn subscription_change_request(model: &MeshModel, group: u16, remove: bool) -> Result<Vec<u8>> {
    check_group_address(group)?;
    let mut out = vec![0x80, if remove { 0x1c } else { 0x1b }];
    out.extend_from_slice(&model.element.to_le_bytes());
    out.extend_from_slice(&group.to_le_bytes());
    out.extend(model_bytes(model));
    Ok(out)
}

/// Accepts the matching Config Model Subscription Status.
pub fn accepts_subscription_change(model: &MeshModel, group: u16, data: &[u8]) -> bool {
    let id = model_bytes(model);
    data.len() == 7 + id.len()
        && data[0] == 0x80
        && data[1] == 0x1f
        && u16_le(data, 3) == model.element
        && u16_le(data, 5) == group
        && data[7..] == id[..]
}

/// Checks the status byte of a Config Model Subscription Status.
pub fn check_subscription_change(response: &[u8]) -> Result<()> {
    let code = status(response, 3)?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "Subscription change failed with mesh status {code}"
        )));
    }
    Ok(())
}

/// Config Key Refresh Phase Get for NetKey index 0.
pub fn key_refresh_phase_request() -> Vec<u8> {
    vec![0x80, 0x15, 0, 0]
}

/// Accepts a Config Key Refresh Phase Status for NetKey index 0.
pub fn accepts_key_refresh_phase(data: &[u8]) -> bool {
    data.len() == 6 && data[0] == 0x80 && data[1] == 0x17 && u16_le(data, 3) == 0
}

/// Returns the key refresh phase, failing with `"{name}: key-refresh phase query failed (status)"`.
pub fn parse_key_refresh_phase(name: &str, response: &[u8]) -> Result<u8> {
    let code = status(response, 6)?;
    if code != 0 {
        return Err(Error::Invalid(format!(
            "{name}: key-refresh phase query failed ({code})"
        )));
    }
    Ok(response[5])
}

/// Finds the SIG native group model on a fixture's primary element.
pub fn native_group_model(composition: &Composition, primary: u16) -> Option<MeshModel> {
    composition
        .models
        .iter()
        .find(|item| {
            item.element == primary && item.company.is_none() && item.model == NATIVE_GROUP_MODEL
        })
        .copied()
}

/// Chooses a native group address: the requested one, or the first unused
/// address from `0xc100`. Fails unless the result is unused and in range.
pub fn select_group_address(requested: Option<u16>, used: &HashSet<u16>) -> Result<u16> {
    let mut selected = requested.unwrap_or(DEFAULT_GROUP_ADDRESS);
    if requested.is_none() {
        while used.contains(&selected) && selected <= GROUP_ADDRESS_MAX {
            selected += 1;
        }
    }
    if !(GROUP_ADDRESS_MIN..=GROUP_ADDRESS_MAX).contains(&selected) || used.contains(&selected) {
        return Err(Error::invalid(
            "Choose an unused group address in 0xc000-0xfeff",
        ));
    }
    Ok(selected)
}
