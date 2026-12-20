//! Detached [OpenPGP] signatures, as made by `gpg --detach-sign`, verified
//! with [rPGP](https://github.com/rpgp/rpgp).
//!
//! The public keys come from the crate's own `Cargo.toml`, so every key and
//! subkey in it is trusted as is, unless it is revoked, there or, with
//! `--check-openpgp-revocations`, where its owner publishes it: binding
//! signatures are not checked. A key revoked as superseded or retired is only
//! untrusted for signatures made after that. A key must not have expired
//! when the signature was made, nor when the package was uploaded; a
//! signature must not have expired when the package was uploaded, or now if
//! its server doesn't say when that was. Only binary-document signatures over
//! SHA-256 or stronger are accepted.
//!
//! [OpenPGP]: https://www.rfc-editor.org/rfc/rfc9580

use std::{
    borrow::Cow,
    fmt,
    io::Read,
    time::{Duration, SystemTime},
};

use aws_lc_rs::signature::{self as aws, UnparsedPublicKey};
use binstalk_downloader::{download::DataVerifier, remote::Client};
use bytes::Bytes;
use httpdate::HttpDate;
use itertools::Itertools;
use pgp::{
    armor::Dearmor,
    composed::{Deserializable, DetachedSignature, SignedPublicKey},
    crypto::hash::HashAlgorithm,
    errors::Error,
    packet::{
        Packet, PacketParser, PublicKey, PublicSubkey, RevocationCode, Signature, SignatureType,
        SignatureVersion, SignatureVersionSpecific, SubpacketType, Trust, UserAttribute, UserId,
    },
    ser::Serialize,
    types::{
        EcdsaPublicParams, EddsaLegacyPublicParams, ExpirationDuration, KeyDetails, KeyVersion,
        Mpi, PublicParams, RsaPublicParams, SignatureBytes, Tag, Timestamp,
    },
};
use tracing::{debug, trace, warn};

use super::{Verified, weak_key::WeakKey};
use binstalk_types::errors::Result;

type Hasher = Box<dyn digest::DynDigest + Send>;

/// Most signatures read from a signature file: each one may be hashed over
/// the whole package.
const MAX_SIGNATURES: usize = 16;

pub struct OpenPgpVerifier {
    /// The certificates in the package's `pubkey` that aren't revoked for
    /// every signature.
    certs: Vec<SignedPublicKey>,
    signatures: Vec<Signature>,
    /// When the crate version was published, see [`Self::set_pubtime`].
    published: Option<SystemTime>,
}

impl OpenPgpVerifier {
    pub fn new(pubkey: &str, signature: &[u8]) -> Result<Self> {
        Self::with_revocations(pubkey, signature, &[])
    }

    /// [`Self::new`], with the revocations of the keys that could have made
    /// `signature` where their owners publish them, see [`published`].
    pub fn with_published_revocations(
        client: &Client,
        pubkey: &str,
        signature: &[u8],
    ) -> impl Future<Output = Result<Self>> {
        Self::with_lookup(pubkey, signature, async |signers| {
            published::published_keys(client, signers).await
        })
    }

    /// [`Self::with_revocations`], with the keys `lookup` finds for the
    /// certificates that could have made `signature`.
    async fn with_lookup(
        pubkey: &str,
        signature: &[u8],
        lookup: impl AsyncFnOnce(&[&SignedPublicKey]) -> Vec<SignedPublicKey>,
    ) -> Result<Self> {
        let signers = signers(pubkey, signature);
        let signers: Vec<_> = signers.iter().collect();
        let published_keys = lookup(&signers).await;
        Self::with_revocations(pubkey, signature, &published_keys)
    }

    /// The revocations in `published_keys`, the keys as their owners publish
    /// them, apply to the keys in `pubkey` too, if made by them.
    fn with_revocations(
        pubkey: &str,
        signature: &[u8],
        published_keys: &[SignedPublicKey],
    ) -> Result<Self> {
        trace!(key=?pubkey, "parsing OpenPGP public key");
        let mut certs = parse_certs(pubkey).map_err(|err| {
            crate::invalid_signature(&format_args!("Package public key is invalid: {err}"))
        })?;
        // `pubkey` is trusted, so a revocation in it is enough. Revoked
        // subkeys, and keys revoked as superseded or retired, are skipped by
        // `signing_keys`.
        certs.retain_mut(|cert| {
            if is_revoked(cert) {
                warn!("Package public key {:X} is revoked", cert.fingerprint());
                return false;
            }
            add_revocations(cert, published_keys);
            let revoked = is_revoked(cert);
            if revoked {
                warn!(
                    "Package public key {:X} is revoked where its owner publishes it",
                    cert.fingerprint()
                );
            }
            !revoked
        });
        if certs.is_empty() {
            return Err(crate::invalid_signature(
                &"All of the package's public keys are revoked",
            ));
        }

        trace!(?signature, "parsing OpenPGP signature");
        let signatures = parse_signatures(signature).map_err(|err| {
            crate::invalid_signature(&format_args!("Signature file is invalid: {err}"))
        })?;

        let mut rejected = Vec::new();
        // Only keep the signatures one of the keys could have made, so that
        // nothing is hashed for the others.
        let signatures: Vec<_> = signatures
            .into_iter()
            .filter(|signature| match check_signature(signature) {
                Ok(()) => {
                    let mut keys = certs
                        .iter()
                        .flat_map(|cert| signing_keys(cert, made(signature)))
                        .filter(|k| may_be_made_by(signature, *k))
                        .peekable();
                    let first = keys.peek().copied();
                    let hash = signature.hash_alg().unwrap_or_default();
                    let usable = keys.any(|k| verifiable(k, hash));
                    if let (false, Some(key)) = (usable, first) {
                        rejected.push(format!(
                            "{hash} signatures by key {:X} are not supported",
                            key.fingerprint()
                        ));
                    }
                    // Only a superseded or retired key would have made it.
                    let superseded = || {
                        certs
                            .iter()
                            .flat_map(|cert| signing_keys(cert, Timestamp::default()))
                            .any(|k| may_be_made_by(signature, k))
                    };
                    if first.is_none() && superseded() {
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
            return Err(crate::invalid_signature(&format_args!(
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
fn expired(created: Timestamp, expires_after: Option<ExpirationDuration>, at: SystemTime) -> bool {
    expires_after
        .and_then(ExpirationDuration::as_secs)
        .is_some_and(|secs| SystemTime::from(created) + Duration::from_secs(secs.into()) < at)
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

/// Copy the revocations of the key and subkeys in `other`, the keys as their
/// owners publish them, onto the same key and subkeys in `cert`, if they are
/// made by the key in `cert`. Nothing else is taken from `other`.
fn add_revocations(cert: &mut SignedPublicKey, other: &[SignedPublicKey]) {
    let fingerprint = cert.fingerprint();
    let primary_key = &cert.primary_key;
    let revocations = other
        .iter()
        .filter(|o| o.fingerprint() == fingerprint)
        .flat_map(|o| &o.details.revocation_signatures)
        .filter(|s| checked_revocation(s, primary_key, None));
    cert.details
        .revocation_signatures
        .extend(revocations.cloned());

    for subkey in &mut cert.public_subkeys {
        let fingerprint = subkey.key.fingerprint();
        let revocations = other
            .iter()
            .flat_map(|o| &o.public_subkeys)
            .filter(|o| o.key.fingerprint() == fingerprint)
            .flat_map(|o| &o.signatures)
            // `verify_revocation` checks the type too, but subkey bindings
            // aren't worth a warning.
            .filter(|s| {
                s.typ() == Some(SignatureType::SubkeyRevocation)
                    && checked_revocation(s, primary_key, Some(&subkey.key))
            });
        subkey.signatures.extend(revocations.cloned());
    }
}

/// [`verify_revocation`], warning about a revocation that doesn't verify: it
/// is ignored, but the key may have made it with an algorithm or hash that
/// can't be checked.
fn checked_revocation(
    revocation: &Signature,
    primary: &PublicKey,
    subkey: Option<&PublicSubkey>,
) -> bool {
    let verified = verify_revocation(revocation, primary, subkey);
    if !verified {
        let key = subkey.map_or_else(|| primary.fingerprint(), |subkey| subkey.fingerprint());
        let made_with = fmt::from_fn(|f| match revocation.config() {
            Some(config) => write!(f, " ({:?} over {:?})", config.pub_alg, config.hash_alg),
            None => Ok(()),
        });
        warn!(
            "Ignoring a revocation of OpenPGP key {key:X} where its owner publishes it{made_with}: \
             it can't be verified"
        );
    }
    verified
}

/// Whether `revocation` revokes `primary`, or its `subkey`, and was made by
/// `primary`, as rPGP's `Signature::verify_key` and `verify_subkey_binding`
/// check, but verified with [`verify`], so that LTO can still leave out
/// rPGP's crypto. Unlike package signatures, revocations by RSA and DSA keys
/// under 2048 bits, and over SHA-1, are accepted: a forged one could only
/// stop installs, and a weak key is the one most worth revoking. Hashes and
/// curves aws-lc has no verifier for (RSA with SHA-224 or SHA-3, some ECDSA
/// pairs) can't be checked. Unlike `verify_subkey_binding`, a
/// subkey revocation must name the primary key as its issuer, if it names
/// one.
fn verify_revocation(
    revocation: &Signature,
    primary: &PublicKey,
    subkey: Option<&PublicSubkey>,
) -> bool {
    let typ = match subkey {
        None => SignatureType::KeyRevocation,
        Some(_) => SignatureType::SubkeyRevocation,
    };
    let (Some(config), Some(bytes)) = (revocation.config(), revocation.signature()) else {
        return false;
    };
    if config.typ != typ || !issued_by(revocation, primary) {
        return false;
    }
    let Ok(mut hasher) = config.hash_alg.new_hasher() else {
        return false;
    };
    if let SignatureVersionSpecific::V6 { salt } = &config.version_specific {
        hasher.update(salt);
    }
    let hashed = hash_key(&mut hasher, primary)
        .and_then(|()| subkey.map_or(Some(()), |subkey| hash_key(&mut hasher, subkey)));
    hashed
        .and_then(|()| finish_hash(revocation, hasher))
        .and_then(|hash| verify(primary, config.hash_alg, &hash, bytes, true))
        .is_some()
}

/// Hash `key` as a signature over it does (RFC 9580 section 5.2.4).
fn hash_key(hasher: &mut Hasher, key: &(impl KeyDetails + Serialize)) -> Option<()> {
    let body = key.to_bytes().ok()?;
    if key.version() == KeyVersion::V6 {
        hasher.update(&[0x9b]);
        hasher.update(&u32::try_from(body.len()).ok()?.to_be_bytes());
    } else {
        hasher.update(&[0x99]);
        hasher.update(&u16::try_from(body.len()).ok()?.to_be_bytes());
    }
    hasher.update(&body);
    Some(())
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

/// Not `VerifyingKey`: [`verify`] does that, so that LTO can leave out the
/// crypto rPGP would verify with.
trait Key: KeyDetails {}
impl<K: KeyDetails> Key for K {}

/// Whether `key` could have made `signature`, see [`issued_by`]. RSA and
/// DSA keys under 2048 bits are never trusted.
fn may_be_made_by(signature: &Signature, key: &dyn Key) -> bool {
    match key.public_params() {
        PublicParams::RSA(params) if rsa_bits(params) < 2048 => return false,
        PublicParams::DSA(params) if params.key.components().p().bits() < 2048 => return false,
        _ => {}
    }
    issued_by(signature, key)
}

/// Whether `signature` may be by `key`, whatever its size: the algorithms
/// and versions (v6 or not) match, and so does the issuer named in it, if
/// any.
fn issued_by(signature: &Signature, key: &dyn Key) -> bool {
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

/// Whether [`verify`] can verify signatures by `key` made with `hash`:
/// aws-lc has no RSA with SHA-3, nor some ECDSA curve and hash pairs.
fn verifiable(key: &dyn Key, hash: HashAlgorithm) -> bool {
    match key.public_params() {
        PublicParams::RSA(_) => rsa_parameters(hash, false).is_some(),
        PublicParams::ECDSA(params) => ecdsa_algorithm(params, hash).is_some(),
        _ => true,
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
/// [`from_armor_many_buf_with_options`]: https://github.com/rpgp/rpgp/blob/v0.22.1/src/composed/shared.rs#L82-L120
/// [`PacketParser`]: https://github.com/rpgp/rpgp/blob/v0.22.1/src/composed/shared.rs#L123-L131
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
    let certs = SignedPublicKey::from_packets(packets(&data).peekable())
        .collect::<Result<Vec<_>, _>>()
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
    DetachedSignature::from_packets(packets(&data).peekable())
        .take(MAX_SIGNATURES)
        .map(|s| s.map(|s| s.signature))
        .collect::<Result<_, _>>()
        .map_err(|err| err.to_string())
}

/// rPGP's `from_bytes_many`, for only the packets a certificate or a
/// detached signature holds. rPGP's parses every packet type (secret keys,
/// encrypted data, ...), and as the input picks the type, LTO has to keep
/// them all.
fn packets(data: &[u8]) -> impl Iterator<Item = pgp::errors::Result<Packet>> + '_ {
    let mut parser = PacketParser::new(data);
    std::iter::from_fn(move || {
        loop {
            let mut body = match parser.next_ref()? {
                Ok(body) => body,
                Err(err) => return Some(Err(err)),
            };
            let header = body.packet_header();
            let packet = match header.tag() {
                Tag::PublicKey => {
                    Some(PublicKey::try_from_reader(header, &mut body).map(Into::into))
                }
                Tag::PublicSubkey => {
                    Some(PublicSubkey::try_from_reader(header, &mut body).map(Into::into))
                }
                Tag::UserId => Some(UserId::try_from_reader(header, &mut body).map(Into::into)),
                Tag::UserAttribute => {
                    Some(UserAttribute::try_from_reader(header, &mut body).map(Into::into))
                }
                Tag::Signature => {
                    Some(Signature::try_from_reader(header, &mut body).map(Into::into))
                }
                Tag::Trust => Some(Trust::try_from_reader(header, &mut body).map(Into::into)),
                // Which rPGP skips too.
                Tag::Marker
                | Tag::Padding
                | Tag::UnassignedNonCritical(_)
                | Tag::Experimental(_) => None,
                tag => Some(Err(format!("unexpected packet {tag:?}").into())),
            };
            let size = match std::io::copy(&mut body, &mut std::io::sink()) {
                Ok(size) => size,
                Err(err) => return Some(Err(err.into())),
            };
            match packet {
                None => {}
                Some(Ok(_)) if size > 0 => return Some(Err(Error::PacketTooLarge { size })),
                // The errors rPGP skips too.
                Some(Err(Error::Unsupported { .. } | Error::EllipticCurve { .. })) => {}
                Some(Err(Error::PacketParsing { ref source })) if source.is_incomplete() => {}
                Some(Err(Error::IO { ref source, .. }))
                    if source.kind() == std::io::ErrorKind::UnexpectedEof => {}
                Some(packet) => return Some(packet),
            }
        }
    })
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
    pub fn finish(self) -> Result<Verified> {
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
                signing_keys(cert, made(signature))
                    .find(|k| {
                        may_be_made_by(signature, *k)
                            && verify(*k, config.hash_alg, &hash, bytes, false).is_some()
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
            crate::invalid_signature(&"OpenPGP signature does not match the package")
        } else {
            crate::invalid_signature(&format_args!(
                "OpenPGP signature is not accepted: {}",
                rejected.iter().format("; ")
            ))
        })
    }
}

/// Whether `sig` by `key` verifies the `hash` digest `hashed`. RSA, ECDSA,
/// Ed25519 and ML-DSA-65 are verified with aws-lc, which binstall already
/// links, and the algorithms aws-lc lacks (DSA, Ed448, SLH-DSA) with rPGP's
/// function for each, so that the binary has one copy of the common
/// algorithms. For package signatures, `check_signature` already refused
/// hashes under 256 bits, which rPGP checks too, and `may_be_made_by` the
/// RSA and ECDSA ones aws-lc lacks. With `legacy`, for revocations, RSA keys
/// of 1024 bits and up and SHA-1 are verified too, see
/// [`verify_revocation`]. Keys are read from rPGP's own encoding of them, as
/// it writes them for fingerprints anyway.
fn verify(
    key: &dyn Key,
    hash: HashAlgorithm,
    hashed: &[u8],
    sig: &SignatureBytes,
    legacy: bool,
) -> Option<()> {
    use pgp::crypto;

    let mpis = <&[Mpi]>::try_from(sig).unwrap_or_default();
    let native = <&[u8]>::try_from(sig).unwrap_or_default();
    let digest = || {
        use aws_lc_rs::digest::{self, Digest};
        let algorithm = match hash {
            HashAlgorithm::Sha1 if legacy => &digest::SHA1_FOR_LEGACY_USE_ONLY,
            HashAlgorithm::Sha256 => &digest::SHA256,
            HashAlgorithm::Sha384 => &digest::SHA384,
            HashAlgorithm::Sha512 => &digest::SHA512,
            HashAlgorithm::Sha3_256 => &digest::SHA3_256,
            HashAlgorithm::Sha3_512 => &digest::SHA3_512,
            _ => return None,
        };
        Digest::import_less_safe(hashed, algorithm).ok()
    };
    let ok = match key.public_params() {
        PublicParams::RSA(params) => {
            let key = params.to_bytes().ok()?;
            let (n, e) = mpi(&key)?;
            let (e, _) = mpi(e)?;
            let [sig] = mpis else { return None };
            // OpenPGP allows signatures shorter than the modulus.
            let pad = n.len().checked_sub(sig.len())?;
            UnparsedPublicKey::new(rsa_parameters(hash, legacy)?, der_sequence(n, e)?)
                .verify_digest(&digest()?, &[&vec![0; pad][..], sig.as_ref()].concat())
                .is_ok()
        }
        PublicParams::ECDSA(params) => {
            // The curve OID, then the point as an MPI.
            let key = params.to_bytes().ok()?;
            let (&oid_len, key) = key.split_first()?;
            let (point, _) = mpi(key.get(usize::from(oid_len)..)?)?;
            let [r, s] = mpis else { return None };
            UnparsedPublicKey::new(ecdsa_algorithm(params, hash)?, point)
                .verify_digest(&digest()?, &der_sequence(r.as_ref(), s.as_ref())?)
                .is_ok()
        }
        PublicParams::Ed25519(params) => {
            UnparsedPublicKey::new(&aws::ED25519, params.key.as_bytes())
                .verify(hashed, native)
                .is_ok()
        }
        PublicParams::EdDSALegacy(EddsaLegacyPublicParams::Ed25519 { key }) => {
            // `r` and `s` as MPIs, so possibly shorter than 32 bytes each.
            let [r, s] = mpis else { return None };
            let pad = |int: &Mpi| {
                Some([&vec![0; 32usize.checked_sub(int.len())?][..], int.as_ref()].concat())
            };
            UnparsedPublicKey::new(&aws::ED25519, key.as_bytes())
                .verify(hashed, &[pad(r)?, pad(s)?].concat())
                .is_ok()
        }
        PublicParams::DSA(params) => {
            let [r, s] = mpis else { return None };
            crypto::dsa::verify(params, hashed, r.clone().into(), s.clone().into()).is_ok()
        }
        PublicParams::Ed448(params) => {
            crypto::ed448::verify(&params.key, hash, hashed, native).is_ok()
        }
        // Both halves sign the digest, as RFC 9980 section 5.2 says.
        PublicParams::MlDsa65Ed25519(params) => {
            let key = params.to_bytes().ok()?;
            let (ed_key, ml_key) = key.split_at_checked(32)?;
            let (ed_sig, ml_sig) = native.split_at_checked(64)?;
            UnparsedPublicKey::new(&aws::ED25519, ed_key)
                .verify(hashed, ed_sig)
                .is_ok()
                && UnparsedPublicKey::new(&aws::ML_DSA_65, ml_key)
                    .verify(hashed, ml_sig)
                    .is_ok()
        }
        PublicParams::MlDsa87Ed448(params) => {
            crypto::ml_dsa87_ed448::verify(&params.ed448, &params.ml_dsa, hash, hashed, native)
                .is_ok()
        }
        PublicParams::SlhDsaShake128s(params) => {
            crypto::slh_dsa_shake128s::verify(&params.key, hash, hashed, native).is_ok()
        }
        PublicParams::SlhDsaShake128f(params) => {
            crypto::slh_dsa_shake128f::verify(&params.key, hash, hashed, native).is_ok()
        }
        PublicParams::SlhDsaShake256s(params) => {
            crypto::slh_dsa_shake256s::verify(&params.key, hash, hashed, native).is_ok()
        }
        _ => false,
    };
    ok.then_some(())
}

/// The aws-lc RSA PKCS #1 v1.5 parameters for a `hash` digest, for keys of
/// 2048 to 8192 bits, or with `legacy` of 1024 to 8192 bits (aws-lc has no
/// SHA-224 ones, nor SHA-384 ones for 1024 bits).
fn rsa_parameters(hash: HashAlgorithm, legacy: bool) -> Option<&'static aws::RsaParameters> {
    Some(match (hash, legacy) {
        (HashAlgorithm::Sha1, true) => &aws::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY,
        (HashAlgorithm::Sha256, true) => &aws::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY,
        (HashAlgorithm::Sha512, true) => &aws::RSA_PKCS1_1024_8192_SHA512_FOR_LEGACY_USE_ONLY,
        (HashAlgorithm::Sha256, _) => &aws::RSA_PKCS1_2048_8192_SHA256,
        (HashAlgorithm::Sha384, _) => &aws::RSA_PKCS1_2048_8192_SHA384,
        (HashAlgorithm::Sha512, _) => &aws::RSA_PKCS1_2048_8192_SHA512,
        _ => return None,
    })
}

/// The aws-lc algorithm verifying ECDSA signatures by `params` over a `hash`
/// digest, for the pairs that both RFC 9580 (and rPGP) allow, a hash at
/// least as long as the curve and 512 bits for P-521, and aws-lc has.
fn ecdsa_algorithm(
    params: &EcdsaPublicParams,
    hash: HashAlgorithm,
) -> Option<&'static aws::EcdsaVerificationAlgorithm> {
    use EcdsaPublicParams::*;
    Some(match (params, hash) {
        (P256 { .. }, HashAlgorithm::Sha256) => &aws::ECDSA_P256_SHA256_ASN1,
        (P256 { .. }, HashAlgorithm::Sha384) => &aws::ECDSA_P256_SHA384_ASN1,
        (P256 { .. }, HashAlgorithm::Sha512) => &aws::ECDSA_P256_SHA512_ASN1,
        (P384 { .. }, HashAlgorithm::Sha384) => &aws::ECDSA_P384_SHA384_ASN1,
        (P384 { .. }, HashAlgorithm::Sha512) => &aws::ECDSA_P384_SHA512_ASN1,
        (P521 { .. }, HashAlgorithm::Sha512) => &aws::ECDSA_P521_SHA512_ASN1,
        (P521 { .. }, HashAlgorithm::Sha3_512) => &aws::ECDSA_P521_SHA3_512_ASN1,
        (Secp256k1 { .. }, HashAlgorithm::Sha256) => &aws::ECDSA_P256K1_SHA256_ASN1,
        (Secp256k1 { .. }, HashAlgorithm::Sha3_256) => &aws::ECDSA_P256K1_SHA3_256_ASN1,
        _ => return None,
    })
}

/// The first MPI in `data`, as rPGP writes it, and what follows it.
fn mpi(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (bits, rest) = data.split_first_chunk()?;
    rest.split_at_checked(usize::from(u16::from_be_bytes(*bits)).div_ceil(8))
}

/// The DER encoding of a SEQUENCE of the non-negative INTEGERs `a` and `b`
/// (big-endian): an RSA public key (n, e) or an ECDSA signature (r, s), as
/// aws-lc takes them.
fn der_sequence(a: &[u8], b: &[u8]) -> Option<Vec<u8>> {
    use der::{Encode, asn1::UintRef};
    [UintRef::new(a).ok()?, UintRef::new(b).ok()?].to_der().ok()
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
fn signers(pubkey: &str, signature: &[u8]) -> Vec<SignedPublicKey> {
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

mod published;

#[cfg(test)]
mod tests;
