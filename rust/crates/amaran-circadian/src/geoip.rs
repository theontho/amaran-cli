//! IP geolocation (port of `geoipUtil.ts`).
//!
//! The TypeScript resolves the public IP through `api.ipify.org` and then looks it up in the bundled `geoip-lite`
//! database (~110 MB, loaded lazily). There is no equivalent offline database in this crate yet, so
//! [`get_location_from_ip`] keeps the TypeScript behaviour for missing/loopback addresses (`Ok(None)`) and returns
//! [`DaylightError::GeoIpUnavailable`] for real addresses.
//!
//! TODO: plug in an IP database (e.g. a MaxMind GeoLite2 reader) or an opt-in online lookup.
//! Callers can already inject their own lookup through [`crate::CurrentCctDeps::location_from_ip`].

use crate::error::DaylightError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Location {
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    /// (latitude, longitude)
    pub ll: Option<(f64, f64)>,
}

/// The public-IP lookup service the TypeScript uses.
pub const PUBLIC_IP_URL: &str = "https://api.ipify.org?format=json";

/// Look up a location for an IP address. See the module docs: real lookups are not implemented yet.
pub fn get_location_from_ip(ip: Option<&str>) -> Result<Option<Location>, DaylightError> {
    match ip {
        None | Some("") | Some("127.0.0.1") | Some("::1") => Ok(None),
        Some(_) => Err(DaylightError::GeoIpUnavailable),
    }
}

/// `readIp`: the `ip` string field of an ipify response.
pub fn read_ip(data: &serde_json::Value) -> Option<String> {
    data.get("ip").and_then(|v| v.as_str()).map(str::to_string)
}
