//! Steady-state interpolation (port of `src/ble/transitions.ts`).

use crate::error::{Error, Result};
use crate::telink::{FixtureState, Mode};
use crate::util::js_round;

/// Interpolates between two steady CCT/HSI states. Crossing between CCT and
/// HSI fades out to zero at the midpoint and back in; hue takes the shortest
/// path around the wheel. Intensity is quantized to whole percent, CCT to
/// 100 K and G/M to 10.
pub fn interpolate_state(
    from: &FixtureState,
    to: &FixtureState,
    fraction: f64,
) -> Result<FixtureState> {
    if from.mode == Mode::Effect || to.mode == Mode::Effect {
        return Err(Error::invalid(
            "Transitions require steady CCT or HSI states",
        ));
    }
    let start = if from.sleep {
        0.0
    } else {
        f64::from(from.intensity)
    };
    let end = if to.sleep {
        0.0
    } else {
        f64::from(to.intensity)
    };
    let mix = |a: f64, b: f64| a + (b - a) * fraction;
    let tenths = |value: f64| (js_round(value / 10.0) * 10.0) as u32;
    if from.mode != to.mode {
        let (state, intensity) = if fraction < 0.5 {
            (from, start * (1.0 - fraction * 2.0))
        } else {
            (to, end * (fraction * 2.0 - 1.0))
        };
        return Ok(FixtureState {
            sleep: false,
            intensity: tenths(intensity),
            ..state.clone()
        });
    }
    let mut state = FixtureState {
        sleep: false,
        intensity: tenths(mix(start, end)),
        ..to.clone()
    };
    if to.mode == Mode::Cct {
        let (Some(from_cct), Some(to_cct)) = (from.cct, to.cct) else {
            return Err(Error::invalid("CCT transition is missing Kelvin"));
        };
        state.cct =
            Some((js_round(mix(f64::from(from_cct), f64::from(to_cct)) / 100.0) * 100.0) as u32);
        let gm = mix(
            f64::from(from.gm.unwrap_or(0)),
            f64::from(to.gm.unwrap_or(0)),
        );
        state.gm = Some((js_round(gm / 10.0) * 10.0) as i32);
    } else {
        let (Some(from_hue), Some(to_hue), Some(from_sat), Some(to_sat)) =
            (from.hue, to.hue, from.sat, to.sat)
        else {
            return Err(Error::invalid("HSI transition is missing hue/saturation"));
        };
        let (from_hue, to_hue) = (f64::from(from_hue), f64::from(to_hue));
        let delta = ((to_hue - from_hue + 540.0) % 360.0) - 180.0;
        state.hue = Some((js_round((from_hue + delta * fraction + 360.0) % 360.0) % 360.0) as u32);
        state.sat = Some(js_round(mix(f64::from(from_sat), f64::from(to_sat))) as u32);
    }
    Ok(state)
}
