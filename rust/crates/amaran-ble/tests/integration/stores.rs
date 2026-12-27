//! Dashboard store and lux estimates (`dashboard.test.ts`), native group
//! lifecycle (`nativeGroups.test.ts`), local library and mesh import.

use crate::common;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use serde_json::{Value, json};

use amaran_ble::dashboard::{
    DashboardStatus, DashboardStore, JsNumber, LuxCalibration, brightness_for_lux, estimate_lux,
    full_output_lux, simulated_cct_for_state,
};
use amaran_ble::library::{LocalLibrary, NativeStatus, RuntimeUpdate};
use amaran_ble::native_groups::NativeGroups;
use amaran_ble::setup::import_mesh;
use amaran_mesh::{FixtureState, LightModel, MeshConfig, Mode};
use common::*;

fn keys() -> Vec<String> {
    vec!["desk".into(), "back".into()]
}

fn table(points: &[(u32, f64)]) -> Option<LuxCalibration> {
    Some(LuxCalibration::ByKelvin(
        points
            .iter()
            .map(|(k, v)| (k.to_string(), JsNumber(*v)))
            .collect(),
    ))
}

fn object(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn persists_validated_settings_and_a_timestamped_status_cache() {
    let dir = temp_dir();
    let store = DashboardStore::new(Some(dir.path()), &keys()).unwrap();
    let settings = store
        .update_settings(
            &object(json!({"title": "Studio", "fixtureOrder": ["back"]})),
            &keys(),
        )
        .unwrap();
    assert_eq!(settings.title, "Studio");
    assert_eq!(settings.fixture_order, ["back", "desk"]);
    let fixture = |intensity: u32, observed_at: &str| {
        let mut lighting = IndexMap::new();
        lighting.insert(
            "desk".into(),
            FixtureState {
                sleep: false,
                intensity,
                mode: Mode::Cct,
                cct: Some(4500),
                gm: None,
                hue: None,
                sat: None,
                effect: None,
                frequency: None,
                speed: None,
                trigger: None,
                palette: None,
                observed_at: observed_at.into(),
                fan: None,
            },
        );
        lighting
    };
    store
        .save_status(DashboardStatus {
            version: 1,
            updated_at: "2026-01-01T12:00:00.000Z".into(),
            connected: true,
            lighting: fixture(500, "2026-01-01T12:00:00.000Z"),
            fans: IndexMap::new(),
            simulated_cct: IndexMap::new(),
            estimated_lux: IndexMap::new(),
        })
        .unwrap();
    let reopened = DashboardStore::new(Some(dir.path()), &keys()).unwrap();
    let status = reopened.status().unwrap();
    assert_eq!(status.updated_at, "2026-01-01T12:00:00.000Z");
    assert!(status.connected);
    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("dashboard-settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["title"], "Studio");
    assert_eq!(
        saved["defaultTransitionSeconds"], 2,
        "integral numbers serialize like JavaScript"
    );
    let cached: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("dashboard-status.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(cached["connected"], true);

    // Repeating an identical fixture snapshot (only newer updated_at / observed_at)
    // updates memory without rewriting and fsyncing dashboard-status.json on disk.
    store
        .save_status(DashboardStatus {
            version: 1,
            updated_at: "2026-01-01T12:00:10.000Z".into(),
            connected: true,
            lighting: fixture(500, "2026-01-01T12:00:10.000Z"),
            fans: IndexMap::new(),
            simulated_cct: IndexMap::new(),
            estimated_lux: IndexMap::new(),
        })
        .unwrap();
    assert_eq!(
        store.status().unwrap().updated_at,
        "2026-01-01T12:00:10.000Z"
    );
    let still_cached: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("dashboard-status.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(still_cached["updatedAt"], "2026-01-01T12:00:00.000Z");
    assert_eq!(
        still_cached["lighting"]["desk"]["observedAt"],
        "2026-01-01T12:00:00.000Z"
    );

    // Once a fixture field (e.g. intensity) changes, dashboard-status.json is persisted again.
    store
        .save_status(DashboardStatus {
            version: 1,
            updated_at: "2026-01-01T12:00:20.000Z".into(),
            connected: true,
            lighting: fixture(700, "2026-01-01T12:00:20.000Z"),
            fans: IndexMap::new(),
            simulated_cct: IndexMap::new(),
            estimated_lux: IndexMap::new(),
        })
        .unwrap();
    let updated: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("dashboard-status.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(updated["lighting"]["desk"]["intensity"], 700);
    assert_eq!(updated["updatedAt"], "2026-01-01T12:00:20.000Z");
}

#[test]
fn rejects_unknown_and_duplicate_fixture_registrations() {
    let store = DashboardStore::new(None, &keys()).unwrap();
    let error = store
        .update_settings(&object(json!({"fixtureOrder": ["missing"]})), &keys())
        .unwrap_err();
    assert!(error.to_string().contains("unknown"), "{error}");
    let error = store
        .update_settings(&object(json!({"fixtureOrder": ["desk", "desk"]})), &keys())
        .unwrap_err();
    assert!(error.to_string().contains("duplicate"), "{error}");
    assert!(
        store
            .update_settings(&object(json!({"refreshSeconds": 4})), &keys())
            .is_err()
    );
    assert!(
        store
            .update_settings(&object(json!({"bogus": 1})), &keys())
            .is_err()
    );
    assert!(
        store
            .update_settings(&object(json!({"title": "   "})), &keys())
            .is_err()
    );
}

#[test]
fn drops_removed_fixtures_and_appends_new_ones_on_load() {
    let dir = temp_dir();
    let store = DashboardStore::new(Some(dir.path()), &keys()).unwrap();
    store
        .update_settings(
            &object(json!({"fixtureLabels": {"desk": "Key"}, "fixtureOrder": ["back", "desk"]})),
            &keys(),
        )
        .unwrap();
    let reopened = DashboardStore::new(Some(dir.path()), &["desk".into(), "fill".into()]).unwrap();
    let settings = reopened.settings();
    assert_eq!(settings.fixture_order, ["desk", "fill"]);
    assert_eq!(settings.fixture_labels["desk"], "Key");
}

#[test]
fn interpolates_calibrated_cct_output_and_scales_it_by_live_brightness() {
    let state = FixtureState {
        sleep: false,
        intensity: 500,
        mode: Mode::Cct,
        cct: Some(4500),
        ..FixtureState::default()
    };
    let fixed = Some(LuxCalibration::Fixed(JsNumber(8000.0)));
    assert_eq!(
        estimate_lux(
            table(&[(4000, 10000.0), (5000, 14000.0)]).as_ref(),
            &state,
            None
        ),
        Some(6000.0)
    );
    assert_eq!(
        estimate_lux(
            fixed.as_ref(),
            &FixtureState {
                intensity: 250,
                ..state.clone()
            },
            None
        ),
        Some(2000.0)
    );
    assert_eq!(
        estimate_lux(
            fixed.as_ref(),
            &FixtureState {
                sleep: true,
                ..state.clone()
            },
            None
        ),
        Some(0.0)
    );
    let red = FixtureState {
        mode: Mode::Hsi,
        hue: Some(0),
        sat: Some(100),
        ..state.clone()
    };
    assert_eq!(estimate_lux(fixed.as_ref(), &red, None), None);
    let amber = FixtureState {
        mode: Mode::Hsi,
        hue: Some(32),
        sat: Some(90),
        ..state.clone()
    };
    assert_eq!(
        estimate_lux(
            table(&[(1000, 1900.0), (2500, 4160.0)]).as_ref(),
            &amber,
            Some(1000)
        ),
        Some(950.0)
    );
    assert_eq!(
        brightness_for_lux(
            table(&[(2500, 4160.0), (7500, 5600.0)]).as_ref(),
            5000.0,
            2500.0
        ),
        Some(51.0)
    );
    assert_eq!(
        brightness_for_lux(table(&[(2500, 4160.0)]).as_ref(), 2500.0, 9000.0),
        Some(100.0)
    );
    let cool = FixtureState {
        mode: Mode::Hsi,
        hue: Some(210),
        sat: Some(20),
        ..state.clone()
    };
    assert_eq!(simulated_cct_for_state(&cool, 2500, 7500, None), Some(9000));
    let green = FixtureState {
        mode: Mode::Hsi,
        hue: Some(120),
        sat: Some(50),
        ..state
    };
    assert_eq!(simulated_cct_for_state(&green, 2500, 7500, None), None);
}

#[test]
fn lux_calibration_parses_from_app_config_shapes() {
    let lux: amaran_ble::dashboard::LuxSettings =
        serde_json::from_value(json!({"maxLux": 9000, "maxLuxByModel": {"150c": {"2500": 4160, "7500": 5600}}, "other": 1}))
            .unwrap();
    // The model's own entry wins, then the built-in photometrics; the
    // model-agnostic maxLux only covers models without either.
    assert_eq!(full_output_lux(lux.for_model("150c"), 7500.0), Some(5600.0));
    assert_eq!(
        full_output_lux(lux.for_model("200x-s"), 5600.0),
        Some(6400.0)
    );
    assert_eq!(
        full_output_lux(lux.for_model("ray-120c"), 5600.0),
        Some(6520.0)
    );
    assert_eq!(
        full_output_lux(lux.for_model("ray-120c"), 6500.0),
        Some(6370.0)
    );
    assert_eq!(
        lux.for_model("unknown"),
        Some(&LuxCalibration::Fixed(JsNumber(9000.0)))
    );
}

#[test]
fn renames_local_groups_without_changing_identity_or_membership() {
    let library = LocalLibrary::in_memory();
    let group = library.create_group("Old").unwrap();
    library.update_group(&group.id, "desk", false).unwrap();
    let renamed = library.rename_group(&group.id, "New").unwrap();
    assert_eq!(
        (renamed.id.as_str(), renamed.name.as_str()),
        (group.id.as_str(), "New")
    );
    assert_eq!(renamed.members, ["desk"]);
    library.create_group("Other").unwrap();
    let error = library.rename_group(&group.id, "OTHER").unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
}

#[test]
fn library_persists_steady_states_overrides_and_automatic_off_markers() {
    let dir = temp_dir();
    let library = LocalLibrary::open(dir.path()).unwrap();
    library.set_override("desk", 1234).unwrap();
    library.set_automatic_off("back", true).unwrap();
    library.set_disconnected("desk", true).unwrap();
    library.save_steady("desk", &initial_state()).unwrap();
    let reopened = LocalLibrary::open(dir.path()).unwrap();
    assert_eq!(reopened.get_override("desk"), Some(1234));
    assert!(reopened.get_automatic_off("back"));
    assert!(reopened.is_disconnected("desk"));
    assert!(!reopened.is_disconnected("back"));
    assert_eq!(reopened.disconnected_keys(), vec!["desk"]);
    assert_eq!(reopened.get_steady("desk").unwrap().cct, Some(3200));

    reopened.set_disconnected("desk", false).unwrap();
    let reopened_again = LocalLibrary::open(dir.path()).unwrap();
    assert!(!reopened_again.is_disconnected("desk"));
    assert!(reopened_again.disconnected_keys().is_empty());
}

#[test]
fn library_skips_disk_writes_on_noop_runtime_updates_and_batches_mutations() {
    use std::time::{Duration, SystemTime};

    let dir = temp_dir();
    let library = LocalLibrary::open(dir.path()).unwrap();
    let file = dir.path().join("library.json");
    let sentinel = SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800);
    let set_old_mtime = || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(sentinel)
            .unwrap();
    };
    let mtime = || std::fs::metadata(&file).unwrap().modified().unwrap();

    library.save_steady("desk", &initial_state()).unwrap();
    library.set_override("desk", 1234).unwrap();
    library.set_automatic_off("back", true).unwrap();
    set_old_mtime();

    // Differing only in observed_at must not rewrite library.json.
    let mut newer = initial_state();
    newer.observed_at = "2026-01-01T12:05:00.000Z".into();
    library.save_steady("desk", &newer).unwrap();
    assert_eq!(mtime(), sentinel);
    let disk: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(
        disk["steady"]["desk"]["observedAt"],
        "2026-01-01T12:00:00.000Z"
    );

    // No-op override and automatic_off calls must not rewrite library.json.
    library.set_override("desk", 1234).unwrap();
    library.set_automatic_off("back", true).unwrap();
    library.set_automatic_off("desk", false).unwrap();
    assert_eq!(mtime(), sentinel);

    // Batched update_runtime persists steady, overrides, and automatic_off together.
    let mut changed = initial_state();
    changed.intensity = 750;
    changed.observed_at = "2026-01-01T12:06:00.000Z".into();
    let mut patch = RuntimeUpdate::default();
    patch.steady.insert("desk".into(), changed);
    patch.overrides.insert("desk".into(), 5678);
    patch.overrides.insert("back".into(), 91011);
    patch.automatic_off.insert("back".into(), false);
    library.update_runtime(patch).unwrap();
    assert!(mtime() > sentinel);

    let reopened = LocalLibrary::open(dir.path()).unwrap();
    assert_eq!(reopened.get_steady("desk").unwrap().intensity, 750);
    assert_eq!(reopened.get_override("desk"), Some(5678));
    assert_eq!(reopened.get_override("back"), Some(91011));
    assert!(!reopened.get_automatic_off("back"));
}

/// The TypeScript native-group fake: per-fixture subscription sets.
struct Subscriptions {
    groups: Mutex<HashMap<u16, HashSet<u16>>>,
    fail: AtomicBool,
}

fn native_link(config: &MeshConfig) -> (Arc<FakeLink>, Arc<Subscriptions>) {
    let link = FakeLink::new(config);
    let state = Arc::new(Subscriptions {
        groups: Mutex::new([(6, HashSet::from([0xc000])), (10, HashSet::from([0xc000]))].into()),
        fail: AtomicBool::new(false),
    });
    let shared = state.clone();
    let hex = |text: &str| -> Vec<u8> {
        (0..text.len() / 2)
            .map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap())
            .collect()
    };
    *link.configuration.lock().unwrap() = Some(Box::new(move |address, request| {
        let opcode = u16::from_be_bytes([request[0], request[1]]);
        if opcode == 0x8008 {
            return Ok(hex("020011020000000001000300000001000010"));
        }
        if opcode == 0x8015 {
            return Ok(hex("801700000000"));
        }
        let mut groups = shared.groups.lock().unwrap();
        let set = groups.get_mut(&address).expect("unknown fixture");
        if opcode == 0x801b || opcode == 0x801c {
            if shared.fail.load(Ordering::SeqCst) && address == 10 && opcode == 0x801b {
                return Err(amaran_ble::BleError::msg("lost connection"));
            }
            let group = u16::from_le_bytes([request[4], request[5]]);
            if opcode == 0x801b {
                set.insert(group);
            } else {
                set.remove(&group);
            }
            let mut data = vec![0x80, 0x1f, 0];
            data.extend_from_slice(&request[2..]);
            return Ok(data);
        }
        let mut data = vec![0x80, if opcode == 0x804b { 0x4c } else { 0x2a }, 0];
        data.extend_from_slice(&request[2..]);
        if opcode == 0x804b {
            data.extend([0, 0]);
        } else {
            let mut values: Vec<u16> = set.iter().copied().collect();
            values.sort_unstable();
            for value in values {
                data.extend(value.to_le_bytes());
            }
        }
        Ok(data)
    }));
    (link, state)
}

fn group_config() -> MeshConfig {
    MeshConfig {
        net_key: "0".repeat(32),
        app_key: "1".repeat(32),
        source: 32766,
        lights: vec![
            light("desk", "Desk", 6, LightModel::Amaran200xS),
            light("back", "Back", 10, LightModel::Amaran150c),
        ],
    }
}

#[tokio::test(start_paused = true)]
async fn native_groups_add_synchronize_and_remove_only_their_owned_address() {
    let config = group_config();
    let (link, state) = native_link(&config);
    let library = Arc::new(LocalLibrary::in_memory());
    let group = library.create_group("Work").unwrap();
    library.update_group(&group.id, "desk", false).unwrap();
    let native = NativeGroups {
        config: &config,
        link: link.as_ref(),
        library: &library,
    };
    let enabled = native.enable(&group.id, None).await.unwrap();
    assert_eq!(enabled.native.as_ref().unwrap().status, NativeStatus::Ready);
    assert!(state.groups.lock().unwrap()[&6].contains(&0xc100));
    assert!(!state.groups.lock().unwrap()[&10].contains(&0xc100));
    native.member(&group.id, "back", false).await.unwrap();
    assert!(state.groups.lock().unwrap()[&10].contains(&0xc100));
    native.disable(&group.id).await.unwrap();
    assert_eq!(state.groups.lock().unwrap()[&6], HashSet::from([0xc000]));
    assert_eq!(state.groups.lock().unwrap()[&10], HashSet::from([0xc000]));
    assert!(library.group(&group.id).unwrap().native.is_none());
}

#[tokio::test(start_paused = true)]
async fn native_groups_journal_partial_operations_and_resume() {
    let config = group_config();
    let (link, state) = native_link(&config);
    let library = Arc::new(LocalLibrary::in_memory());
    let group = library.create_group("Work").unwrap();
    for key in ["desk", "back"] {
        library.update_group(&group.id, key, false).unwrap();
    }
    let native = NativeGroups {
        config: &config,
        link: link.as_ref(),
        library: &library,
    };
    state.fail.store(true, Ordering::SeqCst);
    let error = native.enable(&group.id, None).await.unwrap_err();
    assert!(error.to_string().contains("did not verify"), "{error}");
    assert_eq!(
        library.group(&group.id).unwrap().native.unwrap().status,
        NativeStatus::Pending
    );
    let error = library.delete_group(&group.id).unwrap_err();
    assert!(error.to_string().contains("Disable native"), "{error}");
    state.fail.store(false, Ordering::SeqCst);
    native.sync(&group.id, None).await.unwrap();
    assert_eq!(
        library.group(&group.id).unwrap().native.unwrap().status,
        NativeStatus::Ready
    );
    native.disable(&group.id).await.unwrap();
    assert_eq!(state.groups.lock().unwrap()[&6], HashSet::from([0xc000]));
}

#[tokio::test(start_paused = true)]
async fn native_groups_refuse_an_address_used_by_another_group() {
    let config = group_config();
    let (link, _) = native_link(&config);
    let library = Arc::new(LocalLibrary::in_memory());
    let group = library.create_group("Work").unwrap();
    library.update_group(&group.id, "desk", false).unwrap();
    let native = NativeGroups {
        config: &config,
        link: link.as_ref(),
        library: &library,
    };
    let error = native.enable(&group.id, Some(0xc000)).await.unwrap_err();
    assert!(error.to_string().contains("unused"), "{error}");
    assert!(library.group(&group.id).unwrap().native.is_none());
}

#[tokio::test(start_paused = true)]
async fn native_group_batches_send_once_to_the_group_address_through_the_controller() {
    let config = group_config();
    let (link, _) = native_link(&config);
    let library = Arc::new(LocalLibrary::in_memory());
    let group = library.create_group("Work").unwrap();
    library.update_group(&group.id, "desk", false).unwrap();
    let controller = amaran_ble::controller::VerifiedController::new(
        amaran_ble::shared_config(config.clone()),
        link.clone() as Arc<dyn amaran_ble::link::MeshLink>,
        Some(library.clone()),
    );
    let result = controller
        .native_group(
            library.clone(),
            Some(group.id.clone()),
            amaran_ble::controller::NativeAction::Enable,
            None,
            None,
        )
        .await
        .unwrap();
    let value = serde_json::to_value(result).unwrap();
    assert_eq!(value["native"]["status"], "ready");
    assert_eq!(value["native"]["address"], 0xc100);
    let inspected = controller
        .native_group(
            library.clone(),
            None,
            amaran_ble::controller::NativeAction::Inspect,
            None,
            None,
        )
        .await
        .unwrap();
    let inspected = serde_json::to_value(inspected).unwrap();
    assert_eq!(inspected.as_array().unwrap().len(), 2);
}

#[test]
fn imports_an_exported_mesh_once_with_a_fresh_sequence() {
    let dir = temp_dir();
    let source = dir.path().join("export.json");
    std::fs::write(
        &source,
        json!({"netKey": NET_KEY, "appKey": APP_KEY, "lights": [
            {"key": "desk", "name": "Amaran 200x S", "mac": "", "address": 6},
            {"key": "back", "name": "amaran 150c", "mac": "", "address": 10},
        ]})
        .to_string(),
    )
    .unwrap();
    let target = dir.path().join("ble");
    let (output, count) = import_mesh(&source, 0x7ffe, &target).unwrap();
    assert_eq!(count, 2);
    let mesh = amaran_mesh::storage::load_mesh_config(&target).unwrap();
    assert_eq!(output, target.join("mesh.json"));
    assert_eq!(mesh.lights[0].model, LightModel::Amaran200xS);
    assert_eq!(mesh.lights[1].model, LightModel::Amaran150c);
    let sequence: Value =
        serde_json::from_str(&std::fs::read_to_string(target.join("sequence.json")).unwrap())
            .unwrap();
    assert_eq!(
        sequence,
        json!({"networkId": NETWORK_ID, "source": 32766, "next": 0})
    );
    let error = import_mesh(&source, 0x7ffe, &target).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");

    let unknown = dir.path().join("unknown.json");
    std::fs::write(
        &unknown,
        json!({"netKey": NET_KEY, "appKey": APP_KEY, "lights": [{"key": "x", "name": "Nova", "mac": "", "address": 6}]})
            .to_string(),
    )
    .unwrap();
    let error = import_mesh(&unknown, 0x7ffe, &dir.path().join("other")).unwrap_err();
    assert!(
        error.to_string().contains("Unrecognized fixture model"),
        "{error}"
    );
}

#[test]
fn library_and_dashboard_roll_back_in_memory_state_on_disk_write_failure() {
    use amaran_ble::dashboard::{DashboardStatus, DashboardStore};
    use amaran_ble::library::{Collection, ImportEntry, LibraryEntry, LibraryImport};

    let dir = temp_dir();
    let library = LocalLibrary::open(dir.path()).unwrap();
    let mut initial_states = IndexMap::new();
    initial_states.insert("desk".into(), initial_state());
    let saved = library
        .save(
            Collection::Scenes,
            Some("Seed"),
            initial_states.clone(),
            None,
        )
        .unwrap();
    library.set_override("desk", 5000).unwrap();

    // Pre-create `<file>.<pid>.tmp` as a directory so atomic_write fails cleanly on create_new.
    let blocker = dir
        .path()
        .join(format!("library.json.{}.tmp", std::process::id()));
    std::fs::create_dir(&blocker).unwrap();

    // 1. Structural save failure must leave scenes untouched.
    let err = library
        .save(
            Collection::Scenes,
            Some("Blocked"),
            initial_states.clone(),
            None,
        )
        .unwrap_err();
    assert!(!err.to_string().is_empty());
    assert_eq!(library.list(Collection::Scenes).len(), 1);
    assert_eq!(library.list(Collection::Scenes)[0].id, saved.id);

    // 2. Runtime update failure must leave overrides untouched.
    assert!(library.set_override("desk", 9999).is_err());
    assert_eq!(library.get_override("desk"), Some(5000));

    // 3. Import apply failure must leave scenes untouched.
    let plan = LibraryImport {
        groups: vec![],
        entries: vec![ImportEntry {
            collection: Collection::Scenes,
            entry: LibraryEntry {
                id: "imp-1".into(),
                name: "Imported".into(),
                states: initial_states,
            },
        }],
    };
    assert!(library.import_library(&plan, true, true).is_err());
    assert_eq!(library.list(Collection::Scenes).len(), 1);

    std::fs::remove_dir(&blocker).unwrap();

    // 4. DashboardStore settings and status rollback on disk failure.
    let store = DashboardStore::new(Some(dir.path()), &["desk".into(), "back".into()]).unwrap();
    let seed_status = DashboardStatus {
        version: 1,
        updated_at: "2026-01-01T12:00:00.000Z".into(),
        connected: true,
        lighting: IndexMap::from([("desk".into(), initial_state())]),
        fans: IndexMap::new(),
        simulated_cct: IndexMap::new(),
        estimated_lux: IndexMap::new(),
    };
    store.save_status(seed_status.clone()).unwrap();

    let settings_blocker = dir.path().join(format!(
        "dashboard-settings.json.{}.tmp",
        std::process::id()
    ));
    let status_blocker = dir
        .path()
        .join(format!("dashboard-status.json.{}.tmp", std::process::id()));
    std::fs::create_dir(&settings_blocker).unwrap();
    std::fs::create_dir(&status_blocker).unwrap();

    let mut patch = serde_json::Map::new();
    patch.insert("title".into(), json!("Blocked Title"));
    assert!(
        store
            .update_settings(&patch, &["desk".into(), "back".into()])
            .is_err()
    );
    assert_eq!(store.settings().title, "Amaran Control");

    let mut next_state = initial_state();
    next_state.intensity = 900;
    let blocked_status = DashboardStatus {
        lighting: IndexMap::from([("desk".into(), next_state)]),
        ..seed_status.clone()
    };
    assert!(store.save_status(blocked_status).is_err());
    assert_eq!(store.status().unwrap().lighting["desk"].intensity, 10);

    std::fs::remove_dir(&settings_blocker).unwrap();
    std::fs::remove_dir(&status_blocker).unwrap();
}

#[test]
fn library_and_dashboard_handle_high_concurrent_read_write_contention() {
    use amaran_ble::dashboard::{DashboardStatus, DashboardStore};
    use amaran_ble::library::Collection;

    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let store =
        Arc::new(DashboardStore::new(Some(dir.path()), &["desk".into(), "back".into()]).unwrap());

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();

    for _ in 0..4 {
        let lib = library.clone();
        let st = store.clone();
        let stop = stop.clone();
        handles.push(std::thread::spawn(move || {
            let mut reads = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let _ = lib.list(Collection::Scenes);
                let _ = lib.get_override("desk");
                let _ = st.status();
                let _ = st.settings();
                reads += 1;
            }
            reads
        }));
    }

    for i in 1..=12u32 {
        let mut states = IndexMap::new();
        let mut s = initial_state();
        s.intensity = i * 50;
        states.insert("desk".into(), s.clone());
        library
            .save(
                Collection::Scenes,
                Some(&format!("Concurrent {i}")),
                states,
                None,
            )
            .unwrap();
        library.set_override("desk", i64::from(i) * 1000).unwrap();
        store
            .save_status(DashboardStatus {
                version: 1,
                updated_at: "2026-01-01T12:00:00.000Z".into(),
                connected: true,
                lighting: IndexMap::from([("desk".into(), s)]),
                fans: IndexMap::new(),
                simulated_cct: IndexMap::new(),
                estimated_lux: IndexMap::new(),
            })
            .unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let total_reads: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(
        total_reads > 100,
        "expected active concurrent reads, got {total_reads}"
    );
    assert_eq!(library.list(Collection::Scenes).len(), 12);
    assert_eq!(library.get_override("desk"), Some(12_000));
    assert_eq!(store.status().unwrap().lighting["desk"].intensity, 600);
}

#[test]
fn library_enforces_incremental_caps_and_indexed_import_semantics() {
    use amaran_ble::library::{
        Collection, ImportEntry, ImportGroup, LibraryEntry, LibraryImport, NativeGroup,
    };

    let library = LocalLibrary::in_memory();
    let mut states = IndexMap::new();
    states.insert("desk".into(), initial_state());

    // 128-entry cap on scenes.
    for i in 0..128 {
        library
            .save(
                Collection::Scenes,
                Some(&format!("S{i}")),
                states.clone(),
                None,
            )
            .unwrap();
    }
    let cap_err = library
        .save(Collection::Scenes, Some("S128"), states.clone(), None)
        .unwrap_err();
    assert!(cap_err.to_string().contains("at most 128"), "{cap_err}");

    // Updating an existing entry at the 128 cap still succeeds.
    let first_id = library.list(Collection::Scenes)[0].id.clone();
    library
        .save(
            Collection::Scenes,
            Some("S0"),
            states.clone(),
            Some(&first_id),
        )
        .unwrap();
    assert_eq!(
        library.list(Collection::Scenes).last().unwrap().id,
        first_id
    );

    // Invalid native group address or empty managed list is rejected.
    let g = library.create_group("Studio").unwrap();
    assert!(
        library
            .set_native_group(
                &g.id,
                Some(NativeGroup {
                    address: 0x0001,
                    status: NativeStatus::Pending,
                    managed: vec!["desk".into()],
                })
            )
            .is_err()
    );
    assert!(
        library
            .set_native_group(
                &g.id,
                Some(NativeGroup {
                    address: 0xc001,
                    status: NativeStatus::Pending,
                    managed: vec![],
                })
            )
            .is_err()
    );

    // Indexed import: dry-run, apply, unchanged, replace, rename-with-same-id, conflict.
    let fresh = LocalLibrary::in_memory();
    let plan = LibraryImport {
        groups: vec![ImportGroup {
            id: "group:g1".into(),
            name: "Key".into(),
            members: vec!["desk".into()],
        }],
        entries: vec![
            ImportEntry {
                collection: Collection::Scenes,
                entry: LibraryEntry {
                    id: "sc-1".into(),
                    name: "Warm".into(),
                    states: states.clone(),
                },
            },
            ImportEntry {
                collection: Collection::Scenes,
                entry: LibraryEntry {
                    id: "sc-2".into(),
                    name: "Cool".into(),
                    states: states.clone(),
                },
            },
        ],
    };
    let dry = fresh.import_library(&plan, false, false).unwrap();
    assert_eq!(
        (dry.applied, dry.created, dry.updated, dry.unchanged),
        (false, 3, 0, 0)
    );
    assert!(fresh.list(Collection::Scenes).is_empty());

    let applied = fresh.import_library(&plan, true, false).unwrap();
    assert_eq!(
        (
            applied.applied,
            applied.created,
            applied.updated,
            applied.unchanged
        ),
        (true, 3, 0, 0)
    );
    let again = fresh.import_library(&plan, true, false).unwrap();
    assert_eq!((again.created, again.updated, again.unchanged), (0, 0, 3));

    // Updating sc-1 with replace=true moves it to the end and releases its old name.
    let rename_plan = LibraryImport {
        groups: vec![],
        entries: vec![ImportEntry {
            collection: Collection::Scenes,
            entry: LibraryEntry {
                id: "sc-1".into(),
                name: "Daylight".into(),
                states: states.clone(),
            },
        }],
    };
    assert!(fresh.import_library(&rename_plan, true, false).is_err());
    let replaced = fresh.import_library(&rename_plan, true, true).unwrap();
    assert_eq!(
        (replaced.created, replaced.updated, replaced.unchanged),
        (0, 1, 0)
    );
    let scenes = fresh.list(Collection::Scenes);
    assert_eq!(scenes.last().unwrap().id, "sc-1");
    assert_eq!(scenes.last().unwrap().name, "Daylight");

    // Name conflict with different ID is rejected case-insensitively.
    let conflict = LibraryImport {
        groups: vec![],
        entries: vec![ImportEntry {
            collection: Collection::Scenes,
            entry: LibraryEntry {
                id: "sc-999".into(),
                name: "DAYLIGHT".into(),
                states,
            },
        }],
    };
    let err = fresh.import_library(&conflict, true, true).unwrap_err();
    assert!(err.to_string().contains("conflicts"), "{err}");
}

#[test]
fn cached_builtin_and_custom_lux_interpolation_matches_reference() {
    use amaran_ble::dashboard::{
        JsNumber, LuxCalibration, default_lux_by_model, interpolate_max_lux, modifier_lux_for,
    };

    let reference = |cct: f64, map: &IndexMap<String, JsNumber>| -> f64 {
        let mut pts: Vec<(f64, f64)> = map
            .iter()
            .filter_map(|(k, v)| k.trim().parse::<f64>().ok().map(|x| (x, v.0)))
            .filter(|(k, v)| !k.is_nan() && !v.is_nan())
            .collect();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        match pts.as_slice() {
            [] => 0.0,
            [only] => only.1,
            [first, ..] if cct <= first.0 => first.1,
            [.., last] if cct >= last.0 => last.1,
            _ => pts
                .windows(2)
                .find(|p| cct >= p[0].0 && cct <= p[1].0)
                .map_or(pts[pts.len() - 1].1, |p| {
                    let t = (cct - p[0].0) / (p[1].0 - p[0].0);
                    p[0].1 + t * (p[1].1 - p[0].1)
                }),
        }
    };

    for (_, cal) in default_lux_by_model() {
        if let LuxCalibration::ByKelvin(map) = cal {
            for cct in [
                500.0, 1000.0, 2300.0, 2700.0, 3200.0, 3750.0, 5600.0, 7550.0, 10000.0, 25000.0,
            ] {
                assert!((interpolate_max_lux(cct, map) - reference(cct, map)).abs() < 1e-9);
            }
            assert!((interpolate_max_lux(f64::NAN, map) - reference(f64::NAN, map)).abs() < 1e-9);
        }
    }

    if let Some(LuxCalibration::ByKelvin(map)) = modifier_lux_for("ray-120c", "OCTA-DOME-30") {
        for cct in [2000.0, 2300.0, 4000.0, 5600.0, 10000.0, 12000.0] {
            assert!((interpolate_max_lux(cct, map) - reference(cct, map)).abs() < 1e-9);
        }
    } else {
        panic!("expected case-insensitive modifier lookup");
    }

    // Unsorted custom map + >32 entries custom map.
    let mut custom = IndexMap::new();
    custom.insert("6500".into(), JsNumber(6000.0));
    custom.insert("2700".into(), JsNumber(4000.0));
    custom.insert("4600".into(), JsNumber(5500.0));
    assert!((interpolate_max_lux(3650.0, &custom) - reference(3650.0, &custom)).abs() < 1e-9);

    let mut large = IndexMap::new();
    for i in (0..40).rev() {
        large.insert(
            (2000 + i * 200).to_string(),
            JsNumber(1000.0 + f64::from(i) * 50.0),
        );
    }
    assert!((interpolate_max_lux(4500.0, &large) - reference(4500.0, &large)).abs() < 1e-9);
}
