//! Credentials for a mirror whose url has none, from where cargo and other
//! tools already keep them, so that they need not be written into
//! binstall.toml or `BINSTALL_MIRRORS`:
//!
//! 1. the token of a cargo registry on the same host (scheme, host and
//!    port), e.g. an Artifactory serving both a cargo registry and a mirror
//!    of github.com, found as cargo finds it: `CARGO_REGISTRIES_<NAME>_TOKEN`,
//!    `credentials.toml` or `cargo:token-from-stdout`, the `--registry` or
//!    default one first if several share the host;
//! 2. the `machine` of the mirror's host in `$NETRC`, or else `~/.netrc`
//!    (`~/_netrc` on Windows), as basic auth.
//!
//! They are only ever sent to that host, as with cargo and curl.

use std::{cell::LazyCell, path::Path};

use binstalk::{
    errors::FrameExt,
    helpers::remote::{Mirror, Url, header::HeaderValue},
    registry::{Registry, RegistryAuth},
};
use binstalk_manifests::{cargo_config::Config as CargoConfig, netrc::Netrc};
use compact_str::CompactString;
use itertools::Itertools;
use tracing::{debug, warn};

use crate::registry_auth::{
    get_registry_env_var_from, normalize_registry_name, registry_env_vars,
    resolve_registry_auth_with_env,
};

/// Fills missing mirror credentials from Cargo credentials and netrc.
pub(crate) fn fill(
    mirrors: Vec<Mirror>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    default_registry: Option<&str>,
    effective_index: &str,
    effective_auth: Option<&RegistryAuth>,
) -> Vec<Mirror> {
    let env_vars = registry_env_vars();
    fill_with(
        mirrors,
        cargo_config,
        cargo_home,
        default_registry,
        Some(effective_index),
        effective_auth,
        &env_vars,
        || {
            Netrc::load()
                .inspect_err(|err| warn!("Not using the netrc file: {}", err.display_chain()))
                .ok()
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "passing Cargo state, environment, and netrc loader explicitly keeps tests isolated from process globals"
)]
fn fill_with(
    mirrors: Vec<Mirror>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    default_registry: Option<&str>,
    effective_index: Option<&str>,
    effective_auth: Option<&RegistryAuth>,
    env_vars: &[(String, String)],
    read_netrc: impl FnOnce() -> Option<Netrc>,
) -> Vec<Mirror> {
    let registries =
        LazyCell::new(|| registry_names_with_env(cargo_config, default_registry, env_vars));
    // Read once, and only if a mirror needs it.
    let netrc = LazyCell::new(read_netrc);

    mirrors
        .into_iter()
        .map(|mirror| {
            if mirror.has_credentials() {
                return mirror;
            }

            if let Some(header) =
                effective_authorization(mirror.to(), effective_index, effective_auth)
            {
                return mirror.with_authorization(header);
            }

            if let Some(header) =
                registry_authorization(mirror.to(), &registries, cargo_config, cargo_home, env_vars)
            {
                return mirror.with_authorization(header);
            }

            let host = mirror.to().host_str().unwrap_or_default();
            match netrc.as_ref().and_then(|netrc| netrc.login(host)) {
                Some(login) => {
                    debug!(%host, "Using the credentials of .netrc for the mirror");
                    mirror.with_basic_auth(&login.login, Some(&login.password))
                }
                None => mirror,
            }
        })
        .collect()
}

fn effective_authorization(
    to: &Url,
    effective_index: Option<&str>,
    effective_auth: Option<&RegistryAuth>,
) -> Option<HeaderValue> {
    let auth = effective_auth?;
    let index = effective_index?;
    let url = index.strip_prefix("sparse+").unwrap_or(index);
    (Url::parse(url).ok()?.origin() == to.origin()).then(|| auth.header().clone())
}

/// Lists configured registries with the default registry first.
fn registry_names_with_env(
    cargo_config: &CargoConfig,
    default_registry: Option<&str>,
    env_vars: &[(String, String)],
) -> Vec<CompactString> {
    let from_env = env_vars.iter().filter_map(|(key, _)| {
        let name = key
            .strip_prefix("CARGO_REGISTRIES_")?
            .strip_suffix("_INDEX")?;
        // As cargo names it in the environment.
        Some(CompactString::from(
            name.to_ascii_lowercase().replace('_', "-"),
        ))
    });

    default_registry
        .map(CompactString::from)
        .into_iter()
        .chain(cargo_config.registries.keys().cloned())
        .chain(from_env)
        .unique_by(|name| normalize_registry_name(name))
        .collect()
}

/// The token of a cargo registry on the host of `to`, if one has one, as
/// the `Authorization` header.
fn registry_authorization(
    to: &Url,
    registries: &[CompactString],
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    env_vars: &[(String, String)],
) -> Option<HeaderValue> {
    let origin = to.origin();

    registries.iter().find_map(|name| {
        let index = get_registry_env_var_from(env_vars, name, "INDEX")
            .or_else(|| cargo_config.get_registry_index(name).map(Into::into))?;
        let url = index.strip_prefix("sparse+").unwrap_or(&index);
        if Url::parse(url).ok()?.origin() != origin {
            return None;
        }

        let registry: Registry = index.parse().ok()?;
        let auth = resolve_registry_auth_with_env(
            cargo_config,
            cargo_home,
            Some(name),
            &registry,
            env_vars,
        )?;
        debug!(registry = %name, "Using the token of the registry for the mirror on its host");
        Some(auth.into_header())
    })
}

#[cfg(test)]
mod test {
    use std::fs;

    use clap::{CommandFactory, FromArgMatches};

    use super::*;
    use crate::{args::Args, registry_resolution::resolve_registry_with_env};

    fn mirror(to: &str) -> Mirror {
        Mirror::parse("https://github.com/", to).unwrap()
    }

    #[test]
    fn registry_token_on_the_same_host() {
        let cargo_home = binstalk_types::TempDir::new().unwrap();
        fs::write(
            cargo_home.path().join("credentials.toml"),
            "[registries.artifactory]\ntoken = \"Bearer secret\"\n",
        )
        .unwrap();
        let cargo_config = CargoConfig::load_from_reader(
            "[registries.artifactory]\nindex = \"sparse+https://artifactory.example.com/artifactory/api/cargo/crates/index/\"\n"
                .as_bytes(),
            cargo_home.path(),
        )
        .unwrap();

        let same_host = mirror("https://artifactory.example.com/artifactory/github/");
        assert!(!same_host.has_credentials());
        let filled = fill_with(
            vec![
                same_host,
                mirror("https://artifactory.example.com:8443/github/"),
                mirror("https://other.example.com/github/"),
                mirror("https://netrc.example.com/github/"),
                mirror("https://u:p@artifactory.example.com/github/"),
            ],
            &cargo_config,
            cargo_home.path(),
            None,
            None,
            None,
            &[],
            || Netrc::parse("machine netrc.example.com login u password p").ok(),
        );

        let has_credentials = filled
            .iter()
            .map(Mirror::has_credentials)
            .collect::<Vec<_>>();
        assert_eq!(has_credentials, [true, false, false, true, true]);
    }

    #[test]
    fn registries_from_env_and_default_first() {
        let env_vars = [
            (
                "CARGO_REGISTRIES_MIRROR_ENV_ONLY_INDEX".into(),
                "sparse+https://env-only.example.com/index/".into(),
            ),
            (
                "CARGO_REGISTRIES_MIRROR_ENV_ONLY_TOKEN".into(),
                "env-token".into(),
            ),
        ];
        let cargo_home = binstalk_types::TempDir::new().unwrap();
        let cargo_config = CargoConfig::load_from_reader(
            "[registries.b]\nindex = \"sparse+https://b.example.com/\"\n[registries.a]\nindex = \"sparse+https://a.example.com/\"\n"
                .as_bytes(),
            cargo_home.path(),
        )
        .unwrap();

        let names = registry_names_with_env(&cargo_config, Some("b"), &env_vars);
        assert_eq!(names[..2], ["b", "a"]);
        assert!(names.iter().any(|name| name == "mirror-env-only"));

        let filled = fill_with(
            vec![mirror("https://env-only.example.com/github/")],
            &cargo_config,
            cargo_home.path(),
            None,
            None,
            None,
            &env_vars,
            || None,
        );
        assert!(filled[0].has_credentials());
    }

    #[test]
    fn resolved_source_registry_auth_is_reused_for_mirrors() {
        let cargo_home = binstalk_types::TempDir::new().unwrap();
        fs::write(
            cargo_home.path().join("credentials.toml"),
            "[registries.replacement]\ntoken = \"Bearer secret\"\n",
        )
        .unwrap();
        let cargo_config = CargoConfig::load_from_reader(
            r#"
[source.crates-io]
replace-with = "replacement"
[source.replacement]
registry = "sparse+https://source-only.example.com/index/"
[registries.replacement]
credential-provider = "cargo:token"
"#
            .as_bytes(),
            cargo_home.path(),
        )
        .unwrap();
        let matches = Args::command()
            .mut_args(|argument| argument.env(None::<&str>))
            .try_get_matches_from(["cargo-binstall", "example"])
            .unwrap();
        let args = Args::from_arg_matches(&matches).unwrap();
        let selection = resolve_registry_with_env(
            args.index.as_ref(),
            args.registry.as_deref(),
            &cargo_config,
            cargo_home.path(),
            &[],
        )
        .unwrap();

        let filled = fill_with(
            vec![mirror("https://source-only.example.com/github/")],
            &cargo_config,
            cargo_home.path(),
            selection.mirror_registry_name.as_deref(),
            Some(&selection.effective_index_url),
            selection.auth.as_ref(),
            &[],
            || None,
        );

        assert!(filled[0].has_credentials());
    }

    #[test]
    fn unreplaced_index_preserves_default_registry_mirror_precedence() {
        let cargo_home = binstalk_types::TempDir::new().unwrap();
        fs::write(
            cargo_home.path().join("credentials.toml"),
            "[registries.a]\ntoken = \"Bearer token-a\"\n[registries.b]\ntoken = \"Bearer token-b\"\n",
        )
        .unwrap();
        let cargo_config = CargoConfig::load_from_reader(
            r#"
[registry]
default = "b"
[registries.a]
index = "sparse+https://shared.example.com/a/"
credential-provider = "cargo:token"
[registries.b]
index = "sparse+https://shared.example.com/b/"
credential-provider = "cargo:token"
"#
            .as_bytes(),
            cargo_home.path(),
        )
        .unwrap();
        let matches = Args::command()
            .mut_args(|argument| argument.env(None::<&str>))
            .try_get_matches_from([
                "cargo-binstall",
                "--index",
                "sparse+https://other.example.com/index/",
                "example",
            ])
            .unwrap();
        let args = Args::from_arg_matches(&matches).unwrap();
        let selection = resolve_registry_with_env(
            args.index.as_ref(),
            args.registry.as_deref(),
            &cargo_config,
            cargo_home.path(),
            &[],
        )
        .unwrap();
        assert_eq!(selection.auth_registry_name, None);
        assert_eq!(selection.mirror_registry_name.as_deref(), Some("b"));

        let registries = registry_names_with_env(
            &cargo_config,
            selection.mirror_registry_name.as_deref(),
            &[],
        );
        let mirror_url = Url::parse("https://shared.example.com/github/").unwrap();
        let header = registry_authorization(
            &mirror_url,
            &registries,
            &cargo_config,
            cargo_home.path(),
            &[],
        )
        .unwrap();
        assert_eq!(header, HeaderValue::from_static("Bearer token-b"));
    }
}
