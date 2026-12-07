//! Program definitions and validation (port of `ProgramSchema` and the
//! pre-start checks in `src/ble/programs.ts`). Running programs (timers,
//! cancellation, restore) is controller orchestration and lives elsewhere.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::capabilities::validate_action;
use crate::error::{Error, Result};
use crate::media::MediaSource;
use crate::storage::MeshLight;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgramKind {
    Timeline,
    Audio,
    Picker,
}

/// The literal `"all"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AllTargets {
    #[serde(rename = "all")]
    All,
}

/// `"all"` or a non-empty list of fixture/group keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Targets {
    All(AllTargets),
    Keys(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepAction {
    Cct,
    Hsi,
    Brightness,
    Color,
    Gm,
    On,
    Off,
    Effect,
    EffectStop,
}

impl StepAction {
    pub fn as_str(self) -> &'static str {
        match self {
            StepAction::Cct => "cct",
            StepAction::Hsi => "hsi",
            StepAction::Brightness => "brightness",
            StepAction::Color => "color",
            StepAction::Gm => "gm",
            StepAction::On => "on",
            StepAction::Off => "off",
            StepAction::Effect => "effect",
            StepAction::EffectStop => "effect-stop",
        }
    }
}

/// One timeline cue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramStep {
    /// Seconds from the start, 0..=1200.
    pub at: f64,
    pub action: StepAction,
    pub args: Map<String, Value>,
}

fn default_duration() -> f64 {
    30.0
}
fn default_true() -> bool {
    true
}
fn default_max_brightness() -> f64 {
    100.0
}
fn default_gain() -> f64 {
    3.0
}

/// A timeline or media program (`ProgramSchema`), with zod defaults applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Program {
    pub kind: ProgramKind,
    pub targets: Targets,
    /// Seconds, 1..=1200 (default 30).
    #[serde(default = "default_duration")]
    pub duration: f64,
    #[serde(default = "default_true")]
    pub restore: bool,
    /// Percent, 0..=100 (default 100).
    #[serde(default = "default_max_brightness")]
    pub max_brightness: f64,
    /// Audio gain, >0..=100 (default 3).
    #[serde(default = "default_gain")]
    pub gain: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MediaSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<ProgramStep>>,
}

impl Program {
    /// Parses JSON and applies every schema rule.
    pub fn from_json(value: &Value) -> Result<Self> {
        let program: Program = serde_json::from_value(value.clone())?;
        program.validate()?;
        Ok(program)
    }

    /// Applies the range rules and the timeline/media consistency rules.
    pub fn validate(&self) -> Result<()> {
        let mut issues = Vec::new();
        if let Targets::Keys(keys) = &self.targets {
            if keys.is_empty() {
                issues.push("targets: Array must contain at least 1 element(s)".to_owned());
            }
        }
        if !(1.0..=1200.0).contains(&self.duration) {
            issues.push("duration: Number must be between 1 and 1200".to_owned());
        }
        if !(0.0..=100.0).contains(&self.max_brightness) {
            issues.push("maxBrightness: Number must be between 0 and 100".to_owned());
        }
        if !(self.gain > 0.0 && self.gain <= 100.0) {
            issues.push("gain: Number must be greater than 0 and at most 100".to_owned());
        }
        if let Some(source) = &self.source {
            if let Err(Error::Schema(source_issues)) = source.validate() {
                issues.extend(source_issues);
            }
        }
        if let Some(steps) = &self.steps {
            if steps.is_empty() || steps.len() > 512 {
                issues.push("steps: Array must contain between 1 and 512 element(s)".to_owned());
            }
            for (index, step) in steps.iter().enumerate() {
                if !(0.0..=1200.0).contains(&step.at) {
                    issues.push(format!(
                        "steps.{index}.at: Number must be between 0 and 1200"
                    ));
                }
            }
        }
        if self.kind == ProgramKind::Timeline {
            if self.steps.is_none() || self.source.is_some() {
                issues.push("A timeline needs steps and no media source".to_owned());
            }
            let steps = self.steps.as_deref().unwrap_or_default();
            for (index, step) in steps.iter().enumerate() {
                if step.at > self.duration || (index > 0 && step.at - steps[index - 1].at < 0.5) {
                    issues.push(
                        "Steps must be ordered, at least 0.5 seconds apart, and within duration"
                            .to_owned(),
                    );
                }
            }
        } else {
            if self.steps.is_some() || self.source.is_none() {
                issues.push("Media programs need a source and no timeline steps".to_owned());
            }
            if let Some(source) = &self.source {
                if (self.kind == ProgramKind::Audio) != source.is_audio() {
                    issues.push("Media source does not match program kind".to_owned());
                }
            }
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(Error::Schema(issues))
        }
    }

    /// The controller actions a program will issue to `light`, validated the
    /// same way `Programs.start` does before any traffic.
    pub fn validate_for_light(&self, light: &MeshLight) -> Result<()> {
        match self.kind {
            ProgramKind::Timeline => {
                for step in self.steps.as_deref().unwrap_or_default() {
                    validate_action(light, step.action.as_str(), &step.args)?;
                }
                Ok(())
            }
            ProgramKind::Picker => validate_action(
                light,
                "hsi",
                &object(json!({"hue": 0, "saturation": 100, "brightness": self.max_brightness})),
            ),
            ProgramKind::Audio => validate_action(
                light,
                "brightness",
                &object(json!({"value": self.max_brightness})),
            ),
        }
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("object literal"),
    }
}
