//! The HTTP client, set up as the args, the environment and Cargo's config say.

use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

use binstalk::errors::{Exit, FrameExt, Result, ResultExt, bail, message};
use binstalk_downloader::remote::{
    Certificate, Client, ClientBuilder, Mirror, TLSVersion, UnpackLimit,
};
use binstalk_manifests::cargo_config::Config as CargoConfig;
use binstalk_types::fs::Fs;
use compact_str::CompactString;
use tracing::{debug, warn};

use crate::{args::Args, entry::non_empty_env, mirror_credentials};

/// See [`mirror_credentials::fill`] for `registry_name`.
pub(crate) fn new(
    fs: &dyn Fs,
    args: &Args,
    cargo_config: &CargoConfig,
    mirrors: Vec<Mirror>,
    cargo_home: &Path,
    registry_name: Option<&str>,
) -> Result<Client> {
    let http = cargo_config.http.as_ref();

    let min_tls_version = match args.min_tls_version {
        Some(version) => Some(version.into()),
        None => non_empty_env("CARGO_HTTP_SSL_VERSION")
            .as_deref()
            .or_else(|| http?.min_ssl_version.as_deref())
            .map(parse_cargo_ssl_version)
            .transpose()?,
    };

    let mut client_builder = ClientBuilder::new(concat!(
        env!("CARGO_PKG_NAME"),
        "/",
        env!("CARGO_PKG_VERSION")
    ))
    .allow_insecure_http(args.allow_insecure_http)
    .dns(args.dns.into())
    .root_certificates(read_root_certs(
        fs,
        &args.root_certificates,
        env::var_os("CARGO_HTTP_CAINFO")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| http?.cainfo.clone()),
    ))
    .rate_limit(args.rate_limit.duration, args.rate_limit.request_count)
    .unpack_limit(UnpackLimit::new(args.max_unpack_size));

    if let Some(min_tls_version) = min_tls_version {
        client_builder = client_builder.min_tls_version(min_tls_version);
    }

    // As in Cargo, `CARGO_HTTP_PROXY` and then `http.proxy` take precedence
    // over the proxy environment variables reqwest reads otherwise.
    if let Some(proxy) = non_empty_env("CARGO_HTTP_PROXY")
        .map(CompactString::from)
        .or_else(|| http?.proxy.clone())
        .filter(|proxy| !proxy.is_empty())
    {
        debug!("Using the proxy from Cargo's http.proxy");
        client_builder = client_builder
            .cargo_http_proxy(&proxy)
            .or_raise_err(Exit::Fetch)?;
    }

    // As in Cargo: `--http-timeout`/`CARGO_HTTP_TIMEOUT`, then `http.timeout`,
    // then `HTTP_TIMEOUT`, 30s by default. 0 turns it off.
    let timeout = args
        .http_timeout
        .or(http.and_then(|http| http.timeout))
        .or_else(|| non_empty_env("HTTP_TIMEOUT")?.parse().ok())
        .unwrap_or(30);
    if timeout != 0 {
        let timeout = Duration::from_secs(timeout);
        client_builder =
            client_builder.map(|builder| builder.connect_timeout(timeout).read_timeout(timeout));
    }

    if let Some(retry) = non_empty_env("CARGO_NET_RETRY")
        .and_then(|retry| retry.parse().ok())
        .or(cargo_config.net.as_ref().and_then(|net| net.retry))
    {
        client_builder = client_builder.max_retries(retry);
    }

    client_builder
        .mirrors(mirror_credentials::fill(
            fs,
            mirrors,
            cargo_config,
            cargo_home,
            registry_name,
        ))
        .build()
        .or_raise_err(Exit::Fetch)
}

/// The minimum TLS version for a value of Cargo's `http.ssl-version`, at least
/// TLS 1.2.
fn parse_cargo_ssl_version(version: &str) -> Result<TLSVersion> {
    match version {
        "default" | "tlsv1" | "tlsv1.0" | "tlsv1.1" | "tlsv1.2" => Ok(TLSVersion::TLS_1_2),
        "tlsv1.3" => Ok(TLSVersion::TLS_1_3),
        // Not ignored: that would allow an older version than asked for.
        _ => bail!(message!(
            "Invalid Cargo http.ssl-version `{version}`, expected `default`, `tlsv1`, `tlsv1.0`, `tlsv1.1`, `tlsv1.2` or `tlsv1.3`"
        )),
    }
}

fn read_root_certs(
    fs: &dyn Fs,
    root_certificate_paths: &[PathBuf],
    config_cainfo: Option<PathBuf>,
) -> impl Iterator<Item = Certificate> {
    root_certificate_paths
        .iter()
        .cloned()
        .chain(config_cainfo)
        .flat_map(|path| match Certificate::load(fs, &path) {
            Ok(certs) => certs,
            Err(err) => {
                warn!(
                    "Failed to load root certificate at {}: {}",
                    path.display(),
                    err.display_chain()
                );
                Vec::new()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_ssl_version() {
        assert_eq!(
            parse_cargo_ssl_version("tlsv1.3").unwrap(),
            TLSVersion::TLS_1_3
        );
        assert_eq!(
            parse_cargo_ssl_version("tlsv1.0").unwrap(),
            TLSVersion::TLS_1_2
        );
        assert!(parse_cargo_ssl_version("1.3").is_err());
    }
}
