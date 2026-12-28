//! Bluetooth Mesh security primitives (port of `src/ble/crypto.ts`).
//!
//! AES, AES-CMAC and AES-CCM come from the RustCrypto crates; this module only
//! implements the mesh-specific key derivation and PDU layouts.

use aes::Aes128;
use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use ccm::aead::AeadInPlace;
use ccm::consts::{U4, U8, U13};
use cmac::{Cmac, Mac};
use subtle::ConstantTimeEq;

use crate::error::{Error, Result};
use crate::util::decode_hex_key;

/// A 128-bit AES key.
pub type Key = [u8; 16];

/// Encrypts a single 16-byte block with AES-128-ECB.
pub fn aes_block(key: &Key, data: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut block = GenericArray::clone_from_slice(data);
    cipher.encrypt_block(&mut block);
    block.into()
}

/// AES-CMAC (RFC 4493).
pub fn cmac(key: &Key, message: &[u8]) -> [u8; 16] {
    let mut mac = <Cmac<Aes128> as Mac>::new(GenericArray::from_slice(key));
    mac.update(message);
    mac.finalize().into_bytes().into()
}

pub(crate) fn s1(text: &[u8]) -> Key {
    cmac(&[0; 16], text)
}

/// Length of a CCM message integrity check: 4 bytes (32-bit) or 8 bytes (64-bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mic {
    Small,
    Large,
}

impl Mic {
    pub fn bytes(self) -> usize {
        match self {
            Self::Small => 4,
            Self::Large => 8,
        }
    }
    fn from_large(large: bool) -> Self {
        if large { Self::Large } else { Self::Small }
    }
}

/// AES-CCM encryption with an empty AAD, returning `ciphertext || MIC`.
pub fn encrypt(key: &Key, nonce: &[u8; 13], data: &[u8], mic: Mic) -> Vec<u8> {
    let mut buffer = data.to_vec();
    let key = GenericArray::from_slice(key);
    let nonce = GenericArray::from_slice(nonce);
    // CCM with L=2 accepts up to 65535 bytes; mesh payloads are far smaller.
    match mic {
        Mic::Small => {
            let tag = ccm::Ccm::<Aes128, U4, U13>::new(key)
                .encrypt_in_place_detached(nonce, &[], &mut buffer)
                .expect("CCM payload within length limit");
            buffer.extend_from_slice(&tag);
        }
        Mic::Large => {
            let tag = ccm::Ccm::<Aes128, U8, U13>::new(key)
                .encrypt_in_place_detached(nonce, &[], &mut buffer)
                .expect("CCM payload within length limit");
            buffer.extend_from_slice(&tag);
        }
    }
    buffer
}

/// AES-CCM decryption of `ciphertext || MIC` with an empty AAD.
pub fn decrypt(key: &Key, nonce: &[u8; 13], data: &[u8], mic: Mic) -> Result<Vec<u8>> {
    let split = data
        .len()
        .checked_sub(mic.bytes())
        .ok_or(Error::Authentication)?;
    let (cipher, tag) = data.split_at(split);
    let mut buffer = cipher.to_vec();
    let key = GenericArray::from_slice(key);
    let nonce = GenericArray::from_slice(nonce);
    let result = match mic {
        Mic::Small => ccm::Ccm::<Aes128, U4, U13>::new(key).decrypt_in_place_detached(
            nonce,
            &[],
            &mut buffer,
            GenericArray::from_slice(tag),
        ),
        Mic::Large => ccm::Ccm::<Aes128, U8, U13>::new(key).decrypt_in_place_detached(
            nonce,
            &[],
            &mut buffer,
            GenericArray::from_slice(tag),
        ),
    };
    result.map_err(|_| Error::Authentication)?;
    Ok(buffer)
}

/// Builds a 13-byte mesh nonce. `sequence` is truncated to 24 bits.
pub fn nonce(
    kind: u8,
    flags: u8,
    sequence: u32,
    source: u16,
    destination: u16,
    iv: u32,
) -> [u8; 13] {
    let mut out = [0u8; 13];
    out[0] = kind;
    out[1] = flags;
    out[2..5].copy_from_slice(&sequence.to_be_bytes()[1..]);
    out[5..7].copy_from_slice(&source.to_be_bytes());
    out[7..9].copy_from_slice(&destination.to_be_bytes());
    out[9..13].copy_from_slice(&iv.to_be_bytes());
    out
}

/// A decoded (or to-be-encoded) mesh network PDU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkMessage {
    pub source: u16,
    pub destination: u16,
    /// 24-bit sequence number.
    pub sequence: u32,
    pub iv: u32,
    pub control: bool,
    /// Lower transport PDU.
    pub transport: Vec<u8>,
}

/// Largest 24-bit mesh sequence number.
pub const MAX_SEQUENCE: u32 = 0xff_ffff;

pub(crate) fn check_sequence(sequence: u32) -> Result<()> {
    if sequence > MAX_SEQUENCE {
        return Err(Error::invalid("Mesh sequence number exceeds 24 bits"));
    }
    Ok(())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

fn parse_key(key: &str, message: &'static str) -> Result<Key> {
    decode_hex_key(key).ok_or_else(|| Error::invalid(message))
}

/// Keys derived from a network key and an application key.
#[derive(Clone)]
pub struct MeshCrypto {
    network_id: [u8; 8],
    nid: u8,
    aid: u8,
    encryption: Key,
    privacy: Key,
    beacon: Key,
    identity: Key,
    application: Key,
}

impl std::fmt::Debug for MeshCrypto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeshCrypto")
            .field("nid", &self.nid)
            .field("aid", &self.aid)
            .finish_non_exhaustive()
    }
}

impl MeshCrypto {
    /// Derives the mesh keys from 32-character hexadecimal network and application keys.
    pub fn new(network_key: &str, application_key: &str) -> Result<Self> {
        const MESSAGE: &str = "Mesh keys must be 16-byte hexadecimal values";
        let net = parse_key(network_key, MESSAGE)?;
        let application = parse_key(application_key, MESSAGE)?;
        let t = cmac(&s1(b"smk2"), &net);
        let t1 = cmac(&t, &[0, 1]);
        let mut input = t1.to_vec();
        input.extend_from_slice(&[0, 2]);
        let encryption = cmac(&t, &input);
        let mut input = encryption.to_vec();
        input.extend_from_slice(&[0, 3]);
        let privacy = cmac(&t, &input);
        let nid = t1[15] & 127;
        let aid = cmac(&cmac(&s1(b"smk4"), &application), b"id6\x01")[15] & 63;
        let mut network_id = [0u8; 8];
        network_id.copy_from_slice(&cmac(&cmac(&s1(b"smk3"), &net), b"id64\x01")[8..]);
        let beacon = cmac(&cmac(&s1(b"nkbk"), &net), b"id128\x01");
        let identity = cmac(&cmac(&s1(b"nkik"), &net), b"id128\x01");
        Ok(Self {
            network_id,
            nid,
            aid,
            encryption,
            privacy,
            beacon,
            identity,
            application,
        })
    }

    /// The 8-byte Network ID.
    pub fn network_id(&self) -> &[u8; 8] {
        &self.network_id
    }
    /// The 7-bit NID.
    pub fn nid(&self) -> u8 {
        self.nid
    }
    /// The 6-bit application key identifier.
    pub fn aid(&self) -> u8 {
        self.aid
    }

    /// Whether Mesh Proxy service data advertises this network, either by
    /// Network ID (type 0) or by Node Identity for one of `addresses` (type 1).
    pub fn matches_advertisement(&self, data: &[u8], addresses: &[u16]) -> bool {
        if data.len() == 9 && data[0] == 0 {
            return ct_eq(&data[1..], &self.network_id);
        }
        if data.len() != 17 || data[0] != 1 {
            return false;
        }
        addresses.iter().any(|&address| {
            let mut input = [0u8; 16];
            input[6..14].copy_from_slice(&data[9..17]);
            input[14..].copy_from_slice(&address.to_be_bytes());
            ct_eq(&aes_block(&self.identity, &input)[8..], &data[1..9])
        })
    }

    /// Authenticates a Secure Network Beacon and returns its IV index.
    pub fn read_beacon(&self, data: &[u8]) -> Result<u32> {
        if data.len() != 22 || data[0] != 1 || !ct_eq(&data[2..10], &self.network_id) {
            return Err(Error::invalid("Beacon does not identify this mesh network"));
        }
        let signature = cmac(&self.beacon, &data[1..14]);
        if !ct_eq(&signature[..8], &data[14..]) {
            return Err(Error::invalid("Invalid mesh beacon authentication"));
        }
        if data[1] & 1 != 0 {
            return Err(Error::invalid(
                "Mesh key refresh is active; import current keys before controlling lights",
            ));
        }
        Ok(u32::from_be_bytes([data[10], data[11], data[12], data[13]]))
    }

    fn pecb(&self, iv: u32, encrypted: &[u8]) -> [u8; 16] {
        let mut data = [0u8; 16];
        data[5..9].copy_from_slice(&iv.to_be_bytes());
        let take = encrypted.len().min(7);
        data[9..9 + take].copy_from_slice(&encrypted[..take]);
        aes_block(&self.privacy, &data)
    }

    /// Encodes and obfuscates a network PDU. With `proxy`, encodes a proxy
    /// configuration PDU (proxy nonce, TTL 0).
    pub fn network(&self, message: &NetworkMessage, proxy: bool) -> Result<Vec<u8>> {
        check_sequence(message.sequence)?;
        let flags = (if message.control { 128 } else { 0 }) | (if proxy { 0 } else { 5 });
        let mut header = [0u8; 6];
        header[0] = flags;
        header[1..4].copy_from_slice(&message.sequence.to_be_bytes()[1..]);
        header[4..6].copy_from_slice(&message.source.to_be_bytes());
        let mut plain = message.destination.to_be_bytes().to_vec();
        plain.extend_from_slice(&message.transport);
        let encrypted = encrypt(
            &self.encryption,
            &nonce(
                if proxy { 3 } else { 0 },
                if proxy { 0 } else { flags },
                message.sequence,
                message.source,
                0,
                message.iv,
            ),
            &plain,
            Mic::from_large(message.control),
        );
        let mask = self.pecb(message.iv, &encrypted);
        for (byte, mask) in header.iter_mut().zip(mask) {
            *byte ^= mask;
        }
        let mut out = Vec::with_capacity(7 + encrypted.len());
        out.push((((message.iv & 1) as u8) << 7) | self.nid);
        out.extend_from_slice(&header);
        out.extend_from_slice(&encrypted);
        Ok(out)
    }

    /// Deobfuscates and authenticates a network PDU received while the
    /// current IV index is `iv` (accepting `iv - 1` per the IVI bit).
    pub fn read_network(&self, data: &[u8], iv: u32, proxy: bool) -> Result<NetworkMessage> {
        if data.len() < 14 || (data[0] & 127) != self.nid {
            return Err(Error::invalid("Invalid mesh network PDU"));
        }
        let mut iv = iv;
        if u32::from(data[0] >> 7) != (iv & 1) {
            if iv == 0 {
                return Err(Error::invalid("Unexpected mesh IV index"));
            }
            iv -= 1;
        }
        let mut header = [0u8; 6];
        header.copy_from_slice(&data[1..7]);
        let mask = self.pecb(iv, &data[7..]);
        for (byte, mask) in header.iter_mut().zip(mask) {
            *byte ^= mask;
        }
        let source = u16::from_be_bytes([header[4], header[5]]);
        let sequence = u32::from_be_bytes([0, header[1], header[2], header[3]]);
        let control = header[0] & 128 != 0;
        let plain = decrypt(
            &self.encryption,
            &nonce(
                if proxy { 3 } else { 0 },
                if proxy { 0 } else { header[0] },
                sequence,
                source,
                0,
                iv,
            ),
            &data[7..],
            Mic::from_large(control),
        )?;
        if plain.len() < 2 {
            // Node throws a RangeError from readUInt16BE here.
            return Err(Error::invalid("Invalid mesh network PDU"));
        }
        Ok(NetworkMessage {
            source,
            sequence,
            control,
            iv,
            destination: u16::from_be_bytes([plain[0], plain[1]]),
            transport: plain[2..].to_vec(),
        })
    }

    /// Encrypts an unsegmented application-key access payload, returning the
    /// lower transport PDU (`0x40 | AID` header followed by ciphertext and MIC).
    pub fn access(
        &self,
        data: &[u8],
        sequence: u32,
        source: u16,
        destination: u16,
        iv: u32,
    ) -> Result<Vec<u8>> {
        check_sequence(sequence)?;
        if data.len() > 11 {
            return Err(Error::invalid(
                "Unsegmented mesh access payload exceeds 11 bytes",
            ));
        }
        let mut out = vec![0x40 | self.aid];
        out.extend(encrypt(
            &self.application,
            &nonce(1, 0, sequence, source, destination, iv),
            data,
            Mic::Small,
        ));
        Ok(out)
    }

    /// Decrypts an application-key upper transport PDU. `sequence` is the
    /// SeqAuth sequence (the network sequence for unsegmented messages).
    pub fn read_access(
        &self,
        data: &[u8],
        message: &NetworkMessage,
        sequence: u32,
        large_mic: bool,
    ) -> Result<Vec<u8>> {
        decrypt(
            &self.application,
            &nonce(
                1,
                if large_mic { 128 } else { 0 },
                sequence,
                message.source,
                message.destination,
                message.iv,
            ),
            data,
            Mic::from_large(large_mic),
        )
    }

    /// Encrypts an unsegmented device-key (configuration) access payload.
    pub fn device_access(
        &self,
        key: &str,
        data: &[u8],
        sequence: u32,
        source: u16,
        destination: u16,
        iv: u32,
    ) -> Result<Vec<u8>> {
        let key = parse_key(key, "Invalid Device Key")?;
        check_sequence(sequence)?;
        if data.len() > 11 {
            return Err(Error::invalid(
                "Configuration message needs segmented transmission",
            ));
        }
        let mut out = vec![0];
        out.extend(encrypt(
            &key,
            &nonce(2, 0, sequence, source, destination, iv),
            data,
            Mic::Small,
        ));
        Ok(out)
    }

    /// Decrypts a device-key upper transport PDU.
    pub fn read_device_access(
        &self,
        key: &str,
        data: &[u8],
        message: &NetworkMessage,
        sequence: u32,
        large_mic: bool,
    ) -> Result<Vec<u8>> {
        let key = parse_key(key, "Invalid Device Key")?;
        decrypt(
            &key,
            &nonce(
                2,
                if large_mic { 128 } else { 0 },
                sequence,
                message.source,
                message.destination,
                message.iv,
            ),
            data,
            Mic::from_large(large_mic),
        )
    }
}
