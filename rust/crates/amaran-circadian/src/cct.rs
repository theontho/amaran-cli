//! Target CCT and intensity for a time and place (port of `cctUtil.ts`).

use crate::constants::cct_defaults;
use crate::curves::{self, curve_function};
use crate::js;
use crate::math_util::effective_max_lux;
use crate::sun::{self, SunTimes};
use crate::types::{CctOptions, CctResult, CurveType, Precipitation, WeatherOptions};
use jiff::Timestamp;
use std::cell::Cell;

/// Per-solar-day cached [`SunTimes`] and daily peak altitude (`get_position(solarNoon)`).
#[derive(Debug, Clone, Copy)]
pub struct SolarDay {
    pub times: SunTimes,
    pub max_altitude: Option<f64>,
}

/// Per-location cache of [`SolarDay`] keyed by SunCalc's integer Julian solar cycle.
#[derive(Debug, Clone)]
pub struct SolarDayCache {
    lat: f64,
    lon: f64,
    // Typically 1-2 solar cycles per day; linear scan beats HashMap overhead.
    entries: Vec<(i64, SolarDay)>,
}

impl SolarDayCache {
    pub fn new(lat: f64, lon: f64) -> Self {
        Self {
            lat,
            lon,
            entries: Vec::with_capacity(4),
        }
    }

    pub fn seed(&mut self, time: Timestamp, times: SunTimes) -> SolarDay {
        let cycle = sun::solar_cycle(time.as_millisecond(), self.lon);
        if let Some((_, day)) = self.entries.iter().find(|(c, _)| *c == cycle) {
            return *day;
        }
        let max_altitude = times
            .ms("solarNoon")
            .map(|noon| sun::position_ms(noon, self.lat, self.lon).altitude);
        let day = SolarDay {
            times,
            max_altitude,
        };
        self.entries.push((cycle, day));
        day
    }

    pub fn day_for(&mut self, time: Timestamp) -> SolarDay {
        let cycle = sun::solar_cycle(time.as_millisecond(), self.lon);
        if let Some((_, day)) = self.entries.iter().find(|(c, _)| *c == cycle) {
            return *day;
        }
        let times = sun::get_times(time, self.lat, self.lon);
        let max_altitude = times
            .ms("solarNoon")
            .map(|noon| sun::position_ms(noon, self.lat, self.lon).altitude);
        let day = SolarDay {
            times,
            max_altitude,
        };
        self.entries.push((cycle, day));
        day
    }

    pub fn point_context(&mut self, time: Timestamp) -> SolarPointContext {
        let day = self.day_for(time);
        SolarPointContext::new(self.lat, self.lon, time.as_millisecond(), day)
    }
}

/// Cached solar context for one timestamp, lazily computing sun altitude at most once across curves.
#[derive(Debug)]
pub struct SolarPointContext {
    lat: f64,
    lon: f64,
    t_ms: i64,
    day: SolarDay,
    altitude: Cell<Option<f64>>,
}

impl SolarPointContext {
    pub fn new(lat: f64, lon: f64, t_ms: i64, day: SolarDay) -> Self {
        Self {
            lat,
            lon,
            t_ms,
            day,
            altitude: Cell::new(None),
        }
    }

    pub fn times(&self) -> &SunTimes {
        &self.day.times
    }

    pub fn altitude(&self) -> f64 {
        if let Some(alt) = self.altitude.get() {
            return alt;
        }
        let alt = sun::position_ms(self.t_ms, self.lat, self.lon).altitude;
        self.altitude.set(Some(alt));
        alt
    }

    pub fn max_altitude(&self, noon_ms: i64) -> f64 {
        self.day
            .max_altitude
            .unwrap_or_else(|| sun::position_ms(noon_ms, self.lat, self.lon).altitude)
    }
}

fn night_result(min_k: f64, min_intensity: f64) -> CctResult {
    CctResult {
        cct: min_k,
        intensity: min_intensity,
        light_output: Some(0.0),
        max_daily_output: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn scientific(
    lat: f64,
    lon: f64,
    t: i64,
    min_k: f64,
    max_k: f64,
    min_i: f64,
    max_i: f64,
    curve: CurveType,
    times: &SunTimes,
    weather: Option<&WeatherOptions>,
    solar: Option<&SolarPointContext>,
) -> CctResult {
    let Some(noon) = times.ms("solarNoon") else {
        return CctResult {
            cct: js::round(min_k),
            intensity: js::round(min_i),
            light_output: Some(0.0),
            max_daily_output: None,
        };
    };

    if let (Some(sunrise), Some(sunset)) = (times.ms("sunrise"), times.ms("sunset")) {
        let (night_end, night_start) = match (times.ms("nightEnd"), times.ms("night")) {
            (Some(ne), Some(n)) => (ne, n),
            // Edge case: no proper night configuration but has sunrise/sunset.
            _ => (sunrise - 30 * 60 * 1000, sunset + 30 * 60 * 1000),
        };
        if t <= night_end || t >= night_start {
            return night_result(min_k, min_i);
        }
    }

    let altitude = match solar {
        Some(ctx) => ctx.altitude(),
        None => sun::position_ms(t, lat, lon).altitude,
    };
    let max_altitude = match solar {
        Some(ctx) => ctx.max_altitude(noon),
        None => sun::position_ms(noon, lat, lon).altitude,
    };
    let f = match curve {
        CurveType::SunAltitude => curves::realistic_sun_altitude(altitude, max_altitude),
        CurveType::CieDaylight => curves::realistic_cie_daylight(altitude, max_altitude),
        CurveType::PerezDaylight => curves::realistic_perez_daylight(altitude, max_altitude),
        CurveType::Physics => curves::realistic_physics_daylight(altitude, max_altitude, weather),
        CurveType::Blackbody => curves::realistic_blackbody_daylight(altitude, max_altitude),
        _ => curves::realistic_hazy_daylight(altitude, max_altitude),
    };
    CctResult {
        cct: js::round(min_k + (max_k - min_k) * f.cct_factor),
        intensity: js::round(min_i + (max_i - min_i) * f.intensity_factor),
        light_output: Some(js::round(f.raw_intensity * cct_defaults::MAX_LUX)),
        max_daily_output: Some(js::round(f.max_daily_intensity * cct_defaults::MAX_LUX)),
    }
}

#[allow(clippy::too_many_arguments)]
fn empirical(
    lat: f64,
    lon: f64,
    t: i64,
    min_k: f64,
    max_k: f64,
    min_i: f64,
    max_i: f64,
    curve: CurveType,
    times: &SunTimes,
    solar: Option<&SolarPointContext>,
) -> CctResult {
    let curve_fn = curve_function(curve);
    let valid_sun_times = match (
        times.ms("sunrise"),
        times.ms("sunset"),
        times.ms("solarNoon"),
    ) {
        (Some(rise), Some(set), Some(noon)) => set > rise && noon > rise && noon < set,
        _ => false,
    };
    if let (true, Some(noon), Some(night_end), Some(night_start)) = (
        valid_sun_times,
        times.ms("solarNoon"),
        times.ms("nightEnd"),
        times.ms("night"),
    ) {
        if t <= night_end || t >= night_start {
            return night_result(min_k, min_i);
        }
        let x = if t <= noon {
            ((t - night_end) as f64 / (noon - night_end) as f64) * 0.5
        } else {
            0.5 + ((t - noon) as f64 / (night_start - noon) as f64) * 0.5
        };
        let f = curve_fn(x);
        return CctResult {
            cct: js::round(min_k + (max_k - min_k) * f),
            intensity: js::round(min_i + (max_i - min_i) * f),
            light_output: Some(js::round(f * cct_defaults::MAX_LUX)),
            max_daily_output: Some(js::round(cct_defaults::MAX_LUX)),
        };
    }

    // Fallback when night times are not available.
    let altitude = match solar {
        Some(ctx) => ctx.altitude(),
        None => sun::position_ms(t, lat, lon).altitude,
    };
    if altitude <= 0.0 {
        return night_result(min_k, min_i);
    }
    let f = js::max(0.0, js::sin(altitude));
    CctResult {
        cct: js::round(min_k + (max_k - min_k) * f),
        intensity: js::round(min_i + (max_i - min_i) * f),
        light_output: Some(js::round(f * cct_defaults::MAX_LUX)),
        max_daily_output: Some(cct_defaults::MAX_LUX),
    }
}

fn apply_weather_modifiers(result: CctResult, weather: &WeatherOptions) -> CctResult {
    let cloud_cover = weather.cloud_cover.unwrap_or(0.0);
    let precipitation = weather.precipitation.unwrap_or_default();
    let mut light_output = result.light_output.unwrap_or(0.0);

    let cloud_mix = js::min(1.0, js::max(0.0, cloud_cover));
    let cloud_intensity_factor = 1.0 - cloud_mix * 0.8;
    let mut intensity = js::round(result.intensity * cloud_intensity_factor);
    light_output = js::round(light_output * cloud_intensity_factor);

    let target_k = 6500.0;
    let mut cct = js::round(result.cct * (1.0 - cloud_mix) + target_k * cloud_mix);

    let precip_factor = match precipitation {
        Precipitation::Rain => {
            cct = js::round(cct * 0.9 + 7000.0 * 0.1);
            0.8
        }
        Precipitation::Snow => {
            cct = js::round(cct * 0.8 + 8000.0 * 0.2);
            0.9
        }
        Precipitation::Drizzle => 0.9,
        Precipitation::None => 1.0,
    };
    intensity = js::round(intensity * precip_factor);
    light_output = js::round(light_output * precip_factor);

    // Like the TypeScript, the modified result drops `max_daily_output`.
    CctResult {
        cct,
        intensity,
        light_output: Some(light_output),
        max_daily_output: None,
    }
}

/// `calculateCCT`: target CCT and intensity (0-1000) for a location and time.
///
/// Sun times are computed for the UTC day containing `time` shifted by longitude (SunCalc semantics); no local time
/// zone is involved.
pub fn calculate_cct(
    lat: f64,
    lon: f64,
    time: Timestamp,
    opts: &CctOptions,
    curve: CurveType,
) -> CctResult {
    calculate_cct_inner(lat, lon, time, opts, curve, None)
}

/// [`calculate_cct`] reusing precomputed solar day boundaries and lazy sun altitude.
pub fn calculate_cct_with_solar(
    lat: f64,
    lon: f64,
    time: Timestamp,
    opts: &CctOptions,
    curve: CurveType,
    solar: &SolarPointContext,
) -> CctResult {
    calculate_cct_inner(lat, lon, time, opts, curve, Some(solar))
}

fn calculate_cct_inner(
    lat: f64,
    lon: f64,
    time: Timestamp,
    opts: &CctOptions,
    curve: CurveType,
    solar: Option<&SolarPointContext>,
) -> CctResult {
    let cct_min_k = js::clamp(
        opts.cct_min_k.unwrap_or(cct_defaults::CCT_MIN_K),
        1000.0,
        20000.0,
    );
    let cct_max_k = js::clamp(
        opts.cct_max_k.unwrap_or(cct_defaults::CCT_MAX_K),
        1000.0,
        20000.0,
    );
    let min_k = js::min(cct_min_k, cct_max_k);
    let max_k = js::max(cct_min_k, cct_max_k);

    let i_min_pct = js::clamp(
        opts.intensity_min_pct
            .unwrap_or(cct_defaults::INTENSITY_MIN_PCT),
        0.0,
        100.0,
    );
    let i_max_pct = js::clamp(
        opts.intensity_max_pct
            .unwrap_or(cct_defaults::INTENSITY_MAX_PCT),
        0.0,
        100.0,
    );
    let min_pct = js::min(i_min_pct, i_max_pct);
    let max_pct = js::max(i_min_pct, i_max_pct);
    let min_intensity = js::round(min_pct * 10.0);
    let max_intensity = js::round(max_pct * 10.0);

    let t = time.as_millisecond();
    let owned_times;
    let times = match solar {
        Some(ctx) => ctx.times(),
        None => {
            owned_times = sun::get_times(time, lat, lon);
            &owned_times
        }
    };
    let mut result = if curve.is_scientific() {
        scientific(
            lat,
            lon,
            t,
            min_k,
            max_k,
            min_intensity,
            max_intensity,
            curve,
            times,
            opts.weather.as_ref(),
            solar,
        )
    } else {
        empirical(
            lat,
            lon,
            t,
            min_k,
            max_k,
            min_intensity,
            max_intensity,
            curve,
            times,
            solar,
        )
    };

    if let Some(weather) = &opts.weather
        && result.light_output.is_some_and(|l| l > 0.0)
    {
        result = apply_weather_modifiers(result, weather);
    }

    if let (Some(sim_max), Some(output)) = (opts.simulation_max_lux, result.light_output) {
        // `result.maxDailyOutput || CCT_DEFAULTS.maxLux`: 0 / missing / NaN fall back to the default peak.
        let daily_peak = match result.max_daily_output {
            Some(p) if p != 0.0 && !p.is_nan() => p,
            _ => cct_defaults::MAX_LUX,
        };
        if daily_peak > 0.0 {
            result.light_output = Some((output / daily_peak) * sim_max);
        }
    }

    if let (Some(max_lux), Some(output)) = (&opts.max_lux, result.light_output) {
        let effective = effective_max_lux(max_lux, result.cct);
        if effective > 0.0 {
            result.intensity = js::round((output / effective) * 1000.0);
        }
    }

    // Final safety: always clamp intensity to the requested bounds.
    result.intensity = js::min(max_intensity, js::max(min_intensity, result.intensity));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MaxLux;

    #[test]
    fn solar_day_cache_matches_uncached_across_all_curves_and_midnight() {
        let lat = 37.7852;
        let lon = -122.3874;
        let opts = CctOptions {
            intensity_min_pct: Some(5.0),
            intensity_max_pct: Some(25.0),
            max_lux: Some(MaxLux::from_pairs(vec![
                (2700.0, 9500.0),
                (5600.0, 15000.0),
                (6500.0, 14630.0),
            ])),
            weather: Some(WeatherOptions {
                cloud_cover: Some(0.35),
                precipitation: Some(Precipitation::Rain),
            }),
            ..CctOptions::default()
        };
        let mut cache = SolarDayCache::new(lat, lon);
        let start: Timestamp = "2026-06-21T00:00:00Z".parse().unwrap();
        for step in 0..36 {
            let t = Timestamp::from_millisecond(start.as_millisecond() + step * 3_600_000).unwrap();
            let ctx = cache.point_context(t);
            for curve in CurveType::ALL {
                let cached = calculate_cct_with_solar(lat, lon, t, &opts, curve, &ctx);
                let direct = calculate_cct(lat, lon, t, &opts, curve);
                assert_eq!(cached, direct, "mismatch at step={step}, curve={curve:?}");
            }
        }
    }
}
