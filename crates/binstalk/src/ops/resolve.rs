use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    io, iter, mem,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

use binstalk_types::{
    cargo_toml_binstall::{BinaryMeta, Strategy},
    crate_info::{CrateSource, PkgUrlHint, SourceType},
};
use compact_str::{CompactString, ToCompactString};
use itertools::Itertools;
use leon::Template;
use maybe_owned::MaybeOwned;
use normalize_path::NormalizePath;
use semver::{Comparator, Op as ComparatorOp, Version, VersionReq};
use tokio::{task::spawn_blocking, time::timeout};
use tracing::{Instrument, debug, error, info, info_span, warn};
use url::Url;

use crate::{
    DesiredTargets, bins,
    errors::{BinstallError, VersionParseError},
    fetchers::{BinInfo, Data, Fetcher, Found, TargetArchOverride, TargetData},
    helpers::{
        cargo_toml::Manifest,
        cargo_toml_workspace::load_manifest_from_workspace,
        download::{ExtractedFile, ExtractedFiles},
        remote::Client,
        target_triple::TargetTriple,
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
) -> impl Future<Output = Result<Resolution, BinstallError>> {
    // Not `#[instrument]`: it awaits the future at two places, with and
    // without the span, and `resolve_inner` got compiled once for each.
    async move {
        let crate_name_name = crate_name.name.clone();
        resolve_inner(opts, crate_name, curr_version, pkg_url_hint)
            .await
            .map_err(|err| err.crate_context(crate_name_name))
    }
    .instrument(info_span!("resolve"))
}

async fn resolve_inner(
    opts: Arc<Options>,
    crate_name: CrateName,
    curr_version: Option<Version>,
    pkg_url_hint: Option<(CompactString, PkgUrlHint)>,
) -> Result<Resolution, BinstallError> {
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

    let desired_targets = opts
        .desired_targets
        .get()
        .await
        .iter()
        .map(|target| {
            debug!("Building metadata for target: {target}");

            let target_related_info = TargetTriple::from_str(target)?;

            let cfgs = target_related_info.cfgs();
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
        .collect::<Result<Vec<_>, BinstallError>>()?;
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
            optional: !bin.required_features.is_empty(),
        })
        .collect();

    let data = Data::new(
        opts.fetch_context.clone(),
        package_info.name.clone(),
        package_info.version_str.clone(),
        package_info.repo.clone(),
    )
    .with_bins(bin_infos);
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
                    err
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
            &opts.bins,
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
            Err(BinstallError::UserAbort) => return Err(BinstallError::UserAbort),
            Err(err) => warn!(
                "Error while downloading and extracting from fetcher {}: {}",
                found.source_name(),
                err
            ),
        }
    }

    if !opts.cargo_install_fallback {
        return Err(BinstallError::NoFallbackToCargoInstall);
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
        return Err(BinstallError::NoFallbackToCargoInstall);
    }

    fn has_aliases<'a>(mut binary: impl Iterator<Item = &'a BinaryMeta>) -> bool {
        binary.any(|bin_meta| !bin_meta.aliases.is_empty())
    }

    // `cargo install` installs and records the binaries itself, so aliases
    // created next to them would not be removed by `cargo uninstall`.
    if has_aliases(opts.cli_overrides.binary.values()) {
        // The user asked for them explicitly with `--aliases`.
        return Err(BinstallError::CargoInstallDoesNotSupportAliases);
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
    bins: &Option<Vec<CompactString>>,
    desired_targets: &DesiredTargets,
) -> Result<Vec<bins::BinFile>, BinstallError> {
    // Download and extract it next to `bin_path`, unless another crate did
    // already. If that fails, then ignore this fetcher.
    let packages = found.fetch_and_extract(bin_path).await?;
    debug!("packages = {packages:#?}");

    let mut bin_files = Vec::with_capacity(package_info.binaries.len());

    for package in packages {
        // The binaries in this package: all of them, or its own one.
        let binaries = package_info
            .binaries
            .iter()
            .filter(|bin| package.bin.as_deref().is_none_or(|name| name == bin.name))
            .collect::<Vec<_>>();
        let extracted = &package.extracted;

        bin_files.extend(collect_bin_files(
            found,
            package_info,
            &binaries,
            bins,
            package.meta,
            install_path,
            no_symlinks,
            extracted.files(),
        )?);
    }

    bins::check_aliases_unique(&bin_files)?;

    // Bins that are links to these are of the same file, so need no check.
    for bin_file in &bin_files {
        if let Err(reason) = desired_targets.check_binary(bin_file.source()).await {
            return Err(BinstallError::IncompatibleBinary {
                bin: bin_file.base_name.clone(),
                target: found.target().into(),
                reason,
            });
        }
    }

    Ok(bin_files)
}

/// Whether the user asked for `bin`, with `--bin`.
fn is_requested(bins: &Option<Vec<CompactString>>, bin: &Bin) -> bool {
    bins.as_ref()
        .is_none_or(|bins| bins.iter().any(|b| b == bin.name))
}

/// The bin files of `binaries` requested with `bins`, found in the package.
/// A missing one is an error, unless it is optional.
#[allow(clippy::too_many_arguments)]
fn collect_bin_files(
    found: &dyn Found,
    package_info: &PackageInfo,
    binaries: &[&Bin],
    bins: &Option<Vec<CompactString>>,
    meta: PkgMeta,
    install_path: &Path,
    no_symlinks: bool,
    extracted_files: &ExtractedFiles,
) -> Result<Vec<bins::BinFile>, BinstallError> {
    // `bin-dir` must use the same `{ target-arch }` as the URL the package
    // was found at.
    let target_related_info = TargetArchOverride {
        values: &found.target_data().target_related_info,
        target_arch: found.resolved_target_arch(),
    };

    // List files to be installed
    // based on those found via Cargo.toml
    let bin_data = bins::Data {
        name: &package_info.name,
        target: found.target(),
        version: &package_info.version_str,
        repo: package_info.repo.as_deref(),
        meta,
        install_path,
        target_related_info: &target_related_info,
    };

    let bin_dir = bin_data
        .meta
        .bin_dir
        .as_deref()
        .map(Cow::Borrowed)
        .unwrap_or_else(|| {
            let sole_root_dir = extracted_files
                .get_dir(Path::new("."))
                .and_then(|names| names.exactly_one().ok())
                .filter(|name| extracted_files.get_dir(Path::new(name)).is_some())
                .and_then(|name| name.to_str());
            bins::infer_bin_dir_template(
                &bin_data,
                &mut |p| extracted_files.get_dir(p).is_some(),
                sole_root_dir,
            )
        });

    let template = Template::parse(&bin_dir)?;

    if let Some(name) = bin_data.meta.binary.keys().find(|name| {
        !package_info
            .binaries
            .iter()
            .any(|bin| bin.name == name.as_str())
    }) {
        return Err(bins::Error::UnknownBinary(name.clone()).into());
    }

    let name = &package_info.name;
    let mut bin_files = Vec::with_capacity(binaries.len());
    // skip binaries that were not requested by user
    for bin in binaries.iter().filter(|bin| is_requested(bins, bin)) {
        let aliases = bin_data
            .meta
            .binary
            .get(bin.name.as_str())
            .map(|bin_meta| &*bin_meta.aliases)
            .unwrap_or_default();
        let res = bins::BinFile::new(
            &bin_data,
            bin.name.as_str(),
            &template,
            &mut |p| extracted_files.get_dir(p).is_some(),
            &mut |p| extracted_files.stored_file(p),
            no_symlinks,
            aliases,
        );
        let err = match res {
            Ok(bin_file) => {
                bin_files.push(bin_file);
                continue;
            }
            Err(err @ bins::Error::BinFileNotFound(_)) => err,
            Err(err) => return Err(err.into()),
        };

        let required_features = &bin.required_features;
        let bin_name = bin.name.as_str();
        if required_features.is_empty() {
            error!(
                "When resolving {name} bin {bin_name} is not found. \
This binary is not optional so it must be included in the archive, please contact with \
upstream to fix this issue."
            );
            // This bin is not optional, error
            return Err(err.into());
        }
        // Optional, print a warning and continue.
        let features = required_features.iter().format(",");
        warn!(
            "When resolving {name} bin {bin_name} is not found. \
But since it requires features {features}, this bin is ignored."
        );
    }

    let mut source_set = BTreeSet::new();

    for bin in &bin_files {
        if !source_set.insert(&bin.archive_source_path) {
            return Err(BinstallError::DuplicateSourceFilePath {
                path: bin.archive_source_path.clone(),
            });
        }
    }

    Ok(link_bin_files(bin_files, extracted_files))
}

/// `bin_files`, with each one that is a link to another one in the package
/// added to that one with [`bins::BinFile::add_link`] instead.
///
/// Bins that lead to the same file, which is not a bin itself, such as
/// links to a multicall binary that is not installed, are added to the
/// first of them, as hard links if they are not links themselves.
fn link_bin_files(
    bin_files: Vec<bins::BinFile>,
    extracted_files: &ExtractedFiles,
) -> Vec<bins::BinFile> {
    let mut links = vec![Vec::new(); bin_files.len()];
    let mut is_link = vec![false; bin_files.len()];
    // By the path that `get_file` finds them at, as the links lead there.
    let bin_at: HashMap<PathBuf, usize> = (bin_files.iter())
        .enumerate()
        .filter_map(|(i, bin)| Some((extracted_files.entry_path(&bin.archive_source_path)?, i)))
        .collect();
    let mut first_bin_of = HashMap::new();
    for (i, bin) in bin_files.iter().enumerate() {
        let Some((kind, to)) = link_target(extracted_files, &bin.archive_source_path, |path| {
            bin_at.get(&*extracted_files.entry_path(path)?).copied()
        }) else {
            continue;
        };
        let to = match to {
            LinkTarget::Bin(to) => to,
            LinkTarget::Stored(stored) => {
                let first = *first_bin_of.entry(stored).or_insert(i);
                if first == i {
                    continue;
                }
                first
            }
        };
        links[to].push((kind, i));
        is_link[i] = true;
    }
    drop(bin_at);

    fn take(
        i: usize,
        bin_files: &mut [Option<bins::BinFile>],
        links: &[Vec<(bins::LinkKind, usize)>],
    ) -> Option<bins::BinFile> {
        let mut bin = bin_files[i].take()?;
        for &(kind, link) in &links[i] {
            if let Some(link) = take(link, bin_files, links) {
                bin.add_link(kind, link);
            }
        }
        Some(bin)
    }

    let mut bin_files: Vec<_> = bin_files.into_iter().map(Some).collect();
    // Links lead to a file, so they can't make a loop, but any bin not taken
    // with the others is kept anyway.
    (0..bin_files.len())
        .filter(|&i| !is_link[i])
        .chain(0..bin_files.len())
        .filter_map(|i| take(i, &mut bin_files, &links))
        .collect()
}

/// Where a link in the package leads, as [`link_target`] finds it.
enum LinkTarget {
    /// The bin with this index.
    Bin(usize),
    /// The file stored here, with no bin on the way to it.
    Stored(PathBuf),
}

/// Where `path` in the package leads, following links, at most as many as
/// [`ExtractedFiles::MAX_SYMLINKS`]: the first bin on the way, by `bin_at`,
/// or else the file it is stored as, and how `path` itself is a link, a hard
/// link if it is the file itself.
fn link_target<'a>(
    extracted_files: &'a ExtractedFiles,
    mut path: &'a Path,
    bin_at: impl Fn(&Path) -> Option<usize>,
) -> Option<(bins::LinkKind, LinkTarget)> {
    let mut kind = None;
    for _ in 0..=ExtractedFiles::MAX_SYMLINKS {
        let (link_kind, to) = match extracted_files.get_file(path)? {
            ExtractedFile::RegularFile(stored) => {
                let kind = kind.unwrap_or(bins::LinkKind::HardLink);
                return Some((kind, LinkTarget::Stored(stored)));
            }
            ExtractedFile::Symlink(to) => (bins::LinkKind::Symlink, to),
            ExtractedFile::HardLink(to) => (bins::LinkKind::HardLink, to),
        };
        let link_kind = *kind.get_or_insert(link_kind);
        if let Some(bin) = bin_at(to) {
            return Some((link_kind, LinkTarget::Bin(bin)));
        }
        path = to;
    }
    None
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
    ) -> Result<Option<Self>, BinstallError> {
        use CargoTomlFetchOverride::*;

        // Fetch crate via crates.io, git, or use a local manifest path
        let (manifest, source, pubtime) = match opts.cargo_toml_fetch_override.as_ref() {
            Some(Path(manifest_path)) => (
                spawn_blocking({
                    let manifest_path = manifest_path.clone();
                    let name = name.clone();

                    move || load_manifest_path(manifest_path, &name)
                })
                .await??,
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
                        let dir = binstalk_types::TempDir::new()?;
                        let repo = GitRepository::shallow_clone_reference(
                            git_url,
                            dir.as_ref(),
                            reference.as_borrowed(),
                            Some(cancellation_token),
                        )?;

                        Ok::<_, BinstallError>((
                            load_manifest_from_workspace(dir.as_ref(), &name)
                                .map_err(BinstallError::from)?,
                            repo.get_head_commit_hash()?,
                        ))
                    }
                })
                .await??;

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
                    Box::pin(opts.registry.find_crate_matched(client, &name, version_req)).await?;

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
                let manifest = Box::pin(matched.fetch_manifest()).await?;

                (manifest, opts.registry.crate_source()?, pubtime)
            }
        };

        let Some(mut package) = manifest.package else {
            return Err(BinstallError::CargoTomlMissingPackage(name));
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
            return Err(bins::Error::InvalidBinName(bin.name.as_str().into()).into());
        }

        // Check binaries
        if binaries.is_empty() {
            Err(BinstallError::UnspecifiedBinaries)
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

fn parse_package_version(
    version_str: CompactString,
) -> Result<(CompactString, Version), BinstallError> {
    let version = match Version::parse(&version_str) {
        Ok(version) => version,
        Err(err) => {
            return Err(Box::new(VersionParseError {
                v: version_str,
                err,
            })
            .into());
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
fn path_source_url(manifest_path: &Path) -> Result<Url, BinstallError> {
    // Like cargo, without resolving symlinks.
    let mut path = std::path::absolute(manifest_path)?.normalize();
    if path.is_file() {
        path.pop();
    }

    Url::from_file_path(&path).map_err(|()| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} cannot be written as a file url", path.display()),
        )
        .into()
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
) -> Result<Url, BinstallError> {
    use crate::helpers::git::GitReference::*;

    let mut url = Url::parse(&git_url.unredacted().to_string())?;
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
) -> Result<Manifest<Meta>, BinstallError> {
    fn inner(manifest_path: &Path, crate_name: &str) -> Result<Manifest<Meta>, BinstallError> {
        debug!(
            "Reading crate {crate_name} manifest at local path: {}",
            manifest_path.display()
        );

        // Load and parse manifest (this checks file system for binary output names)
        let manifest = load_manifest_from_workspace(manifest_path, crate_name)?;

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

#[cfg(test)]
mod link_tests {
    use super::*;
    use crate::helpers::download::{EntryName, ExtractDir, ExtractFs, UnpackLimit};

    struct NoValues;
    impl leon::Values for NoValues {
        fn get_value(&self, _key: &str) -> Option<Cow<'_, str>> {
            None
        }
    }

    /// The bins `bins` of a package with symlinks and a hard link to a
    /// multicall binary, at `bin-dir`, linked, as the names of each bin and
    /// its links.
    fn linked(bins: &[&str], bin_dir: &str) -> Vec<String> {
        let tmp = binstalk_types::TempDir::new().unwrap();
        let name = |name: &str| EntryName::new(Path::new(name)).unwrap();
        let mut dir = ExtractDir::new(&tmp.path().join("pkg"), UnpackLimit::DEFAULT);
        for file in ["multi", "cat"] {
            dir.write_file(&name(&format!("pkg-1.0/{file}")), &mut &b"bin"[..])
                .unwrap();
        }
        for (link, to) in [
            ("pkg", "pkg-1.0"),
            ("pkg-1.0/ls", "pkg-1.0/multi"),
            ("pkg-1.0/rm", "pkg-1.0/ls"),
            ("pkg-1.0/hidden", "pkg-1.0/multi"),
            ("pkg-1.0/other", "pkg-1.0/hidden"),
        ] {
            dir.symlink(&name(link), &name(to)).unwrap();
        }
        dir.hard_link(&name("pkg-1.0/cp"), &name("pkg-1.0/multi"))
            .unwrap();
        let files = dir.into_extracted_files();

        let data = bins::Data {
            name: "multicall",
            target: "x86_64-unknown-linux-gnu",
            version: "1.0.0",
            repo: None,
            meta: PkgMeta::default(),
            install_path: &tmp.path().join("bin"),
            target_related_info: &NoValues,
        };
        let tt = Template::parse(bin_dir).unwrap();
        let bin_files = bins.iter().map(|bin| {
            bins::BinFile::new(
                &data,
                bin,
                &tt,
                &mut |_| false,
                &mut |p| files.stored_file(p),
                true,
                &[],
            )
            .unwrap()
        });

        fn tree(bin: &bins::BinFile) -> String {
            let links = bin
                .links()
                .iter()
                .map(|(kind, link)| format!("{kind:?} {}", tree(link)));
            format!("{}[{}]", bin.base_name, links.format(", "))
        }
        link_bin_files(bin_files.collect(), &files)
            .iter()
            .map(tree)
            .collect()
    }

    #[test]
    fn bins_that_are_links_are_added_to_the_bin_they_link_to() {
        let bins = ["ls", "rm", "cp", "cat", "other", "multi"];
        // Also through a symlink to the dir they are in.
        for bin_dir in ["pkg-1.0/{ bin }", "pkg/{ bin }"] {
            assert_eq!(
                linked(&bins, bin_dir),
                [
                    "cat[]",
                    "multi[Symlink ls[Symlink rm[]], HardLink cp[], Symlink other[]]"
                ],
                "{bin_dir}"
            );
        }
    }

    #[test]
    fn bins_of_a_file_that_is_not_a_bin_are_added_to_the_first() {
        assert_eq!(
            linked(&["ls", "rm", "cp", "cat", "other"], "pkg-1.0/{ bin }"),
            ["ls[Symlink rm[], HardLink cp[], Symlink other[]]", "cat[]"]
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
