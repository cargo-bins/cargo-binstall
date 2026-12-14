//! Detached [OpenPGP] signatures, as made by `gpg --detach-sign`, verified
//! with [rPGP](https://github.com/rpgp/rpgp).
//!
//! The public keys come from the crate's own `Cargo.toml`, so every key and
//! subkey in it is trusted as is, unless it carries a revocation signature:
//! binding signatures are not checked. A key must not have expired when the
//! signature was made, nor when the package was uploaded; a signature must
//! not have expired when the package was uploaded, or now if its server
//! doesn't say when that was. Only binary-document signatures over SHA-256 or
//! stronger are accepted.
//!
//! [OpenPGP]: https://www.rfc-editor.org/rfc/rfc9580

use std::{
    borrow::Cow,
    fmt,
    io::Read,
    time::{Duration, SystemTime},
};

use binstalk_downloader::download::DataVerifier;
use bytes::Bytes;
use httpdate::HttpDate;
use itertools::Itertools;
use pgp::{
    armor::Dearmor,
    composed::{Deserializable, DetachedSignature, SignedPublicKey, SignedPublicSubKey},
    packet::{Signature, SignatureType, SignatureVersion, SignatureVersionSpecific, SubpacketType},
    ser::Serialize,
    types::{
        EcdsaPublicParams, KeyDetails, KeyVersion, PublicParams, RsaPublicParams, Timestamp,
        VerifyingKey,
    },
};
use tracing::{debug, trace, warn};

use super::{Verified, weak_key::WeakKey};
use crate::FetchError;

type Hasher = Box<dyn digest::DynDigest + Send>;

/// Most signatures read from a signature file: each one may be hashed over
/// the whole package.
const MAX_SIGNATURES: usize = 16;

pub struct OpenPgpVerifier {
    /// The certificates in the package's `pubkey` that aren't revoked.
    certs: Vec<SignedPublicKey>,
    signatures: Vec<Signature>,
    /// When the crate version was published, see [`Self::set_pubtime`].
    published: Option<SystemTime>,
}

impl OpenPgpVerifier {
    pub fn new(pubkey: &str, signature: &[u8]) -> Result<Self, FetchError> {
        trace!(key=?pubkey, "parsing OpenPGP public key");
        let mut certs = parse_certs(pubkey).map_err(|err| {
            FetchError::invalid_signature(format_args!("Package public key is invalid: {err}"))
        })?;
        // `pubkey` is trusted, so a revocation in it is enough. Revoked
        // subkeys are skipped by `signing_keys`.
        certs.retain(|cert| {
            let revoked = !cert.details.revocation_signatures.is_empty();
            if revoked {
                warn!("Package public key {:X} is revoked", cert.fingerprint());
            }
            !revoked
        });
        if certs.is_empty() {
            return Err(FetchError::invalid_signature(
                "All of the package's public keys are revoked",
            ));
        }

        trace!(?signature, "parsing OpenPGP signature");
        let signatures = parse_signatures(signature).map_err(|err| {
            FetchError::invalid_signature(format_args!("Signature file is invalid: {err}"))
        })?;

        let mut rejected = Vec::new();
        // Only keep the signatures one of the keys could have made, so that
        // nothing is hashed for the others.
        let signatures: Vec<_> = signatures
            .into_iter()
            .filter(|signature| match check_signature(signature) {
                Ok(()) => certs
                    .iter()
                    .flat_map(signing_keys)
                    .any(|k| may_be_made_by(signature, k)),
                Err(reason) => {
                    rejected.push(reason);
                    false
                }
            })
            .collect();
        if signatures.is_empty() {
            return Err(FetchError::invalid_signature(format_args!(
                "No usable signature by the package's public keys{}{}",
                if rejected.is_empty() { "" } else { ": " },
                rejected.iter().format("; ")
            )));
        }

        Ok(Self {
            certs,
            signatures,
            published: None,
        })
    }

    /// When the crate version was published, `pubtime` in the registry
    /// index (RFC 3339): expiry is checked then if the package's server
    /// doesn't say when the package was uploaded. Only signatures made
    /// before publishing are bounded by it, as with cargo-dist, which builds
    /// and uploads packages before it publishes the crate.
    pub fn set_pubtime(&mut self, pubtime: &str) {
        self.published = pubtime
            .parse::<jiff::Timestamp>()
            .inspect_err(|err| debug!("Invalid publish time {pubtime:?}: {err}"))
            .ok()
            .and_then(|pubtime| SystemTime::try_from(pubtime).ok());
    }

    pub fn data_verifier(&self) -> OpenPgpDataVerifier<'_> {
        OpenPgpDataVerifier {
            verifier: self,
            uploaded: None,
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
                    hasher
                })
                .collect(),
        }
    }
}

/// What to report about the certificate `cert` that verified a package with
/// `key`, its primary key or one of its subkeys.
fn verified(cert: &SignedPublicKey, key: &dyn Key) -> Verified {
    let fingerprint = cert.fingerprint();
    let info = match cert.details.users.first() {
        Some(user) => format!(
            "OpenPGP key {fingerprint:X} ({})",
            String::from_utf8_lossy(user.id.id())
        ),
        None => format!("OpenPGP key {fingerprint:X}"),
    };
    let weak_key = weak_key(key).map(|weak| {
        weak.warning(
            format_args!("{:X}", key.fingerprint()),
            "a P-384, P-521, Ed448 or post-quantum",
        )
    });
    Verified { info, weak_key }
}

/// Reject signatures that aren't binary-document ones over SHA-256 or
/// stronger, or that have no creation time. Expiry is checked by
/// [`OpenPgpDataVerifier::finish`], once it knows when the package was
/// uploaded.
fn check_signature(signature: &Signature) -> Result<(), String> {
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
    signature
        .created()
        .ok_or("signature has no creation time")?;
    Ok(())
}

/// Whether something made at `created`, which expires `expires_after` later
/// (never if absent or zero), had expired at `at`.
fn expired(
    created: Timestamp,
    expires_after: Option<pgp::types::Duration>,
    at: SystemTime,
) -> bool {
    expires_after.is_some_and(|expires_after| {
        expires_after.as_secs() != 0
            && SystemTime::from(created) + Duration::from(expires_after) < at
    })
}

/// Whether `signature` had expired at `at`, as its own Signature Expiration
/// Time says: unlike key expiry, the signer sets it per signature.
fn signature_expired(signature: &Signature, at: SystemTime) -> bool {
    signature
        .created()
        .is_some_and(|created| expired(created, signature.signature_expiration_time(), at))
}

/// Whether the key made at `created` had expired at `at`, as the newest of
/// its self-signatures `signatures` says: as in GnuPG, the newest one
/// supersedes the others, so its owner can shorten or extend the expiry.
/// They are not checked, as `pubkey` is trusted.
fn key_expired<'a>(
    created: Timestamp,
    signatures: impl Iterator<Item = &'a Signature>,
    at: SystemTime,
) -> bool {
    let newest = signatures
        .filter_map(|signature| Some((signature.created()?, signature)))
        .max_by_key(|(created, _)| *created);
    newest.is_some_and(|(_, signature)| expired(created, signature.key_expiration_time(), at))
}

/// Whether `key`, the primary key of `cert` or one of its subkeys, had
/// expired at `at`, as the Key Expiration Time of their self-signatures
/// says: subkeys expire with their primary key. This is about the key, for
/// every signature it makes; [`signature_expired`] is about one signature.
fn signing_key_expired(cert: &SignedPublicKey, key: &dyn Key, at: SystemTime) -> bool {
    let fingerprint = cert.fingerprint();
    let key_id = cert.legacy_key_id();
    // Direct-key signatures and certifications of its user IDs, but not their
    // revocations, which say nothing about expiry.
    let self_signatures = cert
        .details
        .direct_signatures
        .iter()
        .chain(cert.details.users.iter().flat_map(|user| &user.signatures))
        .filter(|signature| {
            matches!(
                signature.typ(),
                Some(
                    SignatureType::Key
                        | SignatureType::CertGeneric
                        | SignatureType::CertPersona
                        | SignatureType::CertCasual
                        | SignatureType::CertPositive
                )
            ) && (signature.issuer_fingerprint().contains(&&fingerprint)
                || signature.issuer_key_id().contains(&&key_id))
        });
    if key_expired(cert.created_at(), self_signatures, at) {
        return true;
    }
    cert.public_subkeys
        .iter()
        .find(|subkey| subkey.key.fingerprint() == key.fingerprint())
        .is_some_and(|subkey| {
            let bindings = subkey
                .signatures
                .iter()
                .filter(|signature| signature.typ() == Some(SignatureType::SubkeyBinding));
            key_expired(subkey.key.created_at(), bindings, at)
        })
}

/// The primary key and the subkeys that aren't revoked.
fn signing_keys(cert: &SignedPublicKey) -> impl Iterator<Item = &dyn Key> {
    let subkeys = cert.public_subkeys.iter().filter(|k| !is_revoked(k));
    std::iter::once(cert as &dyn Key).chain(subkeys.map(|k| k as &dyn Key))
}

fn is_revoked(subkey: &SignedPublicSubKey) -> bool {
    subkey
        .signatures
        .iter()
        .any(|s| s.typ() == Some(SignatureType::SubkeyRevocation))
}

trait Key: KeyDetails + VerifyingKey {}
impl<K: KeyDetails + VerifyingKey> Key for K {}

/// Whether `key` could have made `signature`: the algorithms and versions
/// (v6 or not) match, and so does the issuer named in it, if any. RSA and DSA
/// keys under 2048 bits are never trusted.
fn may_be_made_by(signature: &Signature, key: &dyn Key) -> bool {
    match key.public_params() {
        PublicParams::RSA(params) if rsa_bits(params) < 2048 => return false,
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

/// Bit length of an RSA key's modulus, read from the MPI that starts the key's
/// OpenPGP encoding: rPGP only exposes it through its own `rsa` version. The
/// encoding is rebuilt from the parsed modulus, so the bit count is exact,
/// whatever the key file said.
fn rsa_bits(params: &RsaPublicParams) -> u16 {
    match params.to_bytes().as_deref() {
        Ok([hi, lo, ..]) => u16::from_be_bytes([*hi, *lo]),
        // Writing to a `Vec` cannot fail; 0 bits is never trusted anyway.
        _ => 0,
    }
}

/// What is weak about `key`, if anything: such keys are accepted with a
/// warning.
fn weak_key(key: &dyn Key) -> Option<WeakKey> {
    match key.public_params() {
        PublicParams::RSA(params) => WeakKey::rsa(rsa_bits(params).into()),
        PublicParams::DSA(params) => WeakKey::dsa(params.key.components().p().bits()),
        PublicParams::ECDSA(EcdsaPublicParams::P256 { .. }) => Some(WeakKey::P256),
        PublicParams::ECDSA(EcdsaPublicParams::Secp256k1 { .. }) => Some(WeakKey::Secp256k1),
        PublicParams::EdDSALegacy(_) | PublicParams::Ed25519(_) => Some(WeakKey::Ed25519),
        _ => None,
    }
}

/// How many armored blocks `data` has. rPGP only reads the first one.
fn armored_blocks(data: &[u8]) -> usize {
    data.split(|&b| b == b'\n')
        .filter(|line| line.trim_ascii_start().starts_with(b"-----BEGIN "))
        .count()
}

/// Dearmors `data`, which must be an armored block of a type that rPGP
/// would read a `T` from, as rPGP's own [`from_armor_many_buf_with_options`]
/// does.
///
/// rPGP's packet parser, [`PacketParser`], is generic over its reader. Given
/// armored data, rPGP parses packets from `BufReader<Dearmor<R>>`; given
/// binary data, from `R` itself. Reading armored keys and signatures with
/// rPGP therefore compiles the whole parser (every packet type, key and
/// signature) twice, which is about 134 KB of the release binary. Dearmoring
/// here and always handing rPGP a `&[u8]` compiles it once.
///
/// [`from_armor_many_buf_with_options`]: https://github.com/rpgp/rpgp/blob/v0.21.1/src/composed/shared.rs#L82-L118
/// [`PacketParser`]: https://github.com/rpgp/rpgp/blob/v0.21.1/src/composed/shared.rs#L123-L132
fn dearmor<T: Deserializable>(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut dearmor = Dearmor::new(data);
    dearmor.read_header().map_err(|err| err.to_string())?;
    let typ = dearmor.typ.ok_or("no armor block type")?;
    if !T::matches_block_type(typ) {
        return Err(format!("unexpected armor block type: {typ}"));
    }
    let mut binary = Vec::new();
    dearmor
        .read_to_end(&mut binary)
        .map_err(|err| err.to_string())?;
    Ok(binary)
}

/// The certificates in `pubkey`, which must be exactly one armored block.
fn parse_certs(pubkey: &str) -> Result<Vec<SignedPublicKey>, String> {
    let blocks = armored_blocks(pubkey.as_bytes());
    if blocks != 1 {
        return Err(format!("expected one armored block, found {blocks}"));
    }
    let data = dearmor::<SignedPublicKey>(pubkey.as_bytes())?;
    let certs = SignedPublicKey::from_bytes_many(&*data)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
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
    // Binary OpenPGP data starts with a byte that has its high bit set.
    let data = if data.first().is_some_and(|b| b & 0x80 != 0) {
        Cow::Borrowed(data)
    } else {
        Cow::Owned(dearmor::<DetachedSignature>(data)?)
    };
    DetachedSignature::from_bytes_many(&*data)
        .and_then(|signatures| {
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
pub struct OpenPgpDataVerifier<'a> {
    verifier: &'a OpenPgpVerifier,
    /// When the package was uploaded, if its server says.
    uploaded: Option<SystemTime>,
    /// One per signature.
    hashers: Vec<Hasher>,
}

impl DataVerifier for OpenPgpDataVerifier<'_> {
    fn last_modified(&mut self, time: SystemTime) {
        self.uploaded = Some(time);
    }

    fn update(&mut self, data: &Bytes) {
        for hasher in &mut self.hashers {
            hasher.update(data);
        }
    }
}

impl OpenPgpDataVerifier<'_> {
    pub fn finish(self) -> Result<Verified, FetchError> {
        let OpenPgpVerifier {
            certs,
            signatures,
            published,
        } = self.verifier;
        // Old releases stay installable once their signature or key expires:
        // expiry is checked when the package was uploaded, else when its
        // crate version was published.
        let uploaded = self
            .uploaded
            .map(|at| (at, "when the package was uploaded", "Last-Modified"))
            .or_else(|| {
                published.map(|at| (at, "when the crate version was published", "pubtime"))
            });
        let time = |at, what: &'static str, source: &'static str| {
            fmt::from_fn(move |f| write!(f, "{what} ({source}: {})", HttpDate::from(at)))
        };
        let now = SystemTime::now();
        let mut rejected = Vec::new();
        for (signature, hasher) in signatures.iter().zip(self.hashers) {
            let (Some(config), Some(bytes)) = (signature.config(), signature.signature()) else {
                continue;
            };
            let Some(hash) = finish_hash(signature, hasher) else {
                continue;
            };
            let signed_by = certs.iter().find_map(|cert| {
                signing_keys(cert)
                    .find(|k| {
                        may_be_made_by(signature, *k)
                            && k.verify(config.hash_alg, &hash, bytes).is_ok()
                    })
                    .map(|k| (cert, k))
            });
            let Some((cert, key)) = signed_by else {
                continue;
            };
            let fingerprint = key.fingerprint();
            // The signer sets the creation time, but it only ever makes the
            // key expiry check stricter here.
            let made = SystemTime::from(signature.created().expect("checked in new()"));
            // Only a signature made before the upload (or publish) time is
            // bounded by it: otherwise it's as if there were none.
            let expired = match uploaded.filter(|(at, ..)| *at >= made) {
                Some((at, what, source)) if signature_expired(signature, at) => Some(format!(
                    "signature by {fingerprint:X} had expired {}",
                    time(at, what, source)
                )),
                Some((at, what, source)) => signing_key_expired(cert, key, at)
                    .then(|| format!("key {fingerprint:X} had expired {}", time(at, what, source))),
                None if signature_expired(signature, now) => {
                    Some(format!("signature by {fingerprint:X} has expired"))
                }
                None => signing_key_expired(cert, key, made).then(|| {
                    format!(
                        "key {fingerprint:X} had expired when the signature was made ({})",
                        HttpDate::from(made)
                    )
                }),
            };
            if let Some(expired) = expired {
                rejected.push(expired);
                continue;
            }
            return Ok(verified(cert, key));
        }

        Err(if rejected.is_empty() {
            FetchError::invalid_signature("OpenPGP signature does not match the package")
        } else {
            FetchError::invalid_signature(format_args!(
                "OpenPGP signature is not accepted: {}",
                rejected.iter().format("; ")
            ))
        })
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

#[cfg(test)]
mod tests;
