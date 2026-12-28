//! Ports of the "persistent mesh sequence identity" tests and mesh.json schema rules.

use std::fs;
use std::path::Path;

use amaran_mesh::storage::{LOCK_FILE, SEQUENCE_FILE, to_json_text};
use amaran_mesh::{Error, MeshConfig, SequenceStore, atomic_json, load_mesh_config};
use serde_json::{Value, json};

fn directory() -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("amaran-sequence-test-")
        .tempdir()
        .unwrap();
    atomic_json(
        &dir.path().join(SEQUENCE_FILE),
        &json!({"networkId": "test", "source": 32766, "next": 0}),
    )
    .unwrap();
    dir
}

fn saved(dir: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(dir.join(SEQUENCE_FILE)).unwrap()).unwrap()
}

#[test]
fn reserves_counters_before_use_and_never_reuses_them() {
    let dir = directory();
    let mut first = SequenceStore::open(dir.path(), "test", 32766).unwrap();
    assert_eq!(first.take().unwrap(), 0);
    assert_eq!(saved(dir.path())["next"], 128);
    let error = SequenceStore::open(dir.path(), "test", 32766).unwrap_err();
    assert!(matches!(error, Error::Locked(_)));
    assert!(error.to_string().contains("locked"));
    for expected in 1..128 {
        assert_eq!(first.take().unwrap(), expected);
    }
    assert_eq!(saved(dir.path())["next"], 128);
    assert_eq!(first.take().unwrap(), 128);
    assert_eq!(saved(dir.path())["next"], 256);
    first.close().unwrap();
    assert!(matches!(first.take(), Err(Error::SequenceClosed)));
    let mut next = SequenceStore::open(dir.path(), "test", 32766).unwrap();
    assert_eq!(next.take().unwrap(), 256);
    drop(next);
    assert!(!dir.path().join(LOCK_FILE).exists());
}

#[test]
fn fails_closed_on_identity_mismatch_missing_state_and_exhaustion() {
    let dir = directory();
    let error = SequenceStore::open(dir.path(), "other", 32766).unwrap_err();
    assert!(error.to_string().contains("identity changed"));
    assert!(
        !dir.path().join(LOCK_FILE).exists(),
        "failed open releases the lock"
    );
    assert!(SequenceStore::open(dir.path(), "test", 1).is_err());

    atomic_json(
        &dir.path().join(SEQUENCE_FILE),
        &json!({"networkId": "test", "source": 32766, "next": 0x1000000}),
    )
    .unwrap();
    let mut exhausted = SequenceStore::open(dir.path(), "test", 32766).unwrap();
    assert!(
        exhausted
            .take()
            .unwrap_err()
            .to_string()
            .contains("exhausted")
    );
    exhausted.close().unwrap();

    atomic_json(
        &dir.path().join(SEQUENCE_FILE),
        &json!({"networkId": "test", "source": 32766, "next": 0xffff80}),
    )
    .unwrap();
    let mut near = SequenceStore::open(dir.path(), "test", 32766).unwrap();
    assert_eq!(near.take().unwrap(), 0xffff80);
    assert_eq!(saved(dir.path())["next"], 0x1000000);
    drop(near);

    for bad in [
        json!({"networkId": "test", "source": 32766, "next": 0x1000001}),
        json!({"networkId": "test", "source": 32766, "next": 1.5}),
        json!({"source": 32766, "next": 0}),
    ] {
        atomic_json(&dir.path().join(SEQUENCE_FILE), &bad).unwrap();
        assert!(
            SequenceStore::open(dir.path(), "test", 32766).is_err(),
            "{bad}"
        );
        assert!(!dir.path().join(LOCK_FILE).exists());
    }

    fs::remove_file(dir.path().join(SEQUENCE_FILE)).unwrap();
    let error = SequenceStore::open(dir.path(), "test", 32766).unwrap_err();
    assert!(error.to_string().contains("missing"));
}

#[test]
fn lock_contains_pid_and_stale_locks_are_replaced() {
    let dir = directory();
    let lock = dir.path().join(LOCK_FILE);
    {
        let _store = SequenceStore::open(dir.path(), "test", 32766).unwrap();
        assert_eq!(
            fs::read_to_string(&lock).unwrap(),
            format!("{}\n", std::process::id())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    // A PID that cannot exist is treated as stale.
    fs::write(&lock, "999999999\n").unwrap();
    let store = SequenceStore::open(dir.path(), "test", 32766).unwrap();
    drop(store);
    // Unparseable or empty lock files are never removed automatically.
    for text in ["", "abc\n", "0\n"] {
        fs::write(&lock, text).unwrap();
        assert!(
            matches!(
                SequenceStore::open(dir.path(), "test", 32766),
                Err(Error::Locked(_))
            ),
            "{text:?}"
        );
        assert!(lock.exists());
    }
}

#[test]
fn atomic_json_matches_json_stringify_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("nested/deeper/state.json");
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Record {
        network_id: &'static str,
        source: u16,
        next: u32,
        list: Vec<u8>,
        empty: Vec<u8>,
    }
    let record = Record {
        network_id: "abc",
        source: 1,
        next: 128,
        list: vec![1, 2],
        empty: vec![],
    };
    atomic_json(&file, &record).unwrap();
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "{\n  \"networkId\": \"abc\",\n  \"source\": 1,\n  \"next\": 128,\n  \"list\": [\n    1,\n    2\n  ],\n  \"empty\": []\n}\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(file.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    assert_eq!(
        fs::read_dir(file.parent().unwrap()).unwrap().count(),
        1,
        "no temporary file left"
    );
    assert_eq!(to_json_text(&json!({})).unwrap(), "{}\n");
}

fn config() -> Value {
    json!({
        "netKey": "7dd7364cd842ad18c17c2b820c84c3d6",
        "appKey": "63964771734FBD76E3B40519D1D94A48",
        "source": 32766,
        "lights": [
            {"key": "desk", "name": "200x desk", "address": 6, "mac": "", "model": "200x-s"},
            {"key": "back", "name": "150c back", "address": 10, "mac": "AA:BB", "model": "150c", "deviceKey": "2b7e151628aed2a6abf7158809cf4f3c", "extra": true}
        ],
        "ignored": 1
    })
}

fn with(path: &str, value: Value) -> Value {
    let mut config = config();
    *config.pointer_mut(path).unwrap() = value;
    config
}

#[test]
fn mesh_config_accepts_valid_files_and_round_trips() {
    let parsed = MeshConfig::from_json(&config()).unwrap();
    assert_eq!(parsed.source, 32766);
    assert_eq!(
        parsed.lights[1].device_key.as_deref(),
        Some("2b7e151628aed2a6abf7158809cf4f3c")
    );
    let text = serde_json::to_string(&parsed).unwrap();
    assert_eq!(MeshConfig::from_json_str(&text).unwrap(), parsed);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert!(value["lights"][0].get("deviceKey").is_none());
    assert_eq!(value["lights"][0]["model"], "200x-s");
    parsed.validate().unwrap();

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("mesh.json"), config().to_string()).unwrap();
    assert_eq!(load_mesh_config(dir.path()).unwrap(), parsed);
    let float_address = with("/lights/0/address", json!(6.0));
    assert!(MeshConfig::from_json(&float_address).is_ok());
}

#[test]
fn mesh_config_rejects_overlaps_duplicates_and_bad_fields() {
    let overlap = |value: Value| MeshConfig::from_json(&value).unwrap_err().to_string();
    assert!(
        overlap(with("/source", json!(7))).contains("Controller source overlaps a fixture element")
    );
    assert!(overlap(with("/source", json!(6))).contains("overlaps"));
    assert!(MeshConfig::from_json(&with("/source", json!(1))).is_err());
    let mut duplicate = config();
    let first = duplicate["lights"][0].clone();
    duplicate["lights"] = json!([first.clone(), first]);
    let message = overlap(duplicate);
    assert!(
        message.contains("Overlapping fixture elements")
            && message.contains("Duplicate fixture keys"),
        "{message}"
    );
    assert!(overlap(with("/lights/1/address", json!(7))).contains("Overlapping fixture elements"));
    assert!(overlap(with("/lights/1/address", json!(5))).contains("Overlapping fixture elements"));
    assert!(MeshConfig::from_json(&with("/lights/1/address", json!(8))).is_ok());

    for (path, value) in [
        ("/netKey", json!("00")),
        ("/appKey", json!("zz".repeat(16))),
        ("/source", json!(0x8000)),
        ("/source", json!(2.5)),
        ("/source", json!("2")),
        ("/lights", json!([])),
        ("/lights/0/key", json!("bad key")),
        ("/lights/0/key", json!("")),
        ("/lights/0/name", json!("")),
        ("/lights/0/address", json!(1)),
        ("/lights/0/address", json!(0x8000)),
        ("/lights/0/model", json!("300c")),
        ("/lights/0/mac", json!(null)),
        ("/lights/1/deviceKey", json!("1234")),
    ] {
        assert!(
            MeshConfig::from_json(&with(path, value.clone())).is_err(),
            "{path} = {value}"
        );
    }
    assert!(MeshConfig::from_json(&with("/lights/0/key", json!("Desk_1-a"))).is_ok());
}

#[test]
fn atomic_json_cleans_up_temp_files_on_failure_and_supports_concurrency() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("blocked");
    fs::create_dir(&blocked).unwrap();
    assert!(atomic_json(&blocked, &json!({"ok": true})).is_err());
    assert!(atomic_json(&blocked, &json!({"ok": true})).is_err());
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        1,
        "failed rename must not leak temporary files"
    );

    let shared = dir.path().join("concurrent.json");
    std::thread::scope(|scope| {
        for i in 0..8u32 {
            let path = &shared;
            scope.spawn(move || {
                for j in 0..5u32 {
                    atomic_json(path, &json!({"worker": i, "iter": j})).unwrap();
                }
            });
        }
    });
    assert!(shared.exists());
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        2,
        "no leftover temp files after concurrent atomic_json calls"
    );
}

#[test]
fn sequence_store_treats_out_of_range_pid_as_stale() {
    let dir = directory();
    let lock = dir.path().join(LOCK_FILE);
    fs::write(&lock, "999999999999\n").unwrap();
    let store = SequenceStore::open(dir.path(), "test", 32766).unwrap();
    drop(store);
}

#[test]
fn mesh_config_validate_matches_from_json_directly_for_small_and_large_configs() {
    use amaran_mesh::{LightModel, MeshLight};

    let base = MeshConfig::from_json(&config()).unwrap();
    base.validate().unwrap();

    // Small config invalid field parity checks
    let mut bad = base.clone();
    bad.net_key = "00".into();
    bad.app_key = "zz".repeat(16);
    bad.source = 1;
    bad.lights[0].key = "bad key".into();
    bad.lights[0].name = String::new();
    bad.lights[0].address = 0x8000;
    bad.lights[1].device_key = Some("1234".into());
    let direct_err = bad.validate().unwrap_err().to_string();
    let serde_err = MeshConfig::from_json(&serde_json::to_value(&bad).unwrap())
        .unwrap_err()
        .to_string();
    assert_eq!(direct_err, serde_err);

    // Empty lights parity
    let mut empty = base.clone();
    empty.lights.clear();
    assert_eq!(
        empty.validate().unwrap_err().to_string(),
        MeshConfig::from_json(&serde_json::to_value(&empty).unwrap())
            .unwrap_err()
            .to_string()
    );

    // Overlap & duplicate key parity for both small (N<=16) and large (N>16) configs
    for n in [4usize, 24usize] {
        let mut lights: Vec<MeshLight> = (0..n)
            .map(|i| MeshLight {
                key: format!("light_{i}"),
                name: format!("Light {i}"),
                mac: format!("aa:bb:cc:dd:00:{:02x}", i),
                address: (4 + i * 2) as u16,
                model: LightModel::Amaran200xS,
                device_key: None,
            })
            .collect();
        let valid = MeshConfig {
            net_key: base.net_key.clone(),
            app_key: base.app_key.clone(),
            source: 32766,
            lights: lights.clone(),
        };
        valid.validate().unwrap();

        // Source overlap + element overlap + duplicate key simultaneously
        lights[n - 1].address = lights[0].address + 1;
        lights[n - 1].key = lights[0].key.clone();
        let mut invalid = valid.clone();
        invalid.source = lights[1].address + 1;
        invalid.lights = lights;
        let direct = invalid.validate().unwrap_err().to_string();
        let via_serde = MeshConfig::from_json(&serde_json::to_value(&invalid).unwrap())
            .unwrap_err()
            .to_string();
        assert_eq!(direct, via_serde);
        assert!(direct.contains("Controller source overlaps a fixture element"));
        assert!(direct.contains("Overlapping fixture elements"));
        assert!(direct.contains("Duplicate fixture keys"));
    }
}
