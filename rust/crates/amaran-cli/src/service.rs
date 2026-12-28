//! The circadian background service (port of `commands/daylightSimulation/service.ts`).
//!
//! On macOS this writes the same launchd agent as the TypeScript (`StartInterval` job, logs in
//! `~/Library/Logs`), except that `ProgramArguments` starts the Rust binary directly instead of
//! `node dist/cli.js`. On Linux, where the TypeScript installer only works on macOS, it writes the
//! user systemd service and timer that the dashboard settings and status code already manage
//! (`~/.config/systemd/user/amaran-circadian.{service,timer}`, logs in the config directory),
//! modelled on the units used on the Raspberry Pi deployment.
//!
//! Every external command goes through a [`Runner`] so tests never call launchctl or systemctl.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use amaran_circadian::js::parse_int;
use amaran_circadian::parse_curve_type;

use crate::circadian::{date_time_default, local_tz};
use crate::console::iso_now;
use crate::style::{blue, gray, green, red, yellow};

pub const LAUNCHD_LABEL: &str = "com.hmmfn.amaran.circadian-service";
pub const SYSTEMD_SERVICE: &str = "amaran-circadian.service";
pub const SYSTEMD_TIMER: &str = "amaran-circadian.timer";

/// Runs external commands (`launchctl`, `systemctl`, `tail`).
pub trait Runner {
    /// Runs a command to completion and returns its stdout; a non-zero exit is an error.
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String>;
    /// `tail -F <path>` with inherited stdio, until it exits.
    fn follow(&self, path: &Path) -> Result<(), String>;
}

/// The real [`Runner`].
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("Failed to run {program}: {error}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            let code = output
                .status
                .code()
                .map_or_else(|| "null".to_string(), |c| c.to_string());
            Err(format!(
                "Command failed with code {code}: {}",
                String::from_utf8_lossy(&output.stderr)
            ))
        }
    }

    fn follow(&self, path: &Path) -> Result<(), String> {
        Command::new("tail")
            .arg("-F")
            .arg(path)
            .status()
            .map(|_| ())
            .map_err(|error| format!("Failed to run tail: {error}"))
    }
}

/// Which service manager to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Launchd,
    Systemd,
    Unsupported,
}

impl Platform {
    pub fn current() -> Platform {
        if cfg!(target_os = "linux") {
            Platform::Systemd
        } else if cfg!(target_os = "macos") {
            Platform::Launchd
        } else {
            Platform::Unsupported
        }
    }
}

/// Everything the service commands touch, injectable for tests.
pub struct ServiceEnv<'a> {
    pub platform: Platform,
    /// `$HOME`; `None` reproduces the TypeScript "HOME environment variable not set" error.
    pub home: Option<PathBuf>,
    /// The CLI config directory (systemd logs live here).
    pub config_dir: PathBuf,
    /// `AMARAN_CLI_CONFIG_DIR` at install time, passed on to the systemd service.
    pub config_dir_override: Option<PathBuf>,
    /// The binary the service runs.
    pub exe: PathBuf,
    pub runner: &'a dyn Runner,
}

impl ServiceEnv<'_> {
    fn home(&self) -> Result<&Path, i32> {
        match &self.home {
            Some(home) => Ok(home),
            None => {
                eprintln!("{}", red("HOME environment variable not set"));
                Err(1)
            }
        }
    }

    pub fn plist_path(home: &Path) -> PathBuf {
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"))
    }

    pub fn unit_dir(home: &Path) -> PathBuf {
        home.join(".config").join("systemd").join("user")
    }

    /// The stdout and stderr log files of the service.
    pub fn log_paths(&self, home: &Path) -> (PathBuf, PathBuf) {
        match self.platform {
            Platform::Launchd => {
                let logs = home.join("Library").join("Logs");
                (
                    logs.join("amaran-circadian-service.log"),
                    logs.join("amaran-circadian-service-error.log"),
                )
            }
            Platform::Systemd | Platform::Unsupported => (
                self.config_dir.join("circadian.log"),
                self.config_dir.join("circadian-error.log"),
            ),
        }
    }

    /// `appendServiceLog`: a timestamped line in the service's stdout log.
    fn append_service_log(&self, message: &str) {
        let Some(home) = &self.home else { return };
        let (log, _) = self.log_paths(home);
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = log.parent() {
                std::fs::create_dir_all(dir)?;
            }
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log)?;
            writeln!(file, "[{}] {message}", iso_now())
        })();
        if let Err(error) = result {
            eprintln!("{} {error}", red("Failed to write to service log:"));
        }
    }
}

/// `unescapeXmlText`.
pub fn unescape_xml_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(tail) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&apos;") {
            out.push('\'');
            rest = tail;
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

fn require_supported(platform: Platform) -> Result<(), i32> {
    if platform == Platform::Unsupported {
        eprintln!(
            "{}",
            red("Service management requires macOS (launchd) or Linux (systemd)")
        );
        return Err(1);
    }
    Ok(())
}
pub fn escape_xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The launchd agent, laid out exactly like the TypeScript template for a global install.
pub fn launchd_plist(
    exe: &Path,
    curve: &str,
    interval: u32,
    stdout: &Path,
    stderr: &Path,
) -> String {
    let e = |p: &Path| escape_xml_text(&p.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>auto-cct</string>
        <string>--backend</string>
        <string>ble</string>
        <string>--service-mode</string>
        <string>--curve</string>
        <string>{curve}</string>
    </array>
    <key>StartInterval</key>
    <integer>{interval}</integer>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>StandardOutPath</key>
    <string>{stdout}</string>
    <key>StandardErrorPath</key>
    <string>{stderr}</string>
{indent}
</dict>
</plist>"#,
        // The TypeScript template leaves the indentation of its omitted WorkingDirectory entry.
        indent = "    ",
        label = escape_xml_text(LAUNCHD_LABEL),
        exe = e(exe),
        curve = escape_xml_text(curve),
        stdout = e(stdout),
        stderr = e(stderr),
    )
}

/// Quotes a value for a systemd unit file: `%` specifiers are escaped, and values with spaces,
/// quotes or backslashes are double-quoted.
fn systemd_word(value: &str) -> String {
    let escaped = value.replace('%', "%%");
    if escaped
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\' || c == '\'')
    {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        escaped
    }
}

/// `amaran-circadian.service`: one auto-cct run, appending to the logs in the config directory.
/// The sandbox keeps the home read-only except the config directory (weather cache, log
/// rotation).
pub fn systemd_service(
    exe: &Path,
    curve: &str,
    config_dir: &Path,
    config_dir_override: Option<&Path>,
    stdout: &Path,
    stderr: &Path,
) -> String {
    let mut unit = String::from(
        "[Unit]\nDescription=Apply Amaran circadian lighting target\n\n[Service]\nType=oneshot\n",
    );
    if let Some(dir) = config_dir_override {
        unit.push_str(&format!(
            "Environment={}\n",
            systemd_word(&format!("AMARAN_CLI_CONFIG_DIR={}", dir.display()))
        ));
    }
    unit.push_str(&format!(
        "ExecStart={} auto-cct --backend ble --service-mode --curve {}\n",
        systemd_word(&exe.display().to_string()),
        systemd_word(curve)
    ));
    unit.push_str("TimeoutStartSec=45\n");
    unit.push_str(&format!(
        "StandardOutput=append:{}\n",
        stdout.display().to_string().replace('%', "%%")
    ));
    unit.push_str(&format!(
        "StandardError=append:{}\n",
        stderr.display().to_string().replace('%', "%%")
    ));
    unit.push_str(
        "NoNewPrivileges=true\nPrivateTmp=true\nProtectSystem=full\nProtectHome=read-only\n",
    );
    unit.push_str(&format!(
        "ReadWritePaths={}\n",
        systemd_word(&config_dir.display().to_string())
    ));
    unit
}

/// `amaran-circadian.timer`: first run shortly after the timer starts, then every `interval`.
pub fn systemd_timer(interval: u32) -> String {
    format!(
        "[Unit]\nDescription=Run Amaran circadian lighting every {interval} seconds\n\n[Timer]\nOnActiveSec=5s\nOnUnitActiveSec={interval}s\nAccuracySec=5s\nUnit={SYSTEMD_SERVICE}\n\n[Install]\nWantedBy=timers.target\n"
    )
}

fn systemctl(env: &ServiceEnv<'_>, args: &[&str]) -> Result<String, String> {
    let mut all = vec!["--user"];
    all.extend_from_slice(args);
    env.runner.run("systemctl", &all)
}

/// `service install`. Returns the exit code.
pub fn install(env: &ServiceEnv<'_>, interval: &str, curve: &str) -> i32 {
    if let Err(code) = require_supported(env.platform) {
        return code;
    }
    let parsed = parse_int(interval);
    if parsed.is_nan() || parsed < 10.0 {
        eprintln!("{}", red("Interval must be at least 10 seconds"));
        return 1;
    }
    if !parsed.is_finite() || parsed > f64::from(u32::MAX) {
        eprintln!(
            "{}",
            red(&format!("Interval must be at most {} seconds", u32::MAX))
        );
        return 1;
    }
    let interval = parsed as u32;
    let curve = match parse_curve_type(curve) {
        Ok(curve) => curve.as_str(),
        Err(error) => {
            eprintln!("{}", red(&error.to_string()));
            return 1;
        }
    };
    let exe = &env.exe;
    println!(
        "{}",
        blue(&format!("✓ Using amaran-cli binary: {}", exe.display()))
    );
    let home = match env.home() {
        Ok(home) => home.to_path_buf(),
        Err(code) => return code,
    };
    let (stdout, stderr) = env.log_paths(&home);

    let result = (|| -> Result<(), String> {
        if let Some(dir) = stdout.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        match env.platform {
            Platform::Launchd => {
                let plist = ServiceEnv::plist_path(&home);
                if let Some(dir) = plist.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                }
                std::fs::write(
                    &plist,
                    launchd_plist(exe, curve, interval, &stdout, &stderr),
                )
                .map_err(|e| node_fs_error(&e, "open", &plist.display().to_string()))?;
                println!(
                    "{}",
                    green(&format!("✓ Created service file: {}", plist.display()))
                );
                env.runner
                    .run("launchctl", &["load", &plist.display().to_string()])?;
            }
            Platform::Systemd => {
                let dir = ServiceEnv::unit_dir(&home);
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let service = dir.join(SYSTEMD_SERVICE);
                let timer = dir.join(SYSTEMD_TIMER);
                std::fs::write(
                    &service,
                    systemd_service(
                        exe,
                        curve,
                        &env.config_dir,
                        env.config_dir_override.as_deref(),
                        &stdout,
                        &stderr,
                    ),
                )
                .map_err(|e| node_fs_error(&e, "open", &service.display().to_string()))?;
                std::fs::write(&timer, systemd_timer(interval))
                    .map_err(|e| node_fs_error(&e, "open", &timer.display().to_string()))?;
                println!(
                    "{}",
                    green(&format!("✓ Created service file: {}", service.display()))
                );
                println!(
                    "{}",
                    green(&format!("✓ Created timer file: {}", timer.display()))
                );
                systemctl(env, &["daemon-reload"])?;
                systemctl(env, &["enable", "--now", SYSTEMD_TIMER])?;
            }
            Platform::Unsupported => unreachable!(),
        }
        Ok(())
    })();
    if let Err(message) = result {
        eprintln!(
            "{} {message}",
            red("Failed to install circadian lighting service:")
        );
        return 1;
    }
    println!(
        "{}",
        green("✓ Circadian lighting service installed and started")
    );
    println!("{}", blue("  Installation type: Native binary"));
    println!("{}", blue(&format!("  CLI path: {}", exe.display())));
    println!(
        "{}",
        blue(&format!("  Running auto-cct every {interval} seconds"))
    );
    println!("{}", blue(&format!("  Curve type: {curve}")));
    println!("{}", gray(&format!("  Logs: {}", stdout.display())));
    println!("{}", gray(&format!("  Errors: {}", stderr.display())));
    env.append_service_log(&format!(
        "Service installed (native) interval={interval}s curve={curve}"
    ));
    0
}

/// Node's `fs` error message, e.g. `ENOENT: no such file or directory, open 'x'`.
pub(crate) fn node_fs_error(error: &std::io::Error, syscall: &str, path: &str) -> String {
    let (code, text) = match error.kind() {
        std::io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("EACCES", "permission denied"),
        std::io::ErrorKind::IsADirectory => ("EISDIR", "illegal operation on a directory"),
        std::io::ErrorKind::NotADirectory => ("ENOTDIR", "not a directory"),
        _ => return error.to_string(),
    };
    format!("{code}: {text}, {syscall} '{path}'")
}

/// `service uninstall`.
pub fn uninstall(env: &ServiceEnv<'_>) -> i32 {
    if let Err(code) = require_supported(env.platform) {
        return code;
    }
    let home = match env.home() {
        Ok(home) => home.to_path_buf(),
        Err(code) => return code,
    };
    let result = (|| -> Result<bool, String> {
        match env.platform {
            Platform::Launchd => {
                let plist = ServiceEnv::plist_path(&home);
                if !plist.exists() {
                    return Ok(false);
                }
                env.runner
                    .run("launchctl", &["unload", &plist.display().to_string()])?;
                std::fs::remove_file(&plist).map_err(|e| e.to_string())?;
            }
            Platform::Systemd => {
                let dir = ServiceEnv::unit_dir(&home);
                let service = dir.join(SYSTEMD_SERVICE);
                let timer = dir.join(SYSTEMD_TIMER);
                if !service.exists() && !timer.exists() {
                    return Ok(false);
                }
                if timer.exists() {
                    systemctl(env, &["disable", "--now", SYSTEMD_TIMER])?;
                }
                for file in [&timer, &service] {
                    if file.exists() {
                        std::fs::remove_file(file).map_err(|e| e.to_string())?;
                    }
                }
                systemctl(env, &["daemon-reload"])?;
            }
            Platform::Unsupported => unreachable!(),
        }
        Ok(true)
    })();
    match result {
        Ok(true) => {
            println!(
                "{}",
                green("✓ Circadian lighting service uninstalled successfully")
            );
            env.append_service_log("Service uninstalled");
            0
        }
        Ok(false) => {
            println!(
                "{}",
                yellow("Circadian lighting service not found (already uninstalled)")
            );
            0
        }
        Err(message) => {
            eprintln!(
                "{} {message}",
                red("Failed to uninstall circadian lighting service:")
            );
            1
        }
    }
}

/// The program the service runs: the first `ProgramArguments` entry, or the script after a
/// `node` interpreter (agents installed by the TypeScript CLI).
pub fn plist_program(plist: &str) -> Option<String> {
    let start = plist.find("<key>ProgramArguments</key>")?;
    let rest = plist[start + "<key>ProgramArguments</key>".len()..].trim_start();
    let rest = rest.strip_prefix("<array>")?;
    let close = rest.find("</array>").unwrap_or(rest.len());
    let array = &rest[..close];
    let strings: Vec<String> = array
        .split("<string>")
        .skip(1)
        .filter_map(|s| s.split("</string>").next().map(unescape_xml_text))
        .collect();
    let first = strings.first()?;
    let name = Path::new(first)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name == "node" || name == "nodejs" {
        strings.get(1).cloned()
    } else {
        Some(first.clone())
    }
}

/// The program of a systemd service's `ExecStart=`.
pub fn exec_start_program(unit: &str) -> Option<String> {
    let line = unit
        .lines()
        .find_map(|l| l.trim().strip_prefix("ExecStart="))?;
    let line = line.trim_start_matches(['-', '@', ':', '+', '!']);
    if let Some(quoted) = line.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = quoted.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.extend(chars.next()),
                '"' => break,
                c => out.push(c),
            }
        }
        return Some(out.replace("%%", "%"));
    }
    line.split_whitespace().next().map(|s| s.replace("%%", "%"))
}

const SERVICE_LOG_TAIL_BYTES: u64 = 64 * 1024;

/// Reads at most `max_bytes` from the end of `path` so `service status` does not load
/// multi-megabyte log files into memory just to display the last few lines.
pub fn read_file_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size == 0 || max_bytes == 0 {
        return Ok(String::new());
    }
    let to_read = size.min(max_bytes);
    let offset = size - to_read;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    let mut buf = Vec::with_capacity(to_read as usize);
    file.take(to_read).read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    if offset > 0
        && let Some(idx) = text.find('\n')
    {
        return Ok(text[idx + 1..].to_string());
    }
    Ok(text.into_owned())
}

fn last_lines(text: &str, count: usize) -> Vec<&str> {
    let lines: Vec<&str> = text.split('\n').collect();
    lines[lines.len().saturating_sub(count)..].to_vec()
}

/// `service status`.
pub fn status(env: &ServiceEnv<'_>) -> i32 {
    if let Err(code) = require_supported(env.platform) {
        return code;
    }
    let home = match env.home() {
        Ok(home) => home.to_path_buf(),
        Err(code) => return code,
    };
    let (log, error_log) = env.log_paths(&home);
    let (config, installed) = match env.platform {
        Platform::Launchd => {
            let plist = ServiceEnv::plist_path(&home);
            let installed = plist.exists();
            (plist, installed)
        }
        Platform::Systemd => {
            let dir = ServiceEnv::unit_dir(&home);
            let installed = dir.join(SYSTEMD_TIMER).exists() && dir.join(SYSTEMD_SERVICE).exists();
            (dir.join(SYSTEMD_SERVICE), installed)
        }
        Platform::Unsupported => unreachable!(),
    };
    if !installed {
        println!("{}", yellow("Circadian lighting service not installed"));
        return 0;
    }
    let running = match env.platform {
        Platform::Launchd => match env.runner.run("launchctl", &["list"]) {
            Ok(stdout) => stdout.contains(LAUNCHD_LABEL),
            Err(message) => {
                eprintln!(
                    "{} {message}",
                    red("Failed to check circadian lighting service status:")
                );
                return 1;
            }
        },
        Platform::Systemd => systemctl(env, &["is-active", "--quiet", SYSTEMD_TIMER]).is_ok(),
        Platform::Unsupported => unreachable!(),
    };
    println!("{}", blue("Circadian Lighting Service Status:"));
    println!("  Installed: {}", green("✓"));
    println!("  Running: {}", if running { green("✓") } else { red("✗") });
    println!("  Config: {}", config.display());
    if let Ok(content) = std::fs::read_to_string(&config) {
        let program = match env.platform {
            Platform::Launchd => plist_program(&content),
            Platform::Systemd => exec_start_program(&content),
            Platform::Unsupported => unreachable!(),
        };
        if let Some(program) = program.filter(|p| !p.is_empty()) {
            println!("  Path: {program}");
        }
    }
    if let Ok(meta) = std::fs::metadata(&log) {
        if let Some(modified) = meta
            .modified()
            .ok()
            .and_then(|m| jiff::Timestamp::try_from(m).ok())
        {
            println!("  Last run: {}", date_time_default(modified, &local_tz()));
        }
        match read_file_tail(&log, SERVICE_LOG_TAIL_BYTES) {
            Ok(content) => {
                let trimmed = content.trim();
                let lines = last_lines(trimmed, 3);
                if lines.first().is_some_and(|l| !l.is_empty()) {
                    println!("{}", gray("  Recent output:"));
                    for line in lines {
                        println!("{}", gray(&format!("    {line}")));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!(
                    "{} {error}",
                    red("Failed to check circadian lighting service status:")
                );
                return 1;
            }
        }
    }
    if error_log.exists() {
        match read_file_tail(&error_log, SERVICE_LOG_TAIL_BYTES) {
            Ok(content) => {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    println!("{}", red("  Recent errors:"));
                    for line in last_lines(trimmed, 3) {
                        if !line.trim().is_empty() {
                            println!("{}", red(&format!("    {line}")));
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!(
                    "{} {error}",
                    red("Failed to check circadian lighting service status:")
                );
                return 1;
            }
        }
    }
    0
}

/// `service start` (`launchctl start` runs the job now; systemd resumes the timer).
pub fn start(env: &ServiceEnv<'_>) -> i32 {
    if let Err(code) = require_supported(env.platform) {
        return code;
    }
    let result = match env.platform {
        Platform::Launchd => env.runner.run("launchctl", &["start", LAUNCHD_LABEL]),
        Platform::Systemd => systemctl(env, &["start", SYSTEMD_TIMER]),
        Platform::Unsupported => unreachable!(),
    };
    match result {
        Ok(_) => {
            println!("{}", green("✓ Circadian lighting service started"));
            env.append_service_log("Service start requested");
            0
        }
        Err(message) => {
            eprintln!(
                "{} {message}",
                red("Failed to start circadian lighting service:")
            );
            1
        }
    }
}

/// `service stop` (`launchctl stop`; systemd pauses the timer until the next start or boot).
pub fn stop(env: &ServiceEnv<'_>) -> i32 {
    if let Err(code) = require_supported(env.platform) {
        return code;
    }
    let result = match env.platform {
        Platform::Launchd => env.runner.run("launchctl", &["stop", LAUNCHD_LABEL]),
        Platform::Systemd => systemctl(env, &["stop", SYSTEMD_TIMER]),
        Platform::Unsupported => unreachable!(),
    };
    match result {
        Ok(_) => {
            println!("{}", green("✓ Circadian lighting service stopped"));
            env.append_service_log("Service stop requested");
            0
        }
        Err(message) => {
            eprintln!(
                "{} {message}",
                red("Failed to stop circadian lighting service:")
            );
            1
        }
    }
}

/// `service logs [--follow] [--errors]`.
pub fn logs(env: &ServiceEnv<'_>, follow: bool, errors: bool) -> i32 {
    if let Err(code) = require_supported(env.platform) {
        return code;
    }
    let home = match env.home() {
        Ok(home) => home.to_path_buf(),
        Err(code) => return code,
    };
    let (log, error_log) = env.log_paths(&home);
    let path = if errors { error_log } else { log };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !path.exists() {
        println!(
            "{}",
            yellow(&format!(
                "No {}logs found",
                if errors { "error " } else { "" }
            ))
        );
        return 0;
    }
    if follow {
        println!("{}", blue(&format!("Following {name}... (Ctrl+C to stop)")));
        if let Err(message) = env.runner.follow(&path) {
            eprintln!("{} {message}", red("Failed to read logs:"));
            return 1;
        }
        return 0;
    }
    match std::fs::read(&path) {
        Ok(bytes) => {
            println!("{}", String::from_utf8_lossy(&bytes));
            0
        }
        Err(error) => {
            eprintln!("{} {error}", red("Failed to read logs:"));
            1
        }
    }
}
