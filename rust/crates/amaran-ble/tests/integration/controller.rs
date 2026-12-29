//! Verified command execution (controller parts of `bleStack.test.ts`).

use crate::common;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use amaran_ble::availability::{ConnectionState, ConnectionStatus};
use amaran_ble::clock::{Signal, now_ms};
use amaran_ble::controller::{Args, Delivery, SkipReason, Strategy, VerifiedController};
use amaran_ble::library::{Collection, LocalLibrary};
use amaran_ble::link::MeshLink;
use amaran_ble::{BleError, shared_config};
use amaran_mesh::packets::packet_bits;
use amaran_mesh::{FanMode, FixtureState, Mode};
use common::*;
use serde_json::{Value, json};

fn args(value: Value) -> Args {
    match value {
        Value::Object(map) => map,
        _ => panic!("arguments must be an object"),
    }
}

fn controller(link: &Arc<FakeLink>, library: Option<Arc<LocalLibrary>>) -> VerifiedController {
    VerifiedController::new(
        shared_config(config()),
        link.clone() as Arc<dyn MeshLink>,
        library,
    )
}

fn keys(list: &[&str]) -> Vec<String> {
    list.iter().map(|key| (*key).to_owned()).collect()
}

fn awake(link: &FakeLink, address: u16) {
    let mut state = link.fixtures.state(address);
    state.sleep = false;
    link.fixtures.set_state(address, &state);
}

fn intensity_of(payload: &[u8]) -> u128 {
    (packet_bits(payload) >> 62) & 1023
}

#[track_caller]
fn fails<T: std::fmt::Debug>(result: amaran_ble::Result<T>, text: &str) -> BleError {
    let error = result.expect_err("expected an error");
    assert!(
        error.to_string().contains(text),
        "{error:?} does not contain {text:?}"
    );
    error
}

#[tokio::test(start_paused = true)]
async fn simulates_sub_minimum_cct_with_hsi_and_switches_off_white_only_fixtures() {
    let dir = temp_dir();
    let link = FakeLink::new(&config());
    awake(&link, 6);
    awake(&link, 10);
    let library = || Some(Arc::new(LocalLibrary::open(dir.path()).unwrap()));
    let control = controller(&link, library());
    let result = control
        .automatic_cct(
            "desk",
            args(json!({"kelvin": 9000, "brightness": 100})),
            None,
        )
        .await
        .unwrap();
    assert!(!result.skipped);
    assert_eq!(result.strategy, Some(Strategy::Cct));
    let state = result.state.unwrap();
    assert_eq!(
        (state.sleep, state.mode, state.cct, state.intensity),
        (false, Mode::Cct, Some(6500), 1000)
    );

    let result = control
        .automatic_cct("desk", args(json!({"kelvin": 2500, "brightness": 5})), None)
        .await
        .unwrap();
    assert_eq!(result.strategy, Some(Strategy::Off));
    let off_state = result.state.unwrap();
    assert_eq!(
        (
            off_state.sleep,
            off_state.mode,
            off_state.cct,
            off_state.intensity
        ),
        (true, Mode::Cct, Some(2700), 50)
    );
    let stored = link.fixtures.state(6);
    assert_eq!(
        (stored.sleep, stored.cct, stored.intensity),
        (true, Some(2700), 50)
    );

    // Even if an automatic-off fixture was asleep at another CCT with 0% brightness, it updates to cct_min.
    let mut sleeping = link.fixtures.state(6);
    sleeping.cct = Some(4200);
    sleeping.intensity = 0;
    link.fixtures.set_state(6, &sleeping);
    let result = control
        .automatic_cct("desk", args(json!({"kelvin": 1500, "brightness": 0})), None)
        .await
        .unwrap();
    assert_eq!(result.strategy, Some(Strategy::Off));
    let off_state = result.state.unwrap();
    assert_eq!(
        (
            off_state.sleep,
            off_state.mode,
            off_state.cct,
            off_state.intensity
        ),
        (true, Mode::Cct, Some(2700), 0)
    );

    let result = control
        .automatic_cct("back", args(json!({"kelvin": 2000, "brightness": 5})), None)
        .await
        .unwrap();
    assert_eq!(result.strategy, Some(Strategy::Hsi));
    let state = result.state.unwrap();
    assert_eq!(
        (state.mode, state.hue, state.sat, state.intensity),
        (Mode::Hsi, Some(31), Some(58), 50)
    );
    let result = control
        .automatic_cct("back", args(json!({"kelvin": 9000, "brightness": 5})), None)
        .await
        .unwrap();
    let state = result.state.unwrap();
    assert_eq!((state.hue, state.sat), (Some(210), Some(20)));

    // The automatic-off marker survives a restart, so the morning target wakes the light.
    let restarted = controller(&link, library());
    let result = restarted
        .automatic_cct("desk", args(json!({"kelvin": 3000, "brightness": 5})), None)
        .await
        .unwrap();
    assert_eq!(result.strategy, Some(Strategy::Cct));
    let state = result.state.unwrap();
    assert_eq!((state.sleep, state.cct), (false, Some(3000)));

    let manual_link = FakeLink::new(&config());
    awake(&manual_link, 10);
    let manual = controller(&manual_link, None);
    let state = manual
        .execute(
            "back",
            "simulated-cct",
            args(json!({"kelvin": 1500, "brightness": 4})),
            None,
        )
        .await
        .unwrap()
        .state;
    assert_eq!(
        (state.mode, state.hue, state.sat, state.intensity),
        (Mode::Hsi, Some(30), Some(72), 40)
    );
    let state = manual
        .execute(
            "back",
            "simulated-cct",
            args(json!({"kelvin": 20000, "brightness": 4})),
            None,
        )
        .await
        .unwrap()
        .state;
    assert_eq!((state.hue, state.sat), (Some(220), Some(24)));
    assert!(manual.override_status(&keys(&["back"])).unwrap()["back"] > 0);
    fails(
        manual
            .execute("desk", "simulated-cct", args(json!({"kelvin": 2000})), None)
            .await,
        "does not support simulated CCT",
    );
}

#[tokio::test(start_paused = true)]
async fn persists_manual_overrides_and_checks_them_atomically_before_automatic_cct() {
    let dir = temp_dir();
    let link = FakeLink::new(&config());
    let control = controller(
        &link,
        Some(Arc::new(LocalLibrary::open(dir.path()).unwrap())),
    );
    let (manual, automatic) = tokio::join!(
        control.execute(
            "back",
            "hsi",
            args(json!({"hue": 120, "saturation": 100, "brightness": 1})),
            None
        ),
        control.automatic_cct("back", args(json!({"kelvin": 5600, "brightness": 5})), None),
    );
    manual.unwrap();
    let automatic = automatic.unwrap();
    assert!(automatic.skipped);
    assert_eq!(automatic.reason, Some(SkipReason::ManualOverride));
    assert_eq!(link.fixtures.state(10).mode, Mode::Hsi);

    let restarted = controller(
        &link,
        Some(Arc::new(LocalLibrary::open(dir.path()).unwrap())),
    );
    assert!(
        restarted
            .automatic_cct("back", args(json!({"kelvin": 5600})), None)
            .await
            .unwrap()
            .skipped
    );
    restarted
        .override_hold(keys(&["back"]), Some(0.0), None)
        .await
        .unwrap();
    awake(&link, 10);
    let result = restarted
        .automatic_cct("back", args(json!({"kelvin": 5600})), None)
        .await
        .unwrap();
    assert!(!result.skipped);
    assert_eq!(result.state.unwrap().cct, Some(5600));
    assert_eq!(
        restarted.override_status(&keys(&["back"])).unwrap()["back"],
        0
    );
    restarted
        .override_hold(keys(&["back"]), Some(1.0), None)
        .await
        .unwrap();
    assert!(restarted.override_status(&keys(&["back"])).unwrap()["back"] > 0);
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(
        restarted.override_status(&keys(&["back"])).unwrap()["back"],
        0
    );

    // Indefinite (no-expiry) override survives long time advances and daemon restarts.
    restarted.set_manual_override_minutes(None).unwrap();
    restarted
        .execute("back", "brightness", args(json!({"value": 20})), None)
        .await
        .unwrap();
    assert_eq!(
        restarted.override_status(&keys(&["back"])).unwrap()["back"],
        amaran_ble::controller::NO_EXPIRY
    );
    tokio::time::advance(Duration::from_secs(86_400 * 30)).await;
    assert_eq!(
        restarted.override_status(&keys(&["back"])).unwrap()["back"],
        amaran_ble::controller::NO_EXPIRY
    );
    let reloaded = controller(
        &link,
        Some(Arc::new(LocalLibrary::open(dir.path()).unwrap())),
    );
    assert_eq!(
        reloaded.override_status(&keys(&["back"])).unwrap()["back"],
        amaran_ble::controller::NO_EXPIRY
    );
    reloaded
        .override_hold(keys(&["back"]), Some(0.0), None)
        .await
        .unwrap();
    assert_eq!(
        reloaded.override_status(&keys(&["back"])).unwrap()["back"],
        0
    );
}

#[tokio::test(start_paused = true)]
async fn skips_automatic_changes_for_sleeping_stopped_cooling_and_thermally_protected_fixtures() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let skip = |result: amaran_ble::controller::AutomaticResult| result.reason;
    let target = || args(json!({"kelvin": 3200}));
    assert_eq!(
        skip(control.automatic_cct("desk", target(), None).await.unwrap()),
        Some(SkipReason::LightOff)
    );
    awake(&link, 6);
    link.fixtures.update_fan(6, |fan| fan.mode = 3);
    assert_eq!(
        skip(control.automatic_cct("desk", target(), None).await.unwrap()),
        Some(SkipReason::StoppedCooling)
    );
    link.fixtures
        .update_fan(6, |fan| fan.high_temperature = true);
    assert_eq!(
        skip(control.automatic_cct("desk", target(), None).await.unwrap()),
        Some(SkipReason::ThermalProtection)
    );
    assert!(link.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn captures_fan_profiles_and_restores_sleeping_scenes_without_flashing() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let snapshot = control.snapshot(None, true, None).await.unwrap();
    let fan = snapshot["back"].fan.clone().unwrap();
    assert_eq!((fan.mode, fan.rpm), (FanMode::Smart, None));
    assert_eq!(
        serde_json::to_value(&fan).unwrap(),
        json!({"mode": "smart"})
    );
    control
        .fan("back", Some(json!("medium")), None, None)
        .await
        .unwrap();
    link.clear_sends();
    control.restore(snapshot, None).await.unwrap();
    assert_eq!(link.fixtures.fan(10).mode, 1);
    for (_, payload) in link
        .sends
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, p)| p[9] == 0x82)
    {
        assert_eq!(
            intensity_of(payload),
            0,
            "sleeping scenes never flash their brightness"
        );
    }
    let desk = link.fixtures.state(6);
    assert_eq!((desk.sleep, desk.intensity), (true, 10));
}

#[tokio::test(start_paused = true)]
async fn stops_effects_for_a_group_preserving_each_previous_mode_and_power() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    control
        .execute(
            "back",
            "hsi",
            args(json!({"hue": 120, "saturation": 100, "brightness": 1})),
            None,
        )
        .await
        .unwrap();
    control
        .execute(
            "desk",
            "effect",
            args(json!({"name": "pulsing", "brightness": 0})),
            None,
        )
        .await
        .unwrap();
    control
        .execute(
            "back",
            "effect",
            args(json!({"name": "pulsing", "brightness": 0})),
            None,
        )
        .await
        .unwrap();
    let restored = control
        .batch(
            keys(&["desk", "back"]),
            "effect-stop",
            Args::new(),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    let desk = &restored.states["desk"];
    assert_eq!(
        (desk.mode, desk.sleep, desk.intensity),
        (Mode::Cct, true, 10)
    );
    let back = &restored.states["back"];
    assert_eq!(
        (back.mode, back.sleep, back.hue),
        (Mode::Hsi, false, Some(120))
    );
}

#[tokio::test(start_paused = true)]
async fn transitions_steady_settings_and_rejects_unsupported_targets_before_writes() {
    let link = FakeLink::new(&config());
    awake(&link, 6);
    let control = controller(&link, None);
    fails(
        control
            .transition(
                keys(&["desk", "back"]),
                "hsi",
                args(json!({"hue": 120, "saturation": 100})),
                1.0,
                None,
            )
            .await,
        "does not support",
    );
    assert!(link.sends.lock().unwrap().is_empty());
    let result = control
        .transition(
            keys(&["desk"]),
            "cct",
            args(json!({"kelvin": 4500, "brightness": 2})),
            1.0,
            None,
        )
        .await
        .unwrap();
    let desk = &result.states["desk"];
    assert_eq!(
        (desk.cct, desk.intensity, desk.sleep),
        (Some(4500), 20, false)
    );
    let result = control
        .transition(
            keys(&["back"]),
            "hsi",
            args(json!({"hue": 120, "saturation": 100})),
            1.0,
            None,
        )
        .await
        .unwrap();
    let back = &result.states["back"];
    assert_eq!(
        (back.mode, back.hue, back.sleep),
        (Mode::Hsi, Some(120), true)
    );
}

#[tokio::test(start_paused = true)]
async fn cancels_a_transition_without_restoring_its_target_or_sending_later_frames() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let signal = Signal::new();
    let cancel = signal.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.abort();
    });
    fails(
        control
            .transition(
                keys(&["desk"]),
                "cct",
                args(json!({"kelvin": 5600})),
                1.0,
                Some(signal),
            )
            .await,
        "intermediate settings",
    );
    assert!(link.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn sends_trigger_requests_once_and_distinguishes_settings_verification_from_events() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    control
        .execute(
            "desk",
            "effect",
            args(json!({"name": "lightning", "brightness": 0})),
            None,
        )
        .await
        .unwrap();
    link.clear_sends();
    let result = control
        .execute("desk", "effect-trigger", Args::new(), None)
        .await
        .unwrap();
    assert_eq!(result.state.effect.map(|e| e.name()), Some("lightning"));
    assert_eq!(result.state.intensity, 0);
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(
        value["triggerRequest"],
        json!({"sent": true, "eventConfirmed": false})
    );
    let sends = link.sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 1);
    assert_eq!((packet_bits(&sends[0].1) >> 31) & 3, 1);
    link.clear_sends();
    link.fail_reads_after_send.store(true, Ordering::SeqCst);
    fails(
        control
            .execute("desk", "effect-trigger", Args::new(), None)
            .await,
        "not retried",
    );
    assert_eq!(link.sends.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn preserves_150c_tint_across_cct_changes_and_rejects_tint_on_200x_before_traffic() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let state = control
        .execute("back", "gm", args(json!({"value": 32})), None)
        .await
        .unwrap()
        .state;
    assert_eq!(
        (state.gm, state.cct, state.intensity),
        (Some(30), Some(3200), 10)
    );
    let state = control
        .execute("back", "cct", args(json!({"kelvin": 5600})), None)
        .await
        .unwrap()
        .state;
    assert_eq!((state.gm, state.cct), (Some(30), Some(5600)));
    let count = link.sends.lock().unwrap().len();
    fails(
        control
            .execute("desk", "gm", args(json!({"value": 0})), None)
            .await,
        "does not support G/M",
    );
    assert_eq!(link.sends.lock().unwrap().len(), count);
}

#[tokio::test(start_paused = true)]
async fn clamps_relative_controls_and_maps_named_colors_through_hsi() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let state = control
        .execute(
            "desk",
            "increment-brightness",
            args(json!({"delta": -10})),
            None,
        )
        .await
        .unwrap();
    assert_eq!(state.state.intensity, 0);
    let state = control
        .execute("desk", "increment-cct", args(json!({"delta": 5000})), None)
        .await
        .unwrap();
    assert_eq!(state.state.cct, Some(6500));
    let state = control
        .execute(
            "back",
            "color",
            args(json!({"color": "#0f0", "brightness": 1})),
            None,
        )
        .await
        .unwrap()
        .state;
    assert_eq!(
        (state.mode, state.hue, state.sat),
        (Mode::Hsi, Some(120), Some(100))
    );
    fails(
        control
            .execute("back", "gm", args(json!({"value": 0})), None)
            .await,
        "CCT mode",
    );
}

#[tokio::test(start_paused = true)]
async fn prevalidates_the_whole_batch_broadcasts_once_and_reports_actual_states() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    fails(
        control
            .batch(
                keys(&["back", "desk"]),
                "hsi",
                args(json!({"hue": 120, "saturation": 100})),
                false,
                None,
                None,
            )
            .await,
        "does not support",
    );
    assert!(link.sends.lock().unwrap().is_empty());
    fails(
        control
            .batch(
                keys(&["back"]),
                "brightness",
                args(json!({"value": 2})),
                true,
                None,
                None,
            )
            .await,
        "whole mesh",
    );
    let result = control
        .batch(
            keys(&["desk", "back"]),
            "brightness",
            args(json!({"value": 2})),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result.delivery, Delivery::MeshBroadcast);
    let sends = link.sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0, 0xffff);
    assert_eq!(
        result
            .states
            .values()
            .map(|s| s.intensity)
            .collect::<Vec<_>>(),
        [20, 20]
    );
}

#[tokio::test(start_paused = true)]
async fn rejects_unequal_broadcast_settings_and_repairs_missing_batch_delivery() {
    let link = FakeLink::new(&config());
    let mut desk = link.fixtures.state(6);
    desk.intensity = 30;
    link.fixtures.set_state(6, &desk);
    let control = controller(&link, None);
    fails(
        control
            .batch(
                keys(&["desk", "back"]),
                "cct",
                args(json!({"kelvin": 3200})),
                true,
                None,
                None,
            )
            .await,
        "identical",
    );
    assert!(link.sends.lock().unwrap().is_empty());
    link.drop_sends.store(1, Ordering::SeqCst);
    let result = control
        .batch(
            keys(&["desk", "back"]),
            "brightness",
            args(json!({"value": 2})),
            true,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(result.states["desk"].intensity, 20);
    assert_eq!(result.states["back"].intensity, 20);
    let addresses: Vec<u16> = link.sends.lock().unwrap().iter().map(|(a, _)| *a).collect();
    assert_eq!(addresses, [0xffff, 6, 10]);
}

#[tokio::test(start_paused = true)]
async fn native_group_batches_use_the_group_address_for_identical_payloads() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let result = control
        .batch(
            keys(&["desk", "back"]),
            "on",
            Args::new(),
            false,
            None,
            Some(0xc100),
        )
        .await
        .unwrap();
    assert_eq!(result.delivery, Delivery::NativeGroup);
    let addresses: Vec<u16> = link.sends.lock().unwrap().iter().map(|(a, _)| *a).collect();
    // The fake fixtures ignore the group address, so each is repaired by unicast.
    assert_eq!(addresses[0], 0xc100);
}

#[tokio::test(start_paused = true)]
async fn enables_advertised_fan_profiles_and_refuses_unsupported_or_thermally_locked_changes() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    fails(
        control.fan("back", Some(json!("off")), None, None).await,
        "does not advertise",
    );
    fails(
        control.fan("desk", Some(json!("max")), None, None).await,
        "does not advertise",
    );
    assert!(link.sends.lock().unwrap().is_empty());
    let fan = control
        .fan("back", Some(json!(" Medium ")), None, None)
        .await
        .unwrap();
    let value = serde_json::to_value(&fan).unwrap();
    assert_eq!(value["mode"], 5);
    assert_eq!(value["modeName"], "medium");
    assert_eq!(value["allowedModes"], json!(["smart", "medium"]));
    let fan = control
        .fan("desk", Some(json!("medium")), None, None)
        .await
        .unwrap();
    assert_eq!((fan.mode, fan.speed), (5, 1500));
    link.fixtures
        .update_fan(6, |fan| fan.high_temperature = true);
    fails(
        control.fan("desk", Some(json!("medium")), None, None).await,
        "Thermal protection",
    );
    fails(
        control.fan("desk", Some(json!("smart")), None, None).await,
        "Thermal protection",
    );
    let fan = serde_json::to_value(control.fan("desk", None, None, None).await.unwrap()).unwrap();
    assert_eq!(fan["highTemperature"], true);
    assert_eq!(fan["allowedModes"], json!([]));
}

#[tokio::test(start_paused = true)]
async fn preserves_native_effect_parameters_and_restores_saved_steady_state_after_restart() {
    let dir = temp_dir();
    let link = FakeLink::new(&config());
    let open = || Some(Arc::new(LocalLibrary::open(dir.path()).unwrap()));
    let control = controller(&link, open());
    let state = control
        .execute(
            "back",
            "effect",
            args(json!({"name": "pulsing", "hue": 120, "saturation": 90, "frequency": 1, "speed": 4, "brightness": 2})),
            None,
        )
        .await
        .unwrap()
        .state;
    assert_eq!(
        (state.mode, state.hue, state.sat, state.speed),
        (Mode::Effect, Some(120), Some(90), Some(4))
    );
    let state = control
        .execute("back", "effect-intensity", args(json!({"value": 3})), None)
        .await
        .unwrap()
        .state;
    assert_eq!(
        (state.hue, state.sat, state.speed, state.intensity),
        (Some(120), Some(90), Some(4), 30)
    );
    let state = control
        .execute("back", "effect-speed", args(json!({"value": 7})), None)
        .await
        .unwrap()
        .state;
    assert_eq!((state.frequency, state.speed), (Some(7), Some(4)));
    let state = control
        .execute(
            "back",
            "effect-animation-speed",
            args(json!({"value": 2})),
            None,
        )
        .await
        .unwrap()
        .state;
    assert_eq!((state.frequency, state.speed), (Some(7), Some(2)));
    control
        .execute(
            "back",
            "effect",
            args(json!({"name": "fire", "brightness": 2, "frequency": 1})),
            None,
        )
        .await
        .unwrap();
    let writes = link.sends.lock().unwrap().len();
    fails(
        control
            .execute(
                "back",
                "effect-animation-speed",
                args(json!({"value": 2})),
                None,
            )
            .await,
        "no animation speed",
    );
    assert_eq!(link.sends.lock().unwrap().len(), writes);
    let restarted = controller(&link, open());
    let state = restarted
        .execute("back", "effect-stop", Args::new(), None)
        .await
        .unwrap()
        .state;
    assert_eq!(
        (
            state.mode,
            state.cct,
            state.gm,
            state.intensity,
            state.sleep
        ),
        (Mode::Cct, Some(3200), Some(0), 10, true)
    );
    let count = link.sends.lock().unwrap().len();
    restarted
        .execute("back", "effect-stop", Args::new(), None)
        .await
        .unwrap();
    assert_eq!(link.sends.lock().unwrap().len(), count);
}

#[tokio::test(start_paused = true)]
async fn accepts_zero_rpm_as_telemetry() {
    let link = FakeLink::new(&config());
    *link.fixtures.fan_hook.lock().unwrap() = Some(Box::new(|_, fan| {
        if fan.mode == 5 {
            fan.speed = 0;
        }
    }));
    let control = controller(&link, None);
    for key in ["desk", "back"] {
        let fan = serde_json::to_value(
            control
                .fan(key, Some(json!("medium")), None, None)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (fan["mode"].clone(), fan["speed"].clone()),
            (json!(5), json!(0))
        );
        assert_eq!(fan["rpmStatus"], "zero-reported");
        let fan = control
            .fan(key, Some(json!("5")), None, None)
            .await
            .unwrap();
        assert_eq!((fan.mode, fan.speed), (5, 0));
    }
    let modes: Vec<u8> = link
        .sends
        .lock()
        .unwrap()
        .iter()
        .map(|(_, p)| p[8])
        .collect();
    assert_eq!(modes, [5, 5]);
    assert_eq!(link.state_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn supports_all_eight_native_fan_modes_when_advertised() {
    let link = FakeLink::new(&config());
    link.fixtures.update_fan(10, |fan| {
        let s = &mut fan.supported;
        (
            s.manual, s.smart, s.max, s.off, s.high, s.medium, s.low, s.silent,
        ) = (true, true, true, true, true, true, true, true);
    });
    let control = controller(&link, None);
    let fan = serde_json::to_value(control.fan("back", None, None, None).await.unwrap()).unwrap();
    assert_eq!(
        fan["allowedModes"],
        json!([
            "manual", "smart", "max", "off", "high", "medium", "low", "silent"
        ])
    );
    for mode in FanMode::ALL {
        let rpm = (mode == FanMode::Manual).then_some(2200.0);
        let fan = control
            .fan("back", Some(json!(mode.code())), None, rpm)
            .await
            .unwrap();
        assert_eq!(fan.mode, mode.code());
        assert_eq!(fan.mode_name.as_deref(), Some(mode.name()));
    }
    assert!(link.sends.lock().unwrap().iter().all(|(_, p)| p[9] == 0x89));
    let state = link.fixtures.state(10);
    assert_eq!(
        (state.sleep, state.intensity, state.cct),
        (true, 10, Some(3200))
    );
}

#[tokio::test(start_paused = true)]
async fn requires_explicit_manual_rpm_and_refuses_stopped_cooling_while_emitting() {
    let link = FakeLink::new(&config());
    link.fixtures.update_fan(6, |fan| {
        fan.supported.manual = true;
        fan.supported.off = true;
    });
    awake(&link, 6);
    let control = controller(&link, None);
    fails(
        control.fan("desk", Some(json!("manual")), None, None).await,
        "explicit RPM",
    );
    fails(
        control
            .fan("desk", Some(json!("smart")), None, Some(2200.0))
            .await,
        "only valid",
    );
    fails(
        control.fan("desk", None, None, Some(2200.0)).await,
        "requires manual",
    );
    fails(
        control.fan("desk", Some(json!("off")), None, None).await,
        "stopped cooling",
    );
    fails(
        control
            .fan("desk", Some(json!("manual")), None, Some(0.0))
            .await,
        "stopped cooling",
    );
    assert!(link.sends.lock().unwrap().is_empty());
    let mut state = link.fixtures.state(6);
    state.intensity = 0;
    link.fixtures.set_state(6, &state);
    let fan = control
        .fan("desk", Some(json!("manual")), None, Some(0.0))
        .await
        .unwrap();
    assert_eq!((fan.mode, fan.speed), (0, 0));
    let fan = control
        .fan("desk", Some(json!("off")), None, None)
        .await
        .unwrap();
    assert_eq!((fan.mode, fan.speed), (3, 0));
}

#[tokio::test(start_paused = true)]
async fn checks_manual_rpm_and_restores_smart_after_a_mismatched_speed() {
    let link = FakeLink::new(&config());
    link.fixtures
        .update_fan(10, |fan| fan.supported.manual = true);
    *link.fixtures.fan_hook.lock().unwrap() = Some(Box::new(|_, fan| {
        if fan.mode == 0 {
            fan.speed = 1200;
        }
    }));
    let control = controller(&link, None);
    fails(
        control
            .fan("back", Some(json!("manual")), None, Some(2200.0))
            .await,
        "mode/RPM did not verify",
    );
    assert_eq!(link.fixtures.fan(10).mode, 1);
    let modes: Vec<u8> = link
        .sends
        .lock()
        .unwrap()
        .iter()
        .map(|(_, p)| p[8])
        .collect();
    assert_eq!(modes, [0, 1]);
}

#[tokio::test(start_paused = true)]
async fn prevalidates_every_fan_target_before_writes() {
    let link = FakeLink::new(&config());
    link.fixtures.update_fan(6, |fan| fan.supported.off = true);
    link.fixtures.update_fan(10, |fan| fan.supported.off = true);
    awake(&link, 10);
    let control = controller(&link, None);
    fails(
        control
            .fans(keys(&["desk", "back"]), Some(json!("off")), None, None)
            .await,
        "stopped cooling",
    );
    link.fixtures
        .update_fan(10, |fan| fan.supported.medium = false);
    fails(
        control
            .fans(keys(&["desk", "back"]), Some(json!("medium")), None, None)
            .await,
        "does not advertise",
    );
    link.fixtures.update_fan(10, |fan| {
        fan.supported.medium = true;
        fan.high_temperature = true;
    });
    fails(
        control
            .fans(keys(&["desk", "back"]), Some(json!("medium")), None, None)
            .await,
        "Thermal protection",
    );
    assert!(link.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stops_on_a_thermal_trip_without_restarting_the_fan_or_lamp() {
    let link = FakeLink::new(&config());
    *link.fixtures.fan_hook.lock().unwrap() = Some(Box::new(|_, fan| fan.high_temperature = true));
    let control = controller(&link, None);
    let error = fails(
        control.fan("desk", Some(json!("medium")), None, None).await,
        "Thermal protection",
    );
    assert!(matches!(error, BleError::Thermal(_)));
    assert_eq!(link.sent_kinds(), [0x89]);
}

#[tokio::test(start_paused = true)]
async fn reports_failed_cooling_recovery_without_touching_power() {
    let link = FakeLink::new(&config());
    *link.fixtures.fan_hook.lock().unwrap() = Some(Box::new(|_, fan| fan.mode = 6));
    let control = controller(&link, None);
    fails(
        control.fan("desk", Some(json!("medium")), None, None).await,
        "fan change and recovery could not be verified",
    );
    assert!(link.sent_kinds().iter().all(|kind| *kind == 0x89));
}

#[tokio::test(start_paused = true)]
async fn validates_model_capabilities_before_sending_anything() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    fails(
        control
            .execute(
                "desk",
                "hsi",
                args(json!({"hue": 1, "saturation": 1})),
                None,
            )
            .await,
        "does not support",
    );
    fails(
        control
            .execute("desk", "cct", args(json!({"kelvin": 9000})), None)
            .await,
        "CCT",
    );
    fails(
        control.execute("desk", "bogus", Args::new(), None).await,
        "",
    );
    fails(
        control.execute("nope", "on", Args::new(), None).await,
        "Unknown fixture",
    );
    assert!(link.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn preserves_actual_brightness_when_cct_omits_it_and_quantizes_fractions() {
    let link = FakeLink::new(&config());
    let mut desk = link.fixtures.state(6);
    desk.intensity = 370;
    link.fixtures.set_state(6, &desk);
    let control = controller(&link, None);
    let state = control
        .execute("desk", "cct", args(json!({"kelvin": 4400})), None)
        .await
        .unwrap()
        .state;
    assert_eq!(
        (state.intensity, state.cct, state.sleep),
        (370, Some(4400), false)
    );
    let state = control
        .execute("desk", "brightness", args(json!({"value": 42.6})), None)
        .await
        .unwrap()
        .state;
    assert_eq!(state.intensity, 430);
    let state = control
        .execute("desk", "cct", args(json!({"kelvin": 4449})), None)
        .await
        .unwrap()
        .state;
    assert_eq!(state.cct, Some(4400));
}

#[tokio::test(start_paused = true)]
async fn serializes_concurrent_commands_and_toggles_against_fresh_state() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let (a, b, c) = tokio::join!(
        control.execute("desk", "toggle", Args::new(), None),
        control.execute("desk", "toggle", Args::new(), None),
        control.execute("desk", "toggle", Args::new(), None),
    );
    assert_eq!(
        [
            a.unwrap().state.sleep,
            b.unwrap().state.sleep,
            c.unwrap().state.sleep
        ],
        [false, true, false]
    );
}

#[tokio::test(start_paused = true)]
async fn retries_the_current_proxy_before_reconnecting_after_failed_state_reads() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    link.fail_state_reads.store(1, Ordering::SeqCst);
    control
        .execute("desk", "state", Args::new(), None)
        .await
        .unwrap();
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 0);
    assert_eq!(link.connects.load(Ordering::SeqCst), 0);
    link.fail_state_reads.store(2, Ordering::SeqCst);
    control
        .execute("desk", "state", Args::new(), None)
        .await
        .unwrap();
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(link.connects.load(Ordering::SeqCst), 1);
    link.fail_state_reads.store(3, Ordering::SeqCst);
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "timed out",
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_fixture_does_not_tear_down_a_proxy_that_relays_for_others() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    // The back light answers through the current proxy.
    control
        .execute("back", "state", Args::new(), None)
        .await
        .unwrap();
    // A command whose readback stops answering after the send gives up after
    // two attempts on the same proxy instead of reconnecting.
    link.fail_reads_after_send.store(true, Ordering::SeqCst);
    fails(
        control.execute("desk", "on", Args::new(), None).await,
        "Unable to verify 200x desk",
    );
    assert_eq!(link.sent_kinds().len(), 2);
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 0);
    link.fail_reads_after_send.store(false, Ordering::SeqCst);
    link.fail_state_reads.store(0, Ordering::SeqCst);
    // The desk is switched off at the wall: reads fail without reconnecting.
    link.silent.lock().unwrap().insert(6);
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "timed out",
    );
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 0);
    assert_eq!(link.connects.load(Ordering::SeqCst), 0);
    // The back light is still controllable through the same connection.
    control
        .execute("back", "on", Args::new(), None)
        .await
        .unwrap();
    // Once the desk has power again it answers and is no longer treated as silent.
    link.silent.lock().unwrap().clear();
    control
        .execute("desk", "state", Args::new(), None)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn proxy_write_timeouts_reconnect_even_after_another_fixture_answered() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    // The back light proves the current proxy connection.
    control
        .execute("back", "state", Args::new(), None)
        .await
        .unwrap();
    // Two consecutive GATT write timeouts on telemetry mean the proxy link
    // itself is wedged, so the controller reconnects instead of blaming desk.
    link.read_write_timeouts.store(2, Ordering::SeqCst);
    control
        .execute("desk", "state", Args::new(), None)
        .await
        .unwrap();
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(link.connects.load(Ordering::SeqCst), 1);

    // Same for apply(): let the pre-command state read succeed, then fail the
    // actual command send twice with BLE write timeouts.
    control
        .execute("back", "state", Args::new(), None)
        .await
        .unwrap();
    link.send_write_timeouts.store(2, Ordering::SeqCst);
    control
        .execute("desk", "on", Args::new(), None)
        .await
        .unwrap();
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 2);
    assert_eq!(link.connects.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn snapshots_read_fixtures_that_answered_first_and_keep_the_requested_order() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    control
        .execute("back", "state", Args::new(), None)
        .await
        .unwrap();
    link.read_order.lock().unwrap().clear();
    let keys = vec!["desk".to_string(), "back".to_string()];
    let states = control
        .snapshot(Some(keys.clone()), false, None)
        .await
        .unwrap();
    assert_eq!(*link.read_order.lock().unwrap(), [10, 6]);
    assert_eq!(states.keys().cloned().collect::<Vec<_>>(), keys);
    // A silent desk is read last, after the back light proves the proxy, and
    // its failure does not replace the connection.
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    control
        .execute("back", "state", Args::new(), None)
        .await
        .unwrap();
    link.silent.lock().unwrap().insert(6);
    link.read_order.lock().unwrap().clear();
    fails(control.snapshot(Some(keys), false, None).await, "timed out");
    assert_eq!(link.read_order.lock().unwrap().first(), Some(&10));
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_cooling_fixture_gets_a_single_read_attempt() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    control
        .execute("back", "state", Args::new(), None)
        .await
        .unwrap();
    link.silent.lock().unwrap().insert(6);
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "timed out",
    );
    let reads = link.state_reads.load(Ordering::SeqCst);
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "timed out",
    );
    assert_eq!(link.state_reads.load(Ordering::SeqCst), reads + 1);
    // Once it answers again it is read normally.
    link.silent.lock().unwrap().clear();
    control
        .execute("desk", "state", Args::new(), None)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn replies_through_an_earlier_connection_do_not_vouch_for_a_new_one() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    control
        .execute("back", "state", Args::new(), None)
        .await
        .unwrap();
    // The proxy drops; the controller connects a new one, through which the desk is silent.
    link.ready.store(false, Ordering::SeqCst);
    link.silent.lock().unwrap().insert(6);
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "timed out",
    );
    assert_eq!(link.connects.load(Ordering::SeqCst), 2);
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_silent_fixture_forces_at_most_one_reconnect_per_cooldown() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    // Nothing has answered yet, so the first failure may be the proxy: reconnect once.
    link.silent.lock().unwrap().insert(6);
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "timed out",
    );
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 1);
    // Within the cooldown the desk is read on the current proxy only.
    for _ in 0..3 {
        fails(
            control.execute("desk", "state", Args::new(), None).await,
            "timed out",
        );
    }
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 1);
    // After the cooldown, with no other fixture heard, a reconnect is allowed again.
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "timed out",
    );
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn silent_fixtures_force_at_most_one_reconnect_a_minute_between_them() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    // Both fixtures are silent and nothing has answered yet.
    link.silent.lock().unwrap().extend([6, 10]);
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "timed out",
    );
    fails(
        control.execute("back", "state", Args::new(), None).await,
        "timed out",
    );
    assert_eq!(link.disconnects.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn never_reports_success_when_writes_do_not_change_the_fixture() {
    let link = FakeLink::new(&config());
    link.fixtures.frozen.store(true, Ordering::SeqCst);
    let control = controller(&link, None);
    fails(
        control.execute("desk", "on", Args::new(), None).await,
        "Unable to verify 200x desk",
    );
    assert_eq!(link.sent_kinds(), [0x8c, 0x8c, 0x8c]);
}

#[tokio::test(start_paused = true)]
async fn does_not_apply_requests_cancelled_before_execution() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let signal = Signal::new();
    signal.abort();
    fails(
        control
            .execute("desk", "on", Args::new(), Some(signal))
            .await,
        "aborted",
    );
    assert!(link.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn does_not_replay_queued_commands_after_a_failed_connection() {
    let link = FakeLink::new(&config());
    link.ready.store(false, Ordering::SeqCst);
    link.connect_errors
        .lock()
        .unwrap()
        .push_back(BleError::unavailable("No powered mesh proxy found", 5000));
    let control = controller(&link, None);
    let (first, queued) = tokio::join!(
        control.execute("desk", "on", Args::new(), None),
        control.execute("desk", "off", Args::new(), None),
    );
    fails(first, "No powered mesh proxy");
    let queued = fails(queued, "BLE connection changed");
    assert!(queued.is_unavailable());
    assert!(link.sends.lock().unwrap().is_empty());
    let state = control
        .execute("desk", "on", Args::new(), None)
        .await
        .unwrap()
        .state;
    assert!(!state.sleep);
}

#[tokio::test(start_paused = true)]
async fn rejects_requests_promptly_during_offline_backoff() {
    let link = FakeLink::new(&config());
    *link.status.lock().unwrap() = Some(ConnectionStatus {
        state: ConnectionState::Offline,
        next_retry_at: now_ms() + 20_000,
        last_error: Some("No powered mesh proxy found".into()),
        reset_required: false,
    });
    let control = controller(&link, None);
    let error = fails(
        control.execute("desk", "on", Args::new(), None).await,
        "No powered mesh proxy",
    );
    assert_eq!(error.retry_after_seconds(), Some(20));
    assert_eq!(link.state_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn rejects_a_full_queue_and_stops_accepting_work_while_stopping() {
    let link = FakeLink::new(&config());
    let (open, gate) = tokio::sync::watch::channel(false);
    *link.read_gate.lock().unwrap() = Some(gate);
    let control = controller(&link, None);
    let mut pending = Vec::new();
    for _ in 0..16 {
        let control = control.clone();
        pending.push(tokio::spawn(async move {
            control.execute("desk", "state", Args::new(), None).await
        }));
    }
    tokio::task::yield_now().await;
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "queue is full",
    );
    open.send_replace(true);
    for task in pending {
        task.await.unwrap().unwrap();
    }
    control.stop().await;
    fails(
        control.execute("desk", "state", Args::new(), None).await,
        "stopping",
    );
}

#[tokio::test(start_paused = true)]
async fn queued_commands_expire_after_45_seconds() {
    let link = FakeLink::new(&config());
    let (open, gate) = tokio::sync::watch::channel(false);
    *link.read_gate.lock().unwrap() = Some(gate);
    let control = controller(&link, None);
    let blocked = {
        let control = control.clone();
        tokio::spawn(async move { control.execute("desk", "state", Args::new(), None).await })
    };
    tokio::task::yield_now().await;
    let queued = {
        let control = control.clone();
        tokio::spawn(async move { control.execute("desk", "on", Args::new(), None).await })
    };
    tokio::time::sleep(Duration::from_secs(46)).await;
    open.send_replace(true);
    blocked.await.unwrap().unwrap();
    fails(queued.await.unwrap(), "expired before execution");
}

#[tokio::test(start_paused = true)]
async fn fades_at_bounded_cadence_preserving_power_and_cancels_before_more_writes() {
    let link = FakeLink::new(&config());
    awake(&link, 10);
    let control = controller(&link, None);
    let result = control
        .fade(keys(&["desk", "back"]), 50.0, 2.0, None)
        .await
        .unwrap();
    assert_eq!(result.states["desk"].intensity, 500);
    assert!(result.states["desk"].sleep, "fades preserve power");
    assert!(!result.states["back"].sleep);
    let brightness = link
        .sent_kinds()
        .iter()
        .filter(|kind| **kind == 0x8f)
        .count();
    assert_eq!(brightness, 8, "four 500 ms steps for two fixtures");
    link.clear_sends();
    let signal = Signal::new();
    let cancel = signal.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        cancel.abort();
    });
    fails(
        control.fade(keys(&["desk"]), 0.0, 4.0, Some(signal)).await,
        "intermediate brightness",
    );
    assert_eq!(link.sends.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn persists_libraries_and_rejects_incompatible_preset_recalls_before_changes() {
    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let link = FakeLink::new(&config());
    let control = controller(&link, Some(library.clone()));
    control
        .execute("back", "gm", args(json!({"value": 40})), None)
        .await
        .unwrap();
    let states = control
        .snapshot(Some(keys(&["back"])), true, None)
        .await
        .unwrap();
    let saved = library
        .save(Collection::Presets, Some("Tinted"), states, None)
        .unwrap();
    let reopened = LocalLibrary::open(dir.path()).unwrap();
    let entry = reopened.find(Collection::Presets, &saved.id).unwrap();
    assert_eq!(entry.states["back"].gm, Some(40));
    let mut retargeted = indexmap::IndexMap::new();
    retargeted.insert("desk".to_owned(), entry.states["back"].clone());
    link.clear_sends();
    fails(control.restore(retargeted, None).await, "non-neutral G/M");
    assert!(link.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn reads_product_information_with_retries() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let info = control.product_info("desk").await.unwrap();
    assert_eq!(
        (
            info.driver_software,
            info.controller_software,
            info.protocol_version
        ),
        (3, 5, 4)
    );
}

#[tokio::test(start_paused = true)]
async fn snapshot_drops_gm_for_fixtures_without_tint_and_refuses_manual_fan_setpoints() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let snapshot: indexmap::IndexMap<String, FixtureState> =
        control.snapshot(None, false, None).await.unwrap();
    assert_eq!(snapshot["desk"].gm, None);
    assert_eq!(snapshot["back"].gm, Some(0));
    link.fixtures.update_fan(6, |fan| fan.mode = 0);
    fails(
        control.snapshot(None, true, None).await,
        "cannot infer a manual fan setpoint",
    );
}

#[tokio::test(start_paused = true)]
async fn disconnect_and_reconnect_persists_skips_ble_and_verifies_return() {
    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let link = FakeLink::new(&config());
    awake(&link, 6);
    awake(&link, 10);
    let control = controller(&link, Some(library.clone()));

    let disconnected = control.disconnect_light("desk").unwrap();
    assert!(disconnected.disconnected);
    assert!(control.is_disconnected("desk"));
    assert_eq!(control.connected_light_keys(), vec!["back"]);
    assert_eq!(control.disconnected_light_keys(), vec!["desk"]);

    // Persists across restart.
    let restarted = controller(
        &link,
        Some(Arc::new(LocalLibrary::open(dir.path()).unwrap())),
    );
    assert!(restarted.is_disconnected("desk"));

    // Automatic CCT skips disconnected fixture with zero BLE reads/sends.
    let reads_before = link.state_reads.load(Ordering::SeqCst);
    let auto = restarted
        .automatic_cct("desk", args(json!({"kelvin": 4500})), None)
        .await
        .unwrap();
    assert!(auto.skipped);
    assert_eq!(auto.reason, Some(SkipReason::Disconnected));
    assert_eq!(link.state_reads.load(Ordering::SeqCst), reads_before);
    assert!(link.sends.lock().unwrap().is_empty());

    // Explicit single-fixture commands fail fast with reconnect guidance.
    fails(
        restarted.execute("desk", "on", Args::new(), None).await,
        "marked disconnected (away)",
    );
    fails(
        restarted.fan("desk", None, None, None).await,
        "marked disconnected (away)",
    );
    assert_eq!(link.state_reads.load(Ordering::SeqCst), reads_before);

    // Default snapshot only reads connected fixtures.
    let snap = restarted.snapshot(None, false, None).await.unwrap();
    assert!(snap.contains_key("back"));
    assert!(!snap.contains_key("desk"));

    // Live reconnect fails when fixture does not answer and keeps it disconnected.
    link.fail_state_reads.store(3, Ordering::SeqCst);
    fails(
        restarted.reconnect_light("desk", false, None).await,
        "Could not reach 200x desk (desk) over BLE",
    );
    assert!(restarted.is_disconnected("desk"));

    // Live reconnect succeeds once the fixture answers over BLE.
    link.fail_state_reads.store(0, Ordering::SeqCst);
    let reconnected = restarted
        .reconnect_light("desk", false, None)
        .await
        .unwrap();
    assert!(!reconnected.disconnected);
    assert!(reconnected.verified);
    assert!(reconnected.state.is_some());
    assert!(!restarted.is_disconnected("desk"));

    // Force reconnect clears disconnected state without touching BLE.
    restarted.disconnect_light("desk").unwrap();
    let reads_before_force = link.state_reads.load(Ordering::SeqCst);
    let forced = restarted.reconnect_light("desk", true, None).await.unwrap();
    assert!(!forced.disconnected);
    assert!(!forced.verified);
    assert!(forced.state.is_none());
    assert_eq!(link.state_reads.load(Ordering::SeqCst), reads_before_force);
}

#[tokio::test(start_paused = true)]
async fn batched_hold_batch_transition_and_abort_persist_accurately() {
    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let link = FakeLink::new(&config());
    awake(&link, 6);
    awake(&link, 10);
    let control = controller(&link, Some(library.clone()));

    control
        .override_hold(keys(&["desk", "back"]), Some(30.0), None)
        .await
        .unwrap();
    control
        .batch(
            keys(&["desk", "back"]),
            "cct",
            args(json!({"kelvin": 4200, "brightness": 50})),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    control
        .transition(
            keys(&["desk", "back"]),
            "cct",
            args(json!({"kelvin": 5000, "brightness": 60})),
            5.0,
            None,
        )
        .await
        .unwrap();

    let reopened = LocalLibrary::open(dir.path()).unwrap();
    assert!(reopened.get_override("desk").unwrap_or(0) > 0);
    assert!(reopened.get_override("back").unwrap_or(0) > 0);
    assert!(reopened.get_steady("desk").is_some());
    assert!(reopened.get_steady("back").is_some());

    // Heterogenous restore_overrides persists all keys in one operation.
    let mut restored = indexmap::IndexMap::new();
    restored.insert("desk".into(), Some(15.0));
    restored.insert("back".into(), Some(0.0));
    let status = control.restore_overrides(restored, None).await.unwrap();
    assert!(status["desk"] > 0);
    assert_eq!(status["back"], 0);
    let reopened = LocalLibrary::open(dir.path()).unwrap();
    assert!(reopened.get_override("desk").unwrap_or(0) > 0);
    assert_eq!(reopened.get_override("back"), Some(0));

    // Mid-transition abort still leaves pre-transition steady state saved on disk.
    let abort_dir = temp_dir();
    let abort_lib = Arc::new(LocalLibrary::open(abort_dir.path()).unwrap());
    let abort_link = FakeLink::new(&config());
    awake(&abort_link, 6);
    awake(&abort_link, 10);
    let abort_ctrl = controller(&abort_link, Some(abort_lib));
    let signal = Signal::new();
    let cancel = signal.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        cancel.abort_with(BleError::msg("mid-transition drop"));
    });
    fails(
        abort_ctrl
            .transition(
                keys(&["desk", "back"]),
                "cct",
                args(json!({"kelvin": 5600, "brightness": 80})),
                5.0,
                Some(signal),
            )
            .await,
        "Transition interrupted",
    );
    let reopened_abort = LocalLibrary::open(abort_dir.path()).unwrap();
    assert_eq!(reopened_abort.get_steady("desk").unwrap().cct, Some(3200));
    assert_eq!(reopened_abort.get_steady("back").unwrap().cct, Some(3200));
}

#[tokio::test(start_paused = true)]
async fn short_circuits_steady_state_automatic_cct_while_preserving_fan_safety() {
    let link = FakeLink::new(&config());
    let mut desk = link.fixtures.state(6);
    desk.sleep = false;
    desk.mode = Mode::Cct;
    desk.cct = Some(5600);
    desk.intensity = 500;
    link.fixtures.set_state(6, &desk);

    let mut back = link.fixtures.state(10);
    back.sleep = false;
    back.mode = Mode::Hsi;
    back.hue = Some(31);
    back.sat = Some(58);
    back.intensity = 50;
    link.fixtures.set_state(10, &back);

    let control = controller(&link, None);
    let reads_before = link.state_reads.load(Ordering::SeqCst);
    let start = tokio::time::Instant::now();
    let cct = control
        .automatic_cct(
            "desk",
            args(json!({"kelvin": 5600, "brightness": 50})),
            None,
        )
        .await
        .unwrap();
    assert!(!cct.skipped);
    assert_eq!(cct.strategy, Some(Strategy::Cct));
    assert!(link.sends.lock().unwrap().is_empty());
    assert_eq!(link.state_reads.load(Ordering::SeqCst) - reads_before, 1);
    assert!(
        start.elapsed() < Duration::from_millis(50),
        "steady-state automatic_cct must skip the 200ms settle sleep"
    );

    let reads_before_hsi = link.state_reads.load(Ordering::SeqCst);
    let start_hsi = tokio::time::Instant::now();
    let hsi = control
        .automatic_cct("back", args(json!({"kelvin": 2000, "brightness": 5})), None)
        .await
        .unwrap();
    assert!(!hsi.skipped);
    assert_eq!(hsi.strategy, Some(Strategy::Hsi));
    assert!(link.sends.lock().unwrap().is_empty());
    assert_eq!(
        link.state_reads.load(Ordering::SeqCst) - reads_before_hsi,
        1
    );
    assert!(start_hsi.elapsed() < Duration::from_millis(50));

    // Thermal protection and stopped cooling are still enforced on steady-state matches.
    link.fixtures
        .update_fan(6, |fan| fan.high_temperature = true);
    assert_eq!(
        control
            .automatic_cct(
                "desk",
                args(json!({"kelvin": 5600, "brightness": 50})),
                None
            )
            .await
            .unwrap()
            .reason,
        Some(SkipReason::ThermalProtection)
    );
    link.fixtures.update_fan(6, |fan| {
        fan.high_temperature = false;
        fan.mode = 3;
    });
    assert_eq!(
        control
            .automatic_cct(
                "desk",
                args(json!({"kelvin": 5600, "brightness": 50})),
                None
            )
            .await
            .unwrap()
            .reason,
        Some(SkipReason::StoppedCooling)
    );
    assert!(link.sends.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn batches_restore_now_across_multiple_lights_with_single_sleep_per_phase() {
    let mut cfg = config();
    cfg.lights = (0..4)
        .map(|i| amaran_mesh::MeshLight {
            key: format!("l{}", i + 1),
            name: format!("Light {}", i + 1),
            mac: String::new(),
            address: 6 + (i as u16) * 4,
            model: if i % 2 == 0 {
                amaran_mesh::LightModel::Amaran200xS
            } else {
                amaran_mesh::LightModel::Amaran150c
            },
            device_key: None,
        })
        .collect();
    let link = FakeLink::new(&cfg);
    for light in &cfg.lights {
        awake(&link, light.address);
        link.fixtures.update_fan(light.address, |fan| {
            fan.supported.silent = true;
        });
    }
    let control = VerifiedController::new(
        shared_config(cfg.clone()),
        link.clone() as Arc<dyn MeshLink>,
        None,
    );

    let mut awake_scene = indexmap::IndexMap::new();
    for light in &cfg.lights {
        let mut s = link.fixtures.state(light.address);
        s.sleep = false;
        s.mode = Mode::Cct;
        s.cct = Some(4500);
        s.intensity = 600;
        awake_scene.insert(light.key.clone(), s);
    }
    let start_awake = tokio::time::Instant::now();
    let restored = control.restore(awake_scene, None).await.unwrap();
    let awake_elapsed = start_awake.elapsed();
    assert!(
        awake_elapsed < Duration::from_millis(350),
        "4-light awake restore should take ~200ms (1 phase), took {awake_elapsed:?}"
    );
    for light in &cfg.lights {
        assert_eq!(restored[&light.key].cct, Some(4500));
        assert_eq!(restored[&light.key].intensity, 600);
    }

    // Sleeping scene with non-zero intensity: 3 batched phases (~600ms, not 4*600=2400ms) and zero bright flashes.
    link.clear_sends();
    let mut sleep_scene = indexmap::IndexMap::new();
    for light in &cfg.lights {
        let mut s = link.fixtures.state(light.address);
        s.sleep = true;
        s.mode = Mode::Cct;
        s.cct = Some(3200);
        s.intensity = 250;
        sleep_scene.insert(light.key.clone(), s);
    }
    let start_sleep = tokio::time::Instant::now();
    let restored_sleep = control.restore(sleep_scene, None).await.unwrap();
    let sleep_elapsed = start_sleep.elapsed();
    assert!(
        sleep_elapsed < Duration::from_millis(800),
        "4-light sleeping restore should take ~600ms (3 phases), took {sleep_elapsed:?}"
    );
    for (_, payload) in link
        .sends
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, p)| p[9] == 0x82)
    {
        assert_eq!(intensity_of(payload), 0);
    }
    for light in &cfg.lights {
        assert!(restored_sleep[&light.key].sleep);
        assert_eq!(restored_sleep[&light.key].intensity, 250);
    }
}

#[tokio::test(start_paused = true)]
async fn exposes_reachability_order_cooldown_and_recovers_silent_lights() {
    let link = FakeLink::new(&config());
    link.silent.lock().unwrap().insert(6);
    let control = controller(&link, None);

    let (lighting, _fans) = control.dashboard_snapshot(None, None).await.unwrap();
    assert!(!lighting.contains_key("desk"));
    assert!(lighting.contains_key("back"));
    assert!(control.is_cooling("desk"));
    assert!(control.was_silent_key("desk"));
    assert_eq!(
        control.order_keys(&keys(&["desk", "back"])),
        vec!["back".to_string(), "desk".to_string()]
    );

    // After cooldown expires and desk comes back online, dashboard_snapshot recovers it.
    link.silent.lock().unwrap().remove(&6);
    tokio::time::advance(Duration::from_secs(65)).await;
    assert!(!control.is_cooling("desk"));
    assert!(control.was_silent_key("desk"));
    let (recovered, _) = control.dashboard_snapshot(None, None).await.unwrap();
    assert!(recovered.contains_key("desk"));
    assert!(!control.was_silent_key("desk"));
}

#[tokio::test(start_paused = true)]
async fn skips_prereads_on_self_contained_batch_and_batches_fans_transition_and_automatic_cct() {
    let mut cfg = amaran_mesh::MeshConfig {
        net_key: NET_KEY.into(),
        app_key: APP_KEY.into(),
        source: 32766,
        lights: Vec::new(),
    };
    for i in 0..8 {
        cfg.lights.push(light(
            &format!("light-{i}"),
            &format!("Light {i}"),
            10 + i as u16,
            amaran_mesh::LightModel::Amaran150c,
        ));
    }
    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let link = FakeLink::new(&cfg);
    for l in &cfg.lights {
        awake(&link, l.address);
        link.fixtures.update_fan(l.address, |fan| {
            fan.supported.silent = true;
            fan.supported.off = true;
        });
    }
    let control = VerifiedController::new(
        shared_config(cfg.clone()),
        link.clone() as Arc<dyn MeshLink>,
        Some(library.clone()),
    );
    let all_keys: Vec<String> = cfg.lights.iter().map(|l| l.key.clone()).collect();

    // 1. Self-contained batch CCT with explicit brightness + gm: 0 pre-reads (only 8 verify reads)!
    link.state_reads.store(0, Ordering::SeqCst);
    control
        .batch(
            all_keys.clone(),
            "cct",
            args(json!({"kelvin": 5000, "brightness": 70, "gm": 0})),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(link.state_reads.load(Ordering::SeqCst), 8);
    assert_eq!(library.get_steady("light-0").unwrap().cct, Some(5000));

    // Relative toggle MUST still pre-read (8 pre-reads + 8 verify reads = 16).
    link.state_reads.store(0, Ordering::SeqCst);
    control
        .batch(all_keys.clone(), "toggle", Args::new(), false, None, None)
        .await
        .unwrap();
    assert_eq!(link.state_reads.load(Ordering::SeqCst), 16);
    // Turn back on
    control
        .batch(all_keys.clone(), "on", Args::new(), false, None, None)
        .await
        .unwrap();

    // 2. Batched fans() shares ONE 300ms settle sleep across all 8 lights (not 8 * 300ms = 2400ms)!
    let start_fans = tokio::time::Instant::now();
    let fan_states = control
        .fans(all_keys.clone(), Some(json!("silent")), None, None)
        .await
        .unwrap();
    assert_eq!(fan_states.len(), 8);
    assert!(
        start_fans.elapsed() < Duration::from_millis(500),
        "8-light batched fans should share one 300ms settle sleep, took {:?}",
        start_fans.elapsed()
    );

    // 3. transition_now() direct verify tail avoids redundant restore_now resend!
    link.sends.lock().unwrap().clear();
    let start_trans = tokio::time::Instant::now();
    let trans = control
        .transition(
            all_keys.clone(),
            "cct",
            args(json!({"kelvin": 4200, "brightness": 60})),
            0.5,
            None,
        )
        .await
        .unwrap();
    assert_eq!(trans.states.len(), 8);
    assert_eq!(link.sends.lock().unwrap().len(), 8);
    assert!(
        start_trans.elapsed() < Duration::from_millis(900),
        "0.5s transition should take ~700ms (500ms step + 200ms verify), took {:?}",
        start_trans.elapsed()
    );

    // 4. automatic_cct_batch shares ONE 200ms settle sleep across all 8 lights!
    control
        .override_hold(all_keys.clone(), Some(0.0), None)
        .await
        .unwrap();
    let batch_targets: Vec<(String, Args)> = all_keys
        .iter()
        .map(|k| (k.clone(), args(json!({"kelvin": 4800, "brightness": 55}))))
        .collect();
    let start_circ = tokio::time::Instant::now();
    let outcomes = control
        .automatic_cct_scheduled_batch(batch_targets, None)
        .await
        .unwrap();
    assert_eq!(outcomes.len(), 8);
    for key in &all_keys {
        let res = outcomes[key].as_ref().unwrap();
        assert!(!res.skipped);
        assert_eq!(res.strategy, Some(Strategy::Cct));
    }
    assert!(
        start_circ.elapsed() < Duration::from_millis(400),
        "8-light automatic_cct_batch should share one 200ms settle sleep, took {:?}",
        start_circ.elapsed()
    );
}

#[tokio::test(start_paused = true)]
async fn simulated_cct_batch_prereads_when_brightness_or_native_gm_omitted() {
    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let link = FakeLink::new(&config());
    let mut back = link.fixtures.state(10);
    back.sleep = false;
    back.mode = Mode::Cct;
    back.cct = Some(4000);
    back.gm = Some(30);
    back.intensity = 700;
    link.fixtures.set_state(10, &back);
    let control = controller(&link, Some(library));

    // Below native CCT range with brightness omitted -> MUST pre-read and preserve 70% (700), NOT 0%!
    link.state_reads.store(0, Ordering::SeqCst);
    let res = control
        .batch(
            keys(&["back"]),
            "simulated-cct",
            args(json!({"kelvin": 2200})),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(res.states["back"].mode, Mode::Hsi);
    assert_eq!(res.states["back"].intensity, 700);
    assert_eq!(link.state_reads.load(Ordering::SeqCst), 2);

    // Restore CCT mode with gm=30 and verify native-range simulated-cct with omitted gm preserves gm=30.
    link.fixtures.set_state(10, &back);
    link.state_reads.store(0, Ordering::SeqCst);
    let native_res = control
        .batch(
            keys(&["back"]),
            "simulated-cct",
            args(json!({"kelvin": 4500, "brightness": 80})),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(native_res.states["back"].mode, Mode::Cct);
    assert_eq!(native_res.states["back"].intensity, 800);
    assert_eq!(native_res.states["back"].gm, Some(30));
    assert_eq!(link.state_reads.load(Ordering::SeqCst), 2);

    // Below native CCT range with explicit brightness skips pre-read (HSI does not use gm -> 1 verify read only).
    link.state_reads.store(0, Ordering::SeqCst);
    let explicit_res = control
        .batch(
            keys(&["back"]),
            "simulated-cct",
            args(json!({"kelvin": 2200, "brightness": 60})),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(explicit_res.states["back"].mode, Mode::Hsi);
    assert_eq!(explicit_res.states["back"].intensity, 600);
    assert_eq!(link.state_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn batch_on_when_ble_disconnected_does_not_persist_manual_override_hold() {
    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let link = FakeLink::new(&config());
    link.set_ready(false);
    link.connect_errors
        .lock()
        .unwrap()
        .push_back(BleError::unavailable("Bluetooth adapter is offline", 5_000));
    let control = controller(&link, Some(library.clone()));

    fails(
        control
            .batch(
                keys(&["desk", "back"]),
                "on",
                Args::new(),
                false,
                None,
                None,
            )
            .await,
        "Bluetooth adapter is offline",
    );
    let status = control.override_status(&keys(&["desk", "back"])).unwrap();
    assert_eq!(status["desk"], 0);
    assert_eq!(status["back"], 0);
    assert_eq!(library.get_override("desk"), None);
    assert_eq!(library.get_override("back"), None);
    assert!(link.sends.lock().unwrap().is_empty());
}

type SendHook = Box<dyn Fn(u16, &[u8], &FakeLink) -> amaran_ble::Result<()> + Send + Sync>;
type ReadFanHook =
    Box<dyn Fn(u16, &FakeLink) -> amaran_ble::Result<amaran_mesh::FanState> + Send + Sync>;

struct FanScriptLink {
    inner: Arc<FakeLink>,
    on_send: SendHook,
    on_read_fan: ReadFanHook,
}

#[async_trait::async_trait]
impl MeshLink for FanScriptLink {
    fn ready(&self) -> bool {
        self.inner.ready()
    }
    async fn connect(&self) -> amaran_ble::Result<()> {
        self.inner.connect().await
    }
    async fn disconnect(&self) {
        self.inner.disconnect().await
    }
    async fn send(&self, address: u16, payload: &[u8]) -> amaran_ble::Result<()> {
        (self.on_send)(address, payload, &self.inner)
    }
    async fn read_state(&self, address: u16) -> amaran_ble::Result<FixtureState> {
        self.inner.read_state(address).await
    }
    async fn read_fan(&self, address: u16) -> amaran_ble::Result<amaran_mesh::FanState> {
        (self.on_read_fan)(address, &self.inner)
    }
    async fn read_product_info(
        &self,
        address: u16,
    ) -> amaran_ble::Result<amaran_mesh::product::ProductInfo> {
        self.inner.read_product_info(address).await
    }
}

#[tokio::test(start_paused = true)]
async fn fans_propagates_non_target_thermal_and_recovery_errors_and_rejects_unsent_targets() {
    use std::sync::atomic::AtomicUsize;

    // (1a) L1 recovers while non-target L2 hits Thermal protection during pending recovery -> MUST Err!
    let mut cfg2 = config();
    cfg2.lights = vec![
        light("l1", "Light 1", 10, amaran_mesh::LightModel::Amaran150c),
        light("l2", "Light 2", 11, amaran_mesh::LightModel::Amaran150c),
    ];
    let inner_thermal = FakeLink::new(&cfg2);
    for l in &cfg2.lights {
        inner_thermal
            .fixtures
            .update_fan(l.address, |f| f.supported.silent = true);
    }
    let l1_reads = Arc::new(AtomicUsize::new(0));
    let l2_reads = Arc::new(AtomicUsize::new(0));
    let l1_r = l1_reads.clone();
    let l2_r = l2_reads.clone();
    let thermal_link = Arc::new(FanScriptLink {
        inner: inner_thermal,
        on_send: Box::new(|_, _, _| Ok(())),
        on_read_fan: Box::new(move |addr, inner| {
            let mut fan = inner.fixtures.fan(addr);
            if addr == 10 {
                let n = l1_r.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Ok(fan);
                }
                if n <= 3 {
                    return Err(BleError::msg("transient L1 fan read error"));
                }
                fan.mode = FanMode::Silent.code();
                return Ok(fan);
            }
            let n = l2_r.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                return Ok(fan);
            }
            if n == 2 {
                return Ok(fan);
            }
            fan.high_temperature = true;
            Ok(fan)
        }),
    });
    let ctrl_thermal = VerifiedController::new(
        shared_config(cfg2.clone()),
        thermal_link as Arc<dyn MeshLink>,
        None,
    );
    let thermal_err = fails(
        ctrl_thermal
            .fans(keys(&["l1", "l2"]), Some(json!("silent")), None, None)
            .await,
        "Thermal protection",
    );
    assert!(
        thermal_err
            .to_string()
            .contains("Fan batch stopped at l2; verified targets: l1."),
        "unexpected error: {thermal_err}"
    );

    // (1b) L1 recovers while non-target L2 fails recovery (non-thermal) -> MUST Err!
    let inner_rec = FakeLink::new(&cfg2);
    for l in &cfg2.lights {
        inner_rec
            .fixtures
            .update_fan(l.address, |f| f.supported.silent = true);
    }
    let r1 = Arc::new(AtomicUsize::new(0));
    let r2 = Arc::new(AtomicUsize::new(0));
    let r1_c = r1.clone();
    let r2_c = r2.clone();
    let rec_link = Arc::new(FanScriptLink {
        inner: inner_rec,
        on_send: Box::new(|_, _, _| Ok(())),
        on_read_fan: Box::new(move |addr, inner| {
            let mut fan = inner.fixtures.fan(addr);
            if addr == 10 {
                let n = r1_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Ok(fan);
                }
                if n <= 3 {
                    return Err(BleError::msg("transient L1 fan read error"));
                }
                fan.mode = FanMode::Silent.code();
                return Ok(fan);
            }
            let n = r2_c.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                return Ok(fan);
            }
            fan.mode = FanMode::Medium.code();
            Ok(fan)
        }),
    });
    let ctrl_rec =
        VerifiedController::new(shared_config(cfg2), rec_link as Arc<dyn MeshLink>, None);
    fails(
        ctrl_rec
            .fans(keys(&["l1", "l2"]), Some(json!("silent")), None, None)
            .await,
        "Fan batch stopped at l2; verified targets: l1.",
    );

    // (2) sendFailure at L2 leaving L3 unsent while L2 recovers -> MUST Err instead of returning stale L3!
    let mut cfg3 = config();
    cfg3.lights = vec![
        light("l1", "Light 1", 10, amaran_mesh::LightModel::Amaran150c),
        light("l2", "Light 2", 11, amaran_mesh::LightModel::Amaran150c),
        light("l3", "Light 3", 12, amaran_mesh::LightModel::Amaran150c),
    ];
    let inner_unsent = FakeLink::new(&cfg3);
    for l in &cfg3.lights {
        inner_unsent
            .fixtures
            .update_fan(l.address, |f| f.supported.silent = true);
    }
    let sent_addrs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_addrs_c = sent_addrs.clone();
    let unsent_link = Arc::new(FanScriptLink {
        inner: inner_unsent.clone(),
        on_send: Box::new(move |addr, payload, inner| {
            sent_addrs_c.lock().unwrap().push(addr);
            inner.fixtures.handle(addr, payload)?;
            if addr == 11 {
                return Err(BleError::deadline("BLE write"));
            }
            Ok(())
        }),
        on_read_fan: Box::new(|addr, inner| Ok(inner.fixtures.fan(addr))),
    });
    let ctrl_unsent =
        VerifiedController::new(shared_config(cfg3), unsent_link as Arc<dyn MeshLink>, None);
    fails(
        ctrl_unsent
            .fans(keys(&["l1", "l2", "l3"]), Some(json!("silent")), None, None)
            .await,
        "remaining targets were not updated: l3",
    );
    assert_eq!(*sent_addrs.lock().unwrap(), vec![10, 11]);
    assert_eq!(inner_unsent.fixtures.fan(12).mode, FanMode::Smart.code());
}

struct HangingFanLink {
    inner: Arc<FakeLink>,
}

#[async_trait::async_trait]
impl MeshLink for HangingFanLink {
    fn ready(&self) -> bool {
        self.inner.ready()
    }
    async fn connect(&self) -> amaran_ble::Result<()> {
        self.inner.connect().await
    }
    async fn disconnect(&self) {
        self.inner.disconnect().await
    }
    async fn send(&self, address: u16, payload: &[u8]) -> amaran_ble::Result<()> {
        self.inner.send(address, payload).await
    }
    async fn read_state(&self, address: u16) -> amaran_ble::Result<FixtureState> {
        self.inner.read_state(address).await
    }
    async fn read_fan(&self, _address: u16) -> amaran_ble::Result<amaran_mesh::FanState> {
        tokio::time::sleep(Duration::from_secs(5)).await;
        Err(BleError::msg("5s transport timeout"))
    }
    async fn read_product_info(
        &self,
        address: u16,
    ) -> amaran_ble::Result<amaran_mesh::product::ProductInfo> {
        self.inner.read_product_info(address).await
    }
}

#[tokio::test]
async fn automatic_cct_batch_aborts_promptly_when_read_fan_hangs() {
    let inner = FakeLink::new(&config());
    awake(&inner, 6);
    awake(&inner, 10);
    let link = Arc::new(HangingFanLink { inner });
    let control = VerifiedController::new(shared_config(config()), link as Arc<dyn MeshLink>, None);
    let signal = Signal::new();
    let cancel = signal.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        cancel.abort_with(BleError::Aborted {
            message: "cancelled".into(),
        });
    });

    let start = std::time::Instant::now();
    let res = control
        .automatic_cct_scheduled_batch(
            vec![
                (
                    "desk".into(),
                    args(json!({"kelvin": 4500, "brightness": 50})),
                ),
                (
                    "back".into(),
                    args(json!({"kelvin": 4500, "brightness": 50})),
                ),
            ],
            Some(signal),
        )
        .await;
    let elapsed = start.elapsed();
    assert!(res.is_err(), "expected abort error, got {res:?}");
    assert!(
        elapsed < Duration::from_millis(100),
        "automatic_cct_batch hung on read_fan after abort: took {elapsed:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn quantizes_automatic_holds_preserves_explicit_precision_and_zero_fsync_media_frames() {
    use std::time::SystemTime;

    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let file = dir.path().join("library.json");
    let link = FakeLink::new(&config());
    awake(&link, 6);
    awake(&link, 10);
    let mut desk = link.fixtures.state(6);
    desk.intensity = 500;
    link.fixtures.set_state(6, &desk);
    let control = controller(&link, Some(library.clone()));

    let sentinel = SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800);
    let reset_mtime = || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(sentinel)
            .unwrap();
    };
    let mtime = || std::fs::metadata(&file).unwrap().modified().unwrap();

    // First manual command writes override + steady to library.json.
    control
        .execute("desk", "brightness", args(json!({"value": 50})), None)
        .await
        .unwrap();
    let first_expiry = library.get_override("desk").unwrap();
    assert!(first_expiry > 0);
    reset_mtime();

    // Rapid repeated commands within 60s window must NOT rewrite library.json.
    for _ in 0..10 {
        tokio::time::advance(Duration::from_millis(500)).await;
        control
            .execute("desk", "brightness", args(json!({"value": 50})), None)
            .await
            .unwrap();
    }
    assert_eq!(mtime(), sentinel);
    assert_eq!(library.get_override("desk"), Some(first_expiry));

    // After >= 60s, automatic hold advances and persists.
    tokio::time::advance(Duration::from_secs(60)).await;
    control
        .execute("desk", "brightness", args(json!({"value": 50})), None)
        .await
        .unwrap();
    assert!(mtime() > sentinel);
    assert!(library.get_override("desk").unwrap() >= first_expiry + 60_000);

    // Longer explicit override is never shortened by automatic hold.
    control
        .override_hold(keys(&["desk"]), Some(120.0), None)
        .await
        .unwrap();
    let long_expiry = library.get_override("desk").unwrap();
    reset_mtime();
    tokio::time::advance(Duration::from_secs(120)).await;
    control
        .execute("desk", "brightness", args(json!({"value": 50})), None)
        .await
        .unwrap();
    assert_eq!(library.get_override("desk"), Some(long_expiry));
    assert_eq!(mtime(), sentinel);

    // Explicit override_hold(replace=true) always persists exact ms immediately.
    tokio::time::advance(Duration::from_millis(500)).await;
    control
        .override_hold(keys(&["desk"]), Some(10.0), None)
        .await
        .unwrap();
    assert!(mtime() > sentinel);
    let exact_expiry = library.get_override("desk").unwrap();
    assert!(exact_expiry < long_expiry);

    // 2Hz audio program frames produce zero library.json writes and restore snapshot on stop.
    control
        .batch(
            keys(&["desk", "back"]),
            "cct",
            args(json!({"kelvin": 4300, "brightness": 40})),
            false,
            None,
            None,
        )
        .await
        .unwrap();
    let steady_before = library.get_steady("desk").unwrap();

    let programs = amaran_ble::programs::Programs::new(
        control.clone(),
        Arc::new(|_| Ok(keys(&["desk", "back"]))),
    );
    let job = programs
        .start(&json!({
            "kind": "audio",
            "targets": "all",
            "duration": 600,
            "source": { "kind": "samples", "media": "audio" }
        }))
        .await
        .unwrap();
    while programs.get(&job.id).unwrap().state == amaran_ble::programs::ProgramState::Preparing {
        tokio::time::advance(Duration::from_millis(5)).await;
        tokio::task::yield_now().await;
    }
    reset_mtime();

    for i in 0..8u64 {
        programs
            .sample(&job.id, &json!({ "rms": ((i % 5) + 1) as f64 / 5.0 }))
            .unwrap();
        while programs.get(&job.id).unwrap().frames <= i {
            tokio::time::advance(Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(
        mtime(),
        sentinel,
        "media frames must not fsync library.json"
    );
    assert_eq!(
        library.get_steady("desk").unwrap().intensity,
        steady_before.intensity
    );

    // Mid-run stop restores pre-program snapshot cleanly.
    let stopped = programs.stop(&job.id).await.unwrap();
    assert_eq!(stopped.state, amaran_ble::programs::ProgramState::Cancelled);
    assert_eq!(link.fixtures.state(6).cct, Some(4300));
    assert_eq!(link.fixtures.state(6).intensity, 400);
    assert_eq!(link.fixtures.state(10).cct, Some(4300));
    assert_eq!(link.fixtures.state(10).intensity, 400);
    programs.close().await;
}

#[tokio::test(start_paused = true)]
async fn automatic_cct_batch_preserves_safety_and_isolates_offline_lights() {
    use amaran_ble::controller::{AutomaticBatchItem, AutomaticTarget};

    let mut cfg = config();
    cfg.lights = (0..5)
        .map(|i| amaran_mesh::MeshLight {
            key: format!("l{}", i + 1),
            name: format!("Light {}", i + 1),
            mac: String::new(),
            address: 6 + (i as u16) * 4,
            model: if i % 2 == 0 {
                amaran_mesh::LightModel::Amaran200xS
            } else {
                amaran_mesh::LightModel::Amaran150c
            },
            device_key: None,
        })
        .collect();
    let link = FakeLink::new(&cfg);
    for light in &cfg.lights {
        awake(&link, light.address);
        link.fixtures.update_fan(light.address, |fan| {
            fan.supported.silent = true;
        });
    }
    // l3: stopped cooling; l4: thermal protection; l5: offline (silent)
    link.fixtures.update_fan(14, |fan| {
        fan.mode = FanMode::Off.code();
        fan.speed = 0;
    });
    link.fixtures.update_fan(18, |fan| {
        fan.high_temperature = true;
    });
    link.silent.lock().unwrap().insert(22);

    let dir = temp_dir();
    let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
    let control = VerifiedController::new(
        shared_config(cfg),
        link.clone() as Arc<dyn MeshLink>,
        Some(library),
    );
    let targets = vec![
        AutomaticTarget {
            key: "l1".into(),
            kelvin: 5000.0,
            brightness: Some(60.0),
            gm: None,
        },
        AutomaticTarget {
            key: "l2".into(),
            kelvin: 2000.0,
            brightness: Some(20.0),
            gm: None,
        },
        AutomaticTarget {
            key: "l3".into(),
            kelvin: 5000.0,
            brightness: Some(60.0),
            gm: None,
        },
        AutomaticTarget {
            key: "l4".into(),
            kelvin: 5000.0,
            brightness: Some(60.0),
            gm: None,
        },
        AutomaticTarget {
            key: "l5".into(),
            kelvin: 5000.0,
            brightness: Some(60.0),
            gm: None,
        },
    ];
    let results = control.automatic_cct_batch(targets, None).await.unwrap();
    let order: Vec<&str> = results.keys().map(String::as_str).collect();
    assert_eq!(order, vec!["l1", "l2", "l3", "l4", "l5"]);
    match &results["l1"] {
        AutomaticBatchItem::Outcome(r) => {
            assert!(!r.skipped);
            assert_eq!(r.strategy, Some(Strategy::Cct));
            assert_eq!(r.state.as_ref().unwrap().cct, Some(5000));
        }
        other => panic!("unexpected l1: {other:?}"),
    }
    match &results["l2"] {
        AutomaticBatchItem::Outcome(r) => {
            assert!(!r.skipped);
            assert_eq!(r.strategy, Some(Strategy::Hsi));
        }
        other => panic!("unexpected l2: {other:?}"),
    }
    match &results["l3"] {
        AutomaticBatchItem::Outcome(r) => {
            assert!(r.skipped);
            assert_eq!(r.reason, Some(SkipReason::StoppedCooling));
        }
        other => panic!("unexpected l3: {other:?}"),
    }
    match &results["l4"] {
        AutomaticBatchItem::Outcome(r) => {
            assert!(r.skipped);
            assert_eq!(r.reason, Some(SkipReason::ThermalProtection));
        }
        other => panic!("unexpected l4: {other:?}"),
    }
    assert!(matches!(results["l5"], AutomaticBatchItem::Error { .. }));
}

#[tokio::test(start_paused = true)]
async fn batches_scene_fans_skips_non_effect_prereads_and_enforces_thermal_protection() {
    let mut cfg = config();
    cfg.lights = (0..4)
        .map(|i| amaran_mesh::MeshLight {
            key: format!("l{}", i + 1),
            name: format!("Light {}", i + 1),
            mac: String::new(),
            address: 6 + (i as u16) * 4,
            model: if i % 2 == 0 {
                amaran_mesh::LightModel::Amaran200xS
            } else {
                amaran_mesh::LightModel::Amaran150c
            },
            device_key: None,
        })
        .collect();
    let link = FakeLink::new(&cfg);
    for light in &cfg.lights {
        awake(&link, light.address);
        link.fixtures.update_fan(light.address, |fan| {
            fan.supported.silent = true;
        });
    }
    let library = Arc::new(LocalLibrary::in_memory());
    let control = VerifiedController::new(
        shared_config(cfg.clone()),
        link.clone() as Arc<dyn MeshLink>,
        Some(library.clone()),
    );
    let mut scene = indexmap::IndexMap::new();
    for light in &cfg.lights {
        let mut s = link.fixtures.state(light.address);
        s.sleep = false;
        s.mode = Mode::Cct;
        s.cct = Some(4500);
        s.intensity = 600;
        s.fan = Some(amaran_mesh::telink::FixtureFan {
            mode: FanMode::Silent,
            rpm: None,
        });
        scene.insert(light.key.clone(), s);
    }
    // 4 lights smart -> silent: 1 shared 300ms fan settle + 1 shared 200ms light settle (~500ms, not 1400ms+).
    let t0 = tokio::time::Instant::now();
    let restored = control.restore(scene.clone(), None).await.unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(700),
        "batched fan restore should share one 300ms settle (took {elapsed:?})"
    );
    assert_eq!(restored["l1"].cct, Some(4500));
    assert_eq!(library.get_steady("l1").unwrap().cct, Some(4500));

    // silent -> silent: skips all fan writes and 300ms fan settle (~200ms only).
    link.clear_sends();
    let t1 = tokio::time::Instant::now();
    control.restore(scene.clone(), None).await.unwrap();
    let noop_elapsed = t1.elapsed();
    assert!(
        noop_elapsed < Duration::from_millis(350),
        "unchanged fan restore should skip 300ms fan settle (took {noop_elapsed:?})"
    );
    assert!(
        link.sends
            .lock()
            .unwrap()
            .iter()
            .all(|(_, payload)| payload[9] != 0x89),
        "unchanged non-manual fan should emit zero fan packets"
    );

    // Thermal protection refuses batched fan restore.
    link.fixtures.update_fan(10, |fan| {
        fan.high_temperature = true;
    });
    let err = fails(control.restore(scene, None).await, "Thermal protection");
    assert!(matches!(err, BleError::Thermal(_)));
}

#[tokio::test(start_paused = true)]
async fn product_info_batch_reads_connected_fixtures_in_order() {
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let result = control
        .product_info_batch(keys(&["back", "desk"]), None)
        .await
        .unwrap();
    let order: Vec<&str> = result.keys().map(String::as_str).collect();
    assert_eq!(order, vec!["back", "desk"]);
}

#[tokio::test(start_paused = true)]
async fn restore_rejects_stopped_cooling_with_emitting_leds_without_sending_fan_packets() {
    let link = FakeLink::new(&config());
    for addr in [6u16, 10u16] {
        awake(&link, addr);
        let mut s = link.fixtures.state(addr);
        s.intensity = 800;
        link.fixtures.set_state(addr, &s);
        link.fixtures.update_fan(addr, |fan| {
            fan.supported.off = true;
            fan.supported.manual = true;
        });
    }
    let control = controller(&link, None);

    let mut off_scene = indexmap::IndexMap::new();
    let mut off_state = link.fixtures.state(6);
    off_state.sleep = false;
    off_state.intensity = 800;
    off_state.fan = Some(amaran_mesh::telink::FixtureFan {
        mode: FanMode::Off,
        rpm: None,
    });
    off_scene.insert("desk".to_string(), off_state);
    fails(control.restore(off_scene, None).await, "stopped cooling");
    assert!(
        link.sends
            .lock()
            .unwrap()
            .iter()
            .all(|(_, payload)| payload[9] != 0x89),
        "must not send stopped-fan packet when LEDs are emitting"
    );

    let mut manual_zero_scene = indexmap::IndexMap::new();
    let mut manual_zero_state = link.fixtures.state(6);
    manual_zero_state.sleep = false;
    manual_zero_state.intensity = 800;
    manual_zero_state.fan = Some(amaran_mesh::telink::FixtureFan {
        mode: FanMode::Manual,
        rpm: Some(0),
    });
    manual_zero_scene.insert("desk".to_string(), manual_zero_state);
    fails(
        control.restore(manual_zero_scene, None).await,
        "stopped cooling",
    );
    assert!(
        link.sends
            .lock()
            .unwrap()
            .iter()
            .all(|(_, payload)| payload[9] != 0x89),
        "must not send manual 0 RPM fan packet when LEDs are emitting"
    );

    // Sleeping scene with stopped cooling succeeds with zero extra state reads beyond lighting verification.
    link.state_reads.store(0, Ordering::SeqCst);
    link.clear_sends();
    let mut sleep_scene = indexmap::IndexMap::new();
    let mut sleep_state = link.fixtures.state(6);
    sleep_state.sleep = true;
    sleep_state.intensity = 800;
    sleep_state.cct = Some(4500);
    sleep_state.fan = Some(amaran_mesh::telink::FixtureFan {
        mode: FanMode::Off,
        rpm: None,
    });
    sleep_scene.insert("desk".to_string(), sleep_state);
    control.restore(sleep_scene, None).await.unwrap();
    assert_eq!(link.fixtures.fan(6).mode, FanMode::Off.code());
    // 3 lighting verify reads (phase1 cct@0, power off, sleep brightness=800), zero extra fan lighting reads.
    assert_eq!(link.state_reads.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn apply_fans_batch_recovers_all_siblings_on_failure_thermal_and_abort() {
    let make_scene = |link: &FakeLink, mode: FanMode| {
        let mut scene = indexmap::IndexMap::new();
        for light in &config().lights {
            let mut s = link.fixtures.state(light.address);
            s.sleep = false;
            s.mode = Mode::Cct;
            s.cct = Some(4500);
            s.intensity = 500;
            s.fan = Some(amaran_mesh::telink::FixtureFan { mode, rpm: None });
            scene.insert(light.key.clone(), s);
        }
        scene
    };
    let setup_pair = || {
        let link = FakeLink::new(&config());
        for addr in [6u16, 10u16] {
            awake(&link, addr);
            link.fixtures.update_fan(addr, |fan| {
                fan.supported.high = true;
                fan.supported.silent = true;
                fan.supported.medium = true;
                fan.supported.smart = true;
            });
        }
        link
    };

    // (a) Light A and Light B both fail verification: BOTH receive Smart recovery.
    {
        let link = setup_pair();
        for addr in [6u16, 10u16] {
            link.fixtures
                .update_fan(addr, |fan| fan.mode = FanMode::Medium.code());
        }
        *link.fixtures.fan_hook.lock().unwrap() = Some(Box::new(|_addr, fan| {
            if fan.mode == FanMode::High.code() {
                fan.mode = FanMode::Medium.code();
            }
        }));
        let control = controller(&link, None);
        fails(
            control
                .restore(make_scene(&link, FanMode::High), None)
                .await,
            "Smart automatic cooling is confirmed",
        );
        let smart_sends: Vec<u16> = link
            .sends
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| p[9] == 0x89 && p[8] == FanMode::Smart.code())
            .map(|(addr, _)| *addr)
            .collect();
        assert_eq!(smart_sends, vec![6, 10]);
        assert_eq!(link.fixtures.fan(6).mode, FanMode::Smart.code());
        assert_eq!(link.fixtures.fan(10).mode, FanMode::Smart.code());
    }

    // (b) Light A hits high_temperature thermal error while Light B fails verification:
    // Light B still receives Smart recovery, Light A is untouched, and BleError::Thermal is returned.
    {
        let link = setup_pair();
        for addr in [6u16, 10u16] {
            link.fixtures
                .update_fan(addr, |fan| fan.mode = FanMode::Medium.code());
        }
        *link.fixtures.fan_hook.lock().unwrap() = Some(Box::new(|addr, fan| {
            if fan.mode == FanMode::High.code() {
                if addr == 6 {
                    fan.high_temperature = true;
                }
                fan.mode = FanMode::Medium.code();
            }
        }));
        let control = controller(&link, None);
        let err = fails(
            control
                .restore(make_scene(&link, FanMode::High), None)
                .await,
            "Thermal protection",
        );
        assert!(matches!(err, BleError::Thermal(_)));
        let smart_sends: Vec<u16> = link
            .sends
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| p[9] == 0x89 && p[8] == FanMode::Smart.code())
            .map(|(addr, _)| *addr)
            .collect();
        assert_eq!(smart_sends, vec![10]);
        assert_eq!(link.fixtures.fan(10).mode, FanMode::Smart.code());
    }

    // (c) Signal aborts during the 300ms settle after sending to 2 lights:
    // BOTH lights receive Smart recovery before the abort error is returned.
    {
        let link = setup_pair();
        let control = controller(&link, None);
        let signal = Signal::new();
        let cancel = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.abort();
        });
        fails(
            control
                .restore(make_scene(&link, FanMode::Silent), Some(signal))
                .await,
            "aborted",
        );
        let smart_sends: Vec<u16> = link
            .sends
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| p[9] == 0x89 && p[8] == FanMode::Smart.code())
            .map(|(addr, _)| *addr)
            .collect();
        assert_eq!(smart_sends, vec![6, 10]);
        assert_eq!(link.fixtures.fan(6).mode, FanMode::Smart.code());
        assert_eq!(link.fixtures.fan(10).mode, FanMode::Smart.code());
    }
}

#[tokio::test(start_paused = true)]
async fn automatic_cct_batch_commits_pending_auto_off_on_early_abort_and_unavailable() {
    use amaran_ble::controller::AutomaticTarget;
    use amaran_ble::link::Accept;
    use amaran_mesh::FanState;
    use amaran_mesh::product::ProductInfo;

    struct FaultOnSecondLink {
        inner: Arc<FakeLink>,
        fail_address: u16,
        abort_signal: Option<Signal>,
    }

    #[async_trait::async_trait]
    impl MeshLink for FaultOnSecondLink {
        fn ready(&self) -> bool {
            self.inner.ready()
        }
        fn subscribe_ready(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
            self.inner.subscribe_ready()
        }
        fn connection_status(&self) -> Option<ConnectionStatus> {
            self.inner.connection_status()
        }
        async fn connect(&self) -> amaran_ble::Result<()> {
            self.inner.connect().await
        }
        async fn disconnect(&self) {
            self.inner.disconnect().await
        }
        async fn send(&self, address: u16, payload: &[u8]) -> amaran_ble::Result<()> {
            if address == self.fail_address {
                if let Some(sig) = &self.abort_signal {
                    sig.abort();
                    return Err(sig.reason());
                }
                return Err(BleError::unavailable("Bluetooth adapter offline", 1000));
            }
            self.inner.send(address, payload).await
        }
        async fn read_state(&self, address: u16) -> amaran_ble::Result<FixtureState> {
            self.inner.read_state(address).await
        }
        async fn read_fan(&self, address: u16) -> amaran_ble::Result<FanState> {
            self.inner.read_fan(address).await
        }
        async fn read_product_info(&self, address: u16) -> amaran_ble::Result<ProductInfo> {
            self.inner.read_product_info(address).await
        }
        fn supports_configuration(&self) -> bool {
            self.inner.supports_configuration()
        }
        async fn configuration(
            &self,
            address: u16,
            request: &[u8],
            accept: Accept,
        ) -> amaran_ble::Result<Vec<u8>> {
            self.inner.configuration(address, request, accept).await
        }
    }

    let mut cfg = config();
    cfg.lights = vec![
        light("l1", "White 1", 6, amaran_mesh::LightModel::Amaran200xS),
        light("l2", "Color 2", 10, amaran_mesh::LightModel::Amaran150c),
    ];

    for use_abort in [true, false] {
        let dir = temp_dir();
        let inner = FakeLink::new(&cfg);
        for addr in [6u16, 10u16] {
            awake(&inner, addr);
            let mut s = inner.fixtures.state(addr);
            s.cct = Some(4000);
            s.intensity = 500;
            inner.fixtures.set_state(addr, &s);
        }
        let signal = use_abort.then(Signal::new);
        let link = Arc::new(FaultOnSecondLink {
            inner: inner.clone(),
            fail_address: 10,
            abort_signal: signal.clone(),
        });
        let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
        let control = VerifiedController::new(
            shared_config(cfg.clone()),
            link as Arc<dyn MeshLink>,
            Some(library),
        );
        let targets = vec![
            AutomaticTarget {
                key: "l1".into(),
                kelvin: 2000.0,
                brightness: Some(50.0),
                gm: None,
            },
            AutomaticTarget {
                key: "l2".into(),
                kelvin: 2000.0,
                brightness: Some(50.0),
                gm: None,
            },
        ];
        let err = control
            .automatic_cct_batch(targets, signal)
            .await
            .expect_err("expected abort or unavailable error");
        if use_abort {
            assert!(matches!(err, BleError::Aborted { .. }), "got {err:?}");
        } else {
            assert!(err.is_unavailable(), "got {err:?}");
        }

        let raw: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("library.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["automaticOff"]["l1"], json!(true));
        let reloaded = LocalLibrary::open(dir.path()).unwrap();
        assert!(reloaded.get_automatic_off("l1"));
    }
}

#[tokio::test(start_paused = true)]
async fn pr19_wires_wake_for_explicit_actions_only_and_batches_transition_fans_and_white_off() {
    use amaran_ble::controller::AutomaticTarget;
    use amaran_mesh::telink::FixtureFan;
    use amaran_mesh::{FanMode, FixtureState, LightModel};

    // 1. Explicit controller operations call link.wake(); background callers do NOT.
    let link = FakeLink::new(&config());
    let control = controller(&link, None);
    let set_offline = || {
        *link.status.lock().unwrap() = Some(ConnectionStatus {
            state: ConnectionState::Offline,
            next_retry_at: now_ms() + 30_000,
            last_error: Some("No powered mesh proxy".into()),
            reset_required: false,
        });
    };

    set_offline();
    let _ = control
        .automatic_cct_scheduled_batch(vec![("desk".into(), args(json!({"kelvin": 4000})))], None)
        .await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 0);

    set_offline();
    let _ = control.dashboard_snapshot_background(None, None).await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 0);

    set_offline();
    let _ = control.execute("desk", "on", Args::new(), None).await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 1);

    set_offline();
    let _ = control
        .batch(
            keys(&["desk"]),
            "brightness",
            args(json!({"value": 25})),
            false,
            None,
            None,
        )
        .await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 2);

    set_offline();
    let _ = control.fans(keys(&["desk"]), None, None, None).await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 3);

    set_offline();
    let _ = control.product_info("desk").await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 4);

    set_offline();
    let _ = control.product_info_batch(keys(&["desk"]), None).await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 5);

    set_offline();
    let _ = control.snapshot(Some(keys(&["desk"])), false, None).await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 6);

    set_offline();
    let _ = control.dashboard_snapshot(None, None).await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 7);

    set_offline();
    let _ = control
        .automatic_cct_batch(
            vec![AutomaticTarget {
                key: "desk".into(),
                kelvin: 4000.0,
                brightness: None,
                gm: None,
            }],
            None,
        )
        .await;
    assert_eq!(link.wakes.load(Ordering::SeqCst), 8);

    // 2. transition_now batches stopped-fan tails via apply_fans_batch (1 shared 300ms settle + 2N fan reads).
    let mut cfg4 = config();
    cfg4.lights = (1..=4)
        .map(|i| {
            light(
                &format!("w{i}"),
                &format!("White {i}"),
                (6 + (i - 1) * 4) as u16,
                LightModel::Amaran200x,
            )
        })
        .collect();
    let link4 = FakeLink::new(&cfg4);
    for l in &cfg4.lights {
        awake(&link4, l.address);
        link4.fixtures.update_fan(l.address, |f| {
            f.supported.off = true;
            f.supported.manual = true;
            f.mode = 1;
            f.speed = 1200;
        });
    }
    let ctrl4 = VerifiedController::new(shared_config(cfg4.clone()), link4.clone(), None);
    let mut scene = indexmap::IndexMap::new();
    for l in &cfg4.lights {
        scene.insert(
            l.key.clone(),
            FixtureState {
                sleep: true,
                intensity: 0,
                mode: amaran_mesh::Mode::Cct,
                cct: Some(5000),
                fan: Some(FixtureFan {
                    mode: FanMode::Off,
                    rpm: None,
                }),
                ..FixtureState::default()
            },
        );
    }
    let t_fan = tokio::time::Instant::now();
    let trans = ctrl4.transition_scene(scene, 0.5, None).await.unwrap();
    let fan_elapsed = t_fan.elapsed();
    // 500ms transition + 200ms verify + 200ms power off + 1x 300ms stopped-fan settle = 1200ms (vs 2100ms sequential)
    assert!(
        fan_elapsed < Duration::from_millis(1600),
        "batched stopped-fan transition took {fan_elapsed:?}"
    );
    assert_eq!(link4.fan_reads.load(Ordering::SeqCst), 12);
    for l in &cfg4.lights {
        assert!(trans.states[&l.key].sleep);
        assert_eq!(link4.fixtures.fan(l.address).mode, 3);
    }

    // Safety: stopped fan on emitting target still rejected without sending fan-off packets.
    let mut bad_scene = indexmap::IndexMap::new();
    bad_scene.insert(
        "w1".into(),
        FixtureState {
            sleep: false,
            intensity: 300,
            mode: amaran_mesh::Mode::Cct,
            cct: Some(5000),
            fan: Some(FixtureFan {
                mode: FanMode::Off,
                rpm: None,
            }),
            ..FixtureState::default()
        },
    );
    let sends_before = link4.sends.lock().unwrap().len();
    fails(
        ctrl4.transition_scene(bad_scene, 0.5, None).await,
        "Stopped fan cannot accompany an emitting scene",
    );
    assert_eq!(link4.sends.lock().unwrap().len(), sends_before);

    // 3. White-only dusk park+off batching in automatic_cct_scheduled_batch & automatic_cct_batch
    //    shares 1x 200ms settle for park + 1x 200ms settle for off (400ms total instead of 2*N*200ms = 1600ms!).
    for scheduled in [true, false] {
        let link_w = FakeLink::new(&cfg4);
        for l in &cfg4.lights {
            awake(&link_w, l.address);
            let mut s = link_w.fixtures.state(l.address);
            s.cct = Some(5600);
            s.intensity = 500;
            link_w.fixtures.set_state(l.address, &s);
        }
        let dir = temp_dir();
        let lib = Arc::new(LocalLibrary::open(dir.path()).unwrap());
        let ctrl_w = VerifiedController::new(
            shared_config(cfg4.clone()),
            link_w.clone(),
            Some(lib.clone()),
        );
        let t_wo = tokio::time::Instant::now();
        if scheduled {
            let reqs: Vec<_> = cfg4
                .lights
                .iter()
                .map(|l| {
                    (
                        l.key.clone(),
                        args(json!({"kelvin": 2000, "brightness": 20})),
                    )
                })
                .collect();
            let out = ctrl_w
                .automatic_cct_scheduled_batch(reqs, None)
                .await
                .unwrap();
            for l in &cfg4.lights {
                let res = out[&l.key].as_ref().unwrap();
                assert!(!res.skipped);
            }
        } else {
            let reqs: Vec<_> = cfg4
                .lights
                .iter()
                .map(|l| AutomaticTarget {
                    key: l.key.clone(),
                    kelvin: 2000.0,
                    brightness: Some(20.0),
                    gm: None,
                })
                .collect();
            let out = ctrl_w.automatic_cct_batch(reqs, None).await.unwrap();
            assert_eq!(out.len(), 4);
        }
        let wo_elapsed = t_wo.elapsed();
        assert!(
            wo_elapsed < Duration::from_millis(700),
            "batched white-only dusk (scheduled={scheduled}) should share 2x 200ms sleeps, took {wo_elapsed:?}"
        );
        for l in &cfg4.lights {
            let st = link_w.fixtures.state(l.address);
            assert_eq!(st.cct, Some(2700));
            assert!(st.sleep);
            assert!(lib.get_automatic_off(&l.key));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn automatic_cct_batch_persists_fast_verified_off_when_sibling_read_fails_with_unavailable_or_abort()
 {
    use std::sync::atomic::AtomicUsize;

    use amaran_ble::controller::AutomaticTarget;
    use amaran_ble::link::Accept;
    use amaran_mesh::FanState;
    use amaran_mesh::product::ProductInfo;

    struct FaultOnSecondOffVerifyLink {
        inner: Arc<FakeLink>,
        fail_address: u16,
        reads_on_fail: AtomicUsize,
        abort_signal: Option<Signal>,
    }

    #[async_trait::async_trait]
    impl MeshLink for FaultOnSecondOffVerifyLink {
        fn ready(&self) -> bool {
            self.inner.ready()
        }
        fn subscribe_ready(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
            self.inner.subscribe_ready()
        }
        fn connection_status(&self) -> Option<ConnectionStatus> {
            self.inner.connection_status()
        }
        async fn connect(&self) -> amaran_ble::Result<()> {
            self.inner.connect().await
        }
        async fn disconnect(&self) {
            self.inner.disconnect().await
        }
        async fn send(&self, address: u16, payload: &[u8]) -> amaran_ble::Result<()> {
            self.inner.send(address, payload).await
        }
        async fn read_state(&self, address: u16) -> amaran_ble::Result<FixtureState> {
            if address == self.fail_address {
                let count = self.reads_on_fail.fetch_add(1, Ordering::SeqCst) + 1;
                if count == 2 {
                    if let Some(sig) = &self.abort_signal {
                        sig.abort();
                        return Err(sig.reason());
                    }
                    return Err(BleError::unavailable(
                        "BLE link lost during off fastVerify",
                        1000,
                    ));
                }
            }
            self.inner.read_state(address).await
        }
        async fn read_fan(&self, address: u16) -> amaran_ble::Result<FanState> {
            self.inner.read_fan(address).await
        }
        async fn read_product_info(&self, address: u16) -> amaran_ble::Result<ProductInfo> {
            self.inner.read_product_info(address).await
        }
        fn supports_configuration(&self) -> bool {
            self.inner.supports_configuration()
        }
        async fn configuration(
            &self,
            address: u16,
            request: &[u8],
            accept: Accept,
        ) -> amaran_ble::Result<Vec<u8>> {
            self.inner.configuration(address, request, accept).await
        }
    }

    let mut cfg = config();
    cfg.lights = vec![
        light("l1", "White 1", 6, amaran_mesh::LightModel::Amaran200xS),
        light("l2", "White 2", 10, amaran_mesh::LightModel::Amaran200xS),
    ];

    for use_abort in [false, true] {
        let dir = temp_dir();
        let inner = FakeLink::new(&cfg);
        for addr in [6u16, 10u16] {
            awake(&inner, addr);
            let mut s = inner.fixtures.state(addr);
            s.cct = Some(2700); // already parked at cct_min so batch goes straight to off_prepared
            s.intensity = 500;
            inner.fixtures.set_state(addr, &s);
        }
        let signal = use_abort.then(Signal::new);
        let link = Arc::new(FaultOnSecondOffVerifyLink {
            inner: inner.clone(),
            fail_address: 10,
            reads_on_fail: AtomicUsize::new(0),
            abort_signal: signal.clone(),
        });
        let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
        let control = VerifiedController::new(
            shared_config(cfg.clone()),
            link as Arc<dyn MeshLink>,
            Some(library),
        );
        let targets = vec![
            AutomaticTarget {
                key: "l1".into(),
                kelvin: 2000.0,
                brightness: Some(50.0),
                gm: None,
            },
            AutomaticTarget {
                key: "l2".into(),
                kelvin: 2000.0,
                brightness: Some(50.0),
                gm: None,
            },
        ];
        let err = control
            .automatic_cct_batch(targets, signal)
            .await
            .expect_err("expected abort or unavailable error during off fastVerify");
        if use_abort {
            assert!(matches!(err, BleError::Aborted { .. }), "got {err:?}");
        } else {
            assert!(err.is_unavailable(), "got {err:?}");
        }

        let raw: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("library.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["automaticOff"]["l1"], json!(true));
        let reloaded = LocalLibrary::open(dir.path()).unwrap();
        assert!(reloaded.get_automatic_off("l1"));
    }
}

#[tokio::test(start_paused = true)]
async fn transition_now_refreshes_fan_telemetry_after_fade_and_blocks_mid_fade_thermal_trip() {
    use std::sync::Mutex;

    use amaran_ble::link::Accept;
    use amaran_mesh::product::ProductInfo;
    use amaran_mesh::telink::FixtureFan;
    use amaran_mesh::{FanMode, FanState, FixtureState, LightModel};

    struct MidFadeThermalLink {
        inner: Arc<FakeLink>,
        fan_sends: Mutex<Vec<u16>>,
    }

    #[async_trait::async_trait]
    impl MeshLink for MidFadeThermalLink {
        fn ready(&self) -> bool {
            self.inner.ready()
        }
        fn subscribe_ready(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
            self.inner.subscribe_ready()
        }
        fn connection_status(&self) -> Option<ConnectionStatus> {
            self.inner.connection_status()
        }
        async fn connect(&self) -> amaran_ble::Result<()> {
            self.inner.connect().await
        }
        async fn disconnect(&self) {
            self.inner.disconnect().await
        }
        async fn send(&self, address: u16, payload: &[u8]) -> amaran_ble::Result<()> {
            if payload[9] == 0x89 {
                self.fan_sends.lock().unwrap().push(address);
            }
            self.inner.send(address, payload).await?;
            // Simulate thermal protection activating on address 10 during the CCT fade!
            if address == 10 && payload[9] == 0x82 {
                self.inner.fixtures.update_fan(10, |f| {
                    f.high_temperature = true;
                });
            }
            Ok(())
        }
        async fn read_state(&self, address: u16) -> amaran_ble::Result<FixtureState> {
            self.inner.read_state(address).await
        }
        async fn read_fan(&self, address: u16) -> amaran_ble::Result<FanState> {
            self.inner.read_fan(address).await
        }
        async fn read_product_info(&self, address: u16) -> amaran_ble::Result<ProductInfo> {
            self.inner.read_product_info(address).await
        }
        fn supports_configuration(&self) -> bool {
            self.inner.supports_configuration()
        }
        async fn configuration(
            &self,
            address: u16,
            request: &[u8],
            accept: Accept,
        ) -> amaran_ble::Result<Vec<u8>> {
            self.inner.configuration(address, request, accept).await
        }
    }

    let mut cfg = config();
    cfg.lights = vec![
        light("l1", "L1", 6, LightModel::Amaran200x),
        light("l2", "L2", 10, LightModel::Amaran200x),
    ];
    let inner = FakeLink::new(&cfg);
    for l in &cfg.lights {
        awake(&inner, l.address);
        inner.fixtures.update_fan(l.address, |f| {
            f.supported.off = true;
            f.supported.manual = true;
            f.mode = 1;
            f.speed = 1200;
            f.high_temperature = false;
        });
    }
    let link = Arc::new(MidFadeThermalLink {
        inner,
        fan_sends: Mutex::new(Vec::new()),
    });
    let ctrl = VerifiedController::new(shared_config(cfg.clone()), link.clone(), None);
    let mut scene = indexmap::IndexMap::new();
    for l in &cfg.lights {
        scene.insert(
            l.key.clone(),
            FixtureState {
                sleep: true,
                intensity: 0,
                mode: amaran_mesh::Mode::Cct,
                cct: Some(5000),
                fan: Some(FixtureFan {
                    mode: FanMode::Off,
                    rpm: None,
                }),
                ..FixtureState::default()
            },
        );
    }
    fails(
        ctrl.transition_scene(scene, 0.5, None).await,
        "Thermal protection is active",
    );
    assert!(
        link.fan_sends.lock().unwrap().is_empty(),
        "no fan-stop packet should be sent after mid-fade thermal trip"
    );
}

#[tokio::test(start_paused = true)]
async fn automatic_cct_batch_reconciles_partially_sent_off_on_mid_send_cancel_and_unavailable() {
    use amaran_ble::controller::AutomaticTarget;
    use amaran_ble::link::Accept;
    use amaran_mesh::FanState;
    use amaran_mesh::product::ProductInfo;

    struct FaultOnSecondOffSendLink {
        inner: Arc<FakeLink>,
        fail_address: u16,
        abort_signal: Option<Signal>,
    }

    #[async_trait::async_trait]
    impl MeshLink for FaultOnSecondOffSendLink {
        fn ready(&self) -> bool {
            self.inner.ready()
        }
        fn subscribe_ready(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
            self.inner.subscribe_ready()
        }
        fn connection_status(&self) -> Option<ConnectionStatus> {
            self.inner.connection_status()
        }
        async fn connect(&self) -> amaran_ble::Result<()> {
            self.inner.connect().await
        }
        async fn disconnect(&self) {
            self.inner.disconnect().await
        }
        async fn send(&self, address: u16, payload: &[u8]) -> amaran_ble::Result<()> {
            if address == self.fail_address && payload[9] == 0x8c {
                if let Some(sig) = &self.abort_signal {
                    sig.abort();
                    return Err(sig.reason());
                }
                self.inner.disconnect().await;
                return Err(BleError::unavailable(
                    "BLE link dropped mid-send on l2",
                    1000,
                ));
            }
            self.inner.send(address, payload).await
        }
        async fn read_state(&self, address: u16) -> amaran_ble::Result<FixtureState> {
            self.inner.read_state(address).await
        }
        async fn read_fan(&self, address: u16) -> amaran_ble::Result<FanState> {
            self.inner.read_fan(address).await
        }
        async fn read_product_info(&self, address: u16) -> amaran_ble::Result<ProductInfo> {
            self.inner.read_product_info(address).await
        }
        fn supports_configuration(&self) -> bool {
            self.inner.supports_configuration()
        }
        async fn configuration(
            &self,
            address: u16,
            request: &[u8],
            accept: Accept,
        ) -> amaran_ble::Result<Vec<u8>> {
            self.inner.configuration(address, request, accept).await
        }
    }

    let mut cfg = config();
    cfg.lights = vec![
        light("l1", "White 1", 6, amaran_mesh::LightModel::Amaran200xS),
        light("l2", "White 2", 10, amaran_mesh::LightModel::Amaran200xS),
    ];

    for use_abort in [true, false] {
        let dir = temp_dir();
        let inner = FakeLink::new(&cfg);
        for addr in [6u16, 10u16] {
            awake(&inner, addr);
            let mut s = inner.fixtures.state(addr);
            s.cct = Some(2700); // already parked so batch enters off_prepared directly
            s.intensity = 500;
            inner.fixtures.set_state(addr, &s);
        }
        let signal = use_abort.then(Signal::new);
        let link = Arc::new(FaultOnSecondOffSendLink {
            inner: inner.clone(),
            fail_address: 10,
            abort_signal: signal.clone(),
        });
        let library = Arc::new(LocalLibrary::open(dir.path()).unwrap());
        let control = VerifiedController::new(
            shared_config(cfg.clone()),
            link as Arc<dyn MeshLink>,
            Some(library),
        );
        let targets = vec![
            AutomaticTarget {
                key: "l1".into(),
                kelvin: 2000.0,
                brightness: Some(50.0),
                gm: None,
            },
            AutomaticTarget {
                key: "l2".into(),
                kelvin: 2000.0,
                brightness: Some(50.0),
                gm: None,
            },
        ];
        let err = control
            .automatic_cct_batch(targets, signal)
            .await
            .expect_err("expected abort or unavailable error mid-send");
        if use_abort {
            assert!(matches!(err, BleError::Aborted { .. }), "got {err:?}");
        } else {
            assert!(err.is_unavailable(), "got {err:?}");
        }

        let raw: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("library.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["automaticOff"]["l1"], json!(true));
        assert!(raw["automaticOff"].get("l2").is_none());
        assert_eq!(raw["steady"]["l1"]["cct"], json!(2700));
        let reloaded = LocalLibrary::open(dir.path()).unwrap();
        assert!(reloaded.get_automatic_off("l1"));
        assert!(!reloaded.get_automatic_off("l2"));
    }
}
