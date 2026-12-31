use std::{iter, mem, path::PathBuf, str::FromStr, sync::Arc};

use binstalk_types::{
    bins::{Bins, is_valid_bin_name},
    cargo_toml_binstall::{
        BinaryMeta, PkgMeta, PkgOverrides, Strategy, TargetTriple, host_glibc_has,
    },
    crate_info::{CrateSource, PkgUrlHint, SourceType},
    fetcher::{BinInfo, Data, FindBins, Found, TargetData},
    redact_url,
    registry::CrateManifest,
};
use compact_str::{CompactString, ToCompactString};
use detect_targets::compat::{MAX_GLIBC_VERSIONS, available_glibc_versions};
use futures_util::{TryFutureExt, future};
use itertools::Itertools;
use semver::{Comparator, Op as ComparatorOp, Version, VersionReq};
use tokio::time::timeout;
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    DesiredTargets,
    errors::{
        Exit, Exn, FrameExt, JoinResultExt, Result, ResultExt, bail, crate_context, is_user_abort,
        message,
    },
    helpers::tasks::AutoAbortJoinHandle,
    ops::Options,
};

mod crate_name;
#[doc(inline)]
pub use crate_name::CrateName;

mod version_ext;
#[doc(inline)]
pub use version_ext::VersionReqExt;

mod resolution;
#[doc(inline)]
pub use resolution::{Resolution, ResolutionFetch, ResolutionSource};

/// * `curr_version` - the installed version, or `None` to install the crate
///   whatever is installed, as with `--force`.
/// * `pkg_url_hint` - the target and [`PkgUrlHint`] the installed version was
///   found with, if any, see [`Data::pkg_url_hint`].
pub fn resolve(
    opts: Arc<Options>,
    crate_name: CrateName,
    curr_version: Option<Version>,
    pkg_url_hint: Option<(CompactString, PkgUrlHint)>,
) -> impl Future<Output = Result<Resolution>> {
    // Not `#[instrument]`: it awaits the future at two places, with and
    // without the span, and `resolve_inner` got compiled once for each.
    let crate_name_name = crate_name.name.clone();
    resolve_inner(opts, crate_name, curr_version, pkg_url_hint)
        .map_err(|err| crate_context(err, crate_name_name))
        .instrument(info_span!("resolve"))
}

async fn resolve_inner(
    opts: Arc<Options>,
    crate_name: CrateName,
    curr_version: Option<Version>,
    pkg_url_hint: Option<(CompactString, PkgUrlHint)>,
) -> Result<Resolution> {
    info!("Resolving package: '{}'", crate_name);

    let version_req = crate_name.version_req.unwrap_or(VersionReq::STAR);

    let version_req_str = version_req.to_compact_string();

    let Some(package_info) =
        PackageInfo::resolve(&opts, crate_name.name, curr_version, &version_req).await?
    else {
        return Ok(Resolution::AlreadyUpToDate);
    };

    // The glibc versions overrides ask the host about, and the targets'
    // binaries that have them here.
    let host_glibc_versions = package_info
        .overrides
        .collect_host_glibc_versions()
        .map_err(|version| {
            Exit::CargoManifest.with(
                message!("`not(binstall_host_glibc_has = \"{version}\")` is not supported")
                    .with_help(
                        "Binstall before 1.32 matches it whatever the host's glibc: \
                         keep the metadata for older glibc versions as the default",
                    ),
            )
        })?;
    if host_glibc_versions.len() > MAX_GLIBC_VERSIONS {
        return Err(Exit::CargoManifest.with(
            message!(
                "`binstall_host_glibc_has` asks about {} glibc versions, at most \
                 {MAX_GLIBC_VERSIONS} are supported",
                host_glibc_versions.len(),
            )
            .with_help("ask about fewer versions in the crate's overrides"),
        ));
    }
    let host_glibc_versions: Arc<[CompactString]> = host_glibc_versions
        .into_iter()
        .map(CompactString::from)
        .collect();
    let targets = opts.desired_targets.get().await;
    let host_glibc = if host_glibc_versions.is_empty() {
        vec![Vec::new(); targets.len()]
    } else {
        future::try_join_all(targets.iter().map(|target| {
            let (target, versions) = (target.clone(), host_glibc_versions.clone());
            AutoAbortJoinHandle::spawn(async move {
                available_glibc_versions(&target, &versions)
                    .await
                    .into_iter()
                    .map(host_glibc_has)
                    .collect::<Vec<_>>()
            })
        }))
        .await
        .or_raise_join()?
    };

    let desired_targets = targets
        .iter()
        .zip(host_glibc)
        .map(|(target, host_glibc)| {
            debug!("Building metadata for target: {target}");

            let triple = TargetTriple::from_str(target).or_raise_err(Exit::TargetTripleParse)?;

            let mut cfgs = triple.cfgs();
            cfgs.extend(host_glibc);
            let meta = package_info.meta.merge_overrides(
                iter::once(&opts.cli_overrides).chain(package_info.overrides.get_matching(
                    target,
                    &cfgs,
                    &opts.binstall_version,
                )),
            );

            debug!(
                pkg_url = ?meta.pkg_url.as_deref().map(redact_url),
                pkg_fmt = ?meta.pkg_fmt,
                bin_dir = ?meta.bin_dir,
                signing = ?meta.signing.as_ref().map(|signing| signing.algorithm),
                disabled_strategies = ?meta.disabled_strategies,
                "Found metadata",
            );

            Ok(Arc::new(TargetData {
                target: target.clone(),
                triple,
                meta,
            }))
        })
        .collect::<Result<Vec<_>>>()?;

    // The binaries the user asked for, for a `pkg-url` with one package per
    // binary, or packages named after them.
    let bin_infos = package_info
        .binaries
        .iter()
        .filter(|bin| is_requested(&opts.bins, bin))
        .cloned()
        .collect();

    let data = Arc::new(Data {
        name: package_info.name.clone(),
        version: package_info.version_str.clone(),
        repo: package_info.repo.clone(),
        bins: bin_infos,
        pubtime: package_info.pubtime.clone(),
        pkg_url_hint,
    });

    for (fetcher, target_data) in opts.fetchers.iter().cartesian_product(&desired_targets) {
        if let Some(disabled_strategies) = target_data.meta.disabled_strategies.as_deref()
            && disabled_strategies.contains(&fetcher.strategy())
        {
            continue;
        }

        let find = fetcher.clone().find(data.clone(), target_data.clone());
        let mut found = match timeout(opts.maximum_resolution_timeout, find).await {
            Ok(Ok(Some(found))) => found,
            Ok(Ok(None)) => continue,
            Ok(Err(err)) => {
                warn!(
                    "Error while checking fetcher {}: {}",
                    fetcher.fetcher_name(),
                    err.display_chain()
                );
                continue;
            }
            Err(err) => {
                warn!(
                    "Timeout reached while checking fetcher {}: {}",
                    fetcher.fetcher_name(),
                    err
                );
                continue;
            }
        };

        let ret = download_extract_and_verify(
            found.as_mut(),
            &*opts.find_bins,
            &data,
            target_data,
            &package_info,
            &opts.desired_targets,
        )
        .await;

        match ret {
            Ok(bins) => {
                let aliases = target_data
                    .meta
                    .binary
                    .values()
                    .flat_map(|bin| &bin.aliases);
                let all_names = package_info
                    .binaries
                    .into_iter()
                    .map(|bin| bin.name)
                    .chain(aliases.cloned())
                    .collect();

                return Ok(Resolution::Fetch(Box::new(ResolutionFetch {
                    found,
                    target: target_data.target.clone(),
                    new_version: package_info.version,
                    pubtime: package_info.pubtime,
                    name: package_info.name,
                    version_req: version_req_str,
                    source: package_info.source,
                    bins,
                    all_names,
                })));
            }
            Err(err) if is_user_abort(err.frame()) => return Err(err),
            Err(err) => warn!(
                "Error while downloading and extracting from fetcher {}: {}",
                found.source_name(),
                err.display_chain()
            ),
        }
    }

    if opts.cargo_install.is_none() {
        bail!(Exit::NoFallbackToCargoInstall);
    }

    let meta = package_info
        .meta
        .merge_overrides(iter::once(&opts.cli_overrides));

    let target_meta = desired_targets
        .first()
        .map(|target_data| &target_data.meta)
        .unwrap_or(&meta);

    if let Some(disabled_strategies) = target_meta.disabled_strategies.as_deref()
        && disabled_strategies.contains(&Strategy::Compile)
    {
        bail!(Exit::NoFallbackToCargoInstall);
    }

    fn has_aliases<'a>(mut binary: impl Iterator<Item = &'a BinaryMeta>) -> bool {
        binary.any(|bin_meta| !bin_meta.aliases.is_empty())
    }

    // `cargo install` installs and records the binaries itself, so aliases
    // created next to them would not be removed by `cargo uninstall`.
    if has_aliases(opts.cli_overrides.binary.values()) {
        // The user asked for them explicitly with `--aliases`.
        bail!(Exit::CargoInstallDoesNotSupportAliases);
    } else if has_aliases(target_meta.binary.values()) {
        // Set by the crate publisher: erroring would leave targets without a
        // prebuilt binary unable to install the crate at all.
        warn!(
            "Aliases of {} are not created when installing from source",
            package_info.name
        );
    }

    if matches!(opts.registry.source_type(), SourceType::Path) && package_info.dir.is_none() {
        warn!(
            "{} v{} is built from the registry: `--manifest-path` has no `Cargo.toml` with that version",
            package_info.name, package_info.version_str
        );
    }

    Ok(Resolution::InstallFromSource(ResolutionSource {
        name: package_info.name,
        version: package_info.version_str,
        pubtime: package_info.pubtime,
        dir: package_info.dir,
    }))
}

/// Fetch the package `found` found, and find the bins to install in it.
///
///  * `found` - What a fetcher's `find()` returned for `target_data`.
///  * `desired_targets` - checks that the binaries can run on this host, if
///    the targets were detected from it.
async fn download_extract_and_verify(
    found: &mut dyn Found,
    find_bins: &dyn FindBins,
    data: &Data,
    target_data: &TargetData,
    package_info: &PackageInfo,
    desired_targets: &DesiredTargets,
) -> Result<Box<dyn Bins>> {
    if let Some(name) = target_data.meta.binary.keys().find(|name| {
        !package_info
            .binaries
            .iter()
            .any(|bin| bin.name == name.as_str())
    }) {
        bail!(message!(
            "`binary.{name}` is set, but the crate has no binary named {name}"
        ));
    }

    // Download and extract it, unless another crate did already. If that
    // fails, then ignore this fetcher.
    let bins = {
        let packages = found.fetch().await?;
        for package in &packages {
            // Without its `meta`, whose `pkg_url` can have credentials.
            debug!(bin = ?package.bin, "package = {:#?}", package.files);
        }
        find_bins.find_bins(data, target_data, &packages)?
    };

    for (bin, source) in bins.sources() {
        if let Err(reason) = desired_targets.check_binary(source).await {
            let target = &target_data.target;
            bail!(message!(
                "{bin} for {target} can't run on this system: {reason} \
                 (pass `--targets {target}` to install it anyway)"
            ));
        }
    }

    Ok(bins)
}

/// Whether the user asked for `bin`, with `--bin`.
fn is_requested(bins: &Option<Vec<CompactString>>, bin: &BinInfo) -> bool {
    bins.as_ref().is_none_or(|bins| bins.contains(&bin.name))
}

struct PackageInfo {
    meta: PkgMeta,
    binaries: Vec<BinInfo>,
    name: CompactString,
    version_str: CompactString,
    source: CrateSource,
    version: Version,
    /// Publish time (RFC 3339) from the registry index, if known
    pubtime: Option<CompactString>,
    repo: Option<String>,
    /// See [`CrateManifest::dir`].
    dir: Option<PathBuf>,
    overrides: PkgOverrides,
}

impl PackageInfo {
    /// Return `None` if already up-to-date.
    async fn resolve(
        opts: &Options,
        name: CompactString,
        curr_version: Option<Version>,
        version_req: &VersionReq,
    ) -> Result<Option<Self>> {
        let source_type = opts.registry.source_type();
        let (find_exit, manifest_exit) = match source_type {
            SourceType::Git => (Exit::Git, Exit::LoadManifestFromWorkspace),
            SourceType::Path => (
                Exit::LoadManifestFromWorkspace,
                Exit::LoadManifestFromWorkspace,
            ),
            SourceType::Registry | SourceType::Sparse => (Exit::Registry, Exit::Registry),
        };
        let found = opts
            .registry
            .find_crate(&name, version_req)
            .await
            .or_raise_err(find_exit)?;

        // The registry index already says which version would be
        // installed, so don't download the crate just to find out
        // it is up to date.
        if let Some(curr_version) = &curr_version
            && let Some(version) = found.version()
            && Version::parse(version).is_ok_and(|v| v == *curr_version)
        {
            info!(
                "{} v{curr_version} is already installed, use --force to override",
                name
            );
            return Ok(None);
        }

        let source = found.source();
        let pubtime = found.pubtime().map(CompactString::from);
        // `--git` and `--manifest-path` give one manifest, so there is
        // no other version to pick.
        let is_workspace = matches!(source_type, SourceType::Git | SourceType::Path);
        let manifest = found.fetch_manifest().await.or_raise_err(manifest_exit)?;

        let CrateManifest {
            version: manifest_version,
            repository: repo,
            mut meta,
            bins: binaries,
            mut dir,
        } = manifest;

        let new_version = if !is_workspace {
            manifest_version
        } else if let Some(version) = exact_version_req(version_req) {
            if !version_req.matches(&manifest_version) {
                // It has the source of another version.
                dir = None;
            }
            version
        } else {
            if !version_req.matches(&manifest_version) {
                warn!(
                    "{name}: ignoring version requirement {version_req}, \
                     the manifest found has version {manifest_version}"
                );
            }
            manifest_version
        };

        if let Some(curr_version) = curr_version
            && new_version == curr_version
        {
            info!(
                "{} v{curr_version} is already installed, use --force to override",
                name
            );
            return Ok(None);
        }

        // Bin names come from the crate publisher and are later joined onto
        // the install path, so reject anything that is not a plain file name
        // before downloading anything.
        if let Some(bin) = binaries.iter().find(|bin| !is_valid_bin_name(&bin.name)) {
            bail!(Exit::BinFile.with(message!(
                "invalid bin name {:?}: must be a plain file name",
                bin.name
            )));
        }

        // Check binaries
        if binaries.is_empty() {
            Err(Exn::from(Exit::UnspecifiedBinaries))
        } else {
            Ok(Some(Self {
                overrides: mem::take(&mut meta.overrides),
                meta,
                binaries,
                name,
                source,
                version_str: new_version.to_compact_string(),
                version: new_version,
                pubtime,
                repo,
                dir,
            }))
        }
    }
}

fn exact_version_req(version_req: &VersionReq) -> Option<Version> {
    match version_req.comparators.as_slice() {
        [
            Comparator {
                op: ComparatorOp::Exact,
                major,
                minor: Some(minor),
                patch: Some(patch),
                pre,
            },
        ] => Some(Version {
            major: *major,
            minor: *minor,
            patch: *patch,
            pre: pre.clone(),
            build: Default::default(),
        }),
        _ => None,
    }
}
