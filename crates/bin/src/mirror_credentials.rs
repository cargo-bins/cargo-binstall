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

use std::{cell::LazyCell, env, path::Path};

use binstalk::{
    errors::FrameExt,
    helpers::remote::{Mirror, Url, header::HeaderValue},
    registry::{Registry, RegistryAuth},
};
use binstalk_manifests::{cargo_config::Config as CargoConfig, netrc::Netrc};
use compact_str::CompactString;
use itertools::Itertools;
use tracing::{debug, warn};

use crate::registry_auth::{get_registry_env_var, normalize_registry_name, resolve_registry_auth};

/// * `default_registry` - The registry `--registry` or `registry.default`
///   names, whose token is preferred when several registries share a host.
pub(crate) fn fill(
    mirrors: Vec<Mirror>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    default_registry: Option<&str>,
    effective_index: &str,
    effective_auth: Option<&RegistryAuth>,
) -> Vec<Mirror> {
    fill_with(
        mirrors,
        cargo_config,
        cargo_home,
        default_registry,
        Some(effective_index),
        effective_auth,
        || {
            Netrc::load()
                .inspect_err(|err| warn!("Not using the netrc file: {}", err.display_chain()))
                .ok()
        },
    )
}

fn fill_with(
    mirrors: Vec<Mirror>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    default_registry: Option<&str>,
    effective_index: Option<&str>,
    effective_auth: Option<&RegistryAuth>,
    read_netrc: impl FnOnce() -> Option<Netrc>,
) -> Vec<Mirror> {
    let registries = LazyCell::new(|| registry_names(cargo_config, default_registry));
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
                registry_authorization(mirror.to(), &registries, cargo_config, cargo_home)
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

/// The names of the registries cargo knows, from its config and from
/// `CARGO_REGISTRIES_<NAME>_INDEX`, `default_registry` first.
fn registry_names(
    cargo_config: &CargoConfig,
    default_registry: Option<&str>,
) -> Vec<CompactString> {
    // `vars_os`, since `vars` panics on any variable that isn't UTF-8.
    let from_env = env::vars_os().filter_map(|(key, _)| {
        let name = key
            .to_str()?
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
) -> Option<HeaderValue> {
    let origin = to.origin();

    registries.iter().find_map(|name| {
        let index = get_registry_env_var(name, "INDEX")
            .or_else(|| cargo_config.get_registry_index(name).map(Into::into))?;
        let url = index.strip_prefix("sparse+").unwrap_or(&index);
        if Url::parse(url).ok()?.origin() != origin {
            return None;
        }

        let registry: Registry = index.parse().ok()?;
        let auth = resolve_registry_auth(cargo_config, cargo_home, Some(name), &registry)?;
        debug!(registry = %name, "Using the token of the registry for the mirror on its host");
        Some(auth.into_header())
    })
}

#[cfg(test)]
mod test {
    use std::fs;

    use clap::{CommandFactory, FromArgMatches};

    use super::*;
    use crate::{args::Args, registry_resolution::resolve_registry};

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
        // SAFETY: tests are run with cargo-nextest (one process per test), so no other
        // thread reads or writes the environment concurrently.
        unsafe {
            env::set_var(
                "CARGO_REGISTRIES_MIRROR_ENV_ONLY_INDEX",
                "sparse+https://env-only.example.com/index/",
            );
            env::set_var("CARGO_REGISTRIES_MIRROR_ENV_ONLY_TOKEN", "env-token");
        }
        let cargo_home = binstalk_types::TempDir::new().unwrap();
        let cargo_config = CargoConfig::load_from_reader(
            "[registries.b]\nindex = \"sparse+https://b.example.com/\"\n[registries.a]\nindex = \"sparse+https://a.example.com/\"\n"
                .as_bytes(),
            cargo_home.path(),
        )
        .unwrap();

        let names = registry_names(&cargo_config, Some("b"));
        assert_eq!(names[..2], ["b", "a"]);
        assert!(names.iter().any(|name| name == "mirror-env-only"));

        let filled = fill_with(
            vec![mirror("https://env-only.example.com/github/")],
            &cargo_config,
            cargo_home.path(),
            None,
            None,
            None,
            || None,
        );
        assert!(filled[0].has_credentials());

        // SAFETY: as above.
        unsafe {
            env::remove_var("CARGO_REGISTRIES_MIRROR_ENV_ONLY_INDEX");
            env::remove_var("CARGO_REGISTRIES_MIRROR_ENV_ONLY_TOKEN");
        }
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
        let selection = resolve_registry(
            args.index.as_ref(),
            args.registry.as_deref(),
            &cargo_config,
            cargo_home.path(),
        )
        .unwrap();

        let filled = fill_with(
            vec![mirror("https://source-only.example.com/github/")],
            &cargo_config,
            cargo_home.path(),
            selection.mirror_registry_name.as_deref(),
            Some(&selection.effective_index_url),
            selection.auth.as_ref(),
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
        let selection = resolve_registry(
            args.index.as_ref(),
            args.registry.as_deref(),
            &cargo_config,
            cargo_home.path(),
        )
        .unwrap();
        assert_eq!(selection.auth_registry_name, None);
        assert_eq!(selection.mirror_registry_name.as_deref(), Some("b"));

        let registries = registry_names(&cargo_config, selection.mirror_registry_name.as_deref());
        let mirror_url = Url::parse("https://shared.example.com/github/").unwrap();
        let header =
            registry_authorization(&mirror_url, &registries, &cargo_config, cargo_home.path())
                .unwrap();
        assert_eq!(header, HeaderValue::from_static("Bearer token-b"));
    }
}
