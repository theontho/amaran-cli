//! The status parts of `src/__tests__/circadianDashboardSettings.test.ts`
//! (`getCircadianDashboardStatus`); the settings parts are in `tests/service.rs`.

use amaran_circadian::{CurrentCctDeps, DaylightError, Location, WeatherData};
use amaran_cli::circadian_scheduler::{CircadianTarget, DaemonCircadianState};
use amaran_cli::config::Config;
use amaran_cli::dashboard_status::{StatusDeps, get_circadian_dashboard_status};
use amaran_cli::service::Platform;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use std::sync::Arc;

/// Every test config has coordinates and no weather, so nothing may reach the network.
struct Offline;

impl CurrentCctDeps for Offline {
    async fn fetch_json(&self, _url: &str) -> Result<Value, DaylightError> {
        panic!("network access in a test")
    }
    fn location_from_ip(&self, _ip: Option<&str>) -> Result<Option<Location>, DaylightError> {
        panic!("geoip lookup in a test")
    }
    async fn weather_data(
        &self,
        _lat: f64,
        _lon: f64,
        _time: Timestamp,
    ) -> Result<WeatherData, DaylightError> {
        panic!("weather lookup in a test")
    }
}

fn temp() -> tempfile::TempDir {
    let root = std::env::var_os("AMARAN_TEST_TMP").map_or_else(std::env::temp_dir, Into::into);
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new()
        .prefix("amaran-circadian-settings-")
        .tempdir_in(root)
        .unwrap()
}

fn config(value: Value) -> Config {
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn reads_the_last_target_from_the_previous_log_generation_right_after_a_rotation() {
    let root = temp();
    let home = root.path();
    let units = home.join(".config/systemd/user");
    let logs = home.join(".config/amaran-cli");
    std::fs::create_dir_all(&units).unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(
        units.join("amaran-circadian.service"),
        "[Service]\nExecStart=/usr/local/bin/amaran-cli auto-cct --backend ble --service-mode --curve cie-daylight\n",
    )
    .unwrap();
    std::fs::write(
        units.join("amaran-circadian.timer"),
        "[Timer]\nOnUnitActiveSec=60s\n",
    )
    .unwrap();
    std::fs::write(
        logs.join("circadian.log.1"),
        "[2026-12-07T06:00:00.000Z] Setting CCT to 3200K at 40% for active lights\n",
    )
    .unwrap();
    std::fs::write(
        logs.join("circadian.log"),
        "[2026-12-07T06:01:00.000Z] Circadian lighting service started\n",
    )
    .unwrap();
    let load = || {
        Ok(Some(Arc::new(config(
            json!({ "backend": "ble", "latitude": 37.8, "longitude": -122.4 }),
        ))))
    };
    let deps = StatusDeps {
        home: home.to_path_buf(),
        now: "2026-12-07T06:01:05.000Z".parse().unwrap(),
        tz: TimeZone::get("America/Los_Angeles").unwrap(),
        platform: Platform::Systemd,
        load_config: &load,
        is_service_loaded: &|| false,
        is_systemd_timer_active: &|| true,
        read_systemd_log: &|| panic!("the log file exists"),
        daemon_circadian: None,
    };

    let status = get_circadian_dashboard_status(&deps, &Offline)
        .await
        .unwrap();

    assert_eq!(status["service"]["runner"], "service");
    assert_eq!(status["service"]["lastRunAt"], "2026-12-07T06:00:00.000Z");
    assert_eq!(
        status["service"]["lastTarget"],
        json!({ "cct": 3200, "intensity": 40 })
    );
    assert_eq!(status["service"]["healthy"], true);
    assert_eq!(status["service"]["curve"], "cie-daylight");
    assert!(status.get("calculationError").is_none(), "{status}");
    let schedule = &status["schedule"];
    assert_eq!(schedule["date"], "2026-12-06");
    assert_eq!(schedule["timeZone"], "America/Los_Angeles");
    assert_eq!(schedule["points"].as_array().unwrap().len(), 97);
    assert_eq!(schedule["points"][0]["time"], "2026-12-06T08:00:00.000Z");
}

#[tokio::test]
async fn reports_the_daemon_runner_state_on_the_dashboard() {
    let load = || {
        Ok(Some(Arc::new(config(json!({
            "backend": "ble",
            "latitude": 37.8,
            "longitude": -122.4,
            "circadianDaemon": { "enabled": true, "intervalSeconds": 120 },
        })))))
    };
    let daemon = || DaemonCircadianState {
        enabled: true,
        interval_seconds: 120.0,
        last_run_at: Some("2026-12-07T18:00:00.000Z".into()),
        last_target: Some(CircadianTarget {
            cct: 4800.0,
            intensity: 72.0,
        }),
        last_error: Some("desk: BLE access response timed out".into()),
        ..DaemonCircadianState::default()
    };
    let deps = StatusDeps {
        home: "/nonexistent".into(),
        now: "2026-12-07T18:01:00.000Z".parse().unwrap(),
        tz: TimeZone::UTC,
        platform: Platform::Systemd,
        load_config: &load,
        is_service_loaded: &|| panic!("launchd must not be queried in daemon mode"),
        is_systemd_timer_active: &|| panic!("systemd must not be queried in daemon mode"),
        read_systemd_log: &|| panic!("systemd must not be queried in daemon mode"),
        daemon_circadian: Some(&daemon),
    };

    let status = get_circadian_dashboard_status(&deps, &Offline)
        .await
        .unwrap();

    let service = &status["service"];
    assert_eq!(service["runner"], "daemon");
    assert_eq!(service["installed"], true);
    assert_eq!(service["loaded"], true);
    assert_eq!(service["healthy"], true);
    assert_eq!(service["intervalSeconds"], 120);
    assert_eq!(service["lastRunAt"], "2026-12-07T18:00:00.000Z");
    assert_eq!(
        service["lastTarget"],
        json!({ "cct": 4800, "intensity": 72 })
    );
    assert_eq!(service["lastError"], "desk: BLE access response timed out");
    assert_eq!(status["settings"]["enabled"], true);
    assert_eq!(status["settings"]["intervalSeconds"], 120);
    assert_eq!(status["current"]["weatherSource"], "none");
}

#[tokio::test]
async fn reports_a_stale_daemon_run_as_unhealthy_and_a_configured_but_unscheduled_runner() {
    let load = || {
        Ok(Some(Arc::new(config(json!({
            "latitude": 37.8,
            "longitude": -122.4,
            "circadianDaemon": { "enabled": false },
        })))))
    };
    let deps = StatusDeps {
        home: "/nonexistent".into(),
        now: "2026-12-07T18:01:00.000Z".parse().unwrap(),
        tz: TimeZone::UTC,
        platform: Platform::Launchd,
        load_config: &load,
        is_service_loaded: &|| panic!("launchd must not be queried in daemon mode"),
        is_systemd_timer_active: &|| panic!("systemd must not be queried in daemon mode"),
        read_systemd_log: &|| panic!("systemd must not be queried in daemon mode"),
        daemon_circadian: None,
    };

    let status = get_circadian_dashboard_status(&deps, &Offline)
        .await
        .unwrap();

    assert_eq!(status["service"]["runner"], "daemon");
    assert_eq!(status["service"]["loaded"], false);
    assert_eq!(status["service"]["healthy"], false);
    assert_eq!(status["service"]["intervalSeconds"], 60);
    assert!(status["service"].get("lastRunAt").is_none());
    assert_eq!(status["settings"]["enabled"], false);
}

#[tokio::test]
async fn builds_multi_curve_circadian_schedule_table_with_sun_times_and_weather() {
    use amaran_cli::dashboard_status::get_circadian_schedule_table;
    use std::collections::BTreeMap;

    let load = || {
        Ok(Some(Arc::new(config(json!({
            "latitude": 37.7852,
            "longitude": -122.3874,
            "defaultCurve": "cie-daylight",
            "intensityMin": 5,
            "intensityMax": 25,
        })))))
    };
    let deps = StatusDeps {
        home: "/nonexistent".into(),
        now: "2026-06-21T18:00:00.000Z".parse().unwrap(),
        tz: TimeZone::get("America/Los_Angeles").unwrap(),
        platform: Platform::Launchd,
        load_config: &load,
        is_service_loaded: &|| false,
        is_systemd_timer_active: &|| false,
        read_systemd_log: &|| Ok(String::new()),
        daemon_circadian: None,
    };
    let query = BTreeMap::from([
        ("date".into(), "2026-06-21".into()),
        ("interval".into(), "60".into()),
        ("curves".into(), "hann,cie-daylight".into()),
        ("cloudCover".into(), "0.5".into()),
        ("precipitation".into(), "rain".into()),
    ]);

    let table = get_circadian_schedule_table(&deps, &Offline, &query)
        .await
        .unwrap();

    assert_eq!(table["date"], "2026-06-21");
    assert_eq!(table["intervalMinutes"], 60);
    assert_eq!(table["activeCurve"], "cie-daylight");
    assert_eq!(table["intensityLimit"], 25);
    assert_eq!(table["weather"]["mode"], "simulated");
    assert_eq!(table["weather"]["cloudCover"], 0.5);
    assert_eq!(table["weather"]["precipitation"], "rain");
    let curves: Vec<&str> = table["curves"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(curves, vec!["hann", "cie-daylight"]);
    let sun_codes: Vec<&str> = table["sunTimes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["code"].as_str().unwrap())
        .collect();
    assert!(sun_codes.contains(&"SR"));
    assert!(sun_codes.contains(&"SN"));
    assert!(sun_codes.contains(&"SS"));
    let noon = table["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["eventCode"] == "SN")
        .expect("solar noon row");
    assert!(
        noon["values"]["cie-daylight"]["appliedIntensity"]
            .as_f64()
            .unwrap()
            <= 25.0
    );
}

#[tokio::test]
async fn caches_daily_schedule_across_polls_and_matches_direct_calculations_with_and_without_max_lux()
 {
    use amaran_circadian::{CurrentCctOptions, calculate_current_cct};
    use amaran_cli::circadian::settings_from_config;

    let tz = TimeZone::get("America/Los_Angeles").unwrap();
    let base_now: Timestamp = "2026-09-13T20:00:00.000Z".parse().unwrap();

    for max_lux in [Value::Null, json!({ "2700": 9500, "5600": 15000 })] {
        let mut cfg_json = json!({
            "latitude": 37.7852,
            "longitude": -122.3874,
            "defaultCurve": "cie-daylight",
            "intensityMin": 5,
            "intensityMax": 25,
            "weather": false,
            "circadianDaemon": { "enabled": true, "intervalSeconds": 60 },
        });
        if !max_lux.is_null() {
            cfg_json["maxLux"] = max_lux;
        }
        let cfg = Arc::new(config(cfg_json.clone()));
        let load = || Ok(Some(Arc::clone(&cfg)));
        let make_deps = |now: Timestamp| StatusDeps {
            home: "/nonexistent".into(),
            now,
            tz: tz.clone(),
            platform: Platform::Launchd,
            load_config: &load,
            is_service_loaded: &|| false,
            is_systemd_timer_active: &|| false,
            read_systemd_log: &|| Ok(String::new()),
            daemon_circadian: None,
        };

        let s1 = get_circadian_dashboard_status(&make_deps(base_now), &Offline)
            .await
            .unwrap();
        let s2 = get_circadian_dashboard_status(
            &make_deps(Timestamp::from_millisecond(base_now.as_millisecond() + 10_000).unwrap()),
            &Offline,
        )
        .await
        .unwrap();
        assert_eq!(s1["schedule"], s2["schedule"]);

        let settings = settings_from_config(Some(&cfg));
        let mut uncapped = settings.clone();
        uncapped.intensity_max = Some(100.0);
        let points = s1["schedule"]["points"].as_array().unwrap();
        assert_eq!(points.len(), 97);
        for idx in [0usize, 32, 48, 64, 96] {
            let pt = &points[idx];
            let t: Timestamp = pt["time"].as_str().unwrap().parse().unwrap();
            let opts = CurrentCctOptions {
                lat: cfg.latitude,
                lon: cfg.longitude,
                time: Some(t),
                curve: Some("cie-daylight".into()),
                weather: Some(false),
                ..CurrentCctOptions::default()
            };
            let nat = calculate_current_cct(&opts, &uncapped, &Offline)
                .await
                .unwrap();
            let app = calculate_current_cct(&opts, &settings, &Offline)
                .await
                .unwrap();
            assert_eq!(pt["cct"].as_f64().unwrap(), nat.result.cct);
            assert_eq!(pt["intensity"].as_f64().unwrap(), nat.percent);
            assert_eq!(pt["appliedIntensity"].as_f64().unwrap(), app.percent);
        }

        // Changing intensityMax invalidates the cached daily schedule.
        let mut cfg_higher = cfg_json;
        cfg_higher["intensityMax"] = json!(60);
        let cfg2 = Arc::new(config(cfg_higher));
        let load2 = || Ok(Some(Arc::clone(&cfg2)));
        let deps2 = StatusDeps {
            home: "/nonexistent".into(),
            now: Timestamp::from_millisecond(base_now.as_millisecond() + 20_000).unwrap(),
            tz: tz.clone(),
            platform: Platform::Launchd,
            load_config: &load2,
            is_service_loaded: &|| false,
            is_systemd_timer_active: &|| false,
            read_systemd_log: &|| Ok(String::new()),
            daemon_circadian: None,
        };
        let s3 = get_circadian_dashboard_status(&deps2, &Offline)
            .await
            .unwrap();
        assert_eq!(s3["schedule"]["intensityLimit"], 60);
        let max_applied = s3["schedule"]["points"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["appliedIntensity"].as_f64())
            .fold(0.0f64, f64::max);
        assert!(max_applied > 25.0);
    }
}
