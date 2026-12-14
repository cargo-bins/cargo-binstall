//! Detached [OpenPGP] signatures, as made by `gpg --detach-sign`, read by
//! [`packet`] and verified by [`key`].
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
    fmt,
    time::{Duration, SystemTime},
};

use aws_lc_rs::digest;
use binstalk_downloader::download::DataVerifier;
use bytes::Bytes;
use httpdate::HttpDate;
use itertools::Itertools;
use tracing::{debug, trace, warn};

use super::{Verified, weak_key::WeakKey};
use crate::FetchError;

mod key;
mod packet;

use packet::{Cert, PublicKey, Signature, hex, signature_type, subpacket};

/// Most signatures read from a signature file: each one may be hashed over
/// the whole package.
const MAX_SIGNATURES: usize = 16;

pub struct OpenPgpVerifier {
    /// The certificates in the package's `pubkey` that aren't revoked.
    certs: Vec<Cert>,
    signatures: Vec<Signature>,
    /// When the crate version was published, see [`Self::set_pubtime`].
    published: Option<SystemTime>,
}

impl OpenPgpVerifier {
    pub fn new(pubkey: &str, signature: &[u8]) -> Result<Self, FetchError> {
        trace!(key=?pubkey, "parsing OpenPGP public key");
        let (mut certs, left_out) = parse_certs(pubkey).map_err(|err| {
            FetchError::invalid_signature(format_args!("Package public key is invalid: {err}"))
        })?;
        // `pubkey` is trusted, so a revocation in it is enough. Revoked
        // subkeys are skipped by `signing_keys`.
        certs.retain(|cert| {
            if cert.revoked {
                warn!(
                    "Package public key {} is revoked",
                    hex(&cert.primary.fingerprint)
                );
            }
            !cert.revoked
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

        let mut rejected: Vec<_> = left_out
            .into_iter()
            .map(|reason| format!("left out {reason}"))
            .collect();
        // Only keep the signatures one of the keys could have made, so that
        // nothing is hashed for the others.
        let signatures: Vec<_> = signatures
            .into_iter()
            .filter_map(
                |signature| match signature.and_then(|s| check_signature(&s).map(|()| s)) {
                    Ok(signature) => {
                        let mut reason = None;
                        for key in certs.iter().flat_map(signing_keys) {
                            match check_key(&signature, key) {
                                Ok(()) => return Some(signature),
                                Err(why) => reason = reason.or(why),
                            }
                        }
                        // Say why a key it may be by can't have made it.
                        rejected.extend(reason);
                        None
                    }
                    Err(reason) => {
                        rejected.push(reason);
                        None
                    }
                },
            )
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
                    let hash = signature.hash.expect("checked in new()");
                    let mut hasher = digest::Context::new(hash.digest_algorithm());
                    // v6 signatures hash their salt first.
                    hasher.update(&signature.salt);
                    hasher
                })
                .collect(),
        }
    }
}

/// What to report about the certificate `cert` that verified a package with
/// `key`, its primary key or one of its subkeys.
fn verified(cert: &Cert, key: &PublicKey) -> Verified {
    let fingerprint = hex(&cert.primary.fingerprint);
    let info = match cert.users.first() {
        Some(user) => format!(
            "OpenPGP key {fingerprint} ({})",
            String::from_utf8_lossy(&user.id)
        ),
        None => format!("OpenPGP key {fingerprint}"),
    };
    let weak_key = weak_key(key).map(|weak| {
        weak.warning(
            hex(&key.fingerprint),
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
    if signature.typ != signature_type::BINARY {
        return Err(match signature.typ {
            signature_type::TEXT => "text document signatures are not supported".into(),
            typ => format!("signature type {typ:#04x} is not a binary document signature"),
        });
    }
    if let Err(id) = signature.hash {
        return Err(format!("{} is not accepted as hash", packet::hash_name(id)));
    }
    if let Some(subpacket) = signature
        .hashed_subpackets()
        // Only these are read: a critical subpacket that isn't must not be
        // ignored.
        .find(|p| {
            p.critical
                && !matches!(
                    p.typ,
                    subpacket::CREATION_TIME
                        | subpacket::EXPIRATION_TIME
                        | subpacket::ISSUER_KEY_ID
                        | subpacket::ISSUER_FINGERPRINT
                )
        })
    {
        return Err(format!(
            "critical {} subpacket is not supported",
            packet::subpacket_name(subpacket.typ)
        ));
    }
    // RFC 9580 requires it, and expiry is relative to it.
    signature
        .created()
        .ok_or("signature has no creation time")?;
    Ok(())
}

fn system_time(secs: u32) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs.into())
}

/// Whether something made at `created`, which expires `expires_after`
/// seconds later (never if absent or zero), had expired at `at`.
fn expired(created: u32, expires_after: Option<u32>, at: SystemTime) -> bool {
    expires_after.is_some_and(|expires_after| {
        expires_after != 0 && system_time(created) + Duration::from_secs(expires_after.into()) < at
    })
}

/// Whether `signature` had expired at `at`, as its own Signature Expiration
/// Time says: unlike key expiry, the signer sets it per signature.
fn signature_expired(signature: &Signature, at: SystemTime) -> bool {
    signature
        .created()
        .is_some_and(|created| expired(created, signature.expires_after(), at))
}

/// Whether the key made at `created` had expired at `at`, as the newest of
/// its self-signatures `signatures` says: as in GnuPG, the newest one
/// supersedes the others, so its owner can shorten or extend the expiry.
/// They are not checked, as `pubkey` is trusted.
fn key_expired<'a>(
    created: u32,
    signatures: impl Iterator<Item = &'a Signature>,
    at: SystemTime,
) -> bool {
    let newest = signatures
        .filter_map(|signature| Some((signature.created()?, signature)))
        .max_by_key(|(created, _)| *created);
    newest.is_some_and(|(_, signature)| expired(created, signature.key_expires_after(), at))
}

/// Whether `key`, the primary key of `cert` or one of its subkeys, had
/// expired at `at`, as the Key Expiration Time of their self-signatures
/// says: subkeys expire with their primary key. This is about the key, for
/// every signature it makes; [`signature_expired`] is about one signature.
fn signing_key_expired(cert: &Cert, key: &PublicKey, at: SystemTime) -> bool {
    let primary = &cert.primary;
    // Direct-key signatures and certifications of its user IDs, but not their
    // revocations, which say nothing about expiry.
    let self_signatures = cert
        .signatures
        .iter()
        .filter(|signature| signature.typ == signature_type::DIRECT_KEY)
        .chain(cert.users.iter().flat_map(|user| {
            user.signatures.iter().filter(|signature| {
                (signature_type::CERT_GENERIC..=signature_type::CERT_POSITIVE)
                    .contains(&signature.typ)
            })
        }))
        .filter(|signature| signature.names_issuer(primary));
    if key_expired(primary.created, self_signatures, at) {
        return true;
    }
    cert.subkeys
        .iter()
        .find(|subkey| subkey.key.fingerprint == key.fingerprint)
        .is_some_and(|subkey| {
            let bindings = subkey
                .signatures
                .iter()
                .filter(|signature| signature.typ == signature_type::SUBKEY_BINDING);
            key_expired(subkey.key.created, bindings, at)
        })
}

/// The primary key and the subkeys that aren't revoked.
fn signing_keys(cert: &Cert) -> impl Iterator<Item = &PublicKey> {
    let subkeys = cert.subkeys.iter().filter(|subkey| !subkey.revoked);
    std::iter::once(&cert.primary).chain(subkeys.map(|subkey| &subkey.key))
}

/// Checks that `key` could have made `signature`, which
/// [`check_signature`] accepted: the algorithms and versions (v6 or not)
/// match, the key can verify its hash, and the issuer named in it, if any,
/// is the key. RSA and DSA keys must have 2048 to 8192 bits (aws-lc's RSA
/// limits). The error says why, if the signature may be by `key`.
fn check_key(signature: &Signature, key: &PublicKey) -> Result<(), Option<String>> {
    if signature.key_algorithm != key.algorithm || !signature.may_be_issued_by(key) {
        return Err(None);
    }
    let hash = signature.hash.expect("checked by check_signature");
    let fingerprint = fmt::from_fn(|f| f.write_str(&hex(&key.fingerprint)));
    Err(Some(if !key.material.is_supported() {
        format!("the algorithm of key {fingerprint} is not supported")
    } else if let Some(bits) = key.material.bits()
        && !(2048..=8192).contains(&bits)
    {
        format!("key {fingerprint} has {bits} bits, only 2048 to 8192 are supported")
    } else if (signature.version == 6) != (key.version == 6) {
        format!(
            "a v{} signature can't be made by v{} key {fingerprint}",
            signature.version, key.version
        )
    } else if !key.material.accepts(hash) {
        format!(
            "{} signatures by key {fingerprint} are not supported",
            hash.name()
        )
    } else {
        return Ok(());
    }))
}

/// What is weak about `key`, if anything: such keys are accepted with a
/// warning.
fn weak_key(key: &PublicKey) -> Option<WeakKey> {
    key.material.weak()
}

/// The certificates in `pubkey`, which must be exactly one armored block.
/// Also returns why any certificates or subkeys in it were left out.
fn parse_certs(pubkey: &str) -> Result<(Vec<Cert>, Vec<String>), String> {
    let blocks = packet::armored_blocks(pubkey.as_bytes());
    if blocks != 1 {
        return Err(format!("expected one armored block, found {blocks}"));
    }
    let data = packet::dearmor(
        pubkey.as_bytes(),
        &["PGP PUBLIC KEY BLOCK", "PGP ARMORED FILE"],
    )?;
    let (certs, left_out) = Cert::parse_many(&data)?;
    if certs.is_empty() {
        return Err("no certificate in it".into());
    }
    Ok((certs, left_out))
}

/// The first [`MAX_SIGNATURES`] signatures in `data`, binary or one
/// armored block, each as is or why it can't be read.
fn parse_signatures(data: &[u8]) -> Result<Vec<Result<Signature, String>>, String> {
    let blocks = packet::armored_blocks(data);
    if blocks > 1 {
        return Err(format!("expected one armored block, found {blocks}"));
    }
    // Binary OpenPGP data starts with a byte that has its high bit set.
    if data.first().is_some_and(|b| b & 0x80 != 0) {
        packet::parse_signatures(data, MAX_SIGNATURES)
    } else {
        packet::parse_signatures(&packet::dearmor(data, &["PGP SIGNATURE"])?, MAX_SIGNATURES)
    }
}

/// Hashes the package once per signature that one of the keys could have
/// made. Unlike a minisign or SSH signature, an OpenPGP one names its own
/// hash algorithm, and a v6 one hashes a random salt before the data, so a
/// signature file with several signatures needs several hashers. After the
/// data, each hasher also takes the signature's own fields (see
/// [`Signature::finish_hash`]), and only then is the signature checked against the key.
pub struct OpenPgpDataVerifier<'a> {
    verifier: &'a OpenPgpVerifier,
    /// When the package was uploaded, if its server says.
    uploaded: Option<SystemTime>,
    /// One per signature.
    hashers: Vec<digest::Context>,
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
            let Some(digest) = signature.finish_hash(hasher) else {
                continue;
            };
            let hash = signature.hash.expect("checked in new()");
            let signed_by = certs.iter().find_map(|cert| {
                signing_keys(cert)
                    .find(|k| {
                        check_key(signature, k).is_ok()
                            && k.material.verify(hash, &digest, &signature.material)
                    })
                    .map(|k| (cert, k))
            });
            let Some((cert, key)) = signed_by else {
                continue;
            };
            let fingerprint = hex(&key.fingerprint);
            // The signer sets the creation time, but it only ever makes the
            // key expiry check stricter here.
            let made = system_time(signature.created().expect("checked in new()"));
            // Only a signature made before the upload (or publish) time is
            // bounded by it: otherwise it's as if there were none.
            let expired = match uploaded.filter(|(at, ..)| *at >= made) {
                Some((at, what, source)) if signature_expired(signature, at) => Some(format!(
                    "signature by {fingerprint} had expired {}",
                    time(at, what, source)
                )),
                Some((at, what, source)) => signing_key_expired(cert, key, at)
                    .then(|| format!("key {fingerprint} had expired {}", time(at, what, source))),
                None if signature_expired(signature, now) => {
                    Some(format!("signature by {fingerprint} has expired"))
                }
                None => signing_key_expired(cert, key, made).then(|| {
                    format!(
                        "key {fingerprint} had expired when the signature was made ({})",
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

#[cfg(test)]
mod tests;
