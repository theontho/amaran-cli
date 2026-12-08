//! scene, preset, group and quickshot (ports of `src/commands/deviceControl/{scene,preset,group,quickshot}.ts`).

use anyhow::{Result, bail};
use serde_json::Value;

use super::{
    Target, create_controller, nid, ok, print_json, report, select_target, set_exit_code,
    target_list,
};
use crate::ble_http::{CmdResult, Collection};
use crate::cli::{GroupCommand, PresetCommand, QuickshotCommand, SceneCommand};
use crate::js::{self, to_js_string, truthy};
use crate::style::{blue, gray, green, red, yellow};

/// Failure branch of the callback-style handlers: red message and exit code 1.
fn fail(prefix: &str, message: &str) {
    set_exit_code(1);
    eprintln!("{}", red(&format!("{prefix}: {message}")));
}

/// The `.data` list of a library response, reproducing the TypeError the TypeScript callback
/// hit (and reported through its own failure branch) for non-array payloads.
fn list_items(data: Option<&Value>, var: &str) -> Result<Vec<Value>, String> {
    let items = data.and_then(|d| d.get("data"));
    match items {
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(Value::String(s)) if s.is_empty() => Ok(Vec::new()),
        None => Err("Cannot read properties of undefined (reading 'length')".into()),
        Some(Value::Null) => Err("Cannot read properties of null (reading 'length')".into()),
        Some(_) => Err(format!("{var}.forEach is not a function")),
    }
}

fn print_list(
    result: CmdResult,
    var: &str,
    empty: &str,
    heading: &str,
    id_key: &str,
    error_prefix: &str,
) {
    let items = match result.and_then(|data| list_items(data.as_ref(), var)) {
        Ok(items) => items,
        Err(message) => return fail(error_prefix, &message),
    };
    if items.is_empty() {
        println!("{}", yellow(empty));
        return;
    }
    println!("{}", blue(heading));
    for (index, item) in items.iter().enumerate() {
        let get = |k: &str| item.as_object().and_then(|m| m.get(k));
        let label = if truthy(get("name")) {
            to_js_string(get("name"))
        } else {
            "Unnamed".into()
        };
        let id = if truthy(get("id")) {
            get("id")
        } else {
            get(id_key)
        };
        println!(
            "{}. {} ({})",
            index + 1,
            green(&label),
            gray(&to_js_string(id))
        );
    }
}

fn print_data(data: Option<&Value>) {
    if let Some(data) = data {
        println!("Data: {}", js::inspect(data));
    }
}

fn fade_seconds(fade: &Option<String>) -> Option<f64> {
    fade.as_deref().map(js::js_number)
}

pub async fn scene(command: SceneCommand) -> Result<()> {
    match command {
        SceneCommand::List(args) => {
            let controller = create_controller(&args.std, None).await?;
            print_list(
                controller.get_scene_list().await,
                "scenes",
                "No scenes found",
                "Saved Scenes:",
                "scene_id",
                "Error getting scene list",
            );
        }
        SceneCommand::Show { id, std } => {
            let controller = create_controller(&std, None).await?;
            print_json(ok(controller.ble()?.get_saved(Collection::Scenes, &id).await)?.as_ref());
        }
        SceneCommand::Save { name, targets, std } => {
            let controller = create_controller(&std, None).await?;
            if let Some(targets) = targets {
                let ble = controller.ble()?;
                let keys = target_list(&targets, true)?;
                print_json(
                    ok(ble.save_saved(Collection::Scenes, &name, Some(keys)).await)?.as_ref(),
                );
                return Ok(());
            }
            match controller.save_scene(&name).await {
                Ok(data) => {
                    println!("{}", green(&format!("Scene \"{name}\" saved successfully")));
                    print_data(data.as_ref());
                }
                Err(message) => fail("Error saving scene", &message),
            }
        }
        SceneCommand::Recall { id, fade, std } => {
            let controller = create_controller(&std, None).await?;
            if let Some(seconds) = fade_seconds(&fade) {
                ok(controller.ble()?.transition_scene(&id, seconds).await)?;
                println!("{}", green(&format!("Scene {id} transition complete")));
                return Ok(());
            }
            match controller.recall_scene(&id).await {
                Ok(_) => println!("{}", green(&format!("Scene {id} recalled successfully"))),
                Err(message) => fail("Error recalling scene", &message),
            }
        }
        SceneCommand::Delete { id, std } => {
            let controller = create_controller(&std, None).await?;
            match controller.delete_scene(&id).await {
                Ok(_) => println!("{}", green(&format!("Scene {id} deleted successfully"))),
                Err(message) => fail("Error deleting scene", &message),
            }
        }
        SceneCommand::Update {
            id,
            name,
            targets,
            std,
        } => {
            let controller = create_controller(&std, None).await?;
            if let Some(targets) = targets {
                let ble = controller.ble()?;
                let keys = target_list(&targets, true)?;
                let data = ok(ble
                    .replace_saved(Collection::Scenes, &id, name.as_deref(), Some(keys))
                    .await)?;
                print_json(data.as_ref());
                return Ok(());
            }
            match controller.update_scene(&id, name.as_deref()).await {
                Ok(_) => println!("{}", green(&format!("Scene {id} updated successfully"))),
                Err(message) => fail("Error updating scene", &message),
            }
        }
    }
    Ok(())
}

pub async fn preset(command: PresetCommand) -> Result<()> {
    match command {
        PresetCommand::Update { id, name, std } => {
            let controller = create_controller(&std, None).await?;
            print_json(
                ok(controller
                    .ble()?
                    .update_saved(Collection::Presets, &id, name.as_deref())
                    .await)?
                .as_ref(),
            );
        }
        PresetCommand::List(args) => {
            let controller = create_controller(&args.std, None).await?;
            match controller.get_preset_list().await {
                Ok(data) => {
                    println!("{}", blue("Available Presets:"));
                    print_json(data.as_ref().and_then(|d| d.get("data")));
                }
                Err(message) => fail("Error getting preset list", &message),
            }
        }
        PresetCommand::Show { id, std } => {
            let controller = create_controller(&std, None).await?;
            print_json(ok(controller.ble()?.get_saved(Collection::Presets, &id).await)?.as_ref());
        }
        PresetCommand::Recall {
            device,
            preset_id,
            fade,
            std,
        }
        | PresetCommand::Set {
            device,
            preset_id,
            fade,
            std,
        } => {
            let controller = create_controller(&std, None).await?;
            let result = async {
                match select_target(controller.devices(), Some(&device)) {
                    Target::One(d) => {
                        let id = nid(&d);
                        let seconds = fade_seconds(&fade.fade);
                        ok(match seconds {
                            None => controller.recall_preset(&id, &preset_id).await,
                            Some(s) => {
                                controller
                                    .ble()?
                                    .recall_saved(
                                        Collection::Presets,
                                        &preset_id,
                                        Some(&id),
                                        Some(s),
                                    )
                                    .await
                            }
                        })?;
                        let verb = if seconds.is_none() {
                            "recalled"
                        } else {
                            "transitioned"
                        };
                        let on = if truthy(d.get("device_name")) {
                            to_js_string(d.get("device_name"))
                        } else {
                            "device".into()
                        };
                        println!("{}", green(&format!("✓ Preset {preset_id} {verb} on {on}")));
                        Ok(())
                    }
                    Target::All => {
                        bail!("Preset recall for \"all\" is not supported; use a saved scene")
                    }
                }
            }
            .await;
            report(&format!("recall preset {preset_id}"), result)?;
        }
        PresetCommand::Save {
            device,
            name: preset_name,
            std,
        } => {
            let controller = create_controller(&std, None).await?;
            let result = async {
                match select_target(controller.devices(), Some(&device)) {
                    Target::One(d) => {
                        print_json(
                            ok(controller.ble()?.save_preset(&nid(&d), &preset_name).await)?
                                .as_ref(),
                        );
                        Ok(())
                    }
                    Target::All => {
                        bail!("A preset stores one fixture; use scene save for all lights")
                    }
                }
            }
            .await;
            report("save preset", result)?;
        }
        PresetCommand::Delete { id, std } => {
            let controller = create_controller(&std, None).await?;
            ok(controller
                .ble()?
                .delete_saved(Collection::Presets, &id)
                .await)?;
            println!("Preset {id} deleted");
        }
    }
    Ok(())
}

pub async fn group(command: GroupCommand) -> Result<()> {
    match command {
        GroupCommand::Native {
            id,
            action,
            address,
            std,
        } => {
            if !matches!(action.as_str(), "enable" | "sync" | "disable") {
                bail!("Use enable, sync or disable");
            }
            let controller = create_controller(&std, None).await?;
            let address = address.as_deref().map(js::js_number);
            print_json(ok(controller.ble()?.native_group(&id, &action, address).await)?.as_ref());
        }
        GroupCommand::List(args) => {
            let controller = create_controller(&args.std, None).await?;
            print_list(
                controller.get_group_list().await,
                "groups",
                "No groups found",
                "Groups:",
                "group_id",
                "Error getting group list",
            );
        }
        GroupCommand::Show { id, std } => {
            let controller = create_controller(&std, None).await?;
            print_json(ok(controller.ble()?.get_group(&id).await)?.as_ref());
        }
        GroupCommand::Rename { id, name, std } => {
            let controller = create_controller(&std, None).await?;
            print_json(ok(controller.ble()?.rename_group(&id, &name).await)?.as_ref());
        }
        GroupCommand::Create { name, std } => {
            let controller = create_controller(&std, None).await?;
            match controller.create_group(&name).await {
                Ok(data) => {
                    println!(
                        "{}",
                        green(&format!("Group \"{name}\" created successfully"))
                    );
                    print_data(data.as_ref());
                }
                Err(message) => fail("Error creating group", &message),
            }
        }
        GroupCommand::Delete { id, std } => {
            let controller = create_controller(&std, None).await?;
            match controller.delete_group(&id).await {
                Ok(_) => println!("{}", green(&format!("Group {id} deleted successfully"))),
                Err(message) => fail("Error deleting group", &message),
            }
        }
        GroupCommand::Add {
            group_id,
            node_id,
            std,
        } => {
            let controller = create_controller(&std, None).await?;
            match controller.add_to_group(&group_id, &node_id).await {
                Ok(_) => println!(
                    "{}",
                    green(&format!("Device {node_id} added to group {group_id}"))
                ),
                Err(message) => fail("Error adding device to group", &message),
            }
        }
        GroupCommand::Remove {
            group_id,
            node_id,
            std,
        } => {
            let controller = create_controller(&std, None).await?;
            match controller.remove_from_group(&group_id, &node_id).await {
                Ok(_) => println!(
                    "{}",
                    green(&format!("Device {node_id} removed from group {group_id}"))
                ),
                Err(message) => fail("Error removing device from group", &message),
            }
        }
    }
    Ok(())
}

pub async fn quickshot(command: QuickshotCommand) -> Result<()> {
    match command {
        QuickshotCommand::Update {
            id,
            name,
            targets,
            std,
        } => {
            let controller = create_controller(&std, None).await?;
            let ble = controller.ble()?;
            let data = match targets {
                None => {
                    ble.update_saved(Collection::Quickshots, &id, name.as_deref())
                        .await
                }
                Some(targets) => {
                    let keys = target_list(&targets, true)?;
                    ble.replace_saved(Collection::Quickshots, &id, name.as_deref(), Some(keys))
                        .await
                }
            };
            print_json(ok(data)?.as_ref());
        }
        QuickshotCommand::List(args) => {
            let controller = create_controller(&args.std, None).await?;
            print_list(
                controller.get_quickshot_list().await,
                "quickshots",
                "No quickshots found",
                "Quickshots:",
                "quickshot_id",
                "Error getting quickshot list",
            );
        }
        QuickshotCommand::Show { id, std } => {
            let controller = create_controller(&std, None).await?;
            print_json(
                ok(controller
                    .ble()?
                    .get_saved(Collection::Quickshots, &id)
                    .await)?
                .as_ref(),
            );
        }
        QuickshotCommand::Set { id, fade, std } => {
            let controller = create_controller(&std, None).await?;
            let seconds = fade_seconds(&fade);
            ok(match seconds {
                None => controller.set_quickshot(&id).await,
                Some(s) => {
                    controller
                        .ble()?
                        .recall_saved(Collection::Quickshots, &id, None, Some(s))
                        .await
                }
            })?;
            let verb = if seconds.is_none() {
                "applied"
            } else {
                "transitioned"
            };
            println!("{}", green(&format!("Quickshot {id} {verb} successfully")));
        }
        QuickshotCommand::Save {
            value,
            targets,
            std,
        } => {
            let controller = create_controller(&std, None).await?;
            let ble = controller.ble()?;
            let keys = targets
                .as_deref()
                .map(|t| target_list(t, true))
                .transpose()?;
            print_json(ok(ble.save_saved(Collection::Quickshots, &value, keys).await)?.as_ref());
        }
        QuickshotCommand::Delete { value, std } => {
            let controller = create_controller(&std, None).await?;
            print_json(
                ok(controller
                    .ble()?
                    .delete_saved(Collection::Quickshots, &value)
                    .await)?
                .as_ref(),
            );
        }
    }
    Ok(())
}
