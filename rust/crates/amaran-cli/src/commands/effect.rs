//! `effect ...` (port of `src/commands/deviceControl/effect.ts`).

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::{
    Target, create_controller, nid, ok, parse_json_object, print_json, report, select_target,
};
use crate::ble_http::number_in_range;
use crate::cli::{DeviceValue, EffectCommand, StdOpts};
use crate::controller::Controller;
use crate::devices::light_devices;
use crate::js;
use crate::style::green;

pub async fn run(command: EffectCommand) -> Result<()> {
    match command {
        EffectCommand::Trigger(args) => {
            let controller = create_controller(&args.std, None).await?;
            let result = async {
                match select_target(controller.devices(), Some(&args.device)) {
                    Target::One(device) => {
                        ok(controller.ble()?.trigger_effect(&nid(&device)).await).map(drop)
                    }
                    Target::All => ok(controller
                        .ble()?
                        .batch(json!("all"), "effect-trigger", json!({}), false)
                        .await)
                    .map(drop),
                }
            }
            .await;
            report("request effect trigger", result)?;
            println!(
                "Trigger request sent; settings readback verified. Physical trigger event is not acknowledged by the fixture."
            );
            Ok(())
        }
        EffectCommand::List(args) => {
            let controller = create_controller(&args.std, None).await?;
            let data = ok(controller.get_system_effect_list().await)?;
            print_json(data.as_ref());
            Ok(())
        }
        EffectCommand::Set {
            device,
            effect_type,
            intensity,
            std,
        } => {
            let intensity = match intensity {
                None => None,
                Some(raw) => Some(
                    number_in_range(js::js_number(&raw), "brightness", 0.0, 100.0)
                        .map_err(|e| anyhow!(e))?
                        * 10.0,
                ),
            };
            let controller = create_controller(&std, None).await?;
            let result = async {
                match select_target(controller.devices(), Some(&device)) {
                    Target::One(d) => ok(controller
                        .set_system_effect(&nid(&d), &effect_type, intensity)
                        .await),
                    Target::All => ok(controller
                        .set_system_effect_for_all_lights(&effect_type, intensity)
                        .await),
                }
            }
            .await;
            report(&format!("set {effect_type}"), result)?;
            println!(
                "{}",
                green(&format!("Effect {effect_type} set on {device}"))
            );
            Ok(())
        }
        EffectCommand::Custom {
            device,
            effect_name,
            params,
            std,
        } => {
            let args = parse_json_object(&params)?;
            let controller = create_controller(&std, None).await?;
            let result = async {
                match select_target(controller.devices(), Some(&device)) {
                    Target::One(d) => {
                        ok(controller.set_effect(&nid(&d), &effect_name, &args).await)
                    }
                    Target::All => {
                        let mut body = args.clone();
                        body.insert("name".into(), json!(effect_name));
                        ok(controller
                            .ble()?
                            .batch(json!("all"), "effect", Value::Object(body), false)
                            .await)
                    }
                }
            }
            .await;
            report(&format!("set {effect_name}"), result)?;
            println!(
                "{}",
                green(&format!("Effect {effect_name} applied to {device}"))
            );
            Ok(())
        }
        EffectCommand::AnimationSpeed(args) => {
            let speed = number_in_range(js::js_number(&args.value), "animation speed", 0.0, 10.0)
                .map_err(|e| anyhow!(e))?;
            let controller = create_controller(&args.std, None).await?;
            let result = async {
                match select_target(controller.devices(), Some(&args.device)) {
                    Target::One(d) => ok(controller
                        .ble()?
                        .set_effect_animation_speed(&nid(&d), speed)
                        .await)
                    .map(drop),
                    Target::All => {
                        let ble = controller.ble()?;
                        if ble.has_feature("batch") {
                            ok(ble
                                .batch(
                                    json!("all"),
                                    "effect-animation-speed",
                                    json!({ "value": js::num(speed) }),
                                    false,
                                )
                                .await)
                            .map(drop)
                        } else {
                            for light in light_devices(controller.devices()) {
                                ok(ble.set_effect_animation_speed(&nid(&light), speed).await)?;
                            }
                            Ok(())
                        }
                    }
                }
            }
            .await;
            report("set effect animation speed", result)?;
            println!(
                "{}",
                green(&format!(
                    "Effect animation speed applied to {}",
                    args.device
                ))
            );
            Ok(())
        }
        EffectCommand::Speed(args) => control(Control::Speed, args).await,
        EffectCommand::Intensity(args) => control(Control::Intensity, args).await,
        EffectCommand::Stop(args) => {
            control(
                Control::Stop,
                DeviceValue {
                    device: args.device,
                    value: String::new(),
                    std: args.std,
                },
            )
            .await
        }
    }
}

#[derive(Clone, Copy)]
enum Control {
    Speed,
    Intensity,
    Stop,
}

impl Control {
    fn name(self) -> &'static str {
        match self {
            Self::Speed => "speed",
            Self::Intensity => "intensity",
            Self::Stop => "stop",
        }
    }
}

async fn control(kind: Control, args: DeviceValue) -> Result<()> {
    let DeviceValue { device, value, std } = args;
    let number = match kind {
        Control::Stop => 0.0,
        Control::Speed => {
            number_in_range(js::js_number(&value), "speed", 1.0, 10.0).map_err(|e| anyhow!(e))?
        }
        Control::Intensity => number_in_range(js::js_number(&value), "intensity", 0.0, 1000.0)
            .map_err(|e| anyhow!(e))?,
    };
    run_control(kind, number, &device, &std).await?;
    println!(
        "{}",
        green(&format!("Effect {} applied to {device}", kind.name()))
    );
    Ok(())
}

async fn run_control(kind: Control, number: f64, device: &str, std: &StdOpts) -> Result<()> {
    let controller = create_controller(std, None).await?;
    let apply = |id: String| {
        let controller = &controller;
        async move {
            ok(match kind {
                Control::Stop => controller.ble()?.stop_effect(&id).await,
                Control::Speed => controller.set_effect_speed(&id, number).await,
                Control::Intensity => controller.set_effect_intensity(&id, number).await,
            })
            .map(drop)
        }
    };
    let result = async {
        match select_target(controller.devices(), Some(device)) {
            Target::One(d) => apply(nid(&d)).await,
            Target::All => {
                if matches!(kind, Control::Stop) {
                    return ok(controller
                        .ble()?
                        .batch(json!("all"), "effect-stop", json!({}), false)
                        .await)
                    .map(drop);
                }
                if let Controller::Ble(ble) = &controller
                    && ble.has_feature("batch")
                {
                    let (action, value) = match kind {
                        Control::Speed => ("effect-speed", number),
                        Control::Intensity => ("effect-intensity", number / 10.0),
                        Control::Stop => unreachable!(),
                    };
                    return ok(ble
                        .batch(
                            json!("all"),
                            action,
                            json!({ "value": js::num(value) }),
                            false,
                        )
                        .await)
                    .map(drop);
                }
                for light in light_devices(controller.devices()) {
                    apply(nid(&light)).await?;
                }
                Ok(())
            }
        }
    }
    .await;
    report(&format!("effect {}", kind.name()), result)
}
