use std::sync::Arc;

use binstalk_types::{
    crate_info::SourceType,
    downloader::{BoxFuture, ErrorKind, Remote},
    errors::{Result, bail},
    redact_url,
    registry::{FoundCrate, Registry},
};
use semver::{Version, VersionReq};
use tokio::sync::OnceCell;
use tracing::instrument;

use crate::{
    RegistryBuilder, RegistryConfig, auth_required, from_json, get, index_path, not_found,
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

    #[instrument(
        level = "debug",
        skip(self, version_req, installed),
        fields(
            registry_url = format_args!("{}", redact_url(self.builder.url.as_str())),
            version_req = format_args!("{version_req}"),
        )
    )]
    async fn find_crate_matched(
        &self,
        crate_name: &str,
        version_req: &VersionReq,
        installed: Option<&Version>,
    ) -> Result<Option<FoundCrate>> {
        let client = &*self.client;
        let path = index_path(crate_name)?;
        let config = self.get_config().await?;
        let mut url = self.builder.url.clone();
        url.path_segments_mut().unwrap().extend(path.split('/'));

        let download = match get(client, url.clone(), self.builder.token(config)?).await {
            Ok(download) => download,
            Err(err) => bail!(match client.error_kind(&err) {
                Some(ErrorKind::NotFound) => not_found(crate_name),
                Some(ErrorKind::Unauthorized) => auth_required(&url),
                _ => return Err(err),
            }),
        };
        let index_file = download.bytes(None).await?;

        self.builder
            .find_version(
                client,
                config,
                crate_name,
                version_req,
                installed,
                index_file,
            )
            .await
    }
}

impl Registry for SparseRegistry {
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        version_req: &'a VersionReq,
        installed: Option<&'a Version>,
    ) -> BoxFuture<'a, Result<Option<FoundCrate>>> {
        Box::pin(self.find_crate_matched(name, version_req, installed))
    }

    fn source_type(&self) -> SourceType {
        self.builder.source_type()
    }
}

#[cfg(test)]
mod tests {
    use binstalk_downloader::test_server::{TestServer, client_with_mirror, empty_response};
    use binstalk_types::SecretString;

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
            .find_crate_matched("foo", &VersionReq::STAR, None)
            .await
            .err()
            .unwrap();
        assert_eq!(err.to_string(), not_found("foo").to_string());

        let requests = served.requests().await;
        let sent_token = |request: &String| request.contains("\r\nauthorization: token\r\n");
        assert_eq!(
            requests.iter().map(sent_token).collect::<Vec<_>>(),
            [false, true, true]
        );
    }
}
