//! Rust port of amaran-cli: CLI shell, configuration and the BLE daemon HTTP client.

#[macro_use]
pub mod console;

pub mod ble_daemon;
pub mod ble_http;
pub mod circadian;
pub mod circadian_scheduler;
pub mod cli;
pub mod commands;
pub mod config;
pub mod controller;
pub mod dashboard_settings;
pub mod dashboard_status;
pub mod desktop;
pub mod devices;
pub mod graph;
pub mod js;
pub mod mqtt;
pub mod service;
pub mod service_log;
pub mod style;

use std::ffi::OsString;

use clap::FromArgMatches;
use clap::error::ErrorKind;

/// Runs the CLI with the given arguments (including the program name) and returns the exit code.
pub fn run<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if args.iter().skip(1).any(|a| a == "--service-mode") {
        service_log::rotate_default_service_logs();
        console::enable_timestamps();
        // A normal run is not an error: keep the per-run marker out of the error log.
        println!("{}", style::blue("Circadian lighting service started"));
    }

    let mut command = cli::command();
    let matches = match command.try_get_matches_from_mut(&args) {
        Ok(matches) => matches,
        Err(error) => {
            let _ = error.print();
            return match error.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => 0,
                _ => 1,
            };
        }
    };
    let parsed = match cli::Cli::from_arg_matches(&matches) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = error.print();
            return 1;
        }
    };
    if parsed.version {
        println!("{}", cli::VERSION);
        return 0;
    }
    let Some(subcommand) = parsed.command else {
        eprintln!("{}", command.render_help());
        return 1;
    };

    // The daemon serves HTTP while driving Bluetooth and the circadian loop: give it worker
    // threads. Every other command is a short client run.
    let daemon = matches!(
        &subcommand,
        cli::Command::Ble {
            command: cli::BleCommand::Serve { .. } | cli::BleCommand::Mqtt { .. }
        }
    );
    let mut builder = if daemon {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    let runtime = match builder.enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("{} {error}", style::red("Error:"));
            return 1;
        }
    };
    match runtime.block_on(commands::dispatch(subcommand)) {
        Ok(()) => commands::exit_code(),
        Err(error) => {
            eprintln!("{} {error}", style::red("Error:"));
            1
        }
    }
}
