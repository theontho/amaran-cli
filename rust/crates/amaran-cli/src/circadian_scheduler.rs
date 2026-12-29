//! The circadian loop that runs inside the BLE daemon (port of `ble/circadianScheduler.ts` and
//! `daylightSimulation/daemonCircadianSettings.ts`).
//!
//! Instead of a launchd/systemd timer spawning `amaran-cli auto-cct` every minute, the daemon
//! applies the same per-light rules as the CLI (native CCT extension, per-light caps) through
//! the controller's automatic-CCT path, which already skips manual overrides, lights that are
//! off and fixtures that are overheating.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use amaran_ble::BleError;
use amaran_ble::clock::Signal;
use amaran_ble::controller::VerifiedController;
use amaran_circadian::constants::DEFAULT_CURVE;
use amaran_circadian::js::number_to_string;
use amaran_circadian::{LightBackend, automatic_cct_for_device, brightness_for_light};
use amaran_mesh::MeshLight;
use amaran_mesh::capabilities::capabilities;
use async_trait::async_trait;
use jiff::Timestamp;
use serde_json::{Map, json};
use tokio::sync::watch;

use crate::circadian::settings_from_config;
use crate::config::Config;
use crate::console::iso;

pub const DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS: f64 = 60.0;
/// How often a disabled scheduler re-reads the config, so `config --circadian-daemon true`
/// applies without a restart.
pub const DISABLED_POLL_MS: u64 = 30_000;
pub const FIRST_RUN_DELAY_MS: u64 = 5_000;

/// What one light did in the last run.
#[derive(Debug, Clone, PartialEq)]
pub struct CircadianLightResult {
    pub key: String,
    pub kelvin: f64,
    pub brightness: f64,
    pub outcome: String,
}

/// The applied target of the last run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CircadianTarget {
    pub cct: f64,
    pub intensity: f64,
}

/// State of the circadian loop that runs inside the BLE daemon (`DaemonCircadianState`).
#[derive(Debug, Clone, PartialEq)]
pub struct DaemonCircadianState {
    pub enabled: bool,
    pub interval_seconds: f64,
    pub curve: String,
    pub running: bool,
    /// ISO time of the last completed run.
    pub last_run_at: Option<String>,
    pub last_target: Option<CircadianTarget>,
    pub last_lights: Option<Vec<CircadianLightResult>>,
    pub last_error: Option<String>,
}

impl Default for DaemonCircadianState {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_seconds: DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS,
            curve: DEFAULT_CURVE.as_str().into(),
            running: false,
            last_run_at: None,
            last_target: None,
            last_lights: None,
            last_error: None,
        }
    }
}

/// `daemonCircadianSettings`: the daemon runner's `(enabled, intervalSeconds)`, or `None` when
/// an external launchd/systemd service runs auto-cct instead.
pub fn daemon_circadian_settings(config: Option<&Config>) -> Option<(bool, f64)> {
    let daemon = config?.circadian_daemon.as_ref()?;
    Some((
        daemon.enabled,
        daemon
            .interval_seconds
            .unwrap_or(DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS),
    ))
}

/// Result of the controller's automatic-CCT path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomaticOutcome {
    /// Skipped, with the reason (`manual-override`, `light-off`, ...).
    Skipped(String),
    /// Applied, with the strategy (`cct`, `hsi`, `off`).
    Applied(String),
}

/// The part of the controller the scheduler uses.
#[async_trait]
pub trait AutomaticCct: Send + Sync {
    async fn automatic_cct(
        &self,
        key: &str,
        kelvin: f64,
        brightness: f64,
        signal: Signal,
    ) -> Result<AutomaticOutcome, BleError>;

    async fn automatic_cct_batch(
        &self,
        _targets: Vec<(String, f64, f64)>,
        _signal: Signal,
    ) -> Option<Result<Vec<(String, Result<AutomaticOutcome, BleError>)>, BleError>> {
        None
    }

    fn order_keys(&self, keys: &[String]) -> Vec<String> {
        keys.to_vec()
    }

    fn is_cooling(&self, _key: &str) -> bool {
        false
    }

    fn was_silent(&self, _key: &str) -> bool {
        false
    }
}

fn kebab<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[async_trait]
impl AutomaticCct for VerifiedController {
    async fn automatic_cct(
        &self,
        key: &str,
        kelvin: f64,
        brightness: f64,
        signal: Signal,
    ) -> Result<AutomaticOutcome, BleError> {
        let mut body = Map::new();
        body.insert("kelvin".into(), crate::js::num(kelvin));
        body.insert("brightness".into(), crate::js::num(brightness));
        let result = VerifiedController::automatic_cct(self, key, body, Some(signal)).await?;
        Ok(if result.skipped {
            AutomaticOutcome::Skipped(result.reason.as_ref().map(kebab).unwrap_or_default())
        } else {
            AutomaticOutcome::Applied(result.strategy.as_ref().map(kebab).unwrap_or_default())
        })
    }

    async fn automatic_cct_batch(
        &self,
        targets: Vec<(String, f64, f64)>,
        signal: Signal,
    ) -> Option<Result<Vec<(String, Result<AutomaticOutcome, BleError>)>, BleError>> {
        let requests: Vec<(String, Map<String, serde_json::Value>)> = targets
            .into_iter()
            .map(|(key, kelvin, brightness)| {
                let mut body = Map::new();
                body.insert("kelvin".into(), crate::js::num(kelvin));
                body.insert("brightness".into(), crate::js::num(brightness));
                (key, body)
            })
            .collect();
        let outcomes =
            match VerifiedController::automatic_cct_scheduled_batch(self, requests, Some(signal))
                .await
            {
                Ok(outcomes) => outcomes,
                Err(error) => return Some(Err(error)),
            };
        let mapped = outcomes
            .into_iter()
            .map(|(key, res)| {
                let outcome = res.map(|result| {
                    if result.skipped {
                        AutomaticOutcome::Skipped(
                            result.reason.as_ref().map(kebab).unwrap_or_default(),
                        )
                    } else {
                        AutomaticOutcome::Applied(
                            result.strategy.as_ref().map(kebab).unwrap_or_default(),
                        )
                    }
                });
                (key, outcome)
            })
            .collect();
        Some(Ok(mapped))
    }

    fn order_keys(&self, keys: &[String]) -> Vec<String> {
        VerifiedController::order_keys(self, keys)
    }

    fn is_cooling(&self, key: &str) -> bool {
        VerifiedController::is_cooling(self, key)
    }

    fn was_silent(&self, key: &str) -> bool {
        VerifiedController::was_silent_key(self, key)
    }
}

/// The circadian target for a time, curve and config (`calculateCurrentCCT`'s cct and percent).
pub type Calculate = Arc<
    dyn Fn(
            Timestamp,
            String,
            Arc<Config>,
        ) -> Pin<Box<dyn Future<Output = Result<CircadianTarget, String>> + Send>>
        + Send
        + Sync,
>;

/// A pending timer.
pub trait TimerHandle: Send {
    fn cancel(&self);
}

/// `setTimeout`, injectable so tests can fire timers by hand.
pub trait Timers: Send + Sync {
    fn set(&self, ms: u64, callback: Box<dyn FnOnce() + Send>) -> Box<dyn TimerHandle>;
}

/// Tokio-backed [`Timers`].
pub struct TokioTimers;

struct TokioTimer(tokio::task::AbortHandle);

impl TimerHandle for TokioTimer {
    fn cancel(&self) {
        self.0.abort();
    }
}

impl Timers for TokioTimers {
    fn set(&self, ms: u64, callback: Box<dyn FnOnce() + Send>) -> Box<dyn TimerHandle> {
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            callback();
        });
        Box::new(TokioTimer(task.abort_handle()))
    }
}

/// Everything the scheduler talks to (`CircadianSchedulerDeps`).
pub struct SchedulerDeps {
    pub controller: Arc<dyn AutomaticCct>,
    pub lights: Vec<MeshLight>,
    /// `loadConfig()`; an error (e.g. a config mid-edit) is recorded, never fatal.
    pub load_config: Arc<dyn Fn() -> Result<Option<Arc<Config>>, String> + Send + Sync>,
    pub calculate: Calculate,
    pub now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
    pub timers: Arc<dyn Timers>,
}

#[derive(Default)]
struct State {
    timer: Option<Box<dyn TimerHandle>>,
    in_flight: Option<watch::Receiver<bool>>,
    /// The in-flight run's id and abort signal.
    abort: Option<(u64, Signal)>,
    runs: u64,
    stopped: bool,
    silent_cursor: usize,
    last_summary: Option<String>,
    status: DaemonCircadianState,
}

struct Inner {
    deps: SchedulerDeps,
    state: Mutex<State>,
}

/// Runs the auto-cct loop inside the BLE daemon. Cheap to clone.
#[derive(Clone)]
pub struct CircadianScheduler {
    inner: Arc<Inner>,
}

enum RunError {
    Aborted(String),
    Failed(String),
}

impl CircadianScheduler {
    pub fn new(deps: SchedulerDeps) -> Self {
        Self {
            inner: Arc::new(Inner {
                deps,
                state: Mutex::new(State::default()),
            }),
        }
    }

    /// Schedules the first run [`FIRST_RUN_DELAY_MS`] from now.
    pub fn start(&self) {
        self.inner.state.lock().unwrap().stopped = false;
        Inner::schedule(&self.inner, FIRST_RUN_DELAY_MS);
    }

    /// Re-reads the settings now, e.g. after the dashboard changed them, and runs promptly if
    /// newly enabled.
    pub fn refresh(&self) {
        let inner = &self.inner;
        let was_enabled = {
            let state = inner.state.lock().unwrap();
            if state.stopped {
                return;
            }
            state.status.enabled
        };
        let _ = inner.read_settings();
        let (enabled, interval, in_flight) = {
            let state = inner.state.lock().unwrap();
            (
                state.status.enabled,
                state.status.interval_seconds,
                state.in_flight.is_some(),
            )
        };
        if enabled && !was_enabled {
            Inner::schedule(inner, 0);
        } else if !in_flight {
            Inner::schedule(inner, delay_ms(enabled, interval));
        }
    }

    /// Stops the loop and aborts an in-flight run, waiting for it to finish.
    pub async fn stop(&self) {
        let in_flight = {
            let mut state = self.inner.state.lock().unwrap();
            state.stopped = true;
            if let Some(timer) = state.timer.take() {
                timer.cancel();
            }
            if let Some((_, abort)) = &state.abort {
                abort.abort_with(BleError::Aborted {
                    message: "Circadian scheduler stopped".into(),
                });
            }
            state.in_flight.clone()
        };
        if let Some(mut done) = in_flight {
            let _ = done.wait_for(|done| *done).await;
        }
    }

    /// The current settings and the result of the last run.
    pub fn state(&self) -> DaemonCircadianState {
        let _ = self.inner.read_settings();
        self.inner.state.lock().unwrap().status.clone()
    }

    /// Applies the current circadian target once. Never fails: errors are recorded in the state
    /// and logged once. Joins a run that is already in flight.
    pub async fn run_once(&self) {
        Inner::run_once(&self.inner).await;
    }
}

fn delay_ms(enabled: bool, interval_seconds: f64) -> u64 {
    if enabled {
        (interval_seconds * 1000.0) as u64
    } else {
        DISABLED_POLL_MS
    }
}

impl Inner {
    fn schedule(this: &Arc<Self>, ms: u64) {
        let mut state = this.state.lock().unwrap();
        if state.stopped {
            return;
        }
        if let Some(timer) = state.timer.take() {
            timer.cancel();
        }
        let weak = Arc::downgrade(this);
        state.timer = Some(this.deps.timers.set(
            ms,
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    tokio::spawn(Inner::tick(inner));
                }
            }),
        ));
    }

    async fn tick(this: Arc<Self>) {
        this.state.lock().unwrap().timer = None;
        match this.read_settings() {
            Ok(_) => {
                if this.state.lock().unwrap().status.enabled {
                    Inner::run_once(&this).await;
                }
            }
            Err(error) => {
                // An unreadable config (e.g. mid-edit) must not crash the daemon or stop the
                // loop; keep the last settings.
                let summary = format!("Circadian run failed: {error}");
                this.state.lock().unwrap().status.last_error = Some(error);
                this.report(summary);
            }
        }
        let (enabled, interval) = {
            let state = this.state.lock().unwrap();
            (state.status.enabled, state.status.interval_seconds)
        };
        Inner::schedule(&this, delay_ms(enabled, interval));
    }

    fn read_settings(&self) -> Result<Arc<Config>, String> {
        let config = (self.deps.load_config)()?.unwrap_or_else(|| Arc::new(Config::default()));
        let settings = daemon_circadian_settings(Some(&config));
        let mut state = self.state.lock().unwrap();
        state.status.enabled = settings.is_some_and(|(enabled, _)| enabled);
        state.status.interval_seconds =
            settings.map_or(DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS, |(_, s)| s);
        state.status.curve = config
            .default_curve
            .clone()
            .unwrap_or_else(|| DEFAULT_CURVE.as_str().into());
        Ok(config)
    }

    pub async fn run_once(this: &Arc<Self>) {
        let mut done = {
            let mut state = this.state.lock().unwrap();
            match &state.in_flight {
                Some(done) => done.clone(),
                None => {
                    let (tx, rx) = watch::channel(false);
                    state.in_flight = Some(rx.clone());
                    let inner = this.clone();
                    // A task of its own, so a dropped caller cannot cancel a run half way.
                    tokio::spawn(async move {
                        inner.apply().await;
                        inner.state.lock().unwrap().in_flight = None;
                        let _ = tx.send(true);
                    });
                    rx
                }
            }
        };
        let _ = done.wait_for(|done| *done).await;
    }

    async fn apply(&self) {
        let now = (self.deps.now)();
        let abort = Signal::new();
        let run = {
            let mut state = self.state.lock().unwrap();
            state.runs += 1;
            state.abort = Some((state.runs, abort.clone()));
            state.status.running = true;
            state.runs
        };
        let outcome = self.apply_lights(now, &abort).await;
        match outcome {
            Ok(summary) => self.report(summary),
            Err(RunError::Aborted(_)) if self.state.lock().unwrap().stopped => {}
            Err(RunError::Aborted(error) | RunError::Failed(error)) => {
                let summary = format!("Circadian run failed: {error}");
                self.state.lock().unwrap().status.last_error = Some(error);
                self.report(summary);
            }
        }
        let mut state = self.state.lock().unwrap();
        state.status.running = false;
        if state.abort.as_ref().is_some_and(|(id, _)| *id == run) {
            state.abort = None;
        }
    }

    async fn apply_lights(&self, now: Timestamp, abort: &Signal) -> Result<String, RunError> {
        let config = self.read_settings().map_err(RunError::Failed)?;
        let curve = self.state.lock().unwrap().status.curve.clone();
        let target = (self.deps.calculate)(now, curve, Arc::clone(&config))
            .await
            .map_err(RunError::Failed)?;
        let settings = settings_from_config(Some(&config));
        let all_keys: Vec<String> = self.deps.lights.iter().map(|l| l.key.clone()).collect();
        let ordered_keys = self.deps.controller.order_keys(&all_keys);
        let lights_by_key: std::collections::HashMap<&str, &MeshLight> = self
            .deps
            .lights
            .iter()
            .map(|light| (light.key.as_str(), light))
            .collect();
        let raw_ordered: Vec<&MeshLight> = ordered_keys
            .iter()
            .filter_map(|key| lights_by_key.get(key.as_str()).copied())
            .collect();
        let silent_cursor = self.state.lock().unwrap().silent_cursor;
        let mut non_silent = Vec::with_capacity(raw_ordered.len());
        let mut expired_silent = Vec::new();
        let mut cooling_silent = Vec::new();
        for light in raw_ordered {
            if !self.deps.controller.was_silent(&light.key) {
                non_silent.push(light);
            } else if self.deps.controller.is_cooling(&light.key) {
                cooling_silent.push(light);
            } else {
                expired_silent.push(light);
            }
        }
        if !expired_silent.is_empty() {
            let offset = silent_cursor % expired_silent.len();
            expired_silent.rotate_left(offset);
        }
        let mut results_by_key: std::collections::HashMap<String, CircadianLightResult> =
            std::collections::HashMap::with_capacity(self.deps.lights.len());
        let mut failures = Vec::new();
        let mut any_answered = false;
        let mut reprobed_silent_failed = false;
        let mut ble_unavailable = false;

        let target_for = |light: &MeshLight| {
            let caps = capabilities(light);
            let kelvin = automatic_cct_for_device(
                target.cct,
                LightBackend::Ble,
                Some(f64::from(caps.cct_min)),
                Some(f64::from(caps.cct_max)),
                &settings,
            );
            let brightness = brightness_for_light(target.intensity, &light.key, &settings);
            (kelvin, brightness)
        };

        let mut remaining_sequential: Vec<&MeshLight> = Vec::new();
        if !non_silent.is_empty() {
            abort
                .check()
                .map_err(|error| RunError::Aborted(error.to_string()))?;
            let planned: Vec<(&MeshLight, f64, f64)> = non_silent
                .iter()
                .map(|light| {
                    let (kelvin, brightness) = target_for(light);
                    (*light, kelvin, brightness)
                })
                .collect();
            let batch_args: Vec<(String, f64, f64)> = planned
                .iter()
                .map(|(light, kelvin, brightness)| (light.key.clone(), *kelvin, *brightness))
                .collect();
            let batch_call = self
                .deps
                .controller
                .automatic_cct_batch(batch_args, abort.clone());
            let batch_result = tokio::select! {
                res = batch_call => res,
                () = abort.cancelled() => return Err(RunError::Aborted(abort.reason().to_string())),
            };
            if let Some(batch_outcome) = batch_result {
                let mut outcomes_map: std::collections::HashMap<
                    String,
                    Result<AutomaticOutcome, BleError>,
                > = match batch_outcome {
                    Ok(entries) => entries.into_iter().collect(),
                    Err(error) => {
                        if abort.is_aborted() {
                            return Err(RunError::Aborted(error.to_string()));
                        }
                        let mut fallback = std::collections::HashMap::new();
                        if let Some((first, _, _)) = planned.first() {
                            fallback.insert(first.key.clone(), Err(error));
                        }
                        fallback
                    }
                };
                for (light, kelvin, brightness) in planned {
                    if ble_unavailable {
                        results_by_key.insert(
                            light.key.clone(),
                            CircadianLightResult {
                                key: light.key.clone(),
                                kelvin,
                                brightness,
                                outcome: "skipped (ble-unavailable)".into(),
                            },
                        );
                        continue;
                    }
                    let Some(result) = outcomes_map.remove(&light.key) else {
                        continue;
                    };
                    let outcome = match result {
                        Ok(AutomaticOutcome::Skipped(reason)) => {
                            if reason != "disconnected" && reason != "manual-override" {
                                any_answered = true;
                            }
                            format!("skipped ({reason})")
                        }
                        Ok(AutomaticOutcome::Applied(strategy)) => {
                            any_answered = true;
                            strategy
                        }
                        Err(error) => {
                            if abort.is_aborted() {
                                return Err(RunError::Aborted(error.to_string()));
                            }
                            if error.is_unavailable() {
                                ble_unavailable = true;
                            }
                            failures.push(format!("{}: {error}", light.key));
                            format!("failed ({error})")
                        }
                    };
                    results_by_key.insert(
                        light.key.clone(),
                        CircadianLightResult {
                            key: light.key.clone(),
                            kelvin,
                            brightness,
                            outcome,
                        },
                    );
                }
                remaining_sequential.extend(expired_silent);
                remaining_sequential.extend(cooling_silent);
            } else {
                remaining_sequential.extend(non_silent);
                remaining_sequential.extend(expired_silent);
                remaining_sequential.extend(cooling_silent);
            }
        } else {
            remaining_sequential.extend(expired_silent);
            remaining_sequential.extend(cooling_silent);
        }

        for light in remaining_sequential {
            abort
                .check()
                .map_err(|error| RunError::Aborted(error.to_string()))?;
            let (kelvin, brightness) = target_for(light);
            if ble_unavailable {
                results_by_key.insert(
                    light.key.clone(),
                    CircadianLightResult {
                        key: light.key.clone(),
                        kelvin,
                        brightness,
                        outcome: "skipped (ble-unavailable)".into(),
                    },
                );
                continue;
            }
            if self.deps.controller.is_cooling(&light.key) {
                results_by_key.insert(
                    light.key.clone(),
                    CircadianLightResult {
                        key: light.key.clone(),
                        kelvin,
                        brightness,
                        outcome: "skipped (unreachable-cooldown)".into(),
                    },
                );
                continue;
            }
            let was_silent = self.deps.controller.was_silent(&light.key);
            if any_answered && was_silent && reprobed_silent_failed {
                results_by_key.insert(
                    light.key.clone(),
                    CircadianLightResult {
                        key: light.key.clone(),
                        kelvin,
                        brightness,
                        outcome: "skipped (unreachable-cooldown)".into(),
                    },
                );
                continue;
            }
            let call =
                self.deps
                    .controller
                    .automatic_cct(&light.key, kelvin, brightness, abort.clone());
            let result = tokio::select! {
                result = call => result,
                () = abort.cancelled() => Err(abort.reason()),
            };
            let outcome = match result {
                Ok(AutomaticOutcome::Skipped(reason)) => {
                    if reason != "disconnected" && reason != "manual-override" {
                        any_answered = true;
                    }
                    format!("skipped ({reason})")
                }
                Ok(AutomaticOutcome::Applied(strategy)) => {
                    any_answered = true;
                    strategy
                }
                Err(error) => {
                    if abort.is_aborted() {
                        return Err(RunError::Aborted(error.to_string()));
                    }
                    if error.is_unavailable() {
                        ble_unavailable = true;
                    } else if was_silent {
                        reprobed_silent_failed = true;
                    }
                    failures.push(format!("{}: {error}", light.key));
                    format!("failed ({error})")
                }
            };
            results_by_key.insert(
                light.key.clone(),
                CircadianLightResult {
                    key: light.key.clone(),
                    kelvin,
                    brightness,
                    outcome,
                },
            );
        }
        let results: Vec<CircadianLightResult> = self
            .deps
            .lights
            .iter()
            .filter_map(|light| results_by_key.remove(&light.key))
            .collect();
        let summary = format!(
            "Circadian: {}K at {}% → {}",
            number_to_string(target.cct),
            number_to_string(target.intensity),
            results
                .iter()
                .map(|light| format!("{} {}", light.key, light.outcome))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let mut state = self.state.lock().unwrap();
        if reprobed_silent_failed {
            state.silent_cursor = state.silent_cursor.wrapping_add(1);
        }
        state.status.last_run_at = Some(iso(now));
        state.status.last_target = Some(target);
        state.status.last_lights = Some(results);
        state.status.last_error = (!failures.is_empty()).then(|| failures.join("; "));
        Ok(summary)
    }

    /// Logs only when the outcome changes, so a steady target does not write a line every minute.
    fn report(&self, summary: String) {
        {
            let mut state = self.state.lock().unwrap();
            if state.last_summary.as_deref() == Some(summary.as_str()) {
                return;
            }
            state.last_summary = Some(summary.clone());
        }
        (self.deps.log)(&summary);
    }
}

/// `{ cct, intensity }` as dashboard JSON.
pub fn target_json(target: &CircadianTarget) -> serde_json::Value {
    json!({ "cct": crate::js::num(target.cct), "intensity": crate::js::num(target.intensity) })
}
