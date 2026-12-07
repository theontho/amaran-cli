use std::path::PathBuf;

/// Errors raised by the mesh protocol layer.
///
/// User-visible messages are kept identical to the TypeScript implementation so
/// that CLI output and HTTP error bodies stay the same across the migration.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A validation or protocol error whose message mirrors the TypeScript `Error`.
    #[error("{0}")]
    Invalid(String),
    /// Schema validation failed with one or more issues (the TypeScript code used zod).
    #[error("{}", .0.join("; "))]
    Schema(Vec<String>),
    /// AES-CCM authentication failed (same text as Node's `decipher.final()` error).
    #[error("Unsupported state or unable to authenticate data")]
    Authentication,
    #[error(
        "BLE state is locked: {}. Stop the existing daemon; after a crash verify no daemon is running before removing this lock.",
        .0.display()
    )]
    Locked(PathBuf),
    #[error(
        "Mesh sequence state is missing. Restore it from backup; never restart counters on an existing mesh."
    )]
    SequenceMissing,
    #[error("Mesh sequence identity changed; refusing to reuse counters")]
    SequenceIdentityChanged,
    #[error("Mesh sequence exhausted; reprovision before sending more commands")]
    SequenceExhausted,
    #[error("Sequence store is closed")]
    SequenceClosed,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Error {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
