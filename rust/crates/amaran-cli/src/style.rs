//! Minimal chalk-compatible styling. Like chalk, colour support is decided from stdout
//! (also for text written to stderr) and honours `FORCE_COLOR`.

use std::io::IsTerminal;
use std::sync::OnceLock;

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        if let Ok(force) = std::env::var("FORCE_COLOR") {
            return !matches!(force.as_str(), "0" | "false");
        }
        if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return false;
        }
        if std::env::var("TERM").is_ok_and(|term| term == "dumb") {
            return false;
        }
        std::io::stdout().is_terminal()
    })
}

fn paint(text: &str, open: u8, close: u8) -> String {
    if !enabled() || text.is_empty() {
        return text.to_string();
    }
    let open = format!("\x1b[{open}m");
    let close = format!("\x1b[{close}m");
    // chalk re-opens styles after line breaks so each line is styled on its own.
    let body = text.replace('\n', &format!("{close}\n{open}"));
    format!("{open}{body}{close}")
}

pub fn red(text: &str) -> String {
    paint(text, 31, 39)
}
pub fn green(text: &str) -> String {
    paint(text, 32, 39)
}
pub fn yellow(text: &str) -> String {
    paint(text, 33, 39)
}
pub fn blue(text: &str) -> String {
    paint(text, 34, 39)
}
pub fn cyan(text: &str) -> String {
    paint(text, 36, 39)
}
pub fn gray(text: &str) -> String {
    paint(text, 90, 39)
}
pub fn bold(text: &str) -> String {
    paint(text, 1, 22)
}

/// Whether chalk would emit colours (stdout is a colour terminal or `FORCE_COLOR` is set).
pub fn color_enabled() -> bool {
    enabled()
}
