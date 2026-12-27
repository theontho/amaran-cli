//! Persistent local library (port of `library.ts`): logical/native groups,
//! scenes, presets, quickshots, remembered steady states, manual override
//! expiry and the automatic-off flags used by automatic CCT.
//!
//! Stored as `library.json` in the BLE directory with the same schema as the
//! TypeScript daemon, so both implementations can read each other's files.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Bytes;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use amaran_mesh::storage::atomic_json;
use amaran_mesh::telink::validate_fan_rpm;
use amaran_mesh::{FanMode, FixtureState, Mode};

use crate::error::{BleError, Result};

pub const LIBRARY_FILE: &str = "library.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Collection {
    Scenes,
    Presets,
    Quickshots,
}

impl Collection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scenes => "scenes",
            Self::Presets => "presets",
            Self::Quickshots => "quickshots",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "scenes" => Some(Self::Scenes),
            "presets" => Some(Self::Presets),
            "quickshots" => Some(Self::Quickshots),
            _ => None,
        }
    }
    fn index(self) -> usize {
        match self {
            Self::Scenes => 0,
            Self::Presets => 1,
            Self::Quickshots => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub id: String,
    pub name: String,
    pub states: IndexMap<String, FixtureState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NativeStatus {
    Pending,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeGroup {
    pub address: u16,
    pub status: NativeStatus,
    pub managed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LightingGroup {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeGroup>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    version: u8,
    scenes: Vec<LibraryEntry>,
    presets: Vec<LibraryEntry>,
    quickshots: Vec<LibraryEntry>,
    groups: Vec<LightingGroup>,
    steady: IndexMap<String, FixtureState>,
    #[serde(default)]
    overrides: IndexMap<String, i64>,
    #[serde(default)]
    automatic_off: IndexMap<String, bool>,
    #[serde(default)]
    disconnected: IndexMap<String, bool>,
}

impl Default for Data {
    fn default() -> Self {
        Self {
            version: 1,
            scenes: Vec::new(),
            presets: Vec::new(),
            quickshots: Vec::new(),
            groups: Vec::new(),
            steady: IndexMap::new(),
            overrides: IndexMap::new(),
            automatic_off: IndexMap::new(),
            disconnected: IndexMap::new(),
        }
    }
}

impl Data {
    fn collection(&self, collection: Collection) -> &Vec<LibraryEntry> {
        match collection {
            Collection::Scenes => &self.scenes,
            Collection::Presets => &self.presets,
            Collection::Quickshots => &self.quickshots,
        }
    }
    fn collection_mut(&mut self, collection: Collection) -> &mut Vec<LibraryEntry> {
        match collection {
            Collection::Scenes => &mut self.scenes,
            Collection::Presets => &mut self.presets,
            Collection::Quickshots => &mut self.quickshots,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(BleError::msg("Invalid library version"));
        }
        for collection in [
            Collection::Scenes,
            Collection::Presets,
            Collection::Quickshots,
        ] {
            let entries = self.collection(collection);
            if entries.len() > 128 {
                return Err(BleError::msg(format!(
                    "{}: Array must contain at most 128 element(s)",
                    collection.as_str()
                )));
            }
            for entry in entries {
                normalize_name(&entry.name)?;
                for state in entry.states.values() {
                    validate_saved_state(state)?;
                }
            }
        }
        if self.groups.len() > 128 {
            return Err(BleError::msg(
                "groups: Array must contain at most 128 element(s)",
            ));
        }
        for group in &self.groups {
            normalize_name(&group.name)?;
            if group.members.len() > 128 {
                return Err(BleError::msg(
                    "Group members must contain at most 128 element(s)",
                ));
            }
            if let Some(native) = &group.native
                && (!(0xc000..=0xfeff).contains(&native.address) || native.managed.is_empty())
            {
                return Err(BleError::msg("Invalid native group configuration"));
            }
        }
        for state in self.steady.values() {
            validate_saved_state(state)?;
        }
        if self.overrides.values().any(|until| *until < 0) {
            return Err(BleError::msg("Override expiry must be nonnegative"));
        }
        Ok(())
    }
}

/// A group in a [`LibraryImport`] plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportGroup {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
}

/// A scene, preset or quickshot in a [`LibraryImport`] plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportEntry {
    pub collection: Collection,
    pub entry: LibraryEntry,
}

/// Records to merge into the library (`LibraryImport`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LibraryImport {
    pub groups: Vec<ImportGroup>,
    pub entries: Vec<ImportEntry>,
}

/// What [`LocalLibrary::import_library`] changed (or would change).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportChanges {
    pub applied: bool,
    pub created: u32,
    pub updated: u32,
    pub unchanged: u32,
}

#[derive(Default)]
struct ImportCounts {
    created: u32,
    updated: u32,
    unchanged: u32,
}

impl ImportCounts {
    /// `importLibrary`'s `merge`: rejects name conflicts with other records
    /// and updates only with `replace`; a changed record moves to the end.
    fn merge<T: Clone + PartialEq>(
        &mut self,
        items: &mut Vec<T>,
        incoming: T,
        key: impl Fn(&T) -> (&str, &str),
        replace: bool,
    ) -> Result<()> {
        let (id, name) = key(&incoming);
        let (id, name) = (id.to_owned(), name.to_owned());
        let lower = name.to_lowercase();
        if items.iter().any(|item| {
            let (item_id, item_name) = key(item);
            item_id != id && item_name.to_lowercase() == lower
        }) {
            return Err(BleError::msg(format!(
                "Import name conflicts with a local item: {name}"
            )));
        }
        let existing = items.iter().find(|item| key(item).0 == id);
        if existing == Some(&incoming) {
            self.unchanged += 1;
            return Ok(());
        }
        if existing.is_some() {
            if !replace {
                return Err(BleError::msg(format!(
                    "Import would update {name}; explicitly enable replacement"
                )));
            }
            self.updated += 1;
        } else {
            self.created += 1;
        }
        items.retain(|item| key(item).0 != id);
        items.push(incoming);
        Ok(())
    }
}

/// Trims and checks a display name (1..=80 characters).
pub fn normalize_name(value: &str) -> Result<String> {
    let trimmed = value.trim();
    let length = trimmed.chars().count();
    if length == 0 {
        return Err(BleError::msg("Name must contain at least 1 character(s)"));
    }
    if length > 80 {
        return Err(BleError::msg("Name must contain at most 80 character(s)"));
    }
    Ok(trimmed.to_owned())
}

fn is_iso_datetime(value: &str) -> bool {
    let bytes = value.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|b| b.iter().all(u8::is_ascii_digit))
    };
    if bytes.len() < 20 || !digits(0..4) || bytes[4] != b'-' || !digits(5..7) || bytes[7] != b'-' {
        return false;
    }
    if !digits(8..10)
        || bytes[10] != b'T'
        || !digits(11..13)
        || bytes[13] != b':'
        || !digits(14..16)
    {
        return false;
    }
    if bytes[16] != b':' || !digits(17..19) || !value.ends_with('Z') {
        return false;
    }
    let fraction = &value[19..value.len() - 1];
    fraction.is_empty()
        || (fraction.starts_with('.')
            && fraction.len() > 1
            && fraction[1..].bytes().all(|b| b.is_ascii_digit()))
}

/// `SavedStateSchema`: a remembered fixture state with every active-mode
/// parameter present and in range.
pub fn validate_saved_state(state: &FixtureState) -> Result<()> {
    let invalid = |field: &str| Err(BleError::msg(format!("Invalid saved state: {field}")));
    if state.intensity > 1000 {
        return invalid("intensity");
    }
    if state.cct.is_some_and(|cct| !(2300..=10000).contains(&cct)) {
        return invalid("cct");
    }
    if state.gm.is_some_and(|gm| !(-100..=100).contains(&gm)) {
        return invalid("gm");
    }
    if state.hue.is_some_and(|hue| hue > 360) {
        return invalid("hue");
    }
    if state.sat.is_some_and(|sat| sat > 100) {
        return invalid("sat");
    }
    if state.frequency.is_some_and(|f| !(1..=10).contains(&f)) {
        return invalid("frequency");
    }
    if state.speed.is_some_and(|speed| speed > 10) {
        return invalid("speed");
    }
    if state.trigger.is_some_and(|trigger| trigger > 2) {
        return invalid("trigger");
    }
    if state.palette.is_some_and(|palette| palette > 2) {
        return invalid("palette");
    }
    if !is_iso_datetime(&state.observed_at) {
        return invalid("observedAt");
    }
    if let Some(fan) = &state.fan {
        validate_fan_setting(fan.mode, fan.rpm)?;
    }
    let missing = match state.mode {
        Mode::Cct => state.cct.is_none(),
        Mode::Hsi => state.hue.is_none() || state.sat.is_none(),
        Mode::Effect => state.effect.is_none() || state.frequency.is_none(),
    };
    if missing {
        return Err(BleError::msg(
            "Saved state is missing active-mode parameters",
        ));
    }
    Ok(())
}

/// `FanSettingSchema` plus `validateFanRpm`.
pub fn validate_fan_setting(mode: FanMode, rpm: Option<u32>) -> Result<()> {
    if (mode == FanMode::Manual) != rpm.is_some() {
        return Err(BleError::msg(
            "Only manual fan mode requires an explicit RPM setpoint",
        ));
    }
    validate_fan_rpm(mode, rpm.map(f64::from))?;
    Ok(())
}

/// Whether two fixture states have identical lighting and fan parameters
/// (ignoring `observed_at`).
pub fn same_fixture_state(a: &FixtureState, b: &FixtureState) -> bool {
    a.sleep == b.sleep
        && a.intensity == b.intensity
        && a.mode == b.mode
        && a.cct == b.cct
        && a.gm == b.gm
        && a.hue == b.hue
        && a.sat == b.sat
        && a.effect == b.effect
        && a.frequency == b.frequency
        && a.speed == b.speed
        && a.trigger == b.trigger
        && a.palette == b.palette
        && a.fan == b.fan
}

/// Batched runtime-state mutations persisted in at most one disk commit
/// without cloning or re-validating scenes, presets, quickshots or groups.
#[derive(Debug, Default)]
pub struct RuntimeUpdate {
    pub steady: IndexMap<String, FixtureState>,
    pub overrides: IndexMap<String, i64>,
    pub automatic_off: IndexMap<String, bool>,
    pub disconnected: IndexMap<String, bool>,
}

#[derive(Serialize)]
struct OkEnvelope<'a, T: Serialize + ?Sized> {
    ok: bool,
    result: &'a T,
}

#[derive(Debug)]
struct LibraryState {
    data: Data,
    generation: u64,
    collection_json: [Option<(u64, Bytes)>; 3],
    groups_json: Option<(u64, Bytes)>,
}

impl LibraryState {
    fn new(data: Data) -> Self {
        Self {
            data,
            generation: 1,
            collection_json: [None, None, None],
            groups_json: None,
        }
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.collection_json = [None, None, None];
        self.groups_json = None;
    }
}

/// The local library. All methods are synchronous and persist before returning.
#[derive(Debug)]
pub struct LocalLibrary {
    state: Mutex<LibraryState>,
    health_generation: AtomicU64,
    filename: Option<PathBuf>,
}

impl Default for LocalLibrary {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl LocalLibrary {
    /// A library that is never written to disk.
    pub fn in_memory() -> Self {
        Self {
            state: Mutex::new(LibraryState::new(Data::default())),
            health_generation: AtomicU64::new(1),
            filename: None,
        }
    }

    /// Loads `<directory>/library.json` (an absent file is an empty library).
    pub fn open(directory: &Path) -> Result<Self> {
        let filename = directory.join(LIBRARY_FILE);
        let data = if filename.exists() {
            let data: Data = serde_json::from_str(&std::fs::read_to_string(&filename)?)?;
            data.validate()?;
            data
        } else {
            Data::default()
        };
        Ok(Self {
            state: Mutex::new(LibraryState::new(data)),
            health_generation: AtomicU64::new(1),
            filename: Some(filename),
        })
    }

    /// Monotonic counter incremented when groups, collections, or disconnected flags change.
    pub fn health_generation(&self) -> u64 {
        self.health_generation.load(Ordering::Acquire)
    }

    fn commit(&self, state: &mut LibraryState, next: Data) -> Result<()> {
        next.validate()?;
        if let Some(filename) = &self.filename {
            atomic_json(filename, &next)?;
        }
        state.data = next;
        state.invalidate();
        self.health_generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn update<T>(&self, change: impl FnOnce(&mut Data) -> Result<T>) -> Result<T> {
        let mut state = self.state.lock().unwrap();
        let mut next = state.data.clone();
        let result = change(&mut next)?;
        if next != state.data {
            self.commit(&mut state, next)?;
        }
        Ok(result)
    }

    pub fn list(&self, collection: Collection) -> Vec<LibraryEntry> {
        self.state
            .lock()
            .unwrap()
            .data
            .collection(collection)
            .clone()
    }

    /// Pre-serialized immutable `{"ok":true,"result":[...]}` payload for `GET /library/<collection>`.
    pub fn list_ok_json(&self, collection: Collection) -> Result<Bytes> {
        let mut state = self.state.lock().unwrap();
        let idx = collection.index();
        if let Some((generation, ref bytes)) = state.collection_json[idx]
            && generation == state.generation
        {
            return Ok(bytes.clone());
        }
        let bytes = Bytes::from(serde_json::to_vec(&OkEnvelope {
            ok: true,
            result: state.data.collection(collection).as_slice(),
        })?);
        state.collection_json[idx] = Some((state.generation, bytes.clone()));
        Ok(bytes)
    }

    fn find_in(data: &Data, collection: Collection, key: &str) -> Result<LibraryEntry> {
        let lower = key.to_lowercase();
        data.collection(collection)
            .iter()
            .find(|item| item.id == key || item.name.to_lowercase() == lower)
            .cloned()
            .ok_or_else(|| BleError::msg(format!("Unknown {} entry: {key}", collection.as_str())))
    }

    pub fn find(&self, collection: Collection, key: &str) -> Result<LibraryEntry> {
        Self::find_in(&self.state.lock().unwrap().data, collection, key)
    }

    pub fn save(
        &self,
        collection: Collection,
        name: Option<&str>,
        states: IndexMap<String, FixtureState>,
        key: Option<&str>,
    ) -> Result<LibraryEntry> {
        let normalized = normalize_name(name.ok_or_else(|| BleError::msg("Name is required"))?)?;
        self.update(|data| {
            let existing = key
                .map(|key| Self::find_in(data, collection, key))
                .transpose()?;
            if states.is_empty() {
                return Err(BleError::msg("Cannot save an empty lighting state"));
            }
            if collection == Collection::Presets && states.len() != 1 {
                return Err(BleError::msg("A preset stores exactly one fixture state"));
            }
            let lower = normalized.to_lowercase();
            let existing_id = existing.as_ref().map(|entry| entry.id.as_str());
            if data.collection(collection).iter().any(|item| {
                item.name.to_lowercase() == lower && Some(item.id.as_str()) != existing_id
            }) {
                return Err(BleError::msg(format!("Name already exists: {normalized}")));
            }
            for state in states.values() {
                validate_saved_state(state)?;
            }
            let entry = LibraryEntry {
                id: existing_id.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned),
                name: normalized.clone(),
                states,
            };
            let items = data.collection_mut(collection);
            items.retain(|item| item.id != entry.id);
            items.push(entry.clone());
            Ok(entry)
        })
    }

    pub fn delete(&self, collection: Collection, key: &str) -> Result<()> {
        self.update(|data| {
            let entry = Self::find_in(data, collection, key)?;
            data.collection_mut(collection)
                .retain(|item| item.id != entry.id);
            Ok(())
        })
    }

    pub fn groups(&self) -> Vec<LightingGroup> {
        self.state.lock().unwrap().data.groups.clone()
    }

    /// Pre-serialized immutable `{"ok":true,"result":[...]}` payload for `GET /groups`.
    pub fn groups_ok_json(&self) -> Result<Bytes> {
        let mut state = self.state.lock().unwrap();
        if let Some((generation, ref bytes)) = state.groups_json
            && generation == state.generation
        {
            return Ok(bytes.clone());
        }
        let bytes = Bytes::from(serde_json::to_vec(&OkEnvelope {
            ok: true,
            result: state.data.groups.as_slice(),
        })?);
        state.groups_json = Some((state.generation, bytes.clone()));
        Ok(bytes)
    }

    fn group_in(data: &Data, key: &str) -> Result<LightingGroup> {
        let lower = key.to_lowercase();
        data.groups
            .iter()
            .find(|item| item.id == key || item.name.to_lowercase() == lower)
            .cloned()
            .ok_or_else(|| BleError::msg(format!("Unknown group: {key}")))
    }

    pub fn group(&self, key: &str) -> Result<LightingGroup> {
        Self::group_in(&self.state.lock().unwrap().data, key)
    }

    pub fn create_group(&self, name: &str) -> Result<LightingGroup> {
        let normalized = normalize_name(name)?;
        self.update(|data| {
            let lower = normalized.to_lowercase();
            if data
                .groups
                .iter()
                .any(|item| item.name.to_lowercase() == lower)
            {
                return Err(BleError::msg(format!(
                    "Group name already exists: {normalized}"
                )));
            }
            let group = LightingGroup {
                id: format!("group:{}", uuid::Uuid::new_v4()),
                name: normalized.clone(),
                members: Vec::new(),
                native: None,
            };
            data.groups.push(group.clone());
            Ok(group)
        })
    }

    pub fn delete_group(&self, key: &str) -> Result<()> {
        self.update(|data| {
            let group = Self::group_in(data, key)?;
            if group.native.is_some() {
                return Err(BleError::msg(
                    "Disable native subscriptions before deleting the group",
                ));
            }
            data.groups.retain(|item| item.id != group.id);
            Ok(())
        })
    }

    fn replace_group(data: &mut Data, group: &LightingGroup) {
        for item in &mut data.groups {
            if item.id == group.id {
                *item = group.clone();
            }
        }
    }

    pub fn rename_group(&self, key: &str, name: &str) -> Result<LightingGroup> {
        self.update(|data| {
            let mut group = Self::group_in(data, key)?;
            let normalized = normalize_name(name)?;
            let lower = normalized.to_lowercase();
            if data
                .groups
                .iter()
                .any(|item| item.id != group.id && item.name.to_lowercase() == lower)
            {
                return Err(BleError::msg(format!(
                    "Group name already exists: {normalized}"
                )));
            }
            group.name = normalized;
            Self::replace_group(data, &group);
            Ok(group)
        })
    }

    pub fn update_group(&self, key: &str, member: &str, remove: bool) -> Result<()> {
        self.update(|data| {
            let mut group = Self::group_in(data, key)?;
            if group
                .native
                .as_ref()
                .is_some_and(|native| native.status == NativeStatus::Ready)
            {
                return Err(BleError::msg(
                    "Native membership changes must be synchronized with the fixtures",
                ));
            }
            if remove && !group.members.iter().any(|item| item == member) {
                return Err(BleError::msg(format!("{member} is not in {}", group.name)));
            }
            if remove {
                group.members.retain(|item| item != member);
            } else if !group.members.iter().any(|item| item == member) {
                group.members.push(member.to_owned());
            }
            Self::replace_group(data, &group);
            Ok(())
        })
    }

    pub fn set_native_group(
        &self,
        key: &str,
        native: Option<NativeGroup>,
    ) -> Result<LightingGroup> {
        self.update(|data| {
            let mut group = Self::group_in(data, key)?;
            group.native = native;
            Self::replace_group(data, &group);
            Ok(group)
        })
    }

    /// Merges an import plan (`importLibrary`). Without `apply` nothing is
    /// written; the counts say what would change. Existing records are only
    /// updated with `replace`, and groups with native subscriptions never are.
    pub fn import_library(
        &self,
        plan: &LibraryImport,
        apply: bool,
        replace: bool,
    ) -> Result<ImportChanges> {
        let mut state = self.state.lock().unwrap();
        let mut next = state.data.clone();
        let mut counts = ImportCounts::default();
        for incoming in &plan.groups {
            if next
                .groups
                .iter()
                .any(|item| item.id == incoming.id && item.native.is_some())
            {
                return Err(BleError::msg(format!(
                    "Disable native subscriptions before replacing imported group {}",
                    incoming.name
                )));
            }
            if incoming.members.len() > 128 {
                return Err(BleError::msg(
                    "Group members must contain at most 128 element(s)",
                ));
            }
            let group = LightingGroup {
                id: incoming.id.clone(),
                name: normalize_name(&incoming.name)?,
                members: incoming.members.clone(),
                native: None,
            };
            counts.merge(
                &mut next.groups,
                group,
                |item| (item.id.as_str(), item.name.as_str()),
                replace,
            )?;
        }
        for ImportEntry { collection, entry } in &plan.entries {
            for state in entry.states.values() {
                validate_saved_state(state)?;
            }
            let entry = LibraryEntry {
                id: entry.id.clone(),
                name: normalize_name(&entry.name)?,
                states: entry.states.clone(),
            };
            counts.merge(
                next.collection_mut(*collection),
                entry,
                |item| (item.id.as_str(), item.name.as_str()),
                replace,
            )?;
        }
        next.validate()?;
        if apply {
            self.commit(&mut state, next)?;
        }
        Ok(ImportChanges {
            applied: apply,
            created: counts.created,
            updated: counts.updated,
            unchanged: counts.unchanged,
        })
    }

    pub fn get_steady(&self, key: &str) -> Option<FixtureState> {
        self.state.lock().unwrap().data.steady.get(key).cloned()
    }

    /// Applies batched runtime mutations (`steady`, `overrides`, `automatic_off`,
    /// `disconnected`) with per-entry dirty checking and at most one disk commit.
    pub fn update_runtime(&self, patch: RuntimeUpdate) -> Result<()> {
        for state in patch.steady.values() {
            validate_saved_state(state)?;
        }
        let mut state = self.state.lock().unwrap();
        let data = &mut state.data;
        let steady_changed = patch.steady.iter().any(|(key, state)| {
            data.steady
                .get(key)
                .is_none_or(|existing| !same_fixture_state(existing, state))
        });
        let overrides_changed = patch
            .overrides
            .iter()
            .any(|(key, &until)| data.overrides.get(key) != Some(&until.max(0)));
        let automatic_off_changed = patch.automatic_off.iter().any(|(key, &off)| {
            if off {
                data.automatic_off.get(key) != Some(&true)
            } else {
                data.automatic_off.contains_key(key)
            }
        });
        let disconnected_changed = patch.disconnected.iter().any(|(key, &disconnected)| {
            if disconnected {
                data.disconnected.get(key) != Some(&true)
            } else {
                data.disconnected.contains_key(key)
            }
        });
        if !steady_changed && !overrides_changed && !automatic_off_changed && !disconnected_changed
        {
            return Ok(());
        }
        let prev_steady = steady_changed.then(|| data.steady.clone());
        let prev_overrides = overrides_changed.then(|| data.overrides.clone());
        let prev_automatic_off = automatic_off_changed.then(|| data.automatic_off.clone());
        let prev_disconnected = disconnected_changed.then(|| data.disconnected.clone());

        if steady_changed {
            for (key, state) in patch.steady {
                if data
                    .steady
                    .get(&key)
                    .is_none_or(|existing| !same_fixture_state(existing, &state))
                {
                    data.steady.insert(key, state);
                }
            }
        }
        if overrides_changed {
            for (key, until) in patch.overrides {
                let value = until.max(0);
                if data.overrides.get(&key) != Some(&value) {
                    data.overrides.insert(key, value);
                }
            }
        }
        if automatic_off_changed {
            for (key, off) in patch.automatic_off {
                if off {
                    data.automatic_off.insert(key, true);
                } else {
                    data.automatic_off.shift_remove(&key);
                }
            }
        }
        if disconnected_changed {
            for (key, disconnected) in patch.disconnected {
                if disconnected {
                    data.disconnected.insert(key, true);
                } else {
                    data.disconnected.shift_remove(&key);
                }
            }
        }
        if let Some(filename) = &self.filename
            && let Err(error) = atomic_json(filename, &*data)
        {
            if let Some(prev) = prev_steady {
                data.steady = prev;
            }
            if let Some(prev) = prev_overrides {
                data.overrides = prev;
            }
            if let Some(prev) = prev_automatic_off {
                data.automatic_off = prev;
            }
            if let Some(prev) = prev_disconnected {
                data.disconnected = prev;
            }
            return Err(error.into());
        }
        if disconnected_changed {
            self.health_generation.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    pub fn save_steady(&self, key: &str, state: &FixtureState) -> Result<()> {
        let mut patch = RuntimeUpdate::default();
        patch.steady.insert(key.to_owned(), state.clone());
        self.update_runtime(patch)
    }

    pub fn save_steady_batch(&self, steady: IndexMap<String, FixtureState>) -> Result<()> {
        self.update_runtime(RuntimeUpdate {
            steady,
            ..RuntimeUpdate::default()
        })
    }

    pub fn get_override(&self, key: &str) -> Option<i64> {
        self.state.lock().unwrap().data.overrides.get(key).copied()
    }

    pub fn set_override(&self, key: &str, until: i64) -> Result<()> {
        let mut patch = RuntimeUpdate::default();
        patch.overrides.insert(key.to_owned(), until);
        self.update_runtime(patch)
    }

    pub fn set_overrides_batch(&self, overrides: IndexMap<String, i64>) -> Result<()> {
        self.update_runtime(RuntimeUpdate {
            overrides,
            ..RuntimeUpdate::default()
        })
    }

    pub fn get_automatic_off(&self, key: &str) -> bool {
        self.state.lock().unwrap().data.automatic_off.get(key) == Some(&true)
    }

    pub fn set_automatic_off(&self, key: &str, off: bool) -> Result<()> {
        let mut patch = RuntimeUpdate::default();
        patch.automatic_off.insert(key.to_owned(), off);
        self.update_runtime(patch)
    }

    pub fn is_disconnected(&self, key: &str) -> bool {
        self.state.lock().unwrap().data.disconnected.get(key) == Some(&true)
    }

    pub fn set_disconnected(&self, key: &str, disconnected: bool) -> Result<()> {
        let mut patch = RuntimeUpdate::default();
        patch.disconnected.insert(key.to_owned(), disconnected);
        self.update_runtime(patch)
    }

    pub fn disconnected_keys(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .data
            .disconnected
            .iter()
            .filter(|&(_, &disconnected)| disconnected)
            .map(|(key, _)| key.clone())
            .collect()
    }
}
