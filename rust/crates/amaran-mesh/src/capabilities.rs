//! Per-model capabilities and action argument validation (port of
//! `capabilities` and `validateAction` from `src/ble/controller.ts`).

use serde::Serialize;
use serde_json::{Map, Value};

use crate::colors::{SIMULATED_CCT_MAX, SIMULATED_CCT_MIN, color_to_hsi};
use crate::effects::{COLOR_EFFECTS, Effect, TRIGGER_EFFECTS, WHITE_EFFECTS, effect_name};
use crate::error::{Error, Result};
use crate::packets::required_in_range;
use crate::storage::{LightModel, MeshLight};

/// What a fixture model supports; serializes with the snake_case keys the
/// HTTP API exposes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub cct_support: bool,
    pub cct_min: u32,
    pub cct_max: u32,
    pub cct_step: u32,
    pub hsi_support: bool,
    pub rgb_support: bool,
    pub advanced_hsi_support: bool,
    pub gm_support: bool,
    pub gm_min: i32,
    pub gm_max: i32,
    pub gm_step: u32,
    pub fan_support: bool,
    pub fan_policy: &'static str,
    pub intensity_step: u32,
    pub effects: Vec<Effect>,
}

impl LightModel {
    /// The capability table for this model.
    pub fn capabilities(self) -> Capabilities {
        let color = self.is_color();
        Capabilities {
            cct_support: true,
            cct_min: match self {
                LightModel::AmaranRay120c => 2300,
                LightModel::Amaran150c => 2500,
                _ => 2700,
            },
            cct_max: match self {
                LightModel::AmaranRay120c => 10000,
                LightModel::Amaran150c => 7500,
                _ => 6500,
            },
            cct_step: 100,
            hsi_support: color,
            rgb_support: false,
            advanced_hsi_support: false,
            gm_support: color,
            gm_min: -100,
            gm_max: 100,
            gm_step: 10,
            fan_support: true,
            fan_policy: "native-profile",
            intensity_step: 10,
            effects: if color {
                COLOR_EFFECTS.to_vec()
            } else {
                WHITE_EFFECTS.to_vec()
            },
        }
    }
}

/// Capabilities of a configured fixture.
pub fn capabilities(light: &MeshLight) -> Capabilities {
    light.model.capabilities()
}

/// Actions accepted by the controller, with their permitted argument names.
pub const ACTIONS: [(&str, &[&str]); 18] = [
    ("state", &[]),
    ("on", &[]),
    ("off", &[]),
    ("toggle", &[]),
    ("brightness", &["value"]),
    ("increment-brightness", &["delta"]),
    ("increment-cct", &["delta", "brightness"]),
    ("cct", &["kelvin", "brightness", "gm"]),
    ("simulated-cct", &["kelvin", "brightness"]),
    ("gm", &["value"]),
    ("hsi", &["hue", "saturation", "brightness"]),
    ("color", &["color", "brightness"]),
    (
        "effect",
        &[
            "name",
            "brightness",
            "frequency",
            "speed",
            "trigger",
            "kelvin",
            "gm",
            "palette",
            "hue",
            "saturation",
        ],
    ),
    ("effect-speed", &["value"]),
    ("effect-animation-speed", &["value"]),
    ("effect-intensity", &["value"]),
    ("effect-stop", &[]),
    ("effect-trigger", &[]),
];

fn allowed_arguments(action: &str) -> Option<&'static [&'static str]> {
    ACTIONS
        .iter()
        .find(|(name, _)| *name == action)
        .map(|(_, args)| *args)
}

fn in_range(value: Option<&Value>, name: &str, min: f64, max: f64) -> Result<f64> {
    required_in_range(value.and_then(Value::as_f64), name, min, max)
}

/// Validates an action and its JSON arguments against a fixture's
/// capabilities before any traffic is sent. Messages match the TypeScript
/// implementation.
pub fn validate_action(light: &MeshLight, action: &str, body: &Map<String, Value>) -> Result<()> {
    let allowed = allowed_arguments(action)
        .ok_or_else(|| Error::Invalid(format!("Unsupported BLE action: {action}")))?;
    for key in body.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(Error::Invalid(format!(
                "Unsupported {action} argument: {key}"
            )));
        }
    }
    let has = |key: &str| body.contains_key(key);
    let caps = capabilities(light);
    let name = &light.name;
    if action == "brightness" || action == "effect-intensity" {
        in_range(body.get("value"), "brightness", 0.0, 100.0)?;
    }
    if action == "increment-brightness" {
        in_range(body.get("delta"), "brightness delta", -100.0, 100.0)?;
    }
    if action == "increment-cct" {
        in_range(body.get("delta"), "CCT delta", -7500.0, 7500.0)?;
    }
    if action == "simulated-cct" {
        if !caps.hsi_support {
            return Err(Error::Invalid(format!(
                "{name} does not support simulated CCT"
            )));
        }
        in_range(
            body.get("kelvin"),
            &format!("{name} simulated CCT"),
            SIMULATED_CCT_MIN,
            SIMULATED_CCT_MAX,
        )?;
    } else if action == "cct" || has("kelvin") {
        in_range(
            body.get("kelvin"),
            &format!("{name} CCT"),
            f64::from(caps.cct_min),
            f64::from(caps.cct_max),
        )?;
    }
    if action == "gm" || has("gm") {
        if !caps.gm_support {
            return Err(Error::Invalid(format!("{name} does not support G/M")));
        }
        let value = if action == "gm" {
            body.get("value")
        } else {
            body.get("gm")
        };
        in_range(value, "G/M", -100.0, 100.0)?;
    }
    if action == "hsi" || action == "color" {
        if !caps.hsi_support {
            return Err(Error::Invalid(format!("{name} does not support HSI")));
        }
        if action == "color" {
            match body.get("color") {
                Some(Value::String(color)) => {
                    color_to_hsi(color)?;
                }
                _ => return Err(Error::invalid("Color must be a name or #RRGGBB")),
            }
        } else {
            in_range(body.get("hue"), "hue", 0.0, 360.0)?;
            in_range(body.get("saturation"), "saturation", 0.0, 100.0)?;
        }
    }
    if action == "effect" {
        let effect = match body.get("name") {
            Some(Value::String(value)) => effect_name(value)?,
            _ => return Err(Error::invalid("Effect name is required")),
        };
        if !caps.effects.contains(&effect) {
            return Err(Error::Invalid(format!("{name} does not support {effect}")));
        }
        let tint = matches!(
            effect,
            Effect::Paparazzi
                | Effect::Lightning
                | Effect::FaultyBulb
                | Effect::Pulsing
                | Effect::Strobe
                | Effect::Explosion
        );
        if !tint && (has("kelvin") || has("gm")) {
            return Err(Error::Invalid(format!(
                "{effect} uses a palette, not CCT/G/M parameters"
            )));
        }
        if has("palette")
            && !matches!(
                effect,
                Effect::Tv | Effect::Fire | Effect::Fireworks | Effect::CopCar
            )
        {
            return Err(Error::Invalid(format!("{effect} has no palette parameter")));
        }
        if has("hue") || (has("saturation") && effect != Effect::PartyLights) {
            if !caps.hsi_support || !matches!(effect, Effect::FaultyBulb | Effect::Pulsing) {
                return Err(Error::Invalid(format!(
                    "{name} does not support HSI {effect}"
                )));
            }
            in_range(body.get("hue"), "hue", 0.0, 360.0)?;
            in_range(body.get("saturation"), "saturation", 0.0, 100.0)?;
            if has("kelvin") || has("gm") {
                return Err(Error::invalid("An HSI effect cannot also specify CCT/G/M"));
            }
        }
        if has("saturation") {
            in_range(body.get("saturation"), "saturation", 0.0, 100.0)?;
        }
        if has("speed") {
            if !matches!(
                effect,
                Effect::Lightning | Effect::FaultyBulb | Effect::Pulsing
            ) {
                return Err(Error::Invalid(format!(
                    "{effect} has no animation speed parameter"
                )));
            }
            in_range(body.get("speed"), "animation speed", 0.0, 10.0)?;
        }
        if has("trigger") {
            if !TRIGGER_EFFECTS.contains(&effect) {
                return Err(Error::Invalid(format!("{effect} has no trigger mode")));
            }
            let trigger = in_range(body.get("trigger"), "trigger mode", 0.0, 2.0)?;
            if trigger.fract() != 0.0 {
                return Err(Error::invalid("Trigger mode must be an integer"));
            }
        }
    }
    if action == "effect-speed" {
        in_range(body.get("value"), "effect frequency", 1.0, 10.0)?;
    }
    if action == "effect-animation-speed" {
        in_range(body.get("value"), "effect animation speed", 0.0, 10.0)?;
    }
    if has("frequency") {
        in_range(body.get("frequency"), "frequency", 1.0, 10.0)?;
    }
    if has("palette") {
        in_range(body.get("palette"), "palette", 0.0, 2.0)?;
    }
    if has("brightness") {
        in_range(body.get("brightness"), "brightness", 0.0, 100.0)?;
    }
    Ok(())
}
