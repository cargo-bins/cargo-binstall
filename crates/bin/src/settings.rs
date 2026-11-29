use std::path::Path;

use binstalk::helpers::remote::{Mirror, MirrorError};
use binstalk_manifests::binstall_settings;
use miette::{Result, miette};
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

/// The mirrors of `--mirror` or `BINSTALL_MIRRORS`, taken out of `args`.
pub(crate) fn take_mirrors(args: &mut Args) -> Result<Option<Vec<Mirror>>> {
    if args.mirrors.is_empty() {
        return Ok(None);
    }
    args.mirrors
        .drain(..)
        .map(|mirror| mirror.parse())
        .collect::<Result<_, MirrorError>>()
        .map(Some)
        .map_err(|err| miette!("invalid `--mirror` or `BINSTALL_MIRRORS`: {err}"))
}

/// `settings` with what `args` overrides, and `mirrors`, from
/// [`take_mirrors`], replacing those of the settings.
pub(crate) fn merge_args(
    mut settings: Settings,
    args: &Args,
    mirrors: Option<Vec<Mirror>>,
) -> Settings {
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
    if let Some(mirrors) = mirrors {
        settings.mirrors = mirrors;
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
        let dir = binstalk_types::TempDir::new().unwrap();
        let path = dir.path().join("binstall.toml");
        fs::write(
            &path,
            "[mirrors]\n\"https://github.com/\" = \"https://user:p%40ss@artifactory.example.com/github/\"\n",
        )
        .unwrap();
        let settings = Settings::load_from_path(&path).unwrap();
        let mut args = Args::try_parse_from(["cargo-binstall", "ripgrep"]).unwrap();
        let mirrors = take_mirrors(&mut args).unwrap();
        let settings = merge_args(settings, &args, mirrors);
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
        let mirrors = take_mirrors(&mut args).unwrap();
        let settings = merge_args(settings, &args, mirrors);
        assert_eq!(settings.mirrors.len(), 1);
        assert!(!settings.mirrors[0].has_credentials());
        assert!(args.mirrors.is_empty());

        // An invalid `--mirror` names the url, without the credentials.
        let mut args = Args::try_parse_from([
            "cargo-binstall",
            "--mirror",
            "https://github.com/=https://u:secret-p@m.example.com/?q",
            "ripgrep",
        ])
        .unwrap();
        let err = take_mirrors(&mut args).unwrap_err().to_string();
        assert!(
            err.contains("invalid `--mirror` or `BINSTALL_MIRRORS`: `https://<redacted>@m.example.com/?<redacted>` must be an http(s) url"),
            "{err}"
        );
        assert!(!err.contains("secret-p"), "{err}");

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
