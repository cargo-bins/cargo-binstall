//! External credential providers: programs that speak cargo's
//! [credential provider protocol].
//!
//! [credential provider protocol]: https://doc.rust-lang.org/cargo/reference/credential-provider-protocol.html

use std::{
    fmt, io,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use binstalk_types::{SecretString, redact_url};
use compact_str::CompactString;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
};
use tracing::debug;
use zeroize::Zeroizing;

use super::Token;

/// Version of cargo's credential provider protocol.
const PROTOCOL_VERSION_1: u64 = 1;

/// The longest line accepted from an external provider.
pub(super) const MAX_MESSAGE_LEN: u64 = 1024 * 1024;

/// Registry information sent to an external provider.
pub(super) struct RegistryInfo<'a> {
    pub(super) index_url: &'a str,
    pub(super) name: Option<&'a str>,
    /// The `WWW-Authenticate` headers it answered with, if it refused a request.
    pub(super) www_authenticate: &'a [String],
}

fn protocol_error(message: impl fmt::Display) -> io::Error {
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

/// When the token of the response `ok` expires, by its `cache`.
fn expires_at(ok: &Value) -> Option<SystemTime> {
    match ok["cache"].as_str() {
        None | Some("session") => None,
        Some("expires") => {
            let expiration = ok["expiration"].as_u64().unwrap_or_default();
            UNIX_EPOCH.checked_add(Duration::from_secs(expiration))
        }
        // `never`, or one that cargo doesn't know either: not kept at all.
        Some(_) => Some(UNIX_EPOCH),
    }
}

/// Parse the response to a `get` request: `None` if the provider has no
/// token for the registry or does not support it.
///
/// `operation_independent` is ignored: the token is only used for reading.
fn parse_credential_response(line: &str) -> io::Result<Option<Token>> {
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
            (Some("get"), Some(token)) => Ok(Some(Token {
                token,
                expires_at: expires_at(ok),
            })),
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
async fn read_message(
    stdout: &mut (impl AsyncBufRead + Unpin),
    line: &mut String,
    what: &str,
) -> io::Result<()> {
    line.clear();
    let len = stdout.take(MAX_MESSAGE_LEN).read_line(line).await?;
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

async fn talk_to_credential_process(
    mut child: Child,
    program: &str,
    registry: RegistryInfo<'_>,
    args: &[&str],
) -> io::Result<Option<Token>> {
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    let mut line = Zeroizing::new(String::new());

    read_message(&mut stdout, &mut line, "hello").await?;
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
    let request = credential_request(&registry, args) + "\n";
    stdin.write_all(request.as_bytes()).await?;

    read_message(&mut stdout, &mut line, "response").await?;
    let token = parse_credential_response(&line)?;

    // Closing stdin tells the provider that we are done.
    drop(stdin);
    let status = child.wait().await?;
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
pub(super) async fn run_credential_process(
    provider: &[CompactString],
    registry: RegistryInfo<'_>,
) -> io::Result<Option<Token>> {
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
    let child = Command::new(program.as_str())
        .arg("--cargo-plugin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // If it breaks the protocol, or the install fails.
        .kill_on_drop(true)
        .spawn()
        .map_err(with_context)?;

    talk_to_credential_process(child, program, registry, &args)
        .await
        .map_err(with_context)
}
