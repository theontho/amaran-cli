//! Ten-byte Telink fixture packets (port of `src/ble/packets.ts`).

use crate::error::{Error, Result};

/// A ten-byte fixture packet: checksum, 64-bit little-endian payload
/// (whose low byte is overwritten by the checksum), one extra payload byte
/// and the command type.
pub type Packet = [u8; 10];

/// Validates that `value` is a finite number in `min..=max`.
///
/// Error: `"{name} must be a finite number between {min} and {max}"`.
pub fn number_in_range(value: f64, name: &str, min: f64, max: f64) -> Result<f64> {
    if !value.is_finite() || value < min || value > max {
        return Err(range_error(name, min, max));
    }
    Ok(value)
}

/// Like [`number_in_range`] for an optional value; `None` fails exactly like
/// a missing (`undefined`) argument does in the TypeScript implementation.
pub fn required_in_range(value: Option<f64>, name: &str, min: f64, max: f64) -> Result<f64> {
    match value {
        Some(value) => number_in_range(value, name, min, max),
        None => Err(range_error(name, min, max)),
    }
}

fn range_error(name: &str, min: f64, max: f64) -> Error {
    Error::Invalid(format!(
        "{name} must be a finite number between {} and {}",
        js_number(min),
        js_number(max)
    ))
}

/// Formats a number like JavaScript string interpolation for the integral
/// and simple fractional bounds used in range messages.
pub(crate) fn js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// Sum of bytes 1..10 modulo 256.
pub fn checksum(data: &[u8]) -> u8 {
    data[1..]
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
}

/// Whether byte 0 of a packet matches its checksum.
pub fn checksum_valid(data: &[u8]) -> bool {
    !data.is_empty() && checksum(data) == data[0]
}

/// Builds a packet of `kind` from up to 72 payload bits. Bits 0..8 are
/// replaced by the checksum, exactly like the TypeScript implementation.
pub fn packet(kind: u8, bits: u128) -> Packet {
    let mut data = [0u8; 10];
    data[..8].copy_from_slice(&((bits & u128::from(u64::MAX)) as u64).to_le_bytes());
    data[8] = ((bits >> 64) & 255) as u8;
    data[9] = kind;
    data[0] = checksum(&data);
    data
}

/// The 72 payload bits of a ten-byte packet (low 64 bits little-endian plus byte 8).
pub fn packet_bits(data: &[u8]) -> u128 {
    let mut low = [0u8; 8];
    low.copy_from_slice(&data[..8]);
    u128::from(u64::from_le_bytes(low)) | (u128::from(data[8]) << 64)
}

/// The low 64 payload bits (what `readBigUInt64LE()` returns).
pub(crate) fn packet_low_bits(data: &[u8]) -> u64 {
    let mut low = [0u8; 8];
    low.copy_from_slice(&data[..8]);
    u64::from_le_bytes(low)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_messages_match_typescript() {
        assert_eq!(
            number_in_range(f64::NAN, "intensity", 0.0, 1000.0)
                .unwrap_err()
                .to_string(),
            "intensity must be a finite number between 0 and 1000"
        );
        assert_eq!(
            required_in_range(None, "G/M", -100.0, 100.0)
                .unwrap_err()
                .to_string(),
            "G/M must be a finite number between -100 and 100"
        );
        assert_eq!(number_in_range(5.5, "x", 0.0, 10.0).unwrap(), 5.5);
    }
}
