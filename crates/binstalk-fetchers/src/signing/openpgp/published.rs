//! The keys as their owners publish them, for the revocations in them: from
//! the [Web Key Directory] of the domain of a key's email address, and from
//! [keys.openpgp.org]. Opt-in, as it asks third parties about the keys of
//! the crates being installed.
//!
//! [Web Key Directory]: https://datatracker.ietf.org/doc/draft-koch-openpgp-webkey-service/
//! [keys.openpgp.org]: https://keys.openpgp.org/about/api

use std::{pin::pin, time::Duration};

use binstalk_downloader::remote::{Client, Url};
use futures_util::{StreamExt, future::join_all};
use itertools::Itertools;
use pgp::{
    composed::{Deserializable, SignedPublicKey},
    crypto::hash::HashAlgorithm,
    types::KeyDetails,
};
use tracing::{debug, warn};
use url::Host;

/// How long each lookup of a key may take. They are on the install's
/// critical path, and a server that doesn't answer only costs the
/// revocations it would have had.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Most bytes read from a published key. Keys are a few KB, rarely more
/// than 100 KB with many signatures on them.
const MAX_KEY_SIZE: usize = 1024 * 1024;

/// Most email addresses of a key looked up.
const MAX_EMAILS: usize = 4;

/// The published versions of `certs`: from the Web Key Directory and from
/// keys.openpgp.org, as a stale copy in one mustn't hide a revocation in
/// the other. Keys that can't be found are skipped with a warning.
pub(crate) async fn published_keys(
    client: &Client,
    certs: &[&SignedPublicKey],
) -> Vec<SignedPublicKey> {
    lookup(client, certs, places, TIMEOUT).await
}

/// The URLs of each place `cert` may be published at: its email addresses'
/// Web Key Directories, and keys.openpgp.org.
fn places(cert: &SignedPublicKey) -> [Vec<Url>; 2] {
    [wkd_urls_of(cert), vec![keys_openpgp_org_url(cert)]]
}

/// [`published_keys`], with the URLs of each place a key is published at
/// from `urls`, in order, each looked up within `timeout`.
async fn lookup<const N: usize>(
    client: &Client,
    certs: &[&SignedPublicKey],
    urls: impl Fn(&SignedPublicKey) -> [Vec<Url>; N],
    timeout: Duration,
) -> Vec<SignedPublicKey> {
    let lookups = certs.iter().map(|cert| {
        let places = urls(cert);
        async move {
            let finds = places.map(|urls| async move {
                tokio::time::timeout(timeout, find(client, cert, &urls))
                    .await
                    .unwrap_or_else(|_| {
                        debug!(
                            "Looking up OpenPGP key {:X} at {urls:?} took over {timeout:?}",
                            cert.fingerprint()
                        );
                        None
                    })
            });
            let found: Vec<_> = join_all(finds).await.into_iter().flatten().collect();
            if found.is_empty() {
                warn!(
                    "OpenPGP key {:X} could not be found where its owner publishes it, so revocations published there are not checked",
                    cert.fingerprint()
                );
            }
            found
        }
    });
    join_all(lookups).await.into_iter().flatten().collect()
}

/// The published version of `cert`, from the first of `urls` that has it:
/// within the Web Key Directory, the first of its domains that has it wins.
async fn find(client: &Client, cert: &SignedPublicKey, urls: &[Url]) -> Option<SignedPublicKey> {
    let fingerprint = cert.fingerprint();
    for url in urls {
        match fetch(client, url).await {
            // Only the key itself is of use, not others published with it.
            Ok(keys) => {
                if let Some(key) = keys
                    .into_iter()
                    .find(|key| key.fingerprint() == fingerprint)
                {
                    return Some(key);
                }
            }
            Err(err) => debug!("Failed to fetch OpenPGP key {fingerprint:X} from {url}: {err}"),
        }
    }
    None
}

/// Where `cert` may be published in the Web Key Directory: that of the
/// domain of each of its first [`MAX_EMAILS`] email addresses.
fn wkd_urls_of(cert: &SignedPublicKey) -> Vec<Url> {
    cert.details
        .users
        .iter()
        .filter_map(|user| email(&String::from_utf8_lossy(user.id.id())))
        .unique()
        .take(MAX_EMAILS)
        .flat_map(|(local, domain)| wkd_urls(&local, &domain))
        .collect()
}

/// Where keys.openpgp.org publishes `cert`.
fn keys_openpgp_org_url(cert: &SignedPublicKey) -> Url {
    Url::parse(&format!(
        "https://keys.openpgp.org/vks/v1/by-fingerprint/{:X}",
        cert.fingerprint()
    ))
    .expect("a valid URL")
}

/// The local part and the domain of the email address in `user_id`, such as
/// `Name <local@domain>`, else its last word.
fn email(user_id: &str) -> Option<(String, String)> {
    let address = match (user_id.rfind('<'), user_id.rfind('>')) {
        (Some(start), Some(end)) if start < end => &user_id[start + 1..end],
        _ => user_id.split_whitespace().next_back()?,
    };
    let (local, domain) = address.rsplit_once('@')?;
    let domain = domain.to_ascii_lowercase();
    (!local.is_empty() && is_domain_name(&domain)).then(|| (local.to_owned(), domain))
}

/// Whether `domain` is a public-looking domain name: at least two labels of
/// letters, digits and inner `-`, and not an IP address, so that it can't
/// change the URL or point at the local network by address. Where it
/// resolves to, or redirects to, isn't checked, as for any other URL a
/// crate names. Internationalized domains aren't supported.
fn is_domain_name(domain: &str) -> bool {
    let labels_ok = domain.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    labels_ok
        && domain.contains('.')
        && matches!(
            Url::parse(&format!("https://{domain}/"))
                .ok()
                .and_then(|url| url.host().map(|h| h.to_owned())),
            Some(Host::Domain(_))
        )
}

/// The Web Key Directory URLs of `local@domain`, by the advanced then the
/// direct method. The draft only falls back to the direct method if the
/// `openpgpkey` subdomain doesn't exist, but trying it after any failure
/// only costs a request.
fn wkd_urls(local: &str, domain: &str) -> Vec<Url> {
    let hash = wkd_hash(local);
    let query = percent_encode(local);
    [
        format!("https://openpgpkey.{domain}/.well-known/openpgpkey/{domain}/hu/{hash}?l={query}"),
        format!("https://{domain}/.well-known/openpgpkey/hu/{hash}?l={query}"),
    ]
    .into_iter()
    .filter_map(|url| Url::parse(&url).ok())
    .collect()
}

/// `s` with every byte but unreserved ones (RFC 3986) percent-encoded.
fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The z-base-32 encoded SHA-1 of the lowercased local part, as the Web Key
/// Directory names keys.
fn wkd_hash(local: &str) -> String {
    let mut hasher = HashAlgorithm::Sha1
        .new_hasher()
        .expect("rPGP always has SHA-1");
    hasher.update(local.to_ascii_lowercase().as_bytes());
    zbase32(&hasher.finalize())
}

/// [z-base-32](https://philzimmermann.com/docs/human-oriented-base-32-encoding.txt),
/// without padding.
fn zbase32(data: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ybndrfg8ejkmcpqxot1uwisza345h769";
    let mut out = String::with_capacity(data.len().div_ceil(5) * 8);
    let mut buffer = 0u16;
    let mut bits = 0;
    for &byte in data {
        buffer = (buffer << 8) | u16::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[usize::from((buffer >> bits) & 31)].into());
        }
    }
    if bits > 0 {
        out.push(ALPHABET[usize::from((buffer << (5 - bits)) & 31)].into());
    }
    out
}

/// The keys at `url`, armored or not, at most [`MAX_KEY_SIZE`] bytes.
async fn fetch(client: &Client, url: &Url) -> Result<Vec<SignedPublicKey>, String> {
    let mut stream = pin!(
        client
            .get_stream(url.clone())
            .await
            .map_err(|err| err.to_string())?
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.map_err(|err| err.to_string())?);
        if bytes.len() > MAX_KEY_SIZE {
            return Err(format!("larger than {MAX_KEY_SIZE} bytes"));
        }
    }
    let keys = if bytes.trim_ascii_start().starts_with(b"-----BEGIN") {
        SignedPublicKey::from_armor_many(&*bytes).map(|(keys, _)| keys.collect::<Vec<_>>())
    } else {
        SignedPublicKey::from_bytes_many(&*bytes).map(|keys| keys.collect::<Vec<_>>())
    }
    .map_err(|err| err.to_string())?;
    Ok(keys.into_iter().filter_map(Result::ok).collect())
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU64};

    use binstalk_downloader::test_server::{TestServer, empty_response};
    use pgp::ser::Serialize;

    use super::{super::tests::FIXTURES, *};

    fn client() -> Client {
        Client::new(
            "binstall-test",
            None,
            // Plain HTTP, for the test server.
            true,
            Default::default(),
            NonZeroU16::new(1).unwrap(),
            NonZeroU64::new(100).unwrap(),
            [],
        )
        .unwrap()
    }

    fn response(body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    fn cert(armored: &str) -> SignedPublicKey {
        SignedPublicKey::from_string(armored).unwrap().0
    }

    /// Keys are read armored or binary, as the Web Key Directory serves them.
    #[tokio::test]
    async fn fetch_keys() {
        let client = client();
        let revoked = cert(&FIXTURES.revoked.key);
        let binary = revoked.to_bytes().unwrap();
        for body in [FIXTURES.revoked.key.as_bytes(), &binary] {
            let server = TestServer::bind().await;
            let url = server.url("/key");
            server.serve([response(body)]);
            let keys = fetch(&client, &url).await.unwrap();
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].fingerprint(), revoked.fingerprint());
            assert!(!keys[0].details.revocation_signatures.is_empty());
        }

        let server = TestServer::bind().await;
        let url = server.url("/key");
        server.serve([empty_response("404 Not Found")]);
        assert!(fetch(&client, &url).await.is_err());

        // Too large.
        let server = TestServer::bind().await;
        let url = server.url("/key");
        server.serve([response(&vec![b' '; MAX_KEY_SIZE + 1])]);
        assert!(fetch(&client, &url).await.is_err());
    }

    /// The first URL that has the key itself is used.
    #[tokio::test]
    async fn find_key() {
        let client = client();
        let ours = cert(&FIXTURES.revoked.key);
        let other = cert(&FIXTURES.ed25519.key);
        let server = TestServer::bind().await;
        let urls = [
            server.url("/missing"),
            server.url("/other"),
            server.url("/ours"),
        ];
        server.serve([
            empty_response("404 Not Found"),
            response(FIXTURES.ed25519.key.as_bytes()),
            response(FIXTURES.revoked.key.as_bytes()),
        ]);
        let found = find(&client, &ours, &urls).await.unwrap();
        assert_eq!(found.fingerprint(), ours.fingerprint());
        assert!(find(&client, &other, &[]).await.is_none());
    }

    #[test]
    fn wkd() {
        // The example of draft-koch-openpgp-webkey-service, section 3.1.
        assert_eq!(wkd_hash("Joe.Doe"), "iy9q119eutrkn8s1mk4r39qejnbu3n5q");
        assert_eq!(
            wkd_urls("Joe.Doe", "example.org")
                .iter()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            [
                "https://openpgpkey.example.org/.well-known/openpgpkey/example.org/hu/iy9q119eutrkn8s1mk4r39qejnbu3n5q?l=Joe.Doe",
                "https://example.org/.well-known/openpgpkey/hu/iy9q119eutrkn8s1mk4r39qejnbu3n5q?l=Joe.Doe",
            ]
        );
        assert!(
            wkd_urls("a b+c", "example.org")[1]
                .as_str()
                .ends_with("?l=a%20b%2Bc")
        );
    }

    #[test]
    fn key_urls() {
        let mut cert = cert(&FIXTURES.revoked.key);
        // The same address twice is looked up once.
        cert.details.users.push(cert.details.users[0].clone());
        let [wkd, kop] =
            places(&cert).map(|urls| urls.iter().map(Url::to_string).collect::<Vec<_>>());
        assert_eq!(wkd.len(), 2, "{wkd:?}");
        assert!(wkd[0].starts_with("https://openpgpkey.example.com/"));
        assert!(wkd[1].starts_with("https://example.com/"));
        assert_eq!(
            kop,
            [format!(
                "https://keys.openpgp.org/vks/v1/by-fingerprint/{:X}",
                cert.fingerprint()
            )]
        );
    }

    /// Every place a key is published at is looked up, and what was found is
    /// kept even if another lookup times out.
    #[tokio::test]
    async fn lookup_keys() {
        let client = client();
        let keys = [
            &FIXTURES.revoked.key,
            &FIXTURES.ed25519.key,
            &FIXTURES.nistp256.key,
        ];
        let certs = keys.map(|key| cert(key));
        // A cert found in both places, and two each found in one place while
        // the other hangs.
        let mut servers = Vec::new();
        for key in [keys[0], keys[0], keys[1], keys[2]] {
            let server = TestServer::bind().await;
            let url = server.url("/k");
            server.serve([response(key.as_bytes())]);
            servers.push(url);
        }
        let hangs = TestServer::bind().await;
        let hangs_url = hangs.url("/k");

        let start = std::time::Instant::now();
        let found = lookup(
            &client,
            &certs.each_ref(),
            |cert| match certs
                .iter()
                .position(|c| c.fingerprint() == cert.fingerprint())
            {
                Some(0) => [vec![servers[0].clone()], vec![servers[1].clone()]],
                Some(1) => [vec![hangs_url.clone()], vec![servers[2].clone()]],
                _ => [vec![servers[3].clone()], vec![hangs_url.clone()]],
            },
            Duration::from_secs(1),
        )
        .await;
        let mut fingerprints: Vec<_> = found
            .iter()
            .map(|key| format!("{:X}", key.fingerprint()))
            .collect();
        fingerprints.sort();
        let mut expected: Vec<_> = [0, 0, 1, 2]
            .map(|i| format!("{:X}", certs[i].fingerprint()))
            .into();
        expected.sort();
        assert_eq!(fingerprints, expected);
        // Certs are looked up concurrently.
        assert!(
            start.elapsed() < Duration::from_millis(1900),
            "{:?}",
            start.elapsed()
        );
        drop(hangs);
    }

    #[test]
    fn emails() {
        let email = |s| email(s).map(|(l, d)| format!("{l}@{d}"));
        assert_eq!(
            email("Joe <Joe.Doe@Example.org>").as_deref(),
            Some("Joe.Doe@example.org")
        );
        assert_eq!(email("joe@example.org").as_deref(), Some("joe@example.org"));
        assert_eq!(
            email("Joe joe@example.org").as_deref(),
            Some("joe@example.org")
        );
        for not in [
            "Joe Doe",
            "<joe@evil.com/x?>",
            "<@example.org>",
            "<a@127.0.0.1>",
            "<a@2130706433>",
            "<a@0x7f.1>",
            "<a@localhost>",
            "<a@..>",
            "<a@-x.org>",
        ] {
            assert_eq!(email(not), None, "{not}");
        }
    }
}
