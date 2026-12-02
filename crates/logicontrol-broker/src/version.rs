// SPDX-License-Identifier: GPL-3.0-or-later

//! Version and build identification.

use logicontrol_protocol::ipc::hello::{BUILD_ID, BuildId};

/// The workspace version this binary was built from.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The build ID baked in at compile time from `LOGICONTROL_BUILD_ID` (a
/// 40-digit git commit, printed in lower case); `None` for a development
/// build or a value that is not a valid build ID.
pub fn build_id() -> Option<String> {
    BUILD_ID.map(|id| id.to_string())
}

/// `<version> (<build id or "dev">)`, as shown after the product name by `--version`.
pub fn version_string() -> String {
    format_version(VERSION, BUILD_ID)
}

fn format_version(version: &str, build: Option<BuildId>) -> String {
    match build {
        Some(build) => format!("{version} ({build})"),
        None => format!("{version} (dev)"),
    }
}

/// `LogiControl Broker <version> (<build>)`.
pub fn product_line() -> String {
    format!("LogiControl Broker {}", version_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_names_the_build_or_dev() {
        assert_eq!(format_version("1.2.3", None), "1.2.3 (dev)");
        let id = "0123456789ABCDEF0123456789abcdef01234567";
        assert_eq!(
            format_version("1.2.3", BuildId::parse(id)),
            "1.2.3 (0123456789abcdef0123456789abcdef01234567)"
        );
        // Anything that is not a 40-digit commit is no build ID at all.
        assert_eq!(BuildId::parse("  "), None);
        assert_eq!(BuildId::parse(" abc "), None);
        assert!(product_line().starts_with("LogiControl Broker "));
        assert!(product_line().contains(VERSION));
    }
}
