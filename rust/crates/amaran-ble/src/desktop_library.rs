//! Amaran Desktop library import (port of `desktopLibrary.ts`).
//!
//! Reads quickshots, workspaces, groups and effect presets from a Desktop
//! SQLite database (through [`desktop_rows`]) and converts them into a
//! [`LibraryImport`] plan for the local library. Nothing is applied to the
//! lights, and no credentials are imported. Records that cannot be reproduced
//! exactly on a configured fixture are reported as errors instead of guessed.

use std::collections::HashSet;
use std::path::Path;

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{Map, Value, json};

use amaran_mesh::capabilities::{capabilities, validate_action};
use amaran_mesh::effects::Effect;
use amaran_mesh::util::{iso_from_millis, js_round};
use amaran_mesh::{FixtureState, MeshConfig, MeshLight, Mode};

use crate::desktop::desktop_rows;
use crate::error::{BleError, Result};
use crate::library::{
    Collection, ImportEntry, ImportGroup, LibraryEntry, LibraryImport, validate_saved_state,
};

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

fn invalid(path: &str, message: impl std::fmt::Display) -> BleError {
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
    let unknown: Vec<String> = record
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .map(|key| format!("'{key}'"))
        .collect();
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

/// Desktop UUIDs: hex with optional dashes, compared without dashes in lower case.
fn id(path: &str, record: &Record, key: &str) -> Result<String> {
    let value = string(path, record, key)?;
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(invalid(&format!("{path}{key}"), "Invalid"));
    }
    Ok(value.replace('-', "").to_lowercase())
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

// ----- light states -----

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
    let observed_at = iso_time(updated)?;
    let intensity = js_round(intensity / 10.0) * 10.0;
    let mut state = FixtureState {
        sleep,
        intensity: intensity as u32,
        observed_at,
        ..FixtureState::default()
    };
    if let (0, Some(cct)) = (mode, cct) {
        let cct = js_round(cct / 100.0) * 100.0;
        let mut body = Map::new();
        body.insert("kelvin".into(), json!(cct));
        body.insert("brightness".into(), json!(intensity / 10.0));
        if capabilities(light).gm_support {
            let gm = match gm {
                Some(gm) if (0.0..=200.0).contains(&gm) => js_round((gm - 100.0) / 10.0) * 10.0,
                _ => return Err(BleError::msg("Expected Desktop tint in 0-200 units")),
            };
            body.insert("gm".into(), json!(gm));
            state.gm = Some(gm as i32);
        }
        validate_action(light, "cct", &body)?;
        state.mode = Mode::Cct;
        state.cct = Some(cct as u32);
    } else if let (1, Some(hue), Some(sat)) = (mode, hue, sat.or(saturation)) {
        let mut body = Map::new();
        body.insert("hue".into(), json!(hue));
        body.insert("saturation".into(), json!(sat));
        body.insert("brightness".into(), json!(intensity / 10.0));
        validate_action(light, "hsi", &body)?;
        state.mode = Mode::Hsi;
        state.hue = Some(js_round(hue) as u32);
        state.sat = Some(js_round(sat) as u32);
    } else {
        return Err(BleError::msg(format!(
            "Unsupported Desktop light mode {mode}; no settings guessed"
        )));
    }
    validate_saved_state(&state)?;
    Ok(state)
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    Int(Option<(f64, f64)>),
    Number(f64, f64),
}

const BASE: [(&str, Kind); 3] = [
    ("sleep", Kind::Bool),
    ("intensity", Kind::Int(Some((0.0, 100.0)))),
    ("frequency", Kind::Int(Some((1.0, 10.0)))),
];
const CCT: [(&str, Kind); 2] = [("cct", Kind::Int(None)), ("gm", Kind::Number(0.0, 200.0))];
const HSI: [(&str, Kind); 2] = [
    ("hue", Kind::Number(0.0, 360.0)),
    ("sat", Kind::Number(0.0, 100.0)),
];
const SPEED: (&str, Kind) = ("speed", Kind::Int(Some((0.0, 10.0))));
const TRIGGER: (&str, Kind) = ("trigger_mode", Kind::Int(Some((0.0, 2.0))));
const EFFECT_MODE: (&str, Kind) = ("effect_mode", Kind::Int(Some((0.0, 1.0))));
const PALETTE: Kind = Kind::Int(Some((0.0, 2.0)));

/// The Desktop effect preset types (`DesktopEffects`) and their exact fields.
fn desktop_effect(kind: i64) -> Option<(Effect, Vec<(&'static str, Kind)>)> {
    let mut fields = BASE.to_vec();
    let effect = match kind {
        4 => {
            fields.extend(CCT);
            Effect::Paparazzi
        }
        5 => {
            fields.extend([SPEED, TRIGGER]);
            fields.extend(CCT);
            Effect::Lightning
        }
        6 | 8 => {
            fields.push(("cct_type", PALETTE));
            if kind == 6 { Effect::Tv } else { Effect::Fire }
        }
        9 | 10 => {
            fields.extend([TRIGGER, EFFECT_MODE]);
            fields.extend(CCT);
            fields.extend(HSI);
            if kind == 9 {
                Effect::Strobe
            } else {
                Effect::Explosion
            }
        }
        11 | 12 => {
            fields.extend([SPEED, TRIGGER, EFFECT_MODE]);
            fields.extend(CCT);
            fields.extend(HSI);
            if kind == 11 {
                Effect::FaultyBulb
            } else {
                Effect::Pulsing
            }
        }
        14 => {
            fields.push(("color", PALETTE));
            Effect::CopCar
        }
        16 => {
            fields.push(("sat", Kind::Number(0.0, 100.0)));
            Effect::PartyLights
        }
        17 => {
            fields.push(("type", PALETTE));
            Effect::Fireworks
        }
        _ => return None,
    };
    Some((effect, fields))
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
    let (effect, fields) = desktop_effect(kind)
        .ok_or_else(|| BleError::msg(format!("Unsupported Desktop effect type {kind}")))?;
    let record = object("data", value)?;
    let names: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
    strict_keys("data", record, &names)?;
    let mut sleep = false;
    let mut data: IndexMap<&str, f64> = IndexMap::new();
    for (name, kind) in fields {
        match kind {
            Kind::Bool => sleep = boolean("", record, name)?,
            Kind::Int(range) => {
                data.insert(name, bounded("", record, name, true, range)?);
            }
            Kind::Number(min, max) => {
                data.insert(name, bounded("", record, name, false, Some((min, max)))?);
            }
        }
    }
    let get = |name: &str| data.get(name).copied();
    let mut state = FixtureState {
        mode: Mode::Effect,
        effect: Some(effect),
        sleep,
        intensity: (data["intensity"] * 10.0) as u32,
        frequency: Some(data["frequency"] as u32),
        observed_at: iso_time(updated)?,
        ..FixtureState::default()
    };
    let speed = get("speed");
    let trigger = get("trigger_mode");
    let (mut hue, mut sat, mut kelvin, mut gm) = (None, None, None, None);
    if get("effect_mode") == Some(1.0) {
        hue = get("hue");
        sat = get("sat");
    } else if let Some(cct) = get("cct") {
        kelvin = Some(js_round(cct / 100.0) * 100.0);
        let tint = js_round((data["gm"] - 100.0) / 10.0) * 10.0;
        if capabilities(light).gm_support {
            gm = Some(tint);
        } else if tint != 0.0 {
            return Err(BleError::msg(format!(
                "{} cannot reproduce non-neutral G/M",
                light.name
            )));
        }
    }
    let palette = get("cct_type").or(get("color")).or(get("type"));
    if effect == Effect::PartyLights {
        sat = get("sat");
    }
    let mut body = Map::new();
    body.insert("name".into(), json!(effect.name()));
    body.insert("brightness".into(), json!(data["intensity"]));
    body.insert("frequency".into(), json!(data["frequency"]));
    for (key, value) in [
        ("speed", speed),
        ("trigger", trigger),
        ("kelvin", kelvin),
        ("gm", gm),
        ("hue", hue),
        ("saturation", sat),
        ("palette", palette),
    ] {
        if let Some(value) = value {
            body.insert(key.into(), json!(value));
        }
    }
    validate_action(light, "effect", &body)?;
    state.speed = speed.map(|value| value as u32);
    state.trigger = trigger.map(|value| value as u8);
    state.cct = kelvin.map(|value| value as u32);
    state.gm = gm.map(|value| value as i32);
    state.hue = hue.map(|value| js_round(value) as u32);
    state.sat = sat.map(|value| js_round(value) as u32);
    state.palette = palette.map(|value| value as u32);
    validate_saved_state(&state)?;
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

/// Plans an import from the Desktop database at `database` (`planDesktopImport`).
pub fn plan_desktop_import(
    database: &Path,
    config: &MeshConfig,
    prefix: Option<&str>,
) -> Result<DesktopImportReport> {
    plan_desktop_import_with(config, prefix, |query| desktop_rows(database, query))
}

/// [`plan_desktop_import`] over any row source: `read` answers the
/// `SELECT … FROM table` queries with JSON objects, like `sqlite3 -json`.
pub fn plan_desktop_import_with(
    config: &MeshConfig,
    prefix: Option<&str>,
    read: impl Fn(&str) -> Result<Vec<Value>>,
) -> Result<DesktopImportReport> {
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
    let fixtures = rows(&read, "fixtures", "uuid, mac_address, code", |path, row| {
        Ok(Fixture {
            uuid: id(path, row, "uuid")?,
            mac_address: string(path, row, "mac_address")?,
            code: string(path, row, "code")?,
        })
    })?;
    let mut mapping: IndexMap<String, &MeshLight> = IndexMap::new();
    for fixture in &fixtures {
        let compact = compact_mac(&fixture.mac_address);
        if let Some(light) = config
            .lights
            .iter()
            .find(|item| compact_mac(&item.mac) == compact)
        {
            let tail = &compact[compact.len().saturating_sub(6)..];
            mapping.insert(format!("{}-{tail}", fixture.code).to_uppercase(), light);
            mapping.insert(fixture.uuid.to_uppercase(), light);
        }
    }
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
    let mut presets = rows(
        &read,
        "presets",
        "id, category, type, name, data, update_time",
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
    presets.sort_by(|a, b| {
        a.update_time
            .unwrap_or(0.0)
            .total_cmp(&b.update_time.unwrap_or(0.0))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut errors = Vec::new();
    let mut warnings = vec![
        "Desktop scenes are workspaces, not lighting snapshots; they are imported as local groups. Native subscriptions and fan profiles are not changed."
            .to_owned(),
    ];
    let mut plan = LibraryImport::default();
    let mut preset_names: HashSet<String> = HashSet::new();
    let mut imported_name = |name: &str| {
        let base = format!("{prefix}: {name}");
        let mut candidate = slice_utf16(&base, 80).to_owned();
        let mut duplicate = 2;
        while preset_names.contains(&candidate.to_lowercase()) {
            let suffix = format!(" ({duplicate})");
            candidate = format!("{}{suffix}", slice_utf16(&base, 80 - suffix.len()));
            duplicate += 1;
        }
        preset_names.insert(candidate.to_lowercase());
        candidate
    };
    let light_for = |name: &str| {
        mapping
            .get(&name.to_uppercase())
            .copied()
            .ok_or_else(|| BleError::msg(format!("Unmapped fixture {name}")))
    };
    let resolve = |names: Vec<&str>| -> Result<Vec<String>> {
        let mut keys: Vec<String> = Vec::new();
        for name in names {
            let key = &light_for(name)?.key;
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        Ok(keys)
    };

    for scene in &scenes {
        let members = scene_details
            .iter()
            .filter(|item| item.owner == scene.uuid)
            .map(|item| item.node_name.as_str())
            .collect();
        match resolve(members) {
            Ok(members) => plan.groups.push(ImportGroup {
                id: format!("group:desktop:scene:{}", scene.uuid),
                name: format!("{prefix}: workspace {}", scene.name),
                members,
            }),
            Err(error) => errors.push(format!("Workspace {}: {error}", scene.name)),
        }
    }
    for group in &groups {
        let scene_uuid = group.scene_uuid.replace('-', "").to_lowercase();
        let workspace = scenes.iter().find(|item| item.uuid == scene_uuid);
        let members: Vec<&str> = group_details
            .iter()
            .filter(|item| item.owner == group.named.uuid)
            .map(|item| item.node_name.as_str())
            .collect();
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
    for shot in &shots {
        let entry = (|| -> Result<LibraryEntry> {
            let mut states = IndexMap::new();
            let rows: Vec<&ShotDetail> = details
                .iter()
                .filter(|item| item.quick_shot_id == shot.uuid)
                .collect();
            if rows.is_empty() {
                return Err(BleError::msg("No fixture states"));
            }
            for row in rows {
                let light = light_for(&row.node_name)?;
                if states.contains_key(&light.key) {
                    return Err(BleError::msg(format!("Duplicate fixture {}", light.key)));
                }
                let updated = if row.update_time == 0.0 {
                    shot.update_time
                } else {
                    row.update_time
                };
                let state = desktop_state(
                    light,
                    row.light_mode,
                    &parse_json(&row.parameters)?,
                    updated,
                )?;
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
    for preset in &presets {
        if preset.category != 2 {
            warnings.push(format!(
                "Skipped Desktop preset {}: category {} is not an effect preset",
                preset.name, preset.category
            ));
            continue;
        }
        let selected = parse_json(&preset.data).and_then(|data| {
            let mut failures = Vec::new();
            for light in &config.lights {
                match desktop_effect_state(
                    light,
                    preset.kind,
                    &data,
                    preset.update_time.unwrap_or(0.0),
                ) {
                    Ok(state) => return Ok((light, state)),
                    Err(error) => failures.push(format!("{}: {error}", light.key)),
                }
            }
            Err(BleError::msg(format!(
                "No configured fixture can reproduce it ({})",
                if failures.is_empty() {
                    "no fixtures configured".to_owned()
                } else {
                    failures.join("; ")
                }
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
