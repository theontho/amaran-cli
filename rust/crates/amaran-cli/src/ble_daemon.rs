//! `amaran-cli ble serve` (port of `ble/daemon.ts`): runs the `amaran-ble` daemon with the
//! in-daemon circadian scheduler and the circadian dashboard routes.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use amaran_ble::circadian::{CircadianContext, CircadianFactory, CircadianService};
use amaran_ble::controller::{Args, VerifiedController};
use amaran_ble::daemon::{DaemonExit, DaemonOptions, reset_message, shutdown_signal};
use amaran_ble::{BleError, Result as BleResult};
use amaran_circadian::{CurrentCctOptions, LiveDeps, ReqwestClient, calculate_current_cct};
use async_trait::async_trait;
use jiff::Timestamp;
use serde_json::Value;

use crate::circadian::{live_deps, local_tz, settings_from_config};
use crate::circadian_scheduler::{
    Calculate, CircadianScheduler, CircadianTarget, SchedulerDeps, TokioTimers,
    daemon_circadian_settings,
};
use crate::config::{Config, home_dir, load_config_shared, load_config_shared_in, save_config_in};
use crate::dashboard_settings::{SettingsDeps, update_circadian_dashboard_settings};
use crate::dashboard_status::{
    StatusDeps, get_circadian_dashboard_status, get_circadian_schedule_table,
    invalidate_service_file_cache,
};
use crate::service::{
    LAUNCHD_LABEL, Platform, Runner, SYSTEMD_SERVICE, SYSTEMD_TIMER, SystemRunner,
};

/// Loads `config.json` from the daemon's config directory as a shared `Arc<Config>`.
fn loader(dir: PathBuf) -> impl Fn() -> Result<Option<Arc<Config>>, String> + Send + Sync + Clone {
    move || load_config_shared_in(&dir).map_err(|error| error.to_string())
}

/// `calculateCurrentCCT({ time, curve }, { loadConfig: () => config })` with the live services.
pub fn live_calculate(deps: Arc<LiveDeps<ReqwestClient>>) -> Calculate {
    Arc::new(move |time: Timestamp, curve: String, config: Arc<Config>| {
        let deps = deps.clone();
        Box::pin(async move {
            let settings = settings_from_config(Some(&config));
            let options = CurrentCctOptions {
                time: Some(time),
                curve: Some(curve),
                ..CurrentCctOptions::default()
            };
            let current = calculate_current_cct(&options, &settings, deps.as_ref())
                .await
                .map_err(|error| error.to_string())?;
            Ok(CircadianTarget {
                cct: current.result.cct,
                intensity: current.percent,
            })
        })
    })
}

const SERVICE_PROBE_TTL: Duration = Duration::from_secs(5);

fn launchd_probe_cache() -> &'static Mutex<Option<(Instant, bool)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn systemd_probe_cache() -> &'static Mutex<Option<(Instant, bool)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn invalidate_service_probe_cache() {
    *launchd_probe_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    *systemd_probe_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    invalidate_service_file_cache();
}

fn launchd_loaded_uncached() -> bool {
    SystemRunner
        .run("launchctl", &["list"])
        .is_ok_and(|out| out.contains(LAUNCHD_LABEL))
}

fn launchd_loaded() -> bool {
    let now = Instant::now();
    {
        let cache = launchd_probe_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, loaded)) = *cache
            && now.duration_since(at) < SERVICE_PROBE_TTL
        {
            return loaded;
        }
    }
    let loaded = launchd_loaded_uncached();
    *launchd_probe_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((now, loaded));
    loaded
}

fn systemd_timer_active_uncached() -> bool {
    SystemRunner
        .run(
            "systemctl",
            &["--user", "is-active", "--quiet", SYSTEMD_TIMER],
        )
        .is_ok()
}

fn systemd_timer_active() -> bool {
    let now = Instant::now();
    {
        let cache = systemd_probe_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, active)) = *cache
            && now.duration_since(at) < SERVICE_PROBE_TTL
        {
            return active;
        }
    }
    let active = systemd_timer_active_uncached();
    *systemd_probe_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((now, active));
    active
}

fn systemd_log() -> Result<String, String> {
    SystemRunner.run(
        "journalctl",
        &[
            "--user",
            "-u",
            SYSTEMD_SERVICE,
            "-n",
            "200",
            "--no-pager",
            "-o",
            "cat",
        ],
    )
}

/// The daemon's circadian service: the scheduler plus the dashboard status and settings.
pub struct DaemonCircadian {
    controller: VerifiedController,
    scheduler: CircadianScheduler,
    fixture_keys: Vec<String>,
    calc: Arc<LiveDeps<ReqwestClient>>,
    /// The config directory the daemon was started with; never the default
    /// one when an explicit directory was given.
    config_dir: PathBuf,
    /// Serializes the settings read-merge-save so concurrent requests cannot
    /// overwrite each other's edits.
    settings_lock: Mutex<()>,
}

impl DaemonCircadian {
    pub fn new(context: CircadianContext) -> Self {
        let controller = context.controller.clone();
        if let Ok(Some(cfg)) = load_config_shared_in(&context.config_dir) {
            let _ = controller.set_manual_override_minutes(cfg.manual_override_minutes());
        }
        let calc = Arc::new(live_deps());
        let scheduler = CircadianScheduler::new(SchedulerDeps {
            controller: Arc::new(context.controller),
            lights: context.lights.clone(),
            load_config: Arc::new(loader(context.config_dir.clone())),
            calculate: live_calculate(calc.clone()),
            now: Arc::new(Timestamp::now),
            log: Arc::new(|line| println!("{line}")),
            timers: Arc::new(TokioTimers),
        });
        Self {
            controller,
            scheduler,
            fixture_keys: context.lights.into_iter().map(|light| light.key).collect(),
            calc,
            config_dir: context.config_dir,
            settings_lock: Mutex::new(()),
        }
    }

    pub fn scheduler(&self) -> &CircadianScheduler {
        &self.scheduler
    }
}

#[async_trait]
impl CircadianService for DaemonCircadian {
    async fn status(&self) -> BleResult<Value> {
        let scheduler = self.scheduler.clone();
        let daemon_state = move || scheduler.state();
        let load = loader(self.config_dir.clone());
        let deps = StatusDeps {
            home: home_dir(),
            now: Timestamp::now(),
            tz: local_tz(),
            platform: Platform::current(),
            load_config: &load,
            is_service_loaded: &launchd_loaded,
            is_systemd_timer_active: &systemd_timer_active,
            read_systemd_log: &systemd_log,
            daemon_circadian: Some(&daemon_state),
        };
        get_circadian_dashboard_status(&deps, self.calc.as_ref())
            .await
            .map_err(BleError::msg)
    }

    async fn schedule_table(
        &self,
        query: &std::collections::BTreeMap<String, String>,
    ) -> BleResult<Value> {
        let scheduler = self.scheduler.clone();
        let daemon_state = move || scheduler.state();
        let load = loader(self.config_dir.clone());
        let deps = StatusDeps {
            home: home_dir(),
            now: Timestamp::now(),
            tz: local_tz(),
            platform: Platform::current(),
            load_config: &load,
            is_service_loaded: &launchd_loaded,
            is_systemd_timer_active: &systemd_timer_active,
            read_systemd_log: &systemd_log,
            daemon_circadian: Some(&daemon_state),
        };
        get_circadian_schedule_table(&deps, self.calc.as_ref(), query)
            .await
            .map_err(BleError::msg)
    }

    async fn update_settings(&self, body: Args) -> BleResult<Value> {
        let _settings = self
            .settings_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = loader(self.config_dir.clone())().map_err(BleError::msg)?;
        let load_current = move || current.as_deref().cloned();
        let dir = self.config_dir.clone();
        let mut save = |config: Config| save_config_in(&dir, &config).map_err(|e| e.to_string());
        let launchctl = |args: &[String]| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            SystemRunner.run("launchctl", &args).map(|_| ())
        };
        let systemctl = |args: &[String]| {
            let mut all = vec!["--user"];
            all.extend(args.iter().map(String::as_str));
            SystemRunner.run("systemctl", &all).map(|_| ())
        };
        let platform = if cfg!(target_os = "linux") {
            Some(Platform::Systemd)
        } else if cfg!(target_os = "macos") {
            Some(Platform::Launchd)
        } else {
            None
        };
        let mut deps = SettingsDeps {
            home: home_dir(),
            platform,
            load_config: &load_current,
            save_config: &mut save,
            run_launchctl: &launchctl,
            is_service_loaded: &launchd_loaded_uncached,
            run_systemctl: &systemctl,
            is_systemd_timer_active: &systemd_timer_active_uncached,
            fixture_keys: Some(self.fixture_keys.clone()),
        };
        // Sync the runtime default from whatever was saved, even when a later
        // service update (e.g. daemon-reload) fails; that error is still returned.
        let result = update_circadian_dashboard_settings(&Value::Object(body), &mut deps)
            .map_err(BleError::msg);
        invalidate_service_probe_cache();
        if let Ok(Some(cfg)) = load_config_shared_in(&self.config_dir) {
            let _ = self
                .controller
                .set_manual_override_minutes(cfg.manual_override_minutes());
        }
        result?;
        // The daemon's cache wrapper refreshes the scheduler and re-reads the status.
        Ok(Value::Null)
    }

    fn supports_tick(&self) -> bool {
        true
    }

    async fn tick(&self) -> BleResult<Value> {
        let config =
            load_config_shared_in(&self.config_dir).map_err(|e| BleError::msg(e.to_string()))?;
        if !daemon_circadian_settings(config.as_deref()).is_some_and(|(enabled, _)| enabled) {
            return Err(BleError::msg(
                "In-daemon circadian scheduler is not enabled; switch circadian runner to daemon first",
            ));
        }
        CircadianScheduler::run_once(&self.scheduler).await;
        Ok(Value::Null)
    }

    fn start(&self) {
        self.scheduler.start();
    }

    fn refresh(&self) {
        self.scheduler.refresh();
    }

    async fn stop(&self) {
        self.scheduler.stop().await;
    }
}

/// The factory `DaemonOptions::circadian` takes.
pub fn circadian_factory() -> CircadianFactory {
    Box::new(|context| Arc::new(DaemonCircadian::new(context)) as Arc<dyn CircadianService>)
}

fn line_prefix() -> String {
    if crate::console::timestamps_enabled() {
        crate::console::timestamp_prefix()
    } else {
        String::new()
    }
}

/// `serveBle(port, debug)`. Returns the process exit code: 0 after SIGINT/SIGTERM, 1 when the
/// native Bluetooth stack is stuck so the service manager restarts the daemon (and the adapter).
pub async fn serve(port: u16, debug: bool, dashboard_dir: Option<PathBuf>) -> anyhow::Result<i32> {
    amaran_ble::console::set_line_prefix(line_prefix);
    let mesh = amaran_ble::daemon::mesh_directory(&crate::config::config_dir())
        .join(amaran_mesh::storage::MESH_FILE);
    if !mesh.exists() {
        // Node's `readFileSync` error, as the TypeScript daemon reports it.
        anyhow::bail!(
            "ENOENT: no such file or directory, open '{}'",
            mesh.display()
        );
    }
    if crate::console::timestamps_enabled() {
        crate::service_log::rotate_default_ble_service_logs();
    }
    let log_rotator = crate::console::timestamps_enabled().then(|| {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
            interval.tick().await;
            loop {
                interval.tick().await;
                crate::service_log::rotate_default_ble_service_logs();
            }
        })
    });
    let api_key = std::env::var("AMARAN_BLE_API_KEY")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            load_config_shared()
                .ok()
                .flatten()
                .and_then(|cfg| cfg.ble_api_key.clone())
                .filter(|value| !value.is_empty())
        });
    let options = DaemonOptions {
        port,
        debug,
        api_key,
        dashboard_dir,
        circadian: Some(circadian_factory()),
        ..DaemonOptions::default()
    };
    let exit = amaran_ble::daemon::run(options, shutdown_signal(), |address| {
        println!("BLE API listening at http://{address}");
    })
    .await
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    if let Some(task) = log_rotator {
        task.abort();
    }
    Ok(match exit {
        DaemonExit::Stopped => 0,
        DaemonExit::ResetRequired(error) => {
            // Reserved mesh sequence blocks are already durable; never replay queued work
            // after a native reset.
            eprintln!("{}", reset_message(&error));
            1
        }
    })
}
