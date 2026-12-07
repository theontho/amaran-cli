//! Error type shared by the transport, controller and HTTP API.
//!
//! The variants mirror the TypeScript error classes that changed HTTP status
//! codes: `BleUnavailableError` and `DeadlineError` map to 503, everything else
//! to 400. Messages are kept identical to the TypeScript implementation.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BleError {
    /// Bluetooth is offline or backing off (`BleUnavailableError`).
    Unavailable {
        message: String,
        retry_after_ms: u64,
    },
    /// An operation exceeded its deadline (`DeadlineError`): "`{label}` timed out".
    Deadline { label: String },
    /// The request was cancelled (an aborted `AbortSignal`).
    Aborted { message: String },
    /// Thermal protection is active (`FanThermalError`).
    Thermal(String),
    /// Any other failure.
    Message(String),
}

pub type Result<T, E = BleError> = std::result::Result<T, E>;

impl BleError {
    pub fn msg(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
    pub fn unavailable(message: impl Into<String>, retry_after_ms: u64) -> Self {
        Self::Unavailable {
            message: message.into(),
            retry_after_ms,
        }
    }
    pub fn deadline(label: impl Into<String>) -> Self {
        Self::Deadline {
            label: label.into(),
        }
    }
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }
    /// Whether the HTTP API reports this error as 503 Service Unavailable.
    pub fn is_service_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable { .. } | Self::Deadline { .. })
    }
    /// The `retry-after` hint in seconds for unavailable errors.
    pub fn retry_after_seconds(&self) -> Option<u64> {
        match self {
            Self::Unavailable { retry_after_ms, .. } => {
                Some((retry_after_ms.div_ceil(1000)).max(1))
            }
            _ => None,
        }
    }
}

impl fmt::Display for BleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable { message, .. }
            | Self::Aborted { message }
            | Self::Thermal(message) => f.write_str(message),
            Self::Deadline { label } => write!(f, "{label} timed out"),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for BleError {}

impl From<amaran_mesh::Error> for BleError {
    fn from(error: amaran_mesh::Error) -> Self {
        Self::Message(error.to_string())
    }
}

impl From<std::io::Error> for BleError {
    fn from(error: std::io::Error) -> Self {
        Self::Message(error.to_string())
    }
}

impl From<serde_json::Error> for BleError {
    fn from(error: serde_json::Error) -> Self {
        Self::Message(error.to_string())
    }
}
