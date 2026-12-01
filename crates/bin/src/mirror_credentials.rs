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

use std::{
    cell::LazyCell,
    env, fs,
    path::{Path, PathBuf},
};

use binstalk::{
    helpers::remote::{Mirror, Url},
    registry::Registry,
};
use binstalk_manifests::cargo_config::Config as CargoConfig;
use binstalk_types::SecretString;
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
) -> Vec<Mirror> {
    fill_with(
        mirrors,
        cargo_config,
        cargo_home,
        default_registry,
        read_netrc,
    )
}

fn fill_with(
    mirrors: Vec<Mirror>,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    default_registry: Option<&str>,
    read_netrc: impl FnOnce() -> Option<SecretString>,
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

            if let Some(mirror) = from_registry(&mirror, &registries, cargo_config, cargo_home) {
                return mirror;
            }

            let host = mirror.to().host_str().unwrap_or_default();
            match netrc.as_deref().and_then(|netrc| netrc_login(netrc, host)) {
                Some((login, password)) => {
                    debug!(%host, "Using the credentials of .netrc for the mirror");
                    mirror.with_basic_auth(login, password)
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

/// `mirror` with the token of a cargo registry on its host, if one has one.
fn from_registry(
    mirror: &Mirror,
    registries: &[CompactString],
    cargo_config: &CargoConfig,
    cargo_home: &Path,
) -> Option<Mirror> {
    let origin = mirror.to().origin();

    registries.iter().find_map(|name| {
        let index = get_registry_env_var(name, "INDEX")
            .or_else(|| cargo_config.get_registry_index(name).map(Into::into))?;
        let url = index.strip_prefix("sparse+").unwrap_or(&index);
        if Url::parse(url).ok()?.origin() != origin {
            return None;
        }

        let registry: Registry = index.parse().ok()?;
        let auth = resolve_registry_auth(cargo_config, cargo_home, Some(name), &registry)?;
        match mirror.clone().with_authorization(auth.token()) {
            Ok(mirror) => {
                debug!(registry = %name, "Using the token of the registry for the mirror on its host");
                Some(mirror)
            }
            Err(err) => {
                warn!(registry = %name, "Not using the token of the registry for the mirror: {err}");
                None
            }
        }
    })
}

fn netrc_path() -> Option<PathBuf> {
    if let Some(path) = env::var_os("NETRC") {
        return Some(path.into());
    }

    let home = env::home_dir()?;
    let netrc = home.join(".netrc");
    if cfg!(windows) && !netrc.exists() {
        Some(home.join("_netrc"))
    } else {
        Some(netrc)
    }
}

fn read_netrc() -> Option<SecretString> {
    let path = netrc_path()?;
    match fs::read_to_string(&path) {
        // It holds the passwords of other hosts too.
        Ok(netrc) => Some(SecretString::from_string(netrc)),
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                warn!(path = %path.display(), "Failed to read the netrc file: {err}");
            }
            None
        }
    }
}

/// The `login` and `password` of the `machine` `host` in `netrc`.
///
/// `default` is not used: it would send its credentials to any mirror.
/// Lines starting with `#` are comments, as for curl.
fn netrc_login<'a>(netrc: &'a str, host: &str) -> Option<(&'a str, Option<&'a str>)> {
    let mut tokens = netrc
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .flat_map(str::split_whitespace);
    let mut in_host = false;
    let mut login = None;
    let mut password = None;

    while let Some(token) = tokens.next() {
        match token {
            "machine" | "default" => {
                if in_host {
                    break;
                }
                in_host = token == "machine"
                    && tokens
                        .next()
                        .is_some_and(|machine| machine.eq_ignore_ascii_case(host));
            }
            "login" if in_host => login = tokens.next(),
            "password" if in_host => password = tokens.next(),
            "login" | "password" | "account" => {
                tokens.next();
            }
            // A macro runs until an empty line, which whitespace splitting
            // can't see: the rest of the file is skipped instead.
            "macdef" => {
                if in_host {
                    break;
                }
                return None;
            }
            _ => (),
        }
    }

    login.map(|login| (login, password))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn netrc_login_finds_machine() {
        let netrc = "
            machine github.com login gh password ghp_x
            machine artifactory.example.com
                login user
                password p@ss
            default login anonymous password me@example.com
        ";

        assert_eq!(
            netrc_login(netrc, "Artifactory.example.com"),
            Some(("user", Some("p@ss")))
        );
        assert_eq!(
            netrc_login(netrc, "github.com"),
            Some(("gh", Some("ghp_x")))
        );
        // Not `default`.
        assert_eq!(netrc_login(netrc, "other.example.com"), None);
        assert_eq!(
            netrc_login("machine a.example.com login x", "b.example.com"),
            None
        );
        assert_eq!(
            netrc_login("machine a.example.com login x", "a.example.com"),
            Some(("x", None))
        );
        // Comments are skipped.
        assert_eq!(
            netrc_login(
                "# machine a.example.com login old password old\nmachine a.example.com login new",
                "a.example.com"
            ),
            Some(("new", None))
        );
        // A `machine` named like a keyword is still matched by name only.
        assert_eq!(
            netrc_login("machine login login x password y", "login"),
            Some(("x", Some("y")))
        );
    }

    fn mirror(to: &str) -> Mirror {
        Mirror::parse("https://github.com/", to).unwrap()
    }

    #[test]
    fn registry_token_on_the_same_host() {
        let cargo_home = tempfile::tempdir().unwrap();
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
            || {
                Some(SecretString::from_string(
                    "machine netrc.example.com login u password p".into(),
                ))
            },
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
        let cargo_home = tempfile::tempdir().unwrap();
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
