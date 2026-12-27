//! Ports of the TypeScript tests in `src/__tests__` that cover the daylight code (the pure parts; command wiring and
//! controller mocks stay with the CLI crate).

use amaran_circadian::schedule::simulation_range;
use amaran_circadian::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const NYC_LAT: f64 = 40.7128;
const NYC_LON: f64 = -74.006;
const MIN_CCT: f64 = 1700.0;
const MAX_CCT: f64 = 5500.0;
const MIN_API: f64 = 50.0;
const MAX_API: f64 = 1000.0;

fn t(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn ms(t: Timestamp, delta: i64) -> Timestamp {
    Timestamp::from_millisecond(t.as_millisecond() + delta).unwrap()
}

fn cct(time: Timestamp, opts: &CctOptions) -> CctResult {
    calculate_cct(NYC_LAT, NYC_LON, time, opts, CurveType::CieDaylight)
}

fn defaults() -> CctOptions {
    CctOptions::default()
}

// ---- cctUtil.test.ts ----

#[test]
fn uses_cie_daylight_by_default() {
    assert_eq!(constants::DEFAULT_CURVE, CurveType::CieDaylight);
}

#[test]
fn nyc_circadian_boundaries() {
    let times = get_times(t("2024-06-21T12:00:00Z"), NYC_LAT, NYC_LON);
    let (night_end, night, noon, sunset) = (
        times.night_end.unwrap(),
        times.night.unwrap(),
        times.solar_noon.unwrap(),
        times.sunset.unwrap(),
    );
    let at_min = |r: CctResult| {
        assert_eq!(r.cct, MIN_CCT);
        assert_eq!(r.intensity, MIN_API);
    };
    at_min(cct(ms(night_end, -60_000), &defaults()));
    at_min(cct(night_end, &defaults()));
    at_min(cct(night, &defaults()));
    at_min(cct(ms(night, 60_000), &defaults()));

    let r = cct(noon, &defaults());
    assert!(r.cct > MIN_CCT && r.cct <= MAX_CCT);
    assert_eq!(r.intensity, MAX_API);

    let quarter = ms(
        night_end,
        (noon.as_millisecond() - night_end.as_millisecond()) / 4,
    );
    let r = cct(quarter, &defaults());
    assert!(r.cct > MIN_CCT && r.cct < MAX_CCT && r.intensity > MIN_API && r.intensity < MAX_API);

    let afternoon = ms(noon, (sunset.as_millisecond() - noon.as_millisecond()) / 2);
    let r = cct(afternoon, &defaults());
    assert!(r.cct > MIN_CCT && r.cct < MAX_CCT && r.intensity > MIN_API && r.intensity < MAX_API);
}

#[test]
fn midnight_and_other_locations() {
    let r = cct(t("2024-06-21T04:00:00Z"), &defaults());
    assert_eq!(
        (r.cct, r.intensity, r.light_output),
        (MIN_CCT, MIN_API, Some(0.0))
    );

    let r = calculate_cct(
        51.5074,
        -0.1278,
        t("2024-06-21T12:00:00Z"),
        &defaults(),
        CurveType::CieDaylight,
    );
    assert!((MIN_CCT..=MAX_CCT).contains(&r.cct) && (MIN_API..=MAX_API).contains(&r.intensity));

    let r = cct(Timestamp::now(), &defaults());
    assert!((MIN_CCT..=MAX_CCT).contains(&r.cct) && (MIN_API..=MAX_API).contains(&r.intensity));

    let r = cct(t("2024-06-21T12:00:00Z"), &defaults());
    assert_eq!(r.cct.fract(), 0.0);
    assert_eq!(r.intensity.fract(), 0.0);
    assert!(r.light_output.is_some());
}

#[test]
fn intensity_stays_in_range() {
    let base = t("2024-06-21T00:00:00Z");
    for hour in 0..24 {
        let i = cct(ms(base, hour * 3_600_000), &defaults()).intensity;
        assert!((MIN_API..=MAX_API).contains(&i));
    }
    for day in [
        "2024-03-20T00:00:00Z",
        "2024-06-21T00:00:00Z",
        "2024-09-22T00:00:00Z",
        "2024-12-21T00:00:00Z",
    ] {
        for (lat, lon) in [(40.7128, -74.006), (51.5074, -0.1278), (-33.8688, 151.2093)] {
            for h in [0, 6, 12, 18] {
                let r = calculate_cct(
                    lat,
                    lon,
                    ms(t(day), h * 3_600_000),
                    &defaults(),
                    CurveType::CieDaylight,
                );
                assert!((MIN_API..=MAX_API).contains(&r.intensity));
            }
        }
    }
}

#[test]
fn max_lux_respects_intensity_bounds() {
    let noon = t("2024-06-21T16:00:00Z");
    let r = cct(
        noon,
        &CctOptions {
            intensity_min_pct: Some(10.0),
            max_lux: Some(MaxLux::Single(1_000_000.0)),
            ..defaults()
        },
    );
    assert!(r.intensity >= 100.0 && r.intensity < 150.0);
    let r = cct(
        noon,
        &CctOptions {
            intensity_max_pct: Some(80.0),
            max_lux: Some(MaxLux::Single(5000.0)),
            ..defaults()
        },
    );
    assert_eq!(r.intensity, 800.0);
}

#[test]
fn light_output_seasonal_variation() {
    let summer = cct(t("2024-06-21T16:00:00Z"), &defaults());
    let winter = cct(t("2024-12-21T17:00:00Z"), &defaults());
    assert!(summer.light_output > winter.light_output);
    assert!(winter.light_output.unwrap() > 0.0);
    assert_eq!(
        cct(t("2024-06-21T04:00:00Z"), &defaults()).light_output,
        Some(0.0)
    );
}

fn with_weather(cloud: f64, precipitation: Option<Precipitation>) -> CctOptions {
    CctOptions {
        weather: Some(WeatherOptions {
            cloud_cover: Some(cloud),
            precipitation,
        }),
        ..defaults()
    }
}

#[test]
fn weather_modifiers() {
    let noon = t("2024-06-21T16:00:00Z");
    let clear = cct(noon, &with_weather(0.0, None));
    let cloudy = cct(noon, &with_weather(0.5, None));
    let overcast = cct(noon, &with_weather(1.0, None));
    assert!(cloudy.intensity < clear.intensity && overcast.intensity < cloudy.intensity);
    assert!(
        cloudy.light_output < clear.light_output && overcast.light_output < cloudy.light_output
    );

    let phys = |c| {
        calculate_cct(
            NYC_LAT,
            NYC_LON,
            noon,
            &with_weather(c, None),
            CurveType::Physics,
        )
    };
    assert!((phys(1.0).cct - 6500.0).abs() < (phys(0.0).cct - 6500.0).abs());

    let none = cct(noon, &with_weather(0.5, Some(Precipitation::None)));
    let rain = cct(noon, &with_weather(0.5, Some(Precipitation::Rain)));
    assert!(rain.intensity < none.intensity);
}

// ---- weatherPhysics.test.ts ----

#[test]
fn physics_curve_with_clouds() {
    let noon = t("2024-03-21T12:00:00Z");
    let morning = t("2024-03-21T08:00:00Z");
    let calc = |time, min, max, cloud: Option<f64>| {
        let opts = CctOptions {
            cct_min_k: min,
            cct_max_k: max,
            weather: cloud.map(|c| WeatherOptions {
                cloud_cover: Some(c),
                precipitation: None,
            }),
            ..defaults()
        };
        calculate_cct(0.0, 0.0, time, &opts, CurveType::Physics)
    };
    let base = calc(noon, Some(2700.0), Some(6500.0), None);
    assert!(base.cct > 6000.0 && base.intensity > 90.0);

    let clear = calc(morning, Some(2000.0), Some(6500.0), Some(0.0));
    let half = calc(morning, Some(2000.0), Some(6500.0), Some(0.5));
    let full = calc(morning, Some(2000.0), Some(6500.0), Some(1.0));
    assert!(full.cct > clear.cct);
    assert!((full.cct - 6500.0).abs() <= 50.0);
    assert!(half.cct > clear.cct && half.cct < full.cct);

    let clear_noon = calc(noon, None, None, Some(0.0));
    let cloudy_noon = calc(noon, None, None, Some(1.0));
    assert!(cloudy_noon.intensity < clear_noon.intensity);
    assert!(cloudy_noon.light_output < clear_noon.light_output);
}

// ---- maxLuxInterpolation.test.ts / autoCctMaxLux.test.ts ----

#[test]
fn max_lux_map_parsing_and_interpolation() {
    let map = MaxLux::from_pairs([(2700.0, 8000.0), (5600.0, 10000.0), (6500.0, 9000.0)]);
    assert_eq!(
        parse_max_lux_map("2700:8000, 5600:10000, 6500:9000"),
        Some(map.clone())
    );
    assert_eq!(parse_max_lux_map("invalid"), None);
    assert_eq!(parse_max_lux_map("2700:abc"), None);
    let MaxLux::Map(points) = map else {
        unreachable!()
    };
    assert!((interpolate_max_lux(4150.0, &points) - 9000.0).abs() < 1e-9);
    assert_eq!(interpolate_max_lux(2000.0, &points), 8000.0);
    assert_eq!(interpolate_max_lux(7000.0, &points), 9000.0);
    assert_eq!(interpolate_max_lux(5600.0, &points), 10000.0);
    // The auto-cct integration case: 4500 lux wanted at 4150K with a 2700:8000,5600:10000 light -> 50%.
    let MaxLux::Map(points) = parse_max_lux_map("2700:8000,5600:10000").unwrap() else {
        unreachable!()
    };
    assert_eq!(
        js::round(4500.0 / interpolate_max_lux(4150.0, &points) * 1000.0),
        500.0
    );
}

struct Offline;

impl CurrentCctDeps for Offline {
    async fn fetch_json(&self, _url: &str) -> Result<Value, DaylightError> {
        Err(DaylightError::Http("offline".into()))
    }
    fn location_from_ip(&self, ip: Option<&str>) -> Result<Option<Location>, DaylightError> {
        get_location_from_ip(ip)
    }
    async fn weather_data(
        &self,
        _lat: f64,
        _lon: f64,
        _time: Timestamp,
    ) -> Result<WeatherData, DaylightError> {
        Err(DaylightError::Http("weather service unavailable".into()))
    }
}

async fn current(options: CurrentCctOptions, settings: DaylightSettings) -> CurrentCctResult {
    calculate_current_cct(&options, &settings, &Offline)
        .await
        .unwrap()
}

fn nyc_at(time: &str) -> CurrentCctOptions {
    CurrentCctOptions {
        lat: Some(NYC_LAT),
        lon: Some(NYC_LON),
        time: Some(t(time)),
        ..Default::default()
    }
}

#[tokio::test]
async fn max_lux_cli_and_config_combinations() {
    let noon = "2025-06-21T16:00:00Z";
    // No max-lux: plain curve.
    let r = current(nyc_at(noon), DaylightSettings::default()).await;
    assert_eq!(r.mode_description, "intensity curve");
    assert!(r.system_max_lux.is_none() && r.limit_max_lux.is_none());

    // CLI number only: it is both the light capacity and the simulation peak -> follows the curve factor.
    let r = current(
        CurrentCctOptions {
            max_lux: Some("10000".into()),
            ..nyc_at(noon)
        },
        DaylightSettings::default(),
    )
    .await;
    assert_eq!(r.system_max_lux, Some(MaxLux::Single(10000.0)));
    assert_eq!(r.limit_max_lux, Some(10000.0));
    assert!(
        r.mode_description
            .starts_with("circadian curve scaled to 10000 lux peak")
    );

    // Config capacity, CLI limit: config stays the capacity.
    let settings = DaylightSettings {
        max_lux: Some(MaxLux::Single(10000.0)),
        ..Default::default()
    };
    let r = current(
        CurrentCctOptions {
            max_lux: Some("5000".into()),
            ..nyc_at(noon)
        },
        settings.clone(),
    )
    .await;
    assert_eq!(r.system_max_lux, Some(MaxLux::Single(10000.0)));
    assert_eq!(r.limit_max_lux, Some(5000.0));
    let output = r.result.light_output.unwrap();
    assert_eq!(
        r.result.intensity,
        js::round(output / 10000.0 * 1000.0).clamp(50.0, 1000.0)
    );
    assert!(r.original_result.is_some());

    // Config capacity only.
    let r = current(nyc_at(noon), settings).await;
    assert!(
        r.mode_description
            .starts_with("max lux output of light system (10000 lux @")
    );

    // intensityMin still applies with a huge capacity.
    let settings = DaylightSettings {
        intensity_min: Some(10.0),
        ..Default::default()
    };
    let r = current(
        CurrentCctOptions {
            max_lux: Some("1000000000".into()),
            ..nyc_at(noon)
        },
        settings,
    )
    .await;
    assert!(r.percent >= 10.0);

    for bad in ["abc", "-5", "0", "2700:0", "2700:8000:1"] {
        let err = calculate_current_cct(
            &CurrentCctOptions {
                max_lux: Some(bad.into()),
                ..nyc_at(noon)
            },
            &DaylightSettings::default(),
            &Offline,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("max-lux must be a positive number"),
            "{bad}"
        );
    }
}

// ---- currentCct.test.ts ----

#[tokio::test]
async fn current_cct_defaults_to_cie_daylight() {
    let r = current(nyc_at("2025-06-21T16:00:00Z"), DaylightSettings::default()).await;
    assert_eq!(r.curve_type, CurveType::CieDaylight);
    assert_eq!(r.source, "manual");
}

#[tokio::test]
async fn current_cct_falls_back_when_auto_weather_fails() {
    let r = current(
        CurrentCctOptions {
            weather: Some(true),
            ..nyc_at("2025-06-21T16:00:00Z")
        },
        DaylightSettings::default(),
    )
    .await;
    assert_eq!(r.weather_source, WeatherMode::None);
    assert_eq!(r.weather_options, None);
    assert_eq!(
        r.weather_data_source.as_deref(),
        Some("auto-weather unavailable")
    );
    assert!(r.warnings.contains(
        &"Warning: Auto-weather unavailable (weather service unavailable). Continuing without weather adjustments."
            .to_string()
    ));
}

#[tokio::test]
async fn current_cct_location_errors() {
    let err = calculate_current_cct(
        &CurrentCctOptions {
            lat: Some(10.0),
            ..Default::default()
        },
        &DaylightSettings::default(),
        &Offline,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Use both --lat and --lon to specify a manual location."
    );

    // No location configured and the public IP lookup fails: falls back to 127.0.0.1, which has no location.
    let err = calculate_current_cct(
        &CurrentCctOptions::default(),
        &DaylightSettings::default(),
        &Offline,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("Could not determine location from IP.")
    );

    // A real IP: geolocation is not implemented in the Rust port yet.
    let err = calculate_current_cct(
        &CurrentCctOptions {
            ip: Some("203.0.113.9".into()),
            ..Default::default()
        },
        &DaylightSettings::default(),
        &Offline,
    )
    .await
    .unwrap_err();
    assert_eq!(err, DaylightError::GeoIpUnavailable);
}

// ---- scheduleMaker.test.ts / simulateSchedule.test.ts ----

fn nyc_schedule() -> MakeScheduleOptions {
    MakeScheduleOptions {
        lat: Some("40.7128".into()),
        lon: Some("-74.006".into()),
        date: Some("2025-06-21".into()),
        interval_minutes: Some(120.0),
        ..Default::default()
    }
}

#[tokio::test]
async fn schedule_uses_cie_daylight_by_default() {
    let s = make_schedule(
        &nyc_schedule(),
        &DaylightSettings::default(),
        &Offline,
        &TimeZone::UTC,
    )
    .await
    .unwrap();
    assert_eq!(s.curves, vec![CurveType::CieDaylight]);
    let invalid = DaylightSettings {
        default_curve: Some("invalid".into()),
        ..Default::default()
    };
    let s = make_schedule(&nyc_schedule(), &invalid, &Offline, &TimeZone::UTC)
        .await
        .unwrap();
    assert_eq!(s.curves, vec![CurveType::CieDaylight]);
}

#[tokio::test]
async fn simulation_schedule_covers_the_day() {
    let settings = DaylightSettings::default();
    let base = make_schedule(&nyc_schedule(), &settings, &Offline, &TimeZone::UTC)
        .await
        .unwrap();
    let (start, end, interval) = simulation_range(&base.times, 1.0, 200.0).unwrap();
    let options = MakeScheduleOptions {
        start_time: Some(start),
        end_time: Some(end),
        interval_minutes: Some(interval),
        include_special_times: Some(false),
        curves: Some("hann".into()),
        ..nyc_schedule()
    };
    let s = make_schedule(&options, &settings, &Offline, &TimeZone::UTC)
        .await
        .unwrap();
    // 5 updates over the day, both ends included.
    assert_eq!(s.points.len(), 6);
    assert_eq!(s.points[0].time, start);
    let first = s.points[0].values[&CurveType::Hann];
    assert_eq!((first.cct, first.intensity), (MIN_CCT, MIN_API));
    let mid = s.points[3].values[&CurveType::Hann];
    assert!(mid.intensity > 900.0);
}

#[test]
fn simulation_needs_night_times() {
    // Polar summer: the sun never gets 18 degrees below the horizon.
    let times = get_times(t("2024-06-21T12:00:00Z"), 69.65, 18.96);
    assert!(simulation_range(&times, 10.0, 500.0).is_err());
}

// ---- daylightSimulationParseUtils.test.ts ----

#[test]
fn cloud_cover_parsing() {
    assert_eq!(parse_cloud_cover("0.5").unwrap(), 0.5);
    assert_eq!(parse_cloud_cover("50%").unwrap(), 0.5);
    assert_eq!(parse_cloud_cover_input(1.0), Ok(Some(1.0)));
    for bad in ["1.5", "150%"] {
        assert!(matches!(
            parse_cloud_cover(bad),
            Err(DaylightError::Range(_))
        ));
    }
    assert!(matches!(
        parse_cloud_cover_input(-0.1),
        Err(DaylightError::Range(_))
    ));
    assert!(matches!(
        parse_cloud_cover_input(f64::NAN),
        Err(DaylightError::Range(_))
    ));
}

fn parse_cloud_cover_input(v: f64) -> Result<Option<f64>, DaylightError> {
    parse_utils::parse_cloud_cover_input(Some(&CloudCoverInput::Number(v)))
}

// ---- autoCct.test.ts ----

#[test]
fn per_light_circadian_caps() {
    let cases: [(Option<f64>, f64, f64); 6] = [
        (None, 100.0, 500.0),
        (Some(20.0), 100.0, 200.0),
        (Some(0.0), 100.0, 0.0),
        (Some(12.0), 100.0, 120.0),
        (Some(75.0), 100.0, 500.0),
        (Some(75.0), 30.0, 300.0),
    ];
    for (limit, global_max, expected) in cases {
        let mut caps = std::collections::BTreeMap::from([("other".to_string(), 0.0)]);
        if let Some(l) = limit {
            caps.insert("desk".into(), l);
        }
        let settings = DaylightSettings {
            intensity_max: Some(global_max),
            circadian_max_by_light: Some(caps),
            ..Default::default()
        };
        // The mocked curve returns 50%; the global maximum clamps it first.
        let percent = 50.0_f64.min(global_max);
        let target = light_target(
            5600.0,
            percent,
            "desk",
            LightBackend::Ble,
            Some(2700.0),
            Some(5500.0),
            &settings,
        );
        assert_eq!(target.intensity(), expected, "{limit:?} {global_max}");
        assert_eq!(target.kelvin, 5600.0);
    }
}

#[test]
fn optional_native_cct_clamping() {
    let none = DaylightSettings::default();
    assert_eq!(
        automatic_cct_for_device(2000.0, LightBackend::Ble, Some(2700.0), Some(6500.0), &none),
        2000.0
    );
    assert_eq!(
        automatic_cct_for_device(9000.0, LightBackend::Ble, Some(2700.0), Some(6500.0), &none),
        9000.0
    );
    let below = DaylightSettings {
        extend_cct_below_native: Some(false),
        extend_cct_above_native: Some(true),
        ..Default::default()
    };
    assert_eq!(
        automatic_cct_for_device(
            2000.0,
            LightBackend::Ble,
            Some(2700.0),
            Some(6500.0),
            &below
        ),
        2700.0
    );
    let above = DaylightSettings {
        extend_cct_below_native: Some(true),
        extend_cct_above_native: Some(false),
        ..Default::default()
    };
    assert_eq!(
        automatic_cct_for_device(
            9000.0,
            LightBackend::Ble,
            Some(2700.0),
            Some(6500.0),
            &above
        ),
        6500.0
    );
    assert_eq!(
        automatic_cct_for_device(
            9000.0,
            LightBackend::Other,
            Some(2700.0),
            Some(6500.0),
            &none
        ),
        6500.0
    );
}

// ---- weatherCache.test.ts ----

fn open_meteo_cloudy() -> Value {
    json!({
        "current": {
            "time": "2026-12-07T06:00",
            "cloud_cover": 65,
            "weather_code": 3,
            "temperature_2m": 12.4
        },
        "hourly": {
            "time": ["2026-12-07T06:00", "2026-12-07T09:00"],
            "cloud_cover": [65, 85],
            "weather_code": [3, 61],
            "temperature_2m": [12.4, 10.2]
        }
    })
}

fn cloudy() -> Value {
    json!({
        "current_condition": [
            { "weatherCode": "122", "temp_C": "12", "weatherDesc": [{ "value": "Overcast" }], "localObsDateTime": "2026-12-07 06:00 AM" }
        ],
        "weather": [
            { "date": "2026-12-07", "hourly": [{ "time": "0", "weatherCode": "122", "tempC": "12", "weatherDesc": [{ "value": "Overcast" }] }] }
        ]
    })
}

struct StubHttp {
    calls: AtomicUsize,
    hang: bool,
    fail_open_meteo: bool,
    open_meteo_body: Value,
    wttr_body: Value,
}

impl StubHttp {
    fn new(hang: bool) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            hang,
            fail_open_meteo: false,
            open_meteo_body: open_meteo_cloudy(),
            wttr_body: cloudy(),
        }
    }

    fn wttr_fallback() -> Self {
        Self {
            fail_open_meteo: true,
            ..Self::new(false)
        }
    }
}

impl HttpClient for StubHttp {
    async fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<HttpResponse, DaylightError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(headers.contains(&("User-Agent", "amaran-cli")));
        if self.hang {
            std::future::pending::<()>().await;
        }
        if url.starts_with("https://api.open-meteo.com/v1/forecast") {
            if self.fail_open_meteo {
                return Ok(HttpResponse {
                    status: 503,
                    status_text: "Service Unavailable".into(),
                    body: "upstream error".into(),
                });
            }
            return Ok(HttpResponse {
                status: 200,
                status_text: "OK".into(),
                body: self.open_meteo_body.to_string(),
            });
        }
        assert!(url.starts_with("https://wttr.in/37.8,-122.4?format=j1"));
        Ok(HttpResponse {
            status: 200,
            status_text: "OK".into(),
            body: self.wttr_body.to_string(),
        })
    }
}

fn context(root: &std::path::Path) -> WeatherContext {
    let mut ctx = WeatherContext::new(WeatherCachePaths::new(
        &root.join("config"),
        Some(&root.join("home")),
    ));
    ctx.time_zone = TimeZone::UTC;
    ctx
}

#[tokio::test]
async fn weather_is_cached_in_the_config_directory() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let http = StubHttp::new(false);
    let now = Timestamp::now();
    let first = get_weather_data(&http, &ctx, 37.8, -122.4, now).await;
    assert_eq!(first.source, WeatherSource::Api);
    assert!((first.cloud_cover - 0.65).abs() < 1e-9);
    assert_eq!(first.precipitation, Precipitation::None);
    assert!(ctx.paths.cache.exists());
    let second = get_weather_data(&http, &ctx, 37.8, -122.4, now).await;
    assert_eq!(second.source, WeatherSource::Cache);
    assert!((second.cloud_cover - 0.65).abs() < 1e-9);
    assert_eq!(http.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn accepts_the_current_wttr_format_without_local_obs_date_time() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let mut http = StubHttp::wttr_fallback();
    let current = &mut http.wttr_body["current_condition"][0];
    current.as_object_mut().unwrap().remove("localObsDateTime");
    current["observation_time"] = json!("03:12 PM");
    let w = get_weather_data(&http, &ctx, 37.8, -122.4, Timestamp::now()).await;
    assert_eq!(w.source, WeatherSource::Api);
    assert_eq!(w.description.as_deref(), Some("Overcast"));
    assert_eq!(w.effective_time.as_deref(), Some("03:12 PM UTC"));
    assert_eq!(http.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn wttr_forecast_uses_local_date_near_midnight_in_non_utc_timezone() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path());
    ctx.time_zone = TimeZone::get("America/Los_Angeles").unwrap();
    // 2026-12-08T05:00:00Z is 2026-12-07 21:00 PST (still Dec 7 locally, Dec 8 in UTC).
    let target: Timestamp = "2026-12-08T05:00:00Z".parse().unwrap();
    let cached_at: Timestamp = "2026-12-08T03:00:00Z".parse().unwrap();
    ctx.now = Some(target);
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    let doc = json!({
        "current_condition": [
            { "weatherCode": "113", "temp_C": "15", "weatherDesc": [{ "value": "Clear" }], "localObsDateTime": "2026-12-07 07:00 PM" }
        ],
        "weather": [
            { "date": "2026-12-07", "hourly": [
                { "time": "2100", "weatherCode": "302", "tempC": "11", "weatherDesc": [{ "value": "Moderate rain" }] }
            ] },
            { "date": "2026-12-08", "hourly": [
                { "time": "2100", "weatherCode": "113", "tempC": "18", "weatherDesc": [{ "value": "Clear" }] }
            ] }
        ]
    });
    std::fs::write(
        &ctx.paths.cache,
        json!({ "lat": 37.8, "lon": -122.4, "timestamp": cached_at.as_millisecond(), "data": doc })
            .to_string(),
    )
    .unwrap();
    let w = get_weather_data(&StubHttp::new(false), &ctx, 37.8, -122.4, target).await;
    assert_eq!(w.source, WeatherSource::Forecast);
    assert_eq!(w.precipitation, Precipitation::Rain);
    assert_eq!(w.description.as_deref(), Some("Moderate rain"));
}

#[tokio::test]
async fn fetched_weather_survives_a_failed_cache_write() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config"), "not a directory").unwrap();
    let ctx = context(dir.path());
    let w = get_weather_data(&StubHttp::new(false), &ctx, 37.8, -122.4, Timestamp::now()).await;
    assert_eq!(w.source, WeatherSource::Api);
    assert_eq!(w.description.as_deref(), Some("Overcast"));
    assert!(w.cloud_cover > 0.0);
}

#[tokio::test]
async fn gives_up_on_a_weather_service_that_never_answers() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path());
    ctx.timeout = Duration::from_millis(50);
    let http = StubHttp::new(true);
    let started = Instant::now();
    let w = get_weather_data(&http, &ctx, 37.8, -122.4, Timestamp::now()).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    // Open-Meteo primary + hedged wttr.in fallback are both attempted before the deadline expires.
    assert_eq!(http.calls.load(Ordering::SeqCst), 2);
    assert_eq!((w.cloud_cover, w.precipitation), (0.0, Precipitation::None));
}

#[tokio::test]
async fn falls_back_to_wttr_when_open_meteo_hangs() {
    struct HangingPrimaryHttp {
        open_meteo_calls: AtomicUsize,
        wttr_calls: AtomicUsize,
    }

    impl HttpClient for HangingPrimaryHttp {
        async fn get(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
        ) -> Result<HttpResponse, DaylightError> {
            if url.starts_with("https://api.open-meteo.com/") {
                self.open_meteo_calls.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
                unreachable!();
            }
            self.wttr_calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(HttpResponse {
                status: 200,
                status_text: "OK".into(),
                body: cloudy().to_string(),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path());
    ctx.timeout = Duration::from_millis(500);
    let http = HangingPrimaryHttp {
        open_meteo_calls: AtomicUsize::new(0),
        wttr_calls: AtomicUsize::new(0),
    };
    let started = Instant::now();
    let w = get_weather_data(&http, &ctx, 37.8, -122.4, Timestamp::now()).await;
    assert_eq!(http.open_meteo_calls.load(Ordering::SeqCst), 1);
    assert_eq!(http.wttr_calls.load(Ordering::SeqCst), 1);
    assert_eq!(w.source, WeatherSource::Api);
    assert_eq!(w.description.as_deref(), Some("Overcast"));
    assert!(started.elapsed() < Duration::from_millis(450));
}

#[tokio::test]
async fn coalesces_concurrent_cold_weather_fetches() {
    struct SlowHttp {
        calls: AtomicUsize,
    }

    impl HttpClient for SlowHttp {
        async fn get(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
        ) -> Result<HttpResponse, DaylightError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(40)).await;
            Ok(HttpResponse {
                status: 200,
                status_text: "OK".into(),
                body: open_meteo_cloudy().to_string(),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let http = SlowHttp {
        calls: AtomicUsize::new(0),
    };
    let now = Timestamp::now();
    let results = tokio::join!(
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
        get_weather_data(&http, &ctx, 37.8, -122.4, now),
    );
    assert_eq!(http.calls.load(Ordering::SeqCst), 1);
    for w in [
        results.0, results.1, results.2, results.3, results.4, results.5, results.6, results.7,
        results.8, results.9,
    ] {
        assert!((w.cloud_cover - 0.65).abs() < 1e-9);
    }
}

#[tokio::test]
async fn invalidates_in_memory_weather_cache_when_file_changes_or_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let http = StubHttp::new(false);
    let now = Timestamp::now();
    let first = get_weather_data(&http, &ctx, 37.8, -122.4, now).await;
    assert!((first.cloud_cover - 0.65).abs() < 1e-9);
    assert_eq!(http.calls.load(Ordering::SeqCst), 1);

    // Externally rewrite the cache with different cloud cover and size.
    let mut updated = open_meteo_cloudy();
    updated["current"]["cloud_cover"] = json!(15);
    updated["extra_padding"] = json!("change-file-length-for-immediate-invalidation");
    std::fs::write(
        &ctx.paths.cache,
        json!({ "lat": 37.8, "lon": -122.4, "timestamp": now.as_millisecond(), "data": updated })
            .to_string(),
    )
    .unwrap();
    let edited = get_weather_data(&http, &ctx, 37.8, -122.4, now).await;
    assert_eq!(edited.source, WeatherSource::Cache);
    assert!((edited.cloud_cover - 0.15).abs() < 1e-9);
    assert_eq!(http.calls.load(Ordering::SeqCst), 1);

    // Delete cache file -> immediately refetches.
    std::fs::remove_file(&ctx.paths.cache).unwrap();
    let refetched = get_weather_data(&http, &ctx, 37.8, -122.4, now).await;
    assert_eq!(refetched.source, WeatherSource::Api);
    assert!((refetched.cloud_cover - 0.65).abs() < 1e-9);
    assert_eq!(http.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn backs_off_repeated_offline_weather_fetches() {
    struct OfflineWeatherHttp {
        calls: AtomicUsize,
    }

    impl HttpClient for OfflineWeatherHttp {
        async fn get(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
        ) -> Result<HttpResponse, DaylightError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(DaylightError::Http("offline".into()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let http = OfflineWeatherHttp {
        calls: AtomicUsize::new(0),
    };
    for _ in 0..5 {
        let w = get_weather_data(&http, &ctx, 37.8, -122.4, Timestamp::now()).await;
        assert_eq!((w.cloud_cover, w.precipitation), (0.0, Precipitation::None));
    }
    // First tick attempts Open-Meteo + wttr.in (2 calls); next 4 ticks hit negative backoff (0 calls).
    assert_eq!(http.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn live_deps_resolves_self_location_in_single_hop_and_caches() {
    struct SingleHopGeoHttp {
        calls: AtomicUsize,
    }

    impl HttpClient for SingleHopGeoHttp {
        async fn get(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
        ) -> Result<HttpResponse, DaylightError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(url, "https://ipwho.is/");
            Ok(HttpResponse {
                status: 200,
                status_text: "OK".into(),
                body: json!({
                    "success": true,
                    "ip": "203.0.113.77",
                    "city": "San Francisco",
                    "region": "California",
                    "country_code": "US",
                    "latitude": 37.7749,
                    "longitude": -122.4194
                })
                .to_string(),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let deps = LiveDeps {
        http: SingleHopGeoHttp {
            calls: AtomicUsize::new(0),
        },
        weather: context(dir.path()),
    };
    let opts = CurrentCctOptions {
        time: Some(t("2025-06-21T16:00:00Z")),
        weather: Some(false),
        ..Default::default()
    };
    let settings = DaylightSettings::default();
    for _ in 0..5 {
        let res = calculate_current_cct(&opts, &settings, &deps)
            .await
            .unwrap();
        assert!((res.lat - 37.7749).abs() < 1e-6);
        assert!((res.lon - (-122.4194)).abs() < 1e-6);
        assert_eq!(res.source, "geoip (203.0.113.77)");
    }
    assert_eq!(deps.http.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reads_the_legacy_home_cache() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    std::fs::create_dir_all(dir.path().join("home")).unwrap();
    let cache = json!({ "lat": 37.8, "lon": -122.4, "timestamp": Timestamp::now().as_millisecond(), "data": cloudy() });
    std::fs::write(
        dir.path().join("home/.amaran-cli-weather.json"),
        cache.to_string(),
    )
    .unwrap();
    let http = StubHttp::new(false);
    let w = get_weather_data(&http, &ctx, 37.8, -122.4, Timestamp::now()).await;
    assert_eq!(w.source, WeatherSource::Cache);
    assert_eq!(http.calls.load(Ordering::SeqCst), 0);
}

// ---- config compatibility ----

#[test]
fn settings_deserialize_from_full_config() {
    let config = json!({
        "backend": "ble",
        "latitude": 40.7,
        "longitude": -74,
        "defaultCurve": "hann",
        "cctMin": 2700,
        "extendCctBelowNative": false,
        "intensityMax": 80,
        "circadianMaxByLight": { "desk": 40 },
        "circadianDaemon": { "enabled": true },
        "maxLux": { "2700": 8000, "5600.5": 10000 },
        "weather": true
    });
    let s: DaylightSettings = serde_json::from_value(config).unwrap();
    assert_eq!(s.latitude, Some(40.7));
    assert_eq!(s.longitude, Some(-74.0));
    assert_eq!(s.default_curve.as_deref(), Some("hann"));
    assert_eq!(s.extend_cct_below_native, Some(false));
    assert_eq!(
        s.max_lux,
        Some(MaxLux::from_pairs([(2700.0, 8000.0), (5600.5, 10000.0)]))
    );
    assert_eq!(s.circadian_max_by_light.unwrap()["desk"], 40.0);
    let single: DaylightSettings = serde_json::from_value(json!({ "maxLux": 12000 })).unwrap();
    assert_eq!(single.max_lux, Some(MaxLux::Single(12000.0)));
    assert_eq!(
        serde_json::to_value(MaxLux::from_pairs([(2700.0, 8000.0), (5600.5, 1.5)])).unwrap(),
        json!({ "2700": 8000.0, "5600.5": 1.5 })
    );
}
