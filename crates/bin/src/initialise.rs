use std::{
    env::{self, var_os},
    path::PathBuf,
};

use binstalk::errors::{Result, bail, message};
use binstalk::fs::NativeFs;
use binstalk_manifests::cargo_config::Config as CargoConfig;
use home::cargo_home;
use tracing::debug;

use crate::{args::Args, settings::Settings, ui::TimeInPrompts};

pub(crate) struct Init {
    pub(crate) cargo_config: CargoConfig,
    pub(crate) cargo_home: Option<PathBuf>,
    pub(crate) settings: Settings,
    pub(crate) cargo_root: PathBuf,
    pub(crate) install_path: PathBuf,
    /// The directory of the manifests, `None` if installs aren't tracked.
    pub(crate) manifests_root: Option<PathBuf>,
}

/// Creates nothing but the settings file, and not even that for a dry run or
/// `--list`.
pub(crate) fn initialise(
    fs: &NativeFs,
    args: &mut Args,
    time_in_prompts: &TimeInPrompts,
) -> Result<Init> {
    let (cargo_config, cargo_home) = if let Ok(home) = cargo_home() {
        (
            Some(CargoConfig::load_from_path(fs, home.join("config.toml"))?),
            Some(home),
        )
    } else {
        (None, None)
    };

    let (cargo_root, is_cargo_root_overridden) = if let Some(p) = &args.root {
        debug!(path=?p, "install root from --root");
        (p.into(), true)
    } else if let Some(p) = var_os("CARGO_INSTALL_ROOT").map(PathBuf::from) {
        debug!(path=?p, "install root from CARGO_INSTALL_ROOT");
        (p, true)
    } else if let Some(p) = cargo_config
        .as_ref()
        .and_then(|config| config.install.as_ref())
        .and_then(|install| install.root.clone())
    {
        debug!(path=?p, "install root from cargo config");
        (p, false)
    } else if let Some(p) = &cargo_home {
        debug!(path=?p, "install root from cargo home");
        (p.into(), false)
    } else if let Some(p) = executable_dir() {
        debug!(path=?p, "install root from executable dir");
        (p, false)
    } else {
        bail!(message!(
            "No install root found, provide one with --root or CARGO_INSTALL_ROOT"
        ));
    };

    let (cargo_root, cargo_config) = if let Some(config) = cargo_config {
        (cargo_root, config)
    } else {
        let config = CargoConfig::load_from_path(fs, cargo_root.join("config.toml"))?;
        (
            match config
                .install
                .as_ref()
                .and_then(|install| install.root.as_ref())
            {
                Some(root) if !is_cargo_root_overridden => root.clone(),
                _ => cargo_root,
            },
            config,
        )
    };

    let settings = crate::settings::load(
        fs,
        args,
        cargo_home.as_ref().unwrap_or(&cargo_root),
        time_in_prompts,
    )?;

    let (install_path, custom_install_path) = if let Some(p) = &settings.install_path {
        debug!(path=?p, "install path from --install-path or settings");
        (p.into(), true)
    } else if cargo_home.is_some() {
        let p = cargo_root.join("bin");
        debug!(path=?p, "install path from cargo root");
        (p, false)
    } else if let Some(p) = executable_dir() {
        debug!(path=?p, "install path from executable dir");
        (p, true)
    } else {
        bail!(message!(
            "Could not determine installation path. Provide one with --install-path"
        ));
    };

    let manifests_root =
        (settings.track_installs && !custom_install_path).then(|| cargo_root.clone());

    Ok(Init {
        cargo_config,
        cargo_home,
        settings,
        cargo_root,
        install_path,
        manifests_root,
    })
}

/// Same as `dirs::executable_dir()`: `$XDG_BIN_HOME` (if absolute) or
/// `$HOME/.local/bin` on unix-likes, `None` on Windows, macOS, iOS and wasm32.
fn executable_dir() -> Option<PathBuf> {
    if cfg!(any(
        windows,
        target_os = "macos",
        target_os = "ios",
        target_arch = "wasm32"
    )) {
        return None;
    }

    var_os("XDG_BIN_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".local/bin")))
}

#[cfg(test)]
mod test {
    use std::fs;

    use clap::Parser;

    use super::*;

    #[test]
    fn install_path_precedence() {
        let home = tempfile::TempDir::new().unwrap();
        // SAFETY: nextest runs each test in its own process.
        unsafe {
            env::set_var("CARGO_HOME", home.path());
            env::set_var("CARGO_INSTALL_ROOT", "from-env");
        }
        fs::write(
            home.path().join("binstall.toml"),
            "install_path = 'from-settings'",
        )
        .unwrap();

        let check = |args: &[&str], install_path: &str, manifests_root: Option<&str>| {
            let mut args = Args::try_parse_from(
                ["cargo-binstall", "--disable-telemetry", "ripgrep"]
                    .iter()
                    .chain(args),
            )
            .unwrap();
            let init =
                initialise(&NativeFs::default(), &mut args, &TimeInPrompts::default()).unwrap();
            assert_eq!(init.install_path, PathBuf::from(install_path));
            assert_eq!(init.manifests_root, manifests_root.map(PathBuf::from));
        };
        check(&[], "from-settings", None);
        check(&["--root", "root"], "root/bin", Some("root"));
        check(&["--root", "root", "--no-track"], "root/bin", None);
        check(&["--root", "root", "--install-path", "path"], "path", None);
    }
}
