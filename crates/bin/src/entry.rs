use std::{
    borrow::Cow,
    env, mem,
    num::NonZeroI32,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use binstalk::{
    TARGET,
    errors::{
        Exit, Exn, FrameExt, IoResultExt, JoinResultExt, Result, ResultExt, bail, crate_errors,
        message,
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
use binstalk_downloader::remote::{Certificate, Client, TLSVersion, UnpackLimit};
use binstalk_fetchers::{FetchContext, GhCrateMeta, QuickInstall, SignaturePolicy};
use binstalk_git_repo_api::gh_api_client::LazyGhApiClient;
use binstalk_manifests::{
    cargo_config::Jobs,
    cargo_toml_binstall::{PkgOverride, Strategy, TargetTriple},
    crate_info::{CrateInfo, CrateSource, PkgUrlHint},
    crates_manifests::{InstalledCrates, Manifests},
};
use binstalk_types::{
    fetcher::Fetcher,
    fs::{Fs, WriteDir},
};
use compact_str::{CompactString, format_compact};
use itertools::{Itertools, repeat_n};
use log::LevelFilter;
use semver::{Version, VersionReq};
use terminal_size::{Width, terminal_size};
use tokio::{sync::Mutex, task::block_in_place};
use tracing::{debug, info, warn};

use crate::{
    args::Args,
    gh_token, git_credentials,
    initialise::Init,
    mirror_credentials,
    old_bins::{Installed, remove_old_bins},
    registry_auth::{get_registry_env_var, resolve_registry_auth},
    ui::{TimeInPrompts, confirm},
};

pub fn install_crates(
    fs: NativeFs,
    installing: Arc<Mutex<()>>,
    mut args: Args,
    cli_overrides: PkgOverride,
    jobserver_client: LazyJobserverClient,
    time_in_prompts: TimeInPrompts,
) -> Result<Option<AutoAbortJoinHandle<Result<()>>>> {
    let Init {
        mut cargo_config,
        cargo_home,
        settings,
        cargo_root,
        install_path,
        manifests_root,
    } = crate::initialise::initialise(&fs, &mut args, &time_in_prompts)?;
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
        args.crate_names,
        args.force,
        installed.as_ref(),
        args.version_req,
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

    // Initialize reqwest client
    let rate_limit = args.rate_limit;

    let mut http = cargo_config.http.take();

    let min_tls_version = match args.min_tls_version {
        Some(version) => Some(version.into()),
        None => non_empty_env("CARGO_HTTP_SSL_VERSION")
            .as_deref()
            .or_else(|| http.as_ref()?.min_ssl_version.as_deref())
            .map(parse_cargo_ssl_version)
            .transpose()?,
    };

    let mut client_builder = Client::default_builder(
        concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
        min_tls_version,
        args.allow_insecure_http,
        args.dns.into(),
        &mut read_root_certs(
            &fs,
            args.root_certificates,
            env::var_os("CARGO_HTTP_CAINFO")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| http.as_mut().and_then(|http| http.cainfo.take())),
        ),
    );

    // As in Cargo, `CARGO_HTTP_PROXY` and then `http.proxy` take precedence
    // over the proxy environment variables reqwest reads otherwise.
    if let Some(proxy) = non_empty_env("CARGO_HTTP_PROXY")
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
    // then `HTTP_TIMEOUT`, 30s by default. 0 turns it off.
    let timeout = args
        .http_timeout
        .or(http.as_ref().and_then(|http| http.timeout))
        .or_else(|| non_empty_env("HTTP_TIMEOUT")?.parse().ok())
        .unwrap_or(30);
    if timeout != 0 {
        let timeout = Duration::from_secs(timeout);
        client_builder =
            client_builder.map(|builder| builder.connect_timeout(timeout).read_timeout(timeout));
    }

    if let Some(retry) = non_empty_env("CARGO_NET_RETRY")
        .and_then(|retry| retry.parse().ok())
        .or(cargo_config.net.as_ref().and_then(|net| net.retry))
    {
        client_builder = client_builder.max_retries(retry);
    }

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

    let client = Client::from_builder(
        client_builder
            .mirrors(mirror_credentials::fill(
                &fs,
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
    let client = Arc::new(client);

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
        versioned: !args.no_symlinks,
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
            &installing,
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

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// The minimum TLS version for a value of Cargo's `http.ssl-version`, at least
/// TLS 1.2.
fn parse_cargo_ssl_version(version: &str) -> Result<TLSVersion> {
    match version {
        "default" | "tlsv1" | "tlsv1.0" | "tlsv1.1" | "tlsv1.2" => Ok(TLSVersion::TLS_1_2),
        "tlsv1.3" => Ok(TLSVersion::TLS_1_3),
        // Not ignored: that would allow an older version than asked for.
        _ => bail!(message!(
            "Invalid Cargo http.ssl-version `{version}`, expected `default`, `tlsv1`, `tlsv1.0`, `tlsv1.1`, `tlsv1.2` or `tlsv1.3`"
        )),
    }
}

fn do_read_root_cert(fs: &dyn Fs, path: &Path) -> Result<Vec<Certificate>> {
    use std::io::{BufRead, BufReader, Read};

    const PEM: &[u8] = b"-----BEGIN CERTIFICATE-----";
    // The SEQUENCE header of a certificate, with a 2-byte length.
    const DER: &[u8] = b"\x30\x82";
    // Text before the first certificate of a bundle, such as the comments
    // of curl's cacert.pem, is skipped (rustls and OpenSSL skip it too),
    // up to this size.
    const MAX_PREAMBLE: u64 = 64 * 1024;

    let mut file = BufReader::new(fs.open(path).or_raise_io()?);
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
    fs: &dyn Fs,
    root_certificate_paths: Vec<PathBuf>,
    config_cainfo: Option<PathBuf>,
) -> impl Iterator<Item = Certificate> {
    root_certificate_paths
        .into_iter()
        .chain(config_cainfo)
        .flat_map(|path| match do_read_root_cert(fs, &path) {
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
///
/// A crate that some of the `requested_bins` are missing of is not installed.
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

        let curr_version = installed
            .filter(|installed| {
                let bins = installed.bins(name).unwrap_or_default();
                requested_bins.iter().all(|requested| {
                    bins.iter()
                        .any(|bin| bin.strip_suffix(".exe").unwrap_or(bin) == requested)
                })
            })
            .and_then(|installed| installed.version(name));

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
    installing: &Mutex<()>,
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
        let Ok(_installing) = installing.try_lock() else {
            return Err(Exn::from(Exit::UserAbort));
        };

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
fn sigstore_cache_dir() -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "cargo-binstall")?;
    Some(dirs.cache_dir().join("sigstore-tuf"))
}

fn open_manifests(manifests_dir: Option<&NativeWriteDir>) -> Result<Option<Manifests>> {
    manifests_dir
        .map(|dir| Manifests::open_exclusive(dir))
        .transpose()
}

pub fn self_install(mut args: Args) -> Result<()> {
    let fs = &NativeFs::default();
    let Init {
        install_path,
        manifests_root,
        ..
    } = crate::initialise::initialise(fs, &mut args, &TimeInPrompts::default())?;

    let install_dir = fs.write_dir(&install_path);
    install_dir.create_dir_all(&install_path).or_raise_io()?;
    let manifests = open_manifests(manifests_root.map(|root| fs.write_dir(root)).as_ref())?;

    // `cargo uninstall` fails with "corrupt metadata" if a recorded binary does not
    // exist, so record the file name as written: with `.exe` on Windows.
    const BIN_FILE_NAME: &str = if cfg!(windows) {
        "cargo-binstall.exe"
    } else {
        "cargo-binstall"
    };
    let dest = install_path.join(BIN_FILE_NAME);

    let current_exe = env::current_exe().or_raise_io()?;
    install_dir.move_file(&current_exe, &dest).or_raise_io()?;

    if let Some(manifests) = manifests {
        let mut installed = [Installed {
            info: CrateInfo {
                name: CompactString::const_new("cargo-binstall"),
                version_req: CompactString::const_new("*"),
                current_version: binstall_version(),
                source: CrateSource::cratesio_registry(),
                target: CompactString::const_new(TARGET),
                bins: vec![CompactString::const_new(BIN_FILE_NAME)],
                pkg_url_hint: None,
            },
            all_names: vec![CompactString::const_new("cargo-binstall")],
        }];
        remove_old_bins(fs, &install_dir, &manifests, &mut installed);
        manifests.update(installed.map(|krate| krate.info).into())?;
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
fn tracked_manifests_root(fs: &NativeFs, args: &mut Args) -> Result<Option<PathBuf>> {
    let Init { manifests_root, .. } =
        crate::initialise::initialise(fs, args, &TimeInPrompts::default())?;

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
    let fs = &NativeFs::default();
    let Some(manifests_root) = tracked_manifests_root(fs, &mut args)? else {
        return Ok(());
    };

    let crates = InstalledCrates::load(fs, &manifests_root)?.list_crates();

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
    let fs = &NativeFs::default();
    let Some(manifests_root) = tracked_manifests_root(fs, &mut args)? else {
        return Ok(());
    };

    let pruned = Manifests::open_exclusive(&fs.write_dir(manifests_root))?.prune_stale()?;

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

#[cfg(test)]
mod tests {
    use std::{
        fs,
        num::{NonZeroU16, NonZeroU64},
    };

    use super::*;

    #[test]
    fn cargo_ssl_version() {
        assert_eq!(
            parse_cargo_ssl_version("tlsv1.3").unwrap(),
            TLSVersion::TLS_1_3
        );
        assert_eq!(
            parse_cargo_ssl_version("tlsv1.0").unwrap(),
            TLSVersion::TLS_1_2
        );
        assert!(parse_cargo_ssl_version("1.3").is_err());
    }

    #[test]
    #[cfg(any(feature = "rustls", feature = "native-tls"))]
    fn root_certificate_types() {
        const PEM: &[u8] = include_bytes!("../tests/root-certificates/isrg-root-x2.pem");
        const DER: &[u8] = include_bytes!("../tests/root-certificates/isrg-root-x2.der");

        let dir = tempfile::TempDir::new().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _rt = rt.enter();
        let read = |contents: &[u8]| {
            let path = dir.path().join("cert");
            fs::write(&path, contents).unwrap();
            let certs = do_read_root_cert(&NativeFs::default(), &path)?;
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
