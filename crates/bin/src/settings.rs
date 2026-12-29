use std::{borrow::Cow, path::Path};

use binstalk::errors::{FrameExt, OptionExt, Result, ResultExt};
use binstalk::fs::NativeFs;
use binstalk_downloader::remote::{Mirror, MirrorError};
use binstalk_manifests::binstall_settings;
use tracing::{info, warn};

use crate::{
    args::Args,
    ui::{TimeInPrompts, confirm_sync},
};

pub(crate) type Settings = binstall_settings::Settings<Mirror>;

/// The settings at `--settings`, else `binstall.toml` in `dir` or the
/// defaults if it can't be loaded, with what `args` overrides.
///
/// Asks for the telemetry consent on the first run, saving the answer to
/// the file. `--mirror` and `BINSTALL_MIRRORS` are taken out of `args` and
/// parsed before that, so an invalid one fails without asking first. A dry
/// run neither asks nor creates the file, and nor does `--list`.
pub(crate) fn load(
    fs: &NativeFs,
    args: &mut Args,
    dir: &Path,
    time_in_prompts: &TimeInPrompts,
) -> Result<Settings> {
    let mirrors = args
        .mirrors
        .drain(..)
        .map(|mirror| mirror.parse())
        .collect::<Result<Vec<_>, MirrorError>>()
        .or_raise_simple_msg("invalid `--mirror` or `BINSTALL_MIRRORS`")?;

    let path = args
        .settings
        .as_deref()
        .map(Cow::Borrowed)
        .unwrap_or_else(|| Cow::Owned(dir.join("binstall.toml")));
    let write_dir = fs.write_dir(path.parent().unwrap_or(&path));

    let load = || Settings::load_from_path(fs, &path);
    let settings = load().and_then(|settings| match settings {
        None if !args.dry_run && !args.list => {
            Settings::create(&write_dir, &path)?;
            // Such as if it is a symlink to nowhere.
            load()?.ok_or_raise_msg(format_args!(
                "cannot create settings file {}",
                path.display()
            ))
        }
        settings => Ok(settings.unwrap_or_default()),
    });
    let mut settings = if args.settings.is_some() {
        settings?
    } else {
        settings
            .inspect_err(|err| warn!("{}", err.display_chain()))
            .unwrap_or_default()
    };

    #[allow(clippy::print_literal)]
    if !args.dry_run
        && !args.self_install
        && !args.list
        && !args.prune
        && !args.disable_telemetry
        && !args.no_confirm
        && !settings.telemetry.consent_asked
    {
        info!(url=?binstalk_fetchers::QUICKINSTALL_STATS_URL, "the current QuickInstall statistics endpoint");
        eprintln!(
            "\n{}\n{}\n{}\n{}",
            "Binstall would like to collect install statistics for the QuickInstall project",
            "to help inform which packages should be included in its index in the future.",
            "If you agree, please type 'yes'. If you disagree, telemetry will not be sent.",
            "You can change this at any time by editing the binstall settings file.",
        );
        settings.telemetry_consent(confirm_sync(
            "Opt in to telemetry? yes/[no] ",
            false,
            time_in_prompts,
        ));
        settings
            .save_to_path(&write_dir, &path)
            .or_raise_simple_msg("Saving the settings failed.")?;
        info!(path=?path, "Settings saved");
    }

    if let Some(path) = &args.install_path {
        settings.install_path = Some(path.clone());
    } else if args.root.is_some() {
        // Installs to its `bin` directory, whatever the settings file says.
        settings.install_path = None;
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
    if !mirrors.is_empty() {
        settings.mirrors = mirrors;
    }
    if !settings.telemetry.consent_asked {
        settings.telemetry.enabled = false;
    }
    Ok(settings)
}

#[cfg(test)]
mod test {
    use std::fs;

    use clap::Parser;

    use super::*;

    #[test]
    fn mirrors_from_settings() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("binstall.toml");
        fs::write(
            &path,
            "[mirrors]\n\"https://github.com/\" = \"https://user:p%40ss@artifactory.example.com/github/\"\n",
        )
        .unwrap();
        let load = |args: &[&str]| {
            let mut args = Args::try_parse_from(
                ["cargo-binstall", "--disable-telemetry"]
                    .iter()
                    .chain(args)
                    .chain(&["ripgrep"]),
            )
            .unwrap();
            let settings = super::load(
                &NativeFs::default(),
                &mut args,
                dir.path(),
                &TimeInPrompts::default(),
            );
            assert!(args.mirrors.is_empty());
            settings
        };
        let settings = load(&[]).unwrap();
        assert_eq!(settings.mirrors.len(), 1);
        assert!(settings.mirrors[0].has_credentials());

        // Replaced by `--mirror`.
        let settings =
            load(&["--mirror", "https://github.com/=https://other.example.com/"]).unwrap();
        assert_eq!(settings.mirrors.len(), 1);
        assert!(!settings.mirrors[0].has_credentials());

        // An invalid `--mirror` names the url, without the credentials.
        let err = load(&[
            "--mirror",
            "https://github.com/=https://u:secret-p@m.example.com/?q",
        ])
        .unwrap_err()
        .display_chain()
        .to_string();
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
        let err = Settings::load_from_path(&NativeFs::default(), &path)
            .unwrap_err()
            .display_chain()
            .to_string();
        assert!(err.contains("on line 3"), "{err}");
        assert!(err.contains("without query or fragment"), "{err}");
        assert!(!err.contains("p%40ss"), "{err}");
    }
}
