//! Commands whose implementation belongs to later phases of the Rust port. They keep the full
//! argument surface in clap but fail with a clear error and a non-zero exit.

use anyhow::{Result, bail};

pub fn not_implemented(command: &str) -> Result<()> {
    bail!(
        "`{command}` is not yet implemented in the Rust port; use the Node.js amaran-cli for this command"
    )
}
