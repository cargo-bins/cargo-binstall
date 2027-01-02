use std::sync::Arc;

use binstalk_types::{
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
                            let token = self.builder.ask_token(&url, Some(&err)).await?;

                            get(client, url, Some(&token)).await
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
        let token = self.builder.token(config).await?;
        let mut url = self.builder.url.clone();
        url.path_segments_mut().unwrap().extend(path.split('/'));

        let download = match get(client, url.clone(), token.as_ref()).await {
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
}

#[cfg(test)]
mod tests {
    use std::{future::ready, sync::Mutex};

    use binstalk_downloader::{
        remote::HttpError,
        test_server::{TestServer, client_with_mirror, empty_response},
    };
    use binstalk_types::{
        SecretString,
        errors::{Error, FrameExt},
        registry::CredentialProvider,
    };

    use super::*;

    /// The `WWW-Authenticate` headers it was asked with, and the token it gives.
    #[derive(Debug, Default)]
    struct Provider {
        asked: Mutex<Vec<Option<Vec<String>>>>,
        token: Option<SecretString>,
    }

    impl CredentialProvider for Provider {
        fn get_token<'a>(
            &'a self,
            unauthorized: Option<&'a Error>,
        ) -> BoxFuture<'a, Result<Option<SecretString>>> {
            self.asked.lock().unwrap().push(
                unauthorized
                    .map(|err| err.find::<HttpError>().unwrap().www_authenticate().to_vec()),
            );
            Box::pin(ready(Ok(self.token.clone())))
        }
    }

    fn registry(server: &TestServer, provider: Arc<Provider>) -> SparseRegistry {
        let builder: RegistryBuilder = format!("sparse+{}", server.url("/")).parse().unwrap();
        SparseRegistry::new(
            builder.with_credential_provider(provider),
            client_with_mirror(server.addr(), &[]),
        )
    }

    /// The token is only sent once the registry asked for it, and then with every request.
    #[tokio::test]
    async fn asks_with_the_token_once_the_config_needs_it() {
        let config = r#"{"dl":"https://example.com/","auth-required":true}"#;
        let config = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{config}",
            config.len()
        );

        let server = TestServer::bind().await;
        let provider = Arc::new(Provider {
            token: Some(SecretString::from_string("token".into())),
            ..Default::default()
        });
        let registry = registry(&server, provider.clone());
        let served = server.serve([
            empty_response("401 Unauthorized\r\nwww-authenticate: Cargo"),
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

        // Once for the config, with why it was refused, and once for the crate.
        assert_eq!(
            *provider.asked.lock().unwrap(),
            [Some(vec!["Cargo".to_owned()]), None]
        );
    }

    #[tokio::test]
    async fn needs_a_token_the_provider_does_not_have() {
        let server = TestServer::bind().await;
        let registry = registry(&server, Default::default());
        let url = server.url("/config.json");
        let served = server.serve([empty_response("401 Unauthorized")]);

        let err = registry
            .find_crate_matched("foo", &VersionReq::STAR, None)
            .await
            .err()
            .unwrap();
        assert_eq!(err.to_string(), auth_required(&url).to_string());
        served.requests().await;
    }
}
