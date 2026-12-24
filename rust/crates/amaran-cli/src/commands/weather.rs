//! `weather` (port of `commands/daylightSimulation/weather.ts`).

use amaran_circadian::geoip::{PUBLIC_IP_URL, lookup_location_from_ip, read_ip};
use amaran_circadian::http::fetch_json;
use amaran_circadian::js::{number_to_string as num, round};
use amaran_circadian::{WeatherSource, format_location, get_weather_data, parse_strict_number};
use anyhow::Result;
use serde_json::{Value, json};

use crate::circadian::{http_client, load_settings, local_tz, time_default, weather_context};
use crate::cli::WeatherArgs;
use crate::commands::exit_with;
use crate::style::{blue, gray};

pub async fn run(args: WeatherArgs) -> Result<()> {
    let mut location: Option<(f64, f64)> = None;
    let mut source = String::new();

    if let (Some(lat), Some(lon)) = (&args.lat, &args.lon) {
        let lat =
            parse_strict_number(lat, "Latitude").unwrap_or_else(|e| exit_with(&e.to_string()));
        let lon =
            parse_strict_number(lon, "Longitude").unwrap_or_else(|e| exit_with(&e.to_string()));
        if !(-90.0..=90.0).contains(&lat) {
            exit_with("Latitude must be between -90 and 90");
        }
        if !(-180.0..=180.0).contains(&lon) {
            exit_with("Longitude must be between -180 and 180");
        }
        location = Some((lat, lon));
        source = "manual".into();
    } else {
        let (_, settings) = load_settings()?;
        if let (Some(lat), Some(lon)) = (settings.latitude, settings.longitude) {
            location = Some((lat, lon));
            source = "config".into();
        }
    }

    let http = http_client();
    if location.is_none() {
        let ip = match args.ip.clone().filter(|ip| !ip.is_empty()) {
            Some(ip) => ip,
            None => fetch_json(
                &http,
                PUBLIC_IP_URL,
                amaran_circadian::constants::EXTERNAL_FETCH_TIMEOUT,
            )
            .await
            .ok()
            .and_then(|data| read_ip(&data))
            .unwrap_or_else(|| "127.0.0.1".into()),
        };
        match lookup_location_from_ip(
            &http,
            Some(&ip),
            amaran_circadian::constants::EXTERNAL_FETCH_TIMEOUT,
        )
        .await
        {
            Ok(Some(found)) => {
                if let Some(ll) = found.ll {
                    location = Some(ll);
                    source = format!("geoip ({ip})");
                }
            }
            Ok(None) => {}
            Err(error) => exit_with(&error.to_string()),
        }
    }
    let Some((lat, lon)) = location else {
        exit_with("Could not determine location. Use --lat and --lon or configure defaults.");
    };

    let ctx = weather_context();
    if args.debug {
        crate::console::enable_debug_log();
    }
    let weather = get_weather_data(&http, &ctx, lat, lon, jiff::Timestamp::now()).await;
    let current = weather
        .raw
        .as_ref()
        .and_then(|raw| raw.get("current_condition"))
        .and_then(|c| c.get(0));
    let description = weather
        .description
        .clone()
        .filter(|d| !d.is_empty())
        .or_else(|| {
            current
                .and_then(|c| c.pointer("/weatherDesc/0/value"))
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
                .map(str::to_string)
        });
    let temp_c = weather.temp_c.clone().filter(|t| !t.is_empty());

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "location": format_location(lat, lon, &source, args.privacy_off),
                "source": weather.source.as_str(),
                "description": description,
                "tempC": temp_c,
                "effectiveTime": weather.effective_time,
                "dataTimestamp": weather.data_timestamp,
                "cloudCover": weather.cloud_cover,
                "precipitation": weather.precipitation.as_str(),
            }))?
        );
        return Ok(());
    }

    println!(
        "{}",
        blue(&format!(
            "Weather for {}",
            format_location(lat, lon, &source, args.privacy_off)
        ))
    );
    if description.is_some() || temp_c.is_some() {
        let temp = temp_c.or_else(|| {
            current
                .and_then(|c| c.get("temp_C"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        });
        println!(
            "{}",
            gray(&format!(
                "  Current: {}, {}°C",
                description.as_deref().unwrap_or("Unknown"),
                temp.as_deref().unwrap_or("?")
            ))
        );
    }

    let now = jiff::Timestamp::now();
    let tz = local_tz();
    println!(
        "{}",
        gray(&format!("  Current Time: {}", time_default(now, &tz)))
    );
    let source_desc = match weather.source {
        WeatherSource::Api => {
            if weather
                .raw
                .as_ref()
                .is_some_and(amaran_circadian::weather::is_open_meteo_response)
            {
                "Open-Meteo API (Current Condition)"
            } else {
                "wttr.in API (Current Condition)"
            }
        }
        WeatherSource::Forecast => "Hourly Forecast (Cache)",
        WeatherSource::Cache => "Cache (Current Condition)",
    };
    println!("{}", gray(&format!("  Source: {source_desc}")));

    if let Some(effective) = weather.effective_time.as_deref().filter(|e| !e.is_empty()) {
        let mut info = vec![effective.to_string()];
        if let Some(stamp) = weather.data_timestamp.filter(|t| *t != 0) {
            let diff = (now.as_millisecond() - stamp) as f64;
            let mins = round(diff.abs() / 60000.0);
            info.push(if diff >= 0.0 {
                format!("({}m ago)", num(mins))
            } else {
                format!("(in {}m)", num(mins))
            });
        }
        println!("{}", gray(&format!("  Weather Time: {}", info.join(" "))));
    }
    println!("{}", blue("  Lighting Parameters:"));
    println!(
        "{}",
        gray(&format!(
            "    Cloud Cover: {}%",
            num(round(weather.cloud_cover * 100.0))
        ))
    );
    println!(
        "{}",
        gray(&format!(
            "    Precipitation: {}",
            weather.precipitation.as_str()
        ))
    );

    if args.debug
        && let Some(current) = current
    {
        println!(
            "{} {}",
            gray("  Full data:"),
            crate::js::stringify_pretty(Some(current))
        );
    }
    Ok(())
}
