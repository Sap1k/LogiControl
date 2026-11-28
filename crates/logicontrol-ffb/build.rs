// SPDX-License-Identifier: GPL-3.0-or-later

//! Passes the module-definition file to the linker for the cdylib so that the
//! two COM entry points are exported under their undecorated names on both
//! `i686-pc-windows-msvc` and `x86_64-pc-windows-msvc`.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=logicontrol_ffb.def");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let Ok(manifest_dir) = env::var("CARGO_MANIFEST_DIR") else {
        println!("cargo:warning=CARGO_MANIFEST_DIR is not set; the COM exports may be decorated");
        return;
    };
    let def = PathBuf::from(manifest_dir).join("logicontrol_ffb.def");
    println!("cargo:rustc-cdylib-link-arg=/DEF:{}", def.display());
}
