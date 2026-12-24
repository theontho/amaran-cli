//! IP geolocation for circadian location fallback.
//!
//! Resolves an IP address to coordinates via HTTPS (`ipwho.is`) instead of bundling a 110 MB
//! offline GeoIP database into the native binary. Loopback/missing addresses return `Ok(None)`
//! without making any network request.

use crate::error::DaylightError;
use crate::http::{self, HttpClient};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::IpAddr;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Location {
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    /// (latitude, longitude)
    pub ll: Option<(f64, f64)>,
}

/// The public-IP lookup service.
pub const PUBLIC_IP_URL: &str = "https://api.ipify.org?format=json";

/// Returns whether an IP address is empty, loopback, or non-routable for GeoIP.
pub fn is_local_ip(ip: Option<&str>) -> bool {
    let Some(raw) = ip.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if matches!(raw, "127.0.0.1" | "::1" | "localhost") {
        return true;
    }
    raw.parse::<IpAddr>().is_ok_and(|addr| addr.is_loopback())
}

/// Builds the `ipwho.is` HTTPS lookup URL for `ip` (or self-IP if omitted).
pub fn ipwhois_url(ip: Option<&str>) -> String {
    match ip.map(str::trim).filter(|s| !s.is_empty()) {
        Some(addr) => format!("https://ipwho.is/{addr}"),
        None => "https://ipwho.is/".to_owned(),
    }
}

/// Parses an `ipwho.is` JSON payload into a [`Location`].
pub fn parse_ipwhois_response(data: &Value) -> Option<Location> {
    if data.get("success").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let lat = data.get("latitude").and_then(Value::as_f64)?;
    let lon = data.get("longitude").and_then(Value::as_f64)?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    let text = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Some(Location {
        city: text("city"),
        region: text("region"),
        country: text("country_code").or_else(|| text("country")),
        ll: Some((lat, lon)),
    })
}

/// Asynchronous HTTPS IP geolocation lookup using `ipwho.is`.
pub async fn lookup_location_from_ip<H: HttpClient>(
    http: &H,
    ip: Option<&str>,
    timeout: Duration,
) -> Result<Option<Location>, DaylightError> {
    if is_local_ip(ip) {
        return Ok(None);
    }
    let url = ipwhois_url(ip);
    let data = http::fetch_json(http, &url, timeout).await?;
    Ok(parse_ipwhois_response(&data))
}

/// Synchronous placeholder retained for callers without an async HTTP client.
/// Prefer [`lookup_location_from_ip`] or [`crate::CurrentCctDeps::resolve_location_from_ip`].
pub fn get_location_from_ip(ip: Option<&str>) -> Result<Option<Location>, DaylightError> {
    if is_local_ip(ip) {
        Ok(None)
    } else {
        Err(DaylightError::GeoIpUnavailable)
    }
}

/// `readIp`: the `ip` string field of an ipify response.
pub fn read_ip(data: &Value) -> Option<String> {
    data.get("ip").and_then(Value::as_str).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpResponse;
    use serde_json::json;

    struct FakeGeoHttp(Value);

    impl HttpClient for FakeGeoHttp {
        async fn get(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
        ) -> Result<HttpResponse, DaylightError> {
            assert_eq!(url, "https://ipwho.is/8.8.8.8");
            Ok(HttpResponse {
                status: 200,
                status_text: "OK".into(),
                body: self.0.to_string(),
            })
        }
    }

    #[tokio::test]
    async fn resolves_public_ip_and_skips_loopback() {
        let http = FakeGeoHttp(json!({
            "success": true,
            "city": "Mountain View",
            "region": "California",
            "country_code": "US",
            "latitude": 37.386,
            "longitude": -122.0838
        }));
        assert_eq!(
            lookup_location_from_ip(&http, Some("127.0.0.1"), Duration::from_secs(1))
                .await
                .unwrap(),
            None
        );
        let loc = lookup_location_from_ip(&http, Some("8.8.8.8"), Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loc.city.as_deref(), Some("Mountain View"));
        assert_eq!(loc.country.as_deref(), Some("US"));
        assert_eq!(loc.ll, Some((37.386, -122.0838)));
    }
}
