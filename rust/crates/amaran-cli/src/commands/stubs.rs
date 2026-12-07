//! Commands whose implementation belongs to later phases of the Rust port. They keep the full
//! argument surface in clap but fail with a clear error and a non-zero exit.

use anyhow::{Result, bail};

use crate::cli::{DesktopCommand, FirmwareCommand};

pub fn not_implemented(command: &str) -> Result<()> {
    bail!(
        "`{command}` is not yet implemented in the Rust port; use the Node.js amaran-cli for this command"
    )
}

pub fn desktop(command: DesktopCommand) -> Result<()> {
    match command {
        DesktopCommand::Discover { .. } => not_implemented("desktop discover"),
        DesktopCommand::Firmware {
            command: FirmwareCommand::Update { .. },
        } => not_implemented("desktop firmware update"),
    }
}
