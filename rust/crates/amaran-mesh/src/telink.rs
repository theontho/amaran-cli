//! Fixture state and fan packets (port of `src/ble/telink.ts`).

use serde::{Deserialize, Serialize};

use crate::effects::{Effect, decode_effect};
use crate::error::{Error, Result};
use crate::packets::{
    Packet, checksum_valid, number_in_range, packet, packet_bits, packet_low_bits,
};
use crate::util::{iso_now, js_round};

/// Light output mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Cct,
    Hsi,
    Effect,
}

/// Fan profile attached to a remembered fixture state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureFan {
    pub mode: FanMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpm: Option<u32>,
}

/// Observed (or desired) fixture state; serializes with the TypeScript field names.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixtureState {
    pub sleep: bool,
    /// Tenths of a percent (0..=1000).
    pub intensity: u32,
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cct: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hue: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sat: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<Effect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub palette: Option<u32>,
    pub observed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan: Option<FixtureFan>,
}

fn intensity_bits(intensity: f64) -> Result<u128> {
    Ok((js_round(number_in_range(intensity, "intensity", 0.0, 1000.0)?) as u128) << 62)
}

/// Request the fixture state (type `0x0e`).
pub fn read_state_packet() -> Packet {
    packet(0x0e, 0)
}
/// Request fan telemetry (type `0x09`).
pub fn read_fan_packet() -> Packet {
    packet(0x09, 0)
}
/// Request product information (type `0x00`).
pub fn read_product_packet() -> Packet {
    packet(0x00, 0)
}
/// Power on/off (type `0x8c`).
pub fn power_packet(on: bool) -> Packet {
    packet(0x8c, if on { 1 << 64 } else { 0 })
}
/// Set brightness in tenths of a percent (type `0x8f`).
pub fn brightness_packet(intensity: f64) -> Result<Packet> {
    Ok(packet(0x8f, intensity_bits(intensity)?))
}

/// Set CCT (type `0x82`). The fixtures use 10-K units and a G/M index where 10 is neutral.
/// The bounds span every supported model (Ray 120c: 2300-10000K); per-model
/// ranges are enforced by the capability checks before a packet is built.
pub fn cct_packet(kelvin: f64, intensity: f64, gm: f64) -> Result<Packet> {
    let cct = js_round(number_in_range(kelvin, "CCT", 2300.0, 10000.0)? / 10.0) as u128;
    let tint = (js_round(number_in_range(gm, "G/M", -100.0, 100.0)? / 10.0) + 10.0) as u128;
    Ok(packet(
        0x82,
        intensity_bits(intensity)? | (cct << 52) | (tint << 45),
    ))
}

/// Set HSI (type `0x81`).
pub fn hsi_packet(hue: f64, saturation: f64, intensity: f64) -> Result<Packet> {
    let h = (js_round(number_in_range(hue, "hue", 0.0, 360.0)?) as u128) % 360;
    let s = js_round(number_in_range(saturation, "saturation", 0.0, 100.0)?) as u128;
    Ok(packet(
        0x81,
        intensity_bits(intensity)? | (h << 53) | (s << 46),
    ))
}

/// Decodes a state reply. Returns `Ok(None)` for packets that are not a
/// ten-byte CCT/HSI/effect state.
pub fn decode_state(data: &[u8]) -> Result<Option<FixtureState>> {
    if data.len() != 10 {
        return Ok(None);
    }
    if !checksum_valid(data) {
        return Err(Error::invalid("Invalid fixture state checksum"));
    }
    let mode = data[9] & 127;
    if mode == 7 {
        return decode_effect(data).map(Some);
    }
    if mode != 1 && mode != 2 {
        return Ok(None);
    }
    let bits = packet_bits(data);
    let field = |offset: u32, mask: u128| ((bits >> offset) & mask) as u32;
    let mut state = FixtureState {
        sleep: data[1] & 1 == 0,
        intensity: field(62, 1023),
        mode: if mode == 2 { Mode::Cct } else { Mode::Hsi },
        observed_at: iso_now(),
        ..FixtureState::default()
    };
    if mode == 2 {
        if field(42, 1) != 0 {
            return Err(Error::invalid("Unsupported extended-CCT state encoding"));
        }
        state.cct = Some(field(52, 1023) * 10);
        state.gm = Some((field(45, 127) as i32 - 10) * 10);
    } else {
        state.hue = Some(field(53, 511));
        state.sat = Some(field(46, 127));
    }
    Ok(Some(state))
}

/// Native fan profiles and their wire codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FanMode {
    Manual = 0,
    Smart = 1,
    Max = 2,
    Off = 3,
    High = 4,
    Medium = 5,
    Low = 6,
    Silent = 7,
}

const UNKNOWN_FAN_MODE: &str =
    "Unknown fan mode. Use manual=0, smart=1, max=2, off=3, high=4, medium=5, low=6 or silent=7.";

impl FanMode {
    /// All modes in `FAN_MODES` declaration order.
    pub const ALL: [FanMode; 8] = [
        FanMode::Manual,
        FanMode::Smart,
        FanMode::Max,
        FanMode::Off,
        FanMode::High,
        FanMode::Medium,
        FanMode::Low,
        FanMode::Silent,
    ];

    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code)).copied()
    }

    pub fn name(self) -> &'static str {
        match self {
            FanMode::Manual => "manual",
            FanMode::Smart => "smart",
            FanMode::Max => "max",
            FanMode::Off => "off",
            FanMode::High => "high",
            FanMode::Medium => "medium",
            FanMode::Low => "low",
            FanMode::Silent => "silent",
        }
    }

    /// Exact (case-sensitive) name lookup, as used by the fan setting schema.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }
}

impl std::fmt::Display for FanMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for FanMode {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self> {
        parse_fan_mode(value)
    }
}

/// Parses a fan mode name or numeric code given as text: trimmed,
/// case-insensitive, and all-digit strings are treated as codes.
pub fn parse_fan_mode(value: &str) -> Result<FanMode> {
    let normalized = value.trim().to_lowercase();
    if !normalized.is_empty() && normalized.bytes().all(|b| b.is_ascii_digit()) {
        return normalized
            .parse::<f64>()
            .map_err(|_| Error::invalid(UNKNOWN_FAN_MODE))
            .and_then(parse_fan_code);
    }
    FanMode::from_name(&normalized).ok_or_else(|| Error::invalid(UNKNOWN_FAN_MODE))
}

/// Parses a numeric fan mode code.
pub fn parse_fan_code(value: f64) -> Result<FanMode> {
    if value.fract() == 0.0 && (0.0..=7.0).contains(&value) {
        if let Some(mode) = FanMode::from_code(value as u8) {
            return Ok(mode);
        }
    }
    Err(Error::invalid(UNKNOWN_FAN_MODE))
}

/// Parses a fan mode from a JSON value (string or number).
pub fn parse_fan_mode_value(value: &serde_json::Value) -> Result<FanMode> {
    match value {
        serde_json::Value::String(text) => parse_fan_mode(text),
        serde_json::Value::Number(number) => parse_fan_code(number.as_f64().unwrap_or(f64::NAN)),
        _ => Err(Error::invalid(UNKNOWN_FAN_MODE)),
    }
}

/// Validates the RPM argument for a fan mode: required (integer 0..=65535)
/// for manual mode and forbidden otherwise.
pub fn validate_fan_rpm(mode: FanMode, rpm: Option<f64>) -> Result<Option<u16>> {
    if mode != FanMode::Manual {
        if rpm.is_some() {
            return Err(Error::invalid("RPM is only valid with manual fan mode"));
        }
        return Ok(None);
    }
    let Some(rpm) = rpm else {
        return Err(Error::invalid(
            "Manual fan mode requires an explicit RPM setting (--rpm)",
        ));
    };
    let value = number_in_range(rpm, "Manual fan RPM", 0.0, 65535.0)?;
    if value.fract() != 0.0 {
        return Err(Error::invalid("Manual fan RPM must be an integer"));
    }
    Ok(Some(value as u16))
}

/// Set the fan profile (type `0x89`).
pub fn fan_packet(mode: FanMode, rpm: Option<f64>) -> Result<Packet> {
    let speed = validate_fan_rpm(mode, rpm)?;
    Ok(packet(
        0x89,
        (u128::from(mode.code()) << 64) | (u128::from(speed.unwrap_or(0)) << 48),
    ))
}

/// Fan profiles a fixture advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FanSupport {
    pub silent: bool,
    pub low: bool,
    pub medium: bool,
    pub high: bool,
    pub off: bool,
    pub max: bool,
    pub smart: bool,
    pub manual: bool,
}

impl FanSupport {
    pub fn supports(&self, mode: FanMode) -> bool {
        match mode {
            FanMode::Manual => self.manual,
            FanMode::Smart => self.smart,
            FanMode::Max => self.max,
            FanMode::Off => self.off,
            FanMode::High => self.high,
            FanMode::Medium => self.medium,
            FanMode::Low => self.low,
            FanMode::Silent => self.silent,
        }
    }
}

/// Whether the reported fan speed is zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RpmStatus {
    ZeroReported,
    RotationReported,
}

/// Fan telemetry. The optional fields are filled by [`crate::fan::describe_fan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FanState {
    pub mode: u8,
    pub speed: u16,
    pub temperature: u8,
    pub high_temperature: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_modes: Option<Vec<FanMode>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpm_status: Option<RpmStatus>,
    pub supported: FanSupport,
}

/// Decodes a fan telemetry reply. Returns `Ok(None)` for other packets.
pub fn decode_fan(data: &[u8]) -> Result<Option<FanState>> {
    if data.len() != 10 || (data[9] & 127) != 9 {
        return Ok(None);
    }
    if !checksum_valid(data) {
        return Err(Error::invalid("Invalid fan status checksum"));
    }
    let bits = packet_low_bits(data);
    let flag = |bit: u32| (bits >> bit) & 1 != 0;
    Ok(Some(FanState {
        mode: data[8],
        speed: u16::from_le_bytes([data[6], data[7]]),
        temperature: data[5],
        high_temperature: (bits >> 36) & 15 != 0,
        allowed_modes: None,
        mode_name: None,
        rpm_status: None,
        supported: FanSupport {
            silent: flag(28),
            low: flag(29),
            medium: flag(30),
            high: flag(31),
            off: flag(32),
            max: flag(33),
            smart: flag(34),
            manual: flag(35),
        },
    }))
}
