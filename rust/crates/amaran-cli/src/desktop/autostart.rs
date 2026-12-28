//! Port of `src/deviceControl/autostart.ts`: start Amaran Desktop when a Desktop-backend
//! connection fails, unless `autoStartApp` is `false`.

use std::future::Future;
use std::io::Write;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::config::{Config, load_config};
use crate::console::iso_now;
use crate::style::{gray, green, red, yellow};

const CHECK_COMMAND: &str = "ps aux | grep -i \"amaran desktop\" | grep -v grep || [ $? -eq 1 ]";

const START_METHODS: [&str; 6] = [
    "open -a \"amaran Desktop\" 2>/dev/null",
    "open -a \"amaran desktop\" 2>/dev/null",
    "open -a \"Amaran Desktop\" 2>/dev/null",
    "open -a \"AMARAN DESKTOP\" 2>/dev/null",
    "open \"/Applications/amaran Desktop.app\" 2>/dev/null",
    "open \"/Applications/Amaran Desktop.app\" 2>/dev/null",
];

/// `logAutostart`: echoed in debug mode, always appended to `~/.amaran-cli-autostart.log`.
fn log_autostart(message: &str, debug: bool) {
    let line = format!("[{}] [AUTOSTART] {message}", iso_now());
    if debug {
        println!("{}", gray(&line));
    }
    let home = crate::config::home_dir();
    if home.as_os_str().is_empty() {
        return;
    }
    let path = home.join(".amaran-cli-autostart.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn load_autostart_config(debug: bool) -> Option<Config> {
    match load_config() {
        Ok(config) => config,
        Err(error) => {
            if debug {
                log_autostart(
                    &format!("Ignoring invalid config during autostart: {error}"),
                    debug,
                );
            }
            None
        }
    }
}

/// `exec(command)`: stdout, or the `Command failed` error for a non-zero exit.
async fn shell(command: &'static str) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let output = Command::new("/bin/sh")
            .args(["-c", command])
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "Command failed: {command}\n{}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `isAmaranAppRunning`.
pub async fn is_amaran_app_running(debug: bool) -> bool {
    match shell(CHECK_COMMAND).await {
        Err(error) => {
            if debug {
                log_autostart(
                    &format!("Failed to check if app is running: {error}"),
                    debug,
                );
            }
            false
        }
        Ok(stdout) => {
            let running = !stdout.trim().is_empty();
            if debug {
                log_autostart(
                    &format!(
                        "App running check: {}",
                        if running { "FOUND" } else { "NOT FOUND" }
                    ),
                    debug,
                );
                if running {
                    println!(
                        "{}",
                        gray(&format!(
                            "[AUTOSTART] Found Amaran Desktop processes:\n{stdout}"
                        ))
                    );
                }
            }
            running
        }
    }
}

/// `startAmaranApp`.
pub async fn start_amaran_app(debug: bool) -> bool {
    let config = load_autostart_config(debug);
    if config.and_then(|c| c.auto_start_app) == Some(false) {
        log_autostart("Autostart is disabled in configuration", debug);
        return false;
    }
    log_autostart("Attempting to start Amaran desktop app...", debug);
    for method in START_METHODS {
        if shell(method).await.is_ok() {
            log_autostart(&format!("Successfully started app using: {method}"), debug);
            if debug {
                println!(
                    "{}",
                    green(&format!("[AUTOSTART] Started Amaran app using: {method}"))
                );
            }
            return true;
        }
    }
    log_autostart("Failed to start app - tried all known methods", debug);
    if debug {
        println!(
            "{}",
            yellow("[AUTOSTART] Could not find or start Amaran app. Tried:")
        );
        for method in START_METHODS {
            println!("{}", gray(&format!("  - {method}")));
        }
        println!(
            "{}",
            yellow(
                "Make sure the Amaran desktop app is installed in /Applications or available via \"open -a\""
            )
        );
    }
    false
}

/// `handleAutostart`: checks whether the app runs and, if not, tries to start it.
pub async fn handle_autostart(debug: bool) -> bool {
    let config = load_autostart_config(debug);
    let enabled = config.and_then(|c| c.auto_start_app) != Some(false);
    log_autostart(
        &format!(
            "Autostart setting: {}",
            if enabled { "ENABLED" } else { "DISABLED" }
        ),
        debug,
    );
    if !enabled {
        log_autostart("Autostart is blocked by configuration setting", debug);
        if debug {
            println!(
                "{}",
                yellow(
                    "[AUTOSTART] Autostart is disabled. Use \"amaran config --auto-start-app true\" to enable."
                )
            );
        }
        return false;
    }
    if is_amaran_app_running(debug).await {
        log_autostart("App is already running - no action needed", debug);
        return true;
    }
    log_autostart("App is not running - attempting to start", debug);
    let started = start_amaran_app(debug).await;
    if started {
        log_autostart("Successfully started Amaran desktop app", debug);
        if debug {
            println!(
                "{}",
                green("[AUTOSTART] Amaran desktop app started successfully")
            );
        }
    } else {
        log_autostart("Failed to start Amaran desktop app", debug);
        if debug {
            println!("{}", red("[AUTOSTART] Failed to start Amaran desktop app"));
        }
    }
    started
}

/// Polls `discover` with bounded backoff (`50ms -> 100ms -> 200ms`) up to `max_wait`,
/// replacing stacked blind sleeps after autostart.
pub async fn wait_for_desktop_websocket<T, F, Fut>(mut discover: F, max_wait: Duration) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    const BACKOFF_MS: [u64; 3] = [50, 100, 200];
    let deadline = Instant::now() + max_wait;
    let mut attempt = 0usize;

    loop {
        if let Some(found) = discover().await {
            return Some(found);
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        if remaining.is_zero() {
            return None;
        }
        let step = Duration::from_millis(BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)]);
        attempt += 1;
        tokio::time::sleep(step.min(remaining)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn readiness_poll_returns_immediately_when_already_listening() {
        let calls = Arc::new(AtomicUsize::new(0));
        let start = Instant::now();
        let found = wait_for_desktop_websocket(
            || {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Some("ws://127.0.0.1:60125")
                }
            },
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(found, Some("ws://127.0.0.1:60125"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[tokio::test]
    async fn readiness_poll_discovers_after_cold_start_delay() {
        let start = Instant::now();
        let found = wait_for_desktop_websocket(
            || async move {
                if start.elapsed() >= Duration::from_millis(200) {
                    Some("ws://127.0.0.1:60126")
                } else {
                    None
                }
            },
            Duration::from_secs(5),
        )
        .await;
        let elapsed = start.elapsed();
        assert_eq!(found, Some("ws://127.0.0.1:60126"));
        assert!(elapsed >= Duration::from_millis(180));
        assert!(elapsed < Duration::from_millis(900), "elapsed={elapsed:?}");
    }

    #[tokio::test]
    async fn readiness_poll_times_out_cleanly_when_app_never_starts() {
        let start = Instant::now();
        let found: Option<&str> =
            wait_for_desktop_websocket(|| async { None }, Duration::from_millis(250)).await;
        let elapsed = start.elapsed();
        assert_eq!(found, None);
        assert!(elapsed >= Duration::from_millis(230));
        assert!(elapsed < Duration::from_millis(700), "elapsed={elapsed:?}");
    }
}
