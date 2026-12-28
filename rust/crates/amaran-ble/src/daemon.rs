//! Daemon startup and shutdown (port of `daemon.ts`).

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::serve::ListenerExt;

use amaran_mesh::crypto::MeshCrypto;
use amaran_mesh::storage::{MESH_FILE, SequenceStore, atomic_json, load_mesh_config};

use crate::backend::BleAdapter;
use crate::circadian::{CachedCircadian, CircadianContext, CircadianFactory, CircadianService};
use crate::controller::VerifiedController;
use crate::dashboard::{DashboardStore, LuxSettings};
use crate::error::{BleError, Result};
use crate::library::LocalLibrary;
use crate::link::MeshLink;
use crate::server::{BleServer, ServerOptions};
use crate::transport::MeshTransport;

pub const DEFAULT_PORT: u16 = 2708;
pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const CONFIG_DIR_ENV: &str = "AMARAN_CLI_CONFIG_DIR";

fn nonempty_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The app config directory, as `getConfigDir()` in `src/config.ts` resolves it.
pub fn default_config_dir() -> PathBuf {
    if let Some(dir) = nonempty_env(CONFIG_DIR_ENV) {
        return dir;
    }
    let home = nonempty_env("HOME").unwrap_or_else(|| PathBuf::from("."));
    if cfg!(target_os = "macos") {
        return home.join("Library/Application Support/amaran-cli");
    }
    if cfg!(windows) {
        let appdata = nonempty_env("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"));
        return appdata.join("amaran-cli");
    }
    let config = nonempty_env("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    config.join("amaran-cli")
}

/// The BLE state directory (`<config>/ble`).
pub fn mesh_directory(config_dir: &Path) -> PathBuf {
    config_dir.join("ble")
}

/// Reads `maxLux`/`maxLuxByModel` from `<config_dir>/config.json`, falling
/// back to the legacy `~/.amaran-cli.json` only when `allow_legacy` is set
/// (the TypeScript CLI does so only without `AMARAN_CLI_CONFIG_DIR`).
pub fn load_lux_settings(config_dir: &Path, allow_legacy: bool) -> Result<LuxSettings> {
    let mut path = config_dir.join("config.json");
    if !path.exists()
        && allow_legacy
        && let Some(home) = nonempty_env("HOME")
    {
        path = home.join(".amaran-cli.json");
    }
    if !path.exists() {
        return Ok(LuxSettings::default());
    }
    let text = std::fs::read_to_string(&path)?;
    serde_json::from_str(&text).map_err(|error| {
        BleError::msg(format!(
            "Failed to load config from {}: {error}",
            path.display()
        ))
    })
}

pub struct DaemonOptions {
    /// App config directory; mesh state lives in its `ble/` subdirectory.
    /// `None` uses [`default_config_dir`].
    pub config_dir: Option<PathBuf>,
    pub port: u16,
    pub host: String,
    pub debug: bool,
    /// Optional bearer key for API routes. The TypeScript daemon accepted
    /// the CLI's key without checking it; keep `None` for parity.
    pub api_key: Option<String>,
    /// Lux calibration; `None` reads it from the app config.
    pub lux: Option<LuxSettings>,
    /// Circadian scheduler and dashboard data; `None` leaves the circadian
    /// routes unavailable.
    pub circadian: Option<CircadianFactory>,
    /// Bluetooth stack; `None` uses btleplug (when built with the feature).
    pub adapter: Option<Arc<dyn BleAdapter>>,
    /// Background dashboard readback (on in the TypeScript daemon).
    pub monitor: bool,
    /// Optional directory containing static dashboard files (overrides `AMARAN_DASHBOARD_DIR`).
    pub dashboard_dir: Option<PathBuf>,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            config_dir: None,
            port: DEFAULT_PORT,
            host: DEFAULT_HOST.into(),
            debug: false,
            api_key: None,
            lux: None,
            circadian: None,
            adapter: None,
            monitor: true,
            dashboard_dir: None,
        }
    }
}

/// Why [`run`] returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonExit {
    /// Graceful shutdown was requested.
    Stopped,
    /// The native Bluetooth stack is stuck; the service manager must restart
    /// the daemon (and reset the adapter). Carries the last error.
    ResetRequired(String),
}

pub fn default_adapter() -> Result<Arc<dyn BleAdapter>> {
    #[cfg(feature = "btleplug")]
    {
        Ok(Arc::new(crate::btle::BtleplugAdapter::new()))
    }
    #[cfg(not(feature = "btleplug"))]
    {
        Err(BleError::msg(
            "This build has no Bluetooth backend (enable the btleplug feature)",
        ))
    }
}

/// Resolves on SIGINT or SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

/// Runs the daemon until SIGINT/SIGTERM. Returns an error when the native
/// Bluetooth stack is stuck so the service manager restarts the process
/// (the TypeScript daemon exits with status 1).
pub async fn serve(options: DaemonOptions) -> Result<()> {
    match run(options, shutdown_signal(), |address| {
        println!("BLE API listening at http://{address}");
    })
    .await?
    {
        DaemonExit::Stopped => Ok(()),
        DaemonExit::ResetRequired(error) => Err(BleError::msg(reset_message(&error))),
    }
}

/// The line the TypeScript daemon logs before exiting for adapter recovery.
pub fn reset_message(error: &str) -> String {
    format!("BLE native transport is stuck; exiting for supervised adapter recovery: {error}")
}

/// Runs the daemon until `shutdown` resolves or the transport requires a
/// native reset. `listening` is called with the bound address.
pub async fn run(
    options: DaemonOptions,
    shutdown: impl Future<Output = ()> + Send + 'static,
    listening: impl FnOnce(SocketAddr),
) -> Result<DaemonExit> {
    let explicit_dir = options.config_dir.is_some() || nonempty_env(CONFIG_DIR_ENV).is_some();
    let config_dir = options
        .config_dir
        .clone()
        .unwrap_or_else(default_config_dir);
    let directory = mesh_directory(&config_dir);
    let config = load_mesh_config(&directory)?;
    let lux = match options.lux {
        Some(lux) => lux,
        None => load_lux_settings(&config_dir, !explicit_dir)?,
    };
    let crypto = MeshCrypto::new(&config.net_key, &config.app_key)?;
    let sequence = Arc::new(Mutex::new(SequenceStore::open(
        &directory,
        &crate::transport::hex(crypto.network_id()),
        config.source,
    )?));
    let close_sequence = |sequence: &Arc<Mutex<SequenceStore>>| {
        if let Err(error) = sequence.lock().unwrap().close() {
            eprintln!("Unable to close BLE sequence state: {error}");
        }
    };
    let started = async {
        let adapter = match options.adapter {
            Some(adapter) => adapter,
            None => default_adapter()?,
        };
        let shared = crate::shared_config(config.clone());
        let link = MeshTransport::new(shared.clone(), sequence.clone(), adapter, options.debug)?;
        let link: Arc<dyn MeshLink> = Arc::new(link);
        let library = Arc::new(LocalLibrary::open(&directory)?);
        let keys: Vec<String> = config
            .lights
            .iter()
            .map(|light| light.key.clone())
            .collect();
        let dashboard = Arc::new(DashboardStore::new(Some(&directory), &keys)?);
        let controller = VerifiedController::new(shared, link.clone(), Some(library.clone()));
        let circadian: Option<Arc<dyn CircadianService>> = options.circadian.map(|factory| {
            let service = factory(CircadianContext {
                controller: controller.clone(),
                lights: config.lights.clone(),
                config_dir: config_dir.clone(),
            });
            Arc::new(CachedCircadian::new(service)) as Arc<dyn CircadianService>
        });
        let mesh_file = directory.join(MESH_FILE);
        let server = BleServer::new(
            controller.clone(),
            library,
            ServerOptions {
                persist_mesh: Some(Arc::new(move |value| Ok(atomic_json(&mesh_file, value)?))),
                dashboard: Some(dashboard),
                lux,
                circadian: circadian.clone(),
                monitor: options.monitor,
                api_key: options.api_key,
                dashboard_dir: options.dashboard_dir,
            },
        )?;
        Ok::<_, BleError>((link, controller, circadian, server))
    }
    .await;
    let (link, controller, circadian, server) = match started {
        Ok(parts) => parts,
        Err(error) => {
            close_sequence(&sequence);
            return Err(error);
        }
    };
    let listener = match tokio::net::TcpListener::bind((options.host.as_str(), options.port)).await
    {
        Ok(listener) => listener,
        Err(error) => {
            controller.stop().await;
            close_sequence(&sequence);
            return Err(error.into());
        }
    };
    listening(listener.local_addr()?);
    let listener = listener.tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    server.start_monitoring();
    if let Some(circadian) = &circadian {
        circadian.start();
    }
    let (exit_tx, mut exit_rx) = tokio::sync::watch::channel(None::<DaemonExit>);
    let recovery = {
        let link = link.clone();
        let exit_tx = exit_tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                if let Some(status) = link
                    .connection_status()
                    .filter(|status| status.reset_required)
                {
                    let error = status.last_error.unwrap_or_default();
                    let _ = exit_tx.send(Some(DaemonExit::ResetRequired(error)));
                    break;
                }
            }
        })
    };
    let shutdown_task = tokio::spawn(async move {
        shutdown.await;
        let _ = exit_tx.send_if_modified(|exit| {
            if exit.is_none() {
                *exit = Some(DaemonExit::Stopped);
                true
            } else {
                false
            }
        });
    });
    let graceful = {
        let mut exit_rx = exit_rx.clone();
        let server = server.clone();
        async move {
            let _ = exit_rx.wait_for(Option::is_some).await;
            server.stop_monitoring();
        }
    };
    let drain_limit = {
        let mut exit_rx = exit_rx.clone();
        async move {
            let _ = exit_rx.wait_for(Option::is_some).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    };
    // In-flight requests get five seconds to finish after shutdown begins.
    let served = tokio::select! {
        served = axum::serve(listener, server.router()).with_graceful_shutdown(graceful).into_future() => served,
        () = drain_limit => Ok(()),
    };
    recovery.abort();
    shutdown_task.abort();
    let exit = exit_rx
        .borrow_and_update()
        .clone()
        .unwrap_or(DaemonExit::Stopped);
    if let Some(circadian) = &circadian {
        circadian.stop().await;
    }
    server.stop_monitoring();
    if matches!(exit, DaemonExit::ResetRequired(_)) {
        // Reserved sequence blocks are already durable; never replay queued
        // work or wait on a native stack that is stuck. The caller reports it
        // (see [`reset_message`]) and exits non-zero.
        close_sequence(&sequence);
        return Ok(exit);
    }
    server.stop_programs().await;
    controller.stop().await;
    close_sequence(&sequence);
    served?;
    Ok(exit)
}
