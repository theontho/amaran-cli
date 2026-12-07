//! macOS LaunchAgent management for the daemon (port of `service.ts`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{BleError, Result};

pub const LABEL: &str = "com.amaran-cli.ble";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Install,
    Start,
    Stop,
    Status,
}

impl ServiceAction {
    pub fn parse(action: &str) -> Result<Self> {
        match action {
            "install" => Ok(Self::Install),
            "start" => Ok(Self::Start),
            "stop" => Ok(Self::Stop),
            "status" => Ok(Self::Status),
            _ => Err(BleError::msg(
                "Service action must be install, start, stop or status",
            )),
        }
    }
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The LaunchAgent property list that runs `program` (e.g. `[exe, "ble", "serve"]`).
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

fn launchctl(args: &[&str]) -> Result<std::process::ExitStatus> {
    Ok(Command::new("launchctl").args(args).status()?)
}

fn launchctl_ok(args: &[&str]) -> Result<()> {
    let status = launchctl(args)?;
    if status.success() {
        Ok(())
    } else {
        Err(BleError::msg(format!(
            "launchctl {} failed: {status}",
            args.join(" ")
        )))
    }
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

/// Installs, starts, stops or prints the LaunchAgent. `program` is the
/// command line launchd runs (typically the current executable plus
/// `ble serve`); `config_dir` is exported as `AMARAN_CLI_CONFIG_DIR`.
pub async fn manage_service(
    action: ServiceAction,
    program: &[String],
    config_dir: &Path,
) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Err(BleError::msg("BLE LaunchAgent management requires macOS"));
    }
    let uid = String::from_utf8(Command::new("id").arg("-u").output()?.stdout)
        .map_err(|_| BleError::msg("Unable to determine the user ID"))?;
    let domain = format!("gui/{}", uid.trim());
    let target = format!("{domain}/{LABEL}");
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| BleError::msg("HOME is not set"))?;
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
            if let Some(parent) = filename.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            std::io::Write::write_all(
                &mut options.open(&filename)?,
                launch_agent_plist(program, config_dir, &logs).as_bytes(),
            )?;
            launchctl_ok(&["bootstrap", &domain, &filename_text])?;
        }
        ServiceAction::Start => {
            if !filename.exists() {
                return Err(BleError::msg("BLE service is not installed"));
            }
            let loaded = Command::new("launchctl")
                .args(["print", &target])
                .output()?
                .status
                .success();
            if loaded {
                launchctl_ok(&["kickstart", &target])?;
            } else {
                launchctl_ok(&["bootstrap", &domain, &filename_text])?;
            }
        }
        ServiceAction::Stop => return launchctl_ok(&["bootout", &target]),
        ServiceAction::Status => return launchctl_ok(&["print", &target]),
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
    Err(BleError::msg(format!(
        "BLE service did not become ready: {error}. Inspect ~/Library/Logs/amaran-cli/ble-error.log"
    )))
}
