//! Which registry to install from, by `--index`, `--registry` and cargo's config.

use std::{env, path::Path};

use binstalk::{
    errors::{Exit, Result, ResultExt, message},
    fs::NativeFs,
};
use binstalk_manifests::cargo_config::Config as CargoConfig;
use binstalk_registry::RegistryBuilder;
use compact_str::CompactString;
use tracing::warn;

use crate::registry_auth::{credential_provider, get_registry_env_var};

#[derive(Debug)]
pub(crate) struct ResolvedRegistry {
    /// With its credential provider.
    pub(crate) registry: RegistryBuilder,
    /// The `--registry` of `cargo install`.
    pub(crate) cargo_install_registry: Option<CompactString>,
    /// The `--index` of `cargo install`.
    pub(crate) cargo_install_index: Option<CompactString>,
}

/// * `index` - `--index`, wins over `registry_name`.
/// * `registry_name` - `--registry`, or the default one of cargo's config.
pub(crate) fn resolve_registry(
    fs: &NativeFs,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    index: Option<RegistryBuilder>,
    registry_name: Option<CompactString>,
) -> Result<ResolvedRegistry> {
    // `--index` has no name, whatever the default registry is.
    let name = registry_name.filter(|_| index.is_none());
    let cargo_install_index = index
        .as_ref()
        .map(|index| index.cargo_install_index_arg().into());

    let provider_name = match &index {
        Some(index) => name_of_index(cargo_config, index),
        None => name.clone(),
    };

    let registry = match (index, name.as_deref()) {
        (Some(index), _) => index,
        (None, Some(name)) => registry_by_name(cargo_config, name)?,
        (None, None) => RegistryBuilder::default(),
    };

    let provider = credential_provider(
        fs,
        cargo_config,
        cargo_home,
        provider_name.as_deref(),
        &registry,
    );

    Ok(ResolvedRegistry {
        registry: registry.with_credential_provider(provider),
        cargo_install_registry: name.filter(|name| !is_crates_io(name)),
        cargo_install_index,
    })
}

fn registry_by_name(cargo_config: &CargoConfig, name: &str) -> Result<RegistryBuilder> {
    if let Some(index) = registry_index(cargo_config, name) {
        index.parse().or_raise_err(Exit::RegistryParse)
    } else if is_crates_io(name) {
        Ok(RegistryBuilder::default())
    } else {
        Err(Exit::UnknownRegistryName.with(message!(
            "Unknown registry name {name}, env `CARGO_REGISTRIES_{name}_INDEX` nor is it in .cargo/config.toml"
        )))
    }
}

/// The index of the registry `name`, from `CARGO_REGISTRIES_<NAME>_INDEX` or cargo's config.
pub(crate) fn registry_index(cargo_config: &CargoConfig, name: &str) -> Option<String> {
    get_registry_env_var(name, "INDEX")
        .or_else(|| cargo_config.get_registry_index(name).map(Into::into))
}

/// The name of the registry configured with this `index`, as cargo finds it for
/// `--index`. Like cargo, it picks none if several are.
fn name_of_index(cargo_config: &CargoConfig, index: &RegistryBuilder) -> Option<CompactString> {
    let index = index.cargo_install_index_arg();
    let is_index = |url: &str| {
        url.parse::<RegistryBuilder>()
            .is_ok_and(|registry| registry.cargo_install_index_arg() == index)
    };

    // `vars_os`, since `vars` panics on any variable that isn't UTF-8.
    let mut names: Vec<_> = env::vars_os()
        .filter_map(|(key, url)| {
            let name = key
                .to_str()?
                .strip_prefix("CARGO_REGISTRIES_")?
                .strip_suffix("_INDEX")?;
            is_index(url.to_str()?).then(|| CompactString::from(name.to_ascii_lowercase()))
        })
        .collect();
    if names.is_empty() {
        names = cargo_config
            .registries
            .iter()
            // Else the credentials would be those of the other registry.
            .filter(|(_, registry)| registry.replace_with.is_none())
            .filter(|(_, registry)| registry.index.as_deref().is_some_and(is_index))
            .map(|(name, _)| name.clone())
            .collect();
    }

    if names.len() > 1 {
        warn!(
            "Not using the credentials of any of the registries with the index of `--index`: {}",
            names.join(", ")
        );
        return None;
    }
    names.pop()
}

fn is_crates_io(name: &str) -> bool {
    name.eq_ignore_ascii_case("crates-io")
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use binstalk::fs::NativeFs;

    use super::*;
    use crate::report::exit_code;

    fn resolve(index: Option<&str>, registry_name: Option<&str>) -> Result<ResolvedRegistry> {
        let fs = NativeFs::default();
        let cargo_home = tempfile::TempDir::new().unwrap();
        let cargo_config = CargoConfig::load_from_reader(
            &fs,
            "[registries.internal]\nindex = \"sparse+https://example.com/index/\"\n".as_bytes(),
            cargo_home.path(),
        )
        .unwrap();

        resolve_registry(
            &fs,
            &cargo_config,
            cargo_home.path(),
            index.map(|index| index.parse().unwrap()),
            registry_name.map(Into::into),
        )
    }

    #[test]
    fn names_of_indexes() {
        let config = CargoConfig::load_from_reader(
            &NativeFs::default(),
            r#"
# Its credentials would be those of the one it is replaced with.
[registries.a]
index = "sparse+https://replaced.example.com/"
replace-with = "internal"
[registries.internal]
index = "sparse+https://example.com/index/"
[registries.twin-a]
index = "sparse+https://twin.example.com/"
[registries.twin-b]
index = "sparse+https://twin.example.com/"
            "#
            .as_bytes(),
            Path::new("."),
        )
        .unwrap();

        for (index, name) in [
            ("sparse+https://example.com/index/", Some("internal")),
            ("sparse+https://example.com/index", Some("internal")),
            ("sparse+https://example.com/", None),
            ("sparse+https://replaced.example.com/", None),
            // Cargo refuses to pick one.
            ("sparse+https://twin.example.com/", None),
        ] {
            let found = name_of_index(&config, &index.parse().unwrap());
            assert_eq!(found.as_deref(), name, "{index}");
        }

        // The environment comes first.
        let key = "CARGO_REGISTRIES_FROM_ENV_INDEX";
        // SAFETY: tests are run with cargo-nextest (one process per test), so no other
        // thread reads or writes the environment concurrently.
        unsafe { env::set_var(key, "sparse+https://twin.example.com/") };
        let index = "sparse+https://twin.example.com/".parse().unwrap();
        let found = name_of_index(&config, &index);
        // SAFETY: as above.
        unsafe { env::remove_var(key) };
        assert_eq!(found.as_deref(), Some("from_env"));
    }

    #[test]
    fn registry_and_what_cargo_install_gets() {
        let crates_io = RegistryBuilder::default().to_string();

        for (index, name, registry, cargo_install_registry, cargo_install_index) in [
            (None, None, &*crates_io, None, None),
            (None, Some("Crates-IO"), &*crates_io, None, None),
            (
                None,
                Some("internal"),
                "https://example.com/index",
                Some("internal"),
                None,
            ),
            // Wins over the default registry of cargo's config.
            (
                Some("sparse+https://example.org/"),
                Some("internal"),
                "https://example.org/",
                None,
                Some("sparse+https://example.org/"),
            ),
        ] {
            let resolved = resolve(index, name).unwrap();
            assert_eq!(resolved.registry.to_string(), registry, "{name:?}");
            assert_eq!(
                resolved.cargo_install_registry.as_deref(),
                cargo_install_registry
            );
            assert_eq!(resolved.cargo_install_index.as_deref(), cargo_install_index);
        }
    }

    #[test]
    fn unknown_name() {
        let err = resolve(None, Some("unknown")).unwrap_err();
        assert_eq!(
            exit_code(&err),
            ExitCode::from(Exit::UnknownRegistryName.code())
        );
    }
}
