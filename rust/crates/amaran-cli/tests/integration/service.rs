//! The circadian service, dashboard settings and service log rotation (ports of serviceLog.test.ts
//! and circadianDashboardSettings.test.ts, plus the service installer). Every launchctl/systemctl
//! call goes through a recording runner; nothing touches the real home directory.

use crate::common;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

use amaran_cli::config::Config;
use amaran_cli::dashboard_settings::{SettingsDeps, update_circadian_dashboard_settings};
use amaran_cli::service::{self, Platform, Runner, ServiceEnv, exec_start_program, plist_program};
use amaran_cli::service_log::{
    ble_service_log_candidates, rotate_and_reopen_service_logs, rotate_service_logs,
    service_log_candidates,
};
use common::Cli;
use serde_json::{Value, json};

#[derive(Default)]
struct Recorder {
    calls: RefCell<Vec<Vec<String>>>,
    /// stdout returned by `Runner::run` (e.g. `launchctl list`) when `fail` is `false`.
    list: Option<String>,
    fail: bool,
}

impl Runner for Recorder {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let mut call = vec![program.to_string()];
        call.extend(args.iter().map(|a| a.to_string()));
        self.calls.borrow_mut().push(call);
        if self.fail {
            return Err("Command failed with code 1: boom".into());
        }
        Ok(self.list.clone().unwrap_or_default())
    }
    fn follow(&self, path: &Path) -> Result<(), String> {
        self.calls
            .borrow_mut()
            .push(vec!["tail".into(), "-F".into(), path.display().to_string()]);
        Ok(())
    }
}

impl Recorder {
    fn calls(&self) -> Vec<String> {
        self.calls.borrow().iter().map(|c| c.join(" ")).collect()
    }
}

fn env<'a>(root: &Path, platform: Platform, runner: &'a Recorder) -> ServiceEnv<'a> {
    ServiceEnv {
        platform,
        home: Some(root.join("home")),
        config_dir: root.join("config"),
        config_dir_override: Some(root.join("config")),
        exe: PathBuf::from("/opt/amaran cli/bin/amaran-cli"),
        runner,
    }
}

fn temp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn launchd_install_writes_the_typescript_agent_and_loads_it() {
    let root = temp();
    let runner = Recorder::default();
    let env = env(root.path(), Platform::Launchd, &runner);
    let agents = root.path().join("home/Library/LaunchAgents");
    std::fs::create_dir_all(&agents).unwrap();

    assert_eq!(service::install(&env, "120", "PHYSICS"), 0);
    let plist_path = agents.join("com.hmmfn.amaran.circadian-service.plist");
    let plist = std::fs::read_to_string(&plist_path).unwrap();
    let logs = root.path().join("home/Library/Logs");
    assert_eq!(
        plist,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.hmmfn.amaran.circadian-service</string>
    <key>ProgramArguments</key>
    <array>
        <string>/opt/amaran cli/bin/amaran-cli</string>
        <string>auto-cct</string>
        <string>--backend</string>
        <string>ble</string>
        <string>--service-mode</string>
        <string>--curve</string>
        <string>physics</string>
    </array>
    <key>StartInterval</key>
    <integer>120</integer>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>StandardOutPath</key>
    <string>{0}/amaran-circadian-service.log</string>
    <key>StandardErrorPath</key>
    <string>{0}/amaran-circadian-service-error.log</string>
{1}
</dict>
</plist>"#,
            logs.display(),
            "    "
        )
    );
    assert_eq!(
        runner.calls(),
        vec![format!("launchctl load {}", plist_path.display())]
    );
    let log = std::fs::read_to_string(logs.join("amaran-circadian-service.log")).unwrap();
    assert!(log.ends_with("] Service installed (native) interval=120s curve=physics\n"));
    assert_eq!(
        plist_program(&plist).as_deref(),
        Some("/opt/amaran cli/bin/amaran-cli")
    );

    // status lists the agent; start/stop/uninstall use the label and path.
    let runner = Recorder {
        list: Some("123\t0\tcom.hmmfn.amaran.circadian-service\n".into()),
        ..Default::default()
    };
    let env = self::env(root.path(), Platform::Launchd, &runner);
    assert_eq!(service::status(&env), 0);
    assert_eq!(service::start(&env), 0);
    assert_eq!(service::stop(&env), 0);
    assert_eq!(service::logs(&env, true, false), 0);
    assert_eq!(service::uninstall(&env), 0);
    assert_eq!(
        runner.calls(),
        vec![
            "launchctl list".to_string(),
            "launchctl start com.hmmfn.amaran.circadian-service".into(),
            "launchctl stop com.hmmfn.amaran.circadian-service".into(),
            format!("tail -F {}/amaran-circadian-service.log", logs.display()),
            format!("launchctl unload {}", plist_path.display()),
        ]
    );
    assert!(!plist_path.exists());
    assert_eq!(service::uninstall(&env), 0);
    assert_eq!(runner.calls().len(), 5);
}

#[test]
fn systemd_install_writes_a_user_service_and_timer() {
    let root = temp();
    let runner = Recorder::default();
    let env = env(root.path(), Platform::Systemd, &runner);
    assert_eq!(service::install(&env, "60", "cie-daylight"), 0);

    let units = root.path().join("home/.config/systemd/user");
    let config = root.path().join("config");
    let service_unit = std::fs::read_to_string(units.join("amaran-circadian.service")).unwrap();
    assert_eq!(
        service_unit,
        format!(
            "[Unit]\nDescription=Apply Amaran circadian lighting target\n\n[Service]\nType=oneshot\n\
             Environment=AMARAN_CLI_CONFIG_DIR={c}\n\
             ExecStart=\"/opt/amaran cli/bin/amaran-cli\" auto-cct --backend ble --service-mode --curve cie-daylight\n\
             TimeoutStartSec=45\nStandardOutput=append:{c}/circadian.log\nStandardError=append:{c}/circadian-error.log\n\
             NoNewPrivileges=true\nPrivateTmp=true\nProtectSystem=full\nProtectHome=read-only\nReadWritePaths={c}\n",
            c = config.display()
        )
    );
    let timer = std::fs::read_to_string(units.join("amaran-circadian.timer")).unwrap();
    assert!(timer.contains("\nOnActiveSec=5s\nOnUnitActiveSec=60s\n"));
    assert!(timer.contains("\nUnit=amaran-circadian.service\n"));
    assert!(timer.contains("\nWantedBy=timers.target\n"));
    assert_eq!(
        exec_start_program(&service_unit).as_deref(),
        Some("/opt/amaran cli/bin/amaran-cli")
    );
    assert_eq!(
        runner.calls(),
        vec![
            "systemctl --user daemon-reload",
            "systemctl --user enable --now amaran-circadian.timer"
        ]
    );
    assert!(
        std::fs::read_to_string(config.join("circadian.log"))
            .unwrap()
            .contains("Service installed")
    );

    // The dashboard settings code can rewrite the generated units.
    let saved = RefCell::new(None);
    let mut save = |c: Config| {
        *saved.borrow_mut() = Some(c);
        Ok(())
    };
    let runs = RefCell::new(Vec::new());
    let run_systemctl = |args: &[String]| {
        runs.borrow_mut().push(args.join(" "));
        Ok(())
    };
    let mut deps = SettingsDeps {
        home: root.path().join("home"),
        platform: Some(Platform::Systemd),
        load_config: &|| None,
        save_config: &mut save,
        run_launchctl: &|_| panic!("launchctl"),
        is_service_loaded: &|| panic!("launchctl"),
        run_systemctl: &run_systemctl,
        is_systemd_timer_active: &|| true,
        fixture_keys: None,
    };
    update_circadian_dashboard_settings(
        &json!({ "curve": "hazy", "intervalSeconds": 300 }),
        &mut deps,
    )
    .unwrap();
    assert_eq!(
        saved.borrow().as_ref().unwrap().default_curve.as_deref(),
        Some("hazy")
    );
    let service_unit = std::fs::read_to_string(units.join("amaran-circadian.service")).unwrap();
    assert!(service_unit.contains("--service-mode --curve hazy\n"));
    let timer = std::fs::read_to_string(units.join("amaran-circadian.timer")).unwrap();
    assert!(timer.contains("\nOnUnitActiveSec=300s\n"));
    assert_eq!(
        *runs.borrow(),
        vec!["daemon-reload", "restart amaran-circadian.timer"]
    );

    let runner = Recorder::default();
    let env = self::env(root.path(), Platform::Systemd, &runner);
    assert_eq!(service::status(&env), 0);
    assert_eq!(service::start(&env), 0);
    assert_eq!(service::stop(&env), 0);
    assert_eq!(service::uninstall(&env), 0);
    assert_eq!(
        runner.calls(),
        vec![
            "systemctl --user is-active --quiet amaran-circadian.timer",
            "systemctl --user start amaran-circadian.timer",
            "systemctl --user stop amaran-circadian.timer",
            "systemctl --user disable --now amaran-circadian.timer",
            "systemctl --user daemon-reload",
        ]
    );
    assert!(!units.join("amaran-circadian.timer").exists());
    assert!(!units.join("amaran-circadian.service").exists());
}

#[test]
fn install_validates_before_writing_or_running_anything() {
    let root = temp();
    let runner = Recorder::default();
    let env = env(root.path(), Platform::Systemd, &runner);
    assert_eq!(service::install(&env, "5", "cie-daylight"), 1);
    assert_eq!(service::install(&env, "abc", "cie-daylight"), 1);
    assert_eq!(service::install(&env, "60", "sideways"), 1);
    let mut no_home = self::env(root.path(), Platform::Launchd, &runner);
    no_home.home = None;
    assert_eq!(service::install(&no_home, "60", "hann"), 1);
    assert!(runner.calls().is_empty());
    assert!(!root.path().join("home").exists());

    // A failing service manager fails install, start, and stop.
    let runner = Recorder {
        fail: true,
        ..Default::default()
    };
    let env = self::env(root.path(), Platform::Systemd, &runner);
    assert_eq!(service::install(&env, "60", "hann"), 1);
    assert_eq!(service::start(&env), 1);
    assert_eq!(service::stop(&env), 1);
}

#[test]
fn reads_the_program_from_agents_written_by_the_typescript() {
    let node = "<key>ProgramArguments</key>\n    <array>\n        <string>/usr/local/bin/node</string>\n        <string>/usr/local/bin/amaran-cli</string>\n        <string>auto-cct</string>";
    assert_eq!(
        plist_program(node).as_deref(),
        Some("/usr/local/bin/amaran-cli")
    );
    assert_eq!(
        exec_start_program("[Service]\nExecStart=/usr/local/bin/amaran-cli auto-cct --curve x\n")
            .as_deref(),
        Some("/usr/local/bin/amaran-cli")
    );
}

#[test]
fn service_commands_through_the_cli_never_reach_a_service_manager() {
    // Nothing is installed in the temporary HOME, so no launchctl/systemctl call is made.
    let cli = Cli::new();
    let run = cli.run(&["service", "status"]);
    assert_eq!(
        (run.status, run.stdout.as_str()),
        (0, "Circadian lighting service not installed\n")
    );
    let run = cli.run(&["service", "logs", "-e"]);
    assert_eq!(
        (run.status, run.stdout.as_str()),
        (0, "No error logs found\n")
    );
    let run = cli.run(&["service", "install", "-i", "5"]);
    assert_eq!(
        (run.status, run.stderr.as_str()),
        (1, "Interval must be at least 10 seconds\n")
    );
    let run = cli.run(&["service", "install", "-C", "nope"]);
    assert_eq!(run.status, 1);
    assert!(
        run.stderr.starts_with("Invalid curve type."),
        "{}",
        run.stderr
    );
}

// ---------------------------------------------------------------------------------------------
// serviceLog.test.ts
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
mod rotation {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::AsRawFd;

    fn append(dir: &Path, name: &str, bytes: usize) -> (PathBuf, File) {
        let file = dir.join(name);
        let mut handle = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)
            .unwrap();
        handle.write_all("x".repeat(bytes).as_bytes()).unwrap();
        (file, handle)
    }

    #[test]
    fn renames_an_oversized_log_and_keeps_writing_to_the_previous_generation() {
        let dir = temp();
        let (file, mut handle) = append(dir.path(), "circadian.log", 20);
        let fd = handle.as_raw_fd();
        assert_eq!(
            rotate_service_logs(&[fd], 10, std::slice::from_ref(&file)),
            vec![file.clone()]
        );
        handle.write_all(b"tail").unwrap();
        assert!(!file.exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("circadian.log.1")).unwrap(),
            format!("{}tail", "x".repeat(20))
        );
    }

    #[test]
    fn replaces_an_older_previous_generation() {
        let dir = temp();
        let _old = append(dir.path(), "circadian.log.1", 5);
        let (file, handle) = append(dir.path(), "circadian.log", 20);
        rotate_service_logs(&[handle.as_raw_fd()], 10, std::slice::from_ref(&file));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("circadian.log.1")).unwrap(),
            "x".repeat(20)
        );
    }

    #[test]
    fn leaves_small_logs_and_unknown_files_alone() {
        let dir = temp();
        let (small, small_handle) = append(dir.path(), "circadian.log", 5);
        let (other, other_handle) = append(dir.path(), "redirected.log", 20);
        let fds = [small_handle.as_raw_fd(), other_handle.as_raw_fd()];
        assert!(rotate_service_logs(&fds, 10, std::slice::from_ref(&small)).is_empty());
        assert!(small.exists() && other.exists());
    }

    #[test]
    fn rotates_a_log_shared_by_stdout_and_stderr_once() {
        let dir = temp();
        let (file, handle) = append(dir.path(), "circadian.log", 20);
        let fd = handle.as_raw_fd();
        assert_eq!(
            rotate_service_logs(&[fd, fd], 10, std::slice::from_ref(&file)),
            vec![file]
        );
    }

    #[test]
    fn never_fails_for_descriptors_that_are_not_files() {
        assert!(rotate_service_logs(&[999_999], 10, &[]).is_empty());
    }

    #[test]
    fn service_mode_rotates_the_log_the_service_appends_to() {
        let cli = Cli::new();
        let log = cli.config_dir().join("circadian.log");
        std::fs::create_dir_all(cli.config_dir()).unwrap();
        std::fs::write(&log, vec![b'x'; 5 * 1024 * 1024 + 1]).unwrap();
        let stdout = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_amaran-cli"))
            .args(["--service-mode", "auto-cct", "--lat", "x", "--lon", "1"])
            .env("HOME", cli.home())
            .env("AMARAN_CLI_CONFIG_DIR", cli.config_dir())
            .stdout(stdout)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(1));
        let previous = std::fs::read(cli.config_dir().join("circadian.log.1")).unwrap();
        assert!(
            String::from_utf8_lossy(&previous[5 * 1024 * 1024..])
                .contains("Circadian lighting service started")
        );
        assert!(!log.exists());
    }

    #[test]
    fn rotates_and_reopens_ble_logs_in_place_for_a_running_daemon() {
        let dir = temp();
        let (file, mut handle) = append(dir.path(), "ble.log", 20);
        let fd = handle.as_raw_fd();
        assert_eq!(
            rotate_and_reopen_service_logs(&[fd], 10, std::slice::from_ref(&file)),
            vec![file.clone()]
        );
        handle.write_all(b"fresh-line").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ble.log.1")).unwrap(),
            "x".repeat(20)
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fresh-line");
    }
}

#[test]
fn lists_the_ble_launchd_service_log_paths() {
    assert_eq!(
        ble_service_log_candidates(Path::new("/home/u")),
        [
            "/home/u/Library/Logs/amaran-cli/ble.log",
            "/home/u/Library/Logs/amaran-cli/ble-error.log",
        ]
        .map(PathBuf::from)
    );
}

#[test]
fn lists_the_launchd_and_systemd_service_log_paths() {
    assert_eq!(
        service_log_candidates(Path::new("/home/u"), Path::new("/cfg")),
        [
            "/home/u/Library/Logs/amaran-circadian-service.log",
            "/home/u/Library/Logs/amaran-circadian-service-error.log",
            "/cfg/circadian.log",
            "/cfg/circadian-error.log",
            "/home/u/.config/amaran-cli/circadian.log",
            "/home/u/.config/amaran-cli/circadian-error.log",
        ]
        .map(PathBuf::from)
    );
}

// ---------------------------------------------------------------------------------------------
// circadianDashboardSettings.test.ts
// ---------------------------------------------------------------------------------------------

struct Settings {
    config: RefCell<Option<Config>>,
    saves: RefCell<usize>,
    launchctl: RefCell<Vec<String>>,
    systemctl: RefCell<Vec<String>>,
}

impl Settings {
    fn new(config: Value) -> Self {
        Self {
            config: RefCell::new(Some(serde_json::from_value(config).unwrap())),
            saves: RefCell::new(0),
            launchctl: RefCell::new(Vec::new()),
            systemctl: RefCell::new(Vec::new()),
        }
    }

    fn update(
        &self,
        value: Value,
        home: &Path,
        platform: Option<Platform>,
        loaded: bool,
        fixture_keys: Option<&[&str]>,
    ) -> Result<(), String> {
        let load = || self.config.borrow().clone();
        let mut save = |c: Config| {
            *self.config.borrow_mut() = Some(c);
            *self.saves.borrow_mut() += 1;
            Ok(())
        };
        let launchctl = |args: &[String]| {
            self.launchctl.borrow_mut().push(args.join(" "));
            Ok(())
        };
        let systemctl = |args: &[String]| {
            self.systemctl.borrow_mut().push(args.join(" "));
            Ok(())
        };
        let mut deps = SettingsDeps {
            home: home.to_path_buf(),
            platform,
            load_config: &load,
            save_config: &mut save,
            run_launchctl: &launchctl,
            is_service_loaded: &|| loaded,
            run_systemctl: &systemctl,
            is_systemd_timer_active: &|| loaded,
            fixture_keys: fixture_keys.map(|k| k.iter().map(|s| s.to_string()).collect()),
        };
        update_circadian_dashboard_settings(&value, &mut deps)
    }

    fn json(&self) -> Value {
        self.config.borrow().as_ref().unwrap().to_json()
    }
}

#[test]
fn merges_per_light_caps_without_changing_other_lights_or_bounds() {
    let settings = Settings::new(
        json!({ "intensityMin": 5, "intensityMax": 50, "circadianMaxByLight": { "desk": 25, "front": 40 } }),
    );
    let home = temp();
    let keys: &[&str] = &["desk", "front", "back"];
    settings
        .update(
            json!({ "circadianMaxByLight": { "desk": 0, "back": 12 } }),
            home.path(),
            None,
            false,
            Some(keys),
        )
        .unwrap();
    assert_eq!(
        settings.json(),
        json!({ "intensityMin": 5, "intensityMax": 50, "circadianMaxByLight": { "desk": 0, "front": 40, "back": 12 } })
    );
    settings
        .update(
            json!({ "circadianMaxByLight": { "desk": 100 } }),
            home.path(),
            None,
            false,
            Some(keys),
        )
        .unwrap();
    assert_eq!(
        settings.json()["circadianMaxByLight"],
        json!({ "desk": 100, "front": 40, "back": 12 })
    );
}

#[test]
fn rejects_invalid_per_light_caps_before_saving() {
    let home = temp();
    for caps in [
        json!({ "missing": 25 }),
        json!({ "desk": -1 }),
        json!({ "desk": 101 }),
        json!({ "desk": 12.5 }),
        json!({ "desk": "25" }),
    ] {
        let settings = Settings::new(json!({}));
        let result = settings.update(
            json!({ "circadianMaxByLight": caps }),
            home.path(),
            None,
            false,
            Some(&["desk"]),
        );
        assert!(result.is_err(), "{caps}");
        assert_eq!(*settings.saves.borrow(), 0);
    }
    let settings = Settings::new(json!({}));
    assert!(
        settings
            .update(json!({ "bogus": 1 }), home.path(), None, false, None)
            .is_err()
    );
}

fn agent(home: &Path, content: &str) -> PathBuf {
    let agents = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&agents).unwrap();
    let path = agents.join("com.hmmfn.amaran.circadian-service.plist");
    std::fs::write(&path, content).unwrap();
    path
}

#[test]
fn persists_settings_and_reloads_an_installed_agent_when_arguments_change() {
    let home = temp();
    let plist = agent(
        home.path(),
        "<key>ProgramArguments</key><array><string>node</string><string>cli</string><string>auto-cct</string><string>--curve</string><string>cie-daylight</string></array><key>StartInterval</key><integer>60</integer>",
    );
    let settings = Settings::new(json!({ "backend": "ble", "bleApiKey": "preserved" }));
    settings
        .update(
            json!({
                "enabled": true, "intervalSeconds": 120, "curve": "physics", "weather": true,
                "cctMin": 2200, "cctMax": 6500, "extendCctBelowNative": false, "extendCctAboveNative": false,
                "intensityMin": 3, "intensityMax": 25, "latitude": 38.5, "longitude": -122.5,
            }),
            home.path(),
            Some(Platform::Launchd),
            true,
            None,
        )
        .unwrap();
    let saved = settings.json();
    for (key, value) in [
        ("backend", json!("ble")),
        ("bleApiKey", json!("preserved")),
        ("defaultCurve", json!("physics")),
        ("weather", json!(true)),
        ("cctMin", json!(2200)),
        ("cctMax", json!(6500)),
        ("extendCctBelowNative", json!(false)),
        ("extendCctAboveNative", json!(false)),
        ("intensityMin", json!(3)),
        ("intensityMax", json!(25)),
        ("latitude", json!(38.5)),
        ("longitude", json!(-122.5)),
    ] {
        assert_eq!(saved[key], value, "{key}");
    }
    let content = std::fs::read_to_string(&plist).unwrap();
    assert!(content.contains("<string>--curve</string><string>physics</string>"));
    assert!(content.contains("<key>StartInterval</key><integer>120</integer>"));
    let path = plist.display();
    assert_eq!(
        *settings.launchctl.borrow(),
        vec![format!("unload {path}"), format!("load {path}")]
    );
}

#[test]
fn rejects_inconsistent_bounds_before_saving() {
    let home = temp();
    let settings = Settings::new(json!({}));
    let error = settings
        .update(
            json!({ "cctMin": 7000, "cctMax": 3000 }),
            home.path(),
            None,
            false,
            None,
        )
        .unwrap_err();
    assert!(error.contains("cctMin must be <= cctMax"), "{error}");
    assert_eq!(*settings.saves.borrow(), 0);
    let error = settings
        .update(json!({ "latitude": 10 }), home.path(), None, false, None)
        .unwrap_err();
    assert_eq!(
        error,
        "Latitude and longitude must both be set or both be automatic"
    );
}

#[test]
fn persistently_disables_an_installed_agent() {
    let home = temp();
    let plist = agent(
        home.path(),
        "<string>--curve</string><string>cie-daylight</string><key>StartInterval</key><integer>60</integer>",
    );
    let settings = Settings::new(json!({}));
    settings
        .update(
            json!({ "enabled": false }),
            home.path(),
            Some(Platform::Launchd),
            true,
            None,
        )
        .unwrap();
    assert_eq!(
        *settings.launchctl.borrow(),
        vec![format!("unload -w {}", plist.display())]
    );
}

#[test]
fn updates_and_controls_a_linux_user_systemd_timer() {
    let home = temp();
    let units = home.path().join(".config/systemd/user");
    std::fs::create_dir_all(&units).unwrap();
    let service_path = units.join("amaran-circadian.service");
    let timer_path = units.join("amaran-circadian.timer");
    std::fs::write(
        &service_path,
        "[Service]\nExecStart=/usr/local/bin/amaran-cli auto-cct --backend ble --service-mode --curve cie-daylight\n",
    )
    .unwrap();
    std::fs::write(&timer_path, "[Timer]\nOnBootSec=45s\nOnUnitActiveSec=60s\n").unwrap();
    let settings = Settings::new(json!({ "backend": "ble" }));
    settings
        .update(
            json!({ "enabled": true, "intervalSeconds": 120, "curve": "physics" }),
            home.path(),
            Some(Platform::Systemd),
            true,
            None,
        )
        .unwrap();
    assert!(
        std::fs::read_to_string(&service_path)
            .unwrap()
            .contains("--curve physics")
    );
    let timer = std::fs::read_to_string(&timer_path).unwrap();
    assert!(timer.contains("OnActiveSec=45s"));
    assert!(!timer.contains("OnBootSec="));
    assert!(timer.contains("OnUnitActiveSec=120s"));
    assert_eq!(
        *settings.systemctl.borrow(),
        vec!["daemon-reload", "restart amaran-circadian.timer"]
    );
}

#[test]
fn stores_daemon_runner_settings_without_touching_launchd_or_systemd() {
    let home = temp();
    let settings = Settings::new(
        json!({ "backend": "ble", "circadianDaemon": { "enabled": true, "intervalSeconds": 60 } }),
    );
    settings
        .update(
            json!({ "enabled": false, "intervalSeconds": 300, "curve": "physics" }),
            home.path(),
            Some(Platform::Systemd),
            true,
            None,
        )
        .unwrap();
    assert_eq!(
        settings.json()["circadianDaemon"],
        json!({ "enabled": false, "intervalSeconds": 300 })
    );
    assert_eq!(settings.json()["defaultCurve"], json!("physics"));
    assert!(settings.systemctl.borrow().is_empty());
    assert!(settings.launchctl.borrow().is_empty());
}

#[test]
fn service_installer_and_settings_edge_cases() {
    let root = temp();
    let runner = Recorder::default();
    let env = env(root.path(), Platform::Launchd, &runner);
    assert_eq!(service::install(&env, "5000000000", "hann"), 1);
    assert_eq!(service::install(&env, "60", "hann"), 0);
    assert!(
        root.path()
            .join("home/Library/LaunchAgents/com.hmmfn.amaran.circadian-service.plist")
            .exists()
    );

    let encoded =
        "<key>ProgramArguments</key>\n<array>\n<string>/opt/a&amp;b/amaran-cli</string>\n</array>";
    assert_eq!(
        plist_program(encoded).as_deref(),
        Some("/opt/a&b/amaran-cli")
    );
    let self_closing =
        "<key>ProgramArguments</key><array/><key>Other</key><array><string>/bad</string></array>";
    assert!(plist_program(self_closing).is_none());

    let units = root.path().join("home/.config/systemd/user");
    std::fs::create_dir_all(&units).unwrap();
    let orphan_service = units.join("amaran-circadian.service");
    std::fs::write(
        &orphan_service,
        "[Service]\nEnvironment=X=--curve-dir\nExecStart=/bin/amaran-cli auto-cct --curve cie-daylight\n",
    )
    .unwrap();
    let sys_env = self::env(root.path(), Platform::Systemd, &runner);
    assert_eq!(service::uninstall(&sys_env), 0);
    assert!(!orphan_service.exists());

    let settings = Settings::new(json!({}));
    let err = settings
        .update(json!({ "bogus": 1 }), root.path(), None, false, None)
        .unwrap_err();
    assert!(
        err.contains("Unrecognized key(s) in object: 'bogus'"),
        "{err}"
    );
    let cap_err = settings
        .update(
            json!({ "circadianMaxByLight": { "desk": 101 } }),
            root.path(),
            None,
            false,
            Some(&["desk"]),
        )
        .unwrap_err();
    assert!(
        cap_err.contains("Number must be less than or equal to 100"),
        "{cap_err}"
    );
    let ws_err = settings
        .update(
            json!({ "circadianMaxByLight": { " desk ": 42 } }),
            root.path(),
            None,
            false,
            Some(&["desk"]),
        )
        .unwrap_err();
    assert!(ws_err.contains("Unknown circadian fixture"), "{ws_err}");
    settings
        .update(
            json!({ "circadianMaxByLight": { "desk": 42 } }),
            root.path(),
            None,
            false,
            Some(&["desk"]),
        )
        .unwrap();
    assert_eq!(
        settings.json()["circadianMaxByLight"],
        json!({ "desk": 42 })
    );
}

#[test]
fn read_file_tail_reads_only_end_of_large_service_logs() {
    let dir = temp();
    let empty = dir.path().join("empty.log");
    std::fs::write(&empty, "").unwrap();
    assert_eq!(service::read_file_tail(&empty, 64 * 1024).unwrap(), "");

    let big = dir.path().join("big.log");
    let mut content = "[2026-01-01T00:00:00Z] filler log line\n".repeat(4000);
    content.push_str("tail-a\ntail-b\ntail-c\n");
    std::fs::write(&big, content).unwrap();
    let tail = service::read_file_tail(&big, 64 * 1024).unwrap();
    let lines: Vec<&str> = tail.trim().split('\n').collect();
    assert_eq!(lines[lines.len() - 3..], ["tail-a", "tail-b", "tail-c"]);
}
