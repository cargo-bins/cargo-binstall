use std::{mem, path::Path};

use binstalk::helpers::remote::{Mirror, MirrorError};
use binstalk_manifests::binstall_settings::{self, SettingsMirror};
use binstalk_types::SecretString;
use miette::Result;
use tracing::warn;

use crate::args::Args;

pub(crate) type Settings = binstall_settings::Settings<FileMirror>;

/// A [`Mirror`] of the settings' `[mirrors]`.
#[derive(Clone, Debug)]
pub(crate) struct FileMirror(Mirror);

impl SettingsMirror for FileMirror {
    type Error = MirrorError;

    fn parse(from: &str, to: SecretString) -> Result<Self, Self::Error> {
        Mirror::parse(from, &to).map(Self)
    }

    fn entry(&self) -> (&str, &str) {
        let to = self
            .0
            .to_with_credentials()
            .map_or(self.0.to().as_str(), |to| to.as_str());
        (self.0.from().as_str(), to)
    }
}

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

/// `settings` with what `args` overrides.
pub(crate) fn merge_args(mut settings: Settings, args: &Args) -> Settings {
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
    if !settings.telemetry.consent_asked {
        settings.telemetry.enabled = false;
    }
    settings
}

/// The mirrors of `--mirror` or `BINSTALL_MIRRORS`, which replace those of
/// the settings.
pub(crate) fn mirrors(settings: &mut Settings, args: &Args) -> Vec<Mirror> {
    // Taken out so that nothing reads it as the mirrors in use.
    let table = mem::take(&mut settings.mirrors);
    if !args.mirrors.is_empty() {
        return args.mirrors.clone();
    }
    table.into_iter().map(|mirror| mirror.0).collect()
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
        let mut settings = Settings::load_from_path(&path).unwrap();
        let args = Args::try_parse_from(["cargo-binstall", "ripgrep"]).unwrap();
        let parsed = mirrors(&mut settings, &args);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].has_credentials());

        // Rejected with the line of the table, and without the credentials.
        fs::write(
            &path,
            "[mirrors]\n\"https://github.com/\" = \"https://user:p%40ss@m.example.com/?q\"\n",
        )
        .unwrap();
        let err = Settings::load_from_path(&path).unwrap_err().to_string();
        assert!(err.contains("on line 1"), "{err}");
        assert!(err.contains("without query or fragment"), "{err}");
        assert!(!err.contains("p%40ss"), "{err}");
    }
}
