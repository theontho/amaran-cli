//! The subset of the user config the daylight code reads (mirrors the relevant fields of `Config` in `config.ts` /
//! `deviceControl/types.ts`). Deserializes straight from the config JSON; unknown fields are ignored.

use crate::types::MaxLux;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DaylightSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    /// Curve name as stored in the config (validated when used, like the TypeScript).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_curve: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cct_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cct_max: Option<f64>,
    /// BLE only: `Some(false)` clamps targets below a fixture's native minimum to that minimum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extend_cct_below_native: Option<bool>,
    /// BLE only: `Some(false)` clamps targets above a fixture's native maximum to that maximum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extend_cct_above_native: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intensity_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intensity_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_lux: Option<MaxLux>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weather: Option<bool>,
    /// Per-light brightness cap in percent, keyed by node id / light key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circadian_max_by_light: Option<BTreeMap<String, f64>>,
}
