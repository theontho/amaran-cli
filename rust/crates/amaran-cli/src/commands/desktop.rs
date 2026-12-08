//! `desktop discover` and `desktop firmware update` (port of
//! `src/commands/deviceControl/desktop.ts`).

use anyhow::Result;

use super::{Target, connect_desktop, nid, report, save_ws_url, select_target};
use crate::cli::{DesktopCommand, FirmwareCommand};
use crate::config::load_config;
use crate::desktop::discovery::discover_local_websocket;
use crate::style::{green, red, yellow};

pub async fn run(command: DesktopCommand) -> Result<()> {
    match command {
        DesktopCommand::Discover { debug } => discover(debug).await,
        DesktopCommand::Firmware {
            command:
                FirmwareCommand::Update {
                    device,
                    url,
                    client_id,
                    debug,
                },
        } => firmware_update(&device, url.as_deref(), client_id.as_deref(), debug).await,
    }
}

async fn discover(debug: bool) -> Result<()> {
    match discover_local_websocket(debug).await {
        Some(found) => {
            println!(
                "{}",
                green(&format!(
                    "Found WebSocket: {} (process: {})",
                    found.url, found.process
                ))
            );
            save_ws_url(&found.url)?;
            println!("{}", green("Saved to configuration."));
        }
        None => println!(
            "{}",
            yellow("No local Amaran Desktop WebSocket found via lsof")
        ),
    }
    Ok(())
}

async fn firmware_update(
    query: &str,
    url: Option<&str>,
    client_id: Option<&str>,
    debug: bool,
) -> Result<()> {
    let config = load_config()?.unwrap_or_default();
    let controller = connect_desktop(url, client_id, debug, &config).await?;
    let result = async {
        if let Target::One(device) = select_target(controller.devices(), Some(query)) {
            match controller.update_firmware(&nid(&device)).await {
                Ok(data) => println!(
                    "{} {}",
                    green("Firmware update started through Amaran Desktop:"),
                    crate::desktop::console_arg(data.as_ref())
                ),
                Err(message) => eprintln!(
                    "{}",
                    red(&format!(
                        "Error starting firmware update through Amaran Desktop: {message}"
                    ))
                ),
            }
        }
        Ok(())
    }
    .await;
    report("update firmware through Amaran Desktop", result)
}
