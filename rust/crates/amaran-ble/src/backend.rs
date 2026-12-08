//! The Bluetooth stack behind the mesh transport.
//!
//! [`BleAdapter`] and [`BlePeripheral`] are the only parts of the daemon that
//! touch a real radio. The production implementation is
//! [`crate::btle::BtleplugAdapter`]; tests substitute a fake that speaks real
//! mesh PDUs, the way the TypeScript tests replaced noble.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::error::Result;

/// 16-bit UUID of the Mesh Provisioning service.
pub const MESH_PROVISIONING_SERVICE: u16 = 0x1827;
/// 16-bit UUID of the Mesh Proxy service.
pub const MESH_PROXY_SERVICE: u16 = 0x1828;
/// Mesh Provisioning Data In (write without response).
pub const MESH_PROVISIONING_DATA_IN: u16 = 0x2adb;
/// Mesh Provisioning Data Out (notify).
pub const MESH_PROVISIONING_DATA_OUT: u16 = 0x2adc;
/// Mesh Proxy Data In (write without response).
pub const MESH_PROXY_DATA_IN: u16 = 0x2add;
/// Mesh Proxy Data Out (notify).
pub const MESH_PROXY_DATA_OUT: u16 = 0x2ade;

/// One received advertisement (or scan response).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertisement {
    /// Platform peripheral identifier (address on Linux, UUID on macOS).
    pub id: String,
    pub rssi: Option<i16>,
    pub local_name: Option<String>,
    /// Service data keyed by 16-bit service UUID.
    pub service_data: Vec<(u16, Vec<u8>)>,
}

impl Advertisement {
    pub fn service(&self, uuid: u16) -> Option<&[u8]> {
        self.service_data
            .iter()
            .find(|(id, _)| *id == uuid)
            .map(|(_, data)| data.as_slice())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeripheralState {
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
}

/// What service discovery found on a proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyCharacteristics {
    /// Data In advertises acknowledged writes; otherwise write without response is used.
    pub supports_write_with_response: bool,
}

#[async_trait]
pub trait BleAdapter: Send + Sync {
    /// Resolves once the adapter is powered on. Fails promptly with
    /// `Bluetooth is poweredOff|unauthorized|unsupported` for terminal states.
    async fn wait_powered_on(&self) -> Result<()>;
    /// Whether the adapter is powered on right now.
    async fn powered_on(&self) -> bool;
    /// Starts scanning for advertisements carrying `service` (16-bit UUID).
    /// Advertisements are delivered until [`Self::stop_scan`].
    async fn start_scan(&self, service: u16) -> Result<mpsc::UnboundedReceiver<Advertisement>>;
    async fn stop_scan(&self) -> Result<()>;
    /// Drops any per-address discovery cache the stack keeps while no
    /// connection exists. Long-running daemons hear rotating random addresses
    /// from phones and other devices; a cache that is never evicted grows
    /// without bound (noble's `Gap._discoveries` reached 143k entries).
    async fn clear_scan_cache(&self) {}
    /// A handle for a peripheral seen during the current scan.
    async fn peripheral(&self, id: &str) -> Result<Arc<dyn BlePeripheral>>;
    /// Best-effort adapter recovery before the daemon exits for its supervisor.
    async fn reset(&self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
pub trait BlePeripheral: Send + Sync {
    fn id(&self) -> String;
    fn state(&self) -> PeripheralState;
    /// Establishes the connection; may never complete on a stuck stack.
    async fn connect(&self) -> Result<()>;
    /// Cancels a pending connection attempt; the pending `connect` should fail.
    fn cancel_connect(&self);
    /// Discovers the Mesh Proxy service and its Data In/Out characteristics.
    async fn discover_proxy(&self) -> Result<ProxyCharacteristics>;
    /// Discovers the Mesh Provisioning service (PB-GATT); afterwards
    /// [`Self::subscribe`] and [`Self::write`] use its Data Out/In.
    async fn discover_provisioning(&self) -> Result<ProxyCharacteristics> {
        Err(crate::error::BleError::msg(
            "Mesh provisioning is unavailable on this adapter",
        ))
    }
    /// Subscribes to Data Out notifications.
    async fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<Vec<u8>>>;
    /// Writes one proxy fragment to Data In.
    async fn write(&self, data: &[u8], without_response: bool) -> Result<()>;
    async fn disconnect(&self) -> Result<()>;
    /// Resolves after the link drops (including remote disconnects).
    async fn disconnected(&self);
}
