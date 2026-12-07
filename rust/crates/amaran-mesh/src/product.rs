//! Product information replies and provisioning advertisements (ports of
//! `src/ble/settings.ts` and `provisioningAdvertisement` from
//! `src/ble/provisioning.ts`).

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::packets::{checksum_valid, packet_bits};

/// Native effect families a fixture advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductEffects {
    pub manual: bool,
    pub music: bool,
    pub picker: bool,
    pub program: bool,
    pub touchbar: bool,
}

/// Decoded product information (reply type `0x00`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProductInfo {
    pub driver_software: u32,
    pub driver_hardware: u32,
    pub controller_software: u32,
    pub controller_hardware: u32,
    pub protocol_version: u32,
    pub cct_min: u32,
    pub cct_max: u32,
    pub effects: ProductEffects,
}

/// Decodes a product information reply; `Ok(None)` for other packets.
pub fn decode_product_info(data: &[u8]) -> Result<Option<ProductInfo>> {
    if data.len() != 10 || (data[9] & 127) != 0 {
        return Ok(None);
    }
    if !checksum_valid(data) {
        return Err(Error::invalid("Invalid product information checksum"));
    }
    let bits = packet_bits(data);
    let field = |offset: u32, mask: u128| ((bits >> offset) & mask) as u32;
    Ok(Some(ProductInfo {
        driver_software: field(10, 63),
        driver_hardware: field(16, 63),
        controller_software: field(22, 63),
        controller_hardware: field(28, 63),
        protocol_version: field(66, 63),
        cct_min: field(50, 127) * 100,
        cct_max: field(43, 127) * 100,
        effects: ProductEffects {
            manual: field(38, 1) != 0,
            music: field(34, 1) != 0,
            picker: field(36, 1) != 0,
            program: field(37, 1) != 0,
            touchbar: field(35, 1) != 0,
        },
    }))
}

/// Device UUID and OOB information from Mesh Provisioning service data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisioningAdvertisement {
    /// 32 lowercase hex characters.
    pub uuid: String,
    /// 4 lowercase hex characters.
    pub oob_information: String,
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Parses Mesh Provisioning service data (18 or 22 bytes).
pub fn provisioning_advertisement(data: &[u8]) -> Option<ProvisioningAdvertisement> {
    if data.len() != 18 && data.len() != 22 {
        return None;
    }
    Some(ProvisioningAdvertisement {
        uuid: hex(&data[..16]),
        oob_information: hex(&data[16..18]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packets::packet;

    #[test]
    fn decodes_native_product_fields() {
        let mut data = packet(
            0,
            (12 << 16) | (11 << 22) | (13 << 28) | (65 << 43) | (27 << 50) | (39 << 66),
        );
        let info = decode_product_info(&data).unwrap().unwrap();
        assert_eq!(info.driver_hardware, 12);
        assert_eq!(info.controller_software, 11);
        assert_eq!(info.controller_hardware, 13);
        assert_eq!(info.protocol_version, 39);
        assert_eq!(info.cct_min, 2700);
        assert_eq!(info.cct_max, 6500);
        data[0] ^= 1;
        assert!(
            decode_product_info(&data)
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );
    }

    #[test]
    fn parses_only_provisioning_advertisements() {
        assert_eq!(provisioning_advertisement(&[0; 9]), None);
        assert_eq!(
            provisioning_advertisement(&[0; 18]),
            Some(ProvisioningAdvertisement {
                uuid: "0".repeat(32),
                oob_information: "0000".into()
            })
        );
        assert!(provisioning_advertisement(&[0; 22]).is_some());
    }
}
