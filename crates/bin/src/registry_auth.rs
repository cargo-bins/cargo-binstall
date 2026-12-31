use std::{
    env,
    error::Error as StdError,
    fmt,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use binstalk::fs::NativeFs;
use binstalk_manifests::{
    cargo_config::{Config as CargoConfig, CredentialProvider as ProviderConfig},
    cargo_credentials::Credentials,
};
use binstalk_registry::RegistryBuilder;
use binstalk_types::{
    SecretString,
    errors::{FrameExt, Result, ResultExt},
    redact_url,
    registry::CredentialProvider,
};
use compact_str::{CompactString, ToCompactString};
use serde_json::{Value, json};
use tracing::{debug, warn};
use zeroize::Zeroizing;

/// Built-in providers of cargo, see
/// <https://doc.rust-lang.org/cargo/reference/registry-authentication.html>.
///
/// An alias in `[credential-alias]` cannot shadow them.
const BUILT_IN_PROVIDERS: &[&str] = &[
    "cargo:token",
    "cargo:token-from-stdout",
    "cargo:wincred",
    "cargo:macos-keychain",
    "cargo:libsecret",
];

#[derive(Clone, Debug, Eq, PartialEq)]
enum Provider {
    CargoToken,
    CargoTokenFromStdout(Vec<CompactString>),
    /// A built-in provider of cargo that cargo-binstall does not implement,
    /// e.g. `cargo:libsecret`.
    Unsupported(CompactString),
    /// An external provider speaking cargo's credential provider protocol:
    /// the program followed by its args.
    Process(Vec<CompactString>),
}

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

fn split_provider_string(provider: &str) -> Vec<CompactString> {
    provider
        .split_whitespace()
        .map(CompactString::from)
        .collect()
}

fn provider_config_to_vec(provider: &ProviderConfig) -> Vec<CompactString> {
    match provider {
        ProviderConfig::String(provider) => split_provider_string(provider),
        ProviderConfig::Array(provider) => provider.clone(),
    }
}

/// Like cargo, a provider without args is looked up in `[credential-alias]`,
/// unless it is a built-in provider. The alias is not resolved recursively.
fn resolve_provider(cargo_config: &CargoConfig, provider: Vec<CompactString>) -> Provider {
    let provider = match &provider[..] {
        [name] if !BUILT_IN_PROVIDERS.contains(&name.as_str()) => cargo_config
            .credential_alias
            .get(name.as_str())
            .map(provider_config_to_vec)
            .unwrap_or(provider),
        _ => provider,
    };

    match provider.first().map(CompactString::as_str) {
        Some("cargo:token") => Provider::CargoToken,
        Some("cargo:token-from-stdout") => Provider::CargoTokenFromStdout(provider[1..].to_vec()),
        Some(name) if name.starts_with("cargo:") => Provider::Unsupported(name.into()),
        // An empty provider fails when spawned, like in cargo.
        _ => Provider::Process(provider),
    }
}

/// Return the providers of the registry, in the order they are tried.
fn resolve_registry_credential_providers(
    cargo_config: &CargoConfig,
    registry_name: Option<&str>,
) -> Vec<Provider> {
    if let Some(registry_name) = registry_name {
        if let Some(provider) = get_registry_env_var(registry_name, "CREDENTIAL_PROVIDER") {
            return vec![resolve_provider(
                cargo_config,
                split_provider_string(&provider),
            )];
        }

        if let Some(provider) = cargo_config
            .get_registry(registry_name)
            .and_then(|registry| registry.credential_provider.as_ref())
        {
            return vec![resolve_provider(
                cargo_config,
                provider_config_to_vec(provider),
            )];
        }
    }

    // Later providers take precedence, so they are tried first.
    match cargo_config
        .registry
        .as_ref()
        .and_then(|registry| registry.global_credential_providers.as_ref())
        .filter(|providers| !providers.is_empty())
    {
        Some(providers) => providers
            .iter()
            .rev()
            .map(|provider| resolve_provider(cargo_config, split_provider_string(provider)))
            .collect(),
        None => vec![Provider::CargoToken],
    }
}

fn resolve_cargo_token(
    fs: &NativeFs,
    cargo_home: &Path,
    registry_name: Option<&str>,
) -> Result<Option<SecretString>, Box<dyn StdError + Send + Sync>> {
    let Some(registry_name) = registry_name else {
        return Ok(None);
    };

    if let Some(token) = get_registry_env_var(registry_name, "TOKEN") {
        return Ok(Some(SecretString::from_boxed_str(token.into_boxed_str())));
    }

    // Not the error itself: a TOML error quotes the line, which may hold a
    // token.
    // The kind of an IO error is safe to show.
    let credentials = Credentials::load_from_home(fs, cargo_home).map_err(|err| {
        let kind = err
            .find::<io::Error>()
            .map(|err| format!(": {}", err.kind()))
            .unwrap_or_default();
        format!(
            "failed to load cargo credentials (`credentials.toml` or `credentials`) in `{}`{kind}",
            cargo_home.display()
        )
    })?;
    Ok(credentials.get_registry_token(registry_name).cloned())
}

fn resolve_provider_command_arg(arg: &str, index_url: &str) -> String {
    // Cargo's `BasicProcessCredential` replaces `{index_url}` before spawning `cargo:token-from-stdout` commands.
    // https://github.com/rust-lang/cargo/blob/master/src/cargo/util/credential/adaptor.rs#L27-L34
    arg.replace("{index_url}", index_url)
}

fn resolve_cargo_token_from_stdout(
    provider_args: &[CompactString],
    registry_name: Option<&str>,
    index_url: &str,
) -> io::Result<SecretString> {
    let Some(executable) = provider_args.first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The first argument to `cargo:token-from-stdout` must be a command that prints a token on stdout",
        ));
    };

    let mut command = Command::new(executable.as_str());
    command
        .args(
            provider_args[1..]
                .iter()
                .map(|arg| resolve_provider_command_arg(arg, index_url)),
        )
        .env(
            "CARGO",
            env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
        )
        .env("CARGO_REGISTRY_INDEX_URL", index_url)
        .stdout(Stdio::piped());

    if let Some(name) = registry_name {
        command.env("CARGO_REGISTRY_NAME_OPT", name);
    }

    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take().unwrap();

    let mut buffer = SecretString::from_string(String::new());
    stdout.read_to_string(&mut buffer)?;

    if let Some(line) = buffer.lines().next() {
        let end = line.len();
        let line_ending_len = if buffer[end..].starts_with("\r\n") {
            2
        } else if buffer[end..].starts_with('\n') {
            1
        } else {
            0
        };

        if buffer.len() > end + line_ending_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "process `{executable}` returned more than one line of output; expected a single token",
                ),
            ));
        }
        buffer.truncate(end);
    }

    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "process `{executable}` failed with status `{status}`",
        )));
    }

    Ok(buffer)
}

/// Version of cargo's credential provider protocol.
const PROTOCOL_VERSION_1: u64 = 1;

/// The longest line accepted from an external provider.
const MAX_MESSAGE_LEN: u64 = 1024 * 1024;

/// Registry information sent to an external provider.
struct RegistryInfo<'a> {
    index_url: &'a str,
    name: Option<&'a str>,
    www_authenticate: &'a [String],
}

fn protocol_error(message: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

/// The `get` request for the `read` operation, the only one cargo-binstall
/// needs, as one line of JSON.
fn credential_request(registry: &RegistryInfo<'_>, args: &[&str]) -> String {
    let mut registry_json = json!({ "index-url": registry.index_url });
    if let Some(name) = registry.name {
        registry_json["name"] = name.into();
    }
    if !registry.www_authenticate.is_empty() {
        registry_json["headers"] = registry
            .www_authenticate
            .iter()
            .map(|value| format!("WWW-Authenticate: {value}"))
            .collect();
    }

    let mut request = json!({
        "v": PROTOCOL_VERSION_1,
        "registry": registry_json,
        "kind": "get",
        "operation": "read",
    });
    if !args.is_empty() {
        request["args"] = args.into();
    }
    request.to_string()
}

/// Parse the response to a `get` request: `None` if the provider has no
/// token for the registry or does not support it.
///
/// `cache` and `operation_independent` are ignored: the token is only used
/// for reading and is kept for the rest of the session.
fn parse_credential_response(line: &str) -> io::Result<Option<SecretString>> {
    // Do not print the error of serde_json, as it might include the token.
    let mut response: Value =
        serde_json::from_str(line).map_err(|_| protocol_error("failed to parse its response"))?;
    // Take the token out rather than copy it, so that it is zeroized.
    let token = response
        .pointer_mut("/Ok/token")
        .map(Value::take)
        .and_then(|token| match token {
            Value::String(token) => Some(SecretString::from_string(token)),
            _ => None,
        });

    if let Some(ok) = response.get("Ok") {
        return match (ok.get("kind").and_then(Value::as_str), token) {
            (Some("get"), Some(token)) => Ok(Some(token)),
            _ => Err(protocol_error("its response has no token")),
        };
    }

    let Some(err) = response.get("Err") else {
        return Err(protocol_error("its response is neither `Ok` nor `Err`"));
    };
    match err.get("kind").and_then(Value::as_str) {
        Some("url-not-supported" | "not-found") => Ok(None),
        Some("operation-not-supported") => Err(io::Error::other("the operation is not supported")),
        Some("other") => {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let causes = err
                .get("caused-by")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            Err(io::Error::other(
                causes.fold(message.to_owned(), |message, cause| {
                    format!("{message}: {cause}")
                }),
            ))
        }
        _ => Err(io::Error::other("unknown error")),
    }
}

/// Read one message, a line of JSON, into `line`. It is capped, so that a
/// broken provider can't make us buffer without bound.
fn read_message(stdout: &mut impl BufRead, line: &mut String, what: &str) -> io::Result<()> {
    line.clear();
    let len = stdout.take(MAX_MESSAGE_LEN).read_line(line)?;
    if len == 0 {
        return Err(protocol_error(format_args!(
            "exited without sending its {what}"
        )));
    }
    // A line of exactly the limit, newline included, is whole.
    if len as u64 == MAX_MESSAGE_LEN && !line.ends_with('\n') {
        return Err(protocol_error(format_args!("its {what} is too long")));
    }
    Ok(())
}

fn talk_to_credential_process(
    child: &mut Child,
    program: &str,
    registry: RegistryInfo<'_>,
    args: &[&str],
) -> io::Result<Option<SecretString>> {
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    let mut line = Zeroizing::new(String::new());

    read_message(&mut stdout, &mut line, "hello")?;
    let hello: Value = serde_json::from_str(&line)
        .map_err(|err| protocol_error(format_args!("failed to parse its hello: {err}")))?;
    if !hello["v"]
        .as_array()
        .is_some_and(|versions| versions.contains(&PROTOCOL_VERSION_1.into()))
    {
        return Err(protocol_error(format_args!(
            "it supports protocol versions {}, while cargo-binstall supports [{PROTOCOL_VERSION_1}]",
            hello["v"]
        )));
    }

    debug!(
        index_url = %redact_url(registry.index_url),
        "Sending a get request to credential provider `{program}`"
    );
    writeln!(stdin, "{}", credential_request(&registry, args))?;

    read_message(&mut stdout, &mut line, "response")?;
    let token = parse_credential_response(&line)?;

    // Closing stdin tells the provider that we are done.
    drop(stdin);
    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!("failed with status `{status}`")));
    }

    if token.is_some() {
        debug!("credential provider `{program}` returned a token");
    }
    Ok(token)
}

/// Run an external provider with cargo's credential provider protocol:
/// <https://doc.rust-lang.org/cargo/reference/credential-provider-protocol.html>
fn run_credential_process(
    provider: &[CompactString],
    registry: RegistryInfo<'_>,
) -> io::Result<Option<SecretString>> {
    let Some((program, args)) = provider.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "credential provider is empty",
        ));
    };
    let args: Vec<&str> = args.iter().map(CompactString::as_str).collect();
    let with_context = |err: io::Error| {
        io::Error::new(
            err.kind(),
            format!("credential provider `{program}`: {err}"),
        )
    };

    // The provider inherits stderr, so that it can prompt the user.
    let mut child = Command::new(program.as_str())
        .arg("--cargo-plugin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(with_context)?;

    let token = talk_to_credential_process(&mut child, program, registry, &args);
    if token.is_err() {
        // Make sure the provider is stopped.
        let _ = child.kill();
        let _ = child.wait();
    }
    token.map_err(with_context)
}

/// Cargo's credential providers configured for a registry.
///
/// They run at most once: what they give is kept, so that the registry and
/// a mirror on its host share it.
struct CargoCredentialProviders {
    fs: NativeFs,
    providers: Vec<Provider>,
    /// The name of the registry in cargo's config.
    registry_name: Option<CompactString>,
    index_url: String,
    cargo_home: PathBuf,
    result: OnceLock<Result<Option<SecretString>, Arc<dyn StdError + Send + Sync>>>,
}

/// Without the args of the providers, which may have a token.
impl fmt::Debug for CargoCredentialProviders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CargoCredentialProviders")
            .finish_non_exhaustive()
    }
}

impl CredentialProvider for CargoCredentialProviders {
    fn get_token(&self, www_authenticate: &[String]) -> Result<Option<SecretString>> {
        // Another caller may be running them: this then waits for its result.
        self.result
            .get_or_init(|| {
                let token = self.run(www_authenticate).map_err(Arc::from)?;
                Ok(token.filter(|token| self.is_valid(token)))
            })
            .clone()
            .or_raise_msg(format_args!(
                "Failed to get a token for registry {}",
                match &self.registry_name {
                    Some(name) => name.clone(),
                    None => redact_url(&self.index_url).to_compact_string(),
                }
            ))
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

    fn run(
        &self,
        www_authenticate: &[String],
    ) -> Result<Option<SecretString>, Box<dyn StdError + Send + Sync>> {
        let registry_name = self.registry_name.as_deref();
        let mut unsupported = Vec::new();

        // Like cargo, try the next provider if one does not have the token
        // or does not support the registry.
        for provider in &self.providers {
            let token = match provider {
                Provider::CargoToken => {
                    resolve_cargo_token(&self.fs, &self.cargo_home, registry_name)?
                }
                Provider::CargoTokenFromStdout(args) => Some(resolve_cargo_token_from_stdout(
                    args,
                    registry_name,
                    &self.index_url,
                )?),
                Provider::Process(provider) => {
                    let registry = RegistryInfo {
                        index_url: &self.index_url,
                        name: registry_name,
                        www_authenticate,
                    };
                    run_credential_process(provider, registry)?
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
        Self {
            providers: resolve_registry_credential_providers(cargo_config, registry_name),
            registry_name: registry_name.map(CompactString::from),
            index_url: registry.cargo_install_index_arg(),
            fs: fs.clone(),
            cargo_home: cargo_home.to_owned(),
            result: OnceLock::new(),
        }
    }

    fn same_as(&self, other: &Self) -> bool {
        self.providers == other.providers
            && self.registry_name.as_deref().map(normalize_registry_name)
                == other.registry_name.as_deref().map(normalize_registry_name)
            && self.index_url == other.index_url
            && self.cargo_home == other.cargo_home
    }

    /// The providers of the registry, shared by every user of the registry
    /// in this process.
    fn shared(
        fs: &NativeFs,
        cargo_config: &CargoConfig,
        cargo_home: &Path,
        registry_name: Option<&str>,
        registry: &RegistryBuilder,
    ) -> Arc<Self> {
        static SHARED: Mutex<Vec<Arc<CargoCredentialProviders>>> = Mutex::new(Vec::new());

        let providers = Self::new(fs, cargo_config, cargo_home, registry_name, registry);
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(providers) = shared.iter().find(|shared| shared.same_as(&providers)) {
            return providers.clone();
        }

        let providers = Arc::new(providers);
        shared.push(providers.clone());
        providers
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
    CargoCredentialProviders::shared(fs, cargo_config, cargo_home, registry_name, registry)
}

/// Get the token of the registry now, from its credential providers, for
/// a use that cannot wait for the registry to ask for it. `None` if no
/// provider has one, or they fail.
pub(crate) fn get_registry_token(
    fs: &NativeFs,
    cargo_config: &CargoConfig,
    cargo_home: &Path,
    registry_name: &str,
    registry: &RegistryBuilder,
) -> Option<SecretString> {
    CargoCredentialProviders::shared(fs, cargo_config, cargo_home, Some(registry_name), registry)
        .get_token(&[])
        .inspect_err(|err| debug!("{}", err.display_chain()))
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use std::{env, io::Cursor, sync::Mutex};

    use super::*;
    use tempfile::TempDir;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    const INDEX: &str = "sparse+https://registry.example.com/index/";

    fn config(toml: &str) -> CargoConfig {
        CargoConfig::load_from_reader(&NativeFs::default(), Cursor::new(toml), Path::new("."))
            .unwrap()
    }

    fn providers(toml: &str) -> Vec<Provider> {
        resolve_registry_credential_providers(&config(toml), Some("private-registry"))
    }

    fn process(args: &[&str]) -> Provider {
        Provider::Process(args.iter().copied().map(CompactString::from).collect())
    }

    fn get_token(toml: &str, cargo_home: &Path) -> Result<Option<SecretString>, String> {
        CargoCredentialProviders {
            fs: NativeFs::default(),
            providers: providers(toml),
            registry_name: Some("private-registry".into()),
            index_url: INDEX.into(),
            cargo_home: cargo_home.to_owned(),
            result: OnceLock::new(),
        }
        .get_token(&[])
        .map_err(|err| err.display_chain().to_string())
    }

    /// Set an env var for the lifetime of the guard.
    struct EnvVar(&'static str);

    impl EnvVar {
        fn set(key: &'static str, value: &str) -> Self {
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
    fn test_global_provider_defaults_to_cargo_token() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(providers(""), [Provider::CargoToken]);
        assert_eq!(
            providers("[registry]\nglobal-credential-providers = []"),
            [Provider::CargoToken]
        );
    }

    #[test]
    fn test_registry_provider_env_takes_precedence_over_config() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvVar::set(
            "CARGO_REGISTRIES_PRIVATE_REGISTRY_CREDENTIAL_PROVIDER",
            "cargo:libsecret",
        );

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:token"
                "#
            ),
            [Provider::Unsupported("cargo:libsecret".into())]
        );
    }

    #[test]
    fn test_registry_provider_alias_enables_cargo_token() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "custom"

[credential-alias]
custom = "cargo:token"
                "#
            ),
            [Provider::CargoToken]
        );
    }

    #[test]
    fn test_registry_provider_env_alias_enables_cargo_token() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _env = EnvVar::set(
            "CARGO_REGISTRIES_PRIVATE_REGISTRY_CREDENTIAL_PROVIDER",
            "custom",
        );

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:libsecret"

[credential-alias]
custom = "cargo:token"
                "#
            ),
            [Provider::CargoToken]
        );
    }

    #[test]
    fn test_registry_provider_alias_to_process() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "custom"

[credential-alias]
custom = ["cargo-credential-example", "--account", "test"]
                "#
            ),
            [process(&["cargo-credential-example", "--account", "test"])]
        );
    }

    #[test]
    fn test_registry_provider_array_alias_enables_cargo_token() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = ["custom"]

[credential-alias]
custom = "cargo:token"
                "#
            ),
            [Provider::CargoToken]
        );
    }

    #[test]
    fn test_registry_provider_alias_needs_no_args() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "custom --arg"

[credential-alias]
custom = "cargo:token"
                "#
            ),
            [process(&["custom", "--arg"])]
        );
    }

    #[test]
    fn test_registry_provider_builtin_cargo_names_do_not_use_aliases() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:token-from-stdout"

[credential-alias]
"cargo:token-from-stdout" = "cargo:token"
                "#
            ),
            [Provider::CargoTokenFromStdout(Vec::new())]
        );
    }

    #[test]
    fn test_registry_provider_string_enables_cargo_token_from_stdout() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:token-from-stdout rustc --print sysroot"
                "#
            ),
            [Provider::CargoTokenFromStdout(vec![
                "rustc".into(),
                "--print".into(),
                "sysroot".into()
            ])]
        );
    }

    #[test]
    fn test_registry_provider_alias_enables_cargo_token_from_stdout() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(
            providers(
                r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "custom"

[credential-alias]
custom = ["cargo:token-from-stdout", "rustc", "--print", "sysroot"]
                "#
            ),
            [Provider::CargoTokenFromStdout(vec![
                "rustc".into(),
                "--print".into(),
                "sysroot".into()
            ])]
        );
    }

    #[test]
    fn test_global_providers_are_tried_last_first() {
        let _guard = ENV_LOCK.lock().unwrap();

        assert_eq!(
            providers(
                r#"
[registry]
global-credential-providers = [
    "cargo:token",
    "cargo:libsecret",
    "cargo-credential-example --account test",
    "custom",
]

[credential-alias]
custom = ["cargo:token-from-stdout", "rustc", "--print", "sysroot"]
                "#
            ),
            [
                Provider::CargoTokenFromStdout(vec![
                    "rustc".into(),
                    "--print".into(),
                    "sysroot".into()
                ]),
                process(&["cargo-credential-example", "--account", "test"]),
                Provider::Unsupported("cargo:libsecret".into()),
                Provider::CargoToken,
            ]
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
    fn test_get_token_ignores_config_token() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tempdir = TempDir::new().unwrap();

        let token = get_token(
            r#"
[registries.private-registry]
index = "sparse+https://registry.example.com/index/"
credential-provider = "cargo:token"
token = "secret-token"
            "#,
            tempdir.path(),
        )
        .unwrap();

        assert!(token.is_none());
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
    mod process {
        use std::{fs, os::unix::fs::PermissionsExt};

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
        fn test_providers_run_once_for_registry_and_mirror() {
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
                "[registries.shared-run]\nindex = '{INDEX}'\ncredential-provider = '{}'",
                provider.display()
            ));
            let registry: RegistryBuilder = INDEX.parse().unwrap();

            // A mirror on the registry's host gets the token at startup...
            for _ in 0..2 {
                let token = get_registry_token(
                    &NativeFs::default(),
                    &config,
                    tempdir.path(),
                    "shared-run",
                    &registry,
                )
                .unwrap();
                assert_eq!(&token[..], "process-token");
            }
            // ...and the registry gets the same one later.
            let token = CargoCredentialProviders::shared(
                &NativeFs::default(),
                &config,
                tempdir.path(),
                Some("shared-run"),
                &registry,
            )
            .get_token(&[])
            .unwrap()
            .unwrap();
            assert_eq!(&token[..], "process-token");

            assert_eq!(fs::read_to_string(&runs).unwrap(), "run\n");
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
                providers: vec![process(&[provider.to_str().unwrap()])],
                registry_name: Some("private-registry".into()),
                index_url: INDEX.into(),
                cargo_home: tempdir.path().to_owned(),
                result: OnceLock::new(),
            };

            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        let err = providers.get_token(&[]).unwrap_err();
                        let err = err.display_chain().to_string();
                        assert!(err.contains("without sending its hello"), "{err}");
                    });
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
            let padding = MAX_MESSAGE_LEN - 10;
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

            let token = CargoCredentialProviders {
                fs: NativeFs::default(),
                providers: vec![process(&[provider.to_str().unwrap()])],
                registry_name: None,
                index_url: INDEX.into(),
                cargo_home: tempdir.path().to_owned(),
                result: OnceLock::new(),
            }
            .get_token(&["Cargo login_url=\"https://example.com\"".into()])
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
