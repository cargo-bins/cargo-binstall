use std::{ffi::OsStr, fmt, iter, mem::DropGuard, path::Path, sync::Arc, time::Duration};

use binstalk_types::{
    bins::Bins,
    crate_info::{CrateInfo, CrateSource, Installed},
    fetcher::Found,
    redact_url,
};
use command_group::{AsyncCommandGroup, AsyncGroupChild};
use compact_str::CompactString;
use either::Either;
use futures_util::TryFutureExt;
use itertools::Itertools;
use jobslot::{CommandExt as _, JobserverConfig};
use semver::Version;
use tokio::process::Command;
use tracing::{debug, error, info, warn};
#[cfg(feature = "git")]
use url::Url;

#[cfg(feature = "git")]
use crate::ops::{CargoTomlFetchOverride, GitReference};
use crate::{
    errors::{Exit, IoResultExt, Result, ResultExt, bail, crate_context, message},
    ops::{InstallRoot, Options},
};

pub struct ResolutionFetch {
    /// The package found, already downloaded and extracted.
    pub(super) found: Box<dyn Found>,
    /// The target it was found for.
    pub(super) target: String,
    pub(super) new_version: Version,
    /// Publish time (RFC 3339) from the registry index, if known
    pub(super) pubtime: Option<CompactString>,
    pub(super) name: CompactString,
    pub(super) version_req: CompactString,
    pub(super) bins: Box<dyn Bins>,
    /// The names of all bins of the crate and their aliases, without `.exe`, also of those
    /// that are not in `bins`: not asked for, or optional and not in the package.
    pub(super) all_names: Vec<CompactString>,
    pub(super) source: CrateSource,
}

pub struct ResolutionSource {
    pub(super) name: CompactString,
    pub(super) version: CompactString,
    /// Publish time (RFC 3339) from the registry index, if known
    pub(super) pubtime: Option<CompactString>,
}

pub enum Resolution {
    Fetch(Box<ResolutionFetch>),
    InstallFromSource(ResolutionSource),
    AlreadyUpToDate,
}

impl ResolutionFetch {
    /// `root` is made from the [`Options`] it was resolved with.
    pub fn install(self, root: InstallRoot<'_>) -> Result<Installed> {
        let crate_name = self.name.clone();
        self.install_inner(root)
            .map_err(|err| crate_context(err, crate_name))
    }

    fn install_inner(
        self,
        InstallRoot { opts, install_dir }: InstallRoot<'_>,
    ) -> Result<Installed> {
        // Not cancelled halfway through a crate: some of its bins would be new and some
        // old, which no record has.
        let fs = &*opts.fs.uncancellable().or_raise_io()?;
        let install_dir = &*install_dir.uncancellable().or_raise_io()?;
        let overwrite = opts.force || !opts.no_track;

        info!("Installing binaries...");
        self.bins
            .install(fs, install_dir, overwrite)
            .or_raise_err(Exit::BinFile)?;

        Ok(Installed {
            info: CrateInfo {
                name: self.name,
                version_req: self.version_req,
                current_version: self.new_version,
                source: self.source,
                target: self.target.into(),
                bins: self.bins.names(),
                pkg_url_hint: self.found.pkg_url_hint(),
            },
            all_names: self.all_names,
        })
    }

    pub fn print(&self, opts: &Options) {
        let found = &self.found;
        let name = &self.name;
        let new_version = &self.new_version;
        let target = &self.target;
        let released = self
            .pubtime
            .as_deref()
            .map(|pubtime| format!(", released {}", release_date(pubtime)))
            .unwrap_or_default();

        debug!(
            "Found a binary install source: {} ({target})",
            found.source_name(),
        );

        warn!(
            "The package {name} v{new_version} ({target}{released}) has been downloaded from {}{}",
            if found.is_third_party() {
                "third-party source "
            } else {
                ""
            },
            found.source_name()
        );

        let path = opts.path_env.as_deref();
        self.bins
            .log_preview(&*opts.fs, path, opts.pathext_env.as_deref());
    }
}

impl ResolutionSource {
    pub fn install(self, opts: Arc<Options>) -> impl Future<Output = Result<()>> {
        let crate_name = self.name.clone();
        self.install_inner(opts)
            .map_err(|err| crate_context(err, crate_name))
    }

    async fn install_inner(self, opts: Arc<Options>) -> Result<()> {
        let cargo_install = opts
            .cargo_install
            .as_ref()
            .ok_or(Exit::NoFallbackToCargoInstall)?;

        let target = if let Some(targets) = opts.desired_targets.get_initialized() {
            Some(targets.first().ok_or(Exit::NoViableTargets)?)
        } else {
            None
        };

        if cargo_install.has_overriden_install_path {
            bail!(Exit::CargoInstallDoesNotSupportInstallPath);
        }

        let name = &self.name;
        let version = &self.version;

        let mut cmd = Command::new(&cargo_install.cargo);

        cmd.arg("install").arg(name).kill_on_drop(true);

        // Do not leak tokens to build scripts via environment variables, nor
        // the mirrors' passwords, which `cargo` has no use for.
        cmd.env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("BINSTALL_MIRRORS");

        match &opts.cargo_toml_fetch_override {
            // No `--version`: the reference decides what is built, and the
            // version may differ from the one in the repository, see
            // `PackageInfo::resolve`.
            #[cfg(feature = "git")]
            Some(CargoTomlFetchOverride::Git(git_url, reference)) => {
                apply_git_selection(&mut cmd, git_url, reference)
            }
            _ => {
                cmd.arg("--version").arg(version);
                apply_registry_selection(
                    &mut cmd,
                    cargo_install.registry.as_deref(),
                    cargo_install.index.as_deref(),
                    opts.registry.min_publish_age(),
                );
            }
        }

        if let Some(target) = target {
            cmd.arg("--target").arg(target);
        }

        if cargo_install.quiet {
            cmd.arg("--quiet");
        }

        if opts.force {
            cmd.arg("--force");
        }

        if cargo_install.locked {
            cmd.arg("--locked");
        }

        cmd.arg("--root").arg(&cargo_install.root);

        if opts.no_track {
            cmd.arg("--no-track");
        }

        if let Some(bins) = &opts.bins {
            for bin in bins {
                cmd.arg("--bin").arg(bin);
            }
        }

        if let Some(features) = &cargo_install.features {
            for feature in features {
                cmd.arg("--features").arg(feature);
            }
        }

        if cargo_install.no_default_features {
            cmd.arg("--no-default-features");
        }

        if cargo_install.all_features {
            cmd.arg("--all-features");
        }

        debug!("Running `{}`", format_cmd(&cmd));

        if !opts.dry_run {
            // Held until the child has exited or been killed.
            let (jobserver, _token) = cargo_install.jobserver_client.acquire().await?;
            let child = cmd
                .configure_jobserver(jobserver, &JobserverConfig::new())
                .group_spawn()
                .or_raise_io()?;

            debug!("Spawned command pid={:?}", child.id());

            let mut child = kill_group_on_drop(child);
            let status = child.wait().await;
            // The group has exited (or waiting failed), do not kill anything
            // left behind, such as `sccache` servers on Windows (which stay in
            // the job object).
            DropGuard::dismiss(child);
            let status = status.or_raise_io()?;
            if status.success() {
                info!("Cargo finished successfully");
                Ok(())
            } else {
                error!("Cargo errored! {status:?}");
                Err(Exit::SubProcess.with(message!(
                    "subprocess {} errored with {status}",
                    format_cmd(&cmd)
                )))
            }
        } else {
            info!("Dry-run: running `{}`", format_cmd(&cmd));
            Ok(())
        }
    }

    pub fn print(&self) {
        let released = self
            .pubtime
            .as_deref()
            .map(|pubtime| format!(" (released {})", release_date(pubtime)))
            .unwrap_or_default();

        warn!(
            "The package {} v{}{released} will be installed from source (with cargo)",
            self.name, self.version
        )
    }
}

/// An RFC 3339 timestamp starts with a fixed-width `YYYY-MM-DD` date.
fn release_date(pubtime: &str) -> &str {
    pubtime.get(..10).unwrap_or(pubtime)
}

/// Kills the whole process group (unix) / job object (windows) of
/// `cargo install` if it is dropped, e.g. when the install task is
/// cancelled on Ctrl-C/SIGTERM.
///
/// `cargo` runs in its own process group, so it does not receive the
/// terminal's SIGINT, and tokio's `kill_on_drop` only kills `cargo` itself,
/// leaving `rustc`/build scripts running.
fn kill_group_on_drop(
    child: AsyncGroupChild,
) -> DropGuard<AsyncGroupChild, impl FnOnce(AsyncGroupChild)> {
    DropGuard::new(child, |mut child| {
        if let Err(err) = child.start_kill() {
            warn!("Failed to kill `cargo install` process group: {err}");
        }
    })
}

fn apply_registry_selection(
    cmd: &mut Command,
    registry: Option<&str>,
    index: Option<&str>,
    min_publish_age: Option<Duration>,
) {
    if let Some(registry) = registry {
        cmd.arg("--registry").arg(registry);
    } else if let Some(index) = index {
        cmd.arg("--index").arg(index);
    }

    // Forward `--min-publish-age`, overriding any per-registry config of the
    // selected registry. cargo 1.100 `cargo install` ignores it, this is for
    // when cargo starts honoring it.
    if let Some(min_publish_age) = min_publish_age {
        let key = match (registry, index) {
            (Some(registry), _) => format!("registries.{registry}.min-publish-age"),
            (None, Some(_)) => "registry.global-min-publish-age".to_owned(),
            (None, None) => "registries.crates-io.min-publish-age".to_owned(),
        };
        let value = match min_publish_age.as_secs() {
            0 => "0".to_owned(),
            secs => format!("{secs} seconds"),
        };
        cmd.arg("--config").arg(format!("{key}=\"{value}\""));
    }
}

/// Make `cargo install` build the crate from the repository `--git` points
/// to, instead of the crate with the same name in the registry.
///
/// The url is passed on with its password, if it has one: `format_cmd` hides
/// it when the command is printed.
#[cfg(feature = "git")]
fn apply_git_selection(cmd: &mut Command, git_url: &Url, reference: &GitReference) {
    cmd.arg("--git").arg(git_url.as_str());

    let (flag, value) = match reference {
        GitReference::DefaultBranch => return,
        GitReference::Branch(branch) => ("--branch", branch),
        GitReference::Tag(tag) => ("--tag", tag),
        GitReference::Rev(rev) => ("--rev", rev),
    };
    cmd.arg(flag).arg(value);
}

fn format_cmd(cmd: &Command) -> impl fmt::Display + '_ {
    let cmd = cmd.as_std();

    let program = Either::Left(Path::new(cmd.get_program()).display());

    // Only the url after `--index` or `--git` may hold a token.
    let program_args = iter::once(OsStr::new(""))
        .chain(cmd.get_args())
        .zip(cmd.get_args())
        .map(|(prev, arg)| {
            let arg = arg.to_string_lossy();
            Either::Right(if prev == "--index" || prev == "--git" {
                Either::Left(redact_url(arg))
            } else {
                Either::Right(arg)
            })
        });

    iter::once(program).chain(program_args).format(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_registry_selection_uses_registry_name() {
        let mut cmd = Command::new("cargo");

        apply_registry_selection(&mut cmd, Some("private-test"), None, None);

        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--registry", "private-test"]);
    }

    #[test]
    fn test_format_cmd_redacts_index_credentials() {
        let mut cmd = Command::new("cargo");
        cmd.arg("install").arg("a");

        apply_registry_selection(
            &mut cmd,
            None,
            Some("sparse+https://user:secret-token@registry.example.com/index/"),
            None,
        );

        assert_eq!(
            format_cmd(&cmd).to_string(),
            "cargo install a --index sparse+https://<redacted>@registry.example.com/index/"
        );

        // Other args are not urls, and are kept as they are.
        let mut cmd = Command::new("cargo");
        cmd.args([
            "install",
            "a",
            "--tag",
            "a@1.2.3",
            "--root",
            "C:\\me@corp\\x?y",
        ]);
        assert_eq!(
            format_cmd(&cmd).to_string(),
            "cargo install a --tag a@1.2.3 --root C:\\me@corp\\x?y"
        );
    }

    #[test]
    fn test_apply_registry_selection_uses_index_when_registry_name_missing() {
        let mut cmd = Command::new("cargo");

        apply_registry_selection(
            &mut cmd,
            None,
            Some("sparse+https://registry.example.com/index/"),
            None,
        );

        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            ["--index", "sparse+https://registry.example.com/index/"]
        );
    }

    #[cfg(feature = "git")]
    #[test]
    fn test_apply_git_selection() {
        let url = "https://github.com/cargo-bins/cargo-binstall";

        for (reference, expected) in [
            (GitReference::DefaultBranch, &[][..]),
            (GitReference::Branch("main".into()), &["--branch", "main"]),
            (GitReference::Tag("v1.0.0".into()), &["--tag", "v1.0.0"]),
            (GitReference::Rev("abc123".into()), &["--rev", "abc123"]),
        ] {
            let mut cmd = Command::new("cargo");
            apply_git_selection(&mut cmd, &url.parse().unwrap(), &reference);

            let args: Vec<_> = cmd
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            assert_eq!(args, [&["--git", url], expected].concat(), "{reference:?}");
        }
    }

    #[cfg(feature = "git")]
    #[test]
    fn test_apply_git_selection_keeps_password_but_hides_it_in_logs() {
        let mut cmd = Command::new("cargo");
        cmd.arg("install").arg("a");
        apply_git_selection(
            &mut cmd,
            &"https://user:secret-token@example.com/o/r".parse().unwrap(),
            &GitReference::DefaultBranch,
        );

        let args: Vec<_> = cmd.as_std().get_args().collect();
        assert_eq!(
            args,
            [
                "install",
                "a",
                "--git",
                "https://user:secret-token@example.com/o/r"
            ]
        );
        assert_eq!(
            format_cmd(&cmd).to_string(),
            "cargo install a --git https://<redacted>@example.com/o/r"
        );
    }

    #[test]
    fn test_apply_registry_selection_forwards_min_publish_age() {
        let args = |registry, index, min_publish_age| {
            let mut cmd = Command::new("cargo");
            apply_registry_selection(&mut cmd, registry, index, min_publish_age);
            cmd.as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let week = Some(Duration::from_secs(7 * 24 * 60 * 60));

        assert_eq!(
            args(Some("private-test"), None, week),
            [
                "--registry",
                "private-test",
                "--config",
                "registries.private-test.min-publish-age=\"604800 seconds\"",
            ]
        );
        assert_eq!(
            args(
                None,
                Some("sparse+https://registry.example.com/index/"),
                week
            ),
            [
                "--index",
                "sparse+https://registry.example.com/index/",
                "--config",
                "registry.global-min-publish-age=\"604800 seconds\"",
            ]
        );
        assert_eq!(
            args(None, None, Some(Duration::ZERO)),
            ["--config", "registries.crates-io.min-publish-age=\"0\""]
        );
        assert!(args(None, None, None).is_empty());
    }
}
