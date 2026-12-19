use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use atomic_file_install::atomic_install;
use binstalk::{
    TARGET,
    errors::{
        Exit, Exn, FrameExt, IoResultExt, JoinResultExt, Result, ResultExt, bail, crate_errors,
        message,
    },
    fetchers::{FetchContext, Fetcher, GhCrateMeta, QuickInstall, SignaturePolicy},
    get_desired_targets,
    helpers::{
        jobserver_client::LazyJobserverClient,
        lazy_gh_api_client::LazyGhApiClient,
        remote::{Certificate, Client, UnpackLimit},
        tasks::AutoAbortJoinHandle,
    },
    ops::{
        self, CargoTomlFetchOverride, Options, Resolver,
        resolve::{CrateName, Resolution, ResolutionFetch, VersionReqExt},
    },
};
use binstalk_manifests::{
    cargo_toml_binstall::{PkgOverride, Strategy},
    crate_info::{CrateInfo, CrateSource, PkgUrlHint},
    crates_manifests::Manifests,
};
use binstalk_types::TempDir;
use compact_str::{CompactString, format_compact};
use file_format::FileFormat;
use itertools::{Itertools, repeat_n};
use log::LevelFilter;
use semver::{Version, VersionReq};
use terminal_size::{Width, terminal_size};
use tokio::task::block_in_place;
use tracing::{debug, info, warn};

use crate::{
    args::Args,
    gh_token, git_credentials,
    initialise::Init,
    mirror_credentials,
    registry_auth::{get_registry_env_var, resolve_registry_auth},
    ui::{TimeInPrompts, confirm},
};

pub fn install_crates(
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
        manifests,
        temp_dir,
    } = crate::initialise::initialise(&mut args, &time_in_prompts)?;
    let cargo_home = cargo_home.as_deref().unwrap_or(&cargo_root);

    let mut cargo_install_fallback = false;
    let resolvers: Vec<_> = settings
        .strategies
        .into_iter()
        .filter_map(|strategy| match strategy {
            Strategy::CrateMetaData => Some(GhCrateMeta::new as Resolver),
            Strategy::QuickInstall => Some(QuickInstall::new as Resolver),
            Strategy::Compile => {
                cargo_install_fallback = true;
                None
            }
        })
        .collect();

    // Remove installed crates
    let crate_names: Vec<_> = filter_out_installed_crates(
        args.crate_names,
        args.force,
        manifests.as_ref(),
        args.version_req,
    )
    .collect();

    // Release the manifest locks while resolving, which can take a while
    // (GitHub API, timeouts, ...), so that concurrent `cargo-binstall`
    // processes (e.g. spawned by cargo-update) don't queue behind each other.
    // The manifests are opened, and locked, again right before installing.
    let manifests_root = manifests.map(|_| cargo_root.clone());

    if crate_names.is_empty() {
        debug!("Nothing to do");
        return Ok(None);
    }

    // Launch target detection
    let desired_targets = get_desired_targets(settings.targets);

    // Initialize reqwest client
    let rate_limit = args.rate_limit;

    let mut http = cargo_config.http.clone();

    let mut client_builder = Client::default_builder(
        concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
        args.min_tls_version.map(|v| v.into()),
        args.allow_insecure_http,
        args.dns.into(),
        &mut read_root_certs(
            args.root_certificates,
            http.as_mut().and_then(|http| http.cainfo.take()),
        ),
    );

    // As in Cargo, `CARGO_HTTP_PROXY` and then `http.proxy` take precedence
    // over the proxy environment variables reqwest reads otherwise.
    if let Some(proxy) = env::var("CARGO_HTTP_PROXY")
        .ok()
        .filter(|proxy| !proxy.is_empty())
        .map(CompactString::from)
        .or_else(|| http.as_mut().and_then(|http| http.proxy.take()))
        .filter(|proxy| !proxy.is_empty())
    {
        debug!("Using the proxy from Cargo's http.proxy");
        client_builder = client_builder
            .cargo_http_proxy(&proxy)
            .or_raise_err(Exit::Fetch)?;
    }

    // As in Cargo: `--http-timeout`/`CARGO_HTTP_TIMEOUT`, then `http.timeout`,
    // 30s by default. 0 turns it off.
    let timeout = args
        .http_timeout
        .or(http.as_ref().and_then(|http| http.timeout))
        .unwrap_or(30);
    if timeout != 0 {
        let timeout = Duration::from_secs(timeout);
        client_builder =
            client_builder.map(|builder| builder.connect_timeout(timeout).read_timeout(timeout));
    }

    let registry_name = args.registry.clone().or_else(|| {
        cargo_config
            .registry
            .as_ref()
            .and_then(|registry| registry.default.clone())
    });

    let client = Client::from_builder(
        client_builder
            .mirrors(mirror_credentials::fill(
                settings.mirrors,
                &cargo_config,
                cargo_home,
                registry_name.as_deref(),
            ))
            .unpack_limit(UnpackLimit::new(args.max_unpack_size)),
        rate_limit.duration,
        rate_limit.request_count,
    )
    .or_raise_err(Exit::Fetch)?;

    let gh_api_client = args
        .github_token
        .map(|token| token.0)
        .or_else(|| {
            if args.no_discover_github_token {
                None
            } else {
                git_credentials::try_from_home()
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

    let (resolved_registry, cargo_install_registry, cargo_install_index) = {
        if let Some(index) = args.index.clone() {
            let resolved_registry =
                binstalk::registry::ResolvedRegistry::new(index.with_cargo_home(cargo_home), None);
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
                resolve_registry_auth(&cargo_config, cargo_home, Some(registry_name), &registry)
            });

            (
                binstalk::registry::ResolvedRegistry::new(
                    registry.with_cargo_home(cargo_home),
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

    // Create binstall_opts
    let binstall_opts = Arc::new(Options {
        no_symlinks: args.no_symlinks,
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
        resolvers,
        cargo_install_fallback,
        bins: args.bin.map(|mut bins| {
            bins.sort_unstable();
            bins
        }),
        features: args.features,
        no_default_features: args.no_default_features,
        all_features: args.all_features,

        temp_dir: temp_dir.path().to_owned(),
        install_path,
        has_overriden_install_path: args.install_path.is_some(),
        cargo_root: Some(cargo_root),
        cargo_install_registry,
        cargo_install_index,

        client,
        gh_api_client,
        jobserver_client,
        registry: resolved_registry,

        signature_policy: if args.only_signed {
            SignaturePolicy::Require
        } else if args.skip_signatures {
            SignaturePolicy::Ignore
        } else {
            SignaturePolicy::IfPresent
        },
        disable_telemetry: !settings.telemetry.enabled,

        maximum_resolution_timeout: Duration::from_secs(
            args.maximum_resolution_timeout.get().into(),
        ),

        fetch_context: Arc::new(
            FetchContext::default()
                .keep_extracted(args.no_cleanup)
                .temp_dir(&temp_dir),
        ),
    });

    // Destruct args before any async function to reduce size of the future
    let dry_run = args.dry_run;
    let no_confirm = !settings.confirm;
    let no_cleanup = args.no_cleanup;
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

    Ok(Some(if continue_on_failure {
        AutoAbortJoinHandle::spawn(async move {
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
                    Err(err) => errors.push(err),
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

            let manifest_update_res = do_install_fetches_continue_on_failure(
                resolution_fetches,
                manifests_root.as_deref(),
                &binstall_opts,
                dry_run,
                temp_dir,
                no_cleanup,
                &mut errors,
            );

            let tasks: Vec<_> = resolution_sources
                .into_iter()
                .map(|source| AutoAbortJoinHandle::spawn(source.install(binstall_opts.clone())))
                .collect();

            for task in tasks {
                match task.await.or_raise_join().flatten() {
                    Ok(_) => (),
                    Err(err) => errors.push(err),
                }
            }

            if let Err(err) = manifest_update_res {
                errors.push(err);
            }
            crate_errors(errors).map_or(Ok(()), Err)
        })
    } else {
        AutoAbortJoinHandle::spawn(async move {
            // Collect results
            let mut resolution_fetches = Vec::new();
            let mut resolution_sources = Vec::new();

            for task in tasks {
                match task.await.or_raise_join()?? {
                    Resolution::AlreadyUpToDate => {}
                    Resolution::Fetch(fetch) => {
                        fetch.print(&binstall_opts);
                        resolution_fetches.push(fetch)
                    }
                    Resolution::InstallFromSource(source) => {
                        source.print();
                        resolution_sources.push(source)
                    }
                }
            }

            if resolution_fetches.is_empty() && resolution_sources.is_empty() {
                debug!("Nothing to do");
                return Ok(());
            }

            // Confirm
            if !dry_run && !no_confirm {
                confirm(&time_in_prompts).await?;
            }

            do_install_fetches(
                resolution_fetches,
                manifests_root.as_deref(),
                &binstall_opts,
                dry_run,
                temp_dir,
                no_cleanup,
            )?;

            let tasks: Vec<_> = resolution_sources
                .into_iter()
                .map(|source| AutoAbortJoinHandle::spawn(source.install(binstall_opts.clone())))
                .collect();

            for task in tasks {
                task.await.or_raise_join()??;
            }

            Ok(())
        })
    }))
}

fn do_read_root_cert(path: &Path) -> Result<Option<Certificate>> {
    use std::io::{Read, Seek};

    let mut file = fs::File::open(path).or_raise_io()?;
    let file_format = FileFormat::from_reader(&mut file).or_raise_io()?;

    let open_cert = match file_format {
        FileFormat::PemCertificate => Certificate::from_pem,
        FileFormat::DerCertificate => Certificate::from_der,
        _ => {
            warn!(
                "Unable to load {}: Expected pem or der certificate but found {file_format}",
                path.display()
            );

            return Ok(None);
        }
    };

    // Move file back to its head
    file.rewind().or_raise_io()?;

    let mut buffer = Vec::with_capacity(200);
    file.read_to_end(&mut buffer).or_raise_io()?;

    open_cert(&buffer).or_raise_err(Exit::Fetch).map(Some)
}

fn read_root_certs(
    root_certificate_paths: Vec<PathBuf>,
    config_cainfo: Option<PathBuf>,
) -> impl Iterator<Item = Certificate> {
    root_certificate_paths
        .into_iter()
        .chain(config_cainfo)
        .filter_map(|path| match do_read_root_cert(&path) {
            Ok(optional_cert) => optional_cert,
            Err(err) => {
                warn!(
                    "Failed to load root certificate at {}: {}",
                    path.display(),
                    err.display_chain()
                );
                None
            }
        })
}

type PkgUrlHintForTarget = (CompactString, PkgUrlHint);

/// Return vec of (crate_name, current_version, pkg_url_hint)
fn filter_out_installed_crates<'a>(
    crate_names: Vec<CrateName>,
    force: bool,
    manifests: Option<&'a Manifests>,
    version_req: Option<VersionReq>,
) -> impl Iterator<
    Item = Result<(
        CrateName,
        Option<semver::Version>,
        Option<PkgUrlHintForTarget>,
    )>,
> + 'a {
    let installed_crates = manifests.map(|m| m.installed_crates());

    CrateName::dedup(crate_names)
    .filter_map(move |mut crate_name| {
        let name = &crate_name.name;

        let curr_version = installed_crates
            // Since crate_name is deduped, every entry of installed_crates
            // can be visited at most once.
            //
            // So here we take ownership of the version stored to avoid cloning.
            .and_then(|crates| crates.get(name));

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
                let pkg_url_hint = pkg_url_hint(manifests, name);
                Some(Ok((crate_name, Some(curr_version.clone()), pkg_url_hint)))
            }

            _ => {
                let pkg_url_hint = pkg_url_hint(manifests, name);
                Some(Ok((crate_name, None, pkg_url_hint)))
            }
        }
    })
}

/// How binstall found the installed version, to try first when updating.
fn pkg_url_hint(manifests: Option<&Manifests>, name: &str) -> Option<PkgUrlHintForTarget> {
    let record = manifests?.binstall_record(name)?;
    Some((record.target.clone(), record.pkg_url_hint.clone()?))
}

#[allow(clippy::vec_box)]
fn do_install_fetches(
    resolution_fetches: Vec<Box<ResolutionFetch>>,
    manifests_root: Option<&Path>,
    binstall_opts: &Options,
    dry_run: bool,
    temp_dir: TempDir,
    no_cleanup: bool,
) -> Result<()> {
    if resolution_fetches.is_empty() {
        return Ok(());
    }

    if dry_run {
        info!("Dry-run: Not proceeding to install fetched binaries");
        return Ok(());
    }

    block_in_place(|| {
        // Hold the manifest locks while replacing binaries and recording them.
        let manifests = open_manifests(manifests_root)?;

        let metadata_vec = resolution_fetches
            .into_iter()
            .map(|fetch| fetch.install(binstall_opts))
            .collect::<Result<Vec<_>>>()?;

        update_manifest(manifests, temp_dir, no_cleanup, metadata_vec)
    })
}

#[allow(clippy::vec_box)]
fn do_install_fetches_continue_on_failure(
    resolution_fetches: Vec<Box<ResolutionFetch>>,
    manifests_root: Option<&Path>,
    binstall_opts: &Options,
    dry_run: bool,
    temp_dir: TempDir,
    no_cleanup: bool,
    errors: &mut Vec<Exn>,
) -> Result<()> {
    if resolution_fetches.is_empty() {
        return Ok(());
    }

    if dry_run {
        info!("Dry-run: Not proceeding to install fetched binaries");
        return Ok(());
    }

    block_in_place(|| {
        // Hold the manifest locks while replacing binaries and recording them.
        let manifests = open_manifests(manifests_root)?;

        let metadata_vec = resolution_fetches
            .into_iter()
            .filter_map(|fetch| match fetch.install(binstall_opts) {
                Ok(crate_info) => Some(crate_info),
                Err(err) => {
                    errors.push(err);
                    None
                }
            })
            .collect::<Vec<_>>();

        update_manifest(manifests, temp_dir, no_cleanup, metadata_vec)
    })
}

fn open_manifests(manifests_root: Option<&Path>) -> Result<Option<Manifests>> {
    manifests_root.map(Manifests::open_exclusive).transpose()
}

fn update_manifest(
    manifests: Option<Manifests>,
    temp_dir: TempDir,
    no_cleanup: bool,
    metadata_vec: Vec<CrateInfo>,
) -> Result<()> {
    if let Some(manifests) = manifests {
        manifests.update(metadata_vec)?;
    }

    if no_cleanup {
        // Consume temp_dir without removing it from fs.
        let _ = temp_dir.keep();
    } else {
        temp_dir.close().unwrap_or_else(|err| {
            warn!("Failed to clean up some resources: {err}");
        });
    }

    Ok(())
}

pub fn self_install(mut args: Args) -> Result<()> {
    let Init {
        install_path,
        manifests,
        ..
    } = crate::initialise::initialise(&mut args, &TimeInPrompts::default())?;

    let mut dest = install_path.join("cargo-binstall");
    if cfg!(windows) {
        assert!(dest.set_extension("exe"));
    }

    let current_exe = env::current_exe().or_raise_io()?;
    atomic_install(&current_exe, &dest).or_raise_io()?;

    if let Some(manifests) = manifests {
        manifests.update(vec![CrateInfo {
            name: CompactString::const_new("cargo-binstall"),
            version_req: CompactString::const_new("*"),
            current_version: binstall_version(),
            source: CrateSource::cratesio_registry(),
            target: CompactString::const_new(TARGET),
            bins: vec![CompactString::const_new("cargo-binstall")],
            pkg_url_hint: None,
        }])?;
    }

    Ok(())
}

fn binstall_version() -> Version {
    Version::new(
        env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap(),
        env!("CARGO_PKG_VERSION_MINOR").parse().unwrap(),
        env!("CARGO_PKG_VERSION_PATCH").parse().unwrap(),
    )
}

fn print_divider(width: usize) {
    println!("{}", repeat_n("-", width).format(""));
}

fn load_manifests(args: &mut Args) -> Result<Option<Manifests>> {
    let Init { manifests, .. } = crate::initialise::initialise(args, &TimeInPrompts::default())?;

    let Some(manifests) = manifests else {
        if args.json_output {
            println!("{}", serde_json::json!({ "message": "disabled" }));
        } else {
            println!("Installation tracking is disabled or using custom install path.");
        }
        return Ok(None);
    };

    Ok(Some(manifests))
}

pub fn list_crates(mut args: Args) -> Result<()> {
    let Some(manifests) = load_manifests(&mut args)? else {
        return Ok(());
    };

    let crates = manifests.list_crates();

    if args.json_output {
        let json_str = serde_json::to_string_pretty(&crates)?;
        println!("{json_str}");
        return Ok(());
    }

    if crates.is_empty() {
        println!("No installed crates found.");
        return Ok(());
    }

    let term_width = terminal_size().map(|(Width(w), _)| w as usize);
    let is_narrow = term_width.is_some_and(|w| w < 67);
    let divider_width = term_width.map_or(67, |w| w.min(67));
    let divide_output = || print_divider(divider_width);

    if is_narrow {
        divide_output();
    } else {
        println!(
            "{:<20} {:<12} {:<14} {:<18}",
            "Package", "Cargo Ver", "Binstall Ver", "Method"
        );
        divide_output();
    }

    let mut binstall_count = 0;
    let mut install_count = 0;
    let mut local_count = 0;
    let mut git_count = 0;
    let mut drifted_count = 0;

    for info in &crates {
        let method_str = match &info.method {
            binstalk_manifests::crates_manifests::InstalledMethod::Binstall => {
                binstall_count += 1;
                CompactString::const_new("cargo binstall")
            }
            binstalk_manifests::crates_manifests::InstalledMethod::CargoInstall => {
                install_count += 1;
                CompactString::const_new("cargo install")
            }
            binstalk_manifests::crates_manifests::InstalledMethod::LocalPath => {
                local_count += 1;
                CompactString::const_new("local path")
            }
            binstalk_manifests::crates_manifests::InstalledMethod::Git => {
                git_count += 1;
                CompactString::const_new("git")
            }
            binstalk_manifests::crates_manifests::InstalledMethod::Drifted {
                binstall_version,
                cargo_version,
            } => {
                drifted_count += 1;
                format_compact!("drifted ({binstall_version}->{cargo_version})")
            }
        };

        if is_narrow {
            println!("{} v{} [{method_str}]", info.name, info.cargo_version);
        } else {
            let binstall_ver_str = match &info.binstall_version {
                Some(v) => format_compact!("{v}"),
                None => CompactString::const_new("-"),
            };

            println!(
                "{:<20} {:<12} {binstall_ver_str:<14} {method_str:<18}",
                info.name, info.cargo_version,
            );
        }
    }

    divide_output();
    println!(
        "Total: {} | Binstall: {binstall_count} | Source: {install_count}{}Local: {local_count} | Git: {git_count} | Drifted: {drifted_count}",
        crates.len(),
        if is_narrow { "\n" } else { " | " },
    );

    Ok(())
}

pub fn prune_crates(mut args: Args) -> Result<()> {
    let Some(manifests) = load_manifests(&mut args)? else {
        return Ok(());
    };

    let pruned = manifests.prune_stale()?;

    if args.json_output {
        let json_str = serde_json::to_string_pretty(&serde_json::json!({
            "pruned": pruned,
        }))?;
        println!("{json_str}");
        return Ok(());
    }

    if pruned.is_empty() {
        println!("Everything is clean. No stale binstall records found.");
    } else {
        for name in &pruned {
            println!("Pruned stale record: {name}");
        }
        println!(
            "\nSuccessfully pruned {} stale binstall record(s).",
            pruned.len()
        );
    }

    Ok(())
}

pub fn uninstall_crates(mut args: Args) -> Result<()> {
    let Init {
        install_path,
        manifests,
        ..
    } = crate::initialise::initialise(&mut args, &TimeInPrompts::default())?;

    let Some(manifests) = manifests else {
        bail!(message!(
            "--uninstall needs install tracking, which is disabled by --no-track, \
             --install-path or a custom install path in the settings"
        ));
    };

    let installed = manifests.list_crates();

    let mut packages = Vec::with_capacity(args.crate_names.len());
    for crate_name in CrateName::dedup(args.crate_names) {
        let version_req = match (crate_name.version_req, &args.version_req) {
            (Some(_), Some(_)) => return Err(Exn::from(Exit::SuperfluousVersionOption)),
            (Some(version_req), None) => Some(version_req),
            (None, version_req) => version_req.clone(),
        };

        let name = &crate_name.name;
        let Some(info) = installed.iter().find(|info| info.name == *name) else {
            bail!(message!("package `{name}` is not installed"));
        };

        if let Some(version_req) = version_req
            && !version_req.matches(&info.cargo_version)
        {
            bail!(message!(
                "package `{name}@{version_req}` is not installed, v{} is",
                info.cargo_version
            ));
        }

        packages.push(info);
    }

    let current_exe = env::current_exe().and_then(fs::canonicalize).ok();

    let mut uninstalled = Vec::with_capacity(packages.len());
    let mut failed = Vec::new();

    for info in packages {
        let mut removed_all = true;

        for path in installed_bin_files(&install_path, info) {
            if args.dry_run {
                info!("Dry-run: would remove {}", path.display());
            } else {
                info!("Removing {}", path.display());
                if let Err(err) = remove_bin_file(&path, current_exe.as_deref()) {
                    warn!("Failed to remove {}: {err}", path.display());
                    removed_all = false;
                }
            }
        }

        if removed_all {
            uninstalled.push(info);
        } else {
            failed.push(info.name.as_str());
        }
    }

    if !args.dry_run && !uninstalled.is_empty() {
        manifests.remove(
            &uninstalled
                .iter()
                .map(|info| &*info.name)
                .collect::<Vec<_>>(),
        )?;
    }

    if args.json_output {
        let names: Vec<_> = uninstalled.iter().map(|info| &info.name).collect();
        println!(
            "{}",
            serde_json::json!({
                "uninstalled": names,
                "failed": failed,
                "dry_run": args.dry_run,
            })
        );
    } else {
        for info in &uninstalled {
            if args.dry_run {
                info!(
                    "Dry-run: would uninstall {} v{}",
                    info.name, info.cargo_version
                );
            } else {
                info!("Uninstalled {} v{}", info.name, info.cargo_version);
            }
        }
    }

    if !failed.is_empty() {
        bail!(message!(
            "failed to uninstall {}, they are still recorded as installed",
            failed.join(", ")
        ));
    }

    Ok(())
}

/// The files in `install_path` that belong to `info`: each binary (aliases
/// are recorded as binaries too) and, if it was installed with `--symlink`,
/// the versioned file it links to.
///
/// Files that are already gone are skipped with a warning, so that a package
/// whose binaries were deleted by hand can still be uninstalled.
fn installed_bin_files(
    install_path: &Path,
    info: &binstalk_manifests::crates_manifests::InstalledCrateInfo,
) -> Vec<PathBuf> {
    let ext = env::consts::EXE_SUFFIX;
    let mut files = Vec::with_capacity(info.bins.len());

    let mut push_if_exists = |file_name: &str| {
        let path = install_path.join(file_name);
        let exists = fs::symlink_metadata(&path).is_ok();
        if exists && !files.contains(&path) {
            files.push(path);
        }
        exists
    };

    for bin in &info.bins {
        // `.crates.toml` is user-editable: never let a recorded name point
        // outside of the install path.
        if !matches!(
            Path::new(bin.as_str())
                .components()
                .collect::<Vec<_>>()
                .as_slice(),
            [std::path::Component::Normal(_)]
        ) {
            warn!(
                "Skipping invalid binary name {bin:?} recorded for {}",
                info.name
            );
            continue;
        }

        // Binaries are recorded with their extension, except in the record
        // that `cargo-binstall --self-install` used to write.
        let found =
            push_if_exists(bin) || (!bin.ends_with(ext) && push_if_exists(&format!("{bin}{ext}")));
        if !found {
            warn!(
                "{} is already gone, skipping",
                install_path.join(bin.as_str()).display()
            );
        }

        let stem = bin.strip_suffix(ext).unwrap_or(bin);
        push_if_exists(&format!("{stem}-v{}{ext}", info.cargo_version));
    }

    files
}

/// Remove an installed binary, which may be the running cargo-binstall.
///
/// * `current_exe` - canonicalized path of the running executable.
#[cfg_attr(not(windows), allow(unused_variables))]
fn remove_bin_file(path: &Path, current_exe: Option<&Path>) -> std::io::Result<()> {
    // A running executable cannot be deleted on Windows: have a copy of it
    // delete it once this process exits.
    //
    // A symlink to it can be removed like any other file.
    #[cfg(windows)]
    if let Some(current_exe) = current_exe
        && !fs::symlink_metadata(path)?.is_symlink()
        && fs::canonicalize(path)? == current_exe
    {
        return self_replace::self_delete_at(path);
    }

    fs::remove_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_version_is_kept_if_it_satisfies_the_version_req() {
        let root = binstalk_types::TempDir::new().unwrap();
        fs::write(
            root.path().join(".crates.toml"),
            r#"[v1]
"foo 1.1.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["foo"]
"#,
        )
        .unwrap();
        let manifests = Manifests::open_exclusive(root.path()).unwrap();

        let curr_version = |name: &str, force| {
            filter_out_installed_crates(vec![name.parse().unwrap()], force, Some(&manifests), None)
                .next()
                .map(|res| res.unwrap().1)
        };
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
    }
}
