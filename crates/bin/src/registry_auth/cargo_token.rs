//! `cargo:token` and `cargo:token-from-stdout`, which are built into cargo.

use std::{env, error::Error as StdError, io, path::Path, process::Stdio};

use binstalk::fs::NativeFs;
use binstalk_manifests::cargo_credentials::Credentials;
use binstalk_types::{SecretString, errors::FrameExt};
use compact_str::CompactString;
use tokio::{io::AsyncReadExt, process::Command};

use super::get_registry_env_var;

/// The token of `cargo:token` in the environment or in cargo's credentials file.
/// Without either, cargo uses the one in its `config.toml`.
pub(super) fn cargo_token(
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

/// `cargo:token-from-stdout`: what a program prints.
pub(super) async fn token_from_stdout(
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
        .stdout(Stdio::piped())
        .kill_on_drop(true);

    if let Some(name) = registry_name {
        command.env("CARGO_REGISTRY_NAME_OPT", name);
    }

    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take().unwrap();

    let mut buffer = SecretString::from_string(String::new());
    stdout.read_to_string(&mut buffer).await?;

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

    let status = child.wait().await?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "process `{executable}` failed with status `{status}`",
        )));
    }

    Ok(buffer)
}
