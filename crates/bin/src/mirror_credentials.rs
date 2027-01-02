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

use binstalk::{errors::FrameExt, fs::NativeFs};
use binstalk_downloader::remote::{Mirror, Url, header::HeaderValue, sensitive_header_value};
use binstalk_manifests::{cargo_config::Config as CargoConfig, netrc::Netrc};
use binstalk_registry::RegistryBuilder;
use compact_str::CompactString;
use itertools::Itertools;
use tokio::runtime::Handle;
use tracing::{debug, warn};

use crate::{
    registry_auth::{get_registry_token, normalize_registry_name},
    registry_resolution::registry_index,
};

/// * `default_registry` - The registry `--registry` or `registry.default`
///   names, whose token is preferred when several registries share a host.
pub(crate) fn fill(
    fs: &NativeFs,
    mirrors: Vec<Mirror>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    default_registry: Option<&str>,
) -> Vec<Mirror> {
    fill_with(
        fs,
        mirrors,
        cargo_config,
        cargo_home,
        default_registry,
        || {
            Netrc::load(fs)
                .inspect_err(|err| warn!("Not using the netrc file: {}", err.display_chain()))
                .ok()
        },
    )
}

fn fill_with(
    fs: &NativeFs,
    mirrors: Vec<Mirror>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    default_registry: Option<&str>,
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
                registry_authorization(fs, mirror.to(), &registries, cargo_config, cargo_home)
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
        // Cargo writes `-` as `_` in the environment, so the name may have
        // had either: the names from the config come first, and the lookups
        // in the environment normalize both alike.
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
    fs: &NativeFs,
    to: &Url,
    registries: &[CompactString],
    cargo_config: &CargoConfig,
    cargo_home: &Path,
) -> Option<HeaderValue> {
    let origin = to.origin();

    registries.iter().find_map(|name| {
        let index = registry_index(cargo_config, name)?;
        let url = index.strip_prefix("sparse+").unwrap_or(&index);
        if Url::parse(url).ok()?.origin() != origin {
            return None;
        }

        let registry: RegistryBuilder = index.parse().ok()?;
        // `install_crates` is not async: it runs on the main thread, outside of any task.
        let token = Handle::current().block_on(get_registry_token(
            fs,
            cargo_config,
            cargo_home,
            name,
            &registry,
        ))?;
        debug!(registry = %name, "Using the token of the registry for the mirror on its host");
        sensitive_header_value(token).ok()
    })
}

#[cfg(test)]
mod test {
    use std::fs;

    use tokio::runtime::Runtime;

    use super::*;

    fn mirror(to: &str) -> Mirror {
        Mirror::parse("https://github.com/", to).unwrap()
    }

    #[test]
    fn registry_token_on_the_same_host() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let cargo_home = tempfile::TempDir::new().unwrap();
        fs::write(
            cargo_home.path().join("credentials.toml"),
            "[registries.artifactory]\ntoken = \"Bearer secret\"\n",
        )
        .unwrap();
        let cargo_config = CargoConfig::load_from_reader(
            &NativeFs::default(),
            "[registries.artifactory]\nindex = \"sparse+https://artifactory.example.com/artifactory/api/cargo/crates/index/\"\n"
                .as_bytes(),
            cargo_home.path(),
        )
        .unwrap();

        let same_host = mirror("https://artifactory.example.com/artifactory/github/");
        assert!(!same_host.has_credentials());
        let filled = fill_with(
            &NativeFs::default(),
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
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        // SAFETY: tests are run with cargo-nextest (one process per test), so no other
        // thread reads or writes the environment concurrently.
        unsafe {
            env::set_var(
                "CARGO_REGISTRIES_MIRROR_ENV_ONLY_INDEX",
                "sparse+https://env-only.example.com/index/",
            );
            env::set_var("CARGO_REGISTRIES_MIRROR_ENV_ONLY_TOKEN", "env-token");
        }
        let cargo_home = tempfile::TempDir::new().unwrap();
        let cargo_config = CargoConfig::load_from_reader(
            &NativeFs::default(),
            "[registries.b]\nindex = \"sparse+https://b.example.com/\"\n[registries.a]\nindex = \"sparse+https://a.example.com/\"\n"
                .as_bytes(),
            cargo_home.path(),
        )
        .unwrap();

        let names = registry_names(&cargo_config, Some("b"));
        assert_eq!(names[..2], ["b", "a"]);
        assert!(names.iter().any(|name| name == "mirror-env-only"));

        let filled = fill_with(
            &NativeFs::default(),
            vec![mirror("https://env-only.example.com/github/")],
            &cargo_config,
            cargo_home.path(),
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
}
