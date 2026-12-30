//! [Minisign](https://jedisct1.github.io/minisign/) signatures, made with
//! `minisign` or `rsign2`.

use binstalk_types::{cargo_toml_binstall::PkgSigning, downloader::DataVerifier, errors::Result};
use bytes::Bytes;
use minisign_verify::{PublicKey, Signature, StreamVerifier};
use tracing::trace;
use url::Url;

use super::{Verified, is_name_of};

pub struct MinisignVerifier {
    pubkey: PublicKey,
    signature: Signature,
}

impl MinisignVerifier {
    /// A verifier of the `signature` of the package at `url`.
    pub fn new(config: &PkgSigning, signature: &[u8], url: &Url) -> Result<Self> {
        trace!(key=?config.pubkey, "parsing public key");
        let pubkey = PublicKey::from_base64(&config.pubkey).map_err(|err| {
            crate::invalid_signature(&format_args!("Package public key is invalid: {err}"))
        })?;

        trace!(?signature, "parsing signature");
        let signature = Signature::decode(std::str::from_utf8(signature).map_err(|err| {
            crate::invalid_signature(&format_args!("Signature file is not UTF-8! {err}"))
        })?)
        .map_err(|err| {
            crate::invalid_signature(&format_args!("Signature file is invalid: {err}"))
        })?;

        // Refuse a signature by another key, or one that can't be streamed,
        // before the package is downloaded.
        pubkey.verify_stream(&signature).map_err(|err| {
            crate::invalid_signature(&format_args!(
                "Signature does not match the package's public key: {err}"
            ))
        })?;

        // Only authenticated once the download is verified, which happens
        // before the package is used.
        if let Some(name) = signed_file_name(signature.trusted_comment())
            && !is_name_of(name, url)
        {
            return Err(crate::invalid_signature(&format_args!(
                "Signature is for a different file: {name}"
            )));
        }

        Ok(Self { pubkey, signature })
    }

    /// The file the signature names, if any. It is only authenticated once
    /// the data verifier has validated the data.
    #[cfg(feature = "quickinstall")]
    pub fn signed_file_name(&self) -> Option<&str> {
        signed_file_name(self.signature.trusted_comment())
    }

    pub(super) fn data_verifier(&self) -> MinisignDataVerifier<'_> {
        MinisignDataVerifier {
            stream: self
                .pubkey
                .verify_stream(&self.signature)
                .expect("checked in new()"),
            trusted_comment: self.signature.trusted_comment(),
        }
    }
}

pub struct MinisignDataVerifier<'a> {
    stream: StreamVerifier<'a>,
    trusted_comment: &'a str,
}

impl DataVerifier for MinisignDataVerifier<'_> {
    fn update(&mut self, data: &Bytes) {
        self.stream.update(data);
    }
}

impl MinisignDataVerifier<'_> {
    pub(super) fn finish(mut self) -> Result<Verified> {
        self.stream.finalize().map_err(|err| {
            crate::invalid_signature(&format_args!(
                "Minisign signature does not match the package: {err}"
            ))
        })?;
        Ok(Verified {
            info: self.trusted_comment.into(),
            // Minisign offers no stronger classical key than Ed25519.
            weak_key: None,
        })
    }
}

/// Returns the `file:` field of a trusted comment written by `minisign -S`
/// or `rsign sign` without `-t`,
/// such as `timestamp:1757327413\tfile:ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz\thashed`.
fn signed_file_name(trusted_comment: &str) -> Option<&str> {
    trusted_comment
        .split('\t')
        .find_map(|field| field.strip_prefix("file:"))
}

#[cfg(test)]
mod tests {
    use binstalk_types::cargo_toml_binstall::{GithubAttestations, SigningAlgorithm};

    use super::*;

    /// A signature that names a file only verifies that one.
    #[test]
    fn other_file() {
        // Made for this test.
        const PUBKEY: &str = "RWQZRPvWHIuyRagEsyqq12hTSeXDgUDTQ6tLkzWrI1M/COqPAwBr+dRL";
        const SIGNATURE: &str = "untrusted comment: test\nRUQZRPvWHIuyRYfF9YJOm4crj16QwbvR5eReyhv4e79rkHr7uMzVkvEDKEJM7L5SF+9amiDh5u4Gvp0fZK6iZmTNBVO1stGuBQk=\ntrusted comment: file:hyperfine-1.20.0-x86_64-unknown-linux-gnu.tar.gz\n1kYgiZxDUmZxd/yRvwhBh3DOHhRbs+w1QNj0bDDKs21T3BVwuD6TL9FTP1rzezKvwDlLUTRmbo8mxQg1B7OGCQ==\n";
        let config = PkgSigning {
            algorithm: SigningAlgorithm::Minisign,
            pubkey: PUBKEY.into(),
            file: None,
            identity: None,
            issuer: None,
            github_attestations: GithubAttestations::No,
        };
        for (version, is_ok) in [("1.20.0", true), ("1.19.0", false)] {
            let url =
                format!("https://example.com/hyperfine-{version}-x86_64-unknown-linux-gnu.tar.gz");
            let url = Url::parse(&url).unwrap();
            let res = MinisignVerifier::new(&config, SIGNATURE.as_bytes(), &url);
            assert_eq!(res.is_ok(), is_ok, "{version}");
        }
    }

    #[test]
    fn test_signed_file_name() {
        assert_eq!(
            signed_file_name(
                "timestamp:1757327413\tfile:ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz\thashed"
            ),
            Some("ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz")
        );
        assert_eq!(
            signed_file_name("timestamp:1555779966\tfile:test"),
            Some("test")
        );
        assert_eq!(signed_file_name("timestamp:1555779966"), None);
        assert_eq!(signed_file_name("my file:x.tar.gz"), None);
    }
}
