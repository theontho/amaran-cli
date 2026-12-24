//! Background service management for the BLE daemon: macOS `launchd` LaunchAgent
//! and Linux `systemd --user` service.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{BleError, Result};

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

/// Fetches `GET /health` from a daemon on loopback.
pub async fn fetch_health(port: u16, timeout_ms: u64) -> Result<Value> {
    let request = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        Ok::<_, BleError>(response)
    };
    let response = tokio::time::timeout(Duration::from_millis(timeout_ms), request)
        .await
        .map_err(|_| BleError::msg("Health request timed out"))??;
    let text = String::from_utf8_lossy(&response);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| BleError::msg("Malformed health response"))?;
    if !head.starts_with("HTTP/1.1 200") {
        return Err(BleError::msg("BLE daemon is not ready"));
    }
    Ok(serde_json::from_str(body)?)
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
    let mut error = BleError::msg("BLE daemon is not ready");
    for _ in 0..75 {
        match fetch_health(crate::daemon::DEFAULT_PORT, 1500).await {
            Ok(health)
                if health["connected"] == Value::Bool(true)
                    && health["features"]["verifiedCommands"] == Value::Bool(true) =>
            {
                let count = health["lights"].as_array().map_or(0, Vec::len);
                println!("BLE service is running with verified control for {count} fixtures.");
                return Ok(());
            }
            Ok(_) => error = BleError::msg("BLE daemon is not ready"),
            Err(failure) => error = failure,
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let hint = match platform {
        ServicePlatform::Launchd => "Inspect ~/Library/Logs/amaran-cli/ble-error.log",
        ServicePlatform::Systemd => "Inspect `journalctl --user -u amaran-ble.service`",
    };
    Err(BleError::msg(format!(
        "BLE service did not become ready: {error}. {hint}"
    )))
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
}
