//! Amaran Desktop library import (port of `desktopLibrary.ts`).
//!
//! Reads quickshots, workspaces, groups and effect presets from a Desktop
//! SQLite database (through [`DesktopDb`]) and converts them into a
//! [`LibraryImport`] plan for the local library. Nothing is applied to the
//! lights, and no credentials are imported. Records that cannot be reproduced
//! exactly on a configured fixture are reported as errors instead of guessed.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;

use indexmap::IndexMap;
use rusqlite::Row;
use rusqlite::types::ValueRef;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use amaran_mesh::effects::{COLOR_EFFECTS, Effect, TRIGGER_EFFECTS, WHITE_EFFECTS};
use amaran_mesh::packets::required_in_range;
use amaran_mesh::util::{iso_from_millis, js_round};
use amaran_mesh::{FixtureState, LightModel, MeshConfig, MeshLight, Mode};

use crate::desktop::DesktopDb;
use crate::error::{BleError, Result};
use crate::library::{
    Collection, ImportEntry, ImportGroup, LibraryEntry, LibraryImport, validate_saved_state,
};

const MIN_ISO_YEAR_MS: f64 = -62_167_219_200_000.0; // 0000-01-01T00:00:00.000Z
const MAX_ISO_YEAR_MS: f64 = 253_402_300_799_999.0; // 9999-12-31T23:59:59.999Z
const MODEL_ERROR_NAME_SENTINEL: &str = "\0__AMARAN_LIGHT_NAME__\0";

enum ModelErrorTemplate {
    Fixed(String),
    Single(String, String),
    Parts(Vec<String>),
}

impl ModelErrorTemplate {
    fn from_message(message: &str) -> Self {
        let Some(first) = message.find(MODEL_ERROR_NAME_SENTINEL) else {
            return Self::Fixed(message.to_owned());
        };
        let rest = &message[first + MODEL_ERROR_NAME_SENTINEL.len()..];
        if !rest.contains(MODEL_ERROR_NAME_SENTINEL) {
            return Self::Single(message[..first].to_owned(), rest.to_owned());
        }
        Self::Parts(
            message
                .split(MODEL_ERROR_NAME_SENTINEL)
                .map(str::to_owned)
                .collect(),
        )
    }

    fn write_formatted(&self, light_name: &str, out: &mut String) {
        match self {
            Self::Fixed(msg) => out.push_str(msg),
            Self::Single(prefix, suffix) => {
                out.push_str(prefix);
                out.push_str(light_name);
                out.push_str(suffix);
            }
            Self::Parts(parts) => {
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        out.push_str(light_name);
                    }
                    out.push_str(part);
                }
            }
        }
    }
}

/// The import plan with the records that were skipped (`errors`) and notes
/// about what is deliberately not imported (`warnings`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DesktopImportReport {
    pub plan: LibraryImport,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

// ----- zod-style record validation -----

type Record = Map<String, Value>;

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn sqlite_type_name(cell: ValueRef<'_>) -> &'static str {
    match cell {
        ValueRef::Null => "null",
        ValueRef::Integer(_) => "number",
        ValueRef::Real(f) => {
            if f.is_finite() {
                "number"
            } else {
                "null"
            }
        }
        ValueRef::Text(_) | ValueRef::Blob(_) => "string",
    }
}

fn invalid(path: &str, message: impl fmt::Display) -> BleError {
    BleError::msg(format!("{path}: {message}"))
}

fn object<'a>(path: &str, value: &'a Value) -> Result<&'a Record> {
    value.as_object().ok_or_else(|| {
        invalid(
            path,
            format!("Expected object, received {}", type_name(value)),
        )
    })
}

fn strict_keys(path: &str, record: &Record, allowed: &[&str]) -> Result<()> {
    let mut unknown = Vec::new();
    for key in record.keys() {
        if !allowed.contains(&key.as_str()) {
            unknown.push(format!("'{key}'"));
        }
    }
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(invalid(
            path,
            format!("Unrecognized key(s) in object: {}", unknown.join(", ")),
        ))
    }
}

fn field<'a>(path: &str, record: &'a Record, key: &str) -> Result<&'a Value> {
    record
        .get(key)
        .ok_or_else(|| invalid(&format!("{path}{key}"), "Required"))
}

fn expected(path: &str, key: &str, kind: &str, value: &Value) -> BleError {
    invalid(
        &format!("{path}{key}"),
        format!("Expected {kind}, received {}", type_name(value)),
    )
}

fn string(path: &str, record: &Record, key: &str) -> Result<String> {
    match field(path, record, key)? {
        Value::String(value) => Ok(value.clone()),
        other => Err(expected(path, key, "string", other)),
    }
}

fn boolean(path: &str, record: &Record, key: &str) -> Result<bool> {
    match field(path, record, key)? {
        Value::Bool(value) => Ok(*value),
        other => Err(expected(path, key, "boolean", other)),
    }
}

fn number_value(path: &str, key: &str, value: &Value) -> Result<f64> {
    match value {
        Value::Number(number) => Ok(number.as_f64().unwrap_or(f64::NAN)),
        other => Err(expected(path, key, "number", other)),
    }
}

fn number(path: &str, record: &Record, key: &str) -> Result<f64> {
    number_value(path, key, field(path, record, key)?)
}

fn optional_number(path: &str, record: &Record, key: &str) -> Result<Option<f64>> {
    record
        .get(key)
        .map(|value| number_value(path, key, value))
        .transpose()
}

/// A number, optionally required to be an integer and within `[min, max]`.
fn bounded(
    path: &str,
    record: &Record,
    key: &str,
    integer: bool,
    range: Option<(f64, f64)>,
) -> Result<f64> {
    let value = number(path, record, key)?;
    if integer && value.fract() != 0.0 {
        return Err(invalid(
            &format!("{path}{key}"),
            "Expected integer, received float",
        ));
    }
    if let Some((min, max)) = range {
        if value < min {
            return Err(invalid(
                &format!("{path}{key}"),
                format!("Number must be greater than or equal to {min}"),
            ));
        }
        if value > max {
            return Err(invalid(
                &format!("{path}{key}"),
                format!("Number must be less than or equal to {max}"),
            ));
        }
    }
    Ok(value)
}

fn normalize_id_str(table_path: &str, key: &str, value: &str) -> Result<String> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(invalid(&format!("{table_path}{key}"), "Invalid"));
    }
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b != b'-' {
            out.push(b.to_ascii_lowercase() as char);
        }
    }
    Ok(out)
}

/// Desktop UUIDs: hex with optional dashes, compared without dashes in lower case.
fn id(path: &str, record: &Record, key: &str) -> Result<String> {
    let value = string(path, record, key)?;
    normalize_id_str(path, key, &value)
}

/// `new Date(updated).toISOString()`.
fn iso_time(updated: f64) -> Result<String> {
    if !updated.is_finite() || updated.abs() > 8.64e15 {
        return Err(BleError::msg("Invalid time value"));
    }
    Ok(iso_from_millis(updated.trunc() as i64))
}

fn parse_json(text: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|error| BleError::msg(format!("Invalid JSON: {error}")))
}

fn cct_bounds(model: LightModel) -> (f64, f64) {
    match model {
        LightModel::AmaranRay120c => (2300.0, 10000.0),
        LightModel::Amaran150c => (2500.0, 7500.0),
        LightModel::Amaran200x | LightModel::Amaran200xS => (2700.0, 6500.0),
    }
}

fn model_supports_effect(model: LightModel, effect: Effect) -> bool {
    if model.is_color() {
        COLOR_EFFECTS.contains(&effect)
    } else {
        WHITE_EFFECTS.contains(&effect)
    }
}

// ----- light states -----

struct FastParams {
    cct: Option<f64>,
    gm: Option<f64>,
    intensity: f64,
    sleep: bool,
    hue: Option<f64>,
    sat: Option<f64>,
    saturation: Option<f64>,
}

impl<'de> Deserialize<'de> for FastParams {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct ParamsVisitor;

        impl<'de> Visitor<'de> for ParamsVisitor {
            type Value = FastParams;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("Desktop quickshot parameters object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut cct = None;
                let mut gm = None;
                let mut intensity = None;
                let mut sleep = None;
                let mut hue = None;
                let mut sat = None;
                let mut saturation = None;

                while let Some(key) = map.next_key::<&str>()? {
                    match key {
                        "cct" => cct = Some(map.next_value::<f64>()?),
                        "gm" => gm = Some(map.next_value::<f64>()?),
                        "intensity" => intensity = Some(map.next_value::<f64>()?),
                        "sleep" => sleep = Some(map.next_value::<bool>()?),
                        "hue" => hue = Some(map.next_value::<f64>()?),
                        "sat" => sat = Some(map.next_value::<f64>()?),
                        "saturation" => saturation = Some(map.next_value::<f64>()?),
                        other => return Err(de::Error::unknown_field(other, &[])),
                    }
                }

                let intensity = intensity.ok_or_else(|| de::Error::missing_field("intensity"))?;
                if intensity.fract() != 0.0 || !(0.0..=1000.0).contains(&intensity) {
                    return Err(de::Error::custom("invalid intensity"));
                }
                let sleep = sleep.ok_or_else(|| de::Error::missing_field("sleep"))?;
                Ok(FastParams {
                    cct,
                    gm,
                    intensity,
                    sleep,
                    hue,
                    sat,
                    saturation,
                })
            }
        }

        deserializer.deserialize_map(ParamsVisitor)
    }
}

fn build_desktop_state(
    light: &MeshLight,
    mode: i64,
    params: FastParams,
    updated: f64,
) -> Result<FixtureState> {
    let observed_at = iso_time(updated)?;
    let intensity = js_round(params.intensity / 10.0) * 10.0;
    let mut state = FixtureState {
        sleep: params.sleep,
        intensity: intensity as u32,
        observed_at,
        ..FixtureState::default()
    };
    if let (0, Some(cct_raw)) = (mode, params.cct) {
        let cct = js_round(cct_raw / 100.0) * 100.0;
        let is_color = light.model.is_color();
        if is_color {
            let gm = match params.gm {
                Some(gm) if (0.0..=200.0).contains(&gm) => js_round((gm - 100.0) / 10.0) * 10.0,
                _ => return Err(BleError::msg("Expected Desktop tint in 0-200 units")),
            };
            state.gm = Some(gm as i32);
        }
        let (cct_min, cct_max) = cct_bounds(light.model);
        if !(cct_min..=cct_max).contains(&cct) {
            required_in_range(Some(cct), &format!("{} CCT", light.name), cct_min, cct_max)?;
        }
        state.mode = Mode::Cct;
        state.cct = Some(cct as u32);
    } else if let (1, Some(hue), Some(sat)) = (mode, params.hue, params.sat.or(params.saturation)) {
        if !light.model.is_color() {
            return Err(amaran_mesh::Error::Invalid(format!(
                "{} does not support HSI",
                light.name
            ))
            .into());
        }
        if !(0.0..=360.0).contains(&hue) {
            required_in_range(Some(hue), "hue", 0.0, 360.0)?;
        }
        if !(0.0..=100.0).contains(&sat) {
            required_in_range(Some(sat), "saturation", 0.0, 100.0)?;
        }
        state.mode = Mode::Hsi;
        state.hue = Some(js_round(hue) as u32);
        state.sat = Some(js_round(sat) as u32);
    } else {
        return Err(BleError::msg(format!(
            "Unsupported Desktop light mode {mode}; no settings guessed"
        )));
    }
    if !(MIN_ISO_YEAR_MS..=MAX_ISO_YEAR_MS).contains(&updated) {
        validate_saved_state(&state)?;
    }
    Ok(state)
}

fn desktop_state_from_str(
    light: &MeshLight,
    mode: i64,
    parameters: &str,
    updated: f64,
) -> Result<FixtureState> {
    if let Ok(params) = serde_json::from_str::<FastParams>(parameters) {
        return build_desktop_state(light, mode, params, updated);
    }
    desktop_state(light, mode, &parse_json(parameters)?, updated)
}

/// Converts a Desktop quickshot light record (`light_mode` 0 = CCT, 1 = HSI)
/// into a saved state for `light` (`desktopState`). Desktop tint is 0-200
/// with 100 neutral; brightness is rounded to whole percent.
pub fn desktop_state(
    light: &MeshLight,
    mode: i64,
    value: &Value,
    updated: f64,
) -> Result<FixtureState> {
    let data = object("parameters", value)?;
    strict_keys(
        "parameters",
        data,
        &[
            "cct",
            "gm",
            "intensity",
            "sleep",
            "hue",
            "sat",
            "saturation",
        ],
    )?;
    let cct = optional_number("", data, "cct")?;
    let gm = optional_number("", data, "gm")?;
    let intensity = bounded("", data, "intensity", true, Some((0.0, 1000.0)))?;
    let sleep = boolean("", data, "sleep")?;
    let hue = optional_number("", data, "hue")?;
    let sat = optional_number("", data, "sat")?;
    let saturation = optional_number("", data, "saturation")?;
    build_desktop_state(
        light,
        mode,
        FastParams {
            cct,
            gm,
            intensity,
            sleep,
            hue,
            sat,
            saturation,
        },
        updated,
    )
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    Int(Option<(f64, f64)>),
    Number(f64, f64),
}

const SLEEP: (&str, Kind) = ("sleep", Kind::Bool);
const INTENSITY: (&str, Kind) = ("intensity", Kind::Int(Some((0.0, 100.0))));
const FREQUENCY: (&str, Kind) = ("frequency", Kind::Int(Some((1.0, 10.0))));
const CCT_FIELD: (&str, Kind) = ("cct", Kind::Int(None));
const GM_FIELD: (&str, Kind) = ("gm", Kind::Number(0.0, 200.0));
const HUE_FIELD: (&str, Kind) = ("hue", Kind::Number(0.0, 360.0));
const SAT_FIELD: (&str, Kind) = ("sat", Kind::Number(0.0, 100.0));
const SPEED: (&str, Kind) = ("speed", Kind::Int(Some((0.0, 10.0))));
const TRIGGER: (&str, Kind) = ("trigger_mode", Kind::Int(Some((0.0, 2.0))));
const EFFECT_MODE: (&str, Kind) = ("effect_mode", Kind::Int(Some((0.0, 1.0))));
const PALETTE: Kind = Kind::Int(Some((0.0, 2.0)));

const FIELDS_PAPARAZZI: &[(&str, Kind)] = &[SLEEP, INTENSITY, FREQUENCY, CCT_FIELD, GM_FIELD];
const FIELDS_LIGHTNING: &[(&str, Kind)] = &[
    SLEEP, INTENSITY, FREQUENCY, SPEED, TRIGGER, CCT_FIELD, GM_FIELD,
];
const FIELDS_CCT_TYPE: &[(&str, Kind)] = &[SLEEP, INTENSITY, FREQUENCY, ("cct_type", PALETTE)];
const FIELDS_STROBE_EXPLOSION: &[(&str, Kind)] = &[
    SLEEP,
    INTENSITY,
    FREQUENCY,
    TRIGGER,
    EFFECT_MODE,
    CCT_FIELD,
    GM_FIELD,
    HUE_FIELD,
    SAT_FIELD,
];
const FIELDS_FAULTY_PULSING: &[(&str, Kind)] = &[
    SLEEP,
    INTENSITY,
    FREQUENCY,
    SPEED,
    TRIGGER,
    EFFECT_MODE,
    CCT_FIELD,
    GM_FIELD,
    HUE_FIELD,
    SAT_FIELD,
];
const FIELDS_COP_CAR: &[(&str, Kind)] = &[SLEEP, INTENSITY, FREQUENCY, ("color", PALETTE)];
const FIELDS_PARTY_LIGHTS: &[(&str, Kind)] = &[SLEEP, INTENSITY, FREQUENCY, SAT_FIELD];
const FIELDS_FIREWORKS: &[(&str, Kind)] = &[SLEEP, INTENSITY, FREQUENCY, ("type", PALETTE)];

const NAMES_PAPARAZZI: &[&str] = &["sleep", "intensity", "frequency", "cct", "gm"];
const NAMES_LIGHTNING: &[&str] = &[
    "sleep",
    "intensity",
    "frequency",
    "speed",
    "trigger_mode",
    "cct",
    "gm",
];
const NAMES_CCT_TYPE: &[&str] = &["sleep", "intensity", "frequency", "cct_type"];
const NAMES_STROBE_EXPLOSION: &[&str] = &[
    "sleep",
    "intensity",
    "frequency",
    "trigger_mode",
    "effect_mode",
    "cct",
    "gm",
    "hue",
    "sat",
];
const NAMES_FAULTY_PULSING: &[&str] = &[
    "sleep",
    "intensity",
    "frequency",
    "speed",
    "trigger_mode",
    "effect_mode",
    "cct",
    "gm",
    "hue",
    "sat",
];
const NAMES_COP_CAR: &[&str] = &["sleep", "intensity", "frequency", "color"];
const NAMES_PARTY_LIGHTS: &[&str] = &["sleep", "intensity", "frequency", "sat"];
const NAMES_FIREWORKS: &[&str] = &["sleep", "intensity", "frequency", "type"];

struct DesktopEffectSpec {
    effect: Effect,
    fields: &'static [(&'static str, Kind)],
    names: &'static [&'static str],
}

/// The Desktop effect preset types (`DesktopEffects`) and their exact fields.
fn desktop_effect(kind: i64) -> Option<DesktopEffectSpec> {
    let spec = |effect, fields, names| {
        Some(DesktopEffectSpec {
            effect,
            fields,
            names,
        })
    };
    match kind {
        4 => spec(Effect::Paparazzi, FIELDS_PAPARAZZI, NAMES_PAPARAZZI),
        5 => spec(Effect::Lightning, FIELDS_LIGHTNING, NAMES_LIGHTNING),
        6 => spec(Effect::Tv, FIELDS_CCT_TYPE, NAMES_CCT_TYPE),
        8 => spec(Effect::Fire, FIELDS_CCT_TYPE, NAMES_CCT_TYPE),
        9 => spec(
            Effect::Strobe,
            FIELDS_STROBE_EXPLOSION,
            NAMES_STROBE_EXPLOSION,
        ),
        10 => spec(
            Effect::Explosion,
            FIELDS_STROBE_EXPLOSION,
            NAMES_STROBE_EXPLOSION,
        ),
        11 => spec(
            Effect::FaultyBulb,
            FIELDS_FAULTY_PULSING,
            NAMES_FAULTY_PULSING,
        ),
        12 => spec(Effect::Pulsing, FIELDS_FAULTY_PULSING, NAMES_FAULTY_PULSING),
        14 => spec(Effect::CopCar, FIELDS_COP_CAR, NAMES_COP_CAR),
        16 => spec(Effect::PartyLights, FIELDS_PARTY_LIGHTS, NAMES_PARTY_LIGHTS),
        17 => spec(Effect::Fireworks, FIELDS_FIREWORKS, NAMES_FIREWORKS),
        _ => None,
    }
}

/// Converts a Desktop effect preset (`presets.type`, `presets.data`) into a
/// saved effect state for `light` (`desktopEffectState`), validated against
/// the fixture's capabilities.
pub fn desktop_effect_state(
    light: &MeshLight,
    kind: i64,
    value: &Value,
    updated: f64,
) -> Result<FixtureState> {
    let DesktopEffectSpec {
        effect,
        fields,
        names,
    } = desktop_effect(kind)
        .ok_or_else(|| BleError::msg(format!("Unsupported Desktop effect type {kind}")))?;
    let record = object("data", value)?;
    strict_keys("data", record, names)?;
    let mut sleep = false;
    let mut intensity = 0.0;
    let mut frequency = 0.0;
    let mut cct = None;
    let mut gm_raw = None;
    let mut hue_raw = None;
    let mut sat_raw = None;
    let mut speed = None;
    let mut trigger = None;
    let mut effect_mode = None;
    let mut palette = None;

    for &(name, field_kind) in fields {
        match field_kind {
            Kind::Bool => sleep = boolean("", record, name)?,
            Kind::Int(range) => {
                let v = bounded("", record, name, true, range)?;
                match name {
                    "intensity" => intensity = v,
                    "frequency" => frequency = v,
                    "cct" => cct = Some(v),
                    "speed" => speed = Some(v),
                    "trigger_mode" => trigger = Some(v),
                    "effect_mode" => effect_mode = Some(v),
                    "cct_type" | "color" | "type" => palette = Some(v),
                    _ => {}
                }
            }
            Kind::Number(min, max) => {
                let v = bounded("", record, name, false, Some((min, max)))?;
                match name {
                    "gm" => gm_raw = Some(v),
                    "hue" => hue_raw = Some(v),
                    "sat" => sat_raw = Some(v),
                    _ => {}
                }
            }
        }
    }

    let observed_at = iso_time(updated)?;
    let is_color = light.model.is_color();
    let (mut hue, mut sat, mut kelvin, mut gm) = (None, None, None, None);
    if effect_mode == Some(1.0) {
        hue = hue_raw;
        sat = sat_raw;
    } else if let Some(cct_val) = cct {
        kelvin = Some(js_round(cct_val / 100.0) * 100.0);
        let tint = js_round((gm_raw.unwrap_or(100.0) - 100.0) / 10.0) * 10.0;
        if is_color {
            gm = Some(tint);
        } else if tint != 0.0 {
            return Err(BleError::msg(format!(
                "{} cannot reproduce non-neutral G/M",
                light.name
            )));
        }
    }
    if effect == Effect::PartyLights {
        sat = sat_raw;
    }

    // Validate in exact `validate_action(light, "effect", &body)` order.
    if let Some(k) = kelvin {
        let (cct_min, cct_max) = cct_bounds(light.model);
        if !(cct_min..=cct_max).contains(&k) {
            required_in_range(Some(k), &format!("{} CCT", light.name), cct_min, cct_max)?;
        }
    }
    if let Some(g) = gm {
        if !is_color {
            return Err(amaran_mesh::Error::Invalid(format!(
                "{} does not support G/M",
                light.name
            ))
            .into());
        }
        if !(-100.0..=100.0).contains(&g) {
            required_in_range(Some(g), "G/M", -100.0, 100.0)?;
        }
    }
    if !model_supports_effect(light.model, effect) {
        return Err(amaran_mesh::Error::Invalid(format!(
            "{} does not support {effect}",
            light.name
        ))
        .into());
    }
    if hue.is_some() || (sat.is_some() && effect != Effect::PartyLights) {
        if !is_color || !matches!(effect, Effect::FaultyBulb | Effect::Pulsing) {
            return Err(amaran_mesh::Error::Invalid(format!(
                "{} does not support HSI {effect}",
                light.name
            ))
            .into());
        }
        if let Some(h) = hue
            && !(0.0..=360.0).contains(&h)
        {
            required_in_range(Some(h), "hue", 0.0, 360.0)?;
        }
        if let Some(s) = sat
            && !(0.0..=100.0).contains(&s)
        {
            required_in_range(Some(s), "saturation", 0.0, 100.0)?;
        }
        if kelvin.is_some() || gm.is_some() {
            return Err(amaran_mesh::Error::Invalid(
                "An HSI effect cannot also specify CCT/G/M".to_owned(),
            )
            .into());
        }
    }
    if let Some(t) = trigger {
        if !TRIGGER_EFFECTS.contains(&effect) {
            return Err(
                amaran_mesh::Error::Invalid(format!("{effect} has no trigger mode")).into(),
            );
        }
        if !(0.0..=2.0).contains(&t) {
            required_in_range(Some(t), "trigger mode", 0.0, 2.0)?;
        }
    }

    let state = FixtureState {
        mode: Mode::Effect,
        effect: Some(effect),
        sleep,
        intensity: (intensity * 10.0) as u32,
        frequency: Some(frequency as u32),
        observed_at,
        speed: speed.map(|v| v as u32),
        trigger: trigger.map(|v| v as u8),
        cct: kelvin.map(|v| v as u32),
        gm: gm.map(|v| v as i32),
        hue: hue.map(|v| js_round(v) as u32),
        sat: sat.map(|v| js_round(v) as u32),
        palette: palette.map(|v| v as u32),
        ..FixtureState::default()
    };
    if !(MIN_ISO_YEAR_MS..=MAX_ISO_YEAR_MS).contains(&updated) {
        validate_saved_state(&state)?;
    }
    Ok(state)
}

// ----- database rows -----

struct Fixture {
    uuid: String,
    mac_address: String,
    code: String,
}

struct Named {
    uuid: String,
    name: String,
    update_time: f64,
}

struct Group {
    named: Named,
    scene_uuid: String,
}

struct Member {
    owner: String,
    node_name: String,
}

struct ShotDetail {
    quick_shot_id: String,
    node_name: String,
    light_mode: i64,
    parameters: String,
    update_time: f64,
}

struct Preset {
    id: String,
    category: i64,
    kind: i64,
    name: String,
    data: String,
    update_time: Option<f64>,
}

struct DesktopTables {
    fixtures: Vec<Fixture>,
    scenes: Vec<Named>,
    scene_details: Vec<Member>,
    groups: Vec<Group>,
    group_details: Vec<Member>,
    shots: Vec<Named>,
    details: Vec<ShotDetail>,
    presets: Vec<Preset>,
}

fn rows<T>(
    read: &impl Fn(&str) -> Result<Vec<Value>>,
    table: &str,
    columns: &str,
    parse: impl Fn(&str, &Record) -> Result<T>,
) -> Result<Vec<T>> {
    read(&format!("SELECT {columns} FROM {table}"))?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let path = format!("{table}[{index}]");
            parse(&format!("{path}."), object(&path, value)?)
        })
        .collect()
}

fn named(path: &str, row: &Record) -> Result<Named> {
    Ok(Named {
        uuid: id(path, row, "uuid")?,
        name: string(path, row, "name")?,
        update_time: number(path, row, "update_time")?,
    })
}

// ----- direct SQLite row readers (no serde_json::Value boxing) -----

fn sql_cell<'a>(row: &'a Row<'_>, idx: usize) -> Result<ValueRef<'a>> {
    row.get_ref(idx)
        .map_err(|error| BleError::msg(format!("SQLite cell read error: {error}")))
}

fn sql_expected(table: &str, index: usize, key: &str, kind: &str, cell: ValueRef<'_>) -> BleError {
    invalid(
        &format!("{table}[{index}].{key}"),
        format!("Expected {kind}, received {}", sqlite_type_name(cell)),
    )
}

fn sql_string(row: &Row<'_>, idx: usize, table: &str, index: usize, key: &str) -> Result<String> {
    match sql_cell(row, idx)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Ok(String::from_utf8_lossy(bytes).into_owned())
        }
        other => Err(sql_expected(table, index, key, "string", other)),
    }
}

fn sql_id(row: &Row<'_>, idx: usize, table: &str, index: usize, key: &str) -> Result<String> {
    match sql_cell(row, idx)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
                return Err(invalid(&format!("{table}[{index}].{key}"), "Invalid"));
            }
            let mut out = String::with_capacity(text.len());
            for b in text.bytes() {
                if b != b'-' {
                    out.push(b.to_ascii_lowercase() as char);
                }
            }
            Ok(out)
        }
        other => Err(sql_expected(table, index, key, "string", other)),
    }
}

fn sql_number(row: &Row<'_>, idx: usize, table: &str, index: usize, key: &str) -> Result<f64> {
    match sql_cell(row, idx)? {
        ValueRef::Integer(i) => Ok(i as f64),
        ValueRef::Real(f) if f.is_finite() => Ok(f),
        other => Err(sql_expected(table, index, key, "number", other)),
    }
}

fn sql_int(row: &Row<'_>, idx: usize, table: &str, index: usize, key: &str) -> Result<i64> {
    match sql_cell(row, idx)? {
        ValueRef::Integer(i) => Ok(i),
        ValueRef::Real(f) if f.is_finite() => {
            if f.fract() != 0.0 {
                return Err(invalid(
                    &format!("{table}[{index}].{key}"),
                    "Expected integer, received float",
                ));
            }
            Ok(f as i64)
        }
        other => Err(sql_expected(table, index, key, "number", other)),
    }
}

fn sql_opt_number(
    row: &Row<'_>,
    idx: usize,
    table: &str,
    index: usize,
    key: &str,
) -> Result<Option<f64>> {
    match sql_cell(row, idx)? {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(i) => Ok(Some(i as f64)),
        ValueRef::Real(f) if f.is_finite() => Ok(Some(f)),
        ValueRef::Real(_) => Ok(None),
        other => Err(sql_expected(table, index, key, "number", other)),
    }
}

fn read_tables_from_db(db: &DesktopDb) -> Result<DesktopTables> {
    let fixtures = db.query_map("SELECT uuid, mac_address, code FROM fixtures", |i, row| {
        Ok(Fixture {
            uuid: sql_id(row, 0, "fixtures", i, "uuid")?,
            mac_address: sql_string(row, 1, "fixtures", i, "mac_address")?,
            code: sql_string(row, 2, "fixtures", i, "code")?,
        })
    })?;
    let scenes = db.query_map("SELECT uuid, name, update_time FROM scenes", |i, row| {
        Ok(Named {
            uuid: sql_id(row, 0, "scenes", i, "uuid")?,
            name: sql_string(row, 1, "scenes", i, "name")?,
            update_time: sql_number(row, 2, "scenes", i, "update_time")?,
        })
    })?;
    let scene_details = db.query_map(
        "SELECT scene_uuid, node_name FROM scene_detail",
        |i, row| {
            Ok(Member {
                owner: sql_id(row, 0, "scene_detail", i, "scene_uuid")?,
                node_name: sql_string(row, 1, "scene_detail", i, "node_name")?,
            })
        },
    )?;
    let groups = db.query_map(
        "SELECT uuid, name, scene_uuid, update_time FROM groups",
        |i, row| {
            Ok(Group {
                named: Named {
                    uuid: sql_id(row, 0, "groups", i, "uuid")?,
                    name: sql_string(row, 1, "groups", i, "name")?,
                    update_time: sql_number(row, 3, "groups", i, "update_time")?,
                },
                scene_uuid: sql_string(row, 2, "groups", i, "scene_uuid")?,
            })
        },
    )?;
    let group_details = db.query_map(
        "SELECT group_uuid, node_name FROM group_detail",
        |i, row| {
            Ok(Member {
                owner: sql_id(row, 0, "group_detail", i, "group_uuid")?,
                node_name: sql_string(row, 1, "group_detail", i, "node_name")?,
            })
        },
    )?;
    let shots = db.query_map(
        "SELECT uuid, name, update_time FROM quick_shots",
        |i, row| {
            Ok(Named {
                uuid: sql_id(row, 0, "quick_shots", i, "uuid")?,
                name: sql_string(row, 1, "quick_shots", i, "name")?,
                update_time: sql_number(row, 2, "quick_shots", i, "update_time")?,
            })
        },
    )?;
    let details = db.query_map(
        "SELECT quick_shot_id, node_name, light_mode, parameters, update_time FROM quickshot_detail",
        |i, row| {
            Ok(ShotDetail {
                quick_shot_id: sql_id(row, 0, "quickshot_detail", i, "quick_shot_id")?,
                node_name: sql_string(row, 1, "quickshot_detail", i, "node_name")?,
                light_mode: sql_int(row, 2, "quickshot_detail", i, "light_mode")?,
                parameters: sql_string(row, 3, "quickshot_detail", i, "parameters")?,
                update_time: sql_number(row, 4, "quickshot_detail", i, "update_time")?,
            })
        },
    )?;
    let presets = db.query_map(
        "SELECT id, category, type, name, CASE WHEN category = 2 THEN data ELSE '' END AS data, update_time FROM presets",
        |i, row| {
            let name = sql_string(row, 3, "presets", i, "name")?.trim().to_owned();
            if name.is_empty() {
                return Err(invalid(
                    &format!("presets[{i}].name"),
                    "String must contain at least 1 character(s)",
                ));
            }
            Ok(Preset {
                id: sql_id(row, 0, "presets", i, "id")?,
                category: sql_int(row, 1, "presets", i, "category")?,
                kind: sql_int(row, 2, "presets", i, "type")?,
                name,
                data: sql_string(row, 4, "presets", i, "data")?,
                update_time: sql_opt_number(row, 5, "presets", i, "update_time")?,
            })
        },
    )?;
    Ok(DesktopTables {
        fixtures,
        scenes,
        scene_details,
        groups,
        group_details,
        shots,
        details,
        presets,
    })
}

fn compact_mac(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect::<String>()
        .to_uppercase()
}

/// `value.slice(0, length)` in UTF-16 code units (never splitting a character).
fn slice_utf16(value: &str, length: usize) -> &str {
    let mut units = 0;
    for (index, character) in value.char_indices() {
        units += character.len_utf16();
        if units > length {
            return &value[..index];
        }
    }
    value
}

fn validate_prefix(prefix: Option<&str>) -> Result<&str> {
    let prefix = prefix.unwrap_or("Desktop");
    let length = prefix.trim().encode_utf16().count();
    if length < 1 {
        return Err(BleError::msg(
            "prefix: String must contain at least 1 character(s)",
        ));
    }
    if length > 30 {
        return Err(BleError::msg(
            "prefix: String must contain at most 30 character(s)",
        ));
    }
    Ok(prefix)
}

/// Plans an import from the Desktop database at `database` (`planDesktopImport`).
pub fn plan_desktop_import(
    database: &Path,
    config: &MeshConfig,
    prefix: Option<&str>,
) -> Result<DesktopImportReport> {
    let prefix = validate_prefix(prefix)?;
    let db = DesktopDb::open(database)?;
    let tables = read_tables_from_db(&db)?;
    plan_desktop_import_tables(config, prefix, tables)
}

/// [`plan_desktop_import`] over any row source: `read` answers the
/// `SELECT … FROM table` queries with JSON objects, like `sqlite3 -json`.
pub fn plan_desktop_import_with(
    config: &MeshConfig,
    prefix: Option<&str>,
    read: impl Fn(&str) -> Result<Vec<Value>>,
) -> Result<DesktopImportReport> {
    let prefix = validate_prefix(prefix)?;
    let fixtures = rows(&read, "fixtures", "uuid, mac_address, code", |path, row| {
        Ok(Fixture {
            uuid: id(path, row, "uuid")?,
            mac_address: string(path, row, "mac_address")?,
            code: string(path, row, "code")?,
        })
    })?;
    let scenes = rows(&read, "scenes", "uuid, name, update_time", named)?;
    let scene_details = rows(
        &read,
        "scene_detail",
        "scene_uuid, node_name",
        |path, row| {
            Ok(Member {
                owner: id(path, row, "scene_uuid")?,
                node_name: string(path, row, "node_name")?,
            })
        },
    )?;
    let groups = rows(
        &read,
        "groups",
        "uuid, name, scene_uuid, update_time",
        |path, row| {
            Ok(Group {
                named: named(path, row)?,
                scene_uuid: string(path, row, "scene_uuid")?,
            })
        },
    )?;
    let group_details = rows(
        &read,
        "group_detail",
        "group_uuid, node_name",
        |path, row| {
            Ok(Member {
                owner: id(path, row, "group_uuid")?,
                node_name: string(path, row, "node_name")?,
            })
        },
    )?;
    let shots = rows(&read, "quick_shots", "uuid, name, update_time", named)?;
    let details = rows(
        &read,
        "quickshot_detail",
        "quick_shot_id, node_name, light_mode, parameters, update_time",
        |path, row| {
            Ok(ShotDetail {
                quick_shot_id: id(path, row, "quick_shot_id")?,
                node_name: string(path, row, "node_name")?,
                light_mode: bounded(path, row, "light_mode", true, None)? as i64,
                parameters: string(path, row, "parameters")?,
                update_time: number(path, row, "update_time")?,
            })
        },
    )?;
    let presets = rows(
        &read,
        "presets",
        "id, category, type, name, CASE WHEN category = 2 THEN data ELSE '' END AS data, update_time",
        |path, row| {
            let name = string(path, row, "name")?.trim().to_owned();
            if name.is_empty() {
                return Err(invalid(
                    &format!("{path}name"),
                    "String must contain at least 1 character(s)",
                ));
            }
            Ok(Preset {
                id: id(path, row, "id")?,
                category: bounded(path, row, "category", true, None)? as i64,
                kind: bounded(path, row, "type", true, None)? as i64,
                name,
                data: string(path, row, "data")?,
                update_time: match field(path, row, "update_time")? {
                    Value::Null => None,
                    value => Some(number_value(path, "update_time", value)?),
                },
            })
        },
    )?;
    plan_desktop_import_tables(
        config,
        prefix,
        DesktopTables {
            fixtures,
            scenes,
            scene_details,
            groups,
            group_details,
            shots,
            details,
            presets,
        },
    )
}

fn plan_desktop_import_tables(
    config: &MeshConfig,
    prefix: &str,
    mut tables: DesktopTables,
) -> Result<DesktopImportReport> {
    let mut light_by_mac: HashMap<String, &MeshLight> = HashMap::with_capacity(config.lights.len());
    for item in &config.lights {
        light_by_mac.entry(compact_mac(&item.mac)).or_insert(item);
    }
    let mut mapping: HashMap<String, &MeshLight> =
        HashMap::with_capacity(tables.fixtures.len() * 2);
    for fixture in &tables.fixtures {
        let compact = compact_mac(&fixture.mac_address);
        if let Some(&light) = light_by_mac.get(&compact) {
            let tail = &compact[compact.len().saturating_sub(6)..];
            mapping.insert(format!("{}-{tail}", fixture.code).to_uppercase(), light);
            mapping.insert(fixture.uuid.to_uppercase(), light);
        }
    }

    tables.presets.sort_by(|a, b| {
        a.update_time
            .unwrap_or(0.0)
            .total_cmp(&b.update_time.unwrap_or(0.0))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut scene_by_uuid: HashMap<&str, &Named> = HashMap::with_capacity(tables.scenes.len());
    for scene in &tables.scenes {
        scene_by_uuid.entry(scene.uuid.as_str()).or_insert(scene);
    }
    let mut scene_details_by_scene: HashMap<&str, Vec<&str>> =
        HashMap::with_capacity(tables.scenes.len());
    for detail in &tables.scene_details {
        scene_details_by_scene
            .entry(detail.owner.as_str())
            .or_default()
            .push(detail.node_name.as_str());
    }
    let mut group_details_by_group: HashMap<&str, Vec<&str>> =
        HashMap::with_capacity(tables.groups.len());
    for detail in &tables.group_details {
        group_details_by_group
            .entry(detail.owner.as_str())
            .or_default()
            .push(detail.node_name.as_str());
    }
    let mut details_by_shot: HashMap<&str, Vec<&ShotDetail>> =
        HashMap::with_capacity(tables.shots.len());
    for detail in &tables.details {
        details_by_shot
            .entry(detail.quick_shot_id.as_str())
            .or_default()
            .push(detail);
    }

    let mut errors = Vec::new();
    let mut warnings = vec![
        "Desktop scenes are workspaces, not lighting snapshots; they are imported as local groups. Native subscriptions and fan profiles are not changed."
            .to_owned(),
    ];
    let mut plan = LibraryImport::default();
    let mut preset_names: HashSet<String> = HashSet::with_capacity(tables.presets.len());
    let mut next_duplicate_by_base: HashMap<String, usize> = HashMap::new();
    let mut imported_name = |name: &str| {
        let base = format!("{prefix}: {name}");
        let trimmed_base = slice_utf16(&base, 80);
        let mut candidate = trimmed_base.to_owned();
        let base_key = trimmed_base.to_lowercase();
        let mut lower = base_key.clone();
        if preset_names.contains(&lower) {
            let can_reuse_counter =
                trimmed_base.encode_utf16().count() == base_key.encode_utf16().count();
            let mut duplicate = if can_reuse_counter {
                *next_duplicate_by_base.get(&base_key).unwrap_or(&2)
            } else {
                2
            };
            while preset_names.contains(&lower) {
                let suffix = format!(" ({duplicate})");
                candidate = format!("{}{suffix}", slice_utf16(&base, 80 - suffix.len()));
                lower = candidate.to_lowercase();
                duplicate += 1;
            }
            if can_reuse_counter {
                next_duplicate_by_base.insert(base_key, duplicate);
            }
        }
        preset_names.insert(lower);
        candidate
    };
    let light_for = |name: &str| {
        mapping
            .get(&name.to_uppercase())
            .copied()
            .ok_or_else(|| BleError::msg(format!("Unmapped fixture {name}")))
    };
    let resolve = |names: &[&str]| -> Result<Vec<String>> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(names.len());
        let mut keys: Vec<String> = Vec::with_capacity(names.len());
        for &name in names {
            let key = light_for(name)?.key.as_str();
            if seen.insert(key) {
                keys.push(key.to_owned());
            }
        }
        Ok(keys)
    };

    for scene in &tables.scenes {
        let members = scene_details_by_scene
            .get(scene.uuid.as_str())
            .map_or(&[][..], Vec::as_slice);
        match resolve(members) {
            Ok(members) => plan.groups.push(ImportGroup {
                id: format!("group:desktop:scene:{}", scene.uuid),
                name: format!("{prefix}: workspace {}", scene.name),
                members,
            }),
            Err(error) => errors.push(format!("Workspace {}: {error}", scene.name)),
        }
    }
    for group in &tables.groups {
        let scene_uuid = group.scene_uuid.replace('-', "").to_lowercase();
        let workspace = scene_by_uuid.get(scene_uuid.as_str()).copied();
        let members = group_details_by_group
            .get(group.named.uuid.as_str())
            .map_or(&[][..], Vec::as_slice);
        if members.is_empty() {
            warnings.push(format!(
                "Skipped empty or implicit Desktop group {}; membership was not guessed",
                group.named.name
            ));
            continue;
        }
        match resolve(members) {
            Ok(members) => plan.groups.push(ImportGroup {
                id: format!("group:desktop:group:{}", group.named.uuid),
                name: format!(
                    "{prefix}: {}{}",
                    workspace.map_or_else(String::new, |item| format!("{} / ", item.name)),
                    group.named.name
                ),
                members,
            }),
            Err(error) => errors.push(format!("Group {}: {error}", group.named.name)),
        }
    }
    for shot in &tables.shots {
        let entry = (|| -> Result<LibraryEntry> {
            let rows = details_by_shot
                .get(shot.uuid.as_str())
                .map_or(&[][..], Vec::as_slice);
            if rows.is_empty() {
                return Err(BleError::msg("No fixture states"));
            }
            let mut states = IndexMap::with_capacity(rows.len());
            for &row in rows {
                let light = light_for(&row.node_name)?;
                if states.contains_key(&light.key) {
                    return Err(BleError::msg(format!("Duplicate fixture {}", light.key)));
                }
                let updated = if row.update_time == 0.0 {
                    shot.update_time
                } else {
                    row.update_time
                };
                let state =
                    desktop_state_from_str(light, row.light_mode, &row.parameters, updated)?;
                states.insert(light.key.clone(), state);
            }
            Ok(LibraryEntry {
                id: format!("desktop:quickshot:{}", shot.uuid),
                name: format!("{prefix}: {}", shot.name),
                states,
            })
        })();
        match entry {
            Ok(entry) => plan.entries.push(ImportEntry {
                collection: Collection::Quickshots,
                entry,
            }),
            Err(error) => errors.push(format!("Quickshot {}: {error}", shot.name)),
        }
    }

    let mut first_light_by_model: Vec<(&MeshLight, MeshLight)> = Vec::with_capacity(4);
    let mut seen_models: Vec<LightModel> = Vec::with_capacity(4);
    for light in &config.lights {
        if !seen_models.contains(&light.model) {
            seen_models.push(light.model);
            let mut probe = light.clone();
            probe.name = MODEL_ERROR_NAME_SENTINEL.to_owned();
            first_light_by_model.push((light, probe));
        }
    }

    let mut model_templates: Vec<(LightModel, ModelErrorTemplate)> = Vec::with_capacity(4);
    for preset in &tables.presets {
        if preset.category != 2 {
            warnings.push(format!(
                "Skipped Desktop preset {}: category {} is not an effect preset",
                preset.name, preset.category
            ));
            continue;
        }
        let selected = parse_json(&preset.data).and_then(|data| {
            let updated = preset.update_time.unwrap_or(0.0);
            let can_use_template =
                !preset.data.contains("__AMARAN_LIGHT_NAME__") && !preset.data.contains("\\u");
            model_templates.clear();
            for (real_light, probe_light) in &first_light_by_model {
                let target = if can_use_template {
                    probe_light
                } else {
                    *real_light
                };
                match desktop_effect_state(target, preset.kind, &data, updated) {
                    Ok(state) => return Ok((*real_light, state)),
                    Err(error) if can_use_template => {
                        model_templates.push((
                            real_light.model,
                            ModelErrorTemplate::from_message(&error.to_string()),
                        ));
                    }
                    Err(_) => {}
                }
            }
            if config.lights.is_empty() {
                return Err(BleError::msg(
                    "No configured fixture can reproduce it (no fixtures configured)",
                ));
            }
            let mut joined = String::with_capacity(config.lights.len() * 48);
            if can_use_template {
                for (i, light) in config.lights.iter().enumerate() {
                    if i > 0 {
                        joined.push_str("; ");
                    }
                    joined.push_str(&light.key);
                    joined.push_str(": ");
                    if let Some((_, template)) = model_templates
                        .iter()
                        .find(|(model, _)| *model == light.model)
                    {
                        template.write_formatted(&light.name, &mut joined);
                    } else if let Err(error) =
                        desktop_effect_state(light, preset.kind, &data, updated)
                    {
                        joined.push_str(&error.to_string());
                    }
                }
            } else {
                let mut first = true;
                for light in &config.lights {
                    if let Err(error) = desktop_effect_state(light, preset.kind, &data, updated) {
                        if !first {
                            joined.push_str("; ");
                        }
                        first = false;
                        joined.push_str(&light.key);
                        joined.push_str(": ");
                        joined.push_str(&error.to_string());
                    }
                }
            }
            Err(BleError::msg(format!(
                "No configured fixture can reproduce it ({joined})"
            )))
        });
        match selected {
            Ok((light, state)) => plan.entries.push(ImportEntry {
                collection: Collection::Presets,
                entry: LibraryEntry {
                    id: format!("desktop:preset:{}", preset.id),
                    name: imported_name(&preset.name),
                    states: IndexMap::from([(light.key.clone(), state)]),
                },
            }),
            Err(error) => errors.push(format!("Effect preset {}: {error}", preset.name)),
        }
    }
    Ok(DesktopImportReport {
        plan,
        errors,
        warnings,
    })
}
