//! Persistent local library (port of `library.ts`): logical/native groups,
//! scenes, presets, quickshots, remembered steady states, manual override
//! expiry and the automatic-off flags used by automatic CCT.
//!
//! Stored as `library.json` in the BLE directory with the same schema as the
//! TypeScript daemon, so both implementations can read each other's files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

use axum::body::Bytes;
use indexmap::IndexMap;
use serde::ser::SerializeSeq;
use serde::{Deserialize, Serialize};

use amaran_mesh::storage::{atomic_write, to_json_text};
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

enum NameOwner {
    Single(String),
    Multiple,
}

/// Indexed working view over a library collection for O(1) ID and
/// case-insensitive name lookup during [`LocalLibrary::import_library`].
struct IndexedItems<T> {
    slots: Vec<Option<T>>,
    by_id: HashMap<String, usize>,
    by_name: HashMap<String, NameOwner>,
    live_len: usize,
}

impl<T: Clone + PartialEq> IndexedItems<T> {
    fn from_slice(items: &[T], extra: usize, key: impl Fn(&T) -> (&str, &str)) -> Self {
        let cap = items.len() + extra;
        let mut slots = Vec::with_capacity(cap);
        let mut by_id = HashMap::with_capacity(cap);
        let mut by_name: HashMap<String, NameOwner> = HashMap::with_capacity(cap);
        for (idx, item) in items.iter().enumerate() {
            let (id, name) = key(item);
            slots.push(Some(item.clone()));
            by_id.insert(id.to_owned(), idx);
            let lower = to_lower(name);
            by_name
                .entry(lower)
                .and_modify(|owner| *owner = NameOwner::Multiple)
                .or_insert_with(|| NameOwner::Single(id.to_owned()));
        }
        Self {
            slots,
            by_id,
            by_name,
            live_len: items.len(),
        }
    }

    fn get_by_id(&self, id: &str) -> Option<&T> {
        self.by_id.get(id).and_then(|&idx| self.slots[idx].as_ref())
    }

    /// `importLibrary`'s `merge`: rejects name conflicts with other records
    /// and updates only with `replace`; a changed record moves to the end.
    fn merge(
        &mut self,
        counts: &mut ImportCounts,
        incoming: T,
        key: impl Fn(&T) -> (&str, &str),
        replace: bool,
    ) -> Result<()> {
        let (id, name) = key(&incoming);
        let (id, name) = (id.to_owned(), name.to_owned());
        let lower = to_lower(&name);
        if let Some(owner) = self.by_name.get(&lower) {
            let conflict = match owner {
                NameOwner::Single(other_id) => other_id != &id,
                NameOwner::Multiple => true,
            };
            if conflict {
                return Err(BleError::msg(format!(
                    "Import name conflicts with a local item: {name}"
                )));
            }
        }
        if let Some(&idx) = self.by_id.get(&id) {
            let existing = self.slots[idx].as_ref().expect("indexed slot exists");
            if existing == &incoming {
                counts.unchanged += 1;
                return Ok(());
            }
            if !replace {
                return Err(BleError::msg(format!(
                    "Import would update {name}; explicitly enable replacement"
                )));
            }
            let old_lower = to_lower(key(existing).1);
            if old_lower != lower
                && let Some(NameOwner::Single(owner_id)) = self.by_name.get(&old_lower)
                && owner_id == &id
            {
                self.by_name.remove(&old_lower);
            }
            counts.updated += 1;
            self.slots[idx] = None;
            let new_idx = self.slots.len();
            self.slots.push(Some(incoming));
            self.by_id.insert(id.clone(), new_idx);
            self.by_name.insert(lower, NameOwner::Single(id));
        } else {
            counts.created += 1;
            self.live_len += 1;
            let new_idx = self.slots.len();
            self.slots.push(Some(incoming));
            self.by_id.insert(id.clone(), new_idx);
            self.by_name.insert(lower, NameOwner::Single(id));
        }
        Ok(())
    }

    fn into_vec(self) -> Vec<T> {
        let mut out = Vec::with_capacity(self.live_len);
        for item in self.slots.into_iter().flatten() {
            out.push(item);
        }
        out
    }
}

enum EntrySlice<'a> {
    Borrowed(&'a [LibraryEntry]),
    FilteredAppend {
        base: &'a [LibraryEntry],
        skip_id: Option<&'a str>,
        append: Option<&'a LibraryEntry>,
    },
}

impl Serialize for EntrySlice<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Borrowed(slice) => slice.serialize(serializer),
            Self::FilteredAppend {
                base,
                skip_id,
                append,
            } => {
                let mut seq = serializer.serialize_seq(None)?;
                for item in *base {
                    if *skip_id != Some(item.id.as_str()) {
                        seq.serialize_element(item)?;
                    }
                }
                if let Some(entry) = append {
                    seq.serialize_element(entry)?;
                }
                seq.end()
            }
        }
    }
}

enum GroupSlice<'a> {
    Borrowed(&'a [LightingGroup]),
    FilteredAppend {
        base: &'a [LightingGroup],
        skip_id: Option<&'a str>,
        append: Option<&'a LightingGroup>,
    },
    Replaced {
        base: &'a [LightingGroup],
        replace_id: &'a str,
        replacement: &'a LightingGroup,
    },
}

impl Serialize for GroupSlice<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Borrowed(slice) => slice.serialize(serializer),
            Self::FilteredAppend {
                base,
                skip_id,
                append,
            } => {
                let mut seq = serializer.serialize_seq(None)?;
                for item in *base {
                    if *skip_id != Some(item.id.as_str()) {
                        seq.serialize_element(item)?;
                    }
                }
                if let Some(group) = append {
                    seq.serialize_element(group)?;
                }
                seq.end()
            }
            Self::Replaced {
                base,
                replace_id,
                replacement,
            } => {
                let mut seq = serializer.serialize_seq(Some(base.len()))?;
                for item in *base {
                    if item.id == *replace_id {
                        seq.serialize_element(replacement)?;
                    } else {
                        seq.serialize_element(item)?;
                    }
                }
                seq.end()
            }
        }
    }
}

/// Borrowed serialization overlay so disk JSON can be rendered under a shared
/// read lock without deep-cloning untouched collections.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DataView<'a> {
    version: u8,
    scenes: EntrySlice<'a>,
    presets: EntrySlice<'a>,
    quickshots: EntrySlice<'a>,
    groups: GroupSlice<'a>,
    steady: &'a IndexMap<String, FixtureState>,
    overrides: &'a IndexMap<String, i64>,
    automatic_off: &'a IndexMap<String, bool>,
    disconnected: &'a IndexMap<String, bool>,
}

impl<'a> DataView<'a> {
    fn from_data(data: &'a Data) -> Self {
        Self {
            version: data.version,
            scenes: EntrySlice::Borrowed(&data.scenes),
            presets: EntrySlice::Borrowed(&data.presets),
            quickshots: EntrySlice::Borrowed(&data.quickshots),
            groups: GroupSlice::Borrowed(&data.groups),
            steady: &data.steady,
            overrides: &data.overrides,
            automatic_off: &data.automatic_off,
            disconnected: &data.disconnected,
        }
    }

    fn set_collection(&mut self, collection: Collection, slice: EntrySlice<'a>) {
        match collection {
            Collection::Scenes => self.scenes = slice,
            Collection::Presets => self.presets = slice,
            Collection::Quickshots => self.quickshots = slice,
        }
    }
}

fn eq_lower(value: &str, lower: &str) -> bool {
    if value.is_ascii() {
        value.eq_ignore_ascii_case(lower)
    } else {
        value.to_lowercase() == lower
    }
}

fn to_lower(value: &str) -> String {
    if value.is_ascii() {
        value.to_ascii_lowercase()
    } else {
        value.to_lowercase()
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

impl RuntimeUpdate {
    pub fn is_empty(&self) -> bool {
        self.steady.is_empty()
            && self.overrides.is_empty()
            && self.automatic_off.is_empty()
            && self.disconnected.is_empty()
    }
}

#[derive(Serialize)]
struct OkEnvelope<'a, T: Serialize + ?Sized> {
    ok: bool,
    result: &'a T,
}

#[derive(Debug, Default)]
struct LibraryJsonCache {
    generation: u64,
    collection_json: [Option<(u64, Bytes)>; 3],
    groups_json: Option<(u64, Bytes)>,
}

impl LibraryJsonCache {
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.collection_json = [None, None, None];
        self.groups_json = None;
    }
}

/// The local library. All methods are synchronous and persist before returning.
///
/// Concurrent readers share `data`'s `RwLock` and never block on disk commits:
/// writers serialize on `write_lock`, render JSON under a shared read lock,
/// flush via `atomic_write` outside `data`, and then swap in-memory state under
/// a brief write lock.
#[derive(Debug)]
pub struct LocalLibrary {
    data: RwLock<Data>,
    write_lock: Mutex<()>,
    json_cache: Mutex<LibraryJsonCache>,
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
            data: RwLock::new(Data::default()),
            write_lock: Mutex::new(()),
            json_cache: Mutex::new(LibraryJsonCache {
                generation: 1,
                ..LibraryJsonCache::default()
            }),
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
            data: RwLock::new(data),
            write_lock: Mutex::new(()),
            json_cache: Mutex::new(LibraryJsonCache {
                generation: 1,
                ..LibraryJsonCache::default()
            }),
            health_generation: AtomicU64::new(1),
            filename: Some(filename),
        })
    }

    /// Monotonic counter incremented when groups, collections, or disconnected flags change.
    pub fn health_generation(&self) -> u64 {
        self.health_generation.load(Ordering::Acquire)
    }

    fn invalidate_structural(&self) {
        self.json_cache.lock().unwrap().invalidate();
        self.health_generation.fetch_add(1, Ordering::AcqRel);
    }

    fn flush_text(&self, text: Option<String>) -> Result<()> {
        if let (Some(filename), Some(text)) = (&self.filename, text) {
            atomic_write(filename, text.as_bytes())?;
        }
        Ok(())
    }

    pub fn list(&self, collection: Collection) -> Vec<LibraryEntry> {
        self.data.read().unwrap().collection(collection).clone()
    }

    /// Pre-serialized immutable `{"ok":true,"result":[...]}` payload for `GET /library/<collection>`.
    pub fn list_ok_json(&self, collection: Collection) -> Result<Bytes> {
        let data = self.data.read().unwrap();
        let mut cache = self.json_cache.lock().unwrap();
        let idx = collection.index();
        let generation = cache.generation;
        if let Some((cached_gen, ref bytes)) = cache.collection_json[idx]
            && cached_gen == generation
        {
            return Ok(bytes.clone());
        }
        let bytes = Bytes::from(serde_json::to_vec(&OkEnvelope {
            ok: true,
            result: data.collection(collection).as_slice(),
        })?);
        cache.collection_json[idx] = Some((generation, bytes.clone()));
        Ok(bytes)
    }

    fn find_in(data: &Data, collection: Collection, key: &str) -> Result<LibraryEntry> {
        let lower = to_lower(key);
        data.collection(collection)
            .iter()
            .find(|item| item.id == key || eq_lower(&item.name, &lower))
            .cloned()
            .ok_or_else(|| BleError::msg(format!("Unknown {} entry: {key}", collection.as_str())))
    }

    fn find_id_in<'a>(data: &'a Data, collection: Collection, key: &str) -> Result<&'a str> {
        let lower = to_lower(key);
        data.collection(collection)
            .iter()
            .find(|item| item.id == key || eq_lower(&item.name, &lower))
            .map(|item| item.id.as_str())
            .ok_or_else(|| BleError::msg(format!("Unknown {} entry: {key}", collection.as_str())))
    }

    pub fn find(&self, collection: Collection, key: &str) -> Result<LibraryEntry> {
        Self::find_in(&self.data.read().unwrap(), collection, key)
    }

    pub fn save(
        &self,
        collection: Collection,
        name: Option<&str>,
        states: IndexMap<String, FixtureState>,
        key: Option<&str>,
    ) -> Result<LibraryEntry> {
        let normalized = normalize_name(name.ok_or_else(|| BleError::msg("Name is required"))?)?;
        if states.is_empty() {
            return Err(BleError::msg("Cannot save an empty lighting state"));
        }
        if collection == Collection::Presets && states.len() != 1 {
            return Err(BleError::msg("A preset stores exactly one fixture state"));
        }
        for state in states.values() {
            validate_saved_state(state)?;
        }
        let lower = to_lower(&normalized);
        let _write = self.write_lock.lock().unwrap();
        let (entry, changed, serialized) = {
            let data = self.data.read().unwrap();
            let items = data.collection(collection);
            let existing_id = key
                .map(|key| Self::find_id_in(&data, collection, key))
                .transpose()?;
            if items
                .iter()
                .any(|item| eq_lower(&item.name, &lower) && Some(item.id.as_str()) != existing_id)
            {
                return Err(BleError::msg(format!("Name already exists: {normalized}")));
            }
            if existing_id.is_none() && items.len() >= 128 {
                return Err(BleError::msg(format!(
                    "{}: Array must contain at most 128 element(s)",
                    collection.as_str()
                )));
            }
            let entry = LibraryEntry {
                id: existing_id.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned),
                name: normalized,
                states,
            };
            let unchanged = items.last() == Some(&entry);
            let serialized = if !unchanged && self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                view.set_collection(
                    collection,
                    EntrySlice::FilteredAppend {
                        base: items,
                        skip_id: Some(entry.id.as_str()),
                        append: Some(&entry),
                    },
                );
                Some(to_json_text(&view)?)
            } else {
                None
            };
            (entry, !unchanged, serialized)
        };
        if changed {
            self.flush_text(serialized)?;
            {
                let mut data = self.data.write().unwrap();
                let items = data.collection_mut(collection);
                items.retain(|item| item.id != entry.id);
                items.push(entry.clone());
            }
            self.invalidate_structural();
        }
        Ok(entry)
    }

    pub fn delete(&self, collection: Collection, key: &str) -> Result<()> {
        let _write = self.write_lock.lock().unwrap();
        let (entry_id, serialized) = {
            let data = self.data.read().unwrap();
            let entry_id = Self::find_id_in(&data, collection, key)?.to_owned();
            let serialized = if self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                view.set_collection(
                    collection,
                    EntrySlice::FilteredAppend {
                        base: data.collection(collection),
                        skip_id: Some(entry_id.as_str()),
                        append: None,
                    },
                );
                Some(to_json_text(&view)?)
            } else {
                None
            };
            (entry_id, serialized)
        };
        self.flush_text(serialized)?;
        {
            let mut data = self.data.write().unwrap();
            data.collection_mut(collection)
                .retain(|item| item.id != entry_id);
        }
        self.invalidate_structural();
        Ok(())
    }

    pub fn groups(&self) -> Vec<LightingGroup> {
        self.data.read().unwrap().groups.clone()
    }

    /// Pre-serialized immutable `{"ok":true,"result":[...]}` payload for `GET /groups`.
    pub fn groups_ok_json(&self) -> Result<Bytes> {
        let data = self.data.read().unwrap();
        let mut cache = self.json_cache.lock().unwrap();
        let generation = cache.generation;
        if let Some((cached_gen, ref bytes)) = cache.groups_json
            && cached_gen == generation
        {
            return Ok(bytes.clone());
        }
        let bytes = Bytes::from(serde_json::to_vec(&OkEnvelope {
            ok: true,
            result: data.groups.as_slice(),
        })?);
        cache.groups_json = Some((generation, bytes.clone()));
        Ok(bytes)
    }

    fn group_in(data: &Data, key: &str) -> Result<LightingGroup> {
        let lower = to_lower(key);
        data.groups
            .iter()
            .find(|item| item.id == key || eq_lower(&item.name, &lower))
            .cloned()
            .ok_or_else(|| BleError::msg(format!("Unknown group: {key}")))
    }

    pub fn group(&self, key: &str) -> Result<LightingGroup> {
        Self::group_in(&self.data.read().unwrap(), key)
    }

    pub fn create_group(&self, name: &str) -> Result<LightingGroup> {
        let normalized = normalize_name(name)?;
        let lower = to_lower(&normalized);
        let _write = self.write_lock.lock().unwrap();
        let (group, serialized) = {
            let data = self.data.read().unwrap();
            if data.groups.iter().any(|item| eq_lower(&item.name, &lower)) {
                return Err(BleError::msg(format!(
                    "Group name already exists: {normalized}"
                )));
            }
            if data.groups.len() >= 128 {
                return Err(BleError::msg(
                    "groups: Array must contain at most 128 element(s)",
                ));
            }
            let group = LightingGroup {
                id: format!("group:{}", uuid::Uuid::new_v4()),
                name: normalized,
                members: Vec::new(),
                native: None,
            };
            let serialized = if self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                view.groups = GroupSlice::FilteredAppend {
                    base: &data.groups,
                    skip_id: None,
                    append: Some(&group),
                };
                Some(to_json_text(&view)?)
            } else {
                None
            };
            (group, serialized)
        };
        self.flush_text(serialized)?;
        self.data.write().unwrap().groups.push(group.clone());
        self.invalidate_structural();
        Ok(group)
    }

    pub fn delete_group(&self, key: &str) -> Result<()> {
        let _write = self.write_lock.lock().unwrap();
        let (group_id, serialized) = {
            let data = self.data.read().unwrap();
            let group = Self::group_in(&data, key)?;
            if group.native.is_some() {
                return Err(BleError::msg(
                    "Disable native subscriptions before deleting the group",
                ));
            }
            let serialized = if self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                view.groups = GroupSlice::FilteredAppend {
                    base: &data.groups,
                    skip_id: Some(group.id.as_str()),
                    append: None,
                };
                Some(to_json_text(&view)?)
            } else {
                None
            };
            (group.id, serialized)
        };
        self.flush_text(serialized)?;
        self.data
            .write()
            .unwrap()
            .groups
            .retain(|item| item.id != group_id);
        self.invalidate_structural();
        Ok(())
    }

    fn replace_group(data: &mut Data, group: &LightingGroup) {
        for item in &mut data.groups {
            if item.id == group.id {
                *item = group.clone();
            }
        }
    }

    pub fn rename_group(&self, key: &str, name: &str) -> Result<LightingGroup> {
        let normalized = normalize_name(name)?;
        let lower = to_lower(&normalized);
        let _write = self.write_lock.lock().unwrap();
        let (group, changed, serialized) = {
            let data = self.data.read().unwrap();
            let mut group = Self::group_in(&data, key)?;
            if data
                .groups
                .iter()
                .any(|item| item.id != group.id && eq_lower(&item.name, &lower))
            {
                return Err(BleError::msg(format!(
                    "Group name already exists: {normalized}"
                )));
            }
            let changed = group.name != normalized;
            group.name = normalized;
            let serialized = if changed && self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                view.groups = GroupSlice::Replaced {
                    base: &data.groups,
                    replace_id: group.id.as_str(),
                    replacement: &group,
                };
                Some(to_json_text(&view)?)
            } else {
                None
            };
            (group, changed, serialized)
        };
        if changed {
            self.flush_text(serialized)?;
            {
                let mut data = self.data.write().unwrap();
                Self::replace_group(&mut data, &group);
            }
            self.invalidate_structural();
        }
        Ok(group)
    }

    pub fn update_group(&self, key: &str, member: &str, remove: bool) -> Result<()> {
        let _write = self.write_lock.lock().unwrap();
        let (group, changed, serialized) = {
            let data = self.data.read().unwrap();
            let mut group = Self::group_in(&data, key)?;
            if group
                .native
                .as_ref()
                .is_some_and(|native| native.status == NativeStatus::Ready)
            {
                return Err(BleError::msg(
                    "Native membership changes must be synchronized with the fixtures",
                ));
            }
            let has_member = group.members.iter().any(|item| item == member);
            if remove && !has_member {
                return Err(BleError::msg(format!("{member} is not in {}", group.name)));
            }
            let changed = if remove {
                group.members.retain(|item| item != member);
                true
            } else if !has_member {
                if group.members.len() >= 128 {
                    return Err(BleError::msg(
                        "Group members must contain at most 128 element(s)",
                    ));
                }
                group.members.push(member.to_owned());
                true
            } else {
                false
            };
            let serialized = if changed && self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                view.groups = GroupSlice::Replaced {
                    base: &data.groups,
                    replace_id: group.id.as_str(),
                    replacement: &group,
                };
                Some(to_json_text(&view)?)
            } else {
                None
            };
            (group, changed, serialized)
        };
        if changed {
            self.flush_text(serialized)?;
            {
                let mut data = self.data.write().unwrap();
                Self::replace_group(&mut data, &group);
            }
            self.invalidate_structural();
        }
        Ok(())
    }

    pub fn set_native_group(
        &self,
        key: &str,
        native: Option<NativeGroup>,
    ) -> Result<LightingGroup> {
        if let Some(cfg) = &native
            && (!(0xc000..=0xfeff).contains(&cfg.address) || cfg.managed.is_empty())
        {
            return Err(BleError::msg("Invalid native group configuration"));
        }
        let _write = self.write_lock.lock().unwrap();
        let (group, changed, serialized) = {
            let data = self.data.read().unwrap();
            let mut group = Self::group_in(&data, key)?;
            let changed = group.native != native;
            group.native = native;
            let serialized = if changed && self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                view.groups = GroupSlice::Replaced {
                    base: &data.groups,
                    replace_id: group.id.as_str(),
                    replacement: &group,
                };
                Some(to_json_text(&view)?)
            } else {
                None
            };
            (group, changed, serialized)
        };
        if changed {
            self.flush_text(serialized)?;
            {
                let mut data = self.data.write().unwrap();
                Self::replace_group(&mut data, &group);
            }
            self.invalidate_structural();
        }
        Ok(group)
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
        // Pre-validate incoming records once before touching any lock.
        let mut prepared_groups = Vec::with_capacity(plan.groups.len());
        for incoming in &plan.groups {
            if incoming.members.len() > 128 {
                return Err(BleError::msg(
                    "Group members must contain at most 128 element(s)",
                ));
            }
            prepared_groups.push(LightingGroup {
                id: incoming.id.clone(),
                name: normalize_name(&incoming.name)?,
                members: incoming.members.clone(),
                native: None,
            });
        }
        let mut prepared_entries = Vec::with_capacity(plan.entries.len());
        let mut entry_counts = [0usize; 3];
        for ImportEntry { collection, entry } in &plan.entries {
            for state in entry.states.values() {
                validate_saved_state(state)?;
            }
            let normalized_entry = LibraryEntry {
                id: entry.id.clone(),
                name: normalize_name(&entry.name)?,
                states: entry.states.clone(),
            };
            match collection {
                Collection::Scenes => entry_counts[0] += 1,
                Collection::Presets => entry_counts[1] += 1,
                Collection::Quickshots => entry_counts[2] += 1,
            }
            prepared_entries.push((*collection, normalized_entry));
        }
        let _write = apply.then(|| self.write_lock.lock().unwrap());
        let (counts, next_groups, next_scenes, next_presets, next_quickshots, serialized) = {
            let data = self.data.read().unwrap();
            let mut counts = ImportCounts::default();

            let next_groups = if prepared_groups.is_empty() {
                None
            } else {
                let mut groups_idx =
                    IndexedItems::from_slice(&data.groups, prepared_groups.len(), |item| {
                        (item.id.as_str(), item.name.as_str())
                    });
                for group in prepared_groups {
                    if groups_idx
                        .get_by_id(&group.id)
                        .is_some_and(|item| item.native.is_some())
                    {
                        return Err(BleError::msg(format!(
                            "Disable native subscriptions before replacing imported group {}",
                            group.name
                        )));
                    }
                    groups_idx.merge(
                        &mut counts,
                        group,
                        |item| (item.id.as_str(), item.name.as_str()),
                        replace,
                    )?;
                }
                if groups_idx.live_len > 128 {
                    return Err(BleError::msg(
                        "groups: Array must contain at most 128 element(s)",
                    ));
                }
                Some(groups_idx.into_vec())
            };

            let mut scenes_idx: Option<IndexedItems<LibraryEntry>> = None;
            let mut presets_idx: Option<IndexedItems<LibraryEntry>> = None;
            let mut quickshots_idx: Option<IndexedItems<LibraryEntry>> = None;

            for (collection, entry) in prepared_entries {
                let idx = match collection {
                    Collection::Scenes => scenes_idx.get_or_insert_with(|| {
                        IndexedItems::from_slice(&data.scenes, entry_counts[0], |item| {
                            (item.id.as_str(), item.name.as_str())
                        })
                    }),
                    Collection::Presets => presets_idx.get_or_insert_with(|| {
                        IndexedItems::from_slice(&data.presets, entry_counts[1], |item| {
                            (item.id.as_str(), item.name.as_str())
                        })
                    }),
                    Collection::Quickshots => quickshots_idx.get_or_insert_with(|| {
                        IndexedItems::from_slice(&data.quickshots, entry_counts[2], |item| {
                            (item.id.as_str(), item.name.as_str())
                        })
                    }),
                };
                idx.merge(
                    &mut counts,
                    entry,
                    |item| (item.id.as_str(), item.name.as_str()),
                    replace,
                )?;
            }

            let finalize_collection = |idx: Option<IndexedItems<LibraryEntry>>,
                                       collection: Collection|
             -> Result<Option<Vec<LibraryEntry>>> {
                let Some(idx) = idx else {
                    return Ok(None);
                };
                if idx.live_len > 128 {
                    return Err(BleError::msg(format!(
                        "{}: Array must contain at most 128 element(s)",
                        collection.as_str()
                    )));
                }
                Ok(Some(idx.into_vec()))
            };

            let next_scenes = finalize_collection(scenes_idx, Collection::Scenes)?;
            let next_presets = finalize_collection(presets_idx, Collection::Presets)?;
            let next_quickshots = finalize_collection(quickshots_idx, Collection::Quickshots)?;

            let mutated = counts.created > 0 || counts.updated > 0;
            let serialized = if apply && mutated && self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                if let Some(groups) = &next_groups {
                    view.groups = GroupSlice::Borrowed(groups);
                }
                if let Some(scenes) = &next_scenes {
                    view.scenes = EntrySlice::Borrowed(scenes);
                }
                if let Some(presets) = &next_presets {
                    view.presets = EntrySlice::Borrowed(presets);
                }
                if let Some(quickshots) = &next_quickshots {
                    view.quickshots = EntrySlice::Borrowed(quickshots);
                }
                Some(to_json_text(&view)?)
            } else {
                None
            };

            (
                counts,
                next_groups,
                next_scenes,
                next_presets,
                next_quickshots,
                serialized,
            )
        };

        if apply && (counts.created > 0 || counts.updated > 0) {
            self.flush_text(serialized)?;
            {
                let mut data = self.data.write().unwrap();
                if let Some(groups) = next_groups {
                    data.groups = groups;
                }
                if let Some(scenes) = next_scenes {
                    data.scenes = scenes;
                }
                if let Some(presets) = next_presets {
                    data.presets = presets;
                }
                if let Some(quickshots) = next_quickshots {
                    data.quickshots = quickshots;
                }
            }
            self.invalidate_structural();
        }

        Ok(ImportChanges {
            applied: apply,
            created: counts.created,
            updated: counts.updated,
            unchanged: counts.unchanged,
        })
    }

    pub fn get_steady(&self, key: &str) -> Option<FixtureState> {
        self.data.read().unwrap().steady.get(key).cloned()
    }

    /// Applies batched runtime mutations (`steady`, `overrides`, `automatic_off`,
    /// `disconnected`) with per-entry dirty checking and at most one disk commit
    /// outside the read/write lock so readers never stall on disk I/O.
    pub fn update_runtime(&self, patch: RuntimeUpdate) -> Result<()> {
        if patch.is_empty() {
            return Ok(());
        }
        for state in patch.steady.values() {
            validate_saved_state(state)?;
        }
        let _write = self.write_lock.lock().unwrap();
        let (next_steady, next_overrides, next_automatic_off, next_disconnected, serialized) = {
            let data = self.data.read().unwrap();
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
            if !steady_changed
                && !overrides_changed
                && !automatic_off_changed
                && !disconnected_changed
            {
                return Ok(());
            }

            let next_steady = steady_changed.then(|| {
                let mut steady = data.steady.clone();
                for (key, state) in patch.steady {
                    if steady
                        .get(&key)
                        .is_none_or(|existing| !same_fixture_state(existing, &state))
                    {
                        steady.insert(key, state);
                    }
                }
                steady
            });
            let next_overrides = overrides_changed.then(|| {
                let mut overrides = data.overrides.clone();
                for (key, until) in patch.overrides {
                    let value = until.max(0);
                    if overrides.get(&key) != Some(&value) {
                        overrides.insert(key, value);
                    }
                }
                overrides
            });
            let next_automatic_off = automatic_off_changed.then(|| {
                let mut automatic_off = data.automatic_off.clone();
                for (key, off) in patch.automatic_off {
                    if off {
                        automatic_off.insert(key, true);
                    } else {
                        automatic_off.shift_remove(&key);
                    }
                }
                automatic_off
            });
            let next_disconnected = disconnected_changed.then(|| {
                let mut disconnected = data.disconnected.clone();
                for (key, value) in patch.disconnected {
                    if value {
                        disconnected.insert(key, true);
                    } else {
                        disconnected.shift_remove(&key);
                    }
                }
                disconnected
            });

            let serialized = if self.filename.is_some() {
                let mut view = DataView::from_data(&data);
                if let Some(steady) = &next_steady {
                    view.steady = steady;
                }
                if let Some(overrides) = &next_overrides {
                    view.overrides = overrides;
                }
                if let Some(automatic_off) = &next_automatic_off {
                    view.automatic_off = automatic_off;
                }
                if let Some(disconnected) = &next_disconnected {
                    view.disconnected = disconnected;
                }
                Some(to_json_text(&view)?)
            } else {
                None
            };

            (
                next_steady,
                next_overrides,
                next_automatic_off,
                next_disconnected,
                serialized,
            )
        };

        self.flush_text(serialized)?;
        let mut data = self.data.write().unwrap();
        if let Some(steady) = next_steady {
            data.steady = steady;
        }
        if let Some(overrides) = next_overrides {
            data.overrides = overrides;
        }
        if let Some(automatic_off) = next_automatic_off {
            data.automatic_off = automatic_off;
        }
        let disconnected_changed = next_disconnected.is_some();
        if let Some(disconnected) = next_disconnected {
            data.disconnected = disconnected;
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
        self.data.read().unwrap().overrides.get(key).copied()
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
        self.data.read().unwrap().automatic_off.get(key) == Some(&true)
    }

    pub fn set_automatic_off(&self, key: &str, off: bool) -> Result<()> {
        let mut patch = RuntimeUpdate::default();
        patch.automatic_off.insert(key.to_owned(), off);
        self.update_runtime(patch)
    }

    pub fn is_disconnected(&self, key: &str) -> bool {
        self.data.read().unwrap().disconnected.get(key) == Some(&true)
    }

    pub fn set_disconnected(&self, key: &str, disconnected: bool) -> Result<()> {
        let mut patch = RuntimeUpdate::default();
        patch.disconnected.insert(key.to_owned(), disconnected);
        self.update_runtime(patch)
    }

    pub fn disconnected_keys(&self) -> Vec<String> {
        self.data
            .read()
            .unwrap()
            .disconnected
            .iter()
            .filter(|&(_, &disconnected)| disconnected)
            .map(|(key, _)| key.clone())
            .collect()
    }
}
