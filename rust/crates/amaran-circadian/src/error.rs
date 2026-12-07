//! Error type for the daylight crate. Messages match the TypeScript error messages.

use crate::constants::ERROR_INVALID_CURVE;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DaylightError {
    /// An unknown curve name (`ERROR_MESSAGES.invalidCurve`).
    #[error("{}", ERROR_INVALID_CURVE.as_str())]
    InvalidCurve,
    /// Bad user input (TypeScript `Error`).
    #[error("{0}")]
    Invalid(String),
    /// A value out of range (TypeScript `RangeError`).
    #[error("{0}")]
    Range(String),
    /// Location could not be determined.
    #[error("{0}")]
    Location(String),
    /// IP geolocation is not available in the Rust port (the TypeScript uses the bundled geoip-lite database).
    #[error(
        "IP geolocation is not supported yet; set a location with --lat and --lon, or set defaults with: amaran-cli config --lat <lat> --lon <lon>"
    )]
    GeoIpUnavailable,
    /// A network request failed or timed out.
    #[error("{0}")]
    Http(String),
    /// Anything else (e.g. a schedule that cannot be built).
    #[error("{0}")]
    Other(String),
}
