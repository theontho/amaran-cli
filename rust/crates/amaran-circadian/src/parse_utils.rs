//! Strict number parsing for CLI values (port of `parseUtils.ts`).

use crate::error::DaylightError;
use crate::js;

/// `parseStrictNumber`: accepts only `-?(\d+|\d*\.\d+)` after trimming.
pub fn parse_strict_number(value: &str, label: &str) -> Result<f64, DaylightError> {
    let trimmed = js::trim(value);
    let body = trimmed.strip_prefix('-').unwrap_or(trimmed);
    let valid = match body.split_once('.') {
        None => !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()),
        Some((int, frac)) => {
            int.bytes().all(|b| b.is_ascii_digit())
                && !frac.is_empty()
                && frac.bytes().all(|b| b.is_ascii_digit())
        }
    };
    if !valid {
        return Err(DaylightError::Invalid(format!("{label} must be a number")));
    }
    Ok(js::number_from_str(trimmed))
}

/// A cloud cover value as given on the command line (`"0.5"`, `"50%"`) or as a number.
#[derive(Debug, Clone, PartialEq)]
pub enum CloudCoverInput {
    Text(String),
    Number(f64),
}

impl From<&str> for CloudCoverInput {
    fn from(s: &str) -> Self {
        CloudCoverInput::Text(s.to_string())
    }
}

impl From<f64> for CloudCoverInput {
    fn from(v: f64) -> Self {
        CloudCoverInput::Number(v)
    }
}

/// `parseCloudCover` for a string: a 0-1 fraction or a percentage with a trailing `%`.
pub fn parse_cloud_cover(value: &str) -> Result<f64, DaylightError> {
    let trimmed = js::trim(value);
    if let Some(pct) = trimmed.strip_suffix('%') {
        return validate_cloud_cover(parse_strict_number(pct, "cloud-cover")? / 100.0);
    }
    validate_cloud_cover(parse_strict_number(trimmed, "cloud-cover")?)
}

/// `parseCloudCover` for an optional string-or-number input.
pub fn parse_cloud_cover_input(
    value: Option<&CloudCoverInput>,
) -> Result<Option<f64>, DaylightError> {
    match value {
        None => Ok(None),
        Some(CloudCoverInput::Number(v)) => validate_cloud_cover(*v).map(Some),
        Some(CloudCoverInput::Text(s)) => parse_cloud_cover(s).map(Some),
    }
}

/// Range check for cloud cover (finite, 0..=1).
pub fn validate_cloud_cover(value: f64) -> Result<f64, DaylightError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(DaylightError::Range(
            "cloud-cover must be between 0 and 1, or between 0% and 100%".into(),
        ));
    }
    Ok(value)
}
