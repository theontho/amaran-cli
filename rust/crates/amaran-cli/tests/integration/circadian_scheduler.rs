//! Port of `src/__tests__/circadianScheduler.test.ts`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use amaran_ble::BleError;
use amaran_ble::clock::Signal;
use amaran_cli::circadian_scheduler::{
    AutomaticCct, AutomaticOutcome, Calculate, CircadianLightResult, CircadianScheduler,
    CircadianTarget, SchedulerDeps, TimerHandle, Timers,
};
use amaran_cli::config::{CircadianDaemon, Config};
use amaran_mesh::{LightModel, MeshLight};
use async_trait::async_trait;
use serde_json::json;

fn lights() -> Vec<MeshLight> {
    let light = |key: &str, name: &str, address: u16, model: LightModel| MeshLight {
        key: key.into(),
        name: name.into(),
        mac: String::new(),
        address,
        model,
        device_key: None,
    };
    vec![
        light("desk", "200x desk", 2, LightModel::Amaran200x),
        light("back", "150c back", 10, LightModel::Amaran150c),
    ]
}

type Reply = Result<AutomaticOutcome, BleError>;

/// Records calls; answers from a script, then with `cct`. `hang` waits for the abort signal.
#[derive(Default)]
struct FakeController {
    calls: Mutex<Vec<(String, f64, f64)>>,
    signals: Mutex<Vec<Signal>>,
    script: Mutex<VecDeque<Reply>>,
    hang: bool,
    order: Mutex<Option<Vec<String>>>,
    cooling: Mutex<Vec<String>>,
    silent: Mutex<Vec<String>>,
}

impl FakeController {
    fn calls(&self) -> Vec<(String, f64, f64)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl AutomaticCct for FakeController {
    async fn automatic_cct(
        &self,
        key: &str,
        kelvin: f64,
        brightness: f64,
        signal: Signal,
    ) -> Reply {
        self.calls
            .lock()
            .unwrap()
            .push((key.into(), kelvin, brightness));
        self.signals.lock().unwrap().push(signal.clone());
        if self.hang {
            signal.cancelled().await;
            return Err(BleError::msg("aborted"));
        }
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(AutomaticOutcome::Applied("cct".into())))
    }

    fn order_keys(&self, keys: &[String]) -> Vec<String> {
        self.order
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| keys.to_vec())
    }

    fn is_cooling(&self, key: &str) -> bool {
        self.cooling.lock().unwrap().iter().any(|k| k == key)
    }

    fn was_silent(&self, key: &str) -> bool {
        self.silent.lock().unwrap().iter().any(|k| k == key)
    }
}

type Callback = Box<dyn FnOnce() + Send>;

/// Timers fired by hand, like the TypeScript `setTimer` stub.
#[derive(Default)]
struct FakeTimers {
    list: Mutex<Vec<(u64, Option<Callback>)>>,
}

struct NoopTimer;

impl TimerHandle for NoopTimer {
    fn cancel(&self) {}
}

impl Timers for FakeTimers {
    fn set(&self, ms: u64, callback: Callback) -> Box<dyn TimerHandle> {
        self.list.lock().unwrap().push((ms, Some(callback)));
        Box::new(NoopTimer)
    }
}

impl FakeTimers {
    fn len(&self) -> usize {
        self.list.lock().unwrap().len()
    }
    fn ms(&self, index: usize) -> u64 {
        self.list.lock().unwrap()[index].0
    }
    fn last_ms(&self) -> Option<u64> {
        self.list.lock().unwrap().last().map(|t| t.0)
    }
    fn fire(&self, index: usize) {
        let callback = self.list.lock().unwrap()[index].1.take().unwrap();
        callback();
    }
    fn fire_last(&self) {
        let index = self.len() - 1;
        self.fire(index);
    }
}

/// A calculation that answers from a queue, then with the default target.
#[derive(Clone)]
struct Target {
    default: Result<CircadianTarget, String>,
    once: Arc<Mutex<VecDeque<CircadianTarget>>>,
}

impl Target {
    fn new(cct: f64, intensity: f64) -> Self {
        Self {
            default: Ok(CircadianTarget { cct, intensity }),
            once: Arc::default(),
        }
    }
    fn failing(message: &str) -> Self {
        Self {
            default: Err(message.into()),
            once: Arc::default(),
        }
    }
    fn calculate(&self) -> Calculate {
        let this = self.clone();
        Arc::new(move |_, _, _| {
            let next = this
                .once
                .lock()
                .unwrap()
                .pop_front()
                .map_or_else(|| this.default.clone(), Ok);
            Box::pin(async move { next })
        })
    }
}

struct Harness {
    scheduler: CircadianScheduler,
    controller: Arc<FakeController>,
    log: Arc<Mutex<Vec<String>>>,
    timers: Arc<FakeTimers>,
}

type LoadConfig = Arc<dyn Fn() -> Result<Option<Arc<Config>>, String> + Send + Sync>;

struct Overrides {
    controller: Option<FakeController>,
    target: Option<Target>,
    load_config: Option<LoadConfig>,
}

fn none() -> Overrides {
    Overrides {
        controller: None,
        target: None,
        load_config: None,
    }
}

fn harness(config: Arc<Mutex<Config>>, overrides: Overrides) -> Harness {
    let controller = Arc::new(overrides.controller.unwrap_or_default());
    let log = Arc::new(Mutex::new(Vec::new()));
    let timers = Arc::new(FakeTimers::default());
    let load_config = overrides.load_config.unwrap_or_else(|| {
        Arc::new(move || Ok(Some(Arc::new(config.lock().unwrap().clone())))) as LoadConfig
    });
    let sink = log.clone();
    let scheduler = CircadianScheduler::new(SchedulerDeps {
        controller: controller.clone(),
        lights: lights(),
        load_config,
        calculate: overrides
            .target
            .unwrap_or_else(|| Target::new(2400.0, 40.0))
            .calculate(),
        now: Arc::new(|| "2026-12-07T18:00:00.000Z".parse().unwrap()),
        log: Arc::new(move |line| sink.lock().unwrap().push(line.to_string())),
        timers: timers.clone(),
    });
    Harness {
        scheduler,
        controller,
        log,
        timers,
    }
}

fn config(value: serde_json::Value) -> Arc<Mutex<Config>> {
    Arc::new(Mutex::new(serde_json::from_value(value).unwrap()))
}

async fn wait_for(condition: impl Fn() -> bool) {
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("condition not met in time");
}

fn light(key: &str, kelvin: f64, brightness: f64, outcome: &str) -> CircadianLightResult {
    CircadianLightResult {
        key: key.into(),
        kelvin,
        brightness,
        outcome: outcome.into(),
    }
}

#[tokio::test]
async fn applies_native_cct_limits_and_per_light_caps_through_the_automatic_cct_path() {
    let h = harness(
        config(json!({
            "circadianDaemon": { "enabled": true },
            "extendCctBelowNative": false,
            "circadianMaxByLight": { "back": 25 },
        })),
        none(),
    );

    h.scheduler.run_once().await;

    assert_eq!(
        h.controller.calls(),
        [
            ("desk".to_string(), 2700.0, 40.0),
            ("back".to_string(), 2500.0, 25.0)
        ]
    );
    let state = h.scheduler.state();
    assert!(state.enabled);
    assert_eq!(state.interval_seconds, 60.0);
    assert_eq!(
        state.last_run_at.as_deref(),
        Some("2026-12-07T18:00:00.000Z")
    );
    assert_eq!(
        state.last_target,
        Some(CircadianTarget {
            cct: 2400.0,
            intensity: 40.0
        })
    );
    assert_eq!(
        state.last_lights,
        Some(vec![
            light("desk", 2700.0, 40.0, "cct"),
            light("back", 2500.0, 25.0, "cct"),
        ])
    );
    assert_eq!(state.last_error, None);
}

#[tokio::test]
async fn keeps_updating_other_lights_when_one_fails_and_records_skips() {
    let controller = FakeController::default();
    controller.script.lock().unwrap().extend([
        Err(BleError::msg("BLE access response timed out")),
        Ok(AutomaticOutcome::Skipped("manual-override".into())),
    ]);
    let h = harness(
        config(json!({ "circadianDaemon": { "enabled": true } })),
        Overrides {
            controller: Some(controller),
            ..none()
        },
    );

    h.scheduler.run_once().await;

    assert_eq!(h.controller.calls().len(), 2);
    let state = h.scheduler.state();
    assert_eq!(
        state.last_error.as_deref(),
        Some("desk: BLE access response timed out")
    );
    let outcomes: Vec<_> = state
        .last_lights
        .unwrap()
        .into_iter()
        .map(|l| (l.key, l.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [
            (
                "desk".to_string(),
                "failed (BLE access response timed out)".to_string()
            ),
            ("back".to_string(), "skipped (manual-override)".to_string()),
        ]
    );
}

#[tokio::test]
async fn records_a_calculation_failure_without_throwing_or_touching_lights() {
    let h = harness(
        config(json!({ "circadianDaemon": { "enabled": true } })),
        Overrides {
            target: Some(Target::failing("Latitude and longitude are required")),
            ..none()
        },
    );

    h.scheduler.run_once().await;

    assert!(h.controller.calls().is_empty());
    assert_eq!(
        h.scheduler.state().last_error.as_deref(),
        Some("Latitude and longitude are required")
    );
    assert_eq!(
        *h.log.lock().unwrap(),
        ["Circadian run failed: Latitude and longitude are required"]
    );
}

#[tokio::test]
async fn logs_only_when_the_outcome_changes() {
    let target = Target::new(2400.0, 40.0);
    let h = harness(
        config(json!({ "circadianDaemon": { "enabled": true } })),
        Overrides {
            target: Some(target.clone()),
            ..none()
        },
    );

    h.scheduler.run_once().await;
    h.scheduler.run_once().await;
    target.once.lock().unwrap().push_back(CircadianTarget {
        cct: 2500.0,
        intensity: 42.0,
    });
    h.scheduler.run_once().await;

    assert_eq!(
        *h.log.lock().unwrap(),
        [
            "Circadian: 2400K at 40% → desk cct, back cct",
            "Circadian: 2500K at 42% → desk cct, back cct",
        ]
    );
}

#[tokio::test]
async fn does_not_run_while_disabled_and_rechecks_the_config_every_30_seconds() {
    let h = harness(
        config(json!({ "circadianDaemon": { "enabled": false } })),
        none(),
    );

    h.scheduler.start();
    assert_eq!(h.timers.ms(0), 5000);
    h.timers.fire(0);
    wait_for(|| h.timers.len() == 2).await;

    assert!(h.controller.calls().is_empty());
    assert_eq!(h.timers.ms(1), 30_000);
}

#[tokio::test]
async fn runs_on_the_configured_interval_once_enabled() {
    let shared = config(json!({ "circadianDaemon": { "enabled": false } }));
    let h = harness(shared.clone(), none());
    h.scheduler.start();

    shared.lock().unwrap().circadian_daemon = Some(CircadianDaemon {
        enabled: true,
        interval_seconds: Some(120.0),
    });
    h.scheduler.refresh();
    assert_eq!(h.timers.last_ms(), Some(0));
    h.timers.fire_last();
    wait_for(|| h.timers.last_ms() == Some(120_000)).await;

    assert_eq!(h.controller.calls().len(), 2);
}

#[tokio::test]
async fn treats_a_config_without_circadian_daemon_as_disabled() {
    let h = harness(config(json!({})), none());
    let state = h.scheduler.state();
    assert!(!state.enabled);
    assert_eq!(state.interval_seconds, 60.0);
}

#[tokio::test]
async fn aborts_an_in_flight_run_when_stopped() {
    let h = harness(
        config(json!({ "circadianDaemon": { "enabled": true } })),
        Overrides {
            controller: Some(FakeController {
                hang: true,
                ..FakeController::default()
            }),
            ..none()
        },
    );

    let scheduler = h.scheduler.clone();
    let run = tokio::spawn(async move { scheduler.run_once().await });
    wait_for(|| !h.controller.signals.lock().unwrap().is_empty()).await;
    h.scheduler.stop().await;
    run.await.unwrap();

    assert!(h.controller.signals.lock().unwrap()[0].is_aborted());
    assert_eq!(h.controller.calls().len(), 1);
    assert!(h.log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn keeps_the_loop_alive_when_the_config_cannot_be_read() {
    let broken = Arc::new(Mutex::new(false));
    let flag = broken.clone();
    let shared = config(json!({ "circadianDaemon": { "enabled": true, "intervalSeconds": 90 } }));
    let source = shared.clone();
    let h = harness(
        shared,
        Overrides {
            load_config: Some(Arc::new(move || {
                if *flag.lock().unwrap() {
                    return Err("Failed to load config: Unexpected end of JSON input".into());
                }
                Ok(Some(Arc::new(source.lock().unwrap().clone())))
            })),
            ..none()
        },
    );
    h.scheduler.start();
    h.timers.fire(0);
    wait_for(|| h.timers.len() == 2).await;

    *broken.lock().unwrap() = true;
    h.timers.fire(1);
    wait_for(|| h.timers.len() == 3).await;

    assert_eq!(h.timers.ms(2), 90_000);
    assert_eq!(h.controller.calls().len(), 2);
    assert_eq!(
        h.log.lock().unwrap().last().map(String::as_str),
        Some("Circadian run failed: Failed to load config: Unexpected end of JSON input")
    );
}

#[tokio::test(start_paused = true)]
async fn runs_first_after_five_seconds_then_on_the_interval_with_real_timers() {
    let controller = Arc::new(FakeController::default());
    let shared = config(json!({ "circadianDaemon": { "enabled": true, "intervalSeconds": 60 } }));
    let scheduler = CircadianScheduler::new(SchedulerDeps {
        controller: controller.clone(),
        lights: lights(),
        load_config: Arc::new(move || Ok(Some(Arc::new(shared.lock().unwrap().clone())))),
        calculate: Target::new(2400.0, 40.0).calculate(),
        now: Arc::new(|| "2026-12-07T18:00:00.000Z".parse().unwrap()),
        log: Arc::new(|_| {}),
        timers: Arc::new(amaran_cli::circadian_scheduler::TokioTimers),
    });
    scheduler.start();

    tokio::time::sleep(Duration::from_millis(4_900)).await;
    assert!(controller.calls().is_empty());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(controller.calls().len(), 2);
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert_eq!(controller.calls().len(), 2);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(controller.calls().len(), 4);

    scheduler.stop().await;
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(
        controller.calls().len(),
        4,
        "a stopped scheduler never runs again"
    );
}

#[tokio::test]
async fn orders_reachable_lights_first_skips_cooling_and_recovers_after_cooldown() {
    let controller = FakeController::default();
    *controller.order.lock().unwrap() = Some(vec!["back".into(), "desk".into()]);
    controller.cooling.lock().unwrap().push("desk".into());
    controller.silent.lock().unwrap().push("desk".into());
    let h = harness(
        config(json!({ "circadianDaemon": { "enabled": true } })),
        Overrides {
            controller: Some(controller),
            ..none()
        },
    );

    h.scheduler.run_once().await;
    let called: Vec<String> = h
        .controller
        .calls()
        .into_iter()
        .map(|(k, _, _)| k)
        .collect();
    assert_eq!(called, vec!["back".to_string()]);
    let outcomes: Vec<_> = h
        .scheduler
        .state()
        .last_lights
        .unwrap()
        .into_iter()
        .map(|l| (l.key, l.outcome))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            (
                "desk".to_string(),
                "skipped (unreachable-cooldown)".to_string()
            ),
            ("back".to_string(), "cct".to_string()),
        ]
    );

    // After cooldown expires, back runs first and desk is re-probed and recovers.
    h.controller.cooling.lock().unwrap().clear();
    h.controller.calls.lock().unwrap().clear();
    h.scheduler.run_once().await;
    let called2: Vec<String> = h
        .controller
        .calls()
        .into_iter()
        .map(|(k, _, _)| k)
        .collect();
    assert_eq!(called2, vec!["back".to_string(), "desk".to_string()]);
    let outcomes2: Vec<_> = h
        .scheduler
        .state()
        .last_lights
        .unwrap()
        .into_iter()
        .map(|l| (l.key, l.outcome))
        .collect();
    assert_eq!(
        outcomes2,
        vec![
            ("desk".to_string(), "cct".to_string()),
            ("back".to_string(), "cct".to_string()),
        ]
    );
}

#[tokio::test]
async fn breaks_early_when_ble_is_unavailable() {
    let controller = FakeController::default();
    controller
        .script
        .lock()
        .unwrap()
        .push_back(Err(BleError::unavailable("Bluetooth adapter is off", 5000)));
    let h = harness(
        config(json!({ "circadianDaemon": { "enabled": true } })),
        Overrides {
            controller: Some(controller),
            ..none()
        },
    );

    h.scheduler.run_once().await;

    assert_eq!(h.controller.calls().len(), 1);
    let state = h.scheduler.state();
    assert_eq!(
        state.last_error.as_deref(),
        Some("desk: Bluetooth adapter is off")
    );
    let outcomes: Vec<_> = state
        .last_lights
        .unwrap()
        .into_iter()
        .map(|l| (l.key, l.outcome))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            (
                "desk".to_string(),
                "failed (Bluetooth adapter is off)".to_string()
            ),
            ("back".to_string(), "skipped (ble-unavailable)".to_string()),
        ]
    );
}
