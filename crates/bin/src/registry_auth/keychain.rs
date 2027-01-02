//! The provider built into cargo that keeps tokens in the keychain of this system,
//! with cargo's own crate for it.

use std::{error::Error as _, io};

use binstalk_types::SecretString;
use cargo_credential::{Action, Credential, CredentialResponse, Error, Operation, RegistryInfo};
use tokio::task::spawn_blocking;

/// The name of the provider, if this build has one.
pub(super) const KEYCHAIN: Option<&str> = if cfg!(windows) {
    Some("cargo:wincred")
} else if cfg!(target_os = "macos") {
    Some("cargo:macos-keychain")
} else if cfg!(all(target_os = "linux", target_env = "gnu")) {
    Some("cargo:libsecret")
} else {
    // libsecret is loaded at runtime, which the musl builds can't, as they are static.
    None
};

fn open_keychain() -> Result<impl Credential, Error> {
    #[cfg(windows)]
    let keychain = cargo_credential_wincred::WindowsCredential;
    #[cfg(target_os = "macos")]
    let keychain = cargo_credential_macos_keychain::MacKeychain;
    // Leaked, since glib can't be unloaded.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let keychain = &*Box::leak(Box::new(
        cargo_credential_libsecret::LibSecretCredential::new()?,
    ));
    #[cfg(not(any(
        windows,
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    )))]
    let keychain = cargo_credential::UnsupportedCredential;
    Ok(keychain)
}

/// The token of [`KEYCHAIN`], `None` if it has none for the registry.
///
/// The system may ask the user for access to the keychain.
pub(super) async fn keychain_token(index_url: String) -> io::Result<Option<SecretString>> {
    spawn_blocking(move || {
        let registry = RegistryInfo {
            index_url: &index_url,
            name: None,
            headers: Vec::new(),
        };
        match open_keychain()?.perform(&registry, &Action::Get(Operation::Read), &[]) {
            Ok(CredentialResponse::Get { token, .. }) => {
                Ok(Some(SecretString::from_string(token.expose())))
            }
            Ok(_) => Err("unexpected response".into()),
            Err(Error::NotFound | Error::UrlNotSupported) => Ok(None),
            Err(err) => Err(err),
        }
    })
    .await?
    .map_err(|err| {
        let mut message = format!(
            "credential provider `{}`: {err}",
            KEYCHAIN.unwrap_or_default()
        );
        let mut source = err.source();
        while let Some(cause) = source {
            message = format!("{message}: {cause}");
            source = cause.source();
        }
        io::Error::other(message)
    })
}
