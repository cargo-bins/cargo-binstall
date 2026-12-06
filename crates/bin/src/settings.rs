use std::{mem, path::Path};

use binstalk::helpers::remote::Mirror;
use binstalk_manifests::binstall_settings;
use miette::Result;
use tracing::warn;

use crate::args::Args;

pub(crate) type Settings = binstall_settings::Settings<Mirror>;

/// The settings at `path`, or the defaults if they can't be loaded and
/// `error_if_inaccessible` is false.
pub(crate) fn load(error_if_inaccessible: bool, path: &Path) -> Result<Settings> {
    let settings = Settings::load_from_path(path);
    if error_if_inaccessible {
        Ok(settings?)
    } else {
        Ok(settings
            .inspect_err(|err| warn!("{err}"))
            .unwrap_or_default())
    }
}

/// `settings` with what `args` overrides. The mirrors of `--mirror` or
/// `BINSTALL_MIRRORS` are taken out of `args`, and replace those of the
/// settings.
pub(crate) fn merge_args(mut settings: Settings, args: &mut Args) -> Settings {
    if let Some(path) = &args.install_path {
        settings.install_path = Some(path.clone());
    }
    if args.no_confirm {
        settings.confirm = false;
    }
    if args.disable_telemetry {
        settings.telemetry.enabled = false;
    }
    if args.no_track {
        settings.track_installs = false;
    }
    if args.continue_on_failure {
        settings.continue_on_failure = true;
    }
    if let Some(targets) = &args.targets {
        settings.targets = Some(targets.clone());
    }
    if !args.strategies.is_empty() {
        settings.strategies = args.strategies.iter().map(|strategy| strategy.0).collect();
    }
    if !args.mirrors.is_empty() {
        settings.mirrors = mem::take(&mut args.mirrors);
    }
    if !settings.telemetry.consent_asked {
        settings.telemetry.enabled = false;
    }
    settings
}

#[cfg(test)]
mod test {
    use std::fs;

    use clap::Parser;

    use super::*;

    #[test]
    fn mirrors_from_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("binstall.toml");
        fs::write(
            &path,
            "[mirrors]\n\"https://github.com/\" = \"https://user:p%40ss@artifactory.example.com/github/\"\n",
        )
        .unwrap();
        let settings = Settings::load_from_path(&path).unwrap();
        let mut args = Args::try_parse_from(["cargo-binstall", "ripgrep"]).unwrap();
        let settings = merge_args(settings, &mut args);
        assert_eq!(settings.mirrors.len(), 1);
        assert!(settings.mirrors[0].has_credentials());

        // Replaced by `--mirror`.
        let mut args = Args::try_parse_from([
            "cargo-binstall",
            "--mirror",
            "https://github.com/=https://other.example.com/",
            "ripgrep",
        ])
        .unwrap();
        let settings = merge_args(settings, &mut args);
        assert_eq!(settings.mirrors.len(), 1);
        assert!(!settings.mirrors[0].has_credentials());
        assert!(args.mirrors.is_empty());

        // Rejected with the entry's line, and without the credentials.
        fs::write(
            &path,
            "[mirrors]\n\"https://a.example.com/\" = \"https://m.example.com/a/\"\n\
             \"https://github.com/\" = \"https://user:p%40ss@m.example.com/?q\"\n",
        )
        .unwrap();
        let err = Settings::load_from_path(&path).unwrap_err().to_string();
        assert!(err.contains("on line 3"), "{err}");
        assert!(err.contains("without query or fragment"), "{err}");
        assert!(!err.contains("p%40ss"), "{err}");
    }
}
