//! The mesh link the controller drives (`MeshLink` in `controller.ts`).
//!
//! [`crate::transport::MeshTransport`] implements it over a real (or fake)
//! Bluetooth adapter; tests may also implement it directly.

use async_trait::async_trait;
use serde::Serialize;

use amaran_mesh::product::ProductInfo;
use amaran_mesh::{FanState, FixtureState};

use crate::availability::ConnectionStatus;
use crate::error::{BleError, Result};

/// Accepts a decrypted configuration response.
pub type Accept = Box<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// An unprovisioned device seen during a read-only provisioning scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnprovisionedDevice {
    pub id: String,
    pub uuid: String,
    pub oob_information: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rssi: Option<i16>,
}

#[async_trait]
pub trait MeshLink: Send + Sync {
    /// Authenticated and connected to a proxy.
    fn ready(&self) -> bool;
    /// Notifies when `ready()` changes, if supported by this link.
    fn subscribe_ready(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        None
    }
    /// Connection diagnostics; `None` for links without backoff state.
    fn connection_status(&self) -> Option<ConnectionStatus> {
        None
    }
    /// Clears offline retry backoff when an explicit user action requests a fresh attempt.
    fn wake(&self) {}
    async fn connect(&self) -> Result<()>;
    /// Never fails; problems are recorded in the connection status.
    async fn disconnect(&self);
    async fn send(&self, address: u16, payload: &[u8]) -> Result<()>;
    async fn read_state(&self, address: u16) -> Result<FixtureState>;
    async fn read_fan(&self, _address: u16) -> Result<FanState> {
        Err(BleError::msg("Fan readback is unavailable"))
    }
    async fn read_product_info(&self, _address: u16) -> Result<ProductInfo> {
        Err(BleError::msg("Product information readback is unavailable"))
    }
    /// Whether Device-Key configuration messages are supported.
    fn supports_configuration(&self) -> bool {
        false
    }
    async fn configuration(
        &self,
        _address: u16,
        _request: &[u8],
        _accept: Accept,
    ) -> Result<Vec<u8>> {
        Err(BleError::msg(
            "Native configuration transport is unavailable",
        ))
    }
    async fn discover_unprovisioned(&self) -> Result<Vec<UnprovisionedDevice>> {
        Err(BleError::msg("Provisioning discovery is unavailable"))
    }
}
