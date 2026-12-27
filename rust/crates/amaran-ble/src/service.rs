//! Background service management for the BLE daemon: macOS `launchd` LaunchAgent
//! and Linux `systemd --user` service.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use crate::error::{BleError, Result};

const DEFAULT_WAIT_READY_TIMEOUT_MS: u64 = 75_000;
const HEALTH_WAIT_CHUNK_MS: u64 = 15_000;
const INITIAL_RETRY_DELAY_MS: u64 = 50;
const MAX_RETRY_DELAY_MS: u64 = 500;

pub const LABEL: &str = "com.amaran-cli.ble";
pub const SYSTEMD_UNIT: &str = "amaran-ble.service";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Install,
    Start,
    Stop,
    Status,
    Uninstall,
}

impl ServiceAction {
    pub fn parse(action: &str) -> Result<Self> {
        match action {
            "install" => Ok(Self::Install),
            "start" => Ok(Self::Start),
            "stop" => Ok(Self::Stop),
            "status" => Ok(Self::Status),
            "uninstall" => Ok(Self::Uninstall),
            _ => Err(BleError::msg(
                "Service action must be install, start, stop, status or uninstall",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServicePlatform {
    Launchd,
    Systemd,
}

impl ServicePlatform {
    pub fn current() -> Result<Self> {
        if cfg!(target_os = "macos") {
            Ok(Self::Launchd)
        } else if cfg!(target_os = "linux") {
            Ok(Self::Systemd)
        } else {
            Err(BleError::msg(
                "BLE service management is supported on macOS (launchd) and Linux (systemd)",
            ))
        }
    }
}

/// Abstracts `launchctl` / `systemctl` execution so service management is unit-testable.
pub trait ServiceRunner: Send + Sync {
    /// Runs a command inheriting stdio (or capturing in tests) and fails on non-zero exit.
    fn run_ok(&self, program: &str, args: &[&str]) -> Result<()>;
    /// Runs a command quietly and returns whether it exited with status 0.
    fn run_success(&self, program: &str, args: &[&str]) -> Result<bool>;
}

pub struct SystemServiceRunner;

impl ServiceRunner for SystemServiceRunner {
    fn run_ok(&self, program: &str, args: &[&str]) -> Result<()> {
        let status = Command::new(program).args(args).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(BleError::msg(format!(
                "{program} {} failed: {status}",
                args.join(" ")
            )))
        }
    }

    fn run_success(&self, program: &str, args: &[&str]) -> Result<bool> {
        Ok(Command::new(program).args(args).output()?.status.success())
    }
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn systemd_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=@".contains(&b))
    {
        value.to_owned()
    } else {
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        format!("\"{escaped}\"")
    }
}

/// The macOS LaunchAgent property list that runs `program` (e.g. `[exe, "ble", "serve"]`).
pub fn launch_agent_plist(program: &[String], config_dir: &Path, logs: &Path) -> String {
    let arguments: String = program
        .iter()
        .map(|argument| format!("<string>{}</string>", xml(argument)))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array>{arguments}</array>
<key>EnvironmentVariables</key><dict><key>AMARAN_CLI_CONFIG_DIR</key><string>{}</string></dict>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ThrottleInterval</key><integer>10</integer>
<key>StandardOutPath</key><string>{}</string>
<key>StandardErrorPath</key><string>{}</string>
</dict></plist>
"#,
        xml(&config_dir.to_string_lossy()),
        xml(&logs.join("ble.log").to_string_lossy()),
        xml(&logs.join("ble-error.log").to_string_lossy()),
    )
}

/// The Linux user `systemd` unit file that runs `program` against BlueZ over D-Bus.
pub fn systemd_unit(program: &[String], config_dir: &Path) -> String {
    let exec_start = program
        .iter()
        .map(|arg| systemd_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let env_value = systemd_quote(&format!("AMARAN_CLI_CONFIG_DIR={}", config_dir.display()));
    format!(
        "[Unit]\n\
         Description=Amaran direct Bluetooth Mesh daemon\n\
         After=bluetooth.target network-online.target\n\
         Wants=bluetooth.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Environment={env_value}\n\
         Restart=on-failure\n\
         RestartSec=10\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

pub fn systemd_unit_path(home: &Path, xdg_config_home: Option<&Path>) -> PathBuf {
    let base = xdg_config_home
        .filter(|dir| !dir.as_os_str().is_empty())
        .map_or_else(|| home.join(".config"), Path::to_path_buf);
    base.join("systemd").join("user").join(SYSTEMD_UNIT)
}

fn split_bytes_once<'a>(haystack: &'a [u8], needle: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|pos| (&haystack[..pos], &haystack[pos + needle.len()..]))
}

fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = raw;
    loop {
        let (size_line, after_size) = split_bytes_once(rest, b"\r\n")
            .ok_or_else(|| BleError::msg("Malformed chunked health response"))?;
        let size_str = std::str::from_utf8(size_line)
            .map_err(|_| BleError::msg("Invalid chunk size in health response"))?;
        let size_hex = size_str.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| BleError::msg("Invalid chunk size in health response"))?;
        if size == 0 {
            break;
        }
        if after_size.len() < size + 2 || &after_size[size..size + 2] != b"\r\n" {
            return Err(BleError::msg("Truncated chunked health response"));
        }
        out.extend_from_slice(&after_size[..size]);
        rest = &after_size[size + 2..];
    }
    Ok(out)
}

/// Fetches `GET /health` from a daemon on loopback.
pub async fn fetch_health(port: u16, timeout_ms: u64) -> Result<Value> {
    fetch_health_wait(port, None, timeout_ms).await
}

/// Fetches `GET /health` (optionally with `?wait=<ms>`) from a daemon on loopback.
pub async fn fetch_health_wait(port: u16, wait_ms: Option<u64>, timeout_ms: u64) -> Result<Value> {
    let path = match wait_ms {
        Some(ms) => format!("/health?wait={ms}"),
        None => "/health".to_owned(),
    };
    let req_bytes = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    let request = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        stream.write_all(req_bytes.as_bytes()).await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        Ok::<_, BleError>(response)
    };
    let response = tokio::time::timeout(Duration::from_millis(timeout_ms), request)
        .await
        .map_err(|_| BleError::msg("Health request timed out"))??;
    let (head_bytes, body_bytes) = split_bytes_once(&response, b"\r\n\r\n")
        .ok_or_else(|| BleError::msg("Malformed health response"))?;
    let head = String::from_utf8_lossy(head_bytes);
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(BleError::msg("BLE daemon is not ready"));
    }
    let is_chunked = head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    if is_chunked {
        let decoded = decode_chunked_body(body_bytes)?;
        Ok(serde_json::from_slice(&decoded)?)
    } else {
        Ok(serde_json::from_slice(body_bytes)?)
    }
}

/// Waits for a loopback BLE daemon to become ready using event-driven `GET /health?wait=<ms>`.
///
/// Retries connection errors (e.g. `ECONNREFUSED` before the daemon binds its socket) and
/// legacy daemons that ignore `?wait=` using bounded exponential backoff.
pub async fn wait_for_daemon_ready(port: u16, timeout_ms: u64, hint: &str) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let mut retry_delay_ms = INITIAL_RETRY_DELAY_MS;
    let mut last_error = BleError::msg("BLE daemon is not ready");

    while Instant::now() < deadline {
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        if remaining_ms == 0 {
            break;
        }
        let chunk_wait_ms = remaining_ms.clamp(1, HEALTH_WAIT_CHUNK_MS);
        let http_timeout_ms = remaining_ms.min(chunk_wait_ms + 5_000);
        let req_start = Instant::now();
        let mut should_backoff = true;

        match fetch_health_wait(port, Some(chunk_wait_ms), http_timeout_ms).await {
            Ok(health)
                if Instant::now() <= deadline
                    && health["connected"] == Value::Bool(true)
                    && health["features"]["verifiedCommands"] == Value::Bool(true) =>
            {
                return Ok(health);
            }
            Ok(health)
                if health["connected"] == Value::Bool(true)
                    && health["features"]["verifiedCommands"] == Value::Bool(true) =>
            {
                last_error = BleError::msg("Health request timed out");
                break;
            }
            Ok(_) => {
                last_error = BleError::msg("BLE daemon is not ready");
                if req_start.elapsed() >= Duration::from_millis(chunk_wait_ms.min(250)) {
                    should_backoff = false;
                    retry_delay_ms = INITIAL_RETRY_DELAY_MS;
                }
            }
            Err(failure) => {
                last_error = failure;
            }
        }

        if should_backoff {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(retry_delay_ms).min(remaining)).await;
            retry_delay_ms = (retry_delay_ms * 2).min(MAX_RETRY_DELAY_MS);
        }
    }

    Err(BleError::msg(format!(
        "BLE service did not become ready: {last_error}. {hint}"
    )))
}

fn write_private_new(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(path)?, contents)?;
    Ok(())
}

/// Environment paths and identity needed to install or manage a user BLE service.
pub struct ServiceContext<'a> {
    pub platform: ServicePlatform,
    pub config_dir: &'a Path,
    pub home: &'a Path,
    pub xdg_config_home: Option<&'a Path>,
    pub uid: Option<&'a str>,
}

/// Applies the platform service operation without waiting for the HTTP readiness probe.
pub fn apply_service_action(
    ctx: &ServiceContext<'_>,
    action: ServiceAction,
    program: &[String],
    runner: &dyn ServiceRunner,
) -> Result<bool> {
    let config_dir = ctx.config_dir;
    let home = ctx.home;
    match ctx.platform {
        ServicePlatform::Launchd => {
            let uid = ctx
                .uid
                .ok_or_else(|| BleError::msg("Unable to determine the user ID"))?;
            let domain = format!("gui/{uid}");
            let target = format!("{domain}/{LABEL}");
            let filename = home
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist"));
            let filename_text = filename.to_string_lossy().into_owned();
            match action {
                ServiceAction::Install => {
                    if filename.exists() {
                        return Err(BleError::msg(format!(
                            "BLE LaunchAgent already exists: {filename_text}. Use ble service start."
                        )));
                    }
                    let logs = home.join("Library/Logs/amaran-cli");
                    let mut builder = std::fs::DirBuilder::new();
                    builder.recursive(true);
                    #[cfg(unix)]
                    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
                    builder.create(&logs)?;
                    write_private_new(
                        &filename,
                        launch_agent_plist(program, config_dir, &logs).as_bytes(),
                    )?;
                    runner.run_ok("launchctl", &["bootstrap", &domain, &filename_text])?;
                    Ok(true)
                }
                ServiceAction::Start => {
                    if !filename.exists() {
                        return Err(BleError::msg("BLE service is not installed"));
                    }
                    if runner.run_success("launchctl", &["print", &target])? {
                        runner.run_ok("launchctl", &["kickstart", &target])?;
                    } else {
                        runner.run_ok("launchctl", &["bootstrap", &domain, &filename_text])?;
                    }
                    Ok(true)
                }
                ServiceAction::Stop => {
                    runner.run_ok("launchctl", &["bootout", &target])?;
                    Ok(false)
                }
                ServiceAction::Status => {
                    runner.run_ok("launchctl", &["print", &target])?;
                    Ok(false)
                }
                ServiceAction::Uninstall => {
                    let _ = runner.run_success("launchctl", &["bootout", &target]);
                    if filename.exists() {
                        std::fs::remove_file(&filename)?;
                    }
                    println!("BLE service uninstalled.");
                    Ok(false)
                }
            }
        }
        ServicePlatform::Systemd => {
            let unit_path = systemd_unit_path(home, ctx.xdg_config_home);
            match action {
                ServiceAction::Install => {
                    if unit_path.exists() {
                        return Err(BleError::msg(format!(
                            "BLE systemd unit already exists: {}. Use ble service start.",
                            unit_path.display()
                        )));
                    }
                    write_private_new(&unit_path, systemd_unit(program, config_dir).as_bytes())?;
                    runner.run_ok("systemctl", &["--user", "daemon-reload"])?;
                    runner.run_ok("systemctl", &["--user", "enable", "--now", SYSTEMD_UNIT])?;
                    Ok(true)
                }
                ServiceAction::Start => {
                    if !unit_path.exists() {
                        return Err(BleError::msg("BLE service is not installed"));
                    }
                    runner.run_ok("systemctl", &["--user", "start", SYSTEMD_UNIT])?;
                    Ok(true)
                }
                ServiceAction::Stop => {
                    runner.run_ok("systemctl", &["--user", "stop", SYSTEMD_UNIT])?;
                    Ok(false)
                }
                ServiceAction::Status => {
                    runner.run_ok(
                        "systemctl",
                        &["--user", "status", "--no-pager", SYSTEMD_UNIT],
                    )?;
                    Ok(false)
                }
                ServiceAction::Uninstall => {
                    let _ = runner
                        .run_success("systemctl", &["--user", "disable", "--now", SYSTEMD_UNIT]);
                    if unit_path.exists() {
                        std::fs::remove_file(&unit_path)?;
                    }
                    let _ = runner.run_success("systemctl", &["--user", "daemon-reload"]);
                    println!("BLE service uninstalled.");
                    Ok(false)
                }
            }
        }
    }
}

/// Installs, starts, stops, uninstalls or prints the BLE daemon service
/// (`launchd` on macOS, `systemd --user` on Linux).
pub async fn manage_service(
    action: ServiceAction,
    program: &[String],
    config_dir: &Path,
) -> Result<()> {
    let platform = ServicePlatform::current()?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| BleError::msg("HOME is not set"))?;
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let uid = if platform == ServicePlatform::Launchd {
        let out = String::from_utf8(Command::new("id").arg("-u").output()?.stdout)
            .map_err(|_| BleError::msg("Unable to determine the user ID"))?;
        Some(out.trim().to_owned())
    } else {
        None
    };
    let ctx = ServiceContext {
        platform,
        config_dir,
        home: &home,
        xdg_config_home: xdg_config_home.as_deref(),
        uid: uid.as_deref(),
    };
    let should_wait = apply_service_action(&ctx, action, program, &SystemServiceRunner)?;
    if !should_wait {
        return Ok(());
    }
    let hint = match platform {
        ServicePlatform::Launchd => "Inspect ~/Library/Logs/amaran-cli/ble-error.log",
        ServicePlatform::Systemd => "Inspect `journalctl --user -u amaran-ble.service`",
    };
    let health = wait_for_daemon_ready(
        crate::daemon::DEFAULT_PORT,
        DEFAULT_WAIT_READY_TIMEOUT_MS,
        hint,
    )
    .await?;
    let count = health["lights"].as_array().map_or(0, Vec::len);
    println!("BLE service is running with verified control for {count} fixtures.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        success: bool,
    }

    impl ServiceRunner for FakeRunner {
        fn run_ok(&self, program: &str, args: &[&str]) -> Result<()> {
            self.calls.lock().unwrap().push((
                program.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            ));
            Ok(())
        }

        fn run_success(&self, program: &str, args: &[&str]) -> Result<bool> {
            self.calls.lock().unwrap().push((
                program.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            ));
            Ok(self.success)
        }
    }

    #[test]
    fn systemd_unit_quotes_paths_and_sets_config_dir() {
        let program = vec![
            "/opt/my bin/amaran-cli".into(),
            "ble".into(),
            "serve".into(),
            "--service-mode".into(),
        ];
        let unit = systemd_unit(&program, Path::new("/home/pi/.config/amaran-cli"));
        assert!(unit.contains("ExecStart=\"/opt/my bin/amaran-cli\" ble serve --service-mode"));
        assert!(unit.contains("Environment=AMARAN_CLI_CONFIG_DIR=/home/pi/.config/amaran-cli"));
        assert!(unit.contains("After=bluetooth.target network-online.target"));
        assert!(unit.contains("Restart=on-failure"));
    }

    #[test]
    fn systemd_lifecycle_install_start_stop_status_uninstall() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config_dir = home.join("cfg");
        let program = vec![
            "/usr/local/bin/amaran-cli".into(),
            "ble".into(),
            "serve".into(),
        ];
        let runner = FakeRunner {
            calls: Mutex::new(Vec::new()),
            success: true,
        };

        let ctx = ServiceContext {
            platform: ServicePlatform::Systemd,
            config_dir: &config_dir,
            home,
            xdg_config_home: None,
            uid: None,
        };

        assert!(apply_service_action(&ctx, ServiceAction::Install, &program, &runner).unwrap());
        let unit_file = systemd_unit_path(home, None);
        assert!(unit_file.is_file());
        // Duplicate install fails cleanly.
        assert!(apply_service_action(&ctx, ServiceAction::Install, &program, &runner).is_err());
        assert!(apply_service_action(&ctx, ServiceAction::Start, &program, &runner).unwrap());
        assert!(!apply_service_action(&ctx, ServiceAction::Status, &program, &runner).unwrap());
        assert!(!apply_service_action(&ctx, ServiceAction::Stop, &program, &runner).unwrap());
        assert!(!apply_service_action(&ctx, ServiceAction::Uninstall, &program, &runner).unwrap());
        assert!(!unit_file.exists());
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0].0, "systemctl");
        assert_eq!(calls[0].1, vec!["--user", "daemon-reload"]);
        assert_eq!(calls[1].1, vec!["--user", "enable", "--now", SYSTEMD_UNIT]);
    }

    #[tokio::test]
    async fn wait_for_daemon_ready_uses_health_wait_in_single_request_and_decodes_chunked() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ready = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let requests = Arc::new(AtomicUsize::new(0));
        let saw_wait = Arc::new(AtomicBool::new(false));

        let ready_flip = ready.clone();
        let notify_flip = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            ready_flip.store(true, Ordering::SeqCst);
            notify_flip.notify_waiters();
        });

        let ready_srv = ready.clone();
        let notify_srv = notify.clone();
        let req_srv = requests.clone();
        let wait_srv = saw_wait.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let ready = ready_srv.clone();
                let notify = notify_srv.clone();
                let reqs = req_srv.clone();
                let saw_wait = wait_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    reqs.fetch_add(1, Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("/health?wait=") {
                        saw_wait.store(true, Ordering::SeqCst);
                        if !ready.load(Ordering::SeqCst) {
                            let _ = tokio::time::timeout(Duration::from_secs(5), notify.notified())
                                .await;
                        }
                    }
                    let body = serde_json::json!({
                        "ok": true,
                        "connected": ready.load(Ordering::SeqCst),
                        "features": { "verifiedCommands": true },
                        "lights": [{ "key": "desk" }]
                    })
                    .to_string();
                    // Respond with Transfer-Encoding: chunked to verify chunked decoding too.
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let t0 = Instant::now();
        let health = wait_for_daemon_ready(port, 5_000, "test hint")
            .await
            .unwrap();
        assert_eq!(health["connected"], Value::Bool(true));
        assert!(saw_wait.load(Ordering::SeqCst));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(t0.elapsed() < Duration::from_millis(800));
        server.abort();
    }

    #[tokio::test]
    async fn wait_for_daemon_ready_retries_initial_connection_refused() {
        use tokio::net::TcpListener;

        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let body = r#"{"ok":true,"connected":true,"features":{"verifiedCommands":true},"lights":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let t0 = Instant::now();
        let health = wait_for_daemon_ready(port, 5_000, "test hint")
            .await
            .unwrap();
        assert_eq!(health["connected"], Value::Bool(true));
        assert!(t0.elapsed() < Duration::from_secs(1));
        let _ = server.await;
    }

    #[tokio::test]
    async fn wait_for_daemon_ready_backs_off_for_legacy_daemon_ignoring_wait() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(AtomicUsize::new(0));
        let req_srv = requests.clone();

        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let reqs = req_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                    let n = reqs.fetch_add(1, Ordering::SeqCst) + 1;
                    let connected = n >= 3;
                    let body = serde_json::json!({
                        "ok": true,
                        "connected": connected,
                        "features": { "verifiedCommands": true },
                        "lights": []
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let t0 = Instant::now();
        let health = wait_for_daemon_ready(port, 5_000, "test hint")
            .await
            .unwrap();
        assert_eq!(health["connected"], Value::Bool(true));
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        // 50ms + 100ms backoff prevents busy-spinning against legacy daemons.
        assert!(t0.elapsed() >= Duration::from_millis(120));
        server.abort();
    }

    #[tokio::test]
    async fn fetch_health_wait_dechunks_split_multibyte_utf8_without_panic() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let payload = r#"{"ok":true,"connected":true,"features":{"verifiedCommands":true},"lights":[{"name":"Key — Light 😀"}]}"#;
                let bytes = payload.as_bytes();
                let split = payload.find("—").unwrap() + 1;
                let first = &bytes[..split];
                let second = &bytes[split..];
                let mut raw = Vec::new();
                raw.extend_from_slice(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                );
                raw.extend_from_slice(format!("{:x}\r\n", first.len()).as_bytes());
                raw.extend_from_slice(first);
                raw.extend_from_slice(b"\r\n");
                raw.extend_from_slice(format!("{:x}\r\n", second.len()).as_bytes());
                raw.extend_from_slice(second);
                raw.extend_from_slice(b"\r\n0\r\n\r\n");
                let _ = stream.write_all(&raw).await;
            }
        });

        let health = fetch_health(port, 5_000).await.unwrap();
        assert_eq!(
            health["lights"][0]["name"],
            serde_json::json!("Key — Light 😀")
        );
        let _ = server.await;
    }
}
