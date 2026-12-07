//! Fan setting validation and telemetry description (port of `src/ble/fan.ts`).

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::telink::{FanMode, FanState, RpmStatus};

/// A requested fan profile (`FanSettingSchema`): `rpm` is required for
/// manual mode and forbidden otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FanSetting {
    pub mode: FanMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpm: Option<u16>,
}

impl FanSetting {
    /// Validates the manual/RPM pairing rule.
    pub fn validate(&self) -> Result<()> {
        if (self.mode == FanMode::Manual) != self.rpm.is_some() {
            return Err(Error::Schema(vec![
                "Only manual fan mode requires an explicit RPM setpoint".into(),
            ]));
        }
        Ok(())
    }

    /// Parses and validates a JSON fan setting.
    pub fn from_json(value: &serde_json::Value) -> Result<Self> {
        let setting: FanSetting = serde_json::from_value(value.clone())?;
        setting.validate()?;
        Ok(setting)
    }
}

/// Adds `modeName`, `rpmStatus` and `allowedModes` to raw fan telemetry.
/// No modes are allowed while thermal protection is active.
pub fn describe_fan(state: &FanState) -> FanState {
    let mut described = state.clone();
    described.mode_name = Some(
        FanMode::from_code(state.mode)
            .map(FanMode::name)
            .unwrap_or("unknown")
            .to_owned(),
    );
    described.rpm_status = Some(if state.speed == 0 {
        RpmStatus::ZeroReported
    } else {
        RpmStatus::RotationReported
    });
    described.allowed_modes = Some(if state.high_temperature {
        Vec::new()
    } else {
        FanMode::ALL
            .into_iter()
            .filter(|mode| state.supported.supports(*mode))
            .collect()
    });
    described
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_settings() {
        assert!(FanSetting::from_json(&json!({"mode": "manual", "rpm": 2200})).is_ok());
        assert!(FanSetting::from_json(&json!({"mode": "smart"})).is_ok());
        for bad in [
            json!({"mode": "manual"}),
            json!({"mode": "smart", "rpm": 0}),
            json!({"mode": "Smart"}),
            json!({"mode": "manual", "rpm": 65536}),
            json!({"mode": "manual", "rpm": -1}),
            json!({"mode": "manual", "rpm": 0.5}),
            json!({"mode": "smart", "extra": 1}),
        ] {
            assert!(FanSetting::from_json(&bad).is_err(), "{bad}");
        }
        assert_eq!(
            FanSetting::from_json(&json!({"mode": "manual"}))
                .unwrap_err()
                .to_string(),
            "Only manual fan mode requires an explicit RPM setpoint"
        );
    }
}
