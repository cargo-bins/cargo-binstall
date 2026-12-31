use binstalk_types::{
    downloader::{Bytes, ErrorKind, Remote},
    errors::{Result, bail},
};
use tokio::sync::OnceCell;

use crate::{RegistryBuilder, RegistryConfig, auth_required, from_json, get};

/// A sparse index, its config is only fetched once.
#[derive(Debug, Default)]
pub(super) struct SparseIndex(OnceCell<RegistryConfig>);

impl SparseIndex {
    async fn get_config(
        &self,
        builder: &RegistryBuilder,
        client: &dyn Remote,
    ) -> Result<&RegistryConfig> {
        self.0
            .get_or_try_init(|| {
                Box::pin(async {
                    let mut url = builder.url.clone();
                    url.path_segments_mut().unwrap().push("config.json");

                    let download = match get(client, url.clone(), None).await {
                        Err(err) if client.error_kind(&err) == Some(ErrorKind::Unauthorized) => {
                            let Some(token) = &builder.token else {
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

    /// The config, and the file at `path` if there is one.
    pub(super) async fn read(
        &self,
        builder: &RegistryBuilder,
        client: &dyn Remote,
        path: &str,
    ) -> Result<(RegistryConfig, Option<Bytes>)> {
        let config = self.get_config(builder, client).await?;
        let mut url = builder.url.clone();
        url.path_segments_mut().unwrap().extend(path.split('/'));

        let index_file = match get(client, url.clone(), builder.token(config)?).await {
            Ok(download) => Some(download.bytes(None).await?),
            Err(err) => match client.error_kind(&err) {
                Some(ErrorKind::NotFound) => None,
                Some(ErrorKind::Unauthorized) => bail!(auth_required(&url)),
                _ => return Err(err),
            },
        };
        Ok((config.clone(), index_file))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use binstalk::fs::NativeFs;
    use binstalk_downloader::test_server::{TestServer, client_with_mirror, empty_response};
    use binstalk_types::SecretString;
    use semver::VersionReq;

    use super::*;
    use crate::not_found;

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
        let registry = registry.build(Arc::new(NativeFs::default()), client);
        let served = server.serve([
            empty_response("401 Unauthorized"),
            config.into_bytes(),
            empty_response("404 Not Found"),
        ]);

        let err = registry
            .find_crate("foo", &VersionReq::STAR, None)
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
