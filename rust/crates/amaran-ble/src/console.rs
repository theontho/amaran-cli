//! Line output for the daemon. The crate shadows `println!`/`eprintln!` with
//! these macros so an embedding CLI can prefix every line, e.g. with the
//! service-mode timestamps of the TypeScript `enableGlobalTimestamps()`.

use std::fmt::Arguments;
use std::io::Write;
use std::sync::OnceLock;

static PREFIX: OnceLock<fn() -> String> = OnceLock::new();

/// Installs a function whose result starts every line the daemon logs.
/// Only the first call takes effect.
pub fn set_line_prefix(prefix: fn() -> String) {
    let _ = PREFIX.set(prefix);
}

fn line(args: Arguments<'_>) -> String {
    let mut text = PREFIX.get().map(|prefix| prefix()).unwrap_or_default();
    text.push_str(&args.to_string());
    text.push('\n');
    text
}

/// `console.log`; write errors (a closed pipe) are ignored.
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
    ($($arg:tt)*) => {
        $crate::console::out(format_args!($($arg)*))
    };
}

macro_rules! eprintln {
    ($($arg:tt)*) => {
        $crate::console::err(format_args!($($arg)*))
    };
}
