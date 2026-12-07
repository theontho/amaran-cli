//! Ports of capability, action validation and program schema tests.

use amaran_mesh::media::{MediaSample, MediaSource, media_command};
use amaran_mesh::programs::Program;
use amaran_mesh::storage::{LightModel, MeshLight};
use amaran_mesh::{capabilities, validate_action};
use serde_json::{Map, Value, json};

fn light(model: LightModel, name: &str) -> MeshLight {
    MeshLight {
        key: name.to_lowercase(),
        name: name.into(),
        mac: String::new(),
        address: 6,
        model,
        device_key: None,
    }
}

fn body(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn error(light: &MeshLight, action: &str, value: Value) -> String {
    validate_action(light, action, &body(value))
        .unwrap_err()
        .to_string()
}

#[test]
fn capability_table_matches_typescript() {
    let desk = light(LightModel::Amaran200xS, "200x desk");
    let caps = serde_json::to_value(capabilities(&desk)).unwrap();
    assert_eq!(caps["hsi_support"], false);
    assert_eq!(caps["cct_min"], 2700);
    assert_eq!(caps["cct_max"], 6500);
    assert_eq!(caps["fan_policy"], "native-profile");
    assert_eq!(
        caps["effects"],
        json!([
            "paparazzi",
            "fireworks",
            "tv",
            "fire",
            "lightning",
            "faulty-bulb",
            "pulsing",
            "strobe",
            "explosion"
        ])
    );
    assert_eq!(
        serde_json::to_value(LightModel::Amaran150c.capabilities()).unwrap(),
        json!({
            "cct_support": true, "cct_min": 2500, "cct_max": 7500, "cct_step": 100,
            "hsi_support": true, "rgb_support": false, "advanced_hsi_support": false,
            "gm_support": true, "gm_min": -100, "gm_max": 100, "gm_step": 10,
            "fan_support": true, "fan_policy": "native-profile", "intensity_step": 10,
            "effects": ["paparazzi", "fireworks", "tv", "fire", "lightning", "faulty-bulb", "pulsing", "cop-car", "party-lights"]
        })
    );
    assert_eq!(
        LightModel::Amaran200x.capabilities(),
        LightModel::Amaran200xS.capabilities()
    );
}

#[test]
fn validates_model_capabilities_before_traffic() {
    let desk = light(LightModel::Amaran200xS, "200x desk");
    let back = light(LightModel::Amaran150c, "150c back");
    assert_eq!(
        error(
            &desk,
            "hsi",
            json!({"hue": 0, "saturation": 100, "brightness": 1})
        ),
        "200x desk does not support HSI"
    );
    assert_eq!(
        error(&desk, "cct", json!({"kelvin": 7500})),
        "200x desk CCT must be a finite number between 2700 and 6500"
    );
    assert_eq!(
        error(&desk, "cct", json!({"kelvin": 3200, "gm": 50})),
        "200x desk does not support G/M"
    );
    assert_eq!(
        error(&desk, "simulated-cct", json!({"kelvin": 2000})),
        "200x desk does not support simulated CCT"
    );
    validate_action(
        &back,
        "simulated-cct",
        &body(json!({"kelvin": 2000, "brightness": 50})),
    )
    .unwrap();
    validate_action(&back, "cct", &body(json!({"kelvin": 7500, "gm": -100}))).unwrap();
    validate_action(
        &back,
        "color",
        &body(json!({"color": "#00ff00", "brightness": 100})),
    )
    .unwrap();
    assert_eq!(
        error(&back, "color", json!({"color": 5})),
        "Color must be a name or #RRGGBB"
    );
    assert_eq!(
        error(&back, "color", json!({"color": "#000"})),
        "Black has no hue; use intensity 0 or off instead"
    );
    assert_eq!(
        error(&back, "fly", json!({})),
        "Unsupported BLE action: fly"
    );
    assert_eq!(
        error(&back, "on", json!({"value": 1})),
        "Unsupported on argument: value"
    );
    assert_eq!(
        error(&back, "brightness", json!({})),
        "brightness must be a finite number between 0 and 100"
    );
    assert_eq!(
        error(&back, "brightness", json!({"value": "5"})),
        "brightness must be a finite number between 0 and 100"
    );
    assert_eq!(
        error(&back, "cct", json!({"kelvin": null})),
        "150c back CCT must be a finite number between 2500 and 7500"
    );
    assert_eq!(
        error(&back, "increment-cct", json!({"delta": 8000})),
        "CCT delta must be a finite number between -7500 and 7500"
    );
    assert_eq!(
        error(&back, "effect-speed", json!({"value": 0})),
        "effect frequency must be a finite number between 1 and 10"
    );
}

#[test]
fn rejects_unsupported_effect_variants_and_parameters() {
    let back = light(LightModel::Amaran150c, "150c back");
    let desk = light(LightModel::Amaran200xS, "200x desk");
    // From bleStack.test.ts: these are rejected before traffic.
    // (`{ name: 'strobe' }` on a 150c is rejected because the 150c lacks strobe.)
    assert_eq!(
        error(&back, "effect", json!({"name": "strobe"})),
        "150c back does not support strobe"
    );
    assert_eq!(
        error(&back, "effect", json!({"name": "fire", "kelvin": 3200})),
        "fire uses a palette, not CCT/G/M parameters"
    );
    assert_eq!(
        error(&back, "effect", json!({"name": "fire", "speed": 2})),
        "fire has no animation speed parameter"
    );
    assert_eq!(
        error(
            &back,
            "effect",
            json!({"name": "pulsing", "hue": 120, "saturation": 100, "gm": 0})
        ),
        "An HSI effect cannot also specify CCT/G/M"
    );
    assert_eq!(error(&back, "effect", json!({})), "Effect name is required");
    assert_eq!(
        error(&back, "effect", json!({"name": "disco"})),
        "Unknown effect: disco"
    );
    assert_eq!(
        error(
            &desk,
            "effect",
            json!({"name": "pulsing", "hue": 1, "saturation": 1})
        ),
        "200x desk does not support HSI pulsing"
    );
    assert_eq!(
        error(&back, "effect", json!({"name": "paparazzi", "palette": 1})),
        "paparazzi has no palette parameter"
    );
    assert_eq!(
        error(&back, "effect", json!({"name": "fire", "trigger": 1})),
        "fire has no trigger mode"
    );
    assert_eq!(
        error(&back, "effect", json!({"name": "strobe", "trigger": 1})),
        "150c back does not support strobe"
    );
    assert_eq!(
        error(&desk, "effect", json!({"name": "strobe", "trigger": 1.5})),
        "Trigger mode must be an integer"
    );
    assert_eq!(
        error(&back, "effect", json!({"name": "tv", "palette": 3})),
        "palette must be a finite number between 0 and 2"
    );
    validate_action(
        &back,
        "effect",
        &body(json!({"name": "party_lights", "saturation": 50, "brightness": 10})),
    )
    .unwrap();
    validate_action(
        &back,
        "effect",
        &body(
            json!({"name": "faulty-bulb", "hue": 10, "saturation": 50, "speed": 3, "trigger": 2}),
        ),
    )
    .unwrap();
    validate_action(
        &desk,
        "effect",
        &body(json!({"name": "lightning", "kelvin": 5600, "gm": 0, "speed": 5, "frequency": 3})),
    )
    .unwrap_err();
    validate_action(
        &desk,
        "effect",
        &body(json!({"name": "lightning", "kelvin": 5600, "speed": 5, "frequency": 3})),
    )
    .unwrap();
}

#[test]
fn validates_cue_ordering_and_source_kinds() {
    assert!(Program::from_json(&json!({
        "kind": "timeline", "targets": "all", "duration": 1,
        "steps": [{"at": 1, "action": "brightness", "args": {"value": 1}}, {"at": 0, "action": "off", "args": {}}]
    })).is_err());
    let message = Program::from_json(
        &json!({"kind": "audio", "targets": "all", "source": {"kind": "camera", "device": 0}}),
    )
    .unwrap_err()
    .to_string();
    assert_eq!(message, "Media source does not match program kind");
    assert!(MediaSource::from_json(&json!({"kind": "camera", "device": -1})).is_err());
    assert!(MediaSource::from_json(&json!({"kind": "camera", "device": 65})).is_err());
    assert!(MediaSource::from_json(&json!({"kind": "camera", "device": 1, "extra": 1})).is_err());
    assert!(MediaSource::from_json(&json!({"kind": "image-file", "file": "x", "region": {"x": 0, "y": 0, "width": 0, "height": 1}})).is_err());
    assert!(MediaSource::from_json(&json!({"kind": "samples", "media": "image"})).is_ok());
}

#[test]
fn program_defaults_and_rules() {
    let program = Program::from_json(&json!({"kind": "picker", "targets": ["back"], "source": {"kind": "samples", "media": "image"}})).unwrap();
    assert_eq!(
        (
            program.duration,
            program.restore,
            program.max_brightness,
            program.gain
        ),
        (30.0, true, 100.0, 3.0)
    );
    let timeline = json!({"kind": "timeline", "targets": "all", "duration": 2, "steps": [
        {"at": 0, "action": "brightness", "args": {"value": 2}},
        {"at": 0.5, "action": "effect-stop", "args": {}},
        {"at": 2, "action": "off", "args": {}}
    ]});
    Program::from_json(&timeline).unwrap();
    for (pointer, value) in [
        ("/steps/1/at", json!(0.4)),
        ("/steps/2/at", json!(2.5)),
        ("/duration", json!(0.5)),
        ("/duration", json!(1201)),
        ("/targets", json!([])),
        ("/targets", json!("some")),
        ("/steps/0/action", json!("toggle")),
        ("/steps/0/args", json!([])),
    ] {
        let mut bad = timeline.clone();
        *bad.pointer_mut(pointer).unwrap() = value.clone();
        assert!(Program::from_json(&bad).is_err(), "{pointer} = {value}");
    }
    for extra in [
        json!({"gain": 0}),
        json!({"gain": 101}),
        json!({"maxBrightness": 101}),
        json!({"bogus": 1}),
        json!({"source": {"kind": "samples", "media": "audio"}}),
    ] {
        let mut bad = timeline.clone();
        bad.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(Program::from_json(&bad).is_err(), "{extra}");
    }
    let mut no_steps = timeline.clone();
    no_steps.as_object_mut().unwrap().remove("steps");
    assert_eq!(
        Program::from_json(&no_steps).unwrap_err().to_string(),
        "A timeline needs steps and no media source"
    );
    let mut empty = timeline;
    empty["steps"] = json!([]);
    assert!(Program::from_json(&empty).is_err());
    assert_eq!(
        Program::from_json(&json!({"kind": "audio", "targets": "all"}))
            .unwrap_err()
            .to_string(),
        "Media programs need a source and no timeline steps"
    );
    Program::from_json(
        &json!({"kind": "audio", "targets": "all", "source": {"kind": "microphone", "device": 0}}),
    )
    .unwrap();
    Program::from_json(&json!({"kind": "audio", "targets": "all", "source": {"kind": "samples", "media": "audio"}})).unwrap();
}

#[test]
fn programs_validate_actions_per_light() {
    let desk = light(LightModel::Amaran200xS, "200x desk");
    let back = light(LightModel::Amaran150c, "150c back");
    let picker = Program::from_json(&json!({"kind": "picker", "targets": "all", "source": {"kind": "samples", "media": "image"}})).unwrap();
    picker.validate_for_light(&back).unwrap();
    assert_eq!(
        picker.validate_for_light(&desk).unwrap_err().to_string(),
        "200x desk does not support HSI"
    );
    let timeline = Program::from_json(&json!({"kind": "timeline", "targets": "all", "duration": 1, "steps": [{"at": 0, "action": "cct", "args": {"kelvin": 7000}}]})).unwrap();
    timeline.validate_for_light(&back).unwrap();
    assert!(timeline.validate_for_light(&desk).is_err());
    let audio = Program::from_json(&json!({"kind": "audio", "targets": "all", "maxBrightness": 50, "source": {"kind": "samples", "media": "audio"}})).unwrap();
    audio.validate_for_light(&desk).unwrap();
}

#[test]
fn media_samples_are_strict() {
    assert_eq!(
        MediaSample::from_json(&json!({"rgb": [0, 255, 0]})).unwrap(),
        MediaSample::Image { rgb: [0, 255, 0] }
    );
    assert_eq!(
        MediaSample::from_json(&json!({"rms": 0.5})).unwrap(),
        MediaSample::Audio { rms: 0.5 }
    );
    for bad in [
        json!({"rgb": [0, 256, 0]}),
        json!({"rgb": [0, 1]}),
        json!({"rms": 1.5}),
        json!({"rms": -0.1}),
        json!({"rms": 0.5, "x": 1}),
        json!({}),
        json!(1),
    ] {
        assert!(MediaSample::from_json(&bad).is_err(), "{bad}");
    }
}

#[test]
fn media_command_arguments_match_typescript() {
    let camera = MediaSource::from_json(&json!({"kind": "camera", "device": 1, "region": {"x": 10, "y": 20, "width": 100, "height": 50}})).unwrap();
    let command = media_command(&camera, None, true).unwrap();
    assert_eq!(
        command.args.join(" "),
        "-hide_banner -loglevel error -nostdin -threads 1 -protocol_whitelist file,pipe -f avfoundation -pixel_format nv12 -framerate 30 -video_size 1280x720 -i 1:none -threads 1 -an -vf crop=100:50:10:20,fps=2,scale=32:32 -pix_fmt rgb24 -f rawvideo pipe:1"
    );
    assert_eq!((command.frame_bytes, command.audio), (3072, false));
    assert!(
        media_command(&camera, None, false)
            .unwrap_err()
            .to_string()
            .contains("requires macOS")
    );
    let outside = MediaSource::from_json(&json!({"kind": "camera", "device": 1, "region": {"x": 1200, "y": 0, "width": 100, "height": 50}})).unwrap();
    assert_eq!(
        media_command(&outside, None, true).unwrap_err().to_string(),
        "Camera crop is outside the 1280x720 capture"
    );
    let mic = MediaSource::from_json(&json!({"kind": "microphone", "device": 2})).unwrap();
    assert_eq!(
        media_command(&mic, None, true).unwrap().args.join(" "),
        "-hide_banner -loglevel error -nostdin -threads 1 -protocol_whitelist file,pipe -f avfoundation -i none:2 -threads 1 -vn -ac 1 -ar 16000 -f f32le pipe:1"
    );
    let image = MediaSource::from_json(&json!({"kind": "image-file", "file": "x.png"})).unwrap();
    let command = media_command(&image, Some(std::path::Path::new("/abs/x.png")), false).unwrap();
    assert_eq!(
        command.args.join(" "),
        "-hide_banner -loglevel error -nostdin -threads 1 -protocol_whitelist file,pipe -re -loop 1 -framerate 2 -i /abs/x.png -threads 1 -an -vf fps=2,scale=32:32 -pix_fmt rgb24 -f rawvideo pipe:1"
    );
    let samples = MediaSource::from_json(&json!({"kind": "samples", "media": "audio"})).unwrap();
    assert!(media_command(&samples, None, true).is_err());
}
