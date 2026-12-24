use std::{iter, mem, path::Path, str::FromStr, sync::Arc};

use binstalk_types::{
    cargo_toml_binstall::{BinaryMeta, Strategy, host_glibc_has},
    crate_info::{CrateSource, PkgUrlHint, SourceType},
};
use compact_str::{CompactString, ToCompactString};
use detect_targets::compat::{MAX_GLIBC_VERSIONS, available_glibc_versions};
use futures_util::future;
use itertools::Itertools;
use maybe_owned::MaybeOwned;
use normalize_path::NormalizePath;
use semver::{Comparator, Op as ComparatorOp, Version, VersionReq};
use tokio::time::timeout;
use tracing::{Instrument, debug, info, info_span, warn};
use url::Url;

use crate::{
    DesiredTargets, bins,
    errors::{
        Exit, Exn, FrameExt, IoResultExt, JoinResultExt, Result, ResultExt, bail, crate_context,
        is_user_abort, message,
    },
    fetchers::{BinInfo, Data, Fetcher, Found, TargetData},
    helpers::{
        cargo_toml::Manifest,
        cargo_toml_workspace::load_manifest_from_workspace,
        remote::Client,
        target_triple::TargetTriple,
        tasks::{AutoAbortJoinHandle, spawn_blocking},
    },
    manifests::cargo_toml_binstall::{Meta, PkgMeta, PkgOverrides},
    ops::{CargoTomlFetchOverride, Options},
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

/// * `pkg_url_hint` - the target and [`PkgUrlHint`] the installed version was
///   found with, if any, see [`Data::with_pkg_url_hint`].
pub fn resolve(
    opts: Arc<Options>,
    crate_name: CrateName,
    curr_version: Option<Version>,
    pkg_url_hint: Option<(CompactString, PkgUrlHint)>,
) -> impl Future<Output = Result<Resolution>> {
    // Not `#[instrument]`: it awaits the future at two places, with and
    // without the span, and `resolve_inner` got compiled once for each.
    async move {
        let crate_name_name = crate_name.name.clone();
        resolve_inner(opts, crate_name, curr_version, pkg_url_hint)
            .await
            .map_err(|err| crate_context(err, crate_name_name))
    }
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

    let Some(package_info) = PackageInfo::resolve(
        &opts,
        crate_name.name,
        curr_version,
        &version_req,
        opts.client.clone(),
    )
    .await?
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

            let target_related_info = TargetTriple::from_str(target)?;

            let mut cfgs = target_related_info.cfgs();
            cfgs.extend(host_glibc);
            let meta = package_info.meta.merge_overrides(
                iter::once(&opts.cli_overrides).chain(package_info.overrides.get_matching(
                    target,
                    &cfgs,
                    &opts.binstall_version,
                )),
            );

            debug!("Found metadata: {meta:?}");

            Ok(Arc::new(TargetData {
                target: target.clone(),
                meta,
                target_related_info,
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    let resolvers = &opts.resolvers;

    let gh_api_client = opts.gh_api_client.get().await?;

    // The binaries the user asked for, for a `pkg-url` with one package per
    // binary, or packages named after them.
    let bin_infos: Vec<BinInfo> = package_info
        .binaries
        .iter()
        .filter(|bin| is_requested(&opts.bins, bin))
        .map(|bin| BinInfo {
            name: bin.name.as_str().into(),
            required_features: bin
                .required_features
                .iter()
                .map(|feature| feature.as_str().into())
                .collect(),
        })
        .collect();

    let data = Data::new(
        opts.fetch_context.clone(),
        package_info.name.clone(),
        package_info.version_str.clone(),
        package_info.repo.clone(),
    )
    .with_bins(bin_infos)
    .with_pubtime(package_info.pubtime.clone());
    let data = Arc::new(match pkg_url_hint {
        Some((target, hint)) => data.with_pkg_url_hint(target, hint),
        None => data,
    });

    let handles: Vec<Arc<dyn Fetcher>> = resolvers
        .iter()
        .cartesian_product(&desired_targets)
        .filter_map(|(f, target_data)| {
            let fetcher = f(
                opts.client.clone(),
                gh_api_client.clone(),
                data.clone(),
                target_data.clone(),
                opts.signature_policy,
                !opts.disable_telemetry,
            );

            if let Some(disabled_strategies) = target_data.meta.disabled_strategies.as_deref()
                && disabled_strategies.contains(&fetcher.strategy())
            {
                return None;
            }

            Some(fetcher)
        })
        .collect();

    for fetcher in &handles {
        let mut found = match timeout(opts.maximum_resolution_timeout, fetcher.clone().find()).await
        {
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

        // Generate temporary binary path
        let bin_path = opts.temp_dir.join(format!(
            "bin-{}-{}-{}",
            package_info.name,
            found.target(),
            fetcher.fetcher_name()
        ));

        let ret = download_extract_and_verify(
            found.as_mut(),
            &bin_path,
            &package_info,
            &opts.install_path,
            opts.no_symlinks,
            &opts.desired_targets,
        )
        .await;

        match ret {
            Ok(bin_files) if !bin_files.is_empty() => {
                return Ok(Resolution::Fetch(Box::new(ResolutionFetch {
                    found,
                    new_version: package_info.version,
                    pubtime: package_info.pubtime,
                    name: package_info.name,
                    version_req: version_req_str,
                    source: package_info.source,
                    bin_files,
                })));
            }
            Ok(_) => warn!(
                "Error when checking binaries provided by fetcher {}: \
                The fetcher does not provide any optional binary",
                found.source_name(),
            ),
            Err(err) if is_user_abort(err.frame()) => return Err(err),
            Err(err) => warn!(
                "Error while downloading and extracting from fetcher {}: {}",
                found.source_name(),
                err.display_chain()
            ),
        }
    }

    if !opts.cargo_install_fallback {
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

    Ok(Resolution::InstallFromSource(ResolutionSource {
        name: package_info.name,
        version: package_info.version_str,
        pubtime: package_info.pubtime,
    }))
}

/// Fetch the package `found` found and the bin files to install from it.
///
///  * `found` - What a fetcher's `find()` returned.
///  * `desired_targets` - checks that the binaries can run on this host, if
///    the targets were detected from it.
///
/// Can return empty Vec if all `BinFile` is optional and does not exist
/// in the archive downloaded.
async fn download_extract_and_verify(
    found: &mut dyn Found,
    bin_path: &Path,
    package_info: &PackageInfo,
    install_path: &Path,
    no_symlinks: bool,
    desired_targets: &DesiredTargets,
) -> Result<Vec<bins::BinFile>> {
    if let Some(name) = found.target_meta().binary.keys().find(|name| {
        !package_info
            .binaries
            .iter()
            .any(|bin| bin.name == name.as_str())
    }) {
        bail!(bins::Error::UnknownBinary(name.clone()));
    }

    // Download and extract it next to `bin_path`, unless another crate did
    // already. If that fails, then ignore this fetcher.
    let bin_files = found
        .fetch_bins(bin_path, install_path, no_symlinks)
        .await?;

    bins::check_aliases_unique(&bin_files)?;

    // Bins that are links to these are of the same file, so need no check.
    for bin_file in &bin_files {
        if let Err(reason) = desired_targets.check_binary(bin_file.source()).await {
            let (bin, target) = (&bin_file.base_name, found.target());
            bail!(message!(
                "{bin} for {target} can't run on this system: {reason} \
                 (pass `--targets {target}` to install it anyway)"
            ));
        }
    }

    Ok(bin_files)
}

/// Whether the user asked for `bin`, with `--bin`.
fn is_requested(bins: &Option<Vec<CompactString>>, bin: &Bin) -> bool {
    bins.as_ref()
        .is_none_or(|bins| bins.iter().any(|b| b == bin.name))
}

struct PackageInfo {
    meta: PkgMeta,
    binaries: Vec<Bin>,
    name: CompactString,
    version_str: CompactString,
    source: CrateSource,
    version: Version,
    /// Publish time (RFC 3339) from the registry index, if known
    pubtime: Option<CompactString>,
    repo: Option<String>,
    overrides: PkgOverrides,
}

struct Bin {
    name: String,
    required_features: Vec<String>,
}

impl PackageInfo {
    /// Return `None` if already up-to-date.
    async fn resolve(
        opts: &Options,
        name: CompactString,
        curr_version: Option<Version>,
        version_req: &VersionReq,
        client: Client,
    ) -> Result<Option<Self>> {
        use CargoTomlFetchOverride::*;

        // Fetch crate via crates.io, git, or use a local manifest path
        let (manifest, source, pubtime) = match opts.cargo_toml_fetch_override.as_ref() {
            Some(Path(manifest_path)) => (
                spawn_blocking({
                    let manifest_path = manifest_path.clone();
                    let name = name.clone();

                    move || load_manifest_path(manifest_path, &name)
                })
                .await?,
                CrateSource {
                    source_type: SourceType::Path,
                    url: MaybeOwned::Owned(path_source_url(manifest_path)?),
                },
                None,
            ),
            #[cfg(feature = "git")]
            Some(Git(git_url, reference)) => {
                use crate::helpers::git::{GitCancellationToken, Repository as GitRepository};

                let cancellation_token = GitCancellationToken::default();
                // Cancel git operation if the future is cancelled (dropped).
                let cancel_on_drop = cancellation_token.clone().cancel_on_drop();

                let (ret, commit_hash) = spawn_blocking({
                    let git_url = git_url.clone();
                    let reference = reference.clone();
                    let name = name.clone();
                    move || {
                        let dir = binstalk_types::TempDir::new().or_raise_io()?;
                        let repo = GitRepository::shallow_clone_reference(
                            git_url,
                            dir.as_ref(),
                            reference.as_borrowed(),
                            Some(cancellation_token),
                        )
                        .or_raise_err(Exit::Git)?;

                        Ok((
                            load_manifest_from_workspace(dir.as_ref(), &name)
                                .or_raise_err(Exit::LoadManifestFromWorkspace)?,
                            repo.get_head_commit_hash().or_raise_err(Exit::Git)?,
                        ))
                    }
                })
                .await?;

                // Git operation done, disarm it
                cancel_on_drop.disarm();

                (
                    ret,
                    CrateSource::new(
                        SourceType::Git,
                        git_source_url(git_url, reference.as_borrowed(), commit_hash)?,
                    ),
                    None,
                )
            }
            None => {
                let matched =
                    Box::pin(opts.registry.find_crate_matched(client, &name, version_req))
                        .await
                        .or_raise_err(Exit::Registry)?;

                // The registry index already says which version would be
                // installed, so don't download the crate just to find out
                // it is up to date.
                if let Some(curr_version) = &curr_version
                    && Version::parse(matched.version()).is_ok_and(|v| v == *curr_version)
                {
                    info!(
                        "{} v{curr_version} is already installed, use --force to override",
                        name
                    );
                    return Ok(None);
                }

                let pubtime = matched.pubtime().map(CompactString::from);
                let manifest = Box::pin(matched.fetch_manifest())
                    .await
                    .or_raise_err(Exit::Registry)?;

                (
                    manifest,
                    opts.registry.crate_source().or_raise_err(Exit::UrlParse)?,
                    pubtime,
                )
            }
        };

        let Some(mut package) = manifest.package else {
            return Err(Exit::CargoTomlMissingPackage.with(message!(
                "Cargo.toml of crate {name} does not have section \"Package\""
            )));
        };

        let manifest_version_str = package.version().to_compact_string();
        let (new_version_str, new_version) = if opts.cargo_toml_fetch_override.is_some() {
            if let Some(version) = exact_version_req(version_req) {
                (version.to_compact_string(), version)
            } else {
                let (version_str, version) = parse_package_version(manifest_version_str)?;
                // `--git` and `--manifest-path` give one manifest, so there is
                // no other version to pick.
                if !version_req.matches(&version) {
                    warn!(
                        "{name}: ignoring version requirement {version_req}, \
                         the manifest found has version {version}"
                    );
                }
                (version_str, version)
            }
        } else {
            parse_package_version(manifest_version_str)?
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

        let (mut meta, binaries): (_, Vec<Bin>) = (
            package
                .metadata
                .take()
                .and_then(|m| m.binstall)
                .unwrap_or_default(),
            manifest
                .bin
                .into_iter()
                .filter_map(|p| {
                    p.name.map(|name| Bin {
                        name,
                        required_features: p.required_features,
                    })
                })
                .collect(),
        );

        // Bin names come from the crate publisher and are later joined onto
        // the install path, so reject anything that is not a plain file name
        // before downloading anything.
        if let Some(bin) = binaries
            .iter()
            .find(|bin| !bins::is_valid_bin_name(&bin.name))
        {
            return Err(bins::Error::InvalidBinName(bin.name.as_str().into()))
                .or_raise_err(Exit::BinFile);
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
                version_str: new_version_str,
                version: new_version,
                pubtime,
                repo: package.repository().map(ToString::to_string),
            }))
        }
    }
}

fn parse_package_version(version_str: CompactString) -> Result<(CompactString, Version)> {
    let version = match Version::parse(&version_str) {
        Ok(version) => version,
        Err(err) => {
            return Err(Exit::VersionParse.with(message!(
                "version string '{version_str}' is not semver: {err}"
            )));
        }
    };

    Ok((version_str, version))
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

/// The source url of a crate installed with `--manifest-path`, like the one
/// cargo writes to `.crates.toml` for `cargo install --path`: the absolute
/// path of the directory.
fn path_source_url(manifest_path: &Path) -> Result<Url> {
    // Like cargo, without resolving symlinks.
    let mut path = std::path::absolute(manifest_path)
        .or_raise_io()?
        .normalize();
    if path.is_file() {
        path.pop();
    }

    Url::from_file_path(&path).map_err(|()| {
        Exit::Io.with(message!(
            "{} cannot be written as a file url",
            path.display()
        ))
    })
}

/// The source url of a crate installed from git, in the format cargo writes
/// to `.crates.toml`: `{url}?branch={branch}#{commit}` (or `tag=`/`rev=`,
/// nothing for the default branch).
#[cfg(feature = "git")]
fn git_source_url(
    git_url: &crate::helpers::git::GitUrl,
    reference: crate::helpers::git::GitReference<'_>,
    commit_hash: impl std::fmt::Display,
) -> Result<Url> {
    use crate::helpers::git::GitReference::*;

    // `url::ParseError` does not include the url, which may hold credentials.
    let mut url = Url::parse(&git_url.unredacted().to_string()).or_raise_err(Exit::UrlParse)?;
    let query = match reference {
        Branch(branch) => Some(("branch", branch)),
        Tag(tag) => Some(("tag", tag)),
        Rev(rev) => Some(("rev", rev)),
        _ => None,
    };
    if let Some((key, value)) = query {
        url.query_pairs_mut().append_pair(key, value);
    }
    url.set_fragment(Some(&commit_hash.to_string()));
    Ok(url)
}

/// Load binstall metadata from the crate `Cargo.toml` at the provided path
///
/// This is a blocking function.
pub fn load_manifest_path<P: AsRef<Path>, N: AsRef<str>>(
    manifest_path: P,
    name: N,
) -> Result<Manifest<Meta>> {
    fn inner(manifest_path: &Path, crate_name: &str) -> Result<Manifest<Meta>> {
        debug!(
            "Reading crate {crate_name} manifest at local path: {}",
            manifest_path.display()
        );

        // Load and parse manifest (this checks file system for binary output names)
        let manifest = load_manifest_from_workspace(manifest_path, crate_name)
            .or_raise_err(Exit::LoadManifestFromWorkspace)?;

        // Return metadata
        Ok(manifest)
    }

    inner(manifest_path.as_ref(), name.as_ref())
}

#[cfg(test)]
mod path_source_tests {
    use super::*;

    #[test]
    fn path_source_url_is_the_absolute_dir() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let manifest = dir.path().join("foo-Cargo.toml");
        std::fs::write(&manifest, "").unwrap();
        let expected = Url::from_file_path(dir.path()).unwrap();

        assert_eq!(path_source_url(dir.path()).unwrap(), expected);
        assert_eq!(path_source_url(&manifest).unwrap(), expected);
        assert_eq!(
            path_source_url(&dir.path().join("sub/../foo-Cargo.toml")).unwrap(),
            expected
        );

        // Tests run in the dir of the crate.
        assert_eq!(
            path_source_url(Path::new("Cargo.toml")).unwrap(),
            Url::from_file_path(std::env::current_dir().unwrap()).unwrap()
        );
    }
}

#[cfg(all(test, feature = "git"))]
mod tests {
    use super::*;
    use crate::helpers::git::{GitReference, GitUrl};

    #[test]
    fn git_source_url_matches_cargo() {
        let url: GitUrl = "https://github.com/cargo-bins/cargo-binstall"
            .parse()
            .unwrap();
        let commit = "0123456789abcdef0123456789abcdef01234567";

        for (reference, expected) in [
            (GitReference::DefaultBranch, ""),
            (GitReference::Branch("main"), "?branch=main"),
            (GitReference::Tag("v1.0.0"), "?tag=v1.0.0"),
            (GitReference::Rev("abc123"), "?rev=abc123"),
            (GitReference::Branch("a b/c&d"), "?branch=a+b%2Fc%26d"),
        ] {
            assert_eq!(
                git_source_url(&url, reference, commit).unwrap().as_str(),
                format!("https://github.com/cargo-bins/cargo-binstall{expected}#{commit}"),
                "{reference:?}"
            );
        }
    }
}
