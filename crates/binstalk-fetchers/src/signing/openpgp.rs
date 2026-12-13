//! Detached [OpenPGP] signatures, as made by `gpg --detach-sign`, verified
//! with [rPGP](https://github.com/rpgp/rpgp).
//!
//! The public keys come from the crate's own `Cargo.toml`, so every key and
//! subkey in it is trusted as is, unless it is revoked, there or in the
//! newest version's `Cargo.toml`: binding signatures and key expiry are not
//! checked. A key revoked as superseded or retired is only untrusted for
//! signatures made after that. Only binary-document signatures over SHA-256
//! or stronger are accepted.
//!
//! [OpenPGP]: https://www.rfc-editor.org/rfc/rfc9580

use std::{
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime},
};

use binstalk_downloader::download::DataVerifier;
use bytes::Bytes;
use itertools::Itertools;
use pgp::{
    composed::{Deserializable, DetachedSignature, SignedPublicKey},
    packet::{
        RevocationCode, Signature, SignatureType, SignatureVersion, SignatureVersionSpecific,
        SubpacketType,
    },
    types::{EcdsaPublicParams, KeyDetails, KeyVersion, PublicParams, Timestamp, VerifyingKey},
};
use rsa::traits::PublicKeyParts;
use tracing::{error, trace, warn};

use super::OpenPgpRevocations;
use crate::FetchError;

type Hasher = Box<dyn digest::DynDigest + Send>;

/// Most signatures read from a signature file: each one may be hashed over
/// the whole package.
const MAX_SIGNATURES: usize = 16;

pub struct OpenPgpVerifier {
    /// The certificates in the package's `pubkey` that aren't revoked.
    certs: Vec<SignedPublicKey>,
    signatures: Vec<Signature>,
    verified: OnceLock<Verified>,
}

/// What verified the package.
struct Verified {
    /// Index in `certs` of the certificate.
    cert: usize,
    /// What is weak about the (sub)key, see [`weak_key`].
    weak_key: Option<String>,
}

impl OpenPgpVerifier {
    #[cfg(test)]
    fn new(pubkey: &str, signature: &[u8]) -> Result<Self, FetchError> {
        Self::with_revocations(pubkey, signature, &OpenPgpRevocations::default())
    }

    /// The revocations in `revocations` apply to the keys in `pubkey` too.
    pub fn with_revocations(
        pubkey: &str,
        signature: &[u8],
        revocations: &OpenPgpRevocations,
    ) -> Result<Self, FetchError> {
        trace!(key=?pubkey, "parsing OpenPGP public key");
        let mut certs = parse_certs(pubkey).map_err(|err| {
            error!("Package public key is invalid: {err}");
            FetchError::InvalidSignature
        })?;
        // `pubkey` is trusted, so a revocation in it is enough. Revoked
        // subkeys, and keys revoked as superseded or retired, are skipped by
        // `signing_keys`.
        certs.retain(|cert| {
            let revoked = is_revoked(cert);
            if revoked {
                warn!("Package public key {:X} is revoked", cert.fingerprint());
            }
            !revoked
        });
        for (source, other) in &revocations.sources {
            add_revocations(&mut certs, other);
            certs.retain(|cert| {
                let revoked = is_revoked(cert);
                if revoked {
                    warn!(
                        "Package public key {:X} is revoked in {source}",
                        cert.fingerprint()
                    );
                }
                !revoked
            });
        }
        if certs.is_empty() {
            error!("All of the package's public keys are revoked");
            return Err(FetchError::InvalidSignature);
        }

        trace!(?signature, "parsing OpenPGP signature");
        let signatures = parse_signatures(signature).map_err(|err| {
            error!("Signature file is invalid: {err}");
            FetchError::InvalidSignature
        })?;

        let now = SystemTime::now();
        let mut rejected = Vec::new();
        // Only keep the signatures one of the keys could have made, so that
        // nothing is hashed for the others.
        let signatures: Vec<_> = signatures
            .into_iter()
            .filter(|signature| match check_signature(signature, now) {
                Ok(()) => {
                    let by = |at| {
                        certs
                            .iter()
                            .flat_map(|cert| signing_keys(cert, at))
                            .any(|k| may_be_made_by(signature, k))
                    };
                    let usable = by(made(signature));
                    // Only a superseded or retired key would have made it.
                    if !usable && by(Timestamp::default()) {
                        rejected.push(
                            "a signature was made after its key was superseded or retired".into(),
                        );
                    }
                    usable
                }
                Err(reason) => {
                    rejected.push(reason);
                    false
                }
            })
            .collect();
        if signatures.is_empty() {
            error!(
                "No usable signature by the package's public keys{}{}",
                if rejected.is_empty() { "" } else { ": " },
                rejected.iter().format("; "),
            );
            return Err(FetchError::InvalidSignature);
        }

        Ok(Self {
            certs,
            signatures,
            verified: OnceLock::new(),
        })
    }

    pub fn data_verifier(&self) -> Box<dyn DataVerifier + '_> {
        Box::new(OpenPgpDataVerifier {
            verifier: self,
            hashers: self
                .signatures
                .iter()
                .map(|signature| {
                    let config = signature.config().expect("checked in new()");
                    let mut hasher = config.hash_alg.new_hasher().expect("checked in new()");
                    // v6 signatures hash their salt first.
                    if let SignatureVersionSpecific::V6 { salt } = &config.version_specific {
                        hasher.update(salt);
                    }
                    Mutex::new(hasher)
                })
                .collect(),
        })
    }

    /// What is weak about the key that verified the package, if anything,
    /// and what to use instead.
    pub fn weak_key(&self) -> Option<String> {
        let weak = self.verified.get()?.weak_key.as_ref()?;
        Some(format!(
            "{weak}; a P-384, P-521 or Ed448 key is recommended"
        ))
    }

    pub fn info(&self) -> String {
        let cert = &self.certs[self.verified.get().map_or(0, |v| v.cert)];
        let fingerprint = cert.fingerprint();
        match cert.details.users.first() {
            Some(user) => format!(
                "OpenPGP key {fingerprint:X} ({})",
                String::from_utf8_lossy(user.id.id())
            ),
            None => format!("OpenPGP key {fingerprint:X}"),
        }
    }
}

/// Reject signatures that aren't binary-document ones over SHA-256 or
/// stronger, that have no creation time, or that have expired.
fn check_signature(signature: &Signature, now: SystemTime) -> Result<(), String> {
    let config = signature.config().ok_or("unsupported signature version")?;
    if config.typ != SignatureType::Binary {
        return Err(format!(
            "signature type {:?} is not a binary document signature",
            config.typ
        ));
    }
    if config.hash_alg.digest_size().is_none_or(|size| size < 32)
        || config.hash_alg.new_hasher().is_err()
    {
        return Err(format!(
            "hash algorithm {:?} is not accepted",
            config.hash_alg
        ));
    }
    if let Some(subpacket) = config
        .hashed_subpackets()
        // Only these are read: a critical subpacket that isn't must not be
        // ignored.
        .find(|p| {
            p.is_critical
                && !matches!(
                    p.typ(),
                    SubpacketType::SignatureCreationTime
                        | SubpacketType::SignatureExpirationTime
                        | SubpacketType::IssuerKeyId
                        | SubpacketType::IssuerFingerprint
                )
        })
    {
        return Err(format!(
            "critical subpacket {:?} is not supported",
            subpacket.typ()
        ));
    }
    if let SignatureVersionSpecific::V6 { salt } = &config.version_specific
        && config.hash_alg.salt_len() != Some(salt.len())
    {
        return Err(format!("salt length {} is invalid", salt.len()));
    }
    // RFC 9580 requires it, and expiry is relative to it.
    let created = signature
        .created()
        .ok_or("signature has no creation time")?;
    if let Some(expires_after) = signature.signature_expiration_time()
        // Zero means it never expires.
        && expires_after.as_secs() != 0
        && SystemTime::from(created) + Duration::from(expires_after) < now
    {
        return Err("signature has expired".into());
    }
    Ok(())
}

/// Copy the revocations of the keys and subkeys in `other`, such as the
/// newest version's `pubkey`, onto the same keys and subkeys in `certs`, if
/// they are made by the key in `certs`. Nothing else is taken from `other`.
fn add_revocations(certs: &mut [SignedPublicKey], other: &[SignedPublicKey]) {
    for cert in certs {
        let fingerprint = cert.fingerprint();
        let same = other.iter().filter(|o| o.fingerprint() == fingerprint);
        let revocations: Vec<_> = same
            .flat_map(|o| &o.details.revocation_signatures)
            .filter(|s| s.verify_key(&cert.primary_key).is_ok())
            .cloned()
            .collect();
        cert.details.revocation_signatures.extend(revocations);

        for subkey in &mut cert.public_subkeys {
            let fingerprint = subkey.key.fingerprint();
            let revocations = other
                .iter()
                .flat_map(|o| &o.public_subkeys)
                .filter(|o| o.key.fingerprint() == fingerprint)
                .flat_map(|o| &o.signatures)
                .filter(|s| {
                    s.typ() == Some(SignatureType::SubkeyRevocation)
                        && s.verify_subkey_binding(&cert.primary_key, &subkey.key)
                            .is_ok()
                });
            subkey.signatures.extend(revocations.cloned());
        }
    }
}

/// Since when signatures by a key aren't trusted, as its revocations say, if
/// they don't. A key revoked as superseded or retired made the signatures
/// before that (RFC 9580 section 5.2.3.31), but one revoked otherwise, or
/// without a reason, may have been compromised: then it is the epoch.
fn revoked_since<'a>(revocations: impl IntoIterator<Item = &'a Signature>) -> Option<Timestamp> {
    revocations
        .into_iter()
        .map(|revocation| match revocation.revocation_reason_code() {
            Some(RevocationCode::KeySuperseded | RevocationCode::KeyRetired) => {
                revocation.created().unwrap_or_default()
            }
            _ => Timestamp::default(),
        })
        .min()
}

/// When `signature` was made. `check_signature` made sure it says.
fn made(signature: &Signature) -> Timestamp {
    signature.created().unwrap_or_default()
}

/// Whether `cert` is revoked for every signature, not just for those made
/// after it was superseded or retired.
fn is_revoked(cert: &SignedPublicKey) -> bool {
    revoked_since(&cert.details.revocation_signatures) == Some(Timestamp::default())
}

/// The primary key and the subkeys that weren't revoked at `made`, when a
/// signature was made.
fn signing_keys(cert: &SignedPublicKey, made: Timestamp) -> impl Iterator<Item = &dyn Key> {
    let trusted = move |revoked_since: Option<Timestamp>| revoked_since.is_none_or(|t| made < t);
    let primary = trusted(revoked_since(&cert.details.revocation_signatures));
    let subkeys = cert.public_subkeys.iter().filter(move |subkey| {
        let revocations = subkey
            .signatures
            .iter()
            .filter(|s| s.typ() == Some(SignatureType::SubkeyRevocation));
        primary && trusted(revoked_since(revocations))
    });
    let primary = primary.then_some(cert as &dyn Key);
    primary.into_iter().chain(subkeys.map(|k| k as &dyn Key))
}

trait Key: KeyDetails + VerifyingKey {}
impl<K: KeyDetails + VerifyingKey> Key for K {}

/// Whether `key` could have made `signature`: the algorithms and versions
/// (v6 or not) match, and so does the issuer named in it, if any. RSA and DSA
/// keys under 2048 bits are never trusted.
fn may_be_made_by(signature: &Signature, key: &dyn Key) -> bool {
    match key.public_params() {
        PublicParams::RSA(params) if params.key.n().bits() < 2048 => return false,
        PublicParams::DSA(params) if params.key.components().p().bits() < 2048 => return false,
        _ => {}
    }
    let fingerprints = signature.issuer_fingerprint();
    let key_ids = signature.issuer_key_id();
    signature.config().is_some_and(|c| {
        c.pub_alg == key.algorithm()
            && (c.version() == SignatureVersion::V6) == (key.version() == KeyVersion::V6)
    }) && if !fingerprints.is_empty() {
        fingerprints.contains(&&key.fingerprint())
    } else if !key_ids.is_empty() {
        key_ids.contains(&&key.legacy_key_id())
    } else {
        true
    }
}

/// What `key` is, if it is an Ed25519, P-256, secp256k1 or under 3072-bit RSA
/// or DSA key: such keys are accepted with a warning.
fn weak_key(key: &dyn Key) -> Option<String> {
    match key.public_params() {
        PublicParams::RSA(params) => {
            let bits = params.key.n().bits();
            (bits < 3072).then(|| format!("a {bits}-bit RSA"))
        }
        PublicParams::DSA(params) => {
            let bits = params.key.components().p().bits();
            (bits < 3072).then(|| format!("a {bits}-bit DSA"))
        }
        PublicParams::ECDSA(EcdsaPublicParams::P256 { .. }) => Some("a P-256".into()),
        PublicParams::ECDSA(EcdsaPublicParams::Secp256k1 { .. }) => Some("a secp256k1".into()),
        PublicParams::EdDSALegacy(_) | PublicParams::Ed25519(_) => Some("an Ed25519".into()),
        _ => None,
    }
}

/// How many armored blocks `data` has. rPGP only reads the first one.
fn armored_blocks(data: &[u8]) -> usize {
    data.split(|&b| b == b'\n')
        .filter(|line| line.trim_ascii_start().starts_with(b"-----BEGIN "))
        .count()
}

/// The certificates in `pubkey`, which must be exactly one armored block.
pub(super) fn parse_certs(pubkey: &str) -> Result<Vec<SignedPublicKey>, String> {
    let blocks = armored_blocks(pubkey.as_bytes());
    if blocks != 1 {
        return Err(format!("expected one armored block, found {blocks}"));
    }
    let certs = SignedPublicKey::from_string_many(pubkey)
        .and_then(|(certs, _)| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|err| err.to_string())?;
    if certs.is_empty() {
        return Err("no certificate in it".into());
    }
    Ok(certs)
}

/// The first [`MAX_SIGNATURES`] signatures in `data`, binary or one
/// armored block.
fn parse_signatures(data: &[u8]) -> Result<Vec<Signature>, String> {
    let blocks = armored_blocks(data);
    if blocks > 1 {
        return Err(format!("expected one armored block, found {blocks}"));
    }
    DetachedSignature::from_reader_many_buf(data)
        .and_then(|(signatures, _)| {
            signatures
                .take(MAX_SIGNATURES)
                .map(|s| s.map(|s| s.signature))
                .collect()
        })
        .map_err(|err| err.to_string())
}

/// Hashes the package once per signature that one of the keys could have
/// made. Unlike a minisign or SSH signature, an OpenPGP one names its own
/// hash algorithm, and a v6 one hashes a random salt before the data, so a
/// signature file with several signatures needs several hashers. After the
/// data, each hasher also takes the signature's own fields (see
/// [`finish_hash`]), and only then is the signature checked against the key.
struct OpenPgpDataVerifier<'a> {
    verifier: &'a OpenPgpVerifier,
    /// One per signature, taken by `validate`. `DataVerifier` must be `Sync`
    /// and the hashers aren't, hence the mutexes, which are never contended.
    hashers: Vec<Mutex<Hasher>>,
}

impl DataVerifier for OpenPgpDataVerifier<'_> {
    fn update(&mut self, data: &Bytes) {
        for hasher in &mut self.hashers {
            hasher.get_mut().unwrap().update(data);
        }
    }

    fn validate(&mut self) -> bool {
        let hashers = std::mem::take(&mut self.hashers);
        let OpenPgpVerifier {
            certs,
            signatures,
            verified,
        } = self.verifier;
        for (signature, hasher) in signatures.iter().zip(hashers) {
            let (Some(config), Some(bytes)) = (signature.config(), signature.signature()) else {
                continue;
            };
            let Some(hash) = finish_hash(signature, hasher.into_inner().unwrap()) else {
                continue;
            };
            let signed_by = certs.iter().enumerate().find_map(|(i, cert)| {
                signing_keys(cert, made(signature))
                    .find(|k| {
                        may_be_made_by(signature, *k)
                            && k.verify(config.hash_alg, &hash, bytes).is_ok()
                    })
                    .map(|k| (i, k))
            });
            if let Some((cert, key)) = signed_by {
                let weak_key =
                    weak_key(key).map(|weak| format!("{weak} key {:X}", key.fingerprint()));
                let _ = verified.set(Verified { cert, weak_key });
                return true;
            }
        }

        error!("OpenPGP signature does not match the package");
        false
    }
}

/// Finish hashing the data as [`Signature::verify`] does, and check the
/// hash against the two bytes of it in the signature.
fn finish_hash(signature: &Signature, mut hasher: Hasher) -> Option<Box<[u8]>> {
    let config = signature.config()?;
    let len = config.hash_signature_data(&mut hasher).ok()?;
    hasher.update(&config.trailer(len).ok()?);
    let hash = hasher.finalize();
    hash.starts_with(&signature.signed_hash_value()?)
        .then_some(hash)
}

/// The certificates in `pubkey` whose keys could have made one of the
/// signatures in `signature`, none if either is invalid.
pub(super) fn signers(pubkey: &str, signature: &[u8]) -> Vec<SignedPublicKey> {
    let (Ok(certs), Ok(signatures)) = (parse_certs(pubkey), parse_signatures(signature)) else {
        return Vec::new();
    };
    certs
        .into_iter()
        .filter(|cert| {
            signatures.iter().any(|signature| {
                signing_keys(cert, made(signature)).any(|key| may_be_made_by(signature, key))
            })
        })
        .collect()
}

pub(super) mod published;

#[cfg(test)]
mod tests;
