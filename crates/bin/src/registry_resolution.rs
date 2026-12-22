use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Path, PathBuf},
};

use binstalk::{
    errors::{Exit, Result, ResultExt, message},
    helpers::remote::Url,
    registry::{Registry, RegistryAuth, ResolvedRegistry},
};
use binstalk_manifests::cargo_config::{Config as CargoConfig, Source};
use binstalk_types::redact_url;
use compact_str::CompactString;

use crate::registry_auth::{
    get_registry_env_var, has_explicit_registry_credentials, normalize_registry_name,
    resolve_registry_auth,
};

/// The effective registry and the Cargo arguments preserved for source installs.
#[derive(Debug)]
pub(crate) struct RegistrySelection {
    pub(crate) resolved_registry: ResolvedRegistry,
    pub(crate) effective_index_url: String,
    pub(crate) auth: Option<RegistryAuth>,
    #[cfg(test)]
    pub(crate) auth_registry_name: Option<CompactString>,
    pub(crate) mirror_registry_name: Option<CompactString>,
    pub(crate) cargo_install_registry: Option<CompactString>,
    pub(crate) cargo_install_index: Option<CompactString>,
}

/// A normalized source identity, preserving Cargo's sparse/git distinction.
#[derive(Clone, Debug, Eq, PartialEq)]
enum RegistryIdentity {
    CratesIo,
    Sparse(String),
    Git(String),
}

impl RegistryIdentity {
    fn from_registry(registry: &Registry) -> Result<Self> {
        let index = registry.cargo_install_index_arg();
        Self::from_index(&index)
    }

    fn from_index(index: &str) -> Result<Self> {
        let (is_sparse, raw_url) = match index.strip_prefix("sparse+") {
            Some(url) => (true, url),
            None => (false, index),
        };
        let url = parse_registry_url(raw_url)?;
        let mut normalized = url;
        if !normalized.username().is_empty() && normalized.set_username("").is_err() {
            return Err(Exit::RegistryParse.with(message!(
                "Registry URL `{}` cannot be normalized",
                redact_url(raw_url)
            )));
        }
        if normalized.password().is_some() && normalized.set_password(None).is_err() {
            return Err(Exit::RegistryParse.with(message!(
                "Registry URL `{}` cannot be normalized",
                redact_url(raw_url)
            )));
        }
        if !is_sparse {
            normalized = canonicalize_git_registry_url(normalized).ok_or_else(|| {
                Exit::RegistryParse.with(message!(
                    "Registry URL `{}` cannot be normalized",
                    redact_url(raw_url)
                ))
            })?;
        }
        let normalized = normalized.as_str().trim_end_matches('/').to_owned();

        if (is_sparse && normalized == "https://index.crates.io")
            || (!is_sparse
                && matches!(
                    normalized.trim_end_matches(".git"),
                    "https://github.com/rust-lang/crates.io-index"
                ))
        {
            Ok(Self::CratesIo)
        } else if is_sparse {
            Ok(Self::Sparse(normalized))
        } else {
            Ok(Self::Git(normalized))
        }
    }
}

/// Applies Cargo's Git index URL canonicalization to registry identities.
fn canonicalize_git_registry_url(mut url: Url) -> Option<Url> {
    if url.cannot_be_a_base() {
        return None;
    }

    if url.path().ends_with('/') {
        url.path_segments_mut().ok()?.pop_if_empty();
    }

    if !url.scheme().contains('+') {
        if url.host_str() == Some("github.com") {
            url = format!("https{}", url.as_str().strip_prefix(url.scheme())?)
                .parse()
                .ok()?;
            let path = url.path().to_lowercase();
            url.set_path(&path);
        }

        if let Some(last) = url
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .and_then(|last| last.strip_suffix(".git"))
        {
            let last = last.to_owned();
            url.path_segments_mut().ok()?.pop().push(&last);
        }
    }

    Some(url)
}

/// Parses a registry index without retaining a URL that contains credentials.
fn parse_registry(index: &str) -> Result<Registry> {
    index.parse().map_err(|_| {
        Exit::RegistryParse.with(message!("Invalid registry URL `{}`", redact_url(index)))
    })
}

/// Parses a registry URL without exposing the original URL in an error chain.
fn parse_registry_url(raw_url: &str) -> Result<Url> {
    Url::parse(raw_url).map_err(|_| {
        Exit::RegistryParse.with(message!("Invalid registry URL `{}`", redact_url(raw_url)))
    })
}

/// Resolves Cargo registry selection and any matching `[source]` replacement.
pub(crate) fn resolve_registry(
    index: Option<&Registry>,
    registry: Option<&str>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
) -> Result<RegistrySelection> {
    let configured_default_registry = registry.map(CompactString::from).or_else(|| {
        cargo_config
            .registry
            .as_ref()
            .and_then(|registry| registry.default.clone())
    });
    let registry_name = index
        .is_none()
        .then(|| configured_default_registry.clone())
        .flatten();

    let (initial_registry, cargo_install_registry, cargo_install_index) = if let Some(index) = index
    {
        (
            index.clone(),
            None,
            Some(index.cargo_install_index_arg().into()),
        )
    } else if let Some(name) = registry_name.as_deref() {
        let resolved = registry_by_name(cargo_config, name)?;
        let install_registry = if name.eq_ignore_ascii_case("crates-io") {
            // `--registry crates-io` must continue to override a different
            // `registry.default`; a configured crates.io default need not
            // be forwarded.
            let config_default = cargo_config
                .registry
                .as_ref()
                .and_then(|registry| registry.default.as_deref());
            let environment_default = env::var("CARGO_REGISTRY_DEFAULT").ok();
            (registry.is_some()
                && (config_default
                    .is_some_and(|default| !default.eq_ignore_ascii_case("crates-io"))
                    || environment_default
                        .as_deref()
                        .is_some_and(|default| !default.eq_ignore_ascii_case("crates-io"))))
            .then(|| CompactString::from(name))
        } else {
            Some(CompactString::from(name))
        };
        (resolved, install_registry, None)
    } else {
        (Registry::default(), None, None)
    };

    let mut sources = cargo_config.source.clone();
    let env_created_sources = apply_source_environment(&mut sources)?;

    let initial_identity = RegistryIdentity::from_registry(&initial_registry)?;
    let mut matching_sources = Vec::new();
    for (name, source) in &sources {
        validate_source(name, source)?;
        if let Some(identity) = source_registry_identity(name, source)?
            && identity == initial_identity
        {
            matching_sources.push((name.clone(), source));
        }
    }

    if matching_sources.len() > 1 {
        let names = matching_sources
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Exit::RegistryParse.with(message!(
            "Multiple source definitions (`{names}`) declare the initial registry"
        )));
    }

    let replacement = matching_sources.first().and_then(|(name, source)| {
        source
            .replace_with
            .as_ref()
            .map(|_| (name.as_str(), source))
    });
    let (effective_registry, replacement_target) = if let Some((start, source)) = replacement {
        let replacement = source
            .replace_with
            .as_deref()
            .expect("replacement was selected by replace_with presence");
        resolve_replacement(
            start,
            replacement,
            &sources,
            &env_created_sources,
            cargo_config,
        )?
    } else {
        (initial_registry.clone(), None)
    };

    let auth_registry_name = if let Some(target) = replacement_target.as_deref() {
        select_auth_registry(cargo_config, cargo_home, target, &effective_registry)?
    } else {
        registry_name.clone()
    };
    let mirror_registry_name = if replacement_target.is_some() {
        auth_registry_name.clone()
    } else {
        // Without source replacement, preserve upstream mirror credential
        // precedence so `[registry].default` still wins over map order even
        // when `--index` is specified.
        configured_default_registry
    };
    let auth = auth_registry_name.as_deref().and_then(|name| {
        resolve_registry_auth(cargo_config, cargo_home, Some(name), &effective_registry)
    });
    let effective_index_url = effective_registry.cargo_install_index_arg();
    let mut resolved_registry =
        ResolvedRegistry::new(effective_registry.with_cargo_home(cargo_home), auth.clone());

    if replacement_target.is_some() {
        let original_crate_source = initial_registry
            .crate_source()
            .or_raise_err(Exit::UrlParse)?;
        resolved_registry = resolved_registry.with_crate_source(original_crate_source);
    }

    Ok(RegistrySelection {
        resolved_registry,
        effective_index_url,
        auth,
        #[cfg(test)]
        auth_registry_name,
        mirror_registry_name,
        cargo_install_registry,
        cargo_install_index,
    })
}

fn registry_by_name(cargo_config: &CargoConfig, name: &str) -> Result<Registry> {
    match registry_index_by_name(cargo_config, name) {
        Some(index) => parse_registry(&index),
        None if name.eq_ignore_ascii_case("crates-io") => Ok(Registry::default()),
        None => Err(Exit::UnknownRegistryName.with(message!(
            "Unknown registry name `{name}`; configure `CARGO_REGISTRIES_{name}_INDEX` or `[registries.{name}].index`"
        ))),
    }
}

fn normalize_source_name(name: &str) -> CompactString {
    CompactString::from(normalize_registry_name(name).replace('_', "-"))
}

fn apply_source_environment(
    sources: &mut BTreeMap<CompactString, Source>,
) -> Result<BTreeSet<CompactString>> {
    const SUFFIXES: &[&str] = &[
        "_LOCAL_REGISTRY",
        "_REPLACE_WITH",
        "_REGISTRY",
        "_DIRECTORY",
        "_GIT",
    ];

    // `vars_os`, since `vars` panics on any variable that isn't UTF-8.
    let source_env_vars: Vec<(String, String)> = env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            key.starts_with("CARGO_SOURCE_")
                .then(|| Some((key, value.into_string().ok()?)))?
        })
        .collect();

    // Known normalized source names from config and `replace-with` targets are
    // used to disambiguate `CARGO_SOURCE_<NAME>_LOCAL_REGISTRY` between
    // `<name>` + `_LOCAL_REGISTRY` and `<name>-local` + `_REGISTRY`.
    let mut known_sources: BTreeSet<CompactString> = sources
        .keys()
        .map(|name| normalize_source_name(name))
        .chain(
            sources
                .values()
                .filter_map(|source| source.replace_with.as_deref())
                .map(normalize_source_name),
        )
        .collect();
    for (key, value) in &source_env_vars {
        if let Some(raw_name) = key
            .strip_prefix("CARGO_SOURCE_")
            .and_then(|rest| rest.strip_suffix("_REPLACE_WITH"))
            && !raw_name.is_empty()
        {
            known_sources.insert(normalize_source_name(raw_name));
            if !value.is_empty() {
                known_sources.insert(normalize_source_name(value));
            }
        }
    }

    let mut env_created_sources = BTreeSet::new();
    for (key, value) in &source_env_vars {
        let Some(rest) = key.strip_prefix("CARGO_SOURCE_") else {
            continue;
        };
        let (raw_name, suffix) = if let Some(raw_local) = rest.strip_suffix("_LOCAL_REGISTRY")
            && !raw_local.is_empty()
        {
            let raw_reg = rest
                .strip_suffix("_REGISTRY")
                .expect("`_LOCAL_REGISTRY` ends with `_REGISTRY`");
            let norm_local = normalize_source_name(raw_local);
            let norm_reg = normalize_source_name(raw_reg);
            match (
                known_sources.contains(&norm_local),
                known_sources.contains(&norm_reg),
            ) {
                (true, true) => {
                    return Err(Exit::RegistryParse.with(message!(
                        "Environment variable `{key}` is ambiguous between source `{norm_local}` (`local-registry`) and source `{norm_reg}` (`registry`)"
                    )));
                }
                (false, true) => (raw_reg, "_REGISTRY"),
                _ => (raw_local, "_LOCAL_REGISTRY"),
            }
        } else {
            let Some((raw_name, suffix)) = SUFFIXES
                .iter()
                .find_map(|suffix| rest.strip_suffix(suffix).map(|name| (name, *suffix)))
            else {
                continue;
            };
            if raw_name.is_empty() {
                continue;
            }
            (raw_name, suffix)
        };

        let normalized = normalize_source_name(raw_name);
        let matches = sources
            .keys()
            .filter(|name| normalize_source_name(name) == normalized)
            .cloned()
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            return Err(Exit::RegistryParse.with(message!(
                "Cargo source names {} normalize to the same name `{normalized}`",
                matches
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let key = matches.first().cloned().unwrap_or_else(|| {
            env_created_sources.insert(normalized.clone());
            normalized
        });
        let source = sources.entry(key).or_default();
        match suffix {
            "_LOCAL_REGISTRY" => source.local_registry = Some(PathBuf::from(value)),
            "_REPLACE_WITH" => source.replace_with = Some(value.into()),
            "_REGISTRY" => source.registry = Some(value.into()),
            "_DIRECTORY" => source.directory = Some(PathBuf::from(value)),
            "_GIT" => source.git = Some(value.into()),
            _ => unreachable!("source suffixes are statically enumerated"),
        }
    }
    Ok(env_created_sources)
}

fn validate_source(name: &str, source: &Source) -> Result<()> {
    let locations = [
        source.registry.is_some(),
        source.local_registry.is_some(),
        source.directory.is_some(),
        source.git.is_some(),
    ]
    .into_iter()
    .filter(|set| *set)
    .count();
    if locations > 1 {
        return Err(Exit::RegistryParse.with(message!(
            "Cargo source `{name}` defines multiple locations; use only one of `registry`, `local-registry`, `directory`, or `git`"
        )));
    }

    if source.git.is_none()
        && (source.branch.is_some() || source.tag.is_some() || source.rev.is_some())
    {
        return Err(Exit::RegistryParse.with(message!(
            "Cargo source `{name}` uses `branch`, `tag`, or `rev` without a `git` source"
        )));
    }

    if name != "crates-io" && source.replace_with.is_none() && locations == 0 {
        return Err(Exit::RegistryParse.with(message!(
            "Cargo source `{name}` is empty; configure a replacement or source location"
        )));
    }

    Ok(())
}

fn source_registry_identity(name: &str, source: &Source) -> Result<Option<RegistryIdentity>> {
    if let Some(registry) = source.registry.as_deref() {
        return Ok(Some(RegistryIdentity::from_index(registry)?));
    }

    Ok((name == "crates-io").then_some(RegistryIdentity::CratesIo))
}

fn resolve_replacement(
    start: &str,
    replacement: &str,
    sources: &BTreeMap<CompactString, Source>,
    env_created_sources: &BTreeSet<CompactString>,
    cargo_config: &CargoConfig,
) -> Result<(Registry, Option<CompactString>)> {
    let mut visited = vec![CompactString::from(start), CompactString::from(replacement)];
    let mut current = replacement;

    loop {
        let source = source_by_reference(current, sources, env_created_sources)?;
        if let Some(source) = source {
            validate_source(current, source)?;
            if let Some(next) = source.replace_with.as_deref() {
                if visited.iter().any(|name| name == next) {
                    let chain = visited
                        .iter()
                        .chain(std::iter::once(&CompactString::from(next)))
                        .map(CompactString::as_str)
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    return Err(Exit::RegistryParse
                        .with(message!("Cargo source replacement cycle: {chain}")));
                }
                visited.push(CompactString::from(next));
                current = next;
                continue;
            }
        }

        let registry = match source {
            Some(source) if source.registry.is_some() => {
                parse_registry(source.registry.as_deref().expect("registry is present"))?
            }
            Some(source) if source.directory.is_some() || source.local_registry.is_some() => {
                return Err(Exit::RegistryParse.with(message!(
                    "Cargo source `{current}` is vendored or local. `cargo-binstall` supports only remote `registry = \"...\"` source replacements; use `cargo install` for directory and local-registry sources"
                )));
            }
            Some(source) if source.git.is_some() => {
                return Err(Exit::RegistryParse.with(message!(
                    "Cargo source `{current}` is a Git dependency source and cannot replace a registry source"
                )));
            }
            Some(_) if current.eq_ignore_ascii_case("crates-io") => Registry::default(),
            Some(_) => unreachable!("validated non-crates.io sources always have a location"),
            None if current.eq_ignore_ascii_case("crates-io") => Registry::default(),
            None => registry_by_name(cargo_config, current)?,
        };
        return Ok((registry, Some(CompactString::from(current))));
    }
}

/// Resolves an env-created source whose Cargo key may use hyphen normalization.
fn source_by_reference<'a>(
    reference: &str,
    sources: &'a BTreeMap<CompactString, Source>,
    env_created_sources: &BTreeSet<CompactString>,
) -> Result<Option<&'a Source>> {
    if let Some(source) = sources.get(reference) {
        return Ok(Some(source));
    }

    let normalized = normalize_source_name(reference);
    let mut matches = env_created_sources
        .iter()
        .filter(|name| normalize_source_name(name) == normalized)
        .filter_map(|name| sources.get(name.as_str()));
    let Some(source) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(Exit::RegistryParse.with(message!(
            "Cargo source reference `{reference}` matches multiple environment-defined sources"
        )));
    }
    Ok(Some(source))
}

fn registry_index_by_name(cargo_config: &CargoConfig, name: &str) -> Option<String> {
    get_registry_env_var(name, "INDEX")
        .or_else(|| cargo_config.get_registry_index(name).map(ToOwned::to_owned))
}

fn select_auth_registry(
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    target: &str,
    replacement_registry: &Registry,
) -> Result<Option<CompactString>> {
    let target_has_credentials =
        has_explicit_registry_credentials(cargo_config, cargo_home, target);
    let replacement_identity = RegistryIdentity::from_registry(replacement_registry)?;
    let target_index_mismatches = if target_has_credentials {
        match registry_index_by_name(cargo_config, target) {
            None => return Ok(Some(target.into())),
            Some(index) => {
                if RegistryIdentity::from_index(&index)? == replacement_identity {
                    return Ok(Some(target.into()));
                }
                true
            }
        }
    } else {
        false
    };

    let mut names = cargo_config.registries.keys().cloned().collect::<Vec<_>>();
    // `vars_os`, since `vars` panics on any variable that isn't UTF-8.
    names.extend(env::vars_os().filter_map(|(key, _)| {
        key.to_str()?
            .strip_prefix("CARGO_REGISTRIES_")?
            .strip_suffix("_INDEX")
            .map(normalize_source_name)
    }));
    names.sort();
    names.dedup();

    let mut matching_without_credentials = None;
    for name in names {
        let Some(index) = registry_index_by_name(cargo_config, &name) else {
            continue;
        };
        if RegistryIdentity::from_index(&index)? != replacement_identity {
            continue;
        }
        if has_explicit_registry_credentials(cargo_config, cargo_home, &name) {
            return Ok(Some(name));
        }
        matching_without_credentials.get_or_insert(name);
    }

    Ok(matching_without_credentials
        .map(Some)
        .unwrap_or_else(|| (!target_index_mismatches).then(|| target.into())))
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, fs, sync::Mutex};

    use binstalk::errors::FrameExt;
    use binstalk_types::{TempDir, crate_info::SourceType};
    use clap::{CommandFactory, FromArgMatches, error::ErrorKind};

    use super::*;
    use crate::args::Args;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        saved: Vec<(OsString, Option<OsString>)>,
    }

    impl EnvGuard {
        fn new(env_vars: &[(String, String)]) -> Self {
            let mut saved = Vec::new();
            for (key, value) in env::vars_os() {
                if let Some(key_str) = key.to_str()
                    && (key_str.starts_with("CARGO_SOURCE_")
                        || key_str.starts_with("CARGO_REGISTRIES_")
                        || key_str == "CARGO_REGISTRY_DEFAULT")
                {
                    saved.push((key.clone(), Some(value)));
                    // SAFETY: tests are run with cargo-nextest (one process per test)
                    // and additionally serialized under ENV_LOCK.
                    unsafe { env::remove_var(&key) };
                }
            }
            for (key, value) in env_vars {
                let os_key = OsString::from(key);
                if !saved.iter().any(|(existing, _)| existing == &os_key) {
                    saved.push((os_key, env::var_os(key)));
                }
                // SAFETY: as above.
                unsafe { env::set_var(key, value) };
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..).rev() {
                // SAFETY: as above.
                unsafe {
                    match value {
                        Some(value) => env::set_var(&key, value),
                        None => env::remove_var(&key),
                    }
                }
            }
        }
    }

    fn resolve_registry_with_env(
        args: &Args,
        cargo_config: &CargoConfig,
        cargo_home: &Path,
        env_vars: &[(String, String)],
    ) -> Result<RegistrySelection> {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let _guard = EnvGuard::new(env_vars);
        resolve_registry(
            args.index.as_ref(),
            args.registry.as_deref(),
            cargo_config,
            cargo_home,
        )
    }

    fn parse_args(values: &[&str]) -> Args {
        let matches = Args::command()
            .mut_args(|argument| argument.env(None::<&str>))
            .try_get_matches_from(
                ["cargo-binstall", "example"]
                    .into_iter()
                    .chain(values.iter().copied()),
            )
            .unwrap();
        Args::from_arg_matches(&matches).unwrap()
    }

    fn config(toml: &str) -> CargoConfig {
        CargoConfig::load_from_reader(toml.as_bytes(), Path::new(".")).unwrap()
    }

    fn error_text(error: &binstalk::errors::Exn) -> String {
        error.display_chain().to_string()
    }

    #[test]
    fn enterprise_source_replacement_preserves_logical_source_and_auth() {
        let cargo_home = TempDir::new().unwrap();
        fs::write(
            cargo_home.path().join("credentials.toml"),
            "[registries.ms_packagefeeproxy_io]\ntoken = \"Bearer secret\"\n",
        )
        .unwrap();
        let cargo_config = config(
            r#"
[source.crates-io]
replace-with = "ms_packagefeeproxy_io"

[source.ms_packagefeeproxy_io]
registry = "sparse+https://packages.example.com/index/"

[registries.ms_packagefeeproxy_io]
credential-provider = "cargo:token"
"#,
        );

        let selection =
            resolve_registry_with_env(&parse_args(&[]), &cargo_config, cargo_home.path(), &[])
                .unwrap();

        assert_eq!(
            selection.effective_index_url,
            "sparse+https://packages.example.com/index"
        );
        assert_eq!(
            selection.auth_registry_name.as_deref(),
            Some("ms_packagefeeproxy_io")
        );
        assert!(selection.auth.is_some());
        let source = selection.resolved_registry.crate_source().unwrap();
        assert!(matches!(source.source_type, SourceType::Registry));
        assert_eq!(
            source.url.as_str(),
            "https://github.com/rust-lang/crates.io-index"
        );
        assert_eq!(selection.cargo_install_registry, None);
        assert_eq!(selection.cargo_install_index, None);
    }

    #[test]
    fn direct_replacement_can_reference_registry_without_source() {
        let cargo_config = config(
            r#"
[source.crates-io]
replace-with = "mirror"

[registries.mirror]
index = "sparse+https://mirror.example.com/index/"
"#,
        );
        let selection =
            resolve_registry_with_env(&parse_args(&[]), &cargo_config, Path::new("."), &[])
                .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://mirror.example.com/index"
        );
    }

    #[cfg(feature = "git")]
    #[test]
    fn direct_file_git_registry_accepts_missing_credentials() {
        let cargo_config = config(
            r#"
[registries.local]
index = "file:///registry-index"
"#,
        );
        let selection = resolve_registry_with_env(
            &parse_args(&["--registry", "local"]),
            &cargo_config,
            Path::new("."),
            &[],
        )
        .unwrap();
        assert_eq!(selection.effective_index_url, "file:///registry-index");
    }

    #[cfg(feature = "git")]
    #[test]
    fn crates_io_replacement_supports_file_git_registry() {
        let cargo_config = config(
            r#"
[source.crates-io]
replace-with = "local"
[source.local]
registry = "file:///registry-index"
"#,
        );
        let selection =
            resolve_registry_with_env(&parse_args(&[]), &cargo_config, Path::new("."), &[])
                .unwrap();
        assert_eq!(selection.effective_index_url, "file:///registry-index");
    }

    #[test]
    fn replacement_chains_resolve_and_cycles_report_the_path() {
        let cargo_config = config(
            r#"
[source.crates-io]
replace-with = "a"
[source.a]
replace-with = "b"
[source.b]
registry = "sparse+https://mirror.example.com/"
"#,
        );
        let selection =
            resolve_registry_with_env(&parse_args(&[]), &cargo_config, Path::new("."), &[])
                .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://mirror.example.com/"
        );

        let cyclic = config(
            r#"
[source.crates-io]
replace-with = "a"
[source.a]
replace-with = "b"
[source.b]
replace-with = "a"
"#,
        );
        let error =
            resolve_registry_with_env(&parse_args(&[]), &cyclic, Path::new("."), &[]).unwrap_err();
        assert!(error_text(&error).contains("a -> b -> a"));
    }

    #[test]
    fn canonical_matching_distinguishes_sparse_git_and_names() {
        let cargo_config = config(
            r#"
[source.named]
registry = "sparse+https://registry.example.com/index"
"#,
        );
        let index_args = parse_args(&["--index", "sparse+https://registry.example.com/index/"]);
        let selection = resolve_registry_with_env(
            &index_args,
            &cargo_config,
            Path::new("."),
            &[
                ("CARGO_SOURCE_NAMED_REPLACE_WITH".into(), "mirror".into()),
                (
                    "CARGO_REGISTRIES_MIRROR_INDEX".into(),
                    "sparse+https://mirror.example.com/".into(),
                ),
                (
                    "CARGO_REGISTRIES_MIRROR_TOKEN".into(),
                    "Bearer mirror-token".into(),
                ),
            ],
        )
        .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://mirror.example.com/"
        );
        assert_eq!(selection.auth_registry_name.as_deref(), Some("mirror"));
        assert!(selection.auth.is_some());
        assert_eq!(
            selection.cargo_install_index.as_deref(),
            Some("sparse+https://registry.example.com/index")
        );
        assert_eq!(selection.cargo_install_registry, None);
        let source = selection.resolved_registry.crate_source().unwrap();
        assert!(matches!(source.source_type, SourceType::Sparse));
        assert_eq!(source.url.as_str(), "https://registry.example.com/index");

        let named = config(
            r#"
[source.named]
registry = "sparse+https://registry.example.com/index/"
replace-with = "mirror"
[source.mirror]
registry = "sparse+https://mirror.example.com/"
[registries.named]
index = "sparse+https://registry.example.com/index"
"#,
        );
        let selection = resolve_registry_with_env(
            &parse_args(&["--registry", "named"]),
            &named,
            Path::new("."),
            &[],
        )
        .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://mirror.example.com/"
        );
        assert_eq!(selection.cargo_install_registry.as_deref(), Some("named"));
        assert_eq!(selection.cargo_install_index, None);
        let source = selection.resolved_registry.crate_source().unwrap();
        assert!(matches!(source.source_type, SourceType::Sparse));
        assert_eq!(source.url.as_str(), "https://registry.example.com/index");

        let coincidental = config(
            r#"
[source.private]
registry = "sparse+https://other.example.com/"
replace-with = "hijack"
[source.hijack]
registry = "sparse+https://hijack.example.com/"
[registries.private]
index = "sparse+https://private.example.com/"
"#,
        );
        let selection = resolve_registry_with_env(
            &parse_args(&["--registry", "private"]),
            &coincidental,
            Path::new("."),
            &[],
        )
        .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://private.example.com/"
        );

        assert_ne!(
            RegistryIdentity::from_index("sparse+https://example.com/").unwrap(),
            RegistryIdentity::from_index("https://example.com/").unwrap()
        );
        assert_eq!(
            RegistryIdentity::from_index("sparse+https://index.crates.io/").unwrap(),
            RegistryIdentity::CratesIo
        );
        assert_eq!(
            RegistryIdentity::from_index("https://github.com/rust-lang/crates.io-index.git/")
                .unwrap(),
            RegistryIdentity::CratesIo
        );
    }

    #[cfg(feature = "git")]
    #[test]
    fn git_registry_matching_uses_cargo_canonicalization() {
        let cargo_config = config(
            r#"
[source.custom]
registry = "https://example.com/index"
replace-with = "mirror"
[source.mirror]
registry = "sparse+https://mirror.example.com/"
"#,
        );
        let selection = resolve_registry_with_env(
            &parse_args(&["--index", "https://example.com/index.git"]),
            &cargo_config,
            Path::new("."),
            &[],
        )
        .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://mirror.example.com/"
        );
    }

    #[cfg(feature = "git")]
    #[test]
    fn github_git_schemes_match_under_source_replacement() {
        let cargo_config = config(
            r#"
[source.github]
registry = "ssh://git@github.com/org/index.git"
replace-with = "mirror"
[source.mirror]
registry = "sparse+https://mirror.example.com/"
"#,
        );

        let https_identity = RegistryIdentity::from_index("https://github.com/org/index").unwrap();
        let ssh_identity =
            RegistryIdentity::from_index("ssh://git@github.com/org/index.git").unwrap();
        assert_eq!(ssh_identity, https_identity);

        let selection = resolve_registry_with_env(
            &parse_args(&["--index", "https://github.com/org/index"]),
            &cargo_config,
            Path::new("."),
            &[],
        )
        .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://mirror.example.com/"
        );
    }

    #[test]
    fn sparse_install_ignores_unrelated_git_registry_without_git_backend() {
        let cargo_config = config(
            r#"
[source.other_git]
registry = "https://example.com/other.git"
"#,
        );

        let selection =
            resolve_registry_with_env(&parse_args(&[]), &cargo_config, Path::new("."), &[])
                .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://index.crates.io/"
        );
    }

    #[test]
    fn source_environment_overrides_fields_and_rejects_ambiguity() {
        let cargo_config =
            config("[source.My_Mirror]\nregistry = \"sparse+https://old.example.com/\"\n");
        let env = [
            (
                "CARGO_SOURCE_MY_MIRROR_LOCAL_REGISTRY".into(),
                "vendor".into(),
            ),
            (
                "CARGO_SOURCE_MY_MIRROR_REGISTRY".into(),
                "sparse+https://new.example.com/".into(),
            ),
        ];
        let mut sources = cargo_config.source.clone();
        {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
            let _guard = EnvGuard::new(&env);
            apply_source_environment(&mut sources).unwrap();
        }
        assert_eq!(
            sources["My_Mirror"].registry.as_deref(),
            Some("sparse+https://new.example.com/")
        );
        assert_eq!(
            sources["My_Mirror"].local_registry.as_deref(),
            Some(Path::new("vendor"))
        );

        let ambiguous = config(
            "[source.my-mirror]\nregistry = \"sparse+https://a.example.com/\"\n\
             [source.my_mirror]\nregistry = \"sparse+https://b.example.com/\"\n",
        );
        let error = resolve_registry_with_env(
            &parse_args(&[]),
            &ambiguous,
            Path::new("."),
            &[("CARGO_SOURCE_MY_MIRROR_REPLACE_WITH".into(), "other".into())],
        )
        .unwrap_err();
        assert!(error_text(&error).contains("normalize"));
    }

    #[test]
    fn environment_only_source_references_accept_underscores() {
        let selection = resolve_registry_with_env(
            &parse_args(&[]),
            &CargoConfig::default(),
            Path::new("."),
            &[
                (
                    "CARGO_SOURCE_CRATES_IO_REPLACE_WITH".into(),
                    "my_mirror".into(),
                ),
                (
                    "CARGO_SOURCE_MY_MIRROR_REGISTRY".into(),
                    "sparse+https://mirror.example.com/".into(),
                ),
            ],
        )
        .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://mirror.example.com/"
        );
    }

    #[test]
    fn validates_source_shapes_and_replacement_kinds() {
        for (toml, expected) in [
            (
                "[source.crates-io]\nreplace-with = \"x\"\nregistry = \"sparse+https://x.example/\"\ndirectory = \".\"\n",
                "multiple locations",
            ),
            ("[source.crates-io]\nbranch = \"main\"\n", "without a `git`"),
            ("[source.empty]\n", "is empty"),
            (
                "[source.crates-io]\nreplace-with = \"x\"\n[source.x]\ngit = \"https://example.com/repo\"\n",
                "Git dependency source",
            ),
            (
                "[source.crates-io]\nreplace-with = \"x\"\n[source.x]\ndirectory = \"vendor\"\n",
                "use `cargo install`",
            ),
            (
                "[source.crates-io]\nreplace-with = \"x\"\n[source.x]\nlocal-registry = \"vendor\"\n",
                "use `cargo install`",
            ),
        ] {
            let error =
                resolve_registry_with_env(&parse_args(&[]), &config(toml), Path::new("."), &[])
                    .unwrap_err();
            assert!(
                error_text(&error).contains(expected),
                "expected `{expected}` in {error}"
            );
        }
    }

    #[test]
    fn duplicate_canonical_source_definitions_are_rejected() {
        let cargo_config = config(
            r#"
[source.crates-io]
registry = "sparse+https://index.crates.io/"
[source.also-crates-io]
registry = "sparse+https://index.crates.io"
"#,
        );
        let error = resolve_registry_with_env(&parse_args(&[]), &cargo_config, Path::new("."), &[])
            .unwrap_err();
        assert!(error_text(&error).contains("Multiple source definitions"));
    }

    #[test]
    fn replacement_auth_falls_back_to_matching_registry() {
        let cargo_home = TempDir::new().unwrap();
        fs::write(
            cargo_home.path().join("credentials.toml"),
            "[registries.credential-name]\ntoken = \"Bearer secret\"\n",
        )
        .unwrap();
        let cargo_config = config(
            r#"
[source.crates-io]
replace-with = "source-name"
[source.source-name]
registry = "sparse+https://mirror.example.com/"
[registries.credential-name]
index = "sparse+https://mirror.example.com/"
credential-provider = "cargo:token"
"#,
        );
        let selection =
            resolve_registry_with_env(&parse_args(&[]), &cargo_config, cargo_home.path(), &[])
                .unwrap();
        assert_eq!(
            selection.auth_registry_name.as_deref(),
            Some("credential-name")
        );
        assert!(selection.auth.is_some());
    }

    #[test]
    fn replacement_auth_ignores_credentials_for_a_different_index() {
        let cargo_home = TempDir::new().unwrap();
        fs::write(
            cargo_home.path().join("credentials.toml"),
            "[registries.mirror]\ntoken = \"wrong\"\n[registries.other]\ntoken = \"right\"\n",
        )
        .unwrap();
        let cargo_config = config(
            r#"
[source.crates-io]
replace-with = "mirror"
[source.mirror]
registry = "sparse+https://a.example/index/"
[registries.mirror]
index = "sparse+https://b.example/index/"
credential-provider = "cargo:token"
[registries.other]
index = "sparse+https://a.example/index/"
credential-provider = "cargo:token"
"#,
        );
        let selection =
            resolve_registry_with_env(&parse_args(&[]), &cargo_config, cargo_home.path(), &[])
                .unwrap();
        assert_eq!(selection.auth_registry_name.as_deref(), Some("other"));
        assert_eq!(selection.auth.unwrap().header().to_str().unwrap(), "right");

        let no_matching_registry = config(
            r#"
[source.crates-io]
replace-with = "mirror"
[source.mirror]
registry = "sparse+https://a.example/index/"
[registries.mirror]
index = "sparse+https://b.example/index/"
credential-provider = "cargo:token"
"#,
        );
        let selection = resolve_registry_with_env(
            &parse_args(&[]),
            &no_matching_registry,
            cargo_home.path(),
            &[],
        )
        .unwrap();
        assert!(selection.auth_registry_name.is_none());
        assert!(selection.auth.is_none());
    }

    #[test]
    fn source_parse_errors_redact_url_credentials_from_the_full_chain() {
        let secret = "synthetic-registry-secret";
        let cargo_config = config(&format!(
            "[source.crates-io]\nregistry = \"sparse+https://user:{secret}@[invalid\"\n"
        ));
        let error = resolve_registry_with_env(&parse_args(&[]), &cargo_config, Path::new("."), &[])
            .unwrap_err();
        assert!(!error_text(&error).contains(secret));
    }

    #[test]
    fn unreplaced_default_crates_io_does_not_resolve_auth() {
        let cargo_home = TempDir::new().unwrap();
        let cargo_config = CargoConfig::default();
        let selection = resolve_registry_with_env(
            &parse_args(&[]),
            &cargo_config,
            cargo_home.path(),
            &[("CARGO_REGISTRIES_CRATES_IO_TOKEN".into(), "secret".into())],
        )
        .unwrap();
        assert_eq!(selection.auth_registry_name, None);
        assert!(selection.auth.is_none());
    }

    #[test]
    fn cli_index_and_registry_precedence_are_preserved() {
        let cargo_config = config(
            r#"
[registry]
default = "config-default"
[registries.config-default]
index = "sparse+https://config.example.com/"
"#,
        );
        let index = resolve_registry_with_env(
            &parse_args(&["--index", "sparse+https://cli.example.com/"]),
            &cargo_config,
            Path::new("."),
            &[],
        )
        .unwrap();
        assert_eq!(
            index.cargo_install_index.as_deref(),
            Some("sparse+https://cli.example.com/")
        );
        assert_eq!(index.cargo_install_registry, None);

        let registry = resolve_registry_with_env(
            &parse_args(&["--registry", "crates-io"]),
            &cargo_config,
            Path::new("."),
            &[],
        )
        .unwrap();
        assert_eq!(
            registry.cargo_install_registry.as_deref(),
            Some("crates-io")
        );
    }

    #[test]
    fn cli_index_and_registry_conflict_in_clap() {
        let error = Args::command()
            .mut_args(|argument| argument.env(None::<&str>))
            .try_get_matches_from([
                "cargo-binstall",
                "--index",
                "sparse+https://cli.example.com/",
                "--registry",
                "private",
                "example",
            ])
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn cli_index_overrides_config_registry_default_while_preserving_mirror_preference() {
        let cargo_config = config(
            r#"
[registry]
default = "preferred"
[registries.preferred]
index = "sparse+https://shared.example.com/preferred/"
"#,
        );
        let from_index = parse_args(&["--index", "sparse+https://cli.example.com/"]);
        let selection =
            resolve_registry_with_env(&from_index, &cargo_config, Path::new("."), &[]).unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://cli.example.com/"
        );
        assert_eq!(
            selection.cargo_install_index.as_deref(),
            Some("sparse+https://cli.example.com/")
        );
        assert_eq!(selection.auth_registry_name, None);
        assert_eq!(selection.mirror_registry_name.as_deref(), Some("preferred"));
    }

    #[test]
    fn source_env_disambiguates_local_suffix_against_known_sources() {
        let cargo_config = config(
            r#"
[source.crates-io]
replace-with = "my-local"
[source.my-local]
registry = "sparse+https://old.example.com/"
"#,
        );
        let selection = resolve_registry_with_env(
            &parse_args(&[]),
            &cargo_config,
            Path::new("."),
            &[(
                "CARGO_SOURCE_MY_LOCAL_REGISTRY".into(),
                "sparse+https://updated.example.com/".into(),
            )],
        )
        .unwrap();
        assert_eq!(
            selection.effective_index_url,
            "sparse+https://updated.example.com/"
        );

        let ambiguous_config = config(
            r#"
[source.my]
registry = "sparse+https://my.example.com/"
[source.my-local]
registry = "sparse+https://my-local.example.com/"
"#,
        );
        let error = resolve_registry_with_env(
            &parse_args(&[]),
            &ambiguous_config,
            Path::new("."),
            &[(
                "CARGO_SOURCE_MY_LOCAL_REGISTRY".into(),
                "sparse+https://updated.example.com/".into(),
            )],
        )
        .unwrap_err();
        assert!(error_text(&error).contains("ambiguous"));
    }

    #[test]
    fn explicit_crates_io_overrides_registry_default_environment() {
        let cargo_config = config(
            r#"
[registries.private]
index = "sparse+https://private.example.com/"
"#,
        );
        let selection = resolve_registry_with_env(
            &parse_args(&["--registry", "crates-io"]),
            &cargo_config,
            Path::new("."),
            &[("CARGO_REGISTRY_DEFAULT".into(), "private".into())],
        )
        .unwrap();
        assert_eq!(
            selection.cargo_install_registry.as_deref(),
            Some("crates-io")
        );
    }
}
