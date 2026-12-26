use std::{sync::Arc, time::Duration};

use binstalk_types::{
    downloader::{Downloader, ErrorKind, Remote, Request, parse_url},
    errors::{Result, bail},
    redact_url,
};
use compact_str::CompactString;
use jiff::Timestamp;
use semver::VersionReq;
use serde_json::Deserializer as JsonDeserializer;
use tokio::sync::OnceCell;
use tracing::instrument;
use url::Url;

use crate::{
    MatchedCrate, MatchedVersion, RegistryAuth, RegistryConfig, apply_auth, auth_required,
    crate_prefix_components, not_found, publish_age::publish_cutoff, render_dl_template,
};

#[derive(Debug)]
pub struct SparseRegistry {
    url: Url,
    config: OnceCell<RegistryConfig>,
}

impl SparseRegistry {
    /// * `url` - `url.cannot_be_a_base()` must be `false`
    pub fn new(url: Url) -> Self {
        Self {
            url,
            config: Default::default(),
        }
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    async fn get_config(
        &self,
        client: &dyn Remote,
        auth: Option<&RegistryAuth>,
    ) -> Result<&RegistryConfig> {
        self.config
            .get_or_try_init(|| {
                Box::pin(async {
                    let mut url = self.url.clone();
                    url.path_segments_mut().unwrap().push("config.json");

                    let response = match client.send(Request::get(url.clone())).await {
                        Err(err) if client.error_kind(&err) == Some(ErrorKind::Unauthorized) => {
                            let Some(auth) = auth else {
                                bail!(auth_required(&url));
                            };

                            client.send(apply_auth(Request::get(url), Some(auth))).await
                        }
                        response => response,
                    };

                    response?.json().await
                })
            })
            .await
    }

    /// `url` must be a valid http(s) url.
    async fn find_crate_matched_ver(
        client: &dyn Remote,
        mut url: Url,
        auth: Option<&RegistryAuth>,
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

        let request = apply_auth(Request::get(url.clone()), auth);
        let response = match client.send(request).await {
            Ok(response) => response,
            Err(err) => bail!(match client.error_kind(&err) {
                Some(ErrorKind::NotFound) => not_found(crate_name),
                Some(ErrorKind::Unauthorized) => auth_required(&url),
                _ => return Err(err),
            }),
        };
        let body = response.bytes().await?;
        MatchedVersion::find(
            &mut JsonDeserializer::from_slice(&body).into_iter(),
            crate_name,
            version_req,
            cutoff,
        )
    }

    #[instrument(
        skip(self, client, version_req),
        fields(
            registry_url = format_args!("{}", redact_url(self.url.as_str())),
            version_req = format_args!("{version_req}"),
        )
    )]
    pub async fn find_crate_matched(
        &self,
        client: Arc<dyn Downloader>,
        auth: Option<&RegistryAuth>,
        crate_name: &str,
        version_req: &VersionReq,
        min_publish_age: Option<Duration>,
    ) -> Result<MatchedCrate> {
        let cutoff = min_publish_age.and_then(|min_age| publish_cutoff(Timestamp::now(), min_age));
        let crate_prefix = crate_prefix_components(crate_name)?;
        let registry_config = self.get_config(&*client, auth).await?;
        let auth = if registry_config.auth_required {
            let Some(auth) = auth else {
                bail!(auth_required(&self.url));
            };

            Some(auth)
        } else {
            None
        };
        let matched_version = Self::find_crate_matched_ver(
            &*client,
            self.url.clone(),
            auth,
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

        Ok(MatchedCrate::new(
            client,
            crate_name,
            dl_url,
            matched_version,
            auth,
        ))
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
        let auth = RegistryAuth::new(None, SecretString::from_string("token".into())).unwrap();
        let config = r#"{"dl":"https://example.com/","auth-required":true}"#;
        let config = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{config}",
            config.len()
        );

        let server = TestServer::bind().await;
        let client = client_with_mirror(server.addr(), &[]);
        let registry = SparseRegistry::new(server.url("/"));
        let served = server.serve([
            empty_response("401 Unauthorized"),
            config.into_bytes(),
            empty_response("404 Not Found"),
        ]);

        let err = registry
            .find_crate_matched(client, Some(&auth), "foo", &VersionReq::STAR, None)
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
