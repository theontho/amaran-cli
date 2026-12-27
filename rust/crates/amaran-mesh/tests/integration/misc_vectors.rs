//! Color, transition, composition, proxy and media vectors generated from the TypeScript implementation.

use crate::common;
use std::collections::HashSet;

use amaran_mesh::FixtureState;
use amaran_mesh::colors::{color_to_hsi, infer_simulated_kelvin, kelvin_to_hsi};
use amaran_mesh::configuration::{self as config, MeshModel, composition};
use amaran_mesh::media::{self, MediaSample};
use amaran_mesh::proxy::proxy_fragments;
use amaran_mesh::transitions::interpolate_state;
use common::*;
use serde_json::{Value, json};

fn hsi_json(hsi: amaran_mesh::colors::Hsi) -> Value {
    json!({"hue": hsi.hue, "saturation": hsi.saturation})
}

#[test]
fn colors_match_typescript() {
    let vectors = fixture("colors.json");
    let kelvins = vectors["kelvins"].as_array().unwrap();
    assert!(kelvins.len() > 2000);
    for v in kelvins {
        let kelvin = n(&v[0]);
        assert_eq!(
            hsi_json(kelvin_to_hsi(kelvin).unwrap()),
            v[1],
            "kelvin {kelvin}"
        );
    }
    for v in vectors["colors"].as_array().unwrap() {
        check(
            &v.to_string(),
            color_to_hsi(s(&v["value"])),
            &v["result"],
            hsi_json,
        );
    }
    for v in vectors["infers"].as_array().unwrap() {
        let out = infer_simulated_kelvin(
            Some(n(&v["hue"]) as u32),
            Some(n(&v["sat"]) as u32),
            n(&v["min"]),
            n(&v["max"]),
        );
        assert_eq!(json!(out), v["out"], "{v}");
    }
    for v in vectors["kelvinErrors"].as_array().unwrap() {
        let kelvin = v["value"].as_f64().unwrap_or(f64::NAN);
        check(
            &v.to_string(),
            kelvin_to_hsi(kelvin),
            &v["result"],
            hsi_json,
        );
    }
    assert_eq!(infer_simulated_kelvin(None, Some(1), 2500.0, 7500.0), None);
}

#[test]
fn simulated_cct_anchors() {
    let cases = [
        (2500.0, 33, 36),
        (2400.0, 33, 36),
        (2200.0, 32, 47),
        (2000.0, 31, 58),
        (1500.0, 30, 72),
        (1200.0, 31, 84),
        (1000.0, 32, 90),
        (7500.0, 200, 20),
        (9000.0, 210, 20),
        (12000.0, 220, 20),
        (20000.0, 220, 24),
    ];
    for (kelvin, hue, saturation) in cases {
        let hsi = kelvin_to_hsi(kelvin).unwrap();
        assert_eq!((hsi.hue, hsi.saturation), (hue, saturation), "{kelvin}");
    }
}

#[test]
fn ray_simulated_cct_has_its_own_table() {
    use amaran_mesh::LightModel;
    use amaran_mesh::colors::{infer_simulated_kelvin_for, kelvin_to_hsi_for};
    let ray = Some(LightModel::AmaranRay120c);
    for (kelvin, hue, saturation) in [
        (1000.0, 16, 99),
        (1500.0, 20, 97),
        (2200.0, 28, 89),
        (2500.0, 30, 86),
    ] {
        let hsi = kelvin_to_hsi_for(kelvin, ray).unwrap();
        assert_eq!((hsi.hue, hsi.saturation), (hue, saturation), "{kelvin}");
    }
    // Other models keep the 150c table.
    let hsi = kelvin_to_hsi_for(1000.0, Some(LightModel::Amaran150c)).unwrap();
    assert_eq!((hsi.hue, hsi.saturation), (32, 90));
    // The 120c's native range is 2300-10000K, so 1500K is simulated.
    assert_eq!(
        infer_simulated_kelvin_for(Some(20), Some(97), 2300.0, 10000.0, ray),
        Some(1500)
    );
    assert_eq!(
        infer_simulated_kelvin_for(Some(16), Some(99), 2300.0, 10000.0, ray),
        Some(1000)
    );
}

#[test]
fn ray_inference_falls_back_to_the_default_table() {
    use amaran_mesh::LightModel;
    use amaran_mesh::colors::infer_simulated_kelvin_for;
    // Ray scenes saved with the default table's 1000K colour still infer.
    let ray = Some(LightModel::AmaranRay120c);
    assert_eq!(
        infer_simulated_kelvin_for(Some(32), Some(90), 2300.0, 10000.0, ray),
        Some(1000)
    );
}

#[test]
fn transitions_match_typescript() {
    for v in fixture("transitions.json").as_array().unwrap() {
        let from: FixtureState = serde_json::from_value(v["from"].clone()).unwrap();
        let to: FixtureState = serde_json::from_value(v["to"].clone()).unwrap();
        let result = interpolate_state(&from, &to, n(&v["fraction"])).map(Some);
        check(&v.to_string(), result, &v["result"], state_json);
    }
}

#[test]
fn interpolates_shortest_hue_and_crosses_modes_through_zero() {
    // Port of bleStack.test.ts "interpolates CCT/tint and shortest-path hue".
    let initial: FixtureState = serde_json::from_value(json!({
        "sleep": true, "intensity": 10, "mode": "cct", "cct": 3200, "gm": 0, "observedAt": "x"
    }))
    .unwrap();
    let from = FixtureState {
        sleep: false,
        mode: amaran_mesh::Mode::Hsi,
        hue: Some(350),
        sat: Some(100),
        ..initial.clone()
    };
    let to = FixtureState {
        hue: Some(10),
        ..from.clone()
    };
    assert_eq!(interpolate_state(&from, &to, 0.5).unwrap().hue, Some(0));
    let a = FixtureState {
        gm: Some(-20),
        ..initial.clone()
    };
    let b = FixtureState {
        cct: Some(5200),
        gm: Some(20),
        ..initial.clone()
    };
    let mid = interpolate_state(&a, &b, 0.5).unwrap();
    assert_eq!((mid.cct, mid.gm), (Some(4200), Some(0)));
    let awake = FixtureState {
        sleep: false,
        ..initial
    };
    assert_eq!(interpolate_state(&awake, &from, 0.5).unwrap().intensity, 0);
}

#[test]
fn compositions_match_typescript() {
    let vectors = fixture("misc.json");
    for v in vectors["compositions"].as_array().unwrap() {
        let result = composition(&unhex(s(&v["data"])), n(&v["primary"]) as u16);
        check(&v.to_string(), result, &v["result"], |c| {
            serde_json::to_value(c).unwrap()
        });
    }
}

#[test]
fn proxy_fragments_match_typescript() {
    for v in fixture("misc.json")["proxies"].as_array().unwrap() {
        let fragments = proxy_fragments(
            n(&v["type"]) as u8,
            &unhex(s(&v["data"])),
            n(&v["size"]) as usize,
        );
        let expected: Vec<&str> = v["fragments"].as_array().unwrap().iter().map(s).collect();
        assert_eq!(
            fragments.iter().map(|f| hex(f)).collect::<Vec<_>>(),
            expected,
            "{v}"
        );
        // And the assembler reverses them.
        let mut assembler = amaran_mesh::proxy::ProxyAssembler::new();
        let mut last = None;
        for fragment in &fragments {
            if fragment.len() >= 2 {
                last = assembler.push(fragment).unwrap();
            }
        }
        if !unhex(s(&v["data"])).is_empty() {
            assert_eq!(last.unwrap().data, unhex(s(&v["data"])));
        }
    }
}

#[test]
fn media_decoders_match_typescript() {
    let vectors = fixture("misc.json");
    let sample_json = |sample: MediaSample| serde_json::to_value(sample).unwrap();
    for v in vectors["audio"].as_array().unwrap() {
        // Compare RMS as f64 so `1` (JS) and `1.0` (serde) are equal; the value must match exactly.
        let rms = |sample: MediaSample| match sample {
            MediaSample::Audio { rms } => json!({ "rms": rms.to_string() }),
            MediaSample::Image { .. } => unreachable!(),
        };
        let mut expected = v["result"].clone();
        if let Some(value) = expected.pointer_mut("/ok/rms") {
            *value = json!(value.as_f64().unwrap().to_string());
        }
        check(
            &v.to_string(),
            media::decode_audio(&unhex(s(&v["data"]))),
            &expected,
            rms,
        );
    }
    for v in vectors["image"].as_array().unwrap() {
        check(
            &v.to_string(),
            media::decode_image(&unhex(s(&v["data"]))),
            &v["result"],
            sample_json,
        );
    }
}

#[test]
fn decodes_rms_and_image_averages() {
    // Port of programs.test.ts "decodes RMS and image averages without accepting nonfinite samples".
    let mut pcm = Vec::new();
    pcm.extend(0.5f32.to_le_bytes());
    pcm.extend((-0.5f32).to_le_bytes());
    assert_eq!(
        media::decode_audio(&pcm).unwrap(),
        MediaSample::Audio { rms: 0.5 }
    );
    pcm[..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(
        media::decode_audio(&pcm)
            .unwrap_err()
            .to_string()
            .contains("Nonfinite")
    );
    assert_eq!(
        media::decode_image(&[0, 255, 0, 255, 0, 0]).unwrap(),
        MediaSample::Image { rgb: [128, 128, 0] }
    );
}

// ---- Ports of meshConfiguration.test.ts / nativeGroups.test.ts (pure parts) ----

#[test]
fn decodes_desktop_captured_composition() {
    let raw =
        unhex("020011020102333369000a0000000a01000002000300001002100410061007100013011311020000");
    let result = composition(&raw, 6).unwrap();
    assert_eq!(result.company, 0x0211);
    assert_eq!(result.models.len(), 11);
    assert_eq!(
        result.models.last().unwrap(),
        &MeshModel {
            element: 6,
            company: Some(0x0211),
            model: 0
        }
    );
    assert!(
        composition(&raw[..raw.len() - 1], 6)
            .unwrap_err()
            .to_string()
            .contains("Truncated")
    );
}

#[test]
fn encodes_vendor_group_requests_and_parses_status() {
    let model = MeshModel {
        element: 6,
        company: Some(0x0211),
        model: 0,
    };
    let request = config::subscription_change_request(&model, 0xc100, false).unwrap();
    assert_eq!(hex(&request), "801b060000c111020000");
    let status = unhex("801f00060000c111020000");
    assert!(config::accepts_subscription_change(&model, 0xc100, &status));
    assert!(!config::accepts_subscription_change(
        &model, 0xc101, &status
    ));
    config::check_subscription_change(&status).unwrap();
    assert_eq!(
        hex(&config::subscriptions_request(&model)),
        "802b060011020000"
    );
    let list = unhex("802c0006001102000000c1");
    assert!(config::accepts_subscriptions(&model, &list));
    assert_eq!(
        config::parse_subscriptions(&model, &list).unwrap(),
        vec![0xc100]
    );
    assert!(
        config::subscription_change_request(&model, 0xffff, false)
            .unwrap_err()
            .to_string()
            .contains("Group address")
    );
    let removal = config::subscription_change_request(&model, 0xc100, true).unwrap();
    assert_eq!(removal[1], 0x1c);
}

#[test]
fn sig_model_requests_bindings_and_key_refresh() {
    let model = MeshModel {
        element: 6,
        company: None,
        model: 0x1000,
    };
    assert_eq!(hex(&config::model_bindings_request(&model)), "804b06000010");
    assert_eq!(hex(&config::subscriptions_request(&model)), "802906000010");
    // Model App List: status 0, element 6, model 0x1000, indexes 0 and 0xabc packed, then 0x123.
    let mut list = unhex("804c0006000010");
    list.extend([0x00, 0xc0, 0xab, 0x23, 0x01]);
    assert!(config::accepts_model_bindings(&model, &list));
    assert_eq!(
        config::parse_model_bindings(&model, &list).unwrap(),
        vec![0, 0xabc, 0x123]
    );
    let mut failed = list.clone();
    failed[2] = 4;
    assert_eq!(
        config::parse_model_bindings(&model, &failed)
            .unwrap_err()
            .to_string(),
        "App binding read failed with mesh status 4"
    );
    assert_eq!(
        config::parse_model_bindings(&model, &list[..list.len() - 4])
            .unwrap_err()
            .to_string(),
        "Truncated app index list"
    );
    let mut odd = unhex("802a0006000010");
    odd.push(1);
    assert!(
        config::parse_subscriptions(&model, &odd)
            .unwrap_err()
            .to_string()
            .contains("Truncated")
    );

    assert_eq!(config::key_refresh_phase_request(), vec![0x80, 0x15, 0, 0]);
    let phase = unhex("801700000000");
    assert!(config::accepts_key_refresh_phase(&phase));
    assert_eq!(config::parse_key_refresh_phase("Desk", &phase).unwrap(), 0);
    assert_eq!(
        config::parse_key_refresh_phase("Desk", &unhex("801702000001"))
            .unwrap_err()
            .to_string(),
        "Desk: key-refresh phase query failed (2)"
    );

    let composition = composition(&unhex("020011020000000001000300000001000010"), 6).unwrap();
    assert_eq!(config::native_group_model(&composition, 6), Some(model));
    assert_eq!(config::native_group_model(&composition, 7), None);
}

#[test]
fn selects_unused_group_addresses() {
    let used: HashSet<u16> = [0xc000, 0xc100, 0xc101].into();
    assert_eq!(config::select_group_address(None, &used).unwrap(), 0xc102);
    assert_eq!(
        config::select_group_address(Some(0xc200), &used).unwrap(),
        0xc200
    );
    assert_eq!(
        config::select_group_address(Some(0xc000), &used)
            .unwrap_err()
            .to_string(),
        "Choose an unused group address in 0xc000-0xfeff"
    );
    assert!(config::select_group_address(Some(0xbfff), &HashSet::new()).is_err());
    let full: HashSet<u16> = (0xc100..=0xfeff).collect();
    assert!(config::select_group_address(None, &full).is_err());
}
