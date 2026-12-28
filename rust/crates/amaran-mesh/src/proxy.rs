//! Mesh Proxy PDU segmentation (port of `ProxyAssembler`/`proxyFragments`
//! from `src/ble/transport.ts`).

use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Proxy PDU message types.
pub const PROXY_NETWORK: u8 = 0;
pub const PROXY_BEACON: u8 = 1;
pub const PROXY_CONFIGURATION: u8 = 2;
pub const PROXY_PROVISIONING: u8 = 3;

/// Default fragment payload size (20-byte ATT MTU minus the SAR header).
pub const DEFAULT_FRAGMENT_SIZE: usize = 19;
const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PDU: usize = 384;

/// A complete proxy PDU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyPdu {
    pub kind: u8,
    pub data: Vec<u8>,
}

#[derive(Debug)]
struct Partial {
    kind: u8,
    data: Vec<u8>,
    started: Instant,
}

/// Reassembles SAR-segmented proxy PDUs received from the Data Out characteristic.
#[derive(Debug, Default)]
pub struct ProxyAssembler {
    partial: Option<Partial>,
}

impl ProxyAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one notification; returns a PDU once complete.
    pub fn push(&mut self, data: &[u8]) -> Result<Option<ProxyPdu>> {
        self.push_at(data, Instant::now())
    }

    /// [`Self::push`] with an explicit clock, for tests.
    pub fn push_at(&mut self, data: &[u8], now: Instant) -> Result<Option<ProxyPdu>> {
        if data.len() < 2 {
            return Err(Error::invalid("Empty proxy packet"));
        }
        let kind = data[0] & 63;
        let sar = data[0] >> 6;
        if sar == 0 {
            self.partial = None;
            return Ok(Some(ProxyPdu {
                kind,
                data: data[1..].to_vec(),
            }));
        }
        if sar == 1 {
            self.partial = Some(Partial {
                kind,
                data: Vec::new(),
                started: now,
            });
        }
        let valid = self.partial.as_ref().is_some_and(|partial| {
            partial.kind == kind && now.duration_since(partial.started) <= REASSEMBLY_TIMEOUT
        });
        if !valid {
            self.partial = None;
            return Err(Error::invalid("Unexpected proxy continuation"));
        }
        let partial = self.partial.as_mut().expect("validated partial");
        partial.data.extend_from_slice(&data[1..]);
        if partial.data.len() > MAX_PDU {
            self.partial = None;
            return Err(Error::invalid("Oversized proxy packet"));
        }
        if sar != 3 {
            return Ok(None);
        }
        let partial = self.partial.take().expect("validated partial");
        Ok(Some(ProxyPdu {
            kind,
            data: partial.data,
        }))
    }
}

/// Splits a proxy PDU into SAR fragments of at most `size` payload bytes.
pub fn proxy_fragments(kind: u8, data: &[u8], size: usize) -> Vec<Vec<u8>> {
    let with_header = |header: u8, chunk: &[u8]| {
        let mut fragment = Vec::with_capacity(chunk.len() + 1);
        fragment.push(header);
        fragment.extend_from_slice(chunk);
        fragment
    };
    if data.len() <= size {
        return vec![with_header(kind, data)];
    }
    let size = size.max(1);
    data.chunks(size)
        .enumerate()
        .map(|(index, chunk)| {
            let offset = index * size;
            let sar = if offset == 0 {
                1
            } else if offset + size >= data.len() {
                3
            } else {
                2
            };
            with_header((sar << 6) | kind, chunk)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassembles_fragments_and_rejects_orphans() {
        let data = vec![42u8; 66];
        let fragments = proxy_fragments(0, &data, DEFAULT_FRAGMENT_SIZE);
        assert!(fragments.iter().all(|fragment| fragment.len() <= 20));
        let mut assembler = ProxyAssembler::new();
        let results: Vec<_> = fragments
            .iter()
            .map(|fragment| assembler.push(fragment).unwrap())
            .collect();
        assert_eq!(results.last().unwrap(), &Some(ProxyPdu { kind: 0, data }));
        assert!(results[..results.len() - 1].iter().all(Option::is_none));
        assert_eq!(
            ProxyAssembler::new()
                .push(&fragments[1])
                .unwrap_err()
                .to_string(),
            "Unexpected proxy continuation"
        );
    }

    #[test]
    fn rejects_stale_mismatched_empty_and_oversized() {
        let start = Instant::now();
        let mut assembler = ProxyAssembler::new();
        assert!(assembler.push_at(&[0x41, 1], start).unwrap().is_none());
        let late = start + Duration::from_millis(10_001);
        assert!(assembler.push_at(&[0xc1, 2], late).is_err());
        // The failure clears state, so a later continuation is an orphan.
        assert!(assembler.push_at(&[0xc1, 2], start).is_err());

        assert!(assembler.push_at(&[0x41, 1], start).unwrap().is_none());
        assert!(assembler.push_at(&[0xc2, 2], start).is_err());

        assert_eq!(
            assembler.push_at(&[0x01], start).unwrap_err().to_string(),
            "Empty proxy packet"
        );

        assert!(assembler.push_at(&[0x40, 0], start).unwrap().is_none());
        let chunk = [0x80; 20];
        let mut error = None;
        for _ in 0..30 {
            if let Err(err) = assembler.push_at(&chunk, start) {
                error = Some(err.to_string());
                break;
            }
        }
        assert_eq!(error.as_deref(), Some("Oversized proxy packet"));
    }

    #[test]
    fn complete_pdu_resets_partial() {
        let mut assembler = ProxyAssembler::new();
        assert!(assembler.push(&[0x40, 1]).unwrap().is_none());
        assert_eq!(
            assembler.push(&[0x01, 9]).unwrap(),
            Some(ProxyPdu {
                kind: 1,
                data: vec![9]
            })
        );
        assert!(assembler.push(&[0xc0, 2]).is_err());
    }

    #[test]
    fn proxy_fragments_handles_zero_size_without_panicking() {
        let fragments = proxy_fragments(PROXY_NETWORK, &[1, 2, 3], 0);
        assert_eq!(fragments.len(), 3);
        let mut assembler = ProxyAssembler::new();
        let mut reassembled = None;
        for fragment in &fragments {
            reassembled = assembler.push(fragment).unwrap();
        }
        assert_eq!(
            reassembled,
            Some(ProxyPdu {
                kind: PROXY_NETWORK,
                data: vec![1, 2, 3]
            })
        );
    }
}
