use std::{
    borrow::Cow,
    fmt, iter,
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk_bins::BinFile;
use binstalk_git_repo_api::gh_api_client::GhReleaseArtifactUrl;
use binstalk_types::{
    cargo_toml_binstall::{GithubAttestations, PkgSigning, SigningAlgorithm, Strategy},
    crate_info::{PkgUrlHint, RenderedWith},
    fs::Fs,
};
use bytes::Bytes;
use compact_str::{CompactString, ToCompactString};
use either::Either;
use futures_util::{FutureExt, TryFutureExt, future::BoxFuture};
use itertools::Itertools;
use leon::Template;
use strum::IntoEnumIterator;
use tracing::{debug, error, info, trace, warn};
use url::Url;

use crate::{
    Data, Extracted, Fetched, Found, InvalidPkgFmtError, RepoInfo, SignaturePolicy,
    SignatureVerifier, TargetDataErased, bin_files::bin_files, common::*, fetch_context::PackageId,
};

pub const FETCHER_GH_CRATE_META: &str = "GhCrateMeta";

pub(crate) mod hosting;
mod probe;

use probe::{Candidate, Probe};

pub struct GhCrateMeta {
    client: Client,
    gh_api_client: GhApiClient,
    data: Arc<Data>,
    target_data: Arc<TargetDataErased>,
    signature_policy: SignaturePolicy,
}

struct Resolved {
    url: Url,
    pkg_fmt: PkgFmt,
    archive_suffix: Option<String>,
    repo: Option<CompactString>,
    subcrate: Option<CompactString>,
    gh_release_artifact_url: Option<GhReleaseArtifactUrl>,
    is_repo_private: bool,
    /// The alias from [`target_arch_aliases`] that `{ target-arch }` was
    /// rendered as in `url`, if not the architecture's own name.
    target_arch: Option<&'static str>,
    /// The `pkg-url` that `url` was rendered from, see
    /// [`PkgUrlHint::pkg_url`].
    pkg_url: Arc<str>,
    /// The response to the GET that found `url`, its body unread, which
    /// `fetch_bins` takes and downloads instead of asking again.
    response: Option<Box<GetResponse>>,
    /// The binary it is the package of, if each binary is in its own
    /// package, see [`Fetched::bin`].
    bin: Option<CompactString>,
    /// What `{ name }` was rendered as in `url`, if not the crate's name.
    name: Option<CompactString>,
}

/// Write `template` back to `s`, in the syntax [`Template::parse`] reads.
///
/// `s` is cleared first, so that one buffer can be reused for every
/// template.
fn write_template(template: &Template<'_>, s: &mut String) {
    s.clear();
    for item in template.items.iter() {
        match item {
            leon::Item::Text(text) => {
                for c in text.chars() {
                    if matches!(c, '\\' | '{' | '}') {
                        s.push('\\');
                    }
                    s.push(c);
                }
            }
            leon::Item::Key(key) => {
                s.push_str("{ ");
                s.push_str(key);
                s.push_str(" }");
            }
        }
    }
}

/// Other names commonly used for an architecture in release assets, tried
/// after the architecture's own name when `pkg-url` uses `{ target-arch }`.
///
/// Keep this short: each alias is one more request per `pkg-url` candidate.
pub(crate) fn target_arch_aliases(target_arch: &str) -> &'static [&'static str] {
    match target_arch {
        "aarch64" => &["arm64"],
        "x86_64" => &["amd64"],
        _ => &[],
    }
}

/// All URLs `pkg_url` may render to for this target, with the archive suffix
/// and the `{ target-arch }` alias each was rendered with.
///
/// * `name` - what to render `{ name }` as instead of the crate's name, if
///   anything.
/// * `bin` - the binary to render `{ bin }` as, if any.
#[allow(clippy::too_many_arguments)]
fn candidate_urls(
    data: &Data,
    name: Option<&str>,
    bin: Option<&str>,
    target: &str,
    target_related_info: &dyn leon::Values,
    pkg_fmt: PkgFmt,
    pkg_url: &Template<'_>,
    repo: Option<&str>,
    subcrate: Option<&str>,
) -> Vec<(Url, Option<&'static str>, Option<&'static str>)> {
    let render_url = |ext, target_arch| {
        let mut ctx =
            Context::from_data_with_repo(data, target, target_related_info, ext, repo, subcrate);
        ctx.target_arch = target_arch;
        if let Some(name) = name {
            ctx.name = name;
        }
        ctx.bin = bin;
        match ctx.render_url_with(pkg_url) {
            Ok(url) => Some((url, ext, target_arch)),
            Err(err) => {
                warn!("Failed to render url for {ctx:#?}: {}", err.display_chain());
                None
            }
        }
    };

    // `None` renders the architecture's own name, which is tried first.
    let target_arches = iter::once(None).chain(
        pkg_url
            .has_key("target-arch")
            .then(|| target_related_info.get_value("target-arch"))
            .flatten()
            .map(|target_arch| target_arch_aliases(&target_arch))
            .unwrap_or_default()
            .iter()
            .copied()
            .map(Some),
    );

    let exts = if pkg_url.has_any_of_keys(&["format", "archive-format", "archive-suffix"]) {
        // build up list of potential URLs
        Either::Left(
            pkg_fmt
                .extensions(target.contains("windows"))
                .iter()
                .copied()
                .map(Some),
        )
    } else {
        Either::Right(iter::once(None))
    };

    target_arches
        .cartesian_product(exts)
        .filter_map(|(target_arch, ext)| render_url(ext, target_arch))
        .collect()
}

#[async_trait::async_trait]
impl super::Fetcher for GhCrateMeta {
    fn new(
        client: Client,
        gh_api_client: GhApiClient,
        data: Arc<Data>,
        target_data: Arc<TargetDataErased>,
        signature_policy: SignaturePolicy,
        _telemetry: bool,
    ) -> Arc<dyn super::Fetcher> {
        Arc::new(Self {
            client,
            gh_api_client,
            data,
            target_data,
            signature_policy,
        })
    }

    async fn find(self: Arc<Self>) -> Result<Option<Box<dyn Found>>> {
        let meta = &self.target_data.meta;
        // Signed with an algorithm, or asking for GitHub attestations in a
        // way, from a newer Binstall: refuse before any request.
        if self.signature_policy == SignaturePolicy::Require
            && meta
                .signing
                .as_ref()
                .is_some_and(|signing| signing.algorithm == SigningAlgorithm::Unknown)
        {
            return Err(crate::unknown_signing_algorithm());
        }
        if self.signature_policy != SignaturePolicy::Ignore
            && meta
                .signing
                .as_ref()
                .is_some_and(|signing| signing.github_attestations == GithubAttestations::Unknown)
        {
            return Err(crate::unknown_github_attestations());
        }
        let pkg_url = meta.pkg_url.as_deref().map(parse_template).transpose()?;

        let info = if needs_repo_info(pkg_url.as_ref(), meta)? {
            self.data.get_repo_info(&self.gh_api_client).await?
        } else {
            None
        };

        let repo = info.map(|info| &info.repo);
        let subcrate = info.and_then(|info| info.subcrate.as_deref());

        let mut pkg_fmt = self.target_data.meta.pkg_fmt;

        let mut is_per_bin = false;
        // Whether the default templates on github.com are used.
        let mut is_default_on_github_com = false;

        let pkg_urls = if let Some(template) = pkg_url {
            let pkg_url = meta.pkg_url.as_deref().expect("parsed above");
            is_per_bin = template.has_key("bin");

            if pkg_fmt.is_none()
                && !template.has_any_of_keys(&["format", "archive-format", "archive-suffix"])
            {
                // The crate does not specify the pkg-fmt, yet its pkg-url
                // template doesn't contains format, archive-format or
                // archive-suffix which is required for automatically
                // deducing the pkg-fmt.
                //
                // We will attempt to guess the pkg-fmt there, but this is
                // just a best-effort
                let crate_name = &self.data.name;
                let version = &self.data.version;
                let target = &self.target_data.target;

                let Some(guessed) = PkgFmt::guess_pkg_format(pkg_url) else {
                    return Err(InvalidPkgFmtError {
                        crate_name: crate_name.clone(),
                        version: version.clone(),
                        target: target.into(),
                        pkg_url: pkg_url.into(),
                        reason: &"pkg-fmt is not specified, yet pkg-url does not contain format, \
                            archive-format or archive-suffix which is required for automatically \
                            deducing pkg-fmt",
                    }
                    .into());
                };
                pkg_fmt = Some(guessed);

                warn!(
                    "Crate {crate_name}@{version} on target {target} does not specify pkg-fmt \
                    but its pkg-url also does not contain key format, archive-format or \
                    archive-suffix.\nbinstall was able to guess that from pkg-url, but \
                    just note that it could be wrong:\npkg-fmt=\"{pkg_fmt}\", pkg-url=\"{pkg_url}\"",
                    pkg_fmt = guessed,
                    pkg_url = redact_url(pkg_url),
                );
            }

            Either::Left(iter::once(template))
        } else if let Some(RepoInfo {
            repo,
            repository_host,
            ..
        }) = info
        {
            if let Some(pkg_urls) = repository_host.get_default_pkg_url_template() {
                is_default_on_github_com = repo.domain() == Some("github.com");
                let has_subcrate = subcrate.is_some();

                Either::Right(
                    pkg_urls
                        .map(Template::cast)
                        // If subcrate is Some, then all templates will be included.
                        // Otherwise, only templates without key "subcrate" will be
                        // included.
                        .filter(move |template| has_subcrate || !template.has_key("subcrate")),
                )
            } else {
                warn!(
                    concat!(
                        "Unknown repository {}, cargo-binstall cannot provide default pkg_url for it.\n",
                        "Please ask the upstream to provide it for target {}."
                    ),
                    redact_url(repo.as_str()),
                    self.target_data.target
                );

                return Ok(None);
            }
        } else {
            warn!(
                concat!(
                    "Package does not specify repository, cargo-binstall cannot provide default pkg_url for it.\n",
                    "Please ask the upstream to provide it for target {}."
                ),
                self.target_data.target
            );

            return Ok(None);
        };

        // Convert Option<Url> to Option<String> to reduce size of future.
        let repo = repo.map(|u| u.as_str().trim_end_matches('/'));

        let pkg_fmts = if let Some(pkg_fmt) = pkg_fmt {
            Either::Left(iter::once(pkg_fmt))
        } else {
            Either::Right(PkgFmt::iter())
        };

        // Every pkg-url, with how it is written for `PkgUrlHint::pkg_url`.
        let mut buf = String::new();
        let pkg_urls: Vec<(Arc<str>, Template<'_>)> = pkg_urls
            .map(|pkg_url| {
                write_template(&pkg_url, &mut buf);
                (buf.as_str().into(), pkg_url)
            })
            .collect();

        if is_per_bin {
            return self.find_per_bin(&pkg_urls, pkg_fmts, repo, subcrate).await;
        }

        let mut candidates =
            self.candidates(&pkg_urls, pkg_fmts.clone(), None, None, repo, subcrate);

        // Then the default templates with the name of the only binary to
        // install as `{ name }`, if it is named otherwise than the crate.
        // They are mostly assets of the same releases, so the probe checks
        // them with the same tags and asset lists, after the crate's own of
        // the same release, and the hint of either first. Before any other fetcher, so that the
        // upstream package wins over third-party ones such as
        // cargo-quickinstall's.
        //
        // Only on github.com, whose asset lists tell whether they exist
        // without a request. On other hosts each would be checked with a
        // request of its own.
        if let [bin] = &self.data.bins[..]
            && is_default_on_github_com
            && bin.name != self.data.name
        {
            candidates.extend(self.candidates(
                &pkg_urls,
                pkg_fmts,
                Some(&bin.name),
                None,
                repo,
                subcrate,
            ));
        }

        Ok(self
            .probe(candidates, repo, subcrate)
            .await?
            .map(|resolved| self.found(resolved)))
    }

    fn fetcher_name(&self) -> &'static str {
        FETCHER_GH_CRATE_META
    }

    fn strategy(&self) -> Strategy {
        Strategy::CrateMetaData
    }
}

impl GhCrateMeta {
    fn found(self: &Arc<Self>, resolved: Resolved) -> Box<dyn Found> {
        Box::new(GhCrateMetaFound {
            fetcher: Arc::clone(self),
            resolved,
        })
    }

    /// Every URL the package may be at, rendered once.
    ///
    /// * `name` - what to render `{ name }` as instead of the crate's name, if
    ///   anything.
    /// * `bin` - the binary to render `{ bin }` as, if any.
    fn candidates(
        &self,
        pkg_urls: &[(Arc<str>, Template<'_>)],
        pkg_fmts: impl Iterator<Item = PkgFmt> + Clone,
        name: Option<&str>,
        bin: Option<&str>,
        repo: Option<&str>,
        subcrate: Option<&str>,
    ) -> Vec<Candidate> {
        pkg_urls
            .iter()
            .cartesian_product(pkg_fmts)
            .flat_map(|((pkg_url_str, pkg_url), pkg_fmt)| {
                candidate_urls(
                    &self.data,
                    name,
                    bin,
                    &self.target_data.target,
                    &self.target_data.target_related_info,
                    pkg_fmt,
                    pkg_url,
                    repo,
                    subcrate,
                )
                .into_iter()
                .map(move |(url, archive_suffix, target_arch)| {
                    Candidate::new(
                        url,
                        pkg_fmt,
                        archive_suffix,
                        target_arch,
                        pkg_url_str.clone(),
                    )
                    .with_name(name)
                })
            })
            .collect()
    }

    /// Check `candidates`, returning the first one found.
    async fn probe(
        &self,
        candidates: Vec<Candidate>,
        repo: Option<&str>,
        subcrate: Option<&str>,
    ) -> Result<Option<Resolved>> {
        let mut probe = Probe::new(
            self.data.clone(),
            self.client.clone(),
            self.gh_api_client.clone(),
            repo,
            subcrate,
            candidates,
        )
        .await;

        // Try how a previous version was found first, before any other
        // request: normally one URL, instead of all of them. See
        // `Probe::resolve_hint` for when it isn't.
        //
        // Only a hint that is still one of the crate's templates is used,
        // and only if it agrees with the crate's pkg-fmt, if any.
        if let Some(hint) = self.data.pkg_url_hint(&self.target_data.target) {
            if let Some(resolved) = probe.resolve_hint(hint).await? {
                debug!(
                    url = %redact_url(resolved.url.as_str()),
                    "Found package with the pkg-url of the last install"
                );
                return Ok(Some(resolved));
            }

            debug!(
                "pkg-url {} of the last install did not match, trying all pkg-url",
                redact_url(&hint.pkg_url)
            );
        }

        let resolved = probe.resolve().await?;
        if let Some(resolved) = &resolved {
            debug!(url = %redact_url(resolved.url.as_str()), "Winning URL found!");
        }
        Ok(resolved)
    }

    /// Find the package of each binary of [`Data::with_bins`], for a
    /// `pkg-url` that contains key `bin`.
    ///
    /// Finds nothing if the package of a binary that isn't optional is
    /// missing.
    async fn find_per_bin(
        self: &Arc<Self>,
        pkg_urls: &[(Arc<str>, Template<'_>)],
        pkg_fmts: impl Iterator<Item = PkgFmt> + Clone,
        repo: Option<&str>,
        subcrate: Option<&str>,
    ) -> Result<Option<Box<dyn Found>>> {
        let bins = &self.data.bins;
        let target = &self.target_data.target;

        if bins.is_empty() {
            debug!("pkg-url contains key bin, but no binary is specified, skipping");
            return Ok(None);
        }

        // Look for the packages of all binaries at once: they are usually
        // assets of the same release, whose lookups the probes share
        // through `Data::context`.
        let repo_owned = repo.map(CompactString::from);
        let subcrate_owned = subcrate.map(CompactString::from);
        // Dropping the rest, once one is missing, aborts them.
        let handles: Vec<_> = bins
            .iter()
            .map(|bin| {
                let candidates = self.candidates(
                    pkg_urls,
                    pkg_fmts.clone(),
                    None,
                    Some(&bin.name),
                    repo,
                    subcrate,
                );
                let this = Arc::clone(self);
                let repo = repo_owned.clone();
                let subcrate = subcrate_owned.clone();
                AutoAbortJoinHandle::spawn(async move {
                    this.probe(candidates, repo.as_deref(), subcrate.as_deref())
                        .await
                })
            })
            .collect();

        let mut found = Vec::with_capacity(bins.len());
        let mut missing_optional = Vec::new();

        for (bin, handle) in bins.iter().zip(handles) {
            if let Some(mut resolved) = handle.await?? {
                resolved.bin = Some(bin.name.clone());
                found.push(GhCrateMetaFound {
                    fetcher: Arc::clone(self),
                    resolved,
                });
            } else if bin.optional() {
                missing_optional.push(&bin.name);
            } else {
                debug!(
                    "The package of {} bin {} is not found on target {target}",
                    self.data.name, bin.name
                );
                return Ok(None);
            }
        }

        if found.is_empty() {
            return Ok(None);
        }

        for bin in missing_optional {
            warn!(
                "The package of {} bin {bin} is not found on target {target}. \
But since the bin is optional, it is ignored.",
                self.data.name,
            );
        }

        Ok(Some(Box::new(PerBinFound(found))))
    }
}

/// The context that templates other than `pkg-url` are rendered in, with
/// `{ url }` the package's.
fn context<'c>(fetcher: &'c GhCrateMeta, resolved: &'c Resolved) -> Context<'c> {
    let mut ctx = Context::from_data_with_repo(
        &fetcher.data,
        &fetcher.target_data.target,
        &fetcher.target_data.target_related_info,
        resolved.archive_suffix.as_deref(),
        resolved.repo.as_deref(),
        resolved.subcrate.as_deref(),
    );
    ctx.target_arch = resolved.target_arch;
    ctx.bin = resolved.bin.as_deref();
    ctx.with_url(&resolved.url);
    ctx
}

/// The identity, rendered, and the issuer that a Sigstore signature of
/// `resolved` must be made by.
fn sigstore_signer<'a>(
    fetcher: &GhCrateMeta,
    resolved: &Resolved,
    config: &'a PkgSigning,
) -> Result<(String, &'a str)> {
    let (Some(identity), Some(issuer)) = (&config.identity, &config.issuer) else {
        return Err(crate::invalid_signature(
            &"Sigstore signing requires both `identity` and `issuer`",
        ));
    };
    let identity = parse_template(identity)?
        .render(&context(fetcher, resolved))
        .or_raise_simple_msg("Failed to render template")?;
    Ok((identity, issuer))
}

/// Download the signature file of `resolved`: `config.file`, or `default`.
fn download_signature<'a>(
    fetcher: &GhCrateMeta,
    resolved: &Resolved,
    config: &'a PkgSigning,
    default: Template<'a>,
) -> Result<impl Future<Output = Result<Bytes>> + use<>> {
    let template = match config.file.as_deref() {
        Some(file) => parse_template(file)?,
        None => default,
    };
    let sign_url = context(fetcher, resolved).render_url_with(&template)?;

    debug!(url = %redact_url(sign_url.as_str()), "Downloading signature");
    Ok(Download::new(fetcher.client.clone(), sign_url)
        .into_bytes()
        .inspect_ok(|signature| trace!(?signature, "got signature contents")))
}

/// The verifier of the GitHub attestations a signing section requires.
fn github_attestations(
    resolved: &Resolved,
    fs: &Arc<dyn Fs>,
    gh_api_client: &GhApiClient,
) -> Result<SignatureVerifier> {
    if !cfg!(feature = "github-attestations") {
        error!("Built without the `github-attestations` feature");
        return Err(crate::unsupported_signing_algorithm(
            SigningAlgorithm::GithubAttestations,
        ));
    }
    SignatureVerifier::github_attestations(
        &resolved.url,
        resolved.is_repo_private,
        fs,
        gh_api_client,
        true,
    )
    .ok_or_else(|| {
        error!(
            url = %redact_url(resolved.url.as_str()),
            "Only GitHub release assets can have GitHub attestations"
        );
        crate::missing_signature()
    })
}

/// The package [`GhCrateMeta`] found.
struct GhCrateMetaFound {
    fetcher: Arc<GhCrateMeta>,
    resolved: Resolved,
}

impl GhCrateMetaFound {
    /// What [`GhCrateMetaFound::download_and_extract`] downloads, and how
    /// it verifies it.
    fn package_id(&self) -> Result<PackageId> {
        let Self { fetcher, resolved } = self;
        // The same verifier as `download_and_extract`.
        let signing = match (fetcher.signature_policy, &fetcher.target_data.meta.signing) {
            (SignaturePolicy::Ignore, _) | (SignaturePolicy::IfPresent, None) => None,
            (SignaturePolicy::Require, None) => {
                if !SignatureVerifier::has_github_attestations(&resolved.url) {
                    return Err(crate::missing_signature());
                }
                Some((SigningAlgorithm::GithubAttestations, "".into()))
            }
            (SignaturePolicy::IfPresent, Some(config))
                if config.algorithm == SigningAlgorithm::Unknown =>
            {
                None
            }
            // A Sigstore signature is checked against an identity and an
            // issuer instead of a public key.
            (_, Some(config)) if config.algorithm == SigningAlgorithm::Sigstore => {
                let (identity, issuer) = sigstore_signer(fetcher, resolved, config)?;
                Some((config.algorithm, format!("{identity}\n{issuer}").into()))
            }
            (_, Some(config)) => Some((config.algorithm, config.pubkey.as_ref().into())),
        };
        Ok(PackageId {
            url: resolved.url.clone(),
            pkg_fmt: resolved.pkg_fmt,
            signing,
            github_attestations: self.github_attestations(),
        })
    }

    /// Whether the signing section also checks GitHub attestations, on top
    /// of its own signature.
    fn github_attestations(&self) -> GithubAttestations {
        match &self.fetcher.target_data.meta.signing {
            Some(config)
                if self.fetcher.signature_policy != SignaturePolicy::Ignore
                    && config.algorithm != SigningAlgorithm::GithubAttestations =>
            {
                config.github_attestations
            }
            _ => GithubAttestations::No,
        }
    }

    async fn download_and_extract(
        &self,
        response: Option<Box<GetResponse>>,
        dst: PathBuf,
    ) -> Result<ExtractedFiles> {
        let attestations = match self.github_attestations() {
            GithubAttestations::No => None,
            // Only GitHub release assets can have any.
            GithubAttestations::IfPresent => {
                let verifier = SignatureVerifier::github_attestations(
                    &self.resolved.url,
                    self.resolved.is_repo_private,
                    &self.fetcher.data.context.fs,
                    &self.fetcher.gh_api_client,
                    false,
                );
                if verifier.is_none() {
                    debug!(
                        url = %redact_url(self.resolved.url.as_str()),
                        "Not checking GitHub attestations: {}",
                        if cfg!(feature = "github-attestations") {
                            "not a GitHub release asset"
                        } else {
                            "built without the `github-attestations` feature"
                        }
                    );
                }
                verifier
            }
            // `find` refuses `Unknown`.
            GithubAttestations::Required | GithubAttestations::Unknown => {
                Some(github_attestations(
                    &self.resolved,
                    &self.fetcher.data.context.fs,
                    &self.fetcher.gh_api_client,
                )?)
            }
        };
        let Self { fetcher, resolved } = self;

        let verifier = match (fetcher.signature_policy, &fetcher.target_data.meta.signing) {
            (SignaturePolicy::Ignore, _) | (SignaturePolicy::IfPresent, None) => {
                SignatureVerifier::Noop
            }
            // Without a signing section, a GitHub release asset can still be
            // attested by its repository.
            (SignaturePolicy::Require, None) => {
                match SignatureVerifier::github_attestations(
                    &resolved.url,
                    resolved.is_repo_private,
                    &fetcher.data.context.fs,
                    &fetcher.gh_api_client,
                    true,
                ) {
                    Some(verifier) => verifier,
                    None => return Err(crate::missing_signature()),
                }
            }
            // Signed with an algorithm from a newer Binstall; `find` refuses
            // it under `Require`.
            (SignaturePolicy::IfPresent, Some(config))
                if config.algorithm == SigningAlgorithm::Unknown =>
            {
                warn!(
                    "Package is signed with an algorithm this version of Binstall doesn't know, skipping signature verification"
                );
                SignatureVerifier::Noop
            }
            (_, Some(config)) if config.algorithm == SigningAlgorithm::GithubAttestations => {
                github_attestations(resolved, &fetcher.data.context.fs, &fetcher.gh_api_client)?
            }
            #[cfg(not(feature = "sigstore-signing"))]
            (_, Some(config)) if config.algorithm == SigningAlgorithm::Sigstore => {
                error!("Built without the `sigstore-signing` feature");
                return Err(crate::unsupported_signing_algorithm(config.algorithm));
            }
            #[cfg(feature = "sigstore-signing")]
            (_, Some(config)) if config.algorithm == SigningAlgorithm::Sigstore => {
                // Check the configuration before downloading anything.
                let (identity, issuer) = sigstore_signer(fetcher, resolved, config)?;
                let bundle = download_signature(
                    fetcher,
                    resolved,
                    config,
                    leon_macros::template!("{ url }.sigstore.json"),
                )?
                .await?;
                SignatureVerifier::sigstore(
                    &bundle,
                    identity,
                    issuer.to_owned(),
                    &fetcher.data.context.fs,
                    &fetcher.client,
                )
                .await?
            }
            (_, Some(config)) => {
                let signature = download_signature(
                    fetcher,
                    resolved,
                    config,
                    leon_macros::template!("{ url }.sig"),
                )?
                .await?;
                SignatureVerifier::new(config, &signature)?
                    .with_pubtime(fetcher.data.pubtime.as_deref())
            }
        };
        let verifier = match attestations {
            Some(attestations) => verifier.and(attestations),
            None => verifier,
        };

        debug!(
            url = %redact_url(resolved.url.as_str()),
            dst=%dst.display(),
            fmt=?resolved.pkg_fmt,
            "Downloading package",
        );
        let mut data_verifier = verifier.data_verifier();
        let files = match resolved.gh_release_artifact_url.as_ref() {
            Some(artifact_url) if resolved.is_repo_private => fetcher
                .gh_api_client
                .download_artifact(artifact_url.clone())
                .await?
                .with_data_verifier(&mut data_verifier),
            _ => response
                .map(|response| Download::from(*response))
                .unwrap_or_else(|| Download::new(fetcher.client.clone(), resolved.url.clone()))
                .with_data_verifier(&mut data_verifier),
        }
        .and_extract(
            resolved.pkg_fmt,
            ExtractDir::new(
                fetcher.data.context.fs.clone(),
                &dst,
                fetcher.client.unpack_limit(),
            )
            .keep(fetcher.data.context.keep_extracted),
        )
        .await?
        .into_extracted_files();
        trace!("validating signature (if any)");
        let verified = data_verifier.finish().await?;

        let (info, weak_key) = verified.map(|v| (v.info, v.weak_key)).unzip();
        if let Some(info) = info {
            match &resolved.bin {
                Some(bin) => info!(
                    "Verified signature for package of '{}' bin '{bin}': {info}",
                    fetcher.data.name
                ),
                None => info!(
                    "Verified signature for package '{}': {info}",
                    fetcher.data.name
                ),
            }
        }
        if let Some(weak) = weak_key.flatten() {
            match &resolved.bin {
                Some(bin) => warn!(
                    "Package of '{}' bin '{bin}' is signed with {weak}",
                    fetcher.data.name
                ),
                None => warn!("Package '{}' is signed with {weak}", fetcher.data.name),
            }
        }
        Ok(files)
    }
}

impl GhCrateMetaFound {
    /// Fetch and extract it next to `dst`, unless it was for another crate,
    /// with `response` if any.
    async fn extract(
        &self,
        response: Option<Box<GetResponse>>,
        dst: &Path,
    ) -> Result<Arc<Extracted>> {
        let id = self.package_id()?;
        let context = Arc::clone(&self.fetcher.data.context);
        context
            .package(&id)
            .get_or_try_init(|| {
                Extracted::extract_to(&context, dst, move |dir| {
                    self.download_and_extract(response, dir)
                })
                .map_ok(Arc::new)
            })
            .await
            .cloned()
    }
}

impl GhCrateMetaFound {
    fn fetch_and_extract<'a>(
        &'a self,
        response: Option<Box<GetResponse>>,
        dst: &'a Path,
    ) -> impl Future<Output = Result<Vec<Fetched>>> + 'a {
        let (bin, meta) = (self.resolved.bin.clone(), self.target_meta());
        self.extract(response, dst).map_ok(|extracted| {
            vec![Fetched {
                bin,
                meta,
                extracted,
            }]
        })
    }

    fn bin_files(
        &self,
        packages: Vec<Fetched>,
        install_path: &Path,
        no_symlinks: bool,
    ) -> Result<Vec<BinFile>> {
        let fetcher = &self.fetcher;
        bin_files(
            &fetcher.data,
            &fetcher.target_data,
            self.resolved.target_arch,
            packages,
            install_path,
            no_symlinks,
        )
    }
}

impl Found for GhCrateMetaFound {
    fn fetch_bins<'a>(
        &'a mut self,
        dst: &'a Path,
        install_path: &'a Path,
        no_symlinks: bool,
    ) -> BoxFuture<'a, Result<Vec<BinFile>>> {
        let response = self.resolved.response.take();
        let this = &*self;
        this.fetch_and_extract(response, dst)
            .map(move |packages| this.bin_files(packages?, install_path, no_symlinks))
            .boxed()
    }

    fn target_meta(&self) -> PkgMeta {
        let mut meta = self.fetcher.target_data.meta.clone();
        meta.pkg_fmt = Some(self.resolved.pkg_fmt);
        meta
    }

    fn pkg_url_hint(&self) -> Option<PkgUrlHint> {
        let resolved = &self.resolved;
        Some(PkgUrlHint {
            name: resolved
                .name
                .clone()
                .unwrap_or_else(|| self.fetcher.data.name.clone()),
            pkg_url: resolved.pkg_url.as_ref().into(),
            pkg_fmt: resolved.pkg_fmt,
            rendered_with: Some(RenderedWith {
                archive_suffix: resolved.archive_suffix.as_deref().map(CompactString::from),
                target_arch: resolved.target_arch.map(CompactString::from),
            }),
        })
    }

    fn is_third_party(&self) -> bool {
        false
    }

    fn target(&self) -> &str {
        &self.fetcher.target_data.target
    }

    fn source_name(&self) -> CompactString {
        let url = &self.resolved.url;
        if let Some(domain) = url.domain() {
            domain.to_compact_string()
        } else if let Some(host) = url.host_str() {
            host.to_compact_string()
        } else {
            url.to_compact_string()
        }
    }
}

/// Whether the crate's repository is needed: for the default templates, and
/// to render `{ repo }` and `{ subcrate }` in `pkg-url`, the signature file
/// or a Sigstore identity, which go by the URL it redirects to. A `pkg-url`
/// pointing elsewhere, e.g. at cargo-quickinstall, needs no request for it:
/// each candidate is checked in its own repository, see [`Probe`].
fn needs_repo_info(pkg_url: Option<&Template<'_>>, meta: &PkgMeta) -> Result<bool> {
    let uses_repo = |template: &Template<'_>| template.has_any_of_keys(&["repo", "subcrate"]);
    let Some(pkg_url) = pkg_url else {
        return Ok(true);
    };
    if uses_repo(pkg_url) {
        return Ok(true);
    }
    // The signature file and a Sigstore identity are templates too.
    let Some(signing) = &meta.signing else {
        return Ok(false);
    };
    for template in [&signing.file, &signing.identity].into_iter().flatten() {
        if uses_repo(&parse_template(template)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The packages [`GhCrateMeta`] found when each binary is in its own
/// package, see [`Fetched::bin`].
///
/// Never empty. Everything but the packages themselves is the same for all
/// of them, and is taken from the first.
struct PerBinFound(Vec<GhCrateMetaFound>);

impl PerBinFound {
    fn first(&self) -> &GhCrateMetaFound {
        &self.0[0]
    }
}

impl PerBinFound {
    /// Each package is extracted next to `dst-BIN`, see
    /// [`Extracted::extract_to`], with its response in `responses`.
    async fn fetch_and_extract(
        &self,
        responses: Vec<Option<Box<GetResponse>>>,
        dst: &Path,
    ) -> Result<Vec<Fetched>> {
        let mut packages = Vec::with_capacity(self.0.len());
        for (found, response) in self.0.iter().zip(responses) {
            let bin = found
                .resolved
                .bin
                .as_deref()
                .expect("PerBinFound is only made of packages of a binary");
            let mut path = dst.as_os_str().to_owned();
            path.push("-");
            path.push(bin);
            packages.extend(found.fetch_and_extract(response, Path::new(&path)).await?);
        }
        Ok(packages)
    }
}

impl Found for PerBinFound {
    fn fetch_bins<'a>(
        &'a mut self,
        dst: &'a Path,
        install_path: &'a Path,
        no_symlinks: bool,
    ) -> BoxFuture<'a, Result<Vec<BinFile>>> {
        let responses = (self.0.iter_mut())
            .map(|found| found.resolved.response.take())
            .collect();
        let this = &*self;
        this.fetch_and_extract(responses, dst)
            .map(move |packages| this.first().bin_files(packages?, install_path, no_symlinks))
            .boxed()
    }

    fn target_meta(&self) -> PkgMeta {
        self.first().target_meta()
    }

    /// The pkg-url is the same for all binaries, so the hint is too.
    fn pkg_url_hint(&self) -> Option<PkgUrlHint> {
        self.first().pkg_url_hint()
    }

    fn is_third_party(&self) -> bool {
        false
    }

    fn target(&self) -> &str {
        self.first().target()
    }

    fn source_name(&self) -> CompactString {
        self.first().source_name()
    }
}

/// Template for constructing download paths
#[derive(Clone)]
struct Context<'c> {
    name: &'c str,
    repo: Option<&'c str>,
    target: &'c str,
    version: &'c str,

    /// Name of the binary, only set when each binary is in its own package.
    bin: Option<&'c str>,

    /// Archive format e.g. tar.gz, zip
    archive_format: Option<&'c str>,

    archive_suffix: Option<&'c str>,

    /// Filename extension on the binary, i.e. .exe on Windows, nothing otherwise
    binary_ext: &'c str,

    /// Workspace of the crate inside the repository.
    subcrate: Option<&'c str>,

    /// Url of the file being downloaded (only for signing.file)
    url: Option<&'c Url>,

    /// Replaces `target-arch` from `target_related_info`.
    target_arch: Option<&'c str>,

    target_related_info: &'c dyn leon::Values,
}

impl fmt::Debug for Context<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("name", &self.name)
            .field("repo", &self.repo.map(redact_url))
            .field("target", &self.target)
            .field("version", &self.version)
            .field("bin", &self.bin)
            .field("archive_format", &self.archive_format)
            .field("binary_ext", &self.binary_ext)
            .field("subcrate", &self.subcrate)
            .field("url", &self.url.map(|url| redact_url(url.as_str())))
            .finish_non_exhaustive()
    }
}

#[track_caller]
fn parse_template(template: &str) -> Result<Template<'_>> {
    if let Ok(template) = Template::parse(template) {
        return Ok(template);
    }
    // The error quotes the template, so give the one of its redacted version,
    // unless what is wrong with it is in what was redacted.
    let redacted = redact_url(template).to_string();
    Template::parse(&redacted).or_raise_simple_msg("Failed to parse template")?;
    bail!(message!(
        "Failed to parse template `{redacted}`: the mistake is in a redacted part"
    ));
}

impl leon::Values for Context<'_> {
    fn get_value<'s>(&'s self, key: &str) -> Option<Cow<'s, str>> {
        match key {
            "name" => Some(Cow::Borrowed(self.name)),
            "repo" => self.repo.map(Cow::Borrowed),
            "target" => Some(Cow::Borrowed(self.target)),
            "version" => Some(Cow::Borrowed(self.version)),
            "bin" => self.bin.map(Cow::Borrowed),

            "archive-format" => self.archive_format.map(Cow::Borrowed),

            // Soft-deprecated alias for archive-format
            "format" => self.archive_format.map(Cow::Borrowed),

            "archive-suffix" => self.archive_suffix.map(Cow::Borrowed),

            "binary-ext" => Some(Cow::Borrowed(self.binary_ext)),

            "subcrate" => self.subcrate.map(Cow::Borrowed),

            "url" => self.url.map(|url| Cow::Borrowed(url.as_str())),

            "target-arch" if self.target_arch.is_some() => self.target_arch.map(Cow::Borrowed),

            key => self.target_related_info.get_value(key),
        }
    }
}

impl<'c> Context<'c> {
    fn from_data_with_repo(
        data: &'c Data,
        target: &'c str,
        target_related_info: &'c dyn leon::Values,
        archive_suffix: Option<&'c str>,
        repo: Option<&'c str>,
        subcrate: Option<&'c str>,
    ) -> Self {
        let archive_format = archive_suffix.map(|archive_suffix| {
            if archive_suffix.is_empty() {
                // Empty archive_suffix means PkgFmt::Bin
                "bin"
            } else {
                debug_assert!(archive_suffix.starts_with('.'), "{archive_suffix}");

                &archive_suffix[1..]
            }
        });

        Self {
            name: &data.name,
            repo,
            target,

            version: &data.version,
            bin: None,
            archive_format,
            archive_suffix,
            binary_ext: if target.contains("windows") {
                ".exe"
            } else {
                ""
            },
            subcrate,
            url: None,
            target_arch: None,

            target_related_info,
        }
    }

    fn with_url(&mut self, url: &'c Url) -> &mut Self {
        self.url = Some(url);
        self
    }

    fn render_url_with(&self, template: &Template<'_>) -> Result<Url> {
        debug!(
            template = %{
                let mut s = String::new();
                write_template(template, &mut s);
                redact_url(s)
            },
            context = ?self,
            "render url template",
        );
        let url = template
            .render(self)
            .or_raise_simple_msg("Failed to render template")?;
        parse_url(&url)
    }

    #[cfg(test)]
    fn render_url(&self, template: &str) -> Result<Url> {
        self.render_url_with(&parse_template(template)?)
    }
}

#[cfg(test)]
mod test {
    use super::{super::Data, Context, candidate_urls};
    use binstalk_types::cargo_toml_binstall::PkgFmt;
    use compact_str::ToCompactString;
    use leon::Template;
    use url::Url;

    const DEFAULT_PKG_URL: &str = "{ repo }/releases/download/v{ version }/{ name }-{ target }-v{ version }.{ archive-format }";

    fn assert_context_rendering(
        data: &Data,
        target: &str,
        archive_format: &str,
        template: &str,
        expected_url: &str,
    ) {
        // The template provided doesn't need this, so just returning None
        // is OK.
        let target_info = leon::vals(|_| None);

        let ctx = Context::from_data_with_repo(
            data,
            target,
            &target_info,
            Some(archive_format),
            data.repo.as_deref(),
            None,
        );

        let expected_url = Url::parse(expected_url).unwrap();
        assert_eq!(ctx.render_url(template).unwrap(), expected_url);
    }

    #[test]
    fn target_arch_aliases_are_tried_after_own_name() {
        let data = Data::new(
            Default::default(),
            "redu".to_compact_string(),
            "0.2.12".to_compact_string(),
            Some("https://github.com/drdo/redu".to_string()),
        );
        let target_info = leon::vals(|key| match key {
            "target-family" => Some("darwin".into()),
            "target-arch" => Some("aarch64".into()),
            _ => None,
        });
        let urls = |template: &str| {
            candidate_urls(
                &data,
                None,
                None,
                "aarch64-apple-darwin",
                &target_info,
                PkgFmt::Bin,
                &Template::parse(template).unwrap(),
                data.repo.as_deref(),
                None,
            )
            .into_iter()
            .map(|(url, _, target_arch)| (url.to_string(), target_arch))
            .collect::<Vec<_>>()
        };

        let base = "https://github.com/drdo/redu/releases/download/v0.2.12/redu-0.2.12-darwin";
        assert_eq!(
            urls(
                "{ repo }/releases/download/v{ version }/{ name }-{ version }-{ target-family }-{ target-arch }"
            ),
            [
                (format!("{base}-aarch64"), None),
                (format!("{base}-arm64"), Some("arm64")),
            ]
        );

        // Templates without `{ target-arch }` make no extra requests.
        assert_eq!(
            urls("{ repo }/releases/download/v{ version }/{ name }-{ target }"),
            [(
                "https://github.com/drdo/redu/releases/download/v0.2.12/redu-aarch64-apple-darwin"
                    .to_string(),
                None
            )]
        );
    }

    #[test]
    fn defaults() {
        assert_context_rendering(
            &Data::new(
                Default::default(),
                "cargo-binstall".to_compact_string(),
                "1.2.3".to_compact_string(),
                Some("https://github.com/ryankurte/cargo-binstall".to_string()),
            ),
            "x86_64-unknown-linux-gnu",
            ".tgz",
            DEFAULT_PKG_URL,
            "https://github.com/ryankurte/cargo-binstall/releases/download/v1.2.3/cargo-binstall-x86_64-unknown-linux-gnu-v1.2.3.tgz",
        );
    }

    #[test]
    fn no_repo_but_full_url() {
        assert_context_rendering(
            &Data::new(
                Default::default(),
                "cargo-binstall".to_compact_string(),
                "1.2.3".to_compact_string(),
                None,
            ),
            "x86_64-unknown-linux-gnu",
            ".tgz",
            &format!("https://example.com{}", &DEFAULT_PKG_URL[8..]),
            "https://example.com/releases/download/v1.2.3/cargo-binstall-x86_64-unknown-linux-gnu-v1.2.3.tgz",
        );
    }

    #[test]
    fn different_url() {
        assert_context_rendering(
            &Data::new(
                Default::default(),
                "radio-sx128x".to_compact_string(),
                "0.14.1-alpha.5".to_compact_string(),
                Some("https://github.com/rust-iot/rust-radio-sx128x".to_string()),
            ),
            "x86_64-unknown-linux-gnu",
            ".tgz",
            "{ repo }/releases/download/v{ version }/sx128x-util-{ target }-v{ version }.{ archive-format }",
            "https://github.com/rust-iot/rust-radio-sx128x/releases/download/v0.14.1-alpha.5/sx128x-util-x86_64-unknown-linux-gnu-v0.14.1-alpha.5.tgz",
        );
    }

    #[test]
    fn deprecated_format() {
        assert_context_rendering(
            &Data::new(
                Default::default(),
                "radio-sx128x".to_compact_string(),
                "0.14.1-alpha.5".to_compact_string(),
                Some("https://github.com/rust-iot/rust-radio-sx128x".to_string()),
            ),
            "x86_64-unknown-linux-gnu",
            ".tgz",
            "{ repo }/releases/download/v{ version }/sx128x-util-{ target }-v{ version }.{ format }",
            "https://github.com/rust-iot/rust-radio-sx128x/releases/download/v0.14.1-alpha.5/sx128x-util-x86_64-unknown-linux-gnu-v0.14.1-alpha.5.tgz",
        );
    }

    #[test]
    fn different_ext() {
        assert_context_rendering(
            &Data::new(
                Default::default(),
                "cargo-watch".to_compact_string(),
                "9.0.0".to_compact_string(),
                Some("https://github.com/watchexec/cargo-watch".to_string()),
            ),
            "aarch64-apple-darwin",
            ".txz",
            "{ repo }/releases/download/v{ version }/{ name }-v{ version }-{ target }.tar.xz",
            "https://github.com/watchexec/cargo-watch/releases/download/v9.0.0/cargo-watch-v9.0.0-aarch64-apple-darwin.tar.xz",
        );
    }

    #[test]
    fn bin() {
        let data = Data::new(
            Default::default(),
            "flowr".to_compact_string(),
            "0.142.0".to_compact_string(),
            Some("https://github.com/andrewdavidmackenzie/flow".to_string()),
        );
        let target_info = leon::vals(|_| None);
        let mut ctx = Context::from_data_with_repo(
            &data,
            "x86_64-unknown-linux-gnu",
            &target_info,
            Some(".tgz"),
            data.repo.as_deref(),
            None,
        );
        ctx.bin = Some("flowrcli");

        assert_eq!(
            ctx.render_url(
                "{ repo }/releases/download/v{ version }/{ bin }-{ target }.{ archive-format }"
            )
            .unwrap()
            .as_str(),
            "https://github.com/andrewdavidmackenzie/flow/releases/download/v0.142.0/flowrcli-x86_64-unknown-linux-gnu.tgz",
        );
    }

    #[test]
    fn bin_without_binary() {
        let data = Data::new(
            Default::default(),
            "flowr".to_compact_string(),
            "0.142.0".to_compact_string(),
            Some("https://github.com/andrewdavidmackenzie/flow".to_string()),
        );
        let target_info = leon::vals(|_| None);
        let ctx = Context::from_data_with_repo(
            &data,
            "x86_64-unknown-linux-gnu",
            &target_info,
            Some(".tgz"),
            data.repo.as_deref(),
            None,
        );

        ctx.render_url("{ repo }/releases/download/v{ version }/{ bin }.tgz")
            .unwrap_err();
    }

    #[test]
    fn no_archive() {
        assert_context_rendering(
            &Data::new(
                Default::default(),
                "cargo-watch".to_compact_string(),
                "9.0.0".to_compact_string(),
                Some("https://github.com/watchexec/cargo-watch".to_string()),
            ),
            "aarch64-pc-windows-msvc",
            ".bin",
            "{ repo }/releases/download/v{ version }/{ name }-v{ version }-{ target }{ binary-ext }",
            "https://github.com/watchexec/cargo-watch/releases/download/v9.0.0/cargo-watch-v9.0.0-aarch64-pc-windows-msvc.exe",
        );
    }

    fn template_to_string(template: &Template<'_>) -> String {
        let mut s = "stale".to_owned();
        super::write_template(template, &mut s);
        s
    }

    #[test]
    fn template_to_string_round_trips() {
        use super::hosting::RepositoryHost;

        let hosts = [
            RepositoryHost::GitHub,
            RepositoryHost::GitLab,
            RepositoryHost::BitBucket,
            RepositoryHost::SourceForge,
            RepositoryHost::Codeberg,
        ];
        let mut count = 0;
        for template in hosts
            .into_iter()
            .flat_map(|host| host.get_default_pkg_url_template().unwrap())
        {
            let s = template_to_string(&template);
            assert_eq!(
                template_to_string(&Template::parse(&s).unwrap()),
                s,
                "{template:?}"
            );
            count += 1;
        }
        assert!(count > 0);

        let template = Template::parse(r"\{ { name } \} \\").unwrap();
        let s = template_to_string(&template);
        assert_eq!(s, r"\{ { name } \} \\");
        assert_eq!(
            Template::parse(&s)
                .unwrap()
                .render(&[("name", "a")])
                .unwrap(),
            r"{ a } \"
        );
    }

    #[test]
    fn repo_info_is_needed() {
        use crate::gh_crate_meta::{PkgMeta, needs_repo_info};
        use binstalk_types::cargo_toml_binstall::{
            GithubAttestations, PkgSigning, SigningAlgorithm,
        };

        let needs = |pkg_url: Option<&str>, sig_file: Option<&str>| {
            let meta = PkgMeta {
                signing: sig_file.map(|file| PkgSigning {
                    algorithm: SigningAlgorithm::Minisign,
                    pubkey: "".into(),
                    file: Some(file.to_owned()),
                    identity: None,
                    issuer: None,
                    github_attestations: GithubAttestations::No,
                }),
                ..Default::default()
            };
            let pkg_url = pkg_url.map(|pkg_url| Template::parse(pkg_url).unwrap());
            needs_repo_info(pkg_url.as_ref(), &meta).unwrap()
        };
        const QUICKINSTALL: &str = "https://github.com/cargo-bins/cargo-quickinstall/releases/download/{ name }-{ version }/{ name }-{ version }-{ target }.tar.gz";

        // The default templates.
        assert!(needs(None, None));
        assert!(needs(
            Some("{ repo }/releases/download/v{ version }/a.tgz"),
            None
        ));
        assert!(needs(Some("https://a.example/{ subcrate }/a.tgz"), None));
        assert!(!needs(Some(QUICKINSTALL), None));
        assert!(!needs(Some(QUICKINSTALL), Some("{ url }.sig")));
        assert!(needs(
            Some(QUICKINSTALL),
            Some("{ repo }/releases/download/a.sig")
        ));

        // A Sigstore identity naming the repository's workflow.
        let sigstore = |identity: &str| PkgMeta {
            signing: Some(PkgSigning {
                algorithm: SigningAlgorithm::Sigstore,
                pubkey: "".into(),
                file: None,
                identity: Some(identity.to_owned()),
                issuer: Some("https://token.actions.githubusercontent.com".to_owned()),
                github_attestations: GithubAttestations::No,
            }),
            ..Default::default()
        };
        let quickinstall = Template::parse(QUICKINSTALL).unwrap();
        assert!(
            needs_repo_info(
                Some(&quickinstall),
                &sigstore("{ repo }/.github/workflows/release.yml@refs/tags/v{ version }")
            )
            .unwrap()
        );
        assert!(
            !needs_repo_info(
                Some(&quickinstall),
                &sigstore(
                    "https://github.com/a/b/.github/workflows/release.yml@refs/tags/v{ version }"
                )
            )
            .unwrap()
        );
    }

    /// Two crates sharing a package share its extraction only if their
    /// rendered Sigstore identity is the same, as that is what the bundle is
    /// checked against, and if both or neither require GitHub attestations.
    #[test]
    fn sigstore_package_id_uses_the_rendered_identity() {
        use std::sync::Arc;

        use binstalk_types::cargo_toml_binstall::{
            GithubAttestations::{self, IfPresent, No, Required},
            PkgMeta, PkgSigning, SigningAlgorithm,
        };

        use super::{GhCrateMeta, GhCrateMetaFound, Resolved};
        use crate::{SignaturePolicy, TargetData, common::GhApiClient};

        let client = super::probe::test::client();
        let url = Url::parse("https://github.com/o/r/releases/download/v1.0.0/pkg.tgz").unwrap();
        let package_id = |name: &str, issuer: &str, github_attestations: GithubAttestations| {
            let signing = PkgSigning {
                algorithm: SigningAlgorithm::Sigstore,
                pubkey: "".into(),
                file: None,
                identity: Some(
                    "https://github.com/o/r/.github/workflows/{ name }.yml@refs/tags/v{ version }"
                        .into(),
                ),
                issuer: Some(issuer.into()),
                github_attestations,
            };
            let fetcher = Arc::new(GhCrateMeta {
                client: client.clone(),
                gh_api_client: GhApiClient::new(client.clone(), None),
                data: Arc::new(Data::new(
                    Default::default(),
                    name.into(),
                    "1.0.0".into(),
                    None,
                )),
                target_data: Arc::new(TargetData {
                    target: "x86_64-unknown-linux-musl".into(),
                    meta: PkgMeta {
                        signing: Some(signing),
                        ..Default::default()
                    },
                    target_related_info: leon::vals(|_| None),
                }),
                signature_policy: SignaturePolicy::IfPresent,
            });
            let resolved = Resolved {
                url: url.clone(),
                pkg_fmt: PkgFmt::Tgz,
                archive_suffix: None,
                repo: None,
                subcrate: None,
                gh_release_artifact_url: None,
                is_repo_private: false,
                target_arch: None,
                pkg_url: "".into(),
                response: None,
                bin: None,
                name: None,
            };
            GhCrateMetaFound { fetcher, resolved }.package_id().unwrap()
        };

        let issuer = "https://token.actions.githubusercontent.com";
        let a = package_id("a", issuer, No);
        assert_eq!(
            a.signing.as_ref().unwrap().1.as_ref(),
            format!("https://github.com/o/r/.github/workflows/a.yml@refs/tags/v1.0.0\n{issuer}")
        );
        assert_eq!(a, package_id("a", issuer, No));
        assert_ne!(a, package_id("b", issuer, No));
        assert_ne!(a, package_id("a", "https://accounts.google.com", No));
        assert_ne!(a, package_id("a", issuer, Required));
        assert_ne!(a, package_id("a", issuer, IfPresent));
    }

    /// A crate whose packages are named after its binary, not after it, is
    /// found under the binary's name by the default templates.
    #[tokio::test]
    async fn bin_named_package() {
        use std::sync::Arc;

        use binstalk_types::crate_info::PkgUrlHint;

        use crate::{
            BinInfo, FetchContext, Fetcher, GhCrateMeta, SignaturePolicy, TargetData,
            common::GhApiClient,
        };

        let client = super::probe::test::client();
        let gh_api_client = GhApiClient::new(client.clone(), None);
        let target_data = Arc::new(TargetData {
            target: "x86_64-unknown-linux-musl".into(),
            meta: Default::default(),
            target_related_info: leon::vals(|_| None),
        });

        // cargo-binstall's own releases, looked for as another crate's.
        let find = |context: &Arc<FetchContext>, bins: &[&str], hint: Option<PkgUrlHint>| {
            let data = Data::new(
                context.clone(),
                "bin-named-package-test".into(),
                "1.28.0".into(),
                Some("https://github.com/cargo-bins/cargo-binstall".into()),
            )
            .with_bins(
                bins.iter()
                    .map(|&name| BinInfo {
                        name: name.into(),
                        required_features: Vec::new(),
                    })
                    .collect(),
            );
            let data = match hint {
                Some(hint) => data.with_pkg_url_hint(target_data.target.as_str().into(), hint),
                None => data,
            };
            GhCrateMeta::new(
                client.clone(),
                gh_api_client.clone(),
                Arc::new(data),
                target_data.clone(),
                SignaturePolicy::IfPresent,
                false,
            )
            .find()
        };

        let found = find(&Default::default(), &["cargo-binstall"], None)
            .await
            .unwrap()
            .unwrap();
        let hint = found.pkg_url_hint().unwrap();
        assert_eq!(hint.name, "cargo-binstall");
        assert_eq!(
            hint.pkg_url,
            "{ repo }/releases/download/v{ version }/{ name }-{ target }{ archive-suffix }"
        );

        // Found that way again, it is looked for under the binary's name
        // first: the asset list of the release isn't needed.
        let context = Arc::<FetchContext>::default();
        let found = find(&context, &["cargo-binstall"], Some(hint.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.pkg_url_hint().unwrap(), hint);
        assert_eq!(context.release_assets_pages_len(), 0);
        assert_eq!(context.release_artifacts_len(), 0);

        // Not for a crate with more than one binary.
        assert!(
            find(&Default::default(), &["cargo-binstall", "other"], None)
                .await
                .unwrap()
                .is_none()
        );

        // Without the binary, nothing is found.
        assert!(
            find(&Default::default(), &["other"], None)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// The credentials and the query of a `pkg-url` or of a signature file are
    /// left out of the log lines and errors of this crate.
    #[tokio::test]
    async fn no_credentials_in_logs_or_errors() {
        use std::{
            io,
            sync::{Arc, Mutex},
        };

        use binstalk_downloader::test_server::{
            TestServer, client_with_404_mirror, empty_response,
        };
        use binstalk_types::cargo_toml_binstall::{PkgMeta, PkgSigning, SigningAlgorithm};

        use crate::{
            Fetcher, GhCrateMeta, SignaturePolicy, TargetData,
            common::{FrameExt, GhApiClient},
        };

        #[derive(Clone, Default)]
        struct Logs(Arc<Mutex<Vec<u8>>>);

        impl io::Write for Logs {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().write(buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let logs = Logs::default();
        let writer = logs.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(move || writer.clone())
                .finish(),
        );

        let server = TestServer::bind().await;
        let base = format!("http://CANARY-USER:CANARY-PASSWORD@{}", server.addr());
        // Nothing is mirrored, and plain http is allowed.
        let client = client_with_404_mirror(&[]).await;
        let find = |pkg_url: &str, pkg_fmt| {
            GhCrateMeta::new(
                client.clone(),
                GhApiClient::new(client.clone(), None),
                Arc::new(Data::new(
                    Default::default(),
                    "a".into(),
                    "1.0.0".into(),
                    None,
                )),
                Arc::new(TargetData {
                    target: "x86_64-unknown-linux-musl".into(),
                    meta: PkgMeta {
                        pkg_url: Some(format!("{base}/{pkg_url}?CANARY-QUERY")),
                        pkg_fmt,
                        signing: Some(PkgSigning {
                            algorithm: SigningAlgorithm::Minisign,
                            pubkey: "".into(),
                            file: Some(format!("{base}/a.sig?CANARY-QUERY")),
                            identity: None,
                            issuer: None,
                            github_attestations: Default::default(),
                        }),
                        ..Default::default()
                    },
                    target_related_info: leon::vals(|_| None),
                }),
                SignaturePolicy::IfPresent,
                false,
            )
            .find()
        };
        server.serve([empty_response("200 OK"), empty_response("404 Not Found")]);

        let mut found = find("{ name }.tgz", Some(PkgFmt::Tgz))
            .await
            .unwrap()
            .unwrap();
        let dir = binstalk_types::TempDir::new().unwrap();
        let errors = [
            // The signature is missing.
            found
                .fetch_bins(&dir.path().join("a"), dir.path(), false)
                .await
                .err()
                .unwrap(),
            // An invalid template, and one without a known `pkg-fmt`.
            find("{ name", Some(PkgFmt::Tgz)).await.err().unwrap(),
            find("a.tgz?{ name", Some(PkgFmt::Tgz)).await.err().unwrap(),
            find("{ name }", None).await.err().unwrap(),
        ];

        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        // Not those of the downloader, which are its own to check.
        let logs: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("binstalk_fetchers"))
            .collect();
        for text in [
            "Checking for package",
            "Winning URL",
            "Downloading signature",
        ] {
            assert!(logs.iter().any(|line| line.contains(text)), "{logs:#?}");
        }
        let errors = errors.map(|err| err.display_chain().to_string());
        assert!(errors[1].contains("not opening or closing"), "{errors:#?}");
        assert!(errors[2].contains("in a redacted part"), "{errors:#?}");
        for shown in logs.into_iter().chain(errors.iter().map(String::as_str)) {
            assert!(!shown.contains("CANARY"), "{shown}");
        }
    }
}
