//! Sets `AMARAN_CLI_VERSION` to the npm package version (`../../../package.json`) so the Rust
//! binary reports the same version as the TypeScript CLI. Outside the repository (e.g. a
//! crates.io install) it falls back to the crate version.

use std::path::Path;

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by Cargo");
    let package_json = Path::new(&manifest).join("../../../package.json");
    let version = if package_json.exists() {
        println!("cargo:rerun-if-changed={}", package_json.display());
        std::fs::read_to_string(&package_json)
            .ok()
            .and_then(|text| npm_version(&text))
    } else {
        None
    }
    .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION set by Cargo"));
    println!("cargo:rustc-env=AMARAN_CLI_VERSION={version}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let info_plist = Path::new(&manifest).join("Info.plist");
        println!("cargo:rerun-if-changed={}", info_plist.display());
        println!("cargo:rustc-link-arg-bin=amaran-cli=-Xlinker");
        println!("cargo:rustc-link-arg-bin=amaran-cli=-sectcreate");
        println!("cargo:rustc-link-arg-bin=amaran-cli=-Xlinker");
        println!("cargo:rustc-link-arg-bin=amaran-cli=__TEXT");
        println!("cargo:rustc-link-arg-bin=amaran-cli=-Xlinker");
        println!("cargo:rustc-link-arg-bin=amaran-cli=__info_plist");
        println!("cargo:rustc-link-arg-bin=amaran-cli=-Xlinker");
        println!(
            "cargo:rustc-link-arg-bin=amaran-cli={}",
            info_plist.display()
        );
    }
}

/// The top-level `"version"` string of a package.json, found without a JSON parser so the
/// build script needs no dependencies.
fn npm_version(text: &str) -> Option<String> {
    let mut depth = 0usize;
    let mut chars = text.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            '"' => {
                let start = index + 1;
                let mut end = start;
                let mut escaped = false;
                for (i, ch) in chars.by_ref() {
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '"' {
                        end = i;
                        break;
                    }
                }
                if depth == 1
                    && &text[start..end] == "version"
                    && let Some(rest) = text[end + 1..].trim_start().strip_prefix(':')
                {
                    let value = rest.trim_start().strip_prefix('"')?;
                    return Some(value[..value.find('"')?].to_string());
                }
            }
            _ => {}
        }
    }
    None
}
