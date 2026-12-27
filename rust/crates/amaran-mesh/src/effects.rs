//! Native fixture effects (port of `src/ble/effects.ts`).

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::packets::{
    Packet, checksum_valid, number_in_range, packet, packet_low_bits, required_in_range,
};
use crate::telink::{FixtureState, Mode};
use crate::util::{iso_now, js_round};

/// A native effect and its wire ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Effect {
    Paparazzi,
    Lightning,
    Tv,
    Fire,
    Strobe,
    Explosion,
    FaultyBulb,
    Pulsing,
    CopCar,
    PartyLights,
    Fireworks,
}

impl Effect {
    /// All effects in the TypeScript `EFFECTS` declaration order.
    pub const ALL: [Effect; 11] = [
        Effect::Paparazzi,
        Effect::Lightning,
        Effect::Tv,
        Effect::Fire,
        Effect::Strobe,
        Effect::Explosion,
        Effect::FaultyBulb,
        Effect::Pulsing,
        Effect::CopCar,
        Effect::PartyLights,
        Effect::Fireworks,
    ];

    /// The native wire ID.
    pub fn id(self) -> u8 {
        match self {
            Effect::Paparazzi => 1,
            Effect::Lightning => 2,
            Effect::Tv => 3,
            Effect::Fire => 5,
            Effect::Strobe => 6,
            Effect::Explosion => 7,
            Effect::FaultyBulb => 8,
            Effect::Pulsing => 9,
            Effect::CopCar => 11,
            Effect::PartyLights => 13,
            Effect::Fireworks => 14,
        }
    }

    pub fn from_id(id: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|effect| effect.id() == id)
    }

    /// The kebab-case name used by the CLI and HTTP API.
    pub fn name(self) -> &'static str {
        match self {
            Effect::Paparazzi => "paparazzi",
            Effect::Lightning => "lightning",
            Effect::Tv => "tv",
            Effect::Fire => "fire",
            Effect::Strobe => "strobe",
            Effect::Explosion => "explosion",
            Effect::FaultyBulb => "faulty-bulb",
            Effect::Pulsing => "pulsing",
            Effect::CopCar => "cop-car",
            Effect::PartyLights => "party-lights",
            Effect::Fireworks => "fireworks",
        }
    }

    /// Effects with a trigger mode.
    pub fn has_trigger(self) -> bool {
        TRIGGER_EFFECTS.contains(&self)
    }
}

impl std::fmt::Display for Effect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for Effect {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self> {
        effect_name(value)
    }
}

pub const TRIGGER_EFFECTS: [Effect; 5] = [
    Effect::Lightning,
    Effect::FaultyBulb,
    Effect::Pulsing,
    Effect::Strobe,
    Effect::Explosion,
];
pub const WHITE_EFFECTS: [Effect; 9] = [
    Effect::Paparazzi,
    Effect::Fireworks,
    Effect::Tv,
    Effect::Fire,
    Effect::Lightning,
    Effect::FaultyBulb,
    Effect::Pulsing,
    Effect::Strobe,
    Effect::Explosion,
];
pub const COLOR_EFFECTS: [Effect; 9] = [
    Effect::Paparazzi,
    Effect::Fireworks,
    Effect::Tv,
    Effect::Fire,
    Effect::Lightning,
    Effect::FaultyBulb,
    Effect::Pulsing,
    Effect::CopCar,
    Effect::PartyLights,
];

/// Parses an effect name case-insensitively, accepting `_` for `-`.
pub fn effect_name(value: &str) -> Result<Effect> {
    let name = value.to_lowercase().replace('_', "-");
    Effect::ALL
        .into_iter()
        .find(|effect| effect.name() == name)
        .ok_or_else(|| Error::Invalid(format!("Unknown effect: {value}")))
}

/// Parameters for [`effect_packet`]. Numbers are validated and rounded the same
/// way as the TypeScript implementation (JSON inputs are not pre-rounded).
#[derive(Debug, Clone, PartialEq)]
pub struct EffectOptions {
    pub effect: Effect,
    pub intensity: f64,
    pub frequency: f64,
    pub speed: f64,
    pub cct: f64,
    pub gm: f64,
    pub palette: f64,
    pub hue: Option<f64>,
    pub saturation: Option<f64>,
    pub trigger: Option<f64>,
}

fn rounded(value: f64, name: &str, min: f64, max: f64) -> Result<u128> {
    Ok(js_round(number_in_range(value, name, min, max)?) as u128)
}

/// Encodes a native effect command (type `0x87`).
pub fn effect_packet(options: &EffectOptions) -> Result<Packet> {
    if let Some(trigger) = options.trigger {
        number_in_range(trigger, "trigger", 0.0, 2.0)?;
        if trigger.fract() != 0.0 {
            return Err(Error::invalid("Trigger mode must be an integer"));
        }
    }
    let id = options.effect.id();
    let intensity = rounded(options.intensity, "intensity", 0.0, 1000.0)?;
    let frequency = rounded(options.frequency, "frequency", 1.0, 10.0)?;
    let cct = js_round(number_in_range(options.cct, "CCT", 2300.0, 10000.0)? / 10.0) as u128;
    let gm = (js_round(number_in_range(options.gm, "G/M", -100.0, 100.0)? / 10.0) + 10.0) as u128;
    let speed = rounded(options.speed, "speed", 0.0, 10.0)?;
    let palette = rounded(options.palette, "palette", 0.0, 2.0)?;
    let trigger_or = |default: f64| options.trigger.unwrap_or(default) as u128;
    let mut bits = u128::from(id) << 64;
    if matches!(id, 6..=9) {
        bits |= (intensity << 46) | (frequency << 56);
        if let Some(hue) = options.hue {
            let hue = (js_round(number_in_range(hue, "hue", 0.0, 360.0)?) as u128) % 360;
            let sat = js_round(required_in_range(
                options.saturation,
                "saturation",
                0.0,
                100.0,
            )?) as u128;
            bits |= (1 << 60) | (hue << 37) | (sat << 30) | (trigger_or(1.0) << 28);
            if id == 8 || id == 9 {
                bits |= speed << 24;
            }
        } else {
            bits |= (cct << 36) | (gm << 29) | (trigger_or(1.0) << 27);
            if id == 8 || id == 9 {
                bits |= speed << 23;
            }
        }
    } else {
        bits |= (intensity << 54) | (frequency << 50);
        if id == 1 || id == 2 {
            bits |= (cct << 40) | (gm << 33);
        }
        if id == 2 {
            bits |= (speed << 27) | (trigger_or(0.0) << 31);
        }
        if id == 3 || id == 5 {
            bits |= palette << 40;
        }
        if id == 14 {
            bits |= palette << 42;
        }
        if id == 11 {
            bits |= palette << 46;
        }
        if id == 13 {
            let saturation = options.saturation.unwrap_or(100.0);
            bits |= rounded(saturation, "saturation", 0.0, 100.0)? << 43;
        }
    }
    Ok(packet(0x87, bits))
}

/// Decodes a 10-byte effect state reply (mode 7).
pub fn decode_effect(data: &[u8]) -> Result<FixtureState> {
    if data.len() != 10 {
        return Err(Error::invalid("Effect packet must be 10 bytes"));
    }
    if !checksum_valid(data) {
        return Err(Error::invalid("Invalid fixture state checksum"));
    }
    let id = data[8];
    let effect = Effect::from_id(id)
        .ok_or_else(|| Error::Invalid(format!("Unsupported native effect reply {id}")))?;
    let bits = packet_low_bits(data);
    let field = |offset: u32, mask: u64| ((bits >> offset) & mask) as u32;
    let compact = matches!(id, 6..=9);
    let variant = if compact { field(60, 15) } else { 0 };
    if variant > 1 {
        return Err(Error::invalid(
            "Unsupported GEL effect variant on these fixtures",
        ));
    }
    let mut state = FixtureState {
        sleep: data[1] & 1 == 0,
        mode: Mode::Effect,
        effect: Some(effect),
        intensity: field(if compact { 46 } else { 54 }, 1023),
        frequency: Some(field(if compact { 56 } else { 50 }, 15)),
        observed_at: iso_now(),
        ..FixtureState::default()
    };
    if compact && variant == 1 {
        state.hue = Some(field(37, 511));
        state.sat = Some(field(30, 127));
    } else if compact || id == 1 || id == 2 {
        state.cct = Some(field(if compact { 36 } else { 40 }, 1023) * 10);
        state.gm = Some((field(if compact { 29 } else { 33 }, 127) as i32 - 10) * 10);
    }
    if matches!(id, 2 | 6..=9) {
        let offset = if id == 2 {
            31
        } else if variant == 1 {
            28
        } else {
            27
        };
        let trigger = field(offset, 3);
        if trigger > 2 {
            return Err(Error::Invalid(format!(
                "Unsupported native trigger mode {trigger}"
            )));
        }
        state.trigger = Some(trigger as u8);
    }
    if matches!(id, 2 | 8 | 9) {
        let offset = if id == 2 {
            27
        } else if variant == 1 {
            24
        } else {
            23
        };
        state.speed = Some(field(offset, 15));
    }
    match id {
        3 | 5 => state.palette = Some(field(40, 1023)),
        14 => state.palette = Some(field(42, 255)),
        11 => state.palette = Some(field(46, 15)),
        13 => state.sat = Some(field(43, 127)),
        _ => {}
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_effect_rejects_short_packets_and_bad_checksums() {
        assert!(decode_effect(&[]).is_err());
        assert!(decode_effect(&[0u8; 9]).is_err());
        assert!(decode_effect(&[0u8; 10]).is_err());
    }
}
