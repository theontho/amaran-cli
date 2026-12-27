//! Golden vectors generated from the TypeScript implementation by `tests/fixtures/generate-golden.mts`:
//!
//! ```sh
//! cd <repo root>
//! TZ=America/New_York npx tsx rust/crates/amaran-circadian/tests/fixtures/generate-golden.mts \
//!   rust/crates/amaran-circadian/tests/fixtures/ny.json
//! SUBSET=1 TZ=Asia/Kolkata npx tsx rust/crates/amaran-circadian/tests/fixtures/generate-golden.mts \
//!   rust/crates/amaran-circadian/tests/fixtures/kolkata.json
//! ```
//!
//! Integers (rounded CCT, intensity, lux, times in ms) must match exactly. Raw floats (sun altitude, curve factors)
//! are compared with a 1e-12 relative tolerance: V8's trig/exp/pow differ from Rust's in the last bit for a small
//! fraction of inputs, which `float_mismatch_counts` bounds.

use amaran_circadian::curves::{self, RealisticFactors};
use amaran_circadian::weather::WeatherCachePaths;
use amaran_circadian::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::Value;
use std::cell::Cell;
use std::sync::OnceLock;

fn load(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json")
}

fn ny() -> &'static Value {
    static V: OnceLock<Value> = OnceLock::new();
    V.get_or_init(|| load("ny.json"))
}

thread_local! {
    static INEXACT: Cell<usize> = const { Cell::new(0) };
    static COMPARED: Cell<usize> = const { Cell::new(0) };
}

#[track_caller]
fn assert_num(actual: f64, expected: &Value, what: &str) {
    match expected.as_f64() {
        None => assert!(
            expected.is_null() && actual.is_nan(),
            "{what}: expected {expected}, got {actual}"
        ),
        Some(e) => {
            COMPARED.with(|c| c.set(c.get() + 1));
            if actual.to_bits() != e.to_bits() && !(actual == 0.0 && e == 0.0) {
                INEXACT.with(|c| c.set(c.get() + 1));
                if std::env::var("SHOW_INEXACT").is_ok() {
                    eprintln!("INEXACT {what}: expected {e:e}, got {actual:e}");
                }
                let tol = 1e-12 * e.abs().max(1e-300);
                assert!(
                    (actual - e).abs() <= tol,
                    "{what}: expected {e}, got {actual}"
                );
            }
        }
    }
}

#[track_caller]
fn assert_opt(actual: Option<f64>, expected: &Value, what: &str) {
    match actual {
        None => assert!(expected.is_null(), "{what}: expected {expected}, got None"),
        Some(a) => assert_num(a, expected, what),
    }
}

#[track_caller]
fn assert_result(r: &CctResult, expected: &Value, what: &str) {
    let e = expected.as_array().expect("result array");
    assert_num(r.cct, &e[0], &format!("{what} cct"));
    assert_num(r.intensity, &e[1], &format!("{what} intensity"));
    assert_opt(r.light_output, &e[2], &format!("{what} lightOutput"));
    assert_opt(r.max_daily_output, &e[3], &format!("{what} maxDailyOutput"));
}

fn ts(v: &Value) -> Timestamp {
    Timestamp::from_millisecond(v.as_i64().expect("ms")).expect("timestamp")
}

fn opt_ms(t: Option<Timestamp>) -> Value {
    t.map(|t| Value::from(t.as_millisecond()))
        .unwrap_or(Value::Null)
}

fn max_lux(v: &Value) -> Option<MaxLux> {
    if v.is_null() {
        None
    } else {
        Some(serde_json::from_value(v.clone()).expect("maxLux"))
    }
}

fn weather(v: &Value) -> Option<WeatherOptions> {
    if v.is_null() {
        return None;
    }
    Some(WeatherOptions {
        cloud_cover: v["cloudCover"].as_f64(),
        precipitation: v["precipitation"]
            .as_str()
            .map(Precipitation::parse_lenient),
    })
}

fn preset(v: &Value) -> CctOptions {
    CctOptions {
        cct_min_k: v["cctMinK"].as_f64(),
        cct_max_k: v["cctMaxK"].as_f64(),
        intensity_min_pct: v["intensityMinPct"].as_f64(),
        intensity_max_pct: v["intensityMaxPct"].as_f64(),
        weather: weather(&v["weather"]),
        max_lux: max_lux(&v["maxLux"]),
        simulation_max_lux: v["simulationMaxLux"].as_f64(),
    }
}

fn curve(v: &Value) -> CurveType {
    parse_curve_type(v.as_str().expect("curve")).expect("valid curve")
}

#[test]
fn sun_times_and_positions() {
    let cases = ny()["sun"].as_array().unwrap();
    for case in cases {
        let (lat, lon, t) = (
            case["lat"].as_f64().unwrap(),
            case["lon"].as_f64().unwrap(),
            ts(&case["t"]),
        );
        let times = get_times(t, lat, lon);
        for (key, value) in times.entries() {
            assert_eq!(
                opt_ms(value),
                case["times"][key],
                "{key} at {t} {lat},{lon}"
            );
        }
        let pos = get_position(t, lat, lon);
        assert_num(pos.altitude, &case["altitude"], "altitude");
        assert_num(pos.azimuth, &case["azimuth"], "azimuth");
    }
    assert!(cases.len() > 500);
}

#[test]
fn time_based_curves() {
    for case in ny()["curves"].as_array().unwrap() {
        let x = case["x"].as_f64().unwrap();
        for c in CurveType::ALL {
            assert_num(
                curves::curve_function(c)(x),
                &case["vals"][c.as_str()],
                c.as_str(),
            );
        }
    }
}

#[test]
fn altitude_models() {
    let check = |f: RealisticFactors, e: &Value, what: &str| {
        for (i, v) in f.to_array().iter().enumerate() {
            assert_num(*v, &e[i], &format!("{what}[{i}]"));
        }
    };
    let cloudy = |c: f64| WeatherOptions {
        cloud_cover: Some(c),
        precipitation: None,
    };
    for case in ny()["realistic"].as_array().unwrap() {
        let (a, m) = (case["alt"].as_f64().unwrap(), case["max"].as_f64().unwrap());
        check(curves::realistic_sun_altitude(a, m), &case["sun"], "sun");
        check(curves::realistic_cie_daylight(a, m), &case["cie"], "cie");
        check(
            curves::realistic_perez_daylight(a, m),
            &case["perez"],
            "perez",
        );
        check(
            curves::realistic_physics_daylight(a, m, None),
            &case["physics"],
            "physics",
        );
        check(
            curves::realistic_physics_daylight(a, m, Some(&cloudy(0.3))),
            &case["physics30"],
            "physics30",
        );
        check(
            curves::realistic_physics_daylight(a, m, Some(&cloudy(1.7))),
            &case["physics100"],
            "physics100",
        );
        check(
            curves::realistic_blackbody_daylight(a, m),
            &case["blackbody"],
            "blackbody",
        );
        check(curves::realistic_hazy_daylight(a, m), &case["hazy"], "hazy");
    }
}

#[test]
fn calculate_cct_matches_typescript() {
    let presets: Vec<CctOptions> = ny()["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(preset)
        .collect();
    let cases = ny()["cct"].as_array().unwrap();
    for case in cases {
        let (lat, lon, t) = (
            case["lat"].as_f64().unwrap(),
            case["lon"].as_f64().unwrap(),
            ts(&case["t"]),
        );
        let opts = &presets[case["preset"].as_u64().unwrap() as usize];
        let r = calculate_cct(lat, lon, t, opts, curve(&case["curve"]));
        assert_result(&r, &case["result"], &format!("{case}"));
    }
    assert!(cases.len() > 10_000);
}

#[test]
fn calculate_cct_at_sun_time_boundaries() {
    for case in ny()["edges"].as_array().unwrap() {
        let (lat, lon, t) = (
            case["lat"].as_f64().unwrap(),
            case["lon"].as_f64().unwrap(),
            ts(&case["t"]),
        );
        let r = calculate_cct(lat, lon, t, &CctOptions::default(), curve(&case["curve"]));
        assert_result(&r, &case["result"], &format!("{case}"));
    }
}

struct OfflineDeps {
    weather: Option<WeatherOptions>,
}

impl CurrentCctDeps for OfflineDeps {
    async fn fetch_json(&self, _url: &str) -> Result<Value, DaylightError> {
        Err(DaylightError::Http("offline".into()))
    }
    fn location_from_ip(&self, _ip: Option<&str>) -> Result<Option<Location>, DaylightError> {
        Ok(None)
    }
    async fn weather_data(
        &self,
        _lat: f64,
        _lon: f64,
        _time: Timestamp,
    ) -> Result<WeatherData, DaylightError> {
        let w = self
            .weather
            .ok_or_else(|| DaylightError::Http("weather service unavailable".into()))?;
        Ok(WeatherData {
            cloud_cover: w.cloud_cover.unwrap_or(0.0),
            precipitation: w.precipitation.unwrap_or_default(),
            raw: None,
            source: weather::WeatherSource::Api,
            description: None,
            effective_time: None,
            data_timestamp: None,
            temp_c: None,
        })
    }
}

fn current_options(v: &Value, time: Timestamp) -> CurrentCctOptions {
    CurrentCctOptions {
        lat: v["lat"].as_f64(),
        lon: v["lon"].as_f64(),
        ip: None,
        time: Some(time),
        curve: v["curve"].as_str().map(str::to_string),
        max_lux: v["maxLux"].as_str().map(str::to_string),
        cloud_cover: match &v["cloudCover"] {
            Value::String(s) => Some(CloudCoverInput::Text(s.clone())),
            Value::Number(n) => Some(CloudCoverInput::Number(n.as_f64().unwrap())),
            _ => None,
        },
        precipitation: v["precipitation"]
            .as_str()
            .map(Precipitation::parse_lenient),
        weather: v["weather"].as_bool(),
    }
}

#[tokio::test]
async fn calculate_current_cct_matches_typescript() {
    let deps = OfflineDeps { weather: None };
    for case in ny()["current"].as_array().unwrap() {
        let settings: DaylightSettings = serde_json::from_value(case["config"].clone()).unwrap();
        let time: Timestamp = case["t"].as_str().unwrap().parse().unwrap();
        let options = current_options(&case["options"], time);
        let what = format!("{case}");
        let result = calculate_current_cct(&options, &settings, &deps).await;
        if let Some(err) = case["r"]["err"].as_str() {
            assert_eq!(result.unwrap_err().to_string(), err, "{what}");
            continue;
        }
        let e = &case["r"]["ok"];
        let r = result.unwrap_or_else(|err| panic!("{what}: {err}"));
        assert_num(r.lat, &e["lat"], &what);
        assert_num(r.lon, &e["lon"], &what);
        assert_eq!(r.source, e["source"].as_str().unwrap(), "{what}");
        assert_eq!(
            r.curve_type.key(),
            e["curveType"].as_str().unwrap(),
            "{what}"
        );
        assert_result(&r.result, &e["result"], &what);
        assert_num(r.percent, &e["percent"], &what);
        assert_eq!(
            r.mode_description,
            e["modeDescription"].as_str().unwrap(),
            "{what}"
        );
        assert_eq!(
            serde_json::to_value(r.weather_options).unwrap(),
            e["weatherOptions"],
            "{what}"
        );
        assert_eq!(
            r.weather_source.as_str(),
            e["weatherSource"].as_str().unwrap(),
            "{what}"
        );
        assert_eq!(max_lux(&e["systemMaxLux"]), r.system_max_lux, "{what}");
        assert_opt(r.limit_max_lux, &e["limitMaxLux"], &what);
        assert_opt(r.effective_max_lux, &e["effectiveMaxLux"], &what);
        match (&r.original_result, &e["originalResult"]) {
            (None, Value::Null) => {}
            (Some(o), expected) => assert_result(o, expected, &what),
            (None, expected) => panic!("{what}: expected originalResult {expected}"),
        }
        let warnings: Vec<Value> = r.warnings.iter().map(|w| Value::from(w.as_str())).collect();
        assert_eq!(Value::from(warnings), e["warnings"], "{what}");
    }
}

#[tokio::test]
async fn current_cct_with_auto_weather() {
    for case in ny()["weatherCurrent"].as_array().unwrap() {
        let deps = OfflineDeps {
            weather: weather(&case["weather"]),
        };
        let options = CurrentCctOptions {
            lat: Some(40.7128),
            lon: Some(-74.006),
            weather: Some(true),
            time: Some("2025-06-21T15:00:00Z".parse().unwrap()),
            ..Default::default()
        };
        let r = calculate_current_cct(&options, &DaylightSettings::default(), &deps)
            .await
            .unwrap();
        assert_result(&r.result, &case["result"], "weather");
        assert_num(r.percent, &case["percent"], "percent");
        assert_eq!(r.weather_source.as_str(), case["weatherSource"]);
        assert_eq!(
            r.weather_data_source.as_deref(),
            case["weatherDataSource"].as_str()
        );
    }
}

#[test]
fn parse_helpers_match_typescript() {
    for case in ny()["parseMaxLuxMap"].as_array().unwrap() {
        let parsed = parse_max_lux_map(case["input"].as_str().unwrap());
        // JSON.stringify writes Infinity as null.
        let expected = case["output"].as_object().map(|m| {
            MaxLux::from_pairs(
                m.iter()
                    .map(|(k, v)| (k.parse().unwrap(), v.as_f64().unwrap_or(f64::INFINITY))),
            )
        });
        assert_eq!(parsed, expected, "{case}");
    }
    for case in ny()["interpolate"].as_array().unwrap() {
        let Some(MaxLux::Map(points)) = max_lux(&case["map"]).or(Some(MaxLux::Map(vec![]))) else {
            unreachable!()
        };
        assert_num(
            interpolate_max_lux(case["cct"].as_f64().unwrap(), &points),
            &case["out"],
            &format!("{case}"),
        );
    }
    for case in ny()["parseStrictNumber"].as_array().unwrap() {
        let r = parse_strict_number(case["input"].as_str().unwrap(), "value");
        match (&r, case["r"]["ok"].as_f64()) {
            (Ok(v), Some(e)) => assert_eq!(*v, e, "{case}"),
            (Err(err), None) => assert_eq!(err.to_string(), case["r"]["err"].as_str().unwrap()),
            _ => panic!("{case}: {r:?}"),
        }
    }
    for case in ny()["parseCloudCover"].as_array().unwrap() {
        let r = parse_cloud_cover(case["input"].as_str().unwrap());
        match (&r, case["r"]["ok"].as_f64()) {
            (Ok(v), Some(e)) => assert_eq!(*v, e, "{case}"),
            (Err(err), None) => assert_eq!(err.to_string(), case["r"]["err"].as_str().unwrap()),
            _ => panic!("{case}: {r:?}"),
        }
    }
}

#[test]
fn privacy_formatting_matches_typescript() {
    for case in ny()["privacy"].as_array().unwrap() {
        let (lat, lon, src) = (
            case["lat"].as_f64().unwrap(),
            case["lon"].as_f64().unwrap(),
            case["src"].as_str().unwrap(),
        );
        assert_eq!(
            format_coordinate(lat, true),
            case["coordOff"].as_str().unwrap()
        );
        assert_eq!(
            format_coordinate(lat, false),
            case["coordOn"].as_str().unwrap()
        );
        assert_eq!(format_source(src, false), case["srcOn"].as_str().unwrap());
        assert_eq!(
            format_location(lat, lon, src, false),
            case["locOn"].as_str().unwrap()
        );
        assert_eq!(
            format_location(lat, lon, src, true),
            case["locOff"].as_str().unwrap()
        );
    }
}

#[test]
fn automatic_cct_matches_typescript() {
    for case in ny()["autoCct"].as_array().unwrap() {
        let settings: DaylightSettings = serde_json::from_value(case["cfg"].clone()).unwrap();
        let backend = if case["backend"] == "ble" {
            LightBackend::Ble
        } else {
            LightBackend::Other
        };
        let out = automatic_cct_for_device(
            case["target"].as_f64().unwrap(),
            backend,
            case["min"].as_f64(),
            case["max"].as_f64(),
            &settings,
        );
        assert_num(out, &case["out"], &format!("{case}"));
    }
}

fn schedule_options(v: &Value) -> MakeScheduleOptions {
    MakeScheduleOptions {
        lat: v["lat"].as_str().map(str::to_string),
        lon: v["lon"].as_str().map(str::to_string),
        date: v["date"].as_str().map(str::to_string),
        interval_minutes: v["intervalMinutes"].as_f64(),
        curves: v["curves"].as_str().map(str::to_string),
        include_special_times: v["includeSpecialTimes"].as_bool(),
        buffer_minutes: v["bufferMinutes"].as_f64(),
        start_time: v["startTime"].as_str().map(|s| s.parse().unwrap()),
        end_time: v["endTime"].as_str().map(|s| s.parse().unwrap()),
        simulation_steps: None,
        cloud_cover: v["cloudCover"].as_str().map(CloudCoverInput::from),
        precipitation: v["precipitation"].as_str().map(str::to_string),
        max_lux_limit: v["maxLuxLimit"].as_f64(),
    }
}

async fn check_schedules(fixture: &Value) {
    let tz = TimeZone::get(fixture["tz"].as_str().unwrap()).unwrap();
    let deps = OfflineDeps { weather: None };
    for case in fixture["schedules"].as_array().unwrap() {
        let settings: DaylightSettings = serde_json::from_value(case["cfg"].clone()).unwrap();
        let what = format!("{}", case["opts"]);
        let result = make_schedule(&schedule_options(&case["opts"]), &settings, &deps, &tz).await;
        if let Some(err) = case["err"].as_str() {
            assert_eq!(result.unwrap_err().to_string(), err, "{what}");
            continue;
        }
        let s = result.unwrap_or_else(|e| panic!("{what}: {e}"));
        let e = &case["ok"];
        assert_num(s.lat, &e["lat"], &what);
        assert_num(s.lon, &e["lon"], &what);
        assert_eq!(Value::from(s.date.as_millisecond()), e["date"], "{what}");
        assert_eq!(s.source, e["source"].as_str().unwrap());
        let curves: Vec<&str> = s.curves.iter().map(|c| c.key()).collect();
        assert_eq!(
            serde_json::to_value(&curves).unwrap(),
            e["curves"],
            "{what}"
        );
        for (key, value) in s.times.entries() {
            assert_eq!(opt_ms(value), e["times"][key], "{what} {key}");
        }
        let points = e["points"].as_array().unwrap();
        assert_eq!(s.points.len(), points.len(), "{what}");
        for (p, ep) in s.points.iter().zip(points) {
            assert_eq!(Value::from(p.time.as_millisecond()), ep["time"], "{what}");
            assert_eq!(Value::from(p.is_special), ep["isSpecial"]);
            assert_eq!(
                p.event_name.map(Value::from).unwrap_or(Value::Null),
                ep["eventName"]
            );
            for c in &s.curves {
                assert_result(
                    &p.values[c],
                    &ep["values"][c.key()],
                    &format!("{what} {}", p.time),
                );
            }
        }
        let text = &case["text"];
        let render = |csv, privacy_off, interval: Option<&str>| {
            text_schedule(
                &s,
                &TextScheduleOptions {
                    csv,
                    privacy_off,
                    interval: interval.map(str::to_string),
                    color: false,
                },
                &tz,
            )
        };
        let interval = case["opts"]["intervalMinutes"]
            .as_f64()
            .map(amaran_circadian::js::number_to_string);
        assert_eq!(
            render(true, false, None),
            text["csv"].as_str().unwrap(),
            "{what}"
        );
        assert_eq!(
            render(false, false, Some(interval.as_deref().unwrap_or("30"))),
            text["plain"].as_str().unwrap(),
            "{what}"
        );
        assert_eq!(
            render(false, true, Some("1")),
            text["plainPrivacyOff"].as_str().unwrap(),
            "{what}"
        );
        assert_eq!(
            render(false, false, None),
            text["plainNoInterval"].as_str().unwrap(),
            "{what}"
        );
    }
}

#[tokio::test]
async fn schedules_match_typescript_new_york() {
    check_schedules(ny()).await;
}

#[tokio::test]
async fn schedules_match_typescript_kolkata() {
    check_schedules(&load("kolkata.json")).await;
}

struct FailingHttp;

impl HttpClient for FailingHttp {
    async fn get(
        &self,
        _url: &str,
        _headers: &[(&str, &str)],
    ) -> Result<HttpResponse, DaylightError> {
        Err(DaylightError::Http("offline".into()))
    }
}

async fn check_weather(fixture: &Value) {
    let tz = TimeZone::get(fixture["tz"].as_str().unwrap()).unwrap();
    for case in fixture["weather"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let paths = WeatherCachePaths::new(&dir.path().join("config"), None);
        std::fs::create_dir_all(paths.cache.parent().unwrap()).unwrap();
        std::fs::write(&paths.cache, case["cache"].to_string()).unwrap();
        let ctx = WeatherContext {
            paths,
            time_zone: tz.clone(),
            timeout: std::time::Duration::from_secs(1),
            now: Some(ts(&case["now"])),
        };
        let w = get_weather_data(
            &FailingHttp,
            &ctx,
            case["lat"].as_f64().unwrap(),
            case["lon"].as_f64().unwrap(),
            ts(&case["date"]),
        )
        .await;
        let e = &case["result"];
        let what = format!("{} {}", case["date"], case["lat"]);
        assert_num(w.cloud_cover, &e["cloudCover"], &what);
        assert_eq!(
            w.precipitation.as_str(),
            e["precipitation"].as_str().unwrap(),
            "{what}"
        );
        assert_eq!(w.source.as_str(), e["source"].as_str().unwrap(), "{what}");
        assert_eq!(
            w.description.as_deref(),
            e["description"].as_str(),
            "{what}"
        );
        assert_eq!(
            w.effective_time.as_deref(),
            e["effectiveTime"].as_str(),
            "{what}"
        );
        assert_eq!(w.temp_c.as_deref(), e["temp_C"].as_str(), "{what}");
        assert_eq!(w.data_timestamp, e["dataTimestamp"].as_i64(), "{what}");
    }
}

#[tokio::test]
async fn weather_cache_and_forecast_match_typescript_new_york() {
    check_weather(ny()).await;
}

#[tokio::test]
async fn weather_cache_and_forecast_match_typescript_kolkata() {
    check_weather(&load("kolkata.json")).await;
}

/// Nearly every float is bit-identical to Node; the rest are last-bit differences in transcendental
/// functions. The share depends on the platform libm (about 0.1% with glibc, less on macOS), so
/// this only guards against a systematic drift; every value is still checked against a tolerance.
#[test]
fn float_mismatch_counts() {
    INEXACT.with(|c| c.set(0));
    COMPARED.with(|c| c.set(0));
    sun_times_and_positions();
    time_based_curves();
    altitude_models();
    calculate_cct_matches_typescript();
    calculate_cct_at_sun_time_boundaries();
    let (inexact, compared) = (INEXACT.with(Cell::get), COMPARED.with(Cell::get));
    eprintln!("{inexact} of {compared} float comparisons were not bit-identical");
    assert!(compared > 100_000);
    assert!(
        inexact * 100 < compared,
        "{inexact} of {compared} floats matched only within tolerance"
    );
}
