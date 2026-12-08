//! Bluetooth mesh transport, verified controller and HTTP daemon for Aputure
//! Amaran lights: a Rust port of the TypeScript `src/ble/` daemon.
//!
//! Layers, bottom up:
//!
//! - [`backend`]: the Bluetooth stack behind a trait ([`btle`] implements it with btleplug);
//! - [`transport::MeshTransport`]: authenticated mesh proxy link with outage recovery;
//! - [`controller::VerifiedController`]: validated, serialized, read-back-verified control;
//! - [`server`]: the loopback HTTP API and dashboard used by the CLI;
//! - [`daemon::serve`]: startup/shutdown wiring for `amaran-cli ble serve`.

use std::sync::{Arc, RwLock};

#[macro_use]
pub mod console;

pub mod availability;
pub mod backend;
#[cfg(feature = "btleplug")]
pub mod btle;
pub mod circadian;
pub mod clock;
pub mod controller;
pub mod daemon;
pub mod dashboard;
pub mod desktop;
pub mod desktop_library;
pub mod error;
pub mod library;
pub mod link;
pub mod native_groups;
pub mod programs;
pub mod provision;
pub mod provisioning;
pub mod server;
pub mod service;
pub mod setup;
pub mod transport;

pub use error::{BleError, Result};

/// Mesh configuration shared by the controller and transport (Device-Key
/// import replaces the lights in place, as the TypeScript daemon does).
pub type SharedConfig = Arc<RwLock<amaran_mesh::MeshConfig>>;

/// Wraps a configuration for sharing.
pub fn shared_config(config: amaran_mesh::MeshConfig) -> SharedConfig {
    Arc::new(RwLock::new(config))
}
