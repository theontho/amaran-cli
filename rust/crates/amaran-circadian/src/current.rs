//! The current circadian target for the configured location (port of `currentCct.ts`).

use crate::cct::{SolarDayCache, calculate_cct_with_solar};
use crate::constants::{DEFAULT_CURVE, EXTERNAL_FETCH_TIMEOUT, cct_defaults, validation};
use crate::error::DaylightError;
use crate::geoip::{self, Location, PUBLIC_IP_URL};
use crate::http::{self, HttpClient};
use crate::js;
use crate::math_util::{effective_max_lux, parse_max_lux_map};
use crate::parse_utils::{CloudCoverInput, parse_cloud_cover_input, parse_strict_number};
use crate::settings::DaylightSettings;
use crate::types::{
    CctOptions, CctResult, CurveType, MaxLux, Precipitation, WeatherOptions, parse_curve_type,
};
use crate::weather::{WeatherContext, WeatherData, get_weather_data};
use jiff::Timestamp;
use serde_json::Value;
use std::future::Future;

const MAX_LUX_ERROR: &str =
    "max-lux must be a positive number OR a map string like \"2700:8000,5600:10000\"";

/// Inputs from the command line (`CurrentCCTOptions`). Everything is optional; config and defaults fill the gaps.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CurrentCctOptions {
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// IP to geolocate instead of the public IP.
    pub ip: Option<String>,
    /// Defaults to now.
    pub time: Option<Timestamp>,
    pub curve: Option<String>,
    /// `--max-lux`: a positive number (simulation peak) or a `"CCT:LUX,..."` calibration map.
    pub max_lux: Option<String>,
    pub cloud_cover: Option<CloudCoverInput>,
    pub precipitation: Option<Precipitation>,
    /// `Some(true)` forces auto weather, `Some(false)` disables it, `None` follows the config.
    pub weather: Option<bool>,
}

/// External services used by [`calculate_current_cct`] (`CurrentCCTDeps`). [`LiveDeps`] is the real implementation.
pub trait CurrentCctDeps: Send + Sync {
    /// GET a JSON document (used for the public IP lookup).
    fn fetch_json(&self, url: &str) -> impl Future<Output = Result<Value, DaylightError>> + Send;
    /// Geolocate an IP synchronously (for mocks/tests). `Ok(None)` when unknown.
    fn location_from_ip(&self, ip: Option<&str>) -> Result<Option<Location>, DaylightError>;
    /// Async IP geolocation (defaults to [`Self::location_from_ip`]; [`LiveDeps`] uses cached HTTPS lookup).
    fn resolve_location_from_ip(
        &self,
        ip: Option<&str>,
    ) -> impl Future<Output = Result<Option<Location>, DaylightError>> + Send {
        let result = self.location_from_ip(ip);
        async move { result }
    }
    /// Single-hop self-location lookup when no explicit IP is provided.
    /// Returns `None` by default so mock implementations continue using `fetch_json(PUBLIC_IP_URL)`
    /// + `resolve_location_from_ip`; [`LiveDeps`] overrides this to call `https://ipwho.is/` once with caching.
    fn resolve_self_location(
        &self,
    ) -> impl Future<Output = Option<Result<Option<Location>, DaylightError>>> + Send {
        async { None }
    }
    /// Weather for a place and time.
    fn weather_data(
        &self,
        lat: f64,
        lon: f64,
        time: Timestamp,
    ) -> impl Future<Output = Result<WeatherData, DaylightError>> + Send;
}

/// Real services: HTTP via `H`, the wttr.in cache described by `weather`, and [`geoip::get_location_from_ip`].
#[derive(Debug, Clone)]
pub struct LiveDeps<H> {
    pub http: H,
    pub weather: WeatherContext,
}

impl<H: HttpClient> CurrentCctDeps for LiveDeps<H> {
    async fn fetch_json(&self, url: &str) -> Result<Value, DaylightError> {
        http::fetch_json(&self.http, url, EXTERNAL_FETCH_TIMEOUT).await
    }

    fn location_from_ip(&self, ip: Option<&str>) -> Result<Option<Location>, DaylightError> {
        geoip::get_location_from_ip(ip)
    }

    async fn resolve_location_from_ip(
        &self,
        ip: Option<&str>,
    ) -> Result<Option<Location>, DaylightError> {
        geoip::lookup_location_cached(
            &self.http,
            ip,
            self.weather.paths.cache.parent(),
            EXTERNAL_FETCH_TIMEOUT,
        )
        .await
    }

    async fn resolve_self_location(&self) -> Option<Result<Option<Location>, DaylightError>> {
        Some(
            geoip::lookup_location_cached(
                &self.http,
                None,
                self.weather.paths.cache.parent(),
                EXTERNAL_FETCH_TIMEOUT,
            )
            .await,
        )
    }

    async fn weather_data(
        &self,
        lat: f64,
        lon: f64,
        time: Timestamp,
    ) -> Result<WeatherData, DaylightError> {
        Ok(get_weather_data(&self.http, &self.weather, lat, lon, time).await)
    }
}

/// How weather adjustments were chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeatherMode {
    Auto,
    Manual,
    None,
}

impl WeatherMode {
    pub fn as_str(self) -> &'static str {
        match self {
            WeatherMode::Auto => "auto",
            WeatherMode::Manual => "manual",
            WeatherMode::None => "none",
        }
    }
}

/// Result of [`calculate_current_cct`] (`CurrentCCTResult`).
#[derive(Debug, Clone, PartialEq)]
pub struct CurrentCctResult {
    pub lat: f64,
    pub lon: f64,
    /// `"manual"`, `"config"` or `"geoip (<ip>)"`.
    pub source: String,
    pub time: Timestamp,
    pub curve_type: CurveType,
    pub result: CctResult,
    /// Brightness percent (one decimal), clamped to the configured bounds.
    pub percent: f64,
    pub mode_description: String,
    pub weather_options: Option<WeatherOptions>,
    pub weather_source: WeatherMode,
    /// For auto weather: `"api"`, `"cache"`, `"forecast"` or `"auto-weather unavailable"`.
    pub weather_data_source: Option<String>,
    pub system_max_lux: Option<MaxLux>,
    pub limit_max_lux: Option<f64>,
    pub effective_max_lux: Option<f64>,
    /// The result without the `--max-lux` simulation limit (only when a light capacity is known).
    pub original_result: Option<CctResult>,
    pub warnings: Vec<String>,
}

/// Validated intensity and CCT bounds (`resolveBounds`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub min_k: f64,
    pub max_k: f64,
    pub min_pct: f64,
    pub max_pct: f64,
}

/// `calculateCurrentCCT`: resolve location, curve, weather and max-lux settings, then compute the target.
pub async fn calculate_current_cct<D: CurrentCctDeps>(
    options: &CurrentCctOptions,
    settings: &DaylightSettings,
    deps: &D,
) -> Result<CurrentCctResult, DaylightError> {
    let time = options.time.unwrap_or_else(Timestamp::now);
    let mut warnings = Vec::new();
    let (lat, lon, source) = resolve_location(options, settings, deps).await?;
    let curve_type = resolve_curve_type(options.curve.as_deref(), settings, &mut warnings)?;
    let (weather_options, weather_source, weather_data_source) =
        resolve_weather(options, settings, lat, lon, time, deps, &mut warnings).await?;
    let (system_max_lux, limit_max_lux) =
        resolve_max_lux(options.max_lux.as_deref(), settings.max_lux.as_ref())?;
    let bounds = resolve_bounds(settings);

    let base = CctOptions {
        cct_min_k: Some(bounds.min_k),
        cct_max_k: Some(bounds.max_k),
        intensity_min_pct: Some(bounds.min_pct),
        intensity_max_pct: Some(bounds.max_pct),
        weather: weather_options,
        max_lux: system_max_lux.clone(),
        simulation_max_lux: None,
    };
    let mut solar_cache = SolarDayCache::new(lat, lon);
    let solar_ctx = solar_cache.point_context(time);
    let result = calculate_cct_with_solar(
        lat,
        lon,
        time,
        &CctOptions {
            simulation_max_lux: limit_max_lux,
            ..base.clone()
        },
        curve_type,
        &solar_ctx,
    );

    let mut effective = None;
    let mut original_result = None;
    let mut mode_description = "intensity curve".to_string();
    if let (Some(system), Some(_)) = (&system_max_lux, result.light_output) {
        let eff = effective_max_lux(system, result.cct);
        mode_description = match limit_max_lux {
            Some(limit) => format!(
                "circadian curve scaled to {} lux peak (capacity: {} lux)",
                js::number_to_string(limit),
                js::number_to_string(js::round(eff))
            ),
            None => format!(
                "max lux output of light system ({} lux @ {}K)",
                js::number_to_string(js::round(eff)),
                js::number_to_string(result.cct)
            ),
        };
        effective = Some(eff);
        original_result = Some(if limit_max_lux.is_none() {
            result
        } else {
            calculate_cct_with_solar(lat, lon, time, &base, curve_type, &solar_ctx)
        });
    }

    let raw_percent = result.intensity / 10.0;
    let clamped = js::min(bounds.max_pct, js::max(bounds.min_pct, raw_percent));

    Ok(CurrentCctResult {
        lat,
        lon,
        source,
        time,
        curve_type,
        result,
        percent: js::round(clamped * 10.0) / 10.0,
        mode_description,
        weather_options,
        weather_source,
        weather_data_source,
        system_max_lux,
        limit_max_lux,
        effective_max_lux: effective,
        original_result,
        warnings,
    })
}

async fn resolve_location<D: CurrentCctDeps>(
    options: &CurrentCctOptions,
    settings: &DaylightSettings,
    deps: &D,
) -> Result<(f64, f64, String), DaylightError> {
    if options.lat.is_some() || options.lon.is_some() {
        let (Some(lat), Some(lon)) = (options.lat, options.lon) else {
            return Err(DaylightError::Invalid(
                "Use both --lat and --lon to specify a manual location.".into(),
            ));
        };
        validate_location(lat, lon)?;
        return Ok((lat, lon, "manual".into()));
    }
    if let (Some(lat), Some(lon)) = (settings.latitude, settings.longitude) {
        validate_location(lat, lon)?;
        return Ok((lat, lon, "config".into()));
    }

    if options.ip.as_deref().is_none_or(str::is_empty)
        && let Some(single_hop) = deps.resolve_self_location().await
    {
        let location = single_hop.ok().flatten();
        let Some(loc) = location else {
            return Err(DaylightError::Location(
                "Could not determine location from IP. Use --lat and --lon to specify manually, or set defaults with: amaran config --lat <lat> --lon <lon>".into(),
            ));
        };
        let Some((lat, lon)) = loc.ll else {
            return Err(DaylightError::Location(
                "Could not determine location from IP. Use --lat and --lon to specify manually, or set defaults with: amaran config --lat <lat> --lon <lon>".into(),
            ));
        };
        validate_location(lat, lon)?;
        return Ok((
            lat,
            lon,
            format!("geoip ({})", loc.ip.as_deref().unwrap_or("auto")),
        ));
    }

    let ip = match &options.ip {
        Some(ip) if !ip.is_empty() => Some(ip.clone()),
        _ => match deps.fetch_json(PUBLIC_IP_URL).await {
            Ok(data) => geoip::read_ip(&data),
            Err(_) => Some("127.0.0.1".into()),
        },
    };
    let location = deps.resolve_location_from_ip(ip.as_deref()).await?;
    let Some((lat, lon)) = location.and_then(|l| l.ll) else {
        return Err(DaylightError::Location(
            "Could not determine location from IP. Use --lat and --lon to specify manually, or set defaults with: amaran config --lat <lat> --lon <lon>".into(),
        ));
    };
    validate_location(lat, lon)?;
    Ok((
        lat,
        lon,
        format!("geoip ({})", ip.as_deref().unwrap_or("undefined")),
    ))
}

fn resolve_curve_type(
    curve: Option<&str>,
    settings: &DaylightSettings,
    warnings: &mut Vec<String>,
) -> Result<CurveType, DaylightError> {
    if let Some(curve) = curve.filter(|c| !c.is_empty()) {
        return parse_curve_type(curve);
    }
    if let Some(default) = settings.default_curve.as_deref().filter(|c| !c.is_empty()) {
        match parse_curve_type(default) {
            Ok(c) => return Ok(c),
            Err(_) => warnings.push(format!(
                "Warning: Invalid default curve in config: {default}. Using '{}' as fallback.",
                DEFAULT_CURVE.as_str()
            )),
        }
    }
    Ok(DEFAULT_CURVE)
}

async fn resolve_weather<D: CurrentCctDeps>(
    options: &CurrentCctOptions,
    settings: &DaylightSettings,
    lat: f64,
    lon: f64,
    time: Timestamp,
    deps: &D,
    warnings: &mut Vec<String>,
) -> Result<(Option<WeatherOptions>, WeatherMode, Option<String>), DaylightError> {
    let use_auto = options.weather == Some(true)
        || (options.weather.is_none() && settings.weather == Some(true));
    if use_auto {
        return Ok(match deps.weather_data(lat, lon, time).await {
            Ok(weather) => (
                Some(weather.options()),
                WeatherMode::Auto,
                Some(weather.source.as_str().to_string()),
            ),
            Err(error) => {
                warnings.push(format!(
                    "Warning: Auto-weather unavailable ({error}). Continuing without weather adjustments."
                ));
                (
                    None,
                    WeatherMode::None,
                    Some("auto-weather unavailable".into()),
                )
            }
        });
    }

    let cloud_cover = parse_cloud_cover_input(options.cloud_cover.as_ref())?;
    if cloud_cover.is_some() || options.precipitation.is_some() {
        return Ok((
            Some(WeatherOptions {
                cloud_cover,
                precipitation: options.precipitation,
            }),
            WeatherMode::Manual,
            None,
        ));
    }
    Ok((None, WeatherMode::None, None))
}

/// `resolveMaxLux`: the light system capacity and the optional simulation limit from `--max-lux` and the config.
pub fn resolve_max_lux(
    input: Option<&str>,
    config_max_lux: Option<&MaxLux>,
) -> Result<(Option<MaxLux>, Option<f64>), DaylightError> {
    let system = config_max_lux.cloned();
    let Some(input) = input.filter(|s| !s.is_empty()) else {
        return Ok((system, None));
    };
    if input.contains(':') {
        let map =
            parse_max_lux_map(input).ok_or_else(|| DaylightError::Invalid(MAX_LUX_ERROR.into()))?;
        return Ok((Some(map), None));
    }
    let parsed = parse_strict_number(input, "max-lux")
        .map_err(|_| DaylightError::Invalid(MAX_LUX_ERROR.into()))?;
    if parsed <= 0.0 {
        return Err(DaylightError::Invalid(MAX_LUX_ERROR.into()));
    }
    Ok((Some(system.unwrap_or(MaxLux::Single(parsed))), Some(parsed)))
}

/// `resolveBounds`: CCT and intensity bounds from the config, clamped to the valid ranges.
pub fn resolve_bounds(settings: &DaylightSettings) -> Bounds {
    let clamp_cct = |v: f64| js::clamp(v, validation::CCT.0, validation::CCT.1);
    let min_k = settings
        .cct_min
        .map(clamp_cct)
        .unwrap_or(cct_defaults::CCT_MIN_K);
    let max_k = settings
        .cct_max
        .map(clamp_cct)
        .unwrap_or(cct_defaults::CCT_MAX_K);
    let min_cfg = settings
        .intensity_min
        .unwrap_or(cct_defaults::INTENSITY_MIN_PCT);
    let max_cfg = settings
        .intensity_max
        .unwrap_or(cct_defaults::INTENSITY_MAX_PCT);
    let (lo, hi) = validation::INTENSITY;
    Bounds {
        min_k: js::min(min_k, max_k),
        max_k: js::max(min_k, max_k),
        min_pct: js::clamp(js::min(min_cfg, max_cfg), lo, hi),
        max_pct: js::clamp(js::max(min_cfg, max_cfg), lo, hi),
    }
}

/// Latitude/longitude range check with the TypeScript error messages.
pub fn validate_location(lat: f64, lon: f64) -> Result<(), DaylightError> {
    let (lat_min, lat_max) = validation::LATITUDE;
    let (lon_min, lon_max) = validation::LONGITUDE;
    if lat.is_nan() || lat < lat_min || lat > lat_max {
        return Err(DaylightError::Invalid(format!(
            "Latitude must be between {lat_min} and {lat_max}"
        )));
    }
    if lon.is_nan() || lon < lon_min || lon > lon_max {
        return Err(DaylightError::Invalid(format!(
            "Longitude must be between {lon_min} and {lon_max}"
        )));
    }
    Ok(())
}
