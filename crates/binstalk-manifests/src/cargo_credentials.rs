//! Cargo's credentials file.
//!
//! Cargo stores plaintext registry tokens in `$CARGO_HOME/credentials.toml`
//! or the legacy `$CARGO_HOME/credentials` path.

use std::{io, path::Path};

use binstalk_types::{SecretString, errors::Result, fs::Fs};
use compact_str::CompactString;
use serde::{Deserialize, Deserializer};

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RegistryCredential {
    #[serde(default, deserialize_with = "deserialize_secret_string")]
    pub token: Option<SecretString>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Credentials {
    pub registries: Option<std::collections::BTreeMap<CompactString, RegistryCredential>>,
    pub registry: Option<RegistryCredential>,
}

impl Credentials {
    pub fn load_from_reader<R: io::Read>(reader: R) -> Result<Self> {
        let mut reader = reader;
        let mut contents = Vec::new();
        reader.read_to_end(&mut contents)?;
        let credentials: Credentials = toml::from_slice(&contents)?;
        Ok(credentials)
    }

    pub fn load_from_path(fs: &dyn Fs, path: impl AsRef<Path>) -> Result<Self> {
        fs.open_if_exists(path.as_ref())?
            .map_or_else(|| Ok(Self::default()), Self::load_from_reader)
    }

    pub fn load_from_home(fs: &dyn Fs, cargo_home: impl AsRef<Path>) -> Result<Self> {
        let cargo_home = cargo_home.as_ref();

        match fs.open_if_exists(&cargo_home.join("credentials.toml"))? {
            Some(file) => Self::load_from_reader(file),
            None => Self::load_from_path(fs, cargo_home.join("credentials")),
        }
    }

    pub fn get_registry_token(&self, name: &str) -> Option<&SecretString> {
        self.registries.as_ref()?.get(name)?.token.as_ref()
    }
}

fn deserialize_secret_string<'de, D>(deserializer: D) -> Result<Option<SecretString>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<Box<str>>::deserialize(deserializer)
        .map(|value| value.map(SecretString::from_boxed_str))
}

#[cfg(test)]
mod tests {
    use binstalk::fs::NativeFs;
    use std::{fs, io::Cursor};

    use binstalk_types::TempDir;

    use super::*;

    #[test]
    fn test_loading() {
        const CREDENTIALS: &str = r#"
[registry]
token = "crates-io-token"

[registries.private-registry]
token = "private-token"
        "#;

        let credentials = Credentials::load_from_reader(Cursor::new(CREDENTIALS)).unwrap();

        assert_eq!(
            credentials
                .get_registry_token("private-registry")
                .map(|token| &token[..]),
            Some("private-token")
        );
    }

    #[test]
    fn test_load_from_home_prefers_toml_path() {
        let tempdir = TempDir::new().unwrap();
        let home = tempdir.path();

        fs::write(
            home.join("credentials"),
            "[registries.example]\ntoken = \"legacy\"\n",
        )
        .unwrap();
        fs::write(
            home.join("credentials.toml"),
            "[registries.example]\ntoken = \"toml\"\n",
        )
        .unwrap();

        let credentials = Credentials::load_from_home(&NativeFs::default(), home).unwrap();

        assert_eq!(
            credentials
                .get_registry_token("example")
                .map(|token| &token[..]),
            Some("toml")
        );
    }

    #[test]
    fn test_registry_credential_debug_redacts_token() {
        let credential = RegistryCredential {
            token: Some(SecretString::from_boxed_str("secret-token".into())),
        };

        let debug = format!("{credential:?}");

        assert!(!debug.contains("secret-token"));
        assert!(debug.contains("<redacted>"));
    }
}
