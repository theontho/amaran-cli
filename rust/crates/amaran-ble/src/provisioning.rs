//! Read-only scan for unprovisioned mesh devices (port of `provisioning.ts`).

use std::time::Duration;

use indexmap::IndexMap;

use amaran_mesh::product::provisioning_advertisement;

use crate::backend::{BleAdapter, MESH_PROVISIONING_SERVICE};
use crate::clock::deadline;
use crate::error::{BleError, Result};
use crate::link::UnprovisionedDevice;

/// Lists devices advertising the Mesh Provisioning service for five seconds.
/// It never pairs, resets or provisions anything.
pub async fn discover_unprovisioned(adapter: &dyn BleAdapter) -> Result<Vec<UnprovisionedDevice>> {
    if !adapter.powered_on().await {
        deadline(
            adapter.wait_powered_on(),
            10_000,
            crate::transport::ADAPTER_LABEL,
        )
        .await
        .map_err(|error| {
            BleError::msg(format!(
                "Bluetooth must be powered on before discovery: {error}"
            ))
        })?;
    }
    let mut advertisements = match deadline(
        adapter.start_scan(MESH_PROVISIONING_SERVICE),
        5000,
        "Provisioning scan start",
    )
    .await
    {
        Ok(advertisements) => advertisements,
        Err(error) => {
            let _ = deadline(adapter.stop_scan(), 3000, "Provisioning scan stop").await;
            return Err(error);
        }
    };
    let mut devices: IndexMap<String, UnprovisionedDevice> = IndexMap::new();
    let scanned = async {
        let end = tokio::time::Instant::now() + Duration::from_millis(5000);
        let mut open = true;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(end) => break,
                advertisement = advertisements.recv(), if open => match advertisement {
                    Some(advertisement) => {
                        let Some(data) = advertisement.service(MESH_PROVISIONING_SERVICE) else { continue };
                        let Some(parsed) = provisioning_advertisement(data) else { continue };
                        devices.insert(parsed.uuid.clone(), UnprovisionedDevice {
                            id: advertisement.id.clone(),
                            uuid: parsed.uuid,
                            oob_information: parsed.oob_information,
                            name: advertisement.local_name.clone(),
                            rssi: advertisement.rssi.filter(|rssi| *rssi != 127),
                        });
                    }
                    None => open = false,
                },
            }
        }
        Ok::<(), BleError>(())
    }
    .await;
    let stopped = deadline(adapter.stop_scan(), 3000, "Provisioning scan stop").await;
    scanned?;
    stopped?;
    Ok(devices.into_values().collect())
}
