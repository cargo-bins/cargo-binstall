use std::borrow::Cow;

use binstalk_types::cargo_toml_binstall::{CfgOption, TargetTriple};

/// The value of the key `key` of templates, if it is one about the target.
pub(crate) fn target_value<'a>(triple: &'a TargetTriple, key: &str) -> Option<Cow<'a, str>> {
    match key {
        // Intentional: `target-family` in the template refers to the OS,
        // not to the `rustc` target family.
        "target-family" => Some(triple.os.into_str()),
        // `rustc`-style OS name, e.g. `macos` rather than `darwin`.
        "os-name" => Some(CfgOption::Os(triple.os).value()),
        "target-arch" => Some(triple.arch.into_str()),
        "target-libc" => Some(triple.env.into_str()),
        "target-vendor" => Some(Cow::Borrowed(triple.vendor.as_str())),

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_os_name_macos() {
        let triple: TargetTriple = "aarch64-apple-darwin".parse().unwrap();
        assert_eq!(target_value(&triple, "os-name").as_deref(), Some("macos"));
    }

    #[test]
    fn test_os_name_linux() {
        let triple: TargetTriple = "x86_64-unknown-linux-gnu".parse().unwrap();
        assert_eq!(target_value(&triple, "os-name").as_deref(), Some("linux"));
    }

    #[test]
    fn test_os_name_windows() {
        let triple: TargetTriple = "x86_64-pc-windows-msvc".parse().unwrap();
        assert_eq!(target_value(&triple, "os-name").as_deref(), Some("windows"));
    }

    #[test]
    fn test_target_arch_arm64ec() {
        let triple: TargetTriple = "arm64ec-pc-windows-msvc".parse().unwrap();
        assert_eq!(
            target_value(&triple, "target-arch").as_deref(),
            Some("arm64ec")
        );
        assert_eq!(target_value(&triple, "os-name").as_deref(), Some("windows"));
        assert_eq!(
            target_value(&triple, "target-libc").as_deref(),
            Some("msvc")
        );
    }

    #[test]
    fn test_existing_keys_unchanged() {
        let triple: TargetTriple = "x86_64-unknown-linux-gnu".parse().unwrap();
        assert_eq!(
            target_value(&triple, "target-arch").as_deref(),
            Some("x86_64")
        );
        assert_eq!(target_value(&triple, "target-libc").as_deref(), Some("gnu"));
        assert_eq!(target_value(&triple, "unknown-key"), None);
    }
}
