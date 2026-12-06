use std::{mem, path::Path};

use binstalk::helpers::remote::Mirror;
use binstalk_manifests::binstall_settings::Settings;
use miette::{IntoDiagnostic, Result, WrapErr};
use tracing::warn;

use crate::args::Args;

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
pub(crate) fn mirrors(settings: &mut Settings, args: &Args) -> Result<Vec<Mirror>> {
    // Taken out so that nothing reads it as the mirrors in use.
    let table = mem::take(&mut settings.mirrors);
    if !args.mirrors.is_empty() {
        return Ok(args.mirrors.clone());
    }
    table
        .iter()
        .map(|(from, to)| Mirror::parse(from, to))
        .collect::<Result<_, _>>()
        .into_diagnostic()
        .wrap_err("Invalid `[mirrors]` in the settings file")
}

#[cfg(test)]
mod test {
    use binstalk_types::SecretString;
    use clap::Parser;

    use super::*;

    #[test]
    fn mirrors_from_settings() {
        let mut settings = Settings::default();
        settings.mirrors.insert(
            "https://github.com/".into(),
            SecretString::from_string("https://user:p%40ss@artifactory.example.com/github/".into()),
        );
        let args = Args::try_parse_from(["cargo-binstall", "ripgrep"]).unwrap();
        let parsed = mirrors(&mut settings.clone(), &args).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].has_credentials());

        settings
            .mirrors
            .insert("github.com".into(), SecretString::from_string("x".into()));
        let err = format!("{:?}", mirrors(&mut settings, &args).unwrap_err());
        assert!(err.contains("Invalid `[mirrors]`"), "{err}");
    }
}
