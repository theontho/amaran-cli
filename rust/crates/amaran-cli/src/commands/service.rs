//! `service install|uninstall|status|start|stop|logs` with the real environment.

use anyhow::Result;

use crate::cli::ServiceCommand;
use crate::commands::set_exit_code;
use crate::config::{CONFIG_DIR_ENV, config_dir};
use crate::service::{self, Platform, ServiceEnv, SystemRunner};

pub fn run(command: ServiceCommand) -> Result<()> {
    let runner = SystemRunner;
    let exe = std::env::current_exe().unwrap_or_else(|_| "amaran-cli".into());
    let env = ServiceEnv {
        platform: Platform::current(),
        home: std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(Into::into),
        config_dir: config_dir(),
        config_dir_override: std::env::var_os(CONFIG_DIR_ENV)
            .filter(|d| !d.is_empty())
            .map(Into::into),
        exe,
        runner: &runner,
    };
    let code = match command {
        ServiceCommand::Install { interval, curve } => service::install(&env, &interval, &curve),
        ServiceCommand::Uninstall => service::uninstall(&env),
        ServiceCommand::Status => service::status(&env),
        ServiceCommand::Start => service::start(&env),
        ServiceCommand::Stop => service::stop(&env),
        ServiceCommand::Logs { follow, errors } => service::logs(&env, follow, errors),
    };
    set_exit_code(code);
    Ok(())
}
