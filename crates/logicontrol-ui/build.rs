// SPDX-License-Identifier: GPL-3.0-or-later

//! Compiles the Slint interface with the Fluent style.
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
}
