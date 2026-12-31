use std::path::Path;

use binstalk::{
    errors::{Exit, Result, ResultExt, message},
    registry::Registry,
};
use binstalk_manifests::cargo_config::{Config as CargoConfig, Source};
use binstalk_types::{SecretString, crate_info::CrateSource, fs::Fs};
use compact_str::CompactString;

use crate::{
    mirror_credentials,
    registry_auth::{get_registry_env_var, resolve_registry_auth},
};

#[derive(Debug)]
pub(crate) struct RegistrySelection {
    pub(crate) registry: Registry,
    pub(crate) cargo_install_registry: Option<CompactString>,
    pub(crate) cargo_install_index: Option<CompactString>,
}

pub(crate) fn resolve_registry(
    fs: &dyn Fs,
    index: Option<&Registry>,
    registry: Option<&str>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
) -> Result<RegistrySelection> {
    let registry_name = index.is_none().then(|| {
        registry.map(CompactString::from).or_else(|| {
            cargo_config
                .registry
                .as_ref()
                .and_then(|registry| registry.default.clone())
        })
    });
    let registry_name = registry_name.flatten();

    let (initial_registry, cargo_install_registry, cargo_install_index) = if let Some(index) = index
    {
        (
            index.clone(),
            None,
            Some(index.cargo_install_index_arg().into()),
        )
    } else if let Some(name) = registry_name.as_deref() {
        let cargo_install_registry = if name.eq_ignore_ascii_case("crates-io") {
            registry.map(|_| CompactString::const_new("crates-io"))
        } else {
            Some(name.into())
        };
        (
            registry_by_name(cargo_config, name)?,
            cargo_install_registry,
            None,
        )
    } else {
        (Registry::default(), None, None)
    };

    let initial_source = initial_registry.crate_source();
    let mut source_matches = cargo_config.source.iter().filter_map(|(name, source)| {
        source_crate_source(name, source)
            .filter(|source| source == &initial_source)
            .map(|_| (name.as_str(), source))
    });

    let source_match = source_matches.next();
    if let Some((other_name, _)) = source_matches.next() {
        let first_name = source_match.map(|(name, _)| name).unwrap();
        return Err(Exit::RegistryParse.with(message!(
            "Multiple Cargo sources `{first_name}` and `{other_name}` match the registry source"
        )));
    }

    let (registry, token, replaced) = if let Some((source_name, source)) = source_match
        .and_then(|(name, source)| source.replace_with.as_deref().map(|next| (name, next)))
    {
        let registry =
            resolve_replacement(source_name, source, &cargo_config.source, cargo_config)?;
        let token = resolve_replacement_auth(fs, cargo_config, cargo_home, &registry);
        (registry, token, true)
    } else {
        let token = registry_name.as_deref().and_then(|name| {
            resolve_registry_auth(fs, cargo_config, cargo_home, Some(name), &initial_registry)
        });
        (initial_registry, token, false)
    };

    let registry = registry.with_token(token);
    let registry = if replaced {
        registry.with_crate_source(initial_source)
    } else {
        registry
    };

    Ok(RegistrySelection {
        registry,
        cargo_install_registry,
        cargo_install_index,
    })
}

fn source_crate_source(name: &str, source: &Source) -> Option<CrateSource> {
    if let Some(index) = source.registry.as_deref() {
        index
            .parse::<Registry>()
            .ok()
            .map(|registry| registry.crate_source())
    } else if name == "crates-io" {
        Some(CrateSource::cratesio_registry())
    } else {
        None
    }
}

fn registry_index_by_name(cargo_config: &CargoConfig, name: &str) -> Option<CompactString> {
    get_registry_env_var(name, "INDEX")
        .map(Into::into)
        .or_else(|| cargo_config.get_registry_index(name).map(Into::into))
}

fn parse_registry(index: &str) -> Result<Registry> {
    index.parse().or_raise_err(Exit::RegistryParse)
}

fn registry_by_name(cargo_config: &CargoConfig, name: &str) -> Result<Registry> {
    if let Some(index) = registry_index_by_name(cargo_config, name) {
        parse_registry(&index)
    } else if name.eq_ignore_ascii_case("crates-io") {
        Ok(Registry::default())
    } else {
        Err(Exit::UnknownRegistryName.with(message!(
            "Unknown registry name {name}, env `CARGO_REGISTRIES_{name}_INDEX` nor is it in .cargo/config.toml"
        )))
    }
}

fn resolve_replacement(
    start: &str,
    next: &str,
    sources: &std::collections::BTreeMap<CompactString, Source>,
    cargo_config: &CargoConfig,
) -> Result<Registry> {
    let mut visited = vec![start];
    let mut current = next;

    loop {
        if visited.contains(&current) {
            let mut chain = visited;
            chain.push(current);
            return Err(Exit::RegistryParse.with(message!(
                "Cargo source replacement cycle: {}",
                chain.join(" -> ")
            )));
        }
        visited.push(current);

        let Some(source) = sources.get(current) else {
            return registry_by_name(cargo_config, current);
        };

        if let Some(next) = source.replace_with.as_deref() {
            current = next;
        } else if let Some(index) = source.registry.as_deref() {
            return parse_registry(index);
        } else if current == "crates-io" {
            return Ok(Registry::default());
        } else {
            return Err(Exit::RegistryParse.with(message!(
                "Cargo source `{current}` is not a remote registry source; only remote `registry` sources are supported; use `cargo install` for local or vendored sources"
            )));
        }
    }
}

fn resolve_replacement_auth(
    fs: &dyn Fs,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    effective_registry: &Registry,
) -> Option<SecretString> {
    let effective_source = effective_registry.crate_source();
    mirror_credentials::registry_names(cargo_config, None)
        .into_iter()
        .find(|name| {
            registry_index_by_name(cargo_config, name)
                .and_then(|index| parse_registry(&index).ok())
                .is_some_and(|candidate| candidate.crate_source() == effective_source)
        })
        .and_then(|name| {
            resolve_registry_auth(
                fs,
                cargo_config,
                cargo_home,
                Some(&name),
                effective_registry,
            )
        })
}

#[cfg(test)]
mod tests {
    use std::{env, fs, io::Cursor};

    use binstalk::fs::NativeFs;
    use binstalk_types::errors::FrameExt;
    use tempfile::TempDir;

    use super::*;

    fn load(config: &str) -> CargoConfig {
        CargoConfig::load_from_reader(&NativeFs::default(), Cursor::new(config), Path::new(""))
            .unwrap()
    }

    fn resolve(config: &CargoConfig, registry: Option<&str>) -> RegistrySelection {
        let cargo_home = TempDir::new().unwrap();
        resolve_registry(
            &NativeFs::default(),
            None,
            registry,
            config,
            cargo_home.path(),
        )
        .unwrap()
    }

    #[test]
    fn enterprise_proxy_replaces_crates_io() {
        let config = load(
            r#"
[source.crates-io]
replace-with = "ms_packagefeeproxy_io"

[source.ms_packagefeeproxy_io]
registry = "sparse+https://ms-packagefeeproxy.io/index/"

[registries.ms_packagefeeproxy_io]
index = "sparse+https://ms-packagefeeproxy.io/index/"
credential-provider = "cargo:token"
"#,
        );

        let selection = resolve(&config, None);
        assert_eq!(
            selection.registry.crate_source(),
            CrateSource::cratesio_registry()
        );
        assert_eq!(
            selection.registry.cargo_install_index_arg(),
            "sparse+https://ms-packagefeeproxy.io/index"
        );
        assert_eq!(selection.cargo_install_registry, None);

        let cargo_home = TempDir::new().unwrap();
        fs::write(
            cargo_home.path().join("credentials.toml"),
            r#"
[registries.ms_packagefeeproxy_io]
token = "proxy-token"
"#,
        )
        .unwrap();
        let registry: Registry = "sparse+https://ms-packagefeeproxy.io/index/"
            .parse()
            .unwrap();
        let token =
            resolve_replacement_auth(&NativeFs::default(), &config, cargo_home.path(), &registry)
                .unwrap();
        assert_eq!(token.as_str(), "proxy-token");
    }

    #[test]
    fn replacement_auth_ignores_source_name_without_registry_name() {
        let config = load(
            r#"
[source.crates-io]
replace-with = "private-source"

[source.private-source]
registry = "sparse+https://private.example.com/index/"
"#,
        );
        // SAFETY: this test uses a unique environment variable.
        unsafe {
            env::set_var("CARGO_REGISTRIES_PRIVATE_SOURCE_TOKEN", "source-token");
        }
        let registry: Registry = "sparse+https://private.example.com/index/".parse().unwrap();
        let cargo_home = TempDir::new().unwrap();

        assert!(
            resolve_replacement_auth(&NativeFs::default(), &config, cargo_home.path(), &registry,)
                .is_none()
        );

        // SAFETY: as above.
        unsafe {
            env::remove_var("CARGO_REGISTRIES_PRIVATE_SOURCE_TOKEN");
        }
    }

    #[test]
    fn replacement_auth_matches_registry_index_under_different_name() {
        let config = load(
            r#"
[registries.credentials]
index = "sparse+https://private.example.com/index/"
"#,
        );
        // SAFETY: this test uses a unique environment variable.
        unsafe {
            env::set_var("CARGO_REGISTRIES_CREDENTIALS_TOKEN", "registry-token");
        }
        let registry: Registry = "sparse+https://private.example.com/index/".parse().unwrap();
        let cargo_home = TempDir::new().unwrap();

        let token =
            resolve_replacement_auth(&NativeFs::default(), &config, cargo_home.path(), &registry)
                .unwrap();
        assert_eq!(&**token, "registry-token");

        // SAFETY: as above.
        unsafe {
            env::remove_var("CARGO_REGISTRIES_CREDENTIALS_TOKEN");
        }
    }

    #[test]
    fn replacement_auth_matches_env_only_registry() {
        // SAFETY: this test uses unique environment variables.
        unsafe {
            env::set_var(
                "CARGO_REGISTRIES_ENV_AUTH_INDEX",
                "sparse+https://env.example.com/index/",
            );
            env::set_var("CARGO_REGISTRIES_ENV_AUTH_TOKEN", "env-token");
        }
        let registry: Registry = "sparse+https://env.example.com/index".parse().unwrap();
        let cargo_home = TempDir::new().unwrap();

        let token = resolve_replacement_auth(
            &NativeFs::default(),
            &CargoConfig::default(),
            cargo_home.path(),
            &registry,
        )
        .unwrap();
        assert_eq!(&**token, "env-token");

        // SAFETY: as above.
        unsafe {
            env::remove_var("CARGO_REGISTRIES_ENV_AUTH_INDEX");
            env::remove_var("CARGO_REGISTRIES_ENV_AUTH_TOKEN");
        }
    }

    #[test]
    fn chained_replacement_falls_back_to_registry_name() {
        let config = load(
            r#"
[source.crates-io]
replace-with = "first"

[source.first]
replace-with = "second"

[registries.second]
index = "sparse+https://second.example.com/index/"
"#,
        );

        let selection = resolve(&config, None);
        assert_eq!(
            selection.registry.cargo_install_index_arg(),
            "sparse+https://second.example.com/index"
        );
    }

    #[test]
    fn replacement_cycle_reports_chain() {
        let config = load(
            r#"
[source.crates-io]
replace-with = "first"

[source.first]
replace-with = "second"

[source.second]
replace-with = "first"
"#,
        );
        let cargo_home = TempDir::new().unwrap();

        let err = resolve_registry(&NativeFs::default(), None, None, &config, cargo_home.path())
            .unwrap_err();
        assert!(
            err.display_chain()
                .to_string()
                .contains("crates-io -> first -> second -> first")
        );
    }

    #[test]
    fn terminal_non_registry_source_suggests_cargo_install() {
        let config = load(
            r#"
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
"#,
        );
        let cargo_home = TempDir::new().unwrap();

        let err = resolve_registry(&NativeFs::default(), None, None, &config, cargo_home.path())
            .unwrap_err();
        assert!(err.display_chain().to_string().contains("cargo install"));
    }

    #[test]
    fn source_names_are_exact() {
        let config = load(
            r#"
[source.crates_io]
replace-with = "replacement"

[source.replacement]
registry = "sparse+https://replacement.example.com/index/"
"#,
        );

        let selection = resolve(&config, None);
        assert_eq!(
            selection.registry.cargo_install_index_arg(),
            Registry::default().cargo_install_index_arg()
        );

        let config = load(
            r#"
[registries.my-mirror]
index = "sparse+https://mirror.example.com/index/"

[source.my_mirror]
replace-with = "replacement"

[source.replacement]
registry = "sparse+https://replacement.example.com/index/"
"#,
        );
        let selection = resolve(&config, Some("my-mirror"));
        assert_eq!(
            selection.registry.cargo_install_index_arg(),
            "sparse+https://mirror.example.com/index"
        );

        let config = load(
            r#"
[source.crates-io]
replace-with = "my-mirror"

[source.my_mirror]
registry = "sparse+https://replacement.example.com/index/"
"#,
        );
        let cargo_home = TempDir::new().unwrap();
        let err = resolve_registry(&NativeFs::default(), None, None, &config, cargo_home.path())
            .unwrap_err();
        assert!(
            err.display_chain()
                .to_string()
                .contains("Unknown registry name my-mirror")
        );
    }

    #[test]
    fn explicit_crates_io_overrides_default_registry() {
        let config = load(
            r#"
[registry]
default = "private"

[registries.private]
index = "sparse+https://private.example.com/index/"
"#,
        );

        let selection = resolve(&config, Some("crates-io"));
        assert_eq!(
            selection.cargo_install_registry.as_deref(),
            Some("crates-io")
        );
        assert_eq!(
            selection.registry.crate_source(),
            CrateSource::cratesio_registry()
        );
    }

    #[test]
    fn explicit_index_replacement_preserves_index_arg_and_source() {
        let config = load(
            r#"
[source.logical]
registry = "sparse+https://logical.example.com/index/"
replace-with = "replacement"

[source.replacement]
registry = "sparse+https://replacement.example.com/index/"
"#,
        );
        let index: Registry = "sparse+https://logical.example.com/index/".parse().unwrap();
        let initial_source = index.crate_source();
        let cargo_home = TempDir::new().unwrap();

        let selection = resolve_registry(
            &NativeFs::default(),
            Some(&index),
            None,
            &config,
            cargo_home.path(),
        )
        .unwrap();

        assert_eq!(
            selection.cargo_install_index.as_deref(),
            Some(index.cargo_install_index_arg().as_str())
        );
        assert_eq!(selection.registry.crate_source(), initial_source);
        assert_eq!(
            selection.registry.cargo_install_index_arg(),
            "sparse+https://replacement.example.com/index"
        );
    }

    #[test]
    fn multiple_matching_sources_are_rejected() {
        let config = load(
            r#"
[source.crates-io]
replace-with = "one"

[source.alias]
registry = "sparse+https://index.crates.io/"
replace-with = "one"

[source.one]
registry = "sparse+https://one.example.com/index/"
"#,
        );
        let cargo_home = TempDir::new().unwrap();

        let err = resolve_registry(&NativeFs::default(), None, None, &config, cargo_home.path())
            .unwrap_err();
        assert!(
            err.display_chain()
                .to_string()
                .contains("Multiple Cargo sources")
        );
    }
}
