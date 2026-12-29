//! Desktop library import (`desktopImport.test.ts`), plus golden vectors from
//! the TypeScript `desktopLibrary.ts` and `LocalLibrary.importLibrary`
//! (`tests/fixtures/generate.ts`).

use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::tempdir;

use amaran_ble::desktop::{DesktopDb, desktop_device_keys, desktop_rows};
use amaran_ble::desktop_library::{
    DesktopImportReport, desktop_effect_state, desktop_state, plan_desktop_import,
    plan_desktop_import_with,
};
use amaran_ble::library::{
    Collection, ImportGroup, LibraryImport, LocalLibrary, NativeGroup, NativeStatus,
};
use amaran_ble::{BleError, Result};
use amaran_mesh::{MeshConfig, MeshLight};

fn fixture() -> Value {
    let path = format!("{}/tests/fixtures/desktop.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn light(key: &str, name: &str, mac: &str, address: u16, model: &str) -> MeshLight {
    MeshLight {
        key: key.into(),
        name: name.into(),
        mac: mac.into(),
        address,
        model: serde_json::from_value(json!(model)).unwrap(),
        device_key: None,
    }
}

/// The lights used by `generate.ts` (the first two are the Vitest suite's).
fn lights() -> Vec<MeshLight> {
    vec![
        light("back", "Back", "00:00:00:12:34:56", 10, "150c"),
        light("desk", "Desk", "00:00:00:65:43:21", 6, "200x-s"),
        light("fill", "Fill", "A4C138AABBCC", 14, "200x"),
        light("ray", "Ray", "a4-c1-38-01-02-03", 18, "ray-120c"),
    ]
}

fn find(key: &str) -> MeshLight {
    lights().into_iter().find(|light| light.key == key).unwrap()
}

fn config(keys: &[&str]) -> MeshConfig {
    MeshConfig {
        net_key: "0".repeat(32),
        app_key: "1".repeat(32),
        source: 32766,
        lights: keys.iter().map(|key| find(key)).collect(),
    }
}

/// Answers `SELECT … FROM table` from in-memory rows, like the Vitest `read`.
fn reader(rows: &Value) -> impl Fn(&str) -> Result<Vec<Value>> + '_ {
    move |sql: &str| {
        let table = sql.split(" FROM ").nth(1).unwrap();
        Ok(rows[table].as_array().cloned().unwrap_or_default())
    }
}

fn plan(keys: &[&str], prefix: Option<&str>, rows: &Value) -> Result<DesktopImportReport> {
    plan_desktop_import_with(&config(keys), prefix, reader(rows))
}

const SCHEMA_WORDS: [&str; 7] = [
    "Required",
    "Expected",
    "Number must",
    "String must",
    "Unrecognized",
    "Invalid",
    "missing active-mode",
];

/// Compares an error with a TypeScript message in which zod validation dumps
/// were replaced by `<schema>`: the rest must match exactly, and each
/// `<schema>` must be a Rust validation message.
fn error_matches(actual: &str, expected: &str) -> bool {
    let parts: Vec<&str> = expected.split("<schema>").collect();
    if parts.len() == 1 {
        return actual == expected;
    }
    let Some(mut rest) = actual.strip_prefix(parts[0]) else {
        return false;
    };
    for (index, part) in parts.iter().enumerate().skip(1) {
        let last = index == parts.len() - 1;
        let found = if last {
            rest.len()
                .checked_sub(part.len())
                .filter(|at| rest.ends_with(part) && rest.is_char_boundary(*at))
        } else if part.is_empty() {
            Some(rest.len())
        } else {
            rest.find(part)
        };
        let Some(at) = found else { return false };
        let replaced = &rest[..at];
        if !SCHEMA_WORDS.iter().any(|word| replaced.contains(word)) {
            return false;
        }
        rest = &rest[at + part.len()..];
    }
    true
}

fn check<T: serde::Serialize>(context: &str, actual: Result<T>, expected: &Value) {
    match (actual, expected.get("ok"), expected.get("error")) {
        (Ok(value), Some(ok), None) => {
            assert_eq!(&serde_json::to_value(value).unwrap(), ok, "{context}")
        }
        (Err(error), None, Some(message)) => assert!(
            error_matches(&error.to_string(), message.as_str().unwrap()),
            "{context}: expected error {message}, got {error}"
        ),
        (Ok(value), _, _) => panic!(
            "{context}: expected {expected}, got Ok({})",
            serde_json::to_value(value).unwrap()
        ),
        (Err(error), _, _) => panic!("{context}: expected {expected}, got Err({error})"),
    }
}

fn report_matches(context: &str, actual: Result<DesktopImportReport>, expected: &Value) {
    let Some(ok) = expected.get("ok") else {
        return check(context, actual, expected);
    };
    let report = actual.unwrap_or_else(|error| panic!("{context}: {error}"));
    assert_eq!(
        serde_json::to_value(&report.plan).unwrap(),
        ok["plan"],
        "{context}: plan"
    );
    assert_eq!(
        serde_json::to_value(&report.warnings).unwrap(),
        ok["warnings"],
        "{context}: warnings"
    );
    let errors = ok["errors"].as_array().unwrap();
    assert_eq!(
        report.errors.len(),
        errors.len(),
        "{context}: {:?}",
        report.errors
    );
    for (actual, expected) in report.errors.iter().zip(errors) {
        assert!(
            error_matches(actual, expected.as_str().unwrap()),
            "{context}: expected error {expected}, got {actual}"
        );
    }
}

// ----- golden vectors -----

#[test]
fn desktop_states_match_typescript() {
    for case in fixture()["states"].as_array().unwrap() {
        let light = find(case["light"].as_str().unwrap());
        let result = desktop_state(
            &light,
            case["mode"].as_i64().unwrap(),
            &case["value"],
            case["updated"].as_f64().unwrap(),
        );
        check(&case.to_string(), result, &case["result"]);
    }
}

#[test]
fn desktop_effect_states_match_typescript() {
    for case in fixture()["effects"].as_array().unwrap() {
        let light = find(case["light"].as_str().unwrap());
        let result = desktop_effect_state(
            &light,
            case["type"].as_i64().unwrap(),
            &case["value"],
            case["updated"].as_f64().unwrap(),
        );
        check(&case.to_string(), result, &case["result"]);
    }
}

#[test]
fn import_plans_match_typescript() {
    for case in fixture()["plans"].as_array().unwrap() {
        let keys: Vec<&str> = case["lights"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| key.as_str().unwrap())
            .collect();
        let result = plan(&keys, case["prefix"].as_str(), &case["rows"]);
        report_matches(case["name"].as_str().unwrap(), result, &case["result"]);
    }
}

#[test]
fn library_imports_match_typescript() {
    let library = LocalLibrary::in_memory();
    for (index, case) in fixture()["library"].as_array().unwrap().iter().enumerate() {
        let plan: LibraryImport = serde_json::from_value(case["plan"].clone()).unwrap();
        let result = library.import_library(
            &plan,
            case["apply"].as_bool().unwrap(),
            case["replace"].as_bool().unwrap(),
        );
        check(&format!("step {index}"), result, &case["result"]);
        let after = json!({
            "groups": library.groups(),
            "presets": library.list(Collection::Presets),
            "quickshots": library.list(Collection::Quickshots),
        });
        assert_eq!(after, case["after"], "step {index}");
    }
}

// ----- desktopImport.test.ts -----

#[test]
fn converts_desktop_tint_units_and_preserves_sleeping_remembered_brightness() {
    let back = find("back");
    let state = desktop_state(
        &back,
        0,
        &json!({"cct": 5600, "gm": 100, "intensity": 680, "sleep": true}),
        123.0,
    )
    .unwrap();
    assert_eq!(
        (state.mode, state.gm, state.intensity, state.sleep),
        (amaran_mesh::Mode::Cct, Some(0), 680, true)
    );
    let state = desktop_state(
        &back,
        0,
        &json!({"cct": 3200, "gm": 70, "intensity": 13, "sleep": false}),
        123.0,
    )
    .unwrap();
    assert_eq!((state.gm, state.intensity), (Some(-30), 10));
    assert!(desktop_state(&back, 7, &json!({}), 123.0).is_err());
    let error = desktop_state(
        &back,
        0,
        &json!({"cct": 3200, "intensity": 10, "sleep": false}),
        123.0,
    )
    .unwrap_err();
    assert!(error.to_string().contains("tint"), "{error}");
}

#[test]
fn maps_quickshots_and_workspaces_without_importing_credentials_or_applying_lights() {
    let mut rows = json!({
        "fixtures": [{"uuid": "aa", "mac_address": "00:00:00:12:34:56", "code": "400J5"}],
        "scenes": [{"uuid": "bb", "name": "Studio", "update_time": 123}],
        "scene_detail": [{"scene_uuid": "bb", "node_name": "400J5-123456"}],
        "groups": [],
        "group_detail": [],
        "quick_shots": [{"uuid": "cc", "name": "Night", "update_time": 123}],
        "quickshot_detail": [{
            "quick_shot_id": "cc",
            "node_name": "400J5-123456",
            "light_mode": 0,
            "parameters": "{\"gm\":100,\"cct\":2700,\"intensity\":10,\"sleep\":false}",
            "update_time": 123,
        }],
        "presets": [],
    });
    let report = plan(&["back"], Some("Imported"), &rows).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.plan.groups[0].members, ["back"]);
    assert_eq!(report.plan.entries[0].entry.states["back"].gm, Some(0));
    let library = LocalLibrary::in_memory();
    let changes = library.import_library(&report.plan, false, false).unwrap();
    assert_eq!((changes.applied, changes.created), (false, 2));
    assert!(library.groups().is_empty());
    library.import_library(&report.plan, true, false).unwrap();
    let changes = library.import_library(&report.plan, true, false).unwrap();
    assert_eq!((changes.created, changes.unchanged), (0, 2));
    rows["quickshot_detail"] = json!([{
        "quick_shot_id": "cc", "node_name": "unknown", "light_mode": 0,
        "parameters": "{}", "update_time": 123,
    }]);
    let report = plan(&["back"], Some("Imported"), &rows).unwrap();
    assert!(report.errors[0].contains("Unmapped"), "{:?}", report.errors);
}

#[test]
fn imports_every_supported_desktop_effect_preset_with_exact_parameter_conversion() {
    let effects = [
        (
            4,
            "Paparazzi",
            json!({"sleep": false, "intensity": 50, "frequency": 5, "cct": 2500, "gm": 70}),
        ),
        (
            5,
            "Lightning",
            json!({"sleep": false, "intensity": 51, "frequency": 4, "speed": 6, "trigger_mode": 2, "cct": 3200, "gm": 100}),
        ),
        (
            6,
            "TV",
            json!({"sleep": false, "intensity": 52, "frequency": 3, "cct_type": 2}),
        ),
        (
            8,
            "Fire",
            json!({"sleep": false, "intensity": 53, "frequency": 2, "cct_type": 1}),
        ),
        (
            9,
            "Strobe",
            json!({"sleep": false, "intensity": 54, "frequency": 6, "trigger_mode": 1, "effect_mode": 0, "cct": 3200, "gm": 100, "hue": 100, "sat": 60}),
        ),
        (
            10,
            "Explosion",
            json!({"sleep": true, "intensity": 55, "frequency": 7, "trigger_mode": 2, "effect_mode": 0, "cct": 5600, "gm": 100, "hue": 110, "sat": 61}),
        ),
        (
            11,
            "Faulty",
            json!({"sleep": false, "intensity": 56, "frequency": 8, "speed": 7, "trigger_mode": 2, "effect_mode": 1, "cct": 4300, "gm": 100, "hue": 120, "sat": 80}),
        ),
        (
            12,
            "Pulsing",
            json!({"sleep": false, "intensity": 57, "frequency": 9, "speed": 8, "trigger_mode": 0, "effect_mode": 0, "cct": 4500, "gm": 100, "hue": 130, "sat": 70}),
        ),
        (
            14,
            "Cop car",
            json!({"sleep": false, "intensity": 58, "frequency": 5, "color": 2}),
        ),
        (
            16,
            "Party",
            json!({"sleep": false, "intensity": 59, "frequency": 4, "sat": 66}),
        ),
        (
            17,
            "Fireworks",
            json!({"sleep": false, "intensity": 60, "frequency": 3, "type": 1}),
        ),
    ];
    let presets: Vec<Value> = effects
        .iter()
        .enumerate()
        .map(|(index, (kind, name, data))| {
            json!({"id": format!("{}", index + 1), "category": 2, "type": kind, "name": name,
                   "data": data.to_string(), "update_time": 1000 + index})
        })
        .collect();
    let rows = json!({
        "fixtures": [
            {"uuid": "aa", "mac_address": "00:00:00:65:43:21", "code": "400Q5"},
            {"uuid": "ab", "mac_address": "00:00:00:12:34:56", "code": "400J5"},
        ],
        "scenes": [], "scene_detail": [], "groups": [], "group_detail": [],
        "quick_shots": [], "quickshot_detail": [], "presets": presets,
    });
    let report = plan(&["desk", "back"], Some("Desktop"), &rows).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let presets: Vec<_> = report
        .plan
        .entries
        .iter()
        .filter(|item| item.collection == Collection::Presets)
        .collect();
    let names: Vec<String> = presets
        .iter()
        .map(|item| {
            let state = item.entry.states.values().next().unwrap();
            state.effect.unwrap().to_string()
        })
        .collect();
    assert_eq!(
        names,
        [
            "paparazzi",
            "lightning",
            "tv",
            "fire",
            "strobe",
            "explosion",
            "faulty-bulb",
            "pulsing",
            "cop-car",
            "party-lights",
            "fireworks"
        ]
    );
    let state = |index: usize, key: &str| presets[index].entry.states[key].clone();
    let paparazzi = state(0, "back");
    assert_eq!(
        (paparazzi.intensity, paparazzi.cct, paparazzi.gm),
        (500, Some(2500), Some(-30))
    );
    let lightning = state(1, "desk");
    assert_eq!((lightning.speed, lightning.trigger), (Some(6), Some(2)));
    let strobe = state(4, "desk");
    assert_eq!((strobe.trigger, strobe.cct), (Some(1), Some(3200)));
    let faulty = state(6, "back");
    assert_eq!(
        (faulty.hue, faulty.sat, faulty.speed, faulty.trigger),
        (Some(120), Some(80), Some(7), Some(2))
    );
    assert_eq!(state(8, "back").palette, Some(2));
    assert_eq!(state(9, "back").sat, Some(66));
    assert_eq!(state(10, "desk").palette, Some(1));
}

#[test]
fn keeps_duplicate_desktop_names_and_rejects_unrepresentable_effect_records() {
    let effect = r#"{"sleep":false,"intensity":50,"frequency":5,"cct":2500,"gm":100}"#;
    let rows = json!({
        "fixtures": [{"uuid": "aa", "mac_address": "00:00:00:12:34:56", "code": "400J5"}],
        "scenes": [], "scene_detail": [], "groups": [], "group_detail": [],
        "quick_shots": [], "quickshot_detail": [],
        "presets": [
            {"id": "a1", "category": 2, "type": 4, "name": "Effect", "data": effect, "update_time": 1},
            {"id": "a2", "category": 2, "type": 4, "name": "Effect", "data": effect, "update_time": 2},
            {"id": "a3", "category": 2, "type": 3, "name": "Club", "data": "{}", "update_time": 3},
            {"id": "a4", "category": 1, "type": 1, "name": "Color", "data": "{}", "update_time": 4},
        ],
    });
    let report = plan(&["back"], Some("Imported"), &rows).unwrap();
    let names: Vec<&str> = report
        .plan
        .entries
        .iter()
        .map(|item| item.entry.name.as_str())
        .collect();
    assert_eq!(names, ["Imported: Effect", "Imported: Effect (2)"]);
    assert_eq!(report.errors.len(), 1);
    assert!(
        report.errors[0].contains("Unsupported Desktop effect type 3"),
        "{:?}",
        report.errors
    );
    assert!(
        report
            .warnings
            .contains(&"Skipped Desktop preset Color: category 1 is not an effect preset".into())
    );
}

#[test]
fn validates_desktop_effect_fields_against_the_destination_fixture() {
    let state = desktop_effect_state(
        &find("back"),
        11,
        &json!({"sleep": false, "intensity": 50, "frequency": 5, "speed": 4, "trigger_mode": 1,
                "effect_mode": 1, "cct": 3200, "gm": 100, "hue": 240, "sat": 75}),
        123.0,
    )
    .unwrap();
    assert_eq!(state.effect.unwrap().to_string(), "faulty-bulb");
    assert_eq!(
        (
            state.intensity,
            state.speed,
            state.trigger,
            state.hue,
            state.sat
        ),
        (500, Some(4), Some(1), Some(240), Some(75))
    );
    let error = desktop_effect_state(
        &find("desk"),
        4,
        &json!({"sleep": false, "intensity": 50, "frequency": 5, "cct": 3200, "gm": 70}),
        123.0,
    )
    .unwrap_err();
    assert!(error.to_string().contains("non-neutral G/M"), "{error}");
}

#[test]
fn does_not_silently_replace_local_or_native_records() {
    let library = LocalLibrary::in_memory();
    let mut plan = LibraryImport {
        groups: vec![ImportGroup {
            id: "group:desktop:test".into(),
            name: "Imported".into(),
            members: vec!["back".into()],
        }],
        entries: Vec::new(),
    };
    library.import_library(&plan, true, false).unwrap();
    let mut changed = plan.clone();
    changed.groups[0].name = "Changed".into();
    let error = library.import_library(&changed, true, false).unwrap_err();
    assert!(error.to_string().contains("replacement"), "{error}");
    library
        .set_native_group(
            "group:desktop:test",
            Some(NativeGroup {
                address: 0xc100,
                managed: vec!["back".into()],
                status: NativeStatus::Ready,
            }),
        )
        .unwrap();
    plan.entries.clear();
    let error = library.import_library(&plan, true, true).unwrap_err();
    assert!(
        error.to_string().contains("native subscriptions"),
        "{error}"
    );
}

// ----- Rust-specific -----

#[test]
fn rounds_fractional_desktop_hue_and_saturation() {
    let state = desktop_state(
        &find("back"),
        1,
        &json!({"hue": 120.4, "sat": 79.5, "intensity": 500, "sleep": false}),
        123.0,
    )
    .unwrap();
    assert_eq!((state.hue, state.sat), (Some(120), Some(80)));
}

#[test]
fn reports_invalid_desktop_json_per_record() {
    let rows = json!({
        "fixtures": [{"uuid": "aa", "mac_address": "00:00:00:12:34:56", "code": "400J5"}],
        "scenes": [], "scene_detail": [], "groups": [], "group_detail": [],
        "quick_shots": [{"uuid": "cc", "name": "Night", "update_time": 123}],
        "quickshot_detail": [{"quick_shot_id": "cc", "node_name": "aa", "light_mode": 0,
                              "parameters": "{", "update_time": 123}],
        "presets": [{"id": "a1", "category": 2, "type": 4, "name": "Bad", "data": "nope", "update_time": 1}],
    });
    let report = plan(&["back"], None, &rows).unwrap();
    assert_eq!(report.errors.len(), 2, "{:?}", report.errors);
    assert!(report.errors[0].starts_with("Quickshot Night: Invalid JSON"));
    assert!(report.errors[1].starts_with("Effect preset Bad: Invalid JSON"));
    assert!(report.plan.entries.is_empty());
}

#[test]
fn propagates_database_errors() {
    let result = plan_desktop_import_with(&config(&["back"]), None, |_| {
        Err(BleError::msg("no such table: fixtures"))
    });
    assert_eq!(result.unwrap_err().to_string(), "no such table: fixtures");
}

const SCHEMA_SQL: &str = "
    CREATE TABLE mesh (net_key TEXT, app_key TEXT);
    CREATE TABLE fixtures (uuid TEXT, mac_address TEXT, code TEXT, node_address INTEGER, device_key TEXT);
    CREATE TABLE scenes (uuid TEXT, name TEXT, update_time INTEGER);
    CREATE TABLE scene_detail (scene_uuid TEXT, node_name TEXT);
    CREATE TABLE groups (uuid TEXT, name TEXT, scene_uuid TEXT, update_time INTEGER);
    CREATE TABLE group_detail (group_uuid TEXT, node_name TEXT);
    CREATE TABLE quick_shots (uuid TEXT, name TEXT, update_time INTEGER);
    CREATE TABLE quickshot_detail (quick_shot_id TEXT, node_name TEXT, light_mode INTEGER, parameters TEXT, update_time INTEGER);
    CREATE TABLE presets (id TEXT, category INTEGER, type INTEGER, name TEXT, data TEXT, update_time INTEGER);
";

#[test]
fn single_connection_sqlite_import_matches_json_row_source_and_reads_device_keys() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("desktop.db");
    let dev_key_desk = "b".repeat(32);
    let dev_key_back = "a".repeat(32);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        conn.execute(
            "INSERT INTO mesh VALUES (?1, ?2)",
            ["0".repeat(32), "1".repeat(32)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO fixtures VALUES (?1, ?2, ?3, ?4, ?5)",
            ("aa01", "00:00:00:65:43:21", "400Q5", 6i64, &dev_key_desk),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO fixtures VALUES (?1, ?2, ?3, ?4, ?5)",
            ("aa02", "00:00:00:12:34:56", "400J5", 10i64, &dev_key_back),
        )
        .unwrap();
        conn.execute("INSERT INTO scenes VALUES ('bb-01', 'Studio', 1000)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO scene_detail VALUES ('bb01', '400Q5-654321'), ('bb01', '400J5-123456')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO groups VALUES ('cc01', 'Key', 'bb-01', 1000), ('cc02', 'Implicit', 'bb-01', 1001)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO group_detail VALUES ('cc01', '400J5-123456')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO quick_shots VALUES ('dd01', 'Evening', 1745000000000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO quickshot_detail VALUES ('dd01', '400J5-123456', 0, '{\"cct\":3200,\"gm\":80,\"intensity\":500,\"sleep\":false}', 1745000001000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO quickshot_detail VALUES ('dd01', '400Q5-654321', 0, '{\"cct\":5600,\"intensity\":750,\"sleep\":true}', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO presets VALUES ('ee01', 2, 14, 'Police', '{\"sleep\":false,\"intensity\":50,\"frequency\":5,\"color\":1}', 2000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO presets VALUES ('ee02', 1, 1, 'NonEffect', '{}', 2001)",
            [],
        )
        .unwrap();
    }

    let cfg = config(&["desk", "back"]);
    let fast_report = plan_desktop_import(&db_path, &cfg, Some("Desktop")).unwrap();
    let json_report =
        plan_desktop_import_with(&cfg, Some("Desktop"), |q| desktop_rows(&db_path, q)).unwrap();
    assert_eq!(fast_report, json_report);
    assert!(fast_report.errors.is_empty());
    assert_eq!(fast_report.warnings.len(), 3);
    assert_eq!(fast_report.plan.groups.len(), 2);
    assert_eq!(fast_report.plan.entries.len(), 2);

    // Read-only permissions on the SQLite file must succeed cleanly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let ro_report = plan_desktop_import(&db_path, &cfg, Some("Desktop")).unwrap();
        assert_eq!(ro_report, fast_report);
    }

    let keyed = desktop_device_keys(&db_path, &cfg).unwrap();
    assert_eq!(
        keyed.lights[0].device_key.as_deref(),
        Some(dev_key_desk.as_str())
    );
    assert_eq!(
        keyed.lights[1].device_key.as_deref(),
        Some(dev_key_back.as_str())
    );

    let db = DesktopDb::open(&db_path).unwrap();
    assert_eq!(db.rows("SELECT uuid FROM scenes").unwrap().len(), 1);

    let mut wrong_mesh = cfg.clone();
    wrong_mesh.net_key = "f".repeat(32);
    assert!(
        desktop_device_keys(&db_path, &wrong_mesh)
            .unwrap_err()
            .to_string()
            .contains("mesh keys")
    );
}

#[test]
fn handles_corrupt_and_missing_databases_cleanly() {
    let dir = tempdir().unwrap();
    let corrupt_path = dir.path().join("corrupt.db");
    std::fs::write(&corrupt_path, b"not a valid sqlite database").unwrap();
    let cfg = config(&["back"]);
    assert!(plan_desktop_import(&corrupt_path, &cfg, None).is_err());
    assert!(desktop_device_keys(&corrupt_path, &cfg).is_err());

    let missing_path = dir.path().join("does-not-exist.db");
    assert!(plan_desktop_import(&missing_path, &cfg, None).is_err());
    assert!(desktop_device_keys(&missing_path, &cfg).is_err());
}

#[test]
fn scales_with_many_fixtures_duplicate_names_and_model_dedup() {
    let models = ["200x", "200x-s", "150c", "ray-120c"];
    let mut many_lights = Vec::new();
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("large.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        conn.execute_batch("BEGIN").unwrap();
        for i in 0..20usize {
            let model = models[i / 5];
            let mac = format!("a4:c1:38:00:00:{:02x}", i + 1);
            many_lights.push(light(
                &format!("light_{i}"),
                &format!("Light {i}"),
                &mac,
                (4 + i * 2) as u16,
                model,
            ));
            let code = if i >= 10 { "400J5" } else { "400Q5" };
            conn.execute(
                "INSERT INTO fixtures VALUES (?1, ?2, ?3, ?4, ?5)",
                (
                    format!("f000{i:04x}"),
                    mac,
                    code,
                    (4 + i * 2) as i64,
                    format!("{:032x}", i + 1),
                ),
            )
            .unwrap();
        }
        for q in 0..200usize {
            let id = format!("a000{q:04x}");
            conn.execute(
                "INSERT INTO quick_shots VALUES (?1, ?2, ?3)",
                (&id, format!("Shot {q}"), 1_745_000_000_000i64 + q as i64),
            )
            .unwrap();
            for d in 0..5usize {
                let light_idx = (q + d) % 20;
                let code = if light_idx >= 10 { "400J5" } else { "400Q5" };
                let node_name = format!("{code}-0000{:02x}", light_idx + 1);
                conn.execute(
                    "INSERT INTO quickshot_detail VALUES (?1, ?2, 0, ?3, ?4)",
                    (
                        &id,
                        node_name,
                        r#"{"cct":4500,"gm":100,"intensity":400,"sleep":false}"#,
                        1_745_000_000_000i64 + (q + d) as i64,
                    ),
                )
                .unwrap();
            }
        }
        conn.execute(
            "INSERT INTO presets VALUES ('00000001', 2, 4, 'Repeat (2)', '{\"sleep\":false,\"intensity\":50,\"frequency\":5,\"cct\":3200,\"gm\":100}', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO presets VALUES ('00000002', 2, 14, 'Color Only', '{\"sleep\":false,\"intensity\":50,\"frequency\":5,\"color\":2}', 2)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO presets VALUES ('00000003', 2, 4, 'Extreme CCT', '{\"sleep\":false,\"intensity\":50,\"frequency\":5,\"cct\":9000,\"gm\":100}', 3)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO presets VALUES ('00000004', 2, 4, 'Too Hot', '{\"sleep\":false,\"intensity\":50,\"frequency\":5,\"cct\":12000,\"gm\":100}', 4)",
            [],
        )
        .unwrap();
        for i in 0..150usize {
            conn.execute(
                "INSERT INTO presets VALUES (?1, 2, 4, 'Repeat', '{\"sleep\":false,\"intensity\":50,\"frequency\":5,\"cct\":3200,\"gm\":100}', ?2)",
                (format!("1000{i:04x}"), 100i64 + i as i64),
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
    }

    let cfg = MeshConfig {
        net_key: "0".repeat(32),
        app_key: "1".repeat(32),
        source: 32766,
        lights: many_lights.clone(),
    };
    let fast_report = plan_desktop_import(&db_path, &cfg, Some("Desktop")).unwrap();
    let json_report =
        plan_desktop_import_with(&cfg, Some("Desktop"), |q| desktop_rows(&db_path, q)).unwrap();
    assert_eq!(fast_report, json_report);

    assert_eq!(fast_report.errors.len(), 1);
    assert!(fast_report.errors[0].contains("Effect preset Too Hot:"));
    for l in &many_lights {
        assert!(fast_report.errors[0].contains(&format!("{}:", l.key)));
    }

    let quickshots: Vec<_> = fast_report
        .plan
        .entries
        .iter()
        .filter(|e| e.collection == Collection::Quickshots)
        .collect();
    let presets: Vec<_> = fast_report
        .plan
        .entries
        .iter()
        .filter(|e| e.collection == Collection::Presets)
        .collect();
    assert_eq!(quickshots.len(), 200);
    assert_eq!(presets.len(), 153);
    assert_eq!(
        presets[0].entry.states.keys().collect::<Vec<_>>(),
        vec!["light_0"]
    );
    assert_eq!(
        presets[1].entry.states.keys().collect::<Vec<_>>(),
        vec!["light_10"]
    );
    assert_eq!(
        presets[2].entry.states.keys().collect::<Vec<_>>(),
        vec!["light_15"]
    );
    assert_eq!(presets[3].entry.name, "Desktop: Repeat");
    assert_eq!(presets[4].entry.name, "Desktop: Repeat (3)");
    assert_eq!(presets.last().unwrap().entry.name, "Desktop: Repeat (151)");
    let unique_names: std::collections::HashSet<_> = presets
        .iter()
        .map(|e| e.entry.name.to_lowercase())
        .collect();
    assert_eq!(unique_names.len(), presets.len());
}

#[test]
fn desktop_db_skips_non_effect_preset_blobs_and_applies_read_only_tuning() {
    let cfg = config(&["back"]);
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("desktop-blobs.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let huge = format!(r#"{{"thumb":"{}"}}"#, "X".repeat(65_536));
    conn.execute_batch(SCHEMA_SQL).unwrap();
    conn.execute(
        "INSERT INTO mesh VALUES (?1, ?2)",
        rusqlite::params![cfg.net_key, cfg.app_key],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO fixtures VALUES ('aa01', ?1, '400J5', 10, ?2)",
        rusqlite::params![cfg.lights[0].mac, "a".repeat(32)],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO presets VALUES ('ee01', 2, 4, 'Flash', '{\"sleep\":false,\"intensity\":50,\"frequency\":5,\"cct\":3200,\"gm\":100}', 1000)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO presets VALUES ('ee02', 1, 1, 'LargeColorBlob', ?1, 1001)",
        rusqlite::params![huge],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO presets VALUES ('ee03', 3, 1, 'InvalidJsonNonEffect', 'not-json', 1002)",
        [],
    )
    .unwrap();
    drop(conn);

    let report = plan_desktop_import(&db_path, &cfg, Some("Desktop")).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.plan.entries.len(), 1);
    assert_eq!(report.plan.entries[0].entry.name, "Desktop: Flash");
    assert!(report.warnings.iter().any(|w| w.contains("LargeColorBlob")));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("InvalidJsonNonEffect"))
    );
}

#[test]
fn unreproducible_effect_preset_error_dedup_is_byte_identical_even_with_colliding_names() {
    let tricky_lights = vec![
        light("l0", "cop-car", "AA:BB:CC:DD:00:00", 10, "200x"),
        light("l1", "200x", "AA:BB:CC:DD:00:01", 11, "200x"),
        light("l2", "CCT", "AA:BB:CC:DD:00:02", 12, "200x"),
        light("l3", "does", "AA:BB:CC:DD:00:03", 13, "200x-s"),
        light("l4", "", "AA:BB:CC:DD:00:04", 14, "200x-s"),
        light("l5", "$1$&", "AA:BB:CC:DD:00:05", 15, "200x"),
    ];
    let cfg = MeshConfig {
        net_key: "0".repeat(32),
        app_key: "1".repeat(32),
        source: 32766,
        lights: tricky_lights.clone(),
    };
    let presets = vec![
        json!({
            "id": "00000000000000000000000000000001",
            "category": 2,
            "type": 14,
            "name": "Police",
            "data": r#"{"sleep":false,"intensity":50,"frequency":5,"color":1}"#,
            "update_time": 1000
        }),
        json!({
            "id": "00000000000000000000000000000002",
            "category": 2,
            "type": 4,
            "name": "TooCold",
            "data": r#"{"sleep":false,"intensity":50,"frequency":5,"cct":9000,"gm":100}"#,
            "update_time": 1001
        }),
        json!({
            "id": "00000000000000000000000000000003",
            "category": 2,
            "type": 4,
            "name": "Tinted",
            "data": r#"{"sleep":false,"intensity":50,"frequency":5,"cct":3200,"gm":150}"#,
            "update_time": 1002
        }),
        json!({
            "id": "00000000000000000000000000000004",
            "category": 2,
            "type": 99,
            "name": "UnknownType",
            "data": r#"{"sleep":false,"intensity":50,"frequency":5}"#,
            "update_time": 1003
        }),
        json!({
            "id": "00000000000000000000000000000005",
            "category": 2,
            "type": 14,
            "name": "SentinelPayload",
            "data": r#"{"sleep":false,"intensity":50,"frequency":5,"color":0,"\u0000__AMARAN_LIGHT_NAME__\u0000":1}"#,
            "update_time": 1004
        }),
    ];

    let report = plan_desktop_import_with(&cfg, Some("Desktop"), |q| {
        Ok(if q.contains("FROM presets") {
            presets.clone()
        } else {
            Vec::new()
        })
    })
    .unwrap();
    assert_eq!(report.errors.len(), presets.len());

    let expected: Vec<String> = presets
        .iter()
        .map(|preset| {
            let kind = preset["type"].as_i64().unwrap();
            let name = preset["name"].as_str().unwrap();
            let updated = preset["update_time"].as_f64().unwrap();
            let data: Value = serde_json::from_str(preset["data"].as_str().unwrap()).unwrap();
            let failures: Vec<String> = tricky_lights
                .iter()
                .map(|l| {
                    let err = desktop_effect_state(l, kind, &data, updated).unwrap_err();
                    format!("{}: {err}", l.key)
                })
                .collect();
            format!(
                "Effect preset {name}: No configured fixture can reproduce it ({})",
                failures.join("; ")
            )
        })
        .collect();
    assert_eq!(report.errors, expected);
    // Explicitly assert JSON-escaped sentinel key is NOT corrupted with fixture names.
    assert!(report.errors[4].contains("'\0__AMARAN_LIGHT_NAME__\0'"));
    assert!(!report.errors[4].contains("'cop-car'"));
    assert!(!report.errors[4].contains("'200x'"));

    let empty_cfg = MeshConfig {
        lights: Vec::new(),
        ..cfg
    };
    let empty_report = plan_desktop_import_with(&empty_cfg, Some("Desktop"), |q| {
        Ok(if q.contains("FROM presets") {
            vec![presets[0].clone()]
        } else {
            Vec::new()
        })
    })
    .unwrap();
    assert_eq!(
        empty_report.errors,
        vec![
            "Effect preset Police: No configured fixture can reproduce it (no fixtures configured)"
        ]
    );
}
