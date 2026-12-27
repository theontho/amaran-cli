//! Telink packet, effect and decoder vectors generated from the TypeScript implementation.

use crate::common;
use amaran_mesh::effects::{self, Effect, EffectOptions, effect_packet};
use amaran_mesh::fan::describe_fan;
use amaran_mesh::packets::{packet, packet_bits};
use amaran_mesh::product::decode_product_info;
use amaran_mesh::telink::{
    self, FanMode, decode_fan, decode_state, parse_fan_code, parse_fan_mode,
};
use common::*;
use serde_json::{Value, json};

fn packet_json(result: amaran_mesh::Result<[u8; 10]>) -> amaran_mesh::Result<Value> {
    result.map(|p| json!(hex(&p)))
}

#[test]
fn command_packets_match_typescript() {
    let vectors = fixture("packets.json");
    for v in vectors["packets"].as_array().unwrap() {
        let args = v["args"].as_array().unwrap();
        let arg = |i: usize| n(&args[i]);
        let result = match s(&v["name"]) {
            "readState" => Ok(telink::read_state_packet()),
            "readFan" => Ok(telink::read_fan_packet()),
            "power" => Ok(telink::power_packet(args[0].as_bool().unwrap())),
            "brightness" => telink::brightness_packet(arg(0)),
            "cct" => telink::cct_packet(arg(0), arg(1), arg(2)),
            "hsi" => telink::hsi_packet(arg(0), arg(1), arg(2)),
            "fan" => telink::fan_packet(parse_fan_mode(s(&args[0])).unwrap(), args[1].as_f64()),
            other => panic!("unknown vector {other}"),
        };
        check(&v.to_string(), packet_json(result), &v["result"], |x| x);
    }
    for v in vectors["packetBits"].as_array().unwrap() {
        let bits: u128 = s(&v["bits"]).parse().unwrap();
        assert_eq!(hex(&packet(n(&v["type"]) as u8, bits)), s(&v["out"]));
    }
}

#[test]
fn effect_packets_and_decoding_match_typescript() {
    let vectors = fixture("packets.json");
    let mut decoded = 0;
    for v in vectors["effects"].as_array().unwrap() {
        let o = &v["options"];
        let options = EffectOptions {
            effect: effects::effect_name(s(&o["effect"])).unwrap(),
            intensity: n(&o["intensity"]),
            frequency: n(&o["frequency"]),
            speed: n(&o["speed"]),
            cct: n(&o["cct"]),
            gm: n(&o["gm"]),
            palette: n(&o["palette"]),
            hue: o.get("hue").map(n),
            saturation: o.get("saturation").map(n),
            trigger: o.get("trigger").map(n),
        };
        let result = effect_packet(&options);
        check(
            &v.to_string(),
            packet_json(
                result
                    .as_ref()
                    .map(|p| *p)
                    .map_err(|e| amaran_mesh::Error::Invalid(e.to_string())),
            ),
            &v["result"],
            |x| x,
        );
        if let Ok(p) = result {
            check(
                &format!("decode {v}"),
                decode_state(&p),
                &v["decoded"],
                state_json,
            );
            decoded += 1;
        }
    }
    assert!(decoded > 300);
}

#[test]
fn reply_decoders_match_typescript() {
    let vectors = fixture("packets.json");
    for v in vectors["decodes"].as_array().unwrap() {
        let data = unhex(s(&v["data"]));
        check(
            &format!("state {v}"),
            decode_state(&data),
            &v["state"],
            state_json,
        );
        check(&format!("fan {v}"), decode_fan(&data), &v["fanRaw"], |f| {
            serde_json::to_value(f).unwrap()
        });
        check(
            &format!("described fan {v}"),
            decode_fan(&data),
            &v["fan"],
            |f| serde_json::to_value(f.map(|f| describe_fan(&f))).unwrap(),
        );
        check(
            &format!("product {v}"),
            decode_product_info(&data),
            &v["product"],
            |p| serde_json::to_value(p).unwrap(),
        );
    }
}

#[test]
fn fan_mode_and_effect_name_parsing_match_typescript() {
    let vectors = fixture("packets.json");
    for v in vectors["fanModes"].as_array().unwrap() {
        check(
            &v.to_string(),
            parse_fan_mode(s(&v["value"])),
            &v["result"],
            |m| json!(m.name()),
        );
    }
    for v in vectors["fanNums"].as_array().unwrap() {
        let value = v["value"].as_f64().unwrap_or(f64::NAN);
        check(&v.to_string(), parse_fan_code(value), &v["result"], |m| {
            json!(m.name())
        });
        check(
            &v.to_string(),
            telink::parse_fan_mode_value(&v["value"]),
            &v["result"],
            |m| json!(m.name()),
        );
    }
    for v in vectors["effectNames"].as_array().unwrap() {
        check(
            &v.to_string(),
            effects::effect_name(s(&v["value"])),
            &v["result"],
            |e| json!(e.name()),
        );
    }
}

// ---- Ports of bleStack.test.ts "actual Amaran packet encoding" ----

#[test]
fn encodes_sdk_compatible_power_and_read_requests() {
    assert_eq!(hex(&telink::power_packet(true)), "8d00000000000000018c");
    assert_eq!(hex(&telink::power_packet(false)), "8c00000000000000008c");
    assert_eq!(hex(&telink::read_state_packet()), "0e00000000000000000e");
}

#[test]
fn uses_ten_kelvin_units_and_tenth_percent_brightness() {
    let p = telink::cct_packet(3200.0, 10.0, 0.0).unwrap();
    let bits = packet_bits(&p);
    assert_eq!((bits >> 52) & 1023, 320);
    assert_eq!((bits >> 62) & 1023, 10);
    assert_eq!(p[4], 0);
    assert_eq!(telink::brightness_packet(1.0).unwrap()[7], 64);
}

#[test]
fn decodes_hardware_captured_replies() {
    let on = decode_state(&unhex("da010000004001940202"))
        .unwrap()
        .unwrap();
    assert!(!on.sleep);
    assert_eq!(
        (on.intensity, on.cct, on.mode),
        (10, Some(3200), telink::Mode::Cct)
    );
    let off = decode_state(&unhex("d9000000004001940202"))
        .unwrap()
        .unwrap();
    assert!(off.sleep);
    assert_eq!((off.intensity, off.cct), (10, Some(3200)));
    let cool = decode_state(&unhex("8d0000000040a1a80202"))
        .unwrap()
        .unwrap();
    assert!(cool.sleep);
    assert_eq!(cool.cct, Some(6500));
}

#[test]
fn rejects_corrupt_replies_and_out_of_range_commands() {
    assert!(
        decode_state(&[1; 10])
            .unwrap_err()
            .to_string()
            .contains("checksum")
    );
    for value in [f64::NAN, f64::INFINITY, -1.0, 1001.0] {
        assert!(telink::brightness_packet(value).is_err());
    }
    assert!(telink::cct_packet(12000.0, 10.0, 0.0).is_err());
    assert!(telink::hsi_packet(361.0, 100.0, 10.0).is_err());
}

#[test]
fn encodes_neutral_gm_as_index_ten() {
    assert_eq!(
        hex(&telink::cct_packet(3200.0, 10.0, 0.0).unwrap()),
        "59000000004001940282"
    );
    for gm in [-100.0, -30.0, 0.0, 30.0, 100.0] {
        let p = telink::cct_packet(3200.0, 10.0, gm).unwrap();
        assert_eq!(((packet_bits(&p) >> 45) & 127) as f64, gm / 10.0 + 10.0);
    }
}

#[test]
fn every_effect_uses_its_wire_id_and_round_trips() {
    for effect in Effect::ALL {
        let options = EffectOptions {
            effect,
            intensity: 20.0,
            frequency: 1.0,
            speed: 2.0,
            trigger: Some(2.0),
            cct: 3200.0,
            gm: 30.0,
            palette: 0.0,
            hue: None,
            saturation: None,
        };
        let p = effect_packet(&options).unwrap();
        assert_eq!(p[8], effect.id());
        assert_eq!(p[9], 0x87);
        let state = decode_state(&p).unwrap().unwrap();
        assert_eq!(state.mode, telink::Mode::Effect);
        assert_eq!(state.effect, Some(effect));
        assert_eq!(state.intensity, 20);
        assert_eq!(state.frequency, Some(1));
        if effect.has_trigger() {
            assert_eq!(state.trigger, Some(2));
        }
    }
}

/// The Ray 120c's native range (2300-10000K) fits the 10-bit effect CCT field,
/// so an effect started on a Ray at either end keeps its Kelvin.
#[test]
fn effects_encode_the_widest_native_cct_range() {
    for effect in Effect::ALL {
        for kelvin in [2300.0, 10000.0] {
            let p = effect_packet(&EffectOptions {
                effect,
                intensity: 20.0,
                frequency: 1.0,
                speed: 2.0,
                trigger: Some(1.0),
                cct: kelvin,
                gm: 0.0,
                palette: 0.0,
                hue: None,
                saturation: None,
            })
            .unwrap();
            let state = decode_state(&p).unwrap().unwrap();
            assert_eq!(state.effect, Some(effect));
            if let Some(cct) = state.cct {
                assert_eq!(f64::from(cct), kelvin, "{effect:?}");
            }
        }
    }
}

#[test]
fn hsi_effect_layout_does_not_overlap_cct() {
    let p = effect_packet(&EffectOptions {
        effect: Effect::Pulsing,
        intensity: 20.0,
        frequency: 1.0,
        speed: 2.0,
        trigger: Some(2.0),
        cct: 3200.0,
        gm: 0.0,
        palette: 0.0,
        hue: Some(120.0),
        saturation: Some(90.0),
    })
    .unwrap();
    let state = decode_state(&p).unwrap().unwrap();
    assert_eq!(state.effect, Some(Effect::Pulsing));
    assert_eq!(
        (state.hue, state.sat, state.speed, state.trigger),
        (Some(120), Some(90), Some(2), Some(2))
    );
    assert_eq!((state.intensity, state.frequency), (20, Some(1)));
    assert_eq!((state.cct, state.gm), (None, None));
}

#[test]
fn decodes_fan_telemetry_and_rejects_unknown_modes() {
    let mut p = [0u8; 10];
    p[3] = 0x40;
    p[4] = 4;
    p[5] = 35;
    p[6..8].copy_from_slice(&1200u16.to_le_bytes());
    p[8] = 1;
    p[9] = 9;
    p[0] = amaran_mesh::packets::checksum(&p);
    let fan = decode_fan(&p).unwrap().unwrap();
    assert_eq!((fan.mode, fan.speed, fan.temperature), (1, 1200, 35));
    assert!(fan.supported.smart && fan.supported.medium);
    assert_eq!(telink::fan_packet(FanMode::Smart, None).unwrap()[8], 1);
    assert_eq!(telink::fan_packet(FanMode::Medium, None).unwrap()[8], 5);
    for mode in ["auto", "__proto__", "toString"] {
        assert!(parse_fan_mode(mode).is_err());
    }
    for mode in [-1.0, 8.0, 0.5, f64::NAN] {
        assert!(parse_fan_code(mode).is_err());
    }
}

#[test]
fn encodes_all_fan_modes_and_manual_rpm() {
    for mode in FanMode::ALL {
        assert_eq!(
            parse_fan_mode(&format!(" {} ", mode.name().to_uppercase())).unwrap(),
            mode
        );
        assert_eq!(parse_fan_code(f64::from(mode.code())).unwrap(), mode);
        assert_eq!(parse_fan_mode(&mode.code().to_string()).unwrap(), mode);
        let rpm = (mode == FanMode::Manual).then_some(2200.0);
        let p = telink::fan_packet(mode, rpm).unwrap();
        assert_eq!(p[8], mode.code());
        assert_eq!(p[9], 0x89);
    }
    assert_eq!(
        hex(&telink::fan_packet(FanMode::Manual, Some(2200.0)).unwrap()),
        "29000000000098080089"
    );
    assert_eq!(
        hex(&telink::fan_packet(FanMode::Off, None).unwrap()),
        "8c000000000000000389"
    );
    let max = telink::fan_packet(FanMode::Manual, Some(65535.0)).unwrap();
    assert_eq!(u16::from_le_bytes([max[6], max[7]]), 65535);
    for rpm in [
        None,
        Some(-1.0),
        Some(65536.0),
        Some(0.5),
        Some(f64::NAN),
        Some(f64::INFINITY),
    ] {
        assert!(telink::fan_packet(FanMode::Manual, rpm).is_err());
    }
    assert!(
        telink::fan_packet(FanMode::Smart, Some(0.0))
            .unwrap_err()
            .to_string()
            .contains("only valid")
    );
}
