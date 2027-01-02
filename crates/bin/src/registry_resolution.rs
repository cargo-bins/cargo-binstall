//! Which registry to install from, by `--index`, `--registry` and cargo's config.

use std::path::Path;

use binstalk::{
    errors::{Exit, Result, ResultExt, message},
    fs::NativeFs,
};
use binstalk_manifests::cargo_config::Config as CargoConfig;
use binstalk_registry::RegistryBuilder;
use compact_str::CompactString;

use crate::registry_auth::{credential_provider, get_registry_env_var, replacement_of};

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

    let registry = match (index, name.as_deref()) {
        (Some(index), _) => index,
        (None, Some(name)) => registry_by_name(cargo_config, name)?,
        (None, None) => RegistryBuilder::default(),
    };

    // The global credential providers for `--index`: unlike cargo, not those of
    // a registry configured with this index.
    let provider = credential_provider(fs, cargo_config, cargo_home, name.as_deref(), &registry);

    Ok(ResolvedRegistry {
        registry: registry.with_credential_provider(provider),
        cargo_install_registry: name.filter(|name| !is_crates_io(name)),
        cargo_install_index,
    })
}

fn registry_by_name(cargo_config: &CargoConfig, name: &str) -> Result<RegistryBuilder> {
    // Else crates.io would get the credentials of its replacement without an index.
    let name = replacement_of(cargo_config, name);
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

/// The index of the registry `name` or of its replacement, from
/// `CARGO_REGISTRIES_<NAME>_INDEX` or cargo's config.
pub(crate) fn registry_index(cargo_config: &CargoConfig, name: &str) -> Option<String> {
    let name = replacement_of(cargo_config, name);
    get_registry_env_var(name, "INDEX")
        .or_else(|| Some(cargo_config.registries.get(name)?.index.as_deref()?.into()))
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
    fn crates_io_and_replacement() {
        let fs = NativeFs::default();
        for (toml, name, known) in [
            (
                "[registries.crates-io]\nreplace-with = \"b\"\n[registries.b]\ntoken = \"t\"\n",
                "crates-io",
                false,
            ),
            ("[registries.a]\nreplace-with = \"crates-io\"\n", "a", true),
        ] {
            let cargo_config =
                CargoConfig::load_from_reader(&fs, toml.as_bytes(), Path::new(".")).unwrap();
            assert_eq!(
                registry_by_name(&cargo_config, name).is_ok(),
                known,
                "{name}"
            );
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
