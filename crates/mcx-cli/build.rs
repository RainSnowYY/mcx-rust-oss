//! Embeds `assets/mcx-solid.ico` as the Windows executable icon with zero extra crates.
//! Uses MinGW `windres` (bundled with the `x86_64-pc-windows-gnu` toolchain).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/mcx-solid.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_WINDOWS").is_err() {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("INVARIANT: Cargo sets CARGO_MANIFEST_DIR"),
    );
    let ico = manifest_dir.join("assets").join("mcx-solid.ico");
    if !ico.is_file() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("INVARIANT: Cargo sets OUT_DIR"));
    let rc_path = out_dir.join("mcx_icon.rc");
    let obj_path = out_dir.join("mcx_icon.o");
    let staged_ico = out_dir.join("mcx-solid.ico");
    // Stage icon into OUT_DIR and reference it by relative filename so MinGW `windres`
    // never chokes when the source tree lives under a non-ASCII (e.g. CJK) directory path.
    fs::copy(&ico, &staged_ico).expect("copy mcx-solid.ico into OUT_DIR");
    fs::write(&rc_path, "1 ICON \"mcx-solid.ico\"\n").expect("write mcx_icon.rc");

    let status = Command::new("windres")
        .current_dir(&out_dir)
        .args(["-O", "coff", "-i", "mcx_icon.rc", "-o", "mcx_icon.o"])
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bin=mcx={}", obj_path.display());
        }
        Ok(s) => {
            println!("cargo:warning=windres exited with {}, icon skipped", s);
        }
        Err(e) => {
            println!("cargo:warning=windres not available ({}), icon skipped", e);
        }
    }
}
