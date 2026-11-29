// SPDX-License-Identifier: GPL-3.0-or-later

//! Compiles the Slint interface with the Fluent style and links the Windows
//! resources (icon, application manifest, version information) into the
//! executable.
//!
//! Debug builds (which include `cargo test`) also emit element debug info,
//! which the `i-slint-backend-testing` ElementHandle API requires to find
//! elements by accessible label. Release builds omit it.

fn main() {
    let debug_build = std::env::var("PROFILE").is_ok_and(|p| p == "debug");
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_debug_info(debug_build);
    if let Err(error) = slint_build::compile_with_config("ui/app.slint", config) {
        panic!("failed to compile ui/app.slint: {error}");
    }
    println!("cargo:rerun-if-env-changed=PROFILE");

    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
        compile_resources();
    }
}

/// Links `resources/logicontrol-ui.rc` into the binaries only (not into test
/// executables), with the crate version as `VERSION_*` macros.
fn compile_resources() {
    let part = |name: &str| std::env::var(name).unwrap_or_else(|_| "0".to_owned());
    let (major, minor, patch) = (
        part("CARGO_PKG_VERSION_MAJOR"),
        part("CARGO_PKG_VERSION_MINOR"),
        part("CARGO_PKG_VERSION_PATCH"),
    );
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let macros = [
        format!("VERSION_MAJOR={major}"),
        format!("VERSION_MINOR={minor}"),
        format!("VERSION_PATCH={patch}"),
        format!("VERSION_STRING=\"{version}\""),
    ];
    for file in [
        "resources/logicontrol-ui.rc",
        "resources/logicontrol-ui.manifest",
        "resources/LogiControl.ico",
    ] {
        println!("cargo:rerun-if-changed={file}");
    }
    if let Err(error) =
        embed_resource::compile("resources/logicontrol-ui.rc", &macros).manifest_required()
    {
        panic!("failed to compile the Windows resources: {error}");
    }
}
