//! The token of a cargo registry, found as cargo finds it: see
//! <https://doc.rust-lang.org/cargo/reference/registry-authentication.html>.

use std::{
    env,
    error::Error as StdError,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use binstalk::fs::NativeFs;
use binstalk_downloader::remote::HttpError;
use binstalk_manifests::cargo_config::Config as CargoConfig;
use binstalk_registry::RegistryBuilder;
use binstalk_types::{
    SecretString,
    downloader::BoxFuture,
    errors::{Error, FrameExt, Result, ResultExt},
    redact_url,
    registry::CredentialProvider,
};
use compact_str::{CompactString, ToCompactString};
use tokio::{sync::Mutex, task::block_in_place};
use tracing::{debug, warn};

mod cargo_token;
use cargo_token::{cargo_token, token_from_stdout};

mod process;
use process::{RegistryInfo, run_credential_process};

mod provider;
use provider::{Provider, select_providers};

pub(crate) fn normalize_registry_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            '-' | '_' => '_',
            _ => ch.to_ascii_lowercase(),
        })
        .collect()
}

pub(crate) fn get_registry_env_var(name: &str, suffix: &str) -> Option<String> {
    let normalized_name = normalize_registry_name(name);
    let suffix = format!("_{}", suffix.to_ascii_uppercase());

    // `vars_os`, since `vars` panics on any variable that isn't UTF-8.
    env::vars_os().find_map(|(key, value)| {
        let registry_name = key
            .to_str()?
            .strip_prefix("CARGO_REGISTRIES_")?
            .strip_suffix(&suffix)?;

        (normalize_registry_name(registry_name) == normalized_name)
            .then(|| value.into_string().ok())
            .flatten()
    })
}

/// The registry to use for `name`, both its index and its credentials, so that
/// no other index gets them: the one `replace-with` leads to, unless there is an
/// index for `name` in the environment. A cycle isn't followed.
pub(crate) fn replacement_of<'a>(cargo_config: &'a CargoConfig, name: &'a str) -> &'a str {
    let mut replacement = name;
    // More steps than registries are a cycle.
    for _ in 0..=cargo_config.registries.len() {
        let registry = cargo_config.registries.get(replacement);
        match registry.and_then(|registry| registry.replace_with.as_deref()) {
            Some(next) if get_registry_env_var(replacement, "INDEX").is_none() => {
                replacement = next;
            }
            _ => return replacement,
        }
    }
    name
}

/// A token a provider gave.
#[derive(Clone)]
struct Token {
    token: SecretString,
    /// When to ask for another one, `None` to keep this one for the whole run.
    expires_at: Option<SystemTime>,
}

impl Token {
    fn is_expired(&self) -> bool {
        // Like cargo, don't use a token in its last minute.
        let in_a_minute = SystemTime::now() + Duration::from_secs(60);
        self.expires_at
            .is_some_and(|expires_at| expires_at <= in_a_minute)
    }
}

impl From<SecretString> for Token {
    fn from(token: SecretString) -> Self {
        Self {
            token,
            expires_at: None,
        }
    }
}

/// What the providers gave: a token, none, or an error.
type Answer = Result<Option<Token>, Arc<dyn StdError + Send + Sync>>;

#[derive(Default)]
struct State {
    /// The `WWW-Authenticate` headers of the last request the registry refused.
    www_authenticate: Vec<String>,
    /// `None` if the providers weren't asked yet, or their token has expired.
    answer: Option<Answer>,
}

/// Cargo's credential providers configured for a registry.
///
/// What they give is kept for all crates, so they run once, unless the token expires.
struct CargoCredentialProviders {
    fs: NativeFs,
    providers: Vec<Provider>,
    /// The name of the registry in cargo's config.
    registry_name: Option<CompactString>,
    index_url: String,
    /// Its token in cargo's `config.toml`.
    config_token: Option<SecretString>,
    cargo_home: PathBuf,
    state: Mutex<State>,
}

/// Without the args of the providers, which may have a token.
impl fmt::Debug for CargoCredentialProviders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CargoCredentialProviders")
            .finish_non_exhaustive()
    }
}

impl CredentialProvider for CargoCredentialProviders {
    fn get_token<'a>(
        &'a self,
        unauthorized: Option<&'a Error>,
    ) -> BoxFuture<'a, Result<Option<SecretString>>> {
        Box::pin(async move {
            // Another caller may be running them: this then waits for its answer.
            let State {
                www_authenticate,
                answer,
            } = &mut *self.state.lock().await;
            if let Some(err) = unauthorized.and_then(|err| err.find::<HttpError>()) {
                *www_authenticate = err.www_authenticate().to_vec();
            }

            answer.take_if(|answer| matches!(answer, Ok(Some(token)) if token.is_expired()));
            let answer = match answer {
                Some(answer) => answer,
                None => answer.insert(
                    self.run(www_authenticate)
                        .await
                        .map(|token| token.filter(|token| self.is_valid(&token.token)))
                        .map_err(Arc::from),
                ),
            };

            let token = answer.clone().or_raise_msg(format_args!(
                "Failed to get a token for registry {}",
                match &self.registry_name {
                    Some(name) => name.clone(),
                    None => redact_url(&self.index_url).to_compact_string(),
                }
            ))?;
            Ok(token.map(|token| token.token))
        })
    }
}

impl CargoCredentialProviders {
    /// Whether it can be sent as the `Authorization` header.
    fn is_valid(&self, token: &str) -> bool {
        let valid = !token.contains(|c: char| c.is_ascii_control() && c != '\t');
        if !valid {
            // Without the token, which is a secret.
            warn!(
                registry = self.registry_name.as_deref(),
                "Not using the token of the registry: it isn't a valid header value"
            );
        }
        valid && !token.is_empty()
    }

    async fn run(
        &self,
        www_authenticate: &[String],
    ) -> Result<Option<Token>, Box<dyn StdError + Send + Sync>> {
        let registry_name = self.registry_name.as_deref();
        let mut unsupported = Vec::new();

        // Like cargo, try the next provider if one does not have the token
        // or does not support the registry.
        for provider in &self.providers {
            let token = match provider {
                Provider::CargoToken => {
                    block_in_place(|| cargo_token(&self.fs, &self.cargo_home, registry_name))?
                        .or_else(|| self.config_token.clone())
                        .map(Token::from)
                }
                Provider::CargoTokenFromStdout(args) => Some(Token::from(
                    token_from_stdout(args, registry_name, &self.index_url).await?,
                )),
                Provider::Process(provider) => {
                    let registry = RegistryInfo {
                        index_url: &self.index_url,
                        name: registry_name,
                        www_authenticate,
                    };
                    run_credential_process(provider, registry).await?
                }
                Provider::Unsupported(name) => {
                    unsupported.push(format!("`{name}`"));
                    None
                }
            };
            if token.is_some() {
                return Ok(token);
            }
        }

        if unsupported.is_empty() {
            Ok(None)
        } else {
            // "requires authentication" alone would not say why.
            Err(format!(
                "no token found, and cargo-binstall does not support credential provider {}",
                unsupported.join(", ")
            )
            .into())
        }
    }

    fn new(
        fs: &NativeFs,
        cargo_config: &CargoConfig,
        cargo_home: &Path,
        registry_name: Option<&str>,
        registry: &RegistryBuilder,
    ) -> Self {
        let registry_name = registry_name.map(|name| replacement_of(cargo_config, name));

        Self {
            providers: select_providers(cargo_config, registry_name),
            registry_name: registry_name.map(CompactString::from),
            index_url: registry.cargo_install_index_arg(),
            config_token: registry_name
                .and_then(|name| cargo_config.registries.get(name))
                .and_then(|registry| registry.token.clone()),
            fs: fs.clone(),
            cargo_home: cargo_home.to_owned(),
            state: Mutex::default(),
        }
    }
}

/// Cargo's credential providers for the registry, or without a `registry_name`
/// for crates.io and `--index`. They only run once the registry asks for a token,
/// like in cargo.
pub(crate) fn credential_provider(
    fs: &NativeFs,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    registry_name: Option<&str>,
    registry: &RegistryBuilder,
) -> Arc<dyn CredentialProvider> {
    Arc::new(CargoCredentialProviders::new(
        fs,
        cargo_config,
        cargo_home,
        registry_name,
        registry,
    ))
}

/// The token of the registry for a mirror on its host. `None` if no provider
/// has one, or they fail.
///
/// External providers are not run: they may ask the user, and a mirror needs
/// its credentials at startup. Netrc is for that.
pub(crate) async fn get_registry_token(
    fs: &NativeFs,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    registry_name: &str,
    registry: &RegistryBuilder,
) -> Option<SecretString> {
    let mut providers =
        CargoCredentialProviders::new(fs, cargo_config, cargo_home, Some(registry_name), registry);
    providers
        .providers
        .retain(|provider| !matches!(provider, Provider::Process(_)));
    providers
        .get_token(None)
        .await
        .inspect_err(|err| debug!("{}", err.display_chain()))
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use std::{env, io::Cursor, sync::Mutex};

    use tempfile::TempDir;
    use tokio::runtime::Runtime;

    use super::*;
    use crate::registry_resolution::registry_index;

    pub(super) static ENV_LOCK: Mutex<()> = Mutex::new(());

    const INDEX: &str = "sparse+https://registry.example.com/index/";

    pub(super) fn config(toml: &str) -> CargoConfig {
        CargoConfig::load_from_reader(&NativeFs::default(), Cursor::new(toml), Path::new("."))
            .unwrap()
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        Runtime::new().unwrap().block_on(future)
    }

    fn get_token(toml: &str, cargo_home: &Path) -> Result<Option<SecretString>, String> {
        let providers = CargoCredentialProviders::new(
            &NativeFs::default(),
            &config(toml),
            cargo_home,
            Some("private-registry"),
            &INDEX.parse().unwrap(),
        );
        block_on(providers.get_token(None)).map_err(|err| err.display_chain().to_string())
    }

    /// Set an env var for the lifetime of the guard.
    pub(super) struct EnvVar(&'static str);

    impl EnvVar {
        pub(super) fn set(key: &'static str, value: &str) -> Self {
            // SAFETY: tests are run with cargo-nextest (one process per test), so no other
            // thread reads or writes the environment concurrently.
            unsafe { env::set_var(key, value) };
            Self(key)
        }
    }

    impl Drop for EnvVar {
        fn drop(&mut self) {
            // SAFETY: see `EnvVar::set`
            unsafe { env::remove_var(self.0) };
        }
    }

    #[test]
    fn test_get_registry_env_var_normalizes_registry_name() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvVar::set("CARGO_REGISTRIES_PRIVATE_REGISTRY_TOKEN", "token");

        assert_eq!(
            get_registry_env_var("private-registry", "TOKEN").as_deref(),
            Some("token")
        );
    }

    #[test]
    fn test_get_token_uses_token_from_stdout_provider() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tempdir = TempDir::new().unwrap();

        let token = get_token(
            r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:token-from-stdout rustc --print sysroot"
            "#,
            tempdir.path(),
        )
        .unwrap()
        .unwrap();

        assert!(!token.is_empty());
    }

    #[test]
    fn test_get_token_uses_credentials_when_cargo_token_is_enabled() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tempdir = TempDir::new().unwrap();
        std::fs::write(
            tempdir.path().join("credentials.toml"),
            r#"
[registries.private-registry]
token = "secret-token"
            "#,
        )
        .unwrap();

        let token = get_token(
            r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:token"
            "#,
            tempdir.path(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(&token[..], "secret-token");
    }

    #[test]
    fn test_get_token_uses_env_token_when_cargo_token_is_enabled() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvVar::set("CARGO_REGISTRIES_PRIVATE_REGISTRY_TOKEN", "secret-token");
        let tempdir = TempDir::new().unwrap();

        let token = get_token(
            r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:token"
            "#,
            tempdir.path(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(&token[..], "secret-token");
    }

    #[test]
    fn test_get_token_needs_a_valid_header() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tempdir = TempDir::new().unwrap();

        for (token, valid) in [
            ("a\tb", true),
            ("", false),
            ("a\nb", false),
            ("a\x7f", false),
        ] {
            let _env = EnvVar::set("CARGO_REGISTRIES_PRIVATE_REGISTRY_TOKEN", token);
            let found = get_token("", tempdir.path()).unwrap();
            assert_eq!(
                found.as_ref().map(|found| found.as_str()),
                valid.then_some(token)
            );
        }
    }

    #[test]
    fn test_get_token_uses_config_token_last() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tempdir = TempDir::new().unwrap();
        let config = r#"
[registries.private-registry]
token = "config-token"
        "#;

        let token = get_token(config, tempdir.path()).unwrap().unwrap();
        assert_eq!(&token[..], "config-token");

        std::fs::write(
            tempdir.path().join("credentials.toml"),
            "[registries.private-registry]\ntoken = 'credentials-token'",
        )
        .unwrap();
        let token = get_token(config, tempdir.path()).unwrap().unwrap();
        assert_eq!(&token[..], "credentials-token");
    }

    /// Not that of the registry it replaces, which another host must not get.
    #[test]
    fn test_get_token_of_replacement() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tempdir = TempDir::new().unwrap();
        std::fs::write(
            tempdir.path().join("credentials.toml"),
            "[registries.private-registry]\ntoken = \"secret-token\"\n",
        )
        .unwrap();

        let token = |cargo_home| {
            get_token(
                r#"
[registries.private-registry]
replace-with = "other"
[registries.other]
token = "other-token"
                "#,
                cargo_home,
            )
            .unwrap()
        };
        let other_token = token(tempdir.path()).unwrap();
        assert_eq!(&other_token[..], "other-token");

        // The registry isn't replaced then, and doesn't get the token of the other one.
        let _env = EnvVar::set("CARGO_REGISTRIES_PRIVATE_REGISTRY_INDEX", INDEX);
        assert_eq!(&token(tempdir.path()).unwrap()[..], "secret-token");
        assert!(token(&tempdir.path().join("empty")).is_none());
    }

    #[test]
    fn test_index_of_replacement() {
        let _guard = ENV_LOCK.lock().unwrap();
        let config = config(
            r#"
[registries.a]
replace-with = "other"
[registries.b]
replace-with = "c"
[registries.c]
replace-with = "b"
            "#,
        );
        assert_eq!(registry_index(&config, "a"), None);
        for name in ["b", "c"] {
            assert_eq!(replacement_of(&config, name), name);
        }

        let _env = EnvVar::set("CARGO_REGISTRIES_OTHER_INDEX", "index-of-other");
        assert_eq!(replacement_of(&config, "a"), "other");
        assert_eq!(
            registry_index(&config, "a").as_deref(),
            Some("index-of-other")
        );
    }

    #[test]
    fn test_provider_of_replacement() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tempdir = TempDir::new().unwrap();
        let toml = r#"
[registries.private-registry]
replace-with = "other"
[registries.other]
credential-provider = "cargo:unknown"
        "#;

        assert!(get_token(toml, tempdir.path()).is_err());

        let _env = EnvVar::set("CARGO_REGISTRIES_PRIVATE_REGISTRY_INDEX", INDEX);
        assert!(get_token(toml, tempdir.path()).unwrap().is_none());
    }

    #[test]
    fn test_get_token_fails_when_provider_is_not_supported() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvVar::set("CARGO_REGISTRIES_PRIVATE_REGISTRY_TOKEN", "secret-token");
        let tempdir = TempDir::new().unwrap();

        let err = get_token(
            r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:libsecret"
            "#,
            tempdir.path(),
        )
        .unwrap_err();

        assert!(err.to_string().contains("`cargo:libsecret`"), "{err}");
    }

    #[test]
    fn test_get_token_does_not_print_malformed_credentials() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tempdir = TempDir::new().unwrap();
        std::fs::write(
            tempdir.path().join("credentials.toml"),
            "[registries.private-registry]\ntoken = MY-REAL-SECRET-abc123\n",
        )
        .unwrap();

        let err = get_token(
            "[registries.private-registry]\ncredential-provider = 'cargo:token'",
            tempdir.path(),
        )
        .unwrap_err();

        let err = err.to_string();
        assert!(!err.contains("MY-REAL-SECRET"), "{err}");
        assert!(err.contains("credentials.toml"), "{err}");
    }

    #[test]
    fn test_unsupported_provider_skipped_when_a_token_is_found() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvVar::set("CARGO_REGISTRIES_PRIVATE_REGISTRY_TOKEN", "secret-token");
        let tempdir = TempDir::new().unwrap();

        let token = get_token(
            r#"
[registry]
global-credential-providers = ["cargo:token", "cargo:libsecret"]
            "#,
            tempdir.path(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(&token[..], "secret-token");
    }

    /// Tests with a fake provider speaking cargo's credential provider
    /// protocol, written as a shell script.
    #[cfg(unix)]
    mod fake_provider {
        use std::{fs, os::unix::fs::PermissionsExt};

        use binstalk_downloader::test_server::{TestServer, client_with_mirror, empty_response};
        use binstalk_types::downloader::Remote;
        use tokio::task::JoinSet;

        use super::*;

        /// Write `script` as an executable provider.
        fn write_provider(dir: &Path, name: &str, script: &str) -> PathBuf {
            let path = dir.join(name);
            fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// Get the token from `provider`, configured for the registry.
        fn get_token_from(provider: &Path) -> Result<Option<SecretString>, String> {
            get_token(
                &format!(
                    "[registries.private-registry]\ncredential-provider = '{}'",
                    provider.display()
                ),
                provider.parent().unwrap(),
            )
        }

        /// Write a provider that records the args and the request in
        /// `dir`, and responds with `response`.
        fn fake_provider(dir: &Path, name: &str, response: &str) -> PathBuf {
            write_provider(
                dir,
                name,
                &format!(
                    r#"printf '%s\n' "$@" > '{dir}/{name}.args'
echo '{{"v":[1]}}'
read -r request
printf '%s\n' "$request" > '{dir}/{name}.request'
echo '{response}'
# Cargo closes stdin once it has read the response.
read -r _ || exit 0
exit 1
"#,
                    dir = dir.display(),
                ),
            )
        }

        fn read_request(dir: &Path, name: &str) -> serde_json::Value {
            serde_json::from_str(&fs::read_to_string(dir.join(format!("{name}.request"))).unwrap())
                .unwrap()
        }

        const TOKEN_RESPONSE: &str = r#"{"Ok":{"kind":"get","token":"process-token","cache":"session","operation_independent":true}}"#;

        #[test]
        fn test_get_token_from_process() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let provider = fake_provider(tempdir.path(), "provider", TOKEN_RESPONSE);

            let token = get_token(
                &format!(
                    r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = ["{}", "--account", "test"]
                    "#,
                    provider.display()
                ),
                tempdir.path(),
            )
            .unwrap()
            .unwrap();

            assert_eq!(&token[..], "process-token");
            assert_eq!(
                fs::read_to_string(tempdir.path().join("provider.args")).unwrap(),
                "--cargo-plugin\n"
            );
            assert_eq!(
                read_request(tempdir.path(), "provider"),
                serde_json::json!({
                    "v": 1,
                    "registry": {
                        "index-url": INDEX,
                        "name": "private-registry",
                    },
                    "kind": "get",
                    "operation": "read",
                    "args": ["--account", "test"],
                })
            );
        }

        #[test]
        fn test_runs_once_and_not_for_a_mirror() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let runs = tempdir.path().join("runs");
            let provider = write_provider(
                tempdir.path(),
                "provider",
                &format!(
                    "echo run >> '{}'\necho '{{\"v\":[1]}}'\nread -r _\necho '{TOKEN_RESPONSE}'\n",
                    runs.display()
                ),
            );
            let config = config(&format!(
                "[registries.private]\nindex = '{INDEX}'\ncredential-provider = '{}'",
                provider.display()
            ));
            let registry: RegistryBuilder = INDEX.parse().unwrap();
            let fs = NativeFs::default();

            let token = block_on(get_registry_token(
                &fs,
                &config,
                tempdir.path(),
                "private",
                &registry,
            ));
            assert!(token.is_none());
            assert!(!runs.exists());

            let provider =
                credential_provider(&fs, &config, tempdir.path(), Some("private"), &registry);
            for _ in 0..2 {
                let token = block_on(provider.get_token(None)).unwrap().unwrap();
                assert_eq!(&token[..], "process-token");
            }
            assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\n");
        }

        #[test]
        fn test_token_is_kept_while_valid() {
            let _guard = ENV_LOCK.lock().unwrap();
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs();

            for (cache, runs) in [
                (r#""cache":"session""#.into(), 1),
                (r#""cache":"never""#.into(), 2),
                (r#""cache":"expires""#.into(), 2),
                (format!(r#""cache":"expires","expiration":{}"#, now + 30), 2),
                (
                    format!(r#""cache":"expires","expiration":{}"#, now + 600),
                    1,
                ),
                (format!(r#""cache":"expires","expiration":{}"#, u64::MAX), 1),
            ] {
                let tempdir = TempDir::new().unwrap();
                let log = tempdir.path().join("runs");
                let provider = write_provider(
                    tempdir.path(),
                    "provider",
                    &format!(
                        "echo run >> '{}'\necho '{{\"v\":[1]}}'\nread -r _\necho '{{\"Ok\":{{\"kind\":\"get\",\"token\":\"process-token\",{cache}}}}}'\n",
                        log.display()
                    ),
                );
                let providers = CargoCredentialProviders {
                    fs: NativeFs::default(),
                    providers: vec![Provider::Process(vec![provider.to_str().unwrap().into()])],
                    registry_name: None,
                    index_url: INDEX.into(),
                    config_token: None,
                    cargo_home: tempdir.path().to_owned(),
                    state: Default::default(),
                };
                for _ in 0..2 {
                    let token = block_on(providers.get_token(None)).unwrap().unwrap();
                    assert_eq!(&token[..], "process-token");
                }
                let log = fs::read_to_string(&log).unwrap();
                assert_eq!(log.lines().count(), runs, "{cache}");
            }
        }

        /// Also when many crates ask at once.
        #[test]
        fn test_failure_is_kept() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let runs = tempdir.path().join("runs");
            let provider = write_provider(
                tempdir.path(),
                "provider",
                &format!("echo run >> '{}'\nsleep 0.1\nexit 3\n", runs.display()),
            );
            let providers = CargoCredentialProviders {
                fs: NativeFs::default(),
                providers: vec![Provider::Process(vec![provider.to_str().unwrap().into()])],
                registry_name: Some("private-registry".into()),
                index_url: INDEX.into(),
                config_token: None,
                cargo_home: tempdir.path().to_owned(),
                state: Default::default(),
            };

            let providers = Arc::new(providers);

            block_on(async {
                let mut tasks = JoinSet::new();
                for _ in 0..4 {
                    let providers = providers.clone();
                    tasks.spawn(async move { providers.get_token(None).await.unwrap_err() });
                }
                for err in tasks.join_all().await {
                    let err = err.display_chain().to_string();
                    assert!(err.contains("without sending its hello"), "{err}");
                }
            });

            assert_eq!(fs::read_to_string(&runs).unwrap(), "run\n");
        }

        #[test]
        fn test_get_token_accepts_last_line_without_newline() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let provider = write_provider(
                tempdir.path(),
                "provider",
                &format!("echo '{{\"v\":[1]}}'\nread -r _\nprintf '%s' '{TOKEN_RESPONSE}'\n"),
            );

            let token = get_token_from(&provider).unwrap().unwrap();

            assert_eq!(&token[..], "process-token");
        }

        #[test]
        fn test_get_token_refuses_endless_line() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let provider =
                write_provider(tempdir.path(), "provider", "exec tr '\\0' a < /dev/zero\n");

            let err = get_token_from(&provider).unwrap_err();

            assert!(err.to_string().contains("too long"), "{err}");
        }

        #[test]
        fn test_get_token_accepts_line_of_max_len() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            // `{"v":[1]}`, then spaces, then a newline: exactly the limit.
            let padding = process::MAX_MESSAGE_LEN - 10;
            let provider = write_provider(
                tempdir.path(),
                "provider",
                &format!(
                    "printf '{{\"v\":[1]}}'\nhead -c {padding} /dev/zero | tr '\\0' ' '\necho\nread -r request\necho '{TOKEN_RESPONSE}'\nread -r _ || exit 0\n"
                ),
            );

            let token = get_token_from(&provider).unwrap().unwrap();

            assert_eq!(&token[..], "process-token");
        }

        #[test]
        fn test_get_token_passes_headers_to_process() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let provider = fake_provider(tempdir.path(), "provider", TOKEN_RESPONSE);

            let providers = CargoCredentialProviders {
                fs: NativeFs::default(),
                providers: vec![Provider::Process(vec![provider.to_str().unwrap().into()])],
                registry_name: None,
                index_url: INDEX.into(),
                config_token: None,
                cargo_home: tempdir.path().to_owned(),
                state: Default::default(),
            };

            let token = block_on(async {
                let server = TestServer::bind().await;
                let client = client_with_mirror(server.addr(), &[]);
                let url = server.url("/config.json");
                let _served = server.serve([empty_response(
                    "401 Unauthorized\r\nwww-authenticate: Cargo login_url=\"https://example.com\"",
                )]);
                let err = Remote::get(&*client, url, &[]).await.err().unwrap();
                providers.get_token(Some(&err)).await
            })
            .unwrap()
            .unwrap();

            assert_eq!(&token[..], "process-token");
            assert_eq!(
                read_request(tempdir.path(), "provider"),
                serde_json::json!({
                    "v": 1,
                    "registry": {
                        "index-url": INDEX,
                        "headers": ["WWW-Authenticate: Cargo login_url=\"https://example.com\""],
                    },
                    "kind": "get",
                    "operation": "read",
                })
            );
        }

        #[test]
        fn test_get_token_tries_next_global_provider() {
            let _guard = ENV_LOCK.lock().unwrap();
            let _env = EnvVar::set("CARGO_REGISTRIES_PRIVATE_REGISTRY_TOKEN", "secret-token");
            let tempdir = TempDir::new().unwrap();
            let not_found = fake_provider(
                tempdir.path(),
                "not-found",
                r#"{"Err":{"kind":"not-found"}}"#,
            );
            let url_not_supported = fake_provider(
                tempdir.path(),
                "url-not-supported",
                r#"{"Err":{"kind":"url-not-supported"}}"#,
            );

            let token = get_token(
                &format!(
                    r#"
[registry]
global-credential-providers = ["cargo:token", "{}", "{}"]
                    "#,
                    not_found.display(),
                    url_not_supported.display()
                ),
                tempdir.path(),
            )
            .unwrap()
            .unwrap();

            assert_eq!(&token[..], "secret-token");
            read_request(tempdir.path(), "not-found");
            read_request(tempdir.path(), "url-not-supported");
        }

        #[test]
        fn test_get_token_returns_none_when_process_has_no_token() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();

            for kind in ["not-found", "url-not-supported"] {
                let provider = fake_provider(
                    tempdir.path(),
                    kind,
                    &format!(r#"{{"Err":{{"kind":"{kind}"}}}}"#),
                );

                let token = get_token_from(&provider).unwrap();

                assert!(token.is_none(), "{kind}");
            }
        }

        #[test]
        fn test_get_token_reports_process_error() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let provider = fake_provider(
                tempdir.path(),
                "provider",
                r#"{"Err":{"kind":"other","message":"vault is locked","caused-by":["timed out"]}}"#,
            );

            let err = get_token_from(&provider).unwrap_err();

            let err = err.to_string();
            assert!(err.contains("vault is locked: timed out"), "{err}");
            assert!(err.contains("provider"), "{err}");
        }

        #[test]
        fn test_get_token_rejects_unsupported_protocol_version() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let provider =
                write_provider(tempdir.path(), "provider", "echo '{\"v\":[2]}'\nsleep 10\n");

            let err = get_token_from(&provider).unwrap_err();

            assert!(err.to_string().contains("protocol versions [2]"), "{err}");
        }

        #[test]
        fn test_get_token_fails_when_process_exits_early() {
            let _guard = ENV_LOCK.lock().unwrap();
            let tempdir = TempDir::new().unwrap();
            let provider = write_provider(tempdir.path(), "provider", "exit 3\n");

            let err = get_token_from(&provider).unwrap_err();

            assert!(
                err.to_string().contains("without sending its hello"),
                "{err}"
            );
        }
    }
}
