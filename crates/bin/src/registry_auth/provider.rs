//! Which credential providers cargo's config selects for a registry.

use std::env;

use binstalk_manifests::cargo_config::{
    Config as CargoConfig, CredentialProvider as ProviderConfig,
};
use compact_str::CompactString;

use super::get_registry_env_var;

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

/// How to get a token, as selected by cargo's config.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Provider {
    CargoToken,
    CargoTokenFromStdout(Vec<CompactString>),
    /// A built-in provider of cargo that cargo-binstall does not implement,
    /// e.g. `cargo:libsecret`.
    Unsupported(CompactString),
    /// An external provider speaking cargo's credential provider protocol:
    /// the program followed by its args.
    Process(Vec<CompactString>),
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

/// Like cargo, a provider without args is looked up in
/// `CARGO_CREDENTIAL_ALIAS_<NAME>`, then in `[credential-alias]`, unless it is a
/// built-in provider. The alias is not resolved recursively.
fn resolve_provider(cargo_config: &CargoConfig, provider: Vec<CompactString>) -> Provider {
    let provider = match &provider[..] {
        [name] if !BUILT_IN_PROVIDERS.contains(&name.as_str()) => {
            let key = name.replace(['-', '.'], "_").to_uppercase();
            env::var(format!("CARGO_CREDENTIAL_ALIAS_{key}"))
                .ok()
                .map(|alias| split_provider_string(&alias))
                .or_else(|| {
                    cargo_config
                        .credential_alias
                        .get(name.as_str())
                        .map(provider_config_to_vec)
                })
                // Cargo ignores an empty alias.
                .filter(|alias| !alias.is_empty())
                .unwrap_or(provider)
        }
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
pub(super) fn select_providers(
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

    // Later providers take precedence, so they are tried first. Cargo adds those in
    // the environment to those in its config.
    let from_env = env::var("CARGO_REGISTRY_GLOBAL_CREDENTIAL_PROVIDERS").unwrap_or_default();
    let from_config = cargo_config
        .registry
        .iter()
        .flat_map(|registry| &registry.global_credential_providers)
        .flatten();
    let mut providers: Vec<_> = from_config
        .map(CompactString::as_str)
        .chain(from_env.split_whitespace())
        .map(|provider| resolve_provider(cargo_config, split_provider_string(provider)))
        .rev()
        .collect();
    if providers.is_empty() {
        providers.push(Provider::CargoToken);
    }
    providers
}

#[cfg(test)]
mod tests {
    use super::{
        super::tests::{ENV_LOCK, EnvVar, config},
        *,
    };

    fn providers(toml: &str) -> Vec<Provider> {
        select_providers(&config(toml), Some("private-registry"))
    }

    fn process(args: &[&str]) -> Provider {
        Provider::Process(args.iter().copied().map(CompactString::from).collect())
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
    fn test_alias_in_env_comes_before_config() {
        let _guard = ENV_LOCK.lock().unwrap();

        for (alias, provider) in [
            ("from-env --arg", process(&["from-env", "--arg"])),
            (" ", process(&["my-alias"])),
        ] {
            let _env = EnvVar::set("CARGO_CREDENTIAL_ALIAS_MY_ALIAS", alias);
            assert_eq!(
                providers(
                    r#"
[registries.private-registry]
credential-provider = "my-alias"

[credential-alias]
my-alias = "from-config"
                    "#
                ),
                [provider]
            );
        }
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
        // Each word is a provider, and they come after those in the config.
        let _env = EnvVar::set("CARGO_REGISTRY_GLOBAL_CREDENTIAL_PROVIDERS", "env-1 env-2");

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
                process(&["env-2"]),
                process(&["env-1"]),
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
}
