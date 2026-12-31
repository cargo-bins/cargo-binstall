use std::{sync::Arc, time::Duration};

use binstalk_types::{
    SecretString,
    crate_info::SourceType,
    downloader::{BoxFuture, ErrorKind, Remote, parse_url},
    errors::{Result, bail},
    redact_url,
    registry::{FoundCrate, Registry},
};
use compact_str::CompactString;
use jiff::Timestamp;
use semver::VersionReq;
use serde_json::Deserializer as JsonDeserializer;
use tokio::sync::OnceCell;
use tracing::instrument;
use url::Url;

use crate::{
    MatchedCrate, MatchedVersion, RegistryBuilder, RegistryConfig, auth_required,
    crate_prefix_components, from_json, get, not_found, publish_age::publish_cutoff,
    render_dl_template,
};

#[derive(Debug)]
pub struct SparseRegistry {
    builder: RegistryBuilder,
    client: Arc<dyn Remote>,
    config: OnceCell<RegistryConfig>,
}

impl SparseRegistry {
    pub fn new(builder: RegistryBuilder, client: Arc<dyn Remote>) -> Self {
        Self {
            builder,
            client,
            config: Default::default(),
        }
    }

    async fn get_config(&self) -> Result<&RegistryConfig> {
        let client = &*self.client;
        self.config
            .get_or_try_init(|| {
                Box::pin(async {
                    let mut url = self.builder.url.clone();
                    url.path_segments_mut().unwrap().push("config.json");

                    let download = match get(client, url.clone(), None).await {
                        Err(err) if client.error_kind(&err) == Some(ErrorKind::Unauthorized) => {
                            let Some(token) = &self.builder.token else {
                                bail!(auth_required(&url));
                            };

                            get(client, url, Some(token)).await
                        }
                        res => res,
                    };

                    from_json(&download?.bytes(None).await?)
                })
            })
            .await
    }

    /// `url` must be a valid http(s) url.
    async fn find_crate_matched_ver(
        client: &dyn Remote,
        mut url: Url,
        token: Option<&SecretString>,
        crate_name: &str,
        (c1, c2): &(CompactString, Option<CompactString>),
        version_req: &VersionReq,
        cutoff: Option<Timestamp>,
    ) -> Result<MatchedVersion> {
        {
            let mut path = url.path_segments_mut().unwrap();

            path.push(c1);
            if let Some(c2) = c2 {
                path.push(c2);
            }

            path.push(&crate_name.to_lowercase());
        }

        let download = match get(client, url.clone(), token).await {
            Ok(download) => download,
            Err(err) => bail!(match client.error_kind(&err) {
                Some(ErrorKind::NotFound) => not_found(crate_name),
                Some(ErrorKind::Unauthorized) => auth_required(&url),
                _ => return Err(err),
            }),
        };
        let body = download.bytes(None).await?;
        MatchedVersion::find(
            &mut JsonDeserializer::from_slice(&body).into_iter(),
            crate_name,
            version_req,
            cutoff,
        )
    }

    #[instrument(
        skip(self, version_req),
        fields(
            registry_url = format_args!("{}", redact_url(self.builder.url.as_str())),
            version_req = format_args!("{version_req}"),
        )
    )]
    async fn find_crate_matched(
        &self,
        crate_name: &str,
        version_req: &VersionReq,
    ) -> Result<Box<dyn FoundCrate>> {
        let cutoff = self
            .builder
            .min_publish_age
            .and_then(|min_age| publish_cutoff(Timestamp::now(), min_age));
        let crate_prefix = crate_prefix_components(crate_name)?;
        let registry_config = self.get_config().await?;
        let token = if registry_config.auth_required {
            let Some(token) = &self.builder.token else {
                bail!(auth_required(&self.builder.url));
            };

            Some(token)
        } else {
            None
        };
        let matched_version = Self::find_crate_matched_ver(
            &*self.client,
            self.builder.url.clone(),
            token,
            crate_name,
            &crate_prefix,
            version_req,
            cutoff,
        )
        .await?;
        let dl_url = parse_url(&render_dl_template(
            &registry_config.dl,
            crate_name,
            &crate_prefix,
            &matched_version,
        )?)?;

        Ok(Box::new(MatchedCrate::new(
            self.client.clone(),
            crate_name,
            dl_url,
            matched_version,
            self.builder.crate_source(),
            token,
        )))
    }
}

impl Registry for SparseRegistry {
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        version_req: &'a VersionReq,
    ) -> BoxFuture<'a, Result<Box<dyn FoundCrate>>> {
        Box::pin(self.find_crate_matched(name, version_req))
    }

    fn source_type(&self) -> SourceType {
        self.builder.source_type()
    }

    fn min_publish_age(&self) -> Option<Duration> {
        self.builder.min_publish_age
    }
}

#[cfg(test)]
mod tests {
    use binstalk_downloader::test_server::{TestServer, client_with_mirror, empty_response};

    use super::*;

    /// The token is only sent once the registry asked for it, and then with every request.
    #[tokio::test]
    async fn asks_with_the_token_once_the_config_needs_it() {
        let config = r#"{"dl":"https://example.com/","auth-required":true}"#;
        let config = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{config}",
            config.len()
        );

        let server = TestServer::bind().await;
        let client = client_with_mirror(server.addr(), &[]);
        let registry = format!("sparse+{}", server.url("/"))
            .parse::<RegistryBuilder>()
            .unwrap()
            .with_token(Some(SecretString::from_string("token".into())));
        let registry = SparseRegistry::new(registry, client);
        let served = server.serve([
            empty_response("401 Unauthorized"),
            config.into_bytes(),
            empty_response("404 Not Found"),
        ]);

        let err = registry
            .find_crate_matched("foo", &VersionReq::STAR)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), not_found("foo").to_string());

        let requests = served.requests().await;
        let sent_token = |request: &String| request.contains("\r\nauthorization: token\r\n");
        assert_eq!(
            requests.iter().map(sent_token).collect::<Vec<_>>(),
            [false, true, true]
        );
    }
}
