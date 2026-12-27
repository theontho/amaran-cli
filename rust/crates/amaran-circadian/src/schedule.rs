//! Schedule generation (port of `scheduleMaker.ts`).

use crate::cct::{SolarDayCache, calculate_cct_with_solar};
use crate::constants::{DEFAULT_CURVE, ERROR_LOCATION_UNAVAILABLE, SPECIAL_TIMES};
use crate::current::CurrentCctDeps;
use crate::error::DaylightError;
use crate::geoip::{self, PUBLIC_IP_URL};
use crate::js;
use crate::parse_utils::{CloudCoverInput, parse_cloud_cover_input};
use crate::settings::DaylightSettings;
use crate::sun::{self, SunTimes};
use crate::types::{
    CctOptions, CctResult, CurveType, Precipitation, WeatherOptions, parse_curve_type,
};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use std::collections::{BTreeMap, HashSet};

/// One row of a schedule.
#[derive(Debug, Clone, PartialEq)]
pub struct SchedulePoint {
    pub time: Timestamp,
    /// One result per selected curve.
    pub values: BTreeMap<CurveType, CctResult>,
    pub is_special: bool,
    /// SunCalc name of the sun event at this time (`"sunrise"`, `"nadir"`, ...).
    pub event_name: Option<&'static str>,
}

/// A generated schedule (`Schedule`).
#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    pub lat: f64,
    pub lon: f64,
    pub date: Timestamp,
    pub source: String,
    pub points: Vec<SchedulePoint>,
    /// Selected curves in canonical order.
    pub curves: Vec<CurveType>,
    pub times: SunTimes,
}

/// Options for [`make_schedule`] (`MakeScheduleOptions`). Strings are parsed like the TypeScript does.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MakeScheduleOptions {
    /// Parsed with `parseFloat`; used only when both `lat` and `lon` are given.
    pub lat: Option<String>,
    pub lon: Option<String>,
    /// A JavaScript-style date string (see [`parse_js_date`]); defaults to now.
    pub date: Option<String>,
    /// Defaults to 30. May be fractional.
    pub interval_minutes: Option<f64>,
    /// Comma separated curve names, or `"all"`. Defaults to the config's curve.
    pub curves: Option<String>,
    /// Defaults to true.
    pub include_special_times: Option<bool>,
    /// Padding around the first and last sun event when no explicit range is given. Defaults to 30.
    pub buffer_minutes: Option<f64>,
    pub start_time: Option<Timestamp>,
    pub end_time: Option<Timestamp>,
    /// Compress the day (`nightEnd`..`night`) into this many uniform steps in a single pass.
    pub simulation_steps: Option<f64>,
    pub cloud_cover: Option<CloudCoverInput>,
    /// Unknown values behave like `"none"`.
    pub precipitation: Option<String>,
    /// Simulation peak in lux.
    pub max_lux_limit: Option<f64>,
}

/// Parse a date string the way `new Date(string)` does for ISO formats: a date-only string (`2025-06-21`) is UTC
/// midnight, a date-time without offset (`2025-06-21T10:00`) is local time in `tz`, and one with `Z` or an offset is
/// absolute. Returns `None` where JavaScript would produce an Invalid Date (other formats are not supported).
pub fn parse_js_date(s: &str, tz: &TimeZone) -> Option<Timestamp> {
    if let Ok(ts) = s.parse::<Timestamp>() {
        return Some(ts);
    }
    if s.len() == 10 {
        let date: jiff::civil::Date = s.parse().ok()?;
        return date.to_zoned(TimeZone::UTC).ok().map(|z| z.timestamp());
    }
    if s.contains('T') {
        let dt: DateTime = s.parse().ok()?;
        return tz
            .to_ambiguous_zoned(dt)
            .compatible()
            .ok()
            .map(|z| z.timestamp());
    }
    None
}

fn resolve_curves(
    option: Option<&str>,
    settings: &DaylightSettings,
) -> Result<Vec<CurveType>, DaylightError> {
    let option = option.map(str::to_lowercase).unwrap_or_default();
    if option == "all" {
        return Ok(CurveType::ALL.to_vec());
    }
    if !option.is_empty() {
        let mut selected = HashSet::new();
        for part in option.split(',').map(js::trim) {
            if part == "all" {
                selected.extend(CurveType::ALL);
            } else {
                selected.insert(parse_curve_type(part)?);
            }
        }
        return Ok(CurveType::ALL
            .into_iter()
            .filter(|c| selected.contains(c))
            .collect());
    }
    Ok(
        match settings.default_curve.as_deref().filter(|c| !c.is_empty()) {
            Some(curve) => vec![parse_curve_type(curve).unwrap_or(DEFAULT_CURVE)],
            None => vec![DEFAULT_CURVE],
        },
    )
}

/// `ScheduleMaker.makeSchedule`: CCT/intensity rows at a fixed interval plus every sun event, for one or more curves.
///
/// `tz` is only used to interpret a `date` without an explicit offset. Location falls back from options to settings
/// to the public IP (through `deps`).
pub async fn make_schedule<D: CurrentCctDeps>(
    options: &MakeScheduleOptions,
    settings: &DaylightSettings,
    deps: &D,
    tz: &TimeZone,
) -> Result<Schedule, DaylightError> {
    let date = match &options.date {
        Some(s) if !s.is_empty() => parse_js_date(s, tz).ok_or_else(|| {
            DaylightError::Invalid("Invalid date format. Use ISO format (e.g., 2025-10-26)".into())
        })?,
        _ => Timestamp::now(),
    };

    let mut location: Option<(f64, f64)> = None;
    let mut source = String::new();
    if let (Some(lat_s), Some(lon_s)) = (&options.lat, &options.lon) {
        let lat = js::parse_float(lat_s);
        let lon = js::parse_float(lon_s);
        if lat.is_nan() || !(-90.0..=90.0).contains(&lat) {
            return Err(DaylightError::Invalid(
                "Latitude must be between -90 and 90".into(),
            ));
        }
        if lon.is_nan() || !(-180.0..=180.0).contains(&lon) {
            return Err(DaylightError::Invalid(
                "Longitude must be between -180 and 180".into(),
            ));
        }
        location = Some((lat, lon));
        source = "manual".into();
    } else if let (Some(lat), Some(lon)) = (settings.latitude, settings.longitude) {
        location = Some((lat, lon));
        source = "config".into();
    }

    let (lat, lon) = match location {
        Some(l) => l,
        None => {
            if let Some(single_hop) = deps.resolve_self_location().await {
                let loc = single_hop
                    .ok()
                    .flatten()
                    .filter(|l| l.ll.is_some())
                    .ok_or_else(|| DaylightError::Location(ERROR_LOCATION_UNAVAILABLE.into()))?;
                let (lat, lon) = loc.ll.unwrap();
                source = format!("geoip ({})", loc.ip.as_deref().unwrap_or("auto"));
                (lat, lon)
            } else {
                let lookup = async {
                    let data = deps.fetch_json(PUBLIC_IP_URL).await?;
                    let ip = geoip::read_ip(&data);
                    let ll = deps
                        .resolve_location_from_ip(ip.as_deref())
                        .await?
                        .and_then(|l| l.ll);
                    ll.map(|ll| (ll, ip)).ok_or_else(|| {
                        DaylightError::Location("Could not determine location".into())
                    })
                };
                let ((lat, lon), ip) = lookup
                    .await
                    .map_err(|_| DaylightError::Location(ERROR_LOCATION_UNAVAILABLE.into()))?;
                source = format!("geoip ({})", ip.as_deref().unwrap_or("undefined"));
                (lat, lon)
            }
        }
    };

    let curves = resolve_curves(options.curves.as_deref(), settings)?;

    let times = sun::get_times(date, lat, lon);
    // Sun events by time; later keys overwrite earlier ones at the same instant (JavaScript Map semantics).
    let mut special: Vec<(i64, &'static str)> = Vec::new();
    let mut set_special = |t: i64, key: &'static str| {
        if let Some(entry) = special.iter_mut().find(|(time, _)| *time == t) {
            entry.1 = key;
        } else {
            special.push((t, key));
        }
    };
    for (key, _) in SPECIAL_TIMES {
        if let Some(t) = times.ms(key) {
            set_special(t, key);
        }
    }
    if let Some(t) = times.ms("nadir") {
        set_special(t, "nadir");
    }

    let (gen_start, gen_end, interval_ms) = if let Some(steps) = options.simulation_steps {
        if !steps.is_finite() || steps <= 0.0 {
            return Err(DaylightError::Invalid(
                "Simulation steps must be a positive finite number".into(),
            ));
        }
        let (Some(night_end), Some(night)) = (times.night_end, times.night) else {
            return Err(DaylightError::Other(
                "Night times unavailable for this location/date".into(),
            ));
        };
        let day_ms = (night.as_millisecond() - night_end.as_millisecond()) as f64;
        (
            night_end.as_millisecond() as f64,
            night.as_millisecond() as f64,
            day_ms / steps,
        )
    } else {
        let (gen_start, gen_end) = match (options.start_time, options.end_time) {
            (Some(s), Some(e)) => (s.as_millisecond() as f64, e.as_millisecond() as f64),
            (start, end) => {
                let range: Vec<i64> = special
                    .iter()
                    .filter(|(_, k)| *k != "nadir")
                    .map(|(t, _)| *t)
                    .collect();
                let (Some(min), Some(max)) = (range.iter().min(), range.iter().max()) else {
                    return Err(DaylightError::Other(
                        "Could not calculate special times for range".into(),
                    ));
                };
                let buffer_ms = options.buffer_minutes.unwrap_or(30.0) * 60.0 * 1000.0;
                (
                    start
                        .map(|s| s.as_millisecond() as f64)
                        .unwrap_or(*min as f64 - buffer_ms),
                    end.map(|e| e.as_millisecond() as f64)
                        .unwrap_or(*max as f64 + buffer_ms),
                )
            }
        };
        (
            gen_start,
            gen_end,
            options.interval_minutes.unwrap_or(30.0) * 60.0 * 1000.0,
        )
    };
    if !interval_ms.is_finite() || interval_ms <= 0.0 {
        return Err(DaylightError::Invalid(
            "Schedule interval must be a positive number of minutes".into(),
        ));
    }
    let mut stamps: Vec<f64> = Vec::new();
    let mut curr = gen_start;
    while curr <= gen_end {
        stamps.push(curr);
        curr += interval_ms;
    }
    if options.include_special_times != Some(false) {
        for (t, _) in &special {
            let t = *t as f64;
            if t >= gen_start && t <= gen_end {
                stamps.push(t);
            }
        }
    }
    stamps.sort_by(f64::total_cmp);
    stamps.dedup();
    let mut unique: Vec<f64> = Vec::new();
    for t in stamps {
        if unique.last().is_none_or(|last| t - last > 30_000.0) {
            unique.push(t);
        }
    }

    let cct_opts = CctOptions {
        cct_min_k: settings.cct_min,
        cct_max_k: settings.cct_max,
        intensity_min_pct: settings.intensity_min,
        intensity_max_pct: settings.intensity_max,
        max_lux: settings.max_lux.clone(),
        simulation_max_lux: options.max_lux_limit,
        // Always present (possibly empty), as in the TypeScript: it routes every lit point through the weather step.
        weather: Some(WeatherOptions {
            cloud_cover: parse_cloud_cover_input(options.cloud_cover.as_ref())?,
            precipitation: options
                .precipitation
                .as_deref()
                .map(Precipitation::parse_lenient),
        }),
    };

    let mut solar_cache = SolarDayCache::new(lat, lon);
    solar_cache.seed(date, times);

    let points = unique
        .into_iter()
        .filter_map(|t| {
            let ms = js::time_clip(t)?;
            let time = Timestamp::from_millisecond(ms).ok()?;
            let solar_ctx = solar_cache.point_context(time);
            let values = curves
                .iter()
                .map(|c| {
                    (
                        *c,
                        calculate_cct_with_solar(lat, lon, time, &cct_opts, *c, &solar_ctx),
                    )
                })
                .collect();
            let event_name = special
                .iter()
                .find(|(st, _)| *st as f64 == t)
                .map(|(_, k)| *k);
            Some(SchedulePoint {
                time,
                values,
                is_special: event_name.is_some(),
                event_name,
            })
        })
        .collect();

    Ok(Schedule {
        lat,
        lon,
        date,
        source,
        points,
        curves,
        times,
    })
}

/// Start, end and interval for a real-time simulation that compresses the day (`nightEnd` to `night`) into
/// `duration_secs`, updating every `update_interval_ms` (pure part of `simulateSchedule.ts`).
pub fn simulation_range(
    times: &SunTimes,
    duration_secs: f64,
    update_interval_ms: f64,
) -> Result<(Timestamp, Timestamp, f64), DaylightError> {
    let (Some(night_end), Some(night)) = (times.night_end, times.night) else {
        return Err(DaylightError::Other(
            "Night times unavailable for this location/date".into(),
        ));
    };
    let total_updates = ((duration_secs * 1000.0) / update_interval_ms).floor();
    let day_ms = (night.as_millisecond() - night_end.as_millisecond()) as f64;
    let step_ms = day_ms / total_updates;
    Ok((night_end, night, step_ms / (60.0 * 1000.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geoip::Location;
    use crate::weather::WeatherData;
    use serde_json::Value;

    struct NoopDeps;

    impl CurrentCctDeps for NoopDeps {
        async fn fetch_json(&self, _url: &str) -> Result<Value, DaylightError> {
            Err(DaylightError::Http("unused".into()))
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
            unreachable!("weather_data is not used by make_schedule")
        }
    }

    #[tokio::test]
    async fn make_schedule_rejects_non_positive_or_non_finite_simulation_steps() {
        let settings = DaylightSettings::default();
        let tz = TimeZone::UTC;

        for bad_steps in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let options = MakeScheduleOptions {
                lat: Some("40.7".into()),
                lon: Some("-74.0".into()),
                date: Some("2025-06-21".into()),
                simulation_steps: Some(bad_steps),
                include_special_times: Some(false),
                ..Default::default()
            };
            let err = make_schedule(&options, &settings, &NoopDeps, &tz)
                .await
                .expect_err(&format!("expected error for simulation_steps={bad_steps}"));
            assert!(
                matches!(err, DaylightError::Invalid(_)),
                "expected Invalid error for simulation_steps={bad_steps}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn make_schedule_rejects_non_positive_or_non_finite_interval_minutes() {
        let settings = DaylightSettings::default();
        let tz = TimeZone::UTC;

        for bad_interval in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            let options = MakeScheduleOptions {
                lat: Some("40.7".into()),
                lon: Some("-74.0".into()),
                date: Some("2025-06-21".into()),
                interval_minutes: Some(bad_interval),
                include_special_times: Some(false),
                ..Default::default()
            };
            let err = make_schedule(&options, &settings, &NoopDeps, &tz)
                .await
                .expect_err(&format!(
                    "expected error for interval_minutes={bad_interval}"
                ));
            assert!(
                matches!(err, DaylightError::Invalid(_)),
                "expected Invalid error for interval_minutes={bad_interval}, got {err:?}"
            );
        }
    }
}
