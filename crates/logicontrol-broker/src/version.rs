// SPDX-License-Identifier: GPL-3.0-or-later

//! Version and build identification.

/// The workspace version this binary was built from.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The build ID baked in at compile time from `LOGICONTROL_BUILD_ID`, if any.
pub fn build_id() -> Option<&'static str> {
    normalize_build_id(option_env!("LOGICONTROL_BUILD_ID"))
}

fn normalize_build_id(raw: Option<&'static str>) -> Option<&'static str> {
    raw.map(str::trim).filter(|id| !id.is_empty())
}

/// `<version> (<build id or "dev">)`, as shown after the product name by `--version`.
pub fn version_string() -> String {
    format_version(VERSION, build_id())
}

fn format_version(version: &str, build: Option<&str>) -> String {
    format!("{version} ({})", build.unwrap_or("dev"))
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
        assert_eq!(format_version("1.2.3", Some("abc")), "1.2.3 (abc)");
        assert_eq!(normalize_build_id(Some("  ")), None);
        assert_eq!(normalize_build_id(Some(" abc ")), Some("abc"));
        assert!(product_line().starts_with("LogiControl Broker "));
        assert!(product_line().contains(VERSION));
    }
}
