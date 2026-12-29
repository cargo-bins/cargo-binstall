use std::{borrow::Cow, env, mem, num::NonZeroI32, path::Path, sync::Arc, time::Duration};

use binstalk::{
    errors::{
        Exit, Exn, FrameExt, IoResultExt, JoinResultExt, Result, ResultExt, crate_errors, message,
    },
    fs::{NativeFs, NativeWriteDir},
    get_desired_targets,
    helpers::{jobserver_client::LazyJobserverClient, tasks::AutoAbortJoinHandle},
    ops::{
        self, CargoTomlFetchOverride, InstallRoot, Options,
        resolve::{CrateName, Resolution, ResolutionFetch, VersionReqExt},
    },
};
use binstalk_bins::BinFinder;
use binstalk_fetchers::{FetchContext, GhCrateMeta, QuickInstall, SignaturePolicy};
use binstalk_git_repo_api::gh_api_client::LazyGhApiClient;
use binstalk_manifests::{
    cargo_config::Jobs,
    cargo_toml_binstall::{PkgOverride, Strategy, TargetTriple},
    crate_info::PkgUrlHint,
    crates_manifests::{InstalledCrates, Manifests},
    old_bins::{Installed, remove_old_bins},
};
use binstalk_types::{fetcher::Fetcher, fs::WriteDir};
use compact_str::CompactString;
use log::LevelFilter;
use semver::{Version, VersionReq};
use tokio::task::block_in_place;
use tracing::{debug, info, warn};

use crate::{
    args::Args,
    gh_token, git_credentials, http_client,
    initialise::Init,
    registry_auth::{get_registry_env_var, resolve_registry_auth},
    ui::{TimeInPrompts, confirm},
};

pub fn install_crates(
    fs: NativeFs,
    mut args: Args,
    cli_overrides: PkgOverride,
    jobserver_client: LazyJobserverClient,
    time_in_prompts: TimeInPrompts,
) -> Result<Option<AutoAbortJoinHandle<Result<()>>>> {
    let Init {
        cargo_config,
        cargo_home,
        settings,
        cargo_root,
        install_path,
        manifests_root,
    } = crate::initialise::initialise(&fs, &mut args, &time_in_prompts)?;
    if args.no_symlinks {
        warn!("`--no-symlinks` is deprecated, use `--no-versioned` instead");
    }
    let cargo_home = cargo_home.as_deref().unwrap_or(&cargo_root);

    // Only locks the manifests while reading them: resolving can take a while
    // (GitHub API, timeouts, ...), and concurrent `cargo-binstall` processes
    // (e.g. spawned by cargo-update) shouldn't queue behind each other. They
    // are opened, and locked, again right before installing.
    let installed = manifests_root
        .as_deref()
        .map(|root| InstalledCrates::load(&fs, root))
        .transpose()?;

    // Remove installed crates
    let crate_names: Vec<_> = filter_out_installed_crates(
        mem::take(&mut args.crate_names),
        args.force,
        installed.as_ref(),
        args.version_req.take(),
        args.bin.as_deref().unwrap_or_default(),
    )
    .collect();

    if crate_names.is_empty() {
        debug!("Nothing to do");
        return Ok(None);
    }

    // Before any request, so that a typo is reported right away.
    for target in settings.targets.iter().flatten() {
        target.parse::<TargetTriple>().map_err(|err| {
            Exit::TargetTripleParse
                .with(message!("Failed to parse target triple `{target}`: {err}"))
        })?;
    }

    if !args.dry_run {
        // Before downloading anything, so that it fails early.
        for dir in [&cargo_root, &install_path] {
            fs.write_dir(dir).create_dir_all(dir).or_raise_io()?;
        }
    }
    let manifests_dir = manifests_root.map(|root| fs.write_dir(root));
    let install_dir = fs.write_dir(&install_path);

    // Launch target detection
    let desired_targets = get_desired_targets(settings.targets);

    // `None` is the number of CPUs, as with Cargo's `default`.
    let jobs = non_empty_env("CARGO_BUILD_JOBS")
        .and_then(|jobs| jobs.parse().ok())
        .or_else(|| match cargo_config.build.as_ref()?.jobs {
            Some(Jobs::Number(jobs)) => NonZeroI32::new(jobs),
            _ => None,
        });

    let registry_name = args.registry.clone().or_else(|| {
        cargo_config
            .registry
            .as_ref()
            .and_then(|registry| registry.default.clone())
    });

    let client = Arc::new(http_client::new(
        &fs,
        &args,
        &cargo_config,
        settings.mirrors,
        cargo_home,
        registry_name.as_deref(),
    )?);

    let gh_api_client = args
        .github_token
        .map(|token| token.0)
        .or_else(|| {
            if args.no_discover_github_token {
                None
            } else {
                git_credentials::try_from_home(&fs)
            }
        })
        .map(|token| LazyGhApiClient::new(client.clone(), Some(token)))
        .unwrap_or_else(|| {
            if args.no_discover_github_token {
                LazyGhApiClient::new(client.clone(), None)
            } else {
                LazyGhApiClient::with_get_gh_token_future(client.clone(), async {
                    match gh_token::get().await {
                        Ok(token) => Some(token),
                        Err(err) => {
                            debug!(
                                ?err,
                                "Failed to get a token from `gh auth token` or `git credential fill`"
                            );
                            None
                        }
                    }
                })
            }
        });
    let gh_api_client = Arc::new(gh_api_client);

    let cargo_home_dir = Arc::new(fs.write_dir(cargo_home));
    let (resolved_registry, cargo_install_registry, cargo_install_index) = {
        if let Some(index) = args.index.clone() {
            let resolved_registry = binstalk::registry::ResolvedRegistry::new(
                index.with_cargo_home(cargo_home_dir),
                None,
            );
            let cargo_install_index = resolved_registry.cargo_install_index_arg().into();

            (resolved_registry, None, Some(cargo_install_index))
        } else {
            let registry = if let Some(registry_name) = registry_name.as_deref() {
                let index = get_registry_env_var(registry_name, "INDEX");

                let index = index
                    .as_deref()
                    .or_else(|| cargo_config.get_registry_index(registry_name));

                if let Some(index) = index {
                    index
                        .parse::<binstalk::registry::Registry>()
                        .or_raise_err(Exit::RegistryParse)?
                } else if registry_name.eq_ignore_ascii_case("crates-io") {
                    Default::default()
                } else {
                    return Err(Exit::UnknownRegistryName.with(message!(
                        "Unknown registry name {registry_name}, env `CARGO_REGISTRIES_{registry_name}_INDEX` nor is it in .cargo/config.toml"
                    )));
                }
            } else {
                Default::default()
            };

            // Only for a named registry, as before: a global
            // `cargo:token-from-stdout` would otherwise run for crates.io too,
            // whose token is never sent.
            let registry_auth = registry_name.as_deref().and_then(|registry_name| {
                resolve_registry_auth(
                    &fs,
                    &cargo_config,
                    cargo_home,
                    Some(registry_name),
                    &registry,
                )
            });

            (
                binstalk::registry::ResolvedRegistry::new(
                    registry.with_cargo_home(cargo_home_dir),
                    registry_auth,
                ),
                registry_name.filter(|name| !name.eq_ignore_ascii_case("crates-io")),
                None,
            )
        }
    };
    let resolved_registry = match args.min_publish_age {
        Some(min_publish_age) => resolved_registry.with_min_publish_age(min_publish_age),
        None => resolved_registry,
    };

    // For downloads etc., cleaned up via RAII. Made as late as possible, as Ctrl-C
    // leaves it there before it is handled, which starts once this function returns.
    let temp_dir = fs
        .create_temp_dir(
            "cargo-binstall",
            &temp_dir_parent(&cargo_root, args.dry_run),
            args.no_cleanup,
        )
        .or_raise_io()
        .or_raise_simple_msg("Creating a temporary directory failed.")?;
    let bin_finder = BinFinder {
        install_path,
        versioned: args.versioned,
    };
    let fetch_context = FetchContext::new(Arc::new(temp_dir));
    #[cfg(feature = "sigstore-signing")]
    let fetch_context = match sigstore_cache_dir() {
        Some(dir) => {
            fetch_context.with_sigstore_cache(Arc::new(fs.clone()), Arc::new(fs.write_dir(dir)))
        }
        None => fetch_context,
    };
    let fetch_context = Arc::new(fetch_context);

    let signature_policy = if args.only_signed {
        SignaturePolicy::Require
    } else if args.skip_signatures {
        SignaturePolicy::Ignore
    } else {
        SignaturePolicy::IfPresent
    };
    let mut fetchers = Vec::<Arc<dyn Fetcher>>::new();
    let mut cargo_install_fallback = false;
    for strategy in settings.strategies {
        match strategy {
            Strategy::CrateMetaData => fetchers.push(Arc::new(GhCrateMeta::new(
                client.clone(),
                gh_api_client.clone(),
                fetch_context.clone(),
                signature_policy,
            ))),
            Strategy::QuickInstall => fetchers.push(Arc::new(QuickInstall::new(
                client.clone(),
                gh_api_client.clone(),
                fetch_context.clone(),
                signature_policy,
                settings.telemetry.enabled,
            ))),
            Strategy::Compile => cargo_install_fallback = true,
        }
    }

    // Create binstall_opts
    let binstall_opts = Arc::new(Options {
        fs: Arc::new(fs),

        dry_run: args.dry_run,
        force: args.force,
        quiet: args.log_level == Some(LevelFilter::Off),
        locked: args.locked,
        no_track: !settings.track_installs,

        #[cfg(feature = "git")]
        cargo_toml_fetch_override: match (args.manifest_path, args.git) {
            (Some(manifest_path), None) => Some(CargoTomlFetchOverride::Path(manifest_path)),
            (None, Some(git_url)) => {
                use binstalk::ops::GitReference;

                let reference = match (args.branch, args.tag, args.rev) {
                    (Some(branch), None, None) => GitReference::Branch(branch),
                    (None, Some(tag), None) => GitReference::Tag(tag),
                    (None, None, Some(rev)) => GitReference::Rev(rev),
                    (None, None, None) => GitReference::DefaultBranch,
                    _ => unreachable!("--branch, --tag and --rev conflict with each other"),
                };
                Some(CargoTomlFetchOverride::Git(git_url, reference))
            }
            (None, None) => None,
            _ => unreachable!("manifest_path and git cannot be specified at the same time"),
        },

        #[cfg(not(feature = "git"))]
        cargo_toml_fetch_override: args.manifest_path.map(CargoTomlFetchOverride::Path),
        cli_overrides,
        binstall_version: binstall_version(),

        desired_targets,
        fetchers,
        find_bins: Arc::new(bin_finder),
        cargo_install_fallback,
        bins: args.bin,
        features: args.features,
        no_default_features: args.no_default_features,
        all_features: args.all_features,

        has_overriden_install_path: args.install_path.is_some(),
        cargo_root: Some(cargo_root),
        cargo_install_registry,
        cargo_install_index,

        cargo: env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
        path_env: env::var_os("PATH"),
        pathext_env: env::var("PATHEXT").ok(),

        client,
        jobserver_client: jobserver_client.with_jobs(jobs),
        registry: resolved_registry,

        maximum_resolution_timeout: Duration::from_secs(
            args.maximum_resolution_timeout.get().into(),
        ),
    });

    // Destruct args before any async function to reduce size of the future
    let dry_run = args.dry_run;
    let no_confirm = !settings.confirm;
    let continue_on_failure = settings.continue_on_failure;

    // Resolve crates
    let tasks = crate_names
        .into_iter()
        .map(|res| {
            res.map(|(crate_name, current_version, pkg_url_hint)| {
                AutoAbortJoinHandle::spawn(ops::resolve::resolve(
                    binstall_opts.clone(),
                    crate_name,
                    current_version,
                    pkg_url_hint,
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(Some(AutoAbortJoinHandle::spawn(async move {
        // Collect results
        let mut resolution_fetches = Vec::new();
        let mut resolution_sources = Vec::new();
        let mut errors = Vec::new();

        for task in tasks {
            match task.await.or_raise_join().flatten() {
                Ok(Resolution::AlreadyUpToDate) => {}
                Ok(Resolution::Fetch(fetch)) => {
                    fetch.print(&binstall_opts);
                    resolution_fetches.push(fetch)
                }
                Ok(Resolution::InstallFromSource(source)) => {
                    source.print();
                    resolution_sources.push(source)
                }
                Err(err) if continue_on_failure => errors.push(err),
                Err(err) => return Err(err),
            }
        }

        if resolution_fetches.is_empty() && resolution_sources.is_empty() {
            return if let Some(err) = crate_errors(errors) {
                Err(err)
            } else {
                debug!("Nothing to do");
                Ok(())
            };
        }

        // Confirm
        if !dry_run
            && !no_confirm
            && let Err(abort_err) = confirm(&time_in_prompts).await
        {
            errors.push(abort_err);
            return Err(crate_errors(errors).expect("errors is not empty"));
        }

        // Not kept while crates are built from source, also if none of the
        // packages is installed. Building may run installed programs, which fails
        // while their files are still open for writing (`ETXTBSY`).
        block_in_place(|| fetch_context.clear_packages());

        if let Err(err) = do_install_fetches(
            resolution_fetches,
            manifests_dir.as_ref(),
            &binstall_opts,
            &install_dir,
            continue_on_failure,
            &mut errors,
        ) {
            errors.push(err);
        }
        if !errors.is_empty() && !continue_on_failure {
            return Err(crate_errors(errors).expect("errors is not empty"));
        }

        let tasks: Vec<_> = resolution_sources
            .into_iter()
            .map(|source| AutoAbortJoinHandle::spawn(source.install(binstall_opts.clone())))
            .collect();

        for task in tasks {
            match task.await.or_raise_join().flatten() {
                Err(err) if continue_on_failure => errors.push(err),
                res => res?,
            }
        }

        crate_errors(errors).map_or(Ok(()), Err)
    })))
}

pub(crate) fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

type PkgUrlHintForTarget = (CompactString, PkgUrlHint);

/// Return vec of (crate_name, current_version, pkg_url_hint)
///
/// Installs a crate as with `force` if it is installed without some of the `requested_bins`.
fn filter_out_installed_crates<'a>(
    crate_names: Vec<CrateName>,
    force: bool,
    installed: Option<&'a InstalledCrates>,
    version_req: Option<VersionReq>,
    requested_bins: &'a [CompactString],
) -> impl Iterator<
    Item = Result<(
        CrateName,
        Option<semver::Version>,
        Option<PkgUrlHintForTarget>,
    )>,
> + 'a {
    CrateName::dedup(crate_names)
    .filter_map(move |mut crate_name| {
        let name = &crate_name.name;

        let curr_version = installed.and_then(|installed| installed.version(name));
        let force =
            force || installed.is_some_and(|installed| !installed.has_bins(name, requested_bins));

        match (crate_name.version_req.is_some(), version_req.is_some()) {
            (false, true) => crate_name.version_req = version_req.clone(),
            (true, true) => return Some(Err(Exn::from(Exit::SuperfluousVersionOption))),
            _ => (),
        };

        match (
            force,
            curr_version,
            &crate_name.version_req,
        ) {
            (false, Some(curr_version), Some(version_req))
                if version_req.is_latest_compatible(curr_version) =>
            {
                debug!("Bailing out early because we can assume wanted is already installed from metafile");
                info!("{name} v{curr_version} is already installed, use --force to override");
                None
            }

            // The installed version satisfies the version req, but a newer
            // one might too.
            (false, Some(curr_version), req)
                if req.as_ref().is_none_or(|r| r.matches(curr_version)) =>
            {
                let pkg_url_hint = pkg_url_hint(installed, name);
                Some(Ok((crate_name, Some(curr_version.clone()), pkg_url_hint)))
            }

            _ => {
                let pkg_url_hint = pkg_url_hint(installed, name);
                Some(Ok((crate_name, None, pkg_url_hint)))
            }
        }
    })
}

/// How binstall found the installed version, to try first when updating.
fn pkg_url_hint(installed: Option<&InstalledCrates>, name: &str) -> Option<PkgUrlHintForTarget> {
    let record = installed?.binstall_record(name)?;
    Some((record.target.clone(), record.pkg_url_hint.clone()?))
}

#[allow(clippy::vec_box)]
fn do_install_fetches(
    resolution_fetches: Vec<Box<ResolutionFetch>>,
    manifests_dir: Option<&NativeWriteDir>,
    binstall_opts: &Options,
    install_dir: &dyn WriteDir,
    continue_on_failure: bool,
    errors: &mut Vec<Exn>,
) -> Result<()> {
    if resolution_fetches.is_empty() {
        return Ok(());
    }

    let Some(install_root) = InstallRoot::new(binstall_opts, install_dir) else {
        info!("Dry-run: Not proceeding to install fetched binaries");
        return Ok(());
    };

    block_in_place(|| {
        // Hold the manifest locks while replacing binaries and recording them.
        let manifests = open_manifests(manifests_dir)?;
        // Ctrl-C only stops before the next crate, and waits for the manifests.
        let _uncancellable = binstall_opts.fs.uncancellable().or_raise_io()?;

        // Once cancelled, the old files of the crates installed before that would look gone.
        let fs = &*binstall_opts.fs.uncancellable().or_raise_io()?;
        let uncancellable_dir = &*install_dir.uncancellable().or_raise_io()?;

        let mut installed = Vec::with_capacity(resolution_fetches.len());
        for mut fetch in resolution_fetches {
            let all_names = mem::take(&mut fetch.all_names);
            match fetch.install(install_root) {
                Ok(info) => installed.push(Installed { info, all_names }),
                Err(err) => {
                    errors.push(err);
                    if !continue_on_failure {
                        break;
                    }
                }
            }
        }

        // Also after a failure: the crates before it are installed.
        if let Some(manifests) = manifests {
            remove_old_bins(fs, uncancellable_dir, &manifests, &mut installed);
            let crate_infos = installed.into_iter().map(|krate| krate.info).collect();
            manifests.update(crate_infos).inspect_err(|err| {
                // After Ctrl-C the error is returned to nobody.
                if binstall_opts.fs.uncancellable().is_err() {
                    warn!(
                        "Failed to record what is installed: {}",
                        err.display_chain()
                    );
                }
            })?;
        }
        Ok(())
    })
}

/// Where the temporary directory for downloads is created.
///
/// Put all binaries to a temporary directory under `cargo_root` first, catching
/// some failure modes (e.g., out of space) before touching the existing
/// binaries. A dry run leaves `cargo_root` alone.
fn temp_dir_parent(cargo_root: &Path, dry_run: bool) -> Cow<'_, Path> {
    if dry_run {
        Cow::Owned(env::temp_dir())
    } else {
        Cow::Borrowed(cargo_root)
    }
}

/// Where the trusted roots of Sigstore are cached, unless the user has no home directory.
#[cfg(feature = "sigstore-signing")]
fn sigstore_cache_dir() -> Option<std::path::PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "cargo-binstall")?;
    Some(dirs.cache_dir().join("sigstore-tuf"))
}

pub(crate) fn open_manifests(manifests_dir: Option<&NativeWriteDir>) -> Result<Option<Manifests>> {
    manifests_dir
        .map(|dir| Manifests::open_exclusive(dir))
        .transpose()
}

pub(crate) fn binstall_version() -> Version {
    Version::new(
        env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap(),
        env!("CARGO_PKG_VERSION_MINOR").parse().unwrap(),
        env!("CARGO_PKG_VERSION_PATCH").parse().unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn installed_version_is_kept_if_it_satisfies_the_version_req() {
        let root = tempfile::TempDir::new().unwrap();
        fs::write(
            root.path().join(".crates.toml"),
            r#"[v1]
"foo 1.1.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["foo", "bar.exe"]
"#,
        )
        .unwrap();
        let installed_crates = InstalledCrates::load(&NativeFs::default(), root.path()).unwrap();

        let curr_version_with_bins = |name: &str, force, bins: &[CompactString]| {
            filter_out_installed_crates(
                vec![name.parse().unwrap()],
                force,
                Some(&installed_crates),
                None,
                bins,
            )
            .next()
            .map(|res| res.unwrap().1)
        };
        let curr_version = |name: &str, force| curr_version_with_bins(name, force, &[]);
        let installed = Some(semver::Version::new(1, 1, 0));

        // The newest version these accept is not known yet: resolving it
        // decides whether there is anything to install.
        assert_eq!(curr_version("foo", false), Some(installed.clone()));
        assert_eq!(curr_version("foo@^1", false), Some(installed.clone()));
        assert_eq!(curr_version("foo@>=1.0.0", false), Some(installed));

        // Nothing newer than the installed version can match.
        assert_eq!(curr_version("foo@1.1.0", false), None);
        assert_eq!(curr_version("foo@<=1.1.0", false), None);

        // Installed, but not what is asked for.
        assert_eq!(curr_version("foo@^2", false), Some(None));
        assert_eq!(curr_version("foo@1.0.0", false), Some(None));
        assert_eq!(curr_version("foo@^1", true), Some(None));

        // `--bin` with bins that are installed, and one that isn't.
        let bins = ["foo", "bar", "baz"].map(CompactString::from);
        assert_eq!(curr_version_with_bins("foo@1.1.0", false, &bins[..2]), None);
        assert_eq!(
            curr_version_with_bins("foo@1.1.0", false, &bins),
            Some(None)
        );
    }
}
