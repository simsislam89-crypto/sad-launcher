//! Embeds the launcher icon into the exe so shortcuts pick it up.
//! Use relative names for windres (GNU) so spaces in OUT_DIR are harmless.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }

    let Some(work) = std::env::var_os("OUT_DIR").map(PathBuf::from) else {
        return;
    };
    if std::fs::copy("assets/icon.ico", work.join("icon.ico")).is_err() {
        return;
    }
    if std::fs::write(work.join("icon.rc"), "1 ICON \"icon.ico\"\n").is_err() {
        return;
    }

    let ok = Command::new("windres")
        .args(["-O", "coff", "-o", "icon.o", "icon.rc"])
        .current_dir(&work)
        .output();
    match ok {
        Ok(o) if o.status.success() => {
            println!("cargo:rustc-link-arg={}", work.join("icon.o").display());
        }
        _ => {
            // Icon is cosmetic; the build must not fail without windres.
        }
    }
}
