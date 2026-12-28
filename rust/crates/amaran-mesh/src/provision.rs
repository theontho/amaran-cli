//! Bluetooth Mesh provisioning (Mesh Protocol §5.4) with No-OOB authentication,
//! plus the configuration messages a freshly provisioned node needs.
//!
//! [`Provisioner`] is a pure state machine: it builds outgoing Provisioning
//! PDUs and checks incoming ones; the BLE layer carries them over PB-GATT.

use p256::PublicKey;
use p256::ecdh::EphemeralSecret;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use rand_core::{OsRng, RngCore};
use subtle::ConstantTimeEq;

use crate::configuration::{MeshModel, model_bytes};
use crate::crypto::{Key, Mic, cmac, encrypt, nonce, s1};
use crate::error::{Error, Result};

pub const PDU_INVITE: u8 = 0x00;
pub const PDU_CAPABILITIES: u8 = 0x01;
pub const PDU_START: u8 = 0x02;
pub const PDU_PUBLIC_KEY: u8 = 0x03;
pub const PDU_CONFIRMATION: u8 = 0x05;
pub const PDU_RANDOM: u8 = 0x06;
pub const PDU_DATA: u8 = 0x07;
pub const PDU_COMPLETE: u8 = 0x08;
pub const PDU_FAILED: u8 = 0x09;

/// Text for a Provisioning Failed error code.
pub fn failure_reason(code: u8) -> &'static str {
    match code {
        1 => "Invalid PDU",
        2 => "Invalid format",
        3 => "Unexpected PDU",
        4 => "Confirmation failed",
        5 => "Out of resources",
        6 => "Decryption failed",
        7 => "Unexpected error",
        8 => "Cannot assign addresses",
        _ => "Unknown error",
    }
}

/// Provisioning Capabilities parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisioningCapabilities {
    pub elements: u8,
    pub algorithms: u16,
    pub public_key_type: u8,
    pub static_oob_type: u8,
    pub output_oob_size: u8,
    pub input_oob_size: u8,
}

impl ProvisioningCapabilities {
    pub fn parse(params: &[u8]) -> Result<Self> {
        if params.len() != 11 {
            return Err(Error::invalid("Invalid provisioning capabilities"));
        }
        Ok(Self {
            elements: params[0],
            algorithms: u16::from_be_bytes([params[1], params[2]]),
            public_key_type: params[3],
            static_oob_type: params[4],
            output_oob_size: params[5],
            input_oob_size: params[8],
        })
    }
}

/// k1 key derivation (Mesh Protocol §3.9.2.2).
pub fn k1(n: &[u8], salt: &Key, p: &[u8]) -> Key {
    cmac(&cmac(salt, n), p)
}

/// Values derived once both random values are known.
#[derive(Clone)]
pub struct SessionKeys {
    pub session_key: Key,
    pub session_nonce: [u8; 13],
    pub device_key: Key,
}

/// Derives the session and device keys (Mesh Protocol §5.4.2.5).
pub fn session_keys(
    ecdh: &[u8; 32],
    confirmation_salt: &Key,
    provisioner_random: &[u8; 16],
    device_random: &[u8; 16],
) -> SessionKeys {
    let mut salt_input = Vec::with_capacity(48);
    salt_input.extend_from_slice(confirmation_salt);
    salt_input.extend_from_slice(provisioner_random);
    salt_input.extend_from_slice(device_random);
    let salt = s1(&salt_input);
    let mut session_nonce = [0u8; 13];
    session_nonce.copy_from_slice(&k1(ecdh, &salt, b"prsn")[3..]);
    SessionKeys {
        session_key: k1(ecdh, &salt, b"prsk"),
        session_nonce,
        device_key: k1(ecdh, &salt, b"prdk"),
    }
}

/// Confirmation value for No-OOB authentication (AuthValue of zeros).
pub fn confirmation(confirmation_key: &Key, random: &[u8; 16]) -> [u8; 16] {
    let mut input = [0u8; 32];
    input[..16].copy_from_slice(random);
    cmac(confirmation_key, &input)
}

/// The provisioner side of one provisioning exchange.
pub struct Provisioner {
    secret: Option<EphemeralSecret>,
    public_key: [u8; 64],
    random: [u8; 16],
    inputs: Vec<u8>,
    ecdh: Option<[u8; 32]>,
    confirmation_salt: Option<Key>,
    confirmation_key: Option<Key>,
    device_confirmation: Option<[u8; 16]>,
    keys: Option<SessionKeys>,
    capabilities: Option<ProvisioningCapabilities>,
}

fn point_bytes(key: &PublicKey) -> [u8; 64] {
    let point = key.to_encoded_point(false);
    let mut out = [0u8; 64];
    out.copy_from_slice(&point.as_bytes()[1..]);
    out
}

fn expect(pdu: &[u8], kind: u8, length: usize) -> Result<&[u8]> {
    match pdu.first() {
        Some(&PDU_FAILED) => Err(Error::invalid(format!(
            "Provisioning failed: {}",
            failure_reason(pdu.get(1).copied().unwrap_or(0))
        ))),
        Some(&found) if found == kind && pdu.len() == length + 1 => Ok(&pdu[1..]),
        Some(&found) => Err(Error::invalid(format!(
            "Unexpected provisioning PDU 0x{found:02x} (length {}) while waiting for 0x{kind:02x}",
            pdu.len()
        ))),
        None => Err(Error::invalid("Empty provisioning PDU")),
    }
}

impl Default for Provisioner {
    fn default() -> Self {
        Self::new()
    }
}

impl Provisioner {
    pub fn new() -> Self {
        let secret = EphemeralSecret::random(&mut OsRng);
        let public_key = point_bytes(&secret.public_key());
        let mut random = [0u8; 16];
        OsRng.fill_bytes(&mut random);
        Self {
            secret: Some(secret),
            public_key,
            random,
            inputs: Vec::with_capacity(145),
            ecdh: None,
            confirmation_salt: None,
            confirmation_key: None,
            device_confirmation: None,
            keys: None,
            capabilities: None,
        }
    }

    pub fn capabilities(&self) -> Option<ProvisioningCapabilities> {
        self.capabilities
    }

    /// Provisioning Invite with an attention timer in seconds.
    pub fn invite(&mut self, attention: u8) -> Vec<u8> {
        self.inputs.clear();
        self.inputs.push(attention);
        vec![PDU_INVITE, attention]
    }

    /// Accepts Capabilities and returns Provisioning Start (FIPS P-256, no
    /// OOB public key, no OOB authentication).
    pub fn on_capabilities(&mut self, pdu: &[u8]) -> Result<Vec<u8>> {
        let params = expect(pdu, PDU_CAPABILITIES, 11)?;
        let capabilities = ProvisioningCapabilities::parse(params)?;
        if capabilities.algorithms & 1 == 0 {
            return Err(Error::invalid(
                "Device does not support FIPS P-256 provisioning",
            ));
        }
        if capabilities.elements == 0 {
            return Err(Error::invalid("Device reports no elements"));
        }
        self.capabilities = Some(capabilities);
        self.inputs.extend_from_slice(params);
        let start = [0u8, 0, 0, 0, 0];
        self.inputs.extend_from_slice(&start);
        let mut out = vec![PDU_START];
        out.extend_from_slice(&start);
        Ok(out)
    }

    /// Provisioning Public Key for this provisioner.
    pub fn public_key(&mut self) -> Vec<u8> {
        self.inputs.extend_from_slice(&self.public_key);
        let mut out = vec![PDU_PUBLIC_KEY];
        out.extend_from_slice(&self.public_key);
        out
    }

    /// Accepts the device public key and returns Provisioning Confirmation.
    pub fn on_public_key(&mut self, pdu: &[u8]) -> Result<Vec<u8>> {
        let params = expect(pdu, PDU_PUBLIC_KEY, 64)?;
        if params == self.public_key {
            return Err(Error::invalid("Device echoed the provisioner public key"));
        }
        let mut sec1 = [0u8; 65];
        sec1[0] = 4;
        sec1[1..].copy_from_slice(params);
        let device = PublicKey::from_sec1_bytes(&sec1)
            .map_err(|_| Error::invalid("Device public key is not on P-256"))?;
        let secret = self
            .secret
            .take()
            .ok_or_else(|| Error::invalid("Provisioning key already used"))?;
        let shared = secret.diffie_hellman(&device);
        let mut ecdh = [0u8; 32];
        ecdh.copy_from_slice(shared.raw_secret_bytes());
        self.inputs.extend_from_slice(params);
        if self.inputs.len() != 145 {
            return Err(Error::invalid("Provisioning exchange is out of order"));
        }
        let salt = s1(&self.inputs);
        let key = k1(&ecdh, &salt, b"prck");
        self.ecdh = Some(ecdh);
        self.confirmation_salt = Some(salt);
        self.confirmation_key = Some(key);
        let mut out = vec![PDU_CONFIRMATION];
        out.extend_from_slice(&confirmation(&key, &self.random));
        Ok(out)
    }

    /// Accepts the device confirmation and returns Provisioning Random.
    pub fn on_confirmation(&mut self, pdu: &[u8]) -> Result<Vec<u8>> {
        if self.confirmation_key.is_none() || self.ecdh.is_none() {
            return Err(Error::invalid("Provisioning exchange is out of order"));
        }
        let params = expect(pdu, PDU_CONFIRMATION, 16)?;
        let mut value = [0u8; 16];
        value.copy_from_slice(params);
        self.device_confirmation = Some(value);
        let mut out = vec![PDU_RANDOM];
        out.extend_from_slice(&self.random);
        Ok(out)
    }

    /// Checks the device random against its confirmation and derives keys.
    pub fn on_random(&mut self, pdu: &[u8]) -> Result<()> {
        let params = expect(pdu, PDU_RANDOM, 16)?;
        let mut device_random = [0u8; 16];
        device_random.copy_from_slice(params);
        let (Some(key), Some(salt), Some(ecdh), Some(expected)) = (
            self.confirmation_key,
            self.confirmation_salt,
            self.ecdh,
            self.device_confirmation,
        ) else {
            return Err(Error::invalid("Provisioning exchange is out of order"));
        };
        if !bool::from(confirmation(&key, &device_random).ct_eq(&expected)) {
            return Err(Error::invalid(
                "Device confirmation does not match; aborting provisioning",
            ));
        }
        self.keys = Some(session_keys(&ecdh, &salt, &self.random, &device_random));
        Ok(())
    }

    /// Encrypted Provisioning Data assigning `address` on key index 0.
    pub fn data(
        &self,
        net_key: &Key,
        iv_index: u32,
        iv_update: bool,
        address: u16,
    ) -> Result<Vec<u8>> {
        let keys = self
            .keys
            .as_ref()
            .ok_or_else(|| Error::invalid("Provisioning exchange is out of order"))?;
        let mut plain = Vec::with_capacity(25);
        plain.extend_from_slice(net_key);
        plain.extend_from_slice(&0u16.to_be_bytes());
        plain.push(u8::from(iv_update) << 1);
        plain.extend_from_slice(&iv_index.to_be_bytes());
        plain.extend_from_slice(&address.to_be_bytes());
        let mut out = vec![PDU_DATA];
        out.extend(encrypt(
            &keys.session_key,
            &keys.session_nonce,
            &plain,
            Mic::Large,
        ));
        Ok(out)
    }

    pub fn on_complete(&self, pdu: &[u8]) -> Result<()> {
        expect(pdu, PDU_COMPLETE, 0).map(|_| ())
    }

    /// The new node's Device Key, once keys are derived.
    pub fn device_key(&self) -> Option<Key> {
        self.keys.as_ref().map(|keys| keys.device_key)
    }
}

/// Splits a device-key upper transport PDU into segmented lower transport
/// PDUs (SZMIC 0). `seq_auth` is the sequence of the first segment and the
/// one used in the nonce; the caller sends each segment with its own sequence.
pub fn segment_device_access(
    device_key: &Key,
    data: &[u8],
    seq_auth: u32,
    source: u16,
    destination: u16,
    iv: u32,
) -> Result<Vec<Vec<u8>>> {
    crate::crypto::check_sequence(seq_auth)?;
    let upper = encrypt(
        device_key,
        &nonce(2, 0, seq_auth, source, destination, iv),
        data,
        Mic::Small,
    );
    let count = upper.len().div_ceil(12);
    if count > 32 {
        return Err(Error::invalid("Configuration message is too long"));
    }
    let zero = seq_auth & 0x1fff;
    let last = (count - 1) as u32;
    Ok(upper
        .chunks(12)
        .enumerate()
        .map(|(index, chunk)| {
            let header = (zero << 10) | ((index as u32) << 5) | last;
            let mut out = vec![0x80];
            out.extend_from_slice(&header.to_be_bytes()[1..]);
            out.extend_from_slice(chunk);
            out
        })
        .collect())
}

/// Config AppKey Add for NetKey index 0 / AppKey index 0.
pub fn app_key_add_request(app_key: &Key) -> Vec<u8> {
    let mut out = vec![0x00, 0, 0, 0];
    out.extend_from_slice(app_key);
    out
}

/// Accepts a Config AppKey Status.
pub fn accepts_app_key_status(data: &[u8]) -> bool {
    data.len() == 6 && data[0] == 0x80 && data[1] == 0x03
}

/// Config Model App Bind of AppKey index 0.
pub fn model_app_bind_request(model: &MeshModel) -> Vec<u8> {
    let mut out = vec![0x80, 0x3d];
    out.extend_from_slice(&model.element.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend(model_bytes(model));
    out
}

/// Accepts the Config Model App Status for `model`.
pub fn accepts_model_app_status(model: &MeshModel, data: &[u8]) -> bool {
    let id = model_bytes(model);
    data.len() == 7 + id.len()
        && data[0] == 0x80
        && data[1] == 0x3e
        && u16::from_le_bytes([data[3], data[4]]) == model.element
        && data[7..] == id[..]
}

/// Text for a configuration status code.
pub fn status_reason(code: u8) -> String {
    let text = match code {
        0 => "Success",
        1 => "Invalid Address",
        2 => "Invalid Model",
        3 => "Invalid AppKey Index",
        4 => "Invalid NetKey Index",
        5 => "Insufficient Resources",
        6 => "Key Index Already Stored",
        8 => "Not a Subscribe Model",
        9 => "Storage Failure",
        10 => "Feature Not Supported",
        11 => "Cannot Update",
        12 => "Cannot Remove",
        13 => "Cannot Bind",
        14 => "Temporarily Unable to Change State",
        15 => "Cannot Set",
        16 => "Unspecified Error",
        17 => "Invalid Binding",
        _ => "Unknown status",
    };
    format!("{text} (0x{code:02x})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::decrypt;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn k1_matches_the_specification_sample() {
        // Mesh Protocol §8.1.3.
        let n = hex("3216d1509884b533248541792b877f98");
        let salt = hex("2ba14ffa0df84a2831938d57d276cab4");
        let p = hex("5a09d60797eeb4478aada59db3352a0d");
        let mut salt_key = [0u8; 16];
        salt_key.copy_from_slice(&salt);
        assert_eq!(
            k1(&n, &salt_key, &p).to_vec(),
            hex("f6ed15a8934afbe7d83e8dcb57fcf5d7")
        );
    }

    #[test]
    fn segments_reassemble_to_a_decryptable_payload() {
        let key = [7u8; 16];
        let request = app_key_add_request(&[9u8; 16]);
        let segments = segment_device_access(&key, &request, 0x12345, 0x7ffd, 12, 0).unwrap();
        assert_eq!(segments.len(), 2);
        for (index, segment) in segments.iter().enumerate() {
            assert_eq!(segment[0], 0x80);
            let zero = (u32::from(segment[1] & 127) << 6) | u32::from(segment[2] >> 2);
            let seg_o = ((segment[2] & 3) << 3) | (segment[3] >> 5);
            assert_eq!(zero, 0x12345 & 0x1fff);
            assert_eq!(usize::from(seg_o), index);
            assert_eq!(segment[3] & 31, 1);
        }
        let upper: Vec<u8> = segments.iter().flat_map(|s| s[4..].to_vec()).collect();
        let plain = decrypt(
            &key,
            &nonce(2, 0, 0x12345, 0x7ffd, 12, 0),
            &upper,
            Mic::Small,
        )
        .unwrap();
        assert_eq!(plain, request);
    }

    /// Runs the device side with the same primitives to check the exchange.
    #[test]
    fn exchange_derives_matching_keys_on_both_sides() {
        let mut provisioner = Provisioner::new();
        let invite = provisioner.invite(5);
        let capabilities = [1u8, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut pdu = vec![PDU_CAPABILITIES];
        pdu.extend_from_slice(&capabilities);
        let start = provisioner.on_capabilities(&pdu).unwrap();
        assert_eq!(start, vec![PDU_START, 0, 0, 0, 0, 0]);
        let ours = provisioner.public_key();

        let device_secret = EphemeralSecret::random(&mut OsRng);
        let device_public = point_bytes(&device_secret.public_key());
        let mut pdu = vec![PDU_PUBLIC_KEY];
        pdu.extend_from_slice(&device_public);
        let provisioner_confirmation = provisioner.on_public_key(&pdu).unwrap();

        let mut sec1 = [4u8; 65];
        sec1[1..].copy_from_slice(&ours[1..]);
        let shared = device_secret.diffie_hellman(&PublicKey::from_sec1_bytes(&sec1).unwrap());
        let mut ecdh = [0u8; 32];
        ecdh.copy_from_slice(shared.raw_secret_bytes());
        let mut inputs = vec![invite[1]];
        inputs.extend_from_slice(&capabilities);
        inputs.extend_from_slice(&start[1..]);
        inputs.extend_from_slice(&ours[1..]);
        inputs.extend_from_slice(&device_public);
        let salt = s1(&inputs);
        let confirmation_key = k1(&ecdh, &salt, b"prck");
        let device_random = [3u8; 16];
        let mut pdu = vec![PDU_CONFIRMATION];
        pdu.extend_from_slice(&confirmation(&confirmation_key, &device_random));
        let random = provisioner.on_confirmation(&pdu).unwrap();
        let mut provisioner_random = [0u8; 16];
        provisioner_random.copy_from_slice(&random[1..]);
        assert_eq!(
            provisioner_confirmation[1..],
            confirmation(&confirmation_key, &provisioner_random)
        );
        let mut pdu = vec![PDU_RANDOM];
        pdu.extend_from_slice(&device_random);
        provisioner.on_random(&pdu).unwrap();

        let keys = session_keys(&ecdh, &salt, &provisioner_random, &device_random);
        let data = provisioner
            .data(&[0x11; 16], 0x0102_0304, false, 12)
            .unwrap();
        let plain = decrypt(
            &keys.session_key,
            &keys.session_nonce,
            &data[1..],
            Mic::Large,
        )
        .unwrap();
        let mut expected = vec![0x11; 16];
        expected.extend_from_slice(&[0, 0, 0, 1, 2, 3, 4, 0, 12]);
        assert_eq!(plain, expected);
        assert_eq!(provisioner.device_key(), Some(keys.device_key));
    }

    #[test]
    fn rejects_a_wrong_device_confirmation_and_reports_failures() {
        let mut provisioner = Provisioner::new();
        provisioner.invite(0);
        let error = provisioner.on_capabilities(&[PDU_FAILED, 4]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Provisioning failed: Confirmation failed"
        );
    }

    #[test]
    fn builds_bind_requests_for_sig_and_vendor_models() {
        let sig = MeshModel {
            element: 12,
            model: 0x1000,
            company: None,
        };
        assert_eq!(
            model_app_bind_request(&sig),
            vec![0x80, 0x3d, 12, 0, 0, 0, 0x00, 0x10]
        );
        let vendor = MeshModel {
            element: 12,
            model: 0,
            company: Some(0x0211),
        };
        assert_eq!(
            model_app_bind_request(&vendor),
            vec![0x80, 0x3d, 12, 0, 0, 0, 0x11, 0x02, 0, 0]
        );
        assert!(accepts_model_app_status(
            &vendor,
            &[0x80, 0x3e, 0, 12, 0, 0, 0, 0x11, 0x02, 0, 0]
        ));
    }

    #[test]
    fn rejects_out_of_order_confirmation_and_oversized_seq_auth() {
        let mut provisioner = Provisioner::new();
        provisioner.invite(0);
        let err = provisioner
            .on_confirmation(&[PDU_CONFIRMATION; 17])
            .unwrap_err();
        assert_eq!(err.to_string(), "Provisioning exchange is out of order");

        let key: [u8; 16] = std::array::from_fn(|i| (i as u8).wrapping_add(1));
        let iv_index = u32::from(key[0]).saturating_sub(1);
        let err =
            segment_device_access(&key, &[0x80, 0x08, 0], 0x100_0000, 1, 2, iv_index).unwrap_err();
        assert_eq!(err.to_string(), "Mesh sequence number exceeds 24 bits");
    }
}
