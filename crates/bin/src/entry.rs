use std::{
    borrow::Cow,
    collections::BTreeSet,
    env, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use atomic_file_install::{atomic_install, remove_file};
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
        self, CargoTomlFetchOverride, InstallRoot, Options, Resolver,
        resolve::{CrateName, Resolution, ResolutionFetch, VersionReqExt},
    },
};
use binstalk_bins::is_valid_bin_name;
use binstalk_manifests::{
    cargo_toml_binstall::{PkgOverride, Strategy},
    crate_info::{CrateInfo, CrateSource, PkgUrlHint},
    crates_manifests::{InstalledCrates, Manifests, RecordedPackage, recorded_packages},
};
use binstalk_types::TempDir;
use compact_str::{CompactString, format_compact};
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
        manifests_root,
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

    // Only locks the manifests while reading them: resolving can take a while
    // (GitHub API, timeouts, ...), and concurrent `cargo-binstall` processes
    // (e.g. spawned by cargo-update) shouldn't queue behind each other. They
    // are opened, and locked, again right before installing.
    let installed = manifests_root
        .as_deref()
        .map(InstalledCrates::load)
        .transpose()?;

    // Remove installed crates
    let crate_names: Vec<_> = filter_out_installed_crates(
        args.crate_names,
        args.force,
        installed.as_ref(),
        args.version_req,
    )
    .collect();

    if crate_names.is_empty() {
        debug!("Nothing to do");
        return Ok(None);
    }

    if !args.dry_run {
        // Before downloading anything, so that it fails early.
        for dir in [&cargo_root, &install_path] {
            fs::create_dir_all(dir).or_raise_io()?;
        }
    }
    // For downloads etc., cleaned up via RAII.
    let temp_dir =
        TempDir::with_prefix_in("cargo-binstall", temp_dir_parent(&cargo_root, args.dry_run))
            .or_raise_io()
            .or_raise_simple_msg("Creating a temporary directory failed.")?;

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

        cargo: env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
        path_env: env::var_os("PATH"),
        pathext_env: env::var("PATHEXT").ok(),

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

fn do_read_root_cert(path: &Path) -> Result<Vec<Certificate>> {
    use std::io::{BufRead, BufReader, Read};

    const PEM: &[u8] = b"-----BEGIN CERTIFICATE-----";
    // The SEQUENCE header of a certificate, with a 2-byte length.
    const DER: &[u8] = b"\x30\x82";
    // Text before the first certificate of a bundle, such as the comments
    // of curl's cacert.pem, is skipped (rustls and OpenSSL skip it too),
    // up to this size.
    const MAX_PREAMBLE: u64 = 64 * 1024;

    let mut file = BufReader::new(fs::File::open(path).or_raise_io()?);
    let mut buffer = Vec::new();

    let is_der = file.fill_buf().or_raise_io()?.starts_with(DER);
    if !is_der {
        // Only the head decides the type: the rest of a file that is not a
        // certificate is never read.
        let mut preamble = (&mut file).take(MAX_PREAMBLE);
        while !buffer.starts_with(PEM) {
            buffer.clear();
            if preamble.read_until(b'\n', &mut buffer).or_raise_io()? == 0 {
                warn!(
                    "Unable to load {}: Expected pem or der certificate",
                    path.display()
                );

                return Ok(Vec::new());
            }
        }
    }

    file.read_to_end(&mut buffer).or_raise_io()?;
    if is_der {
        Certificate::from_der(&buffer).map(|cert| vec![cert])
    } else {
        Certificate::from_pem_bundle(&buffer)
    }
    .or_raise_err(Exit::Fetch)
}

fn read_root_certs(
    root_certificate_paths: Vec<PathBuf>,
    config_cainfo: Option<PathBuf>,
) -> impl Iterator<Item = Certificate> {
    root_certificate_paths
        .into_iter()
        .chain(config_cainfo)
        .flat_map(|path| match do_read_root_cert(&path) {
            Ok(certs) => certs,
            Err(err) => {
                warn!(
                    "Failed to load root certificate at {}: {}",
                    path.display(),
                    err.display_chain()
                );
                Vec::new()
            }
        })
}

type PkgUrlHintForTarget = (CompactString, PkgUrlHint);

/// Return vec of (crate_name, current_version, pkg_url_hint)
fn filter_out_installed_crates<'a>(
    crate_names: Vec<CrateName>,
    force: bool,
    installed: Option<&'a InstalledCrates>,
    version_req: Option<VersionReq>,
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
    manifests_root: Option<&Path>,
    binstall_opts: &Options,
    temp_dir: TempDir,
    no_cleanup: bool,
) -> Result<()> {
    if resolution_fetches.is_empty() {
        return Ok(());
    }

    let Some(install_root) = InstallRoot::new(binstall_opts) else {
        info!("Dry-run: Not proceeding to install fetched binaries");
        return Ok(());
    };

    block_in_place(|| {
        // Hold the manifest locks while replacing binaries and recording them.
        let manifests = open_manifests(manifests_root)?;

        let metadata_vec = resolution_fetches
            .into_iter()
            .map(|fetch| fetch.install(install_root))
            .collect::<Result<Vec<_>>>()?;

        update_manifest(manifests, temp_dir, no_cleanup, metadata_vec)
    })
}

#[allow(clippy::vec_box)]
fn do_install_fetches_continue_on_failure(
    resolution_fetches: Vec<Box<ResolutionFetch>>,
    manifests_root: Option<&Path>,
    binstall_opts: &Options,
    temp_dir: TempDir,
    no_cleanup: bool,
    errors: &mut Vec<Exn>,
) -> Result<()> {
    if resolution_fetches.is_empty() {
        return Ok(());
    }

    let Some(install_root) = InstallRoot::new(binstall_opts) else {
        info!("Dry-run: Not proceeding to install fetched binaries");
        return Ok(());
    };

    block_in_place(|| {
        // Hold the manifest locks while replacing binaries and recording them.
        let manifests = open_manifests(manifests_root)?;

        let metadata_vec = resolution_fetches
            .into_iter()
            .filter_map(|fetch| match fetch.install(install_root) {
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
        manifests_root,
        ..
    } = crate::initialise::initialise(&mut args, &TimeInPrompts::default())?;

    fs::create_dir_all(&install_path).or_raise_io()?;
    let manifests = open_manifests(manifests_root.as_deref())?;

    // `cargo uninstall` fails with "corrupt metadata" if a recorded binary does not
    // exist, so record the file name as written: with `.exe` on Windows.
    let bin_file_name = if cfg!(windows) {
        "cargo-binstall.exe"
    } else {
        "cargo-binstall"
    };
    let dest = install_path.join(bin_file_name);

    let current_exe = env::current_exe().or_raise_io()?;
    atomic_install(&current_exe, &dest).or_raise_io()?;

    if let Some(manifests) = manifests {
        manifests.update(vec![CrateInfo {
            name: CompactString::const_new("cargo-binstall"),
            version_req: CompactString::const_new("*"),
            current_version: binstall_version(),
            source: CrateSource::cratesio_registry(),
            target: CompactString::const_new(TARGET),
            bins: vec![CompactString::from(bin_file_name)],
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

/// `None`, after saying so, if installs aren't tracked.
fn tracked_manifests_root(args: &mut Args) -> Result<Option<PathBuf>> {
    let Init { manifests_root, .. } =
        crate::initialise::initialise(args, &TimeInPrompts::default())?;

    if manifests_root.is_none() {
        if args.json_output {
            println!("{}", serde_json::json!({ "message": "disabled" }));
        } else {
            println!("Installation tracking is disabled or using custom install path.");
        }
    }

    Ok(manifests_root)
}

pub fn list_crates(mut args: Args) -> Result<()> {
    let Some(manifests_root) = tracked_manifests_root(&mut args)? else {
        return Ok(());
    };

    let crates = InstalledCrates::load(&manifests_root)?.list_crates();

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
    let Some(manifests_root) = tracked_manifests_root(&mut args)? else {
        return Ok(());
    };

    let pruned = Manifests::open_exclusive(&manifests_root)?.prune_stale()?;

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
        manifests_root,
        ..
    } = crate::initialise::initialise(&mut args, &TimeInPrompts::default())?;

    let Some(manifests_root) = manifests_root else {
        bail!(message!(
            "--uninstall needs install tracking, which is disabled by --no-track, \
             --install-path or a custom install path in the settings"
        ));
    };

    // A dry run only reads the manifests, so that it creates nothing.
    let (manifests, recorded) = if args.dry_run {
        (None, recorded_packages(&manifests_root)?)
    } else {
        let manifests = Manifests::open_exclusive(&manifests_root)?;
        let recorded = manifests.recorded_packages()?;
        (Some(manifests), recorded)
    };

    let mut packages = Vec::with_capacity(args.crate_names.len());
    for crate_name in CrateName::dedup(args.crate_names) {
        let version_req = match (crate_name.version_req, &args.version_req) {
            (Some(_), Some(_)) => return Err(Exn::from(Exit::SuperfluousVersionOption)),
            (Some(version_req), None) => Some(version_req),
            (None, version_req) => version_req.clone(),
        };

        let name = &crate_name.name;
        let versions: Vec<_> = recorded.iter().filter(|p| p.name == *name).collect();
        let package = match versions[..] {
            [] => bail!(message!("package `{name}` is not installed")),
            [package] => package,
            // cargo records a package once per version if they install
            // different binaries. `cargo uninstall name@version` can remove
            // one of them, which needs the record kept for the other.
            _ => bail!(message!(
                "package `{name}` is installed in more than one version ({}), \
                 which --uninstall does not support; use `cargo uninstall {name}@VERSION`",
                versions
                    .iter()
                    .map(|p| format!("v{}", p.version))
                    .join(", ")
            )),
        };

        if let Some(version_req) = version_req
            && !version_req.matches(&package.version)
        {
            bail!(message!(
                "package `{name}@{version_req}` is not installed, v{} is",
                package.version
            ));
        }

        packages.push(package);
    }

    // A file recorded for a package that stays installed is kept, as
    // installing over another package's binary doesn't drop it from that
    // package's record.
    let kept_bins: BTreeSet<&str> = recorded
        .iter()
        .filter(|p| !packages.iter().any(|package| package.name == p.name))
        .flat_map(|p| p.bins.iter().map(CompactString::as_str))
        .collect();

    let mut uninstalled = Vec::with_capacity(packages.len());
    let mut failed = Vec::new();

    for package in packages {
        let mut removed_all = true;
        match installed_bin_files(&install_path, package, &kept_bins) {
            Ok(files) => {
                for path in files {
                    if args.dry_run {
                        info!("Dry-run: would remove {}", path.display());
                    } else {
                        info!("Removing {}", path.display());
                        if let Err(err) = remove_file(&path) {
                            warn!("Failed to remove {}: {err}", path.display());
                            removed_all = false;
                        }
                    }
                }
            }
            Err(err) => {
                warn!("Failed to find the files of {}: {err}", package.name);
                removed_all = false;
            }
        }

        if removed_all {
            uninstalled.push(package);
        } else {
            failed.push(package.name.as_str());
        }
    }

    if let Some(manifests) = manifests
        && !uninstalled.is_empty()
    {
        manifests.remove(
            &uninstalled
                .iter()
                .map(|package| package.name.as_str())
                .collect::<Vec<_>>(),
        )?;
    }

    if args.json_output {
        let names: Vec<_> = uninstalled.iter().map(|package| &package.name).collect();
        println!(
            "{}",
            serde_json::json!({
                "uninstalled": names,
                "failed": failed,
                "dry_run": args.dry_run,
            })
        );
    } else {
        for package in &uninstalled {
            if args.dry_run {
                info!(
                    "Dry-run: would uninstall {} v{}",
                    package.name, package.version
                );
            } else {
                info!("Uninstalled {} v{}", package.name, package.version);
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

/// The files in `install_path` that belong to `package`: each binary
/// (aliases are recorded as binaries too) and, if it is the symlink that
/// `--symlink` used to make, the versioned file it links to.
///
/// Binaries that are already gone are skipped with a warning, so that a
/// package whose binaries were deleted by hand can still be uninstalled, and
/// so are those in `kept_bins`.
fn installed_bin_files(
    install_path: &Path,
    package: &RecordedPackage,
    kept_bins: &BTreeSet<&str>,
) -> io::Result<Vec<PathBuf>> {
    let ext = env::consts::EXE_SUFFIX;
    let mut files = Vec::with_capacity(package.bins.len());

    for bin in &package.bins {
        // `.crates.toml` is user-editable: never let a recorded name point
        // outside of the install path.
        if !is_valid_bin_name(bin) {
            warn!(
                "Skipping invalid binary name {bin:?} recorded for {}",
                package.name
            );
            continue;
        }
        if kept_bins.contains(bin.as_str()) {
            warn!(
                "Keeping {}, which another installed package records too",
                install_path.join(bin.as_str()).display()
            );
            continue;
        }

        // Binaries are recorded with their extension, except in the record
        // that `cargo-binstall --self-install` used to write.
        let mut path = install_path.join(bin.as_str());
        if !is_there(&path)? && !bin.ends_with(ext) {
            path = install_path.join(format!("{bin}{ext}"));
        }
        if !is_there(&path)? {
            warn!("{} is already gone, skipping", path.display());
            continue;
        }

        let stem = bin.strip_suffix(ext).unwrap_or(bin);
        let versioned = install_path.join(format!("{stem}-v{}{ext}", package.version));
        if fs::symlink_metadata(&path)
            .map_err(with_path(&path))?
            .is_symlink()
            && install_path.join(fs::read_link(&path).map_err(with_path(&path))?) == versioned
            && is_there(&versioned)?
            && !files.contains(&versioned)
        {
            files.push(versioned);
        }
        if !files.contains(&path) {
            files.push(path);
        }
    }

    Ok(files)
}

/// Whether there is a file, or a symlink, at `path`. Only `NotFound` means
/// there is none, any other error is returned.
fn is_there(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(with_path(path)(err)),
    }
}

/// Add `path` to an error about it.
fn with_path(path: &Path) -> impl FnOnce(io::Error) -> io::Error + '_ {
    move |err| io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU64};

    use super::*;

    #[test]
    #[cfg(any(feature = "rustls", feature = "native-tls"))]
    fn root_certificate_types() {
        const PEM: &[u8] = include_bytes!("../tests/root-certificates/isrg-root-x2.pem");
        const DER: &[u8] = include_bytes!("../tests/root-certificates/isrg-root-x2.der");

        let dir = binstalk_types::TempDir::new().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _rt = rt.enter();
        let read = |contents: &[u8]| {
            let path = dir.path().join("cert");
            fs::write(&path, contents).unwrap();
            let certs = do_read_root_cert(&path)?;
            let count = certs.len();
            // With rustls, certificates are only parsed here.
            Client::new(
                "binstall-test",
                None,
                false,
                Default::default(),
                NonZeroU16::new(1).unwrap(),
                NonZeroU64::new(1).unwrap(),
                certs,
            )
            .unwrap();
            Ok::<_, Exn>(count)
        };
        let crlf = String::from_utf8(PEM.to_vec())
            .unwrap()
            .replace('\n', "\r\n");

        assert_eq!(read(PEM).unwrap(), 1);
        assert_eq!(read(crlf.as_bytes()).unwrap(), 1);
        assert_eq!(read(&[PEM, PEM].concat()).unwrap(), 2);
        assert_eq!(read(DER).unwrap(), 1);

        // Bundles with text before their certificates: curl's comments,
        // the `openssl x509 -text` dumps of LibreSSL's cert.pem.
        let curl = b"##\n## Bundle of CA Root Certificates\n##\n\n";
        assert_eq!(read(&[&curl[..], PEM, b"\n", PEM].concat()).unwrap(), 2);
        let libressl = b"### ISRG\n\n=== /C=US/O=ISRG/CN=ISRG Root X2\nCertificate:\n    Data:\n";
        assert_eq!(read(&[&libressl[..], PEM].concat()).unwrap(), 1);

        // Other files are skipped.
        assert_eq!(read(b"").unwrap(), 0);
        assert_eq!(read(b"hello\n").unwrap(), 0);
        assert_eq!(read(b"# only a comment").unwrap(), 0);
        assert_eq!(read(&PEM[..20]).unwrap(), 0);
        assert_eq!(read(&[&b"   "[..], PEM].concat()).unwrap(), 0);
        assert_eq!(read(&[&b"\n"[..], DER].concat()).unwrap(), 0);
        // So is a certificate after more text than a bundle starts with:
        // its armor line must start within the first 64 KiB.
        let preamble = |len| [&vec![b'#'; len][..], b"\n", PEM].concat();
        assert_eq!(read(&preamble(64 * 1024 - 1 - 27)).unwrap(), 1);
        assert_eq!(read(&preamble(64 * 1024 - 1)).unwrap(), 0);

        // Broken base64 is an error, even after a good certificate.
        let broken = String::from_utf8(PEM.to_vec())
            .unwrap()
            .replacen("MII", "!II", 1);
        read(broken.as_bytes()).unwrap_err();
        read(&[PEM, broken.as_bytes()].concat()).unwrap_err();
    }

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
        let installed_crates = InstalledCrates::load(root.path()).unwrap();

        let curr_version = |name: &str, force| {
            filter_out_installed_crates(
                vec![name.parse().unwrap()],
                force,
                Some(&installed_crates),
                None,
            )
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
