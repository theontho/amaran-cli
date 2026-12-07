//! `console.log` / `console.error` with the optional timestamps of `enableGlobalTimestamps`
//! (`src/deviceControl/logging.ts`). The crate shadows `println!` and `eprintln!` with the macros
//! below, so once [`enable_timestamps`] runs (service mode) every line written by any command
//! starts with a gray `[<ISO time>] ` prefix, like the TypeScript console overrides. `print!`
//! (`process.stdout.write`) stays unprefixed, as in TypeScript.

use std::fmt::Arguments;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::style::gray;

static TIMESTAMPS: AtomicBool = AtomicBool::new(false);

/// `enableGlobalTimestamps()`.
pub fn enable_timestamps() {
    TIMESTAMPS.store(true, Ordering::SeqCst);
}

pub fn timestamps_enabled() -> bool {
    TIMESTAMPS.load(Ordering::SeqCst)
}

/// `new Date().toISOString()`.
pub fn iso_now() -> String {
    iso(jiff::Timestamp::now())
}

/// `Date#toISOString`: UTC with milliseconds, e.g. `2025-10-26T14:30:00.000Z`.
pub fn iso(time: jiff::Timestamp) -> String {
    time.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// `getTimestamp()`.
pub fn timestamp_prefix() -> String {
    gray(&format!("[{}] ", iso_now()))
}

fn line(args: Arguments<'_>) -> String {
    let mut text = String::new();
    if timestamps_enabled() {
        text.push_str(&timestamp_prefix());
    }
    text.push_str(&args.to_string());
    text.push('\n');
    text
}

/// `console.log`. Write errors (e.g. a closed pipe) are ignored instead of panicking.
pub fn out(args: Arguments<'_>) {
    let text = line(args);
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

/// `console.error`.
pub fn err(args: Arguments<'_>) {
    let text = line(args);
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

macro_rules! println {
    () => {
        $crate::console::out(format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::console::out(format_args!($($arg)*))
    };
}

macro_rules! eprintln {
    () => {
        $crate::console::err(format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::console::err(format_args!($($arg)*))
    };
}

/// Prints `log::debug!` messages from `amaran-circadian` (weather cache and API diagnostics) the
/// way the TypeScript `debug` flag prints them with `console.log`.
pub fn enable_debug_log() {
    struct Logger;
    impl log::Log for Logger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target().starts_with("amaran_circadian")
        }
        fn log(&self, record: &log::Record<'_>) {
            if !self.enabled(record.metadata()) {
                return;
            }
            // The TypeScript prints failures with console.error and progress with console.log.
            let text = record.args().to_string();
            if ["Error reading", "Could not write", "Weather API failed"]
                .iter()
                .any(|p| text.starts_with(p))
            {
                err(format_args!("{text}"));
            } else {
                out(format_args!("{text}"));
            }
        }
        fn flush(&self) {}
    }
    static LOGGER: Logger = Logger;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
}
