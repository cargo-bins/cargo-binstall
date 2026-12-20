//! The keys and signatures are made with rPGP when the tests run.

use std::sync::LazyLock;

use pgp::{
    armor::{self, BlockType},
    composed::{
        ArmorOptions, DsaKeySize, KeyType, SecretKeyParamsBuilder, SignedSecretKey,
        SubkeyParamsBuilder,
    },
    crypto::{ecc_curve::ECCCurve, hash::HashAlgorithm},
    packet::{Notation, SignatureConfig, Subpacket, SubpacketData},
    ser::Serialize,
    types::{Fingerprint, KeyVersion, Password, SigningKey, Tag, Timestamp},
};
use rand::{SeedableRng, rngs::StdRng};

use super::*;

const MESSAGE: &[u8] = b"cargo-binstall OpenPGP test message\n";

/// A fixed seed per key, so that keys of the same type differ.
fn rng(name: &str) -> StdRng {
    let mut seed = [0; 32];
    for (i, b) in name.bytes().enumerate() {
        seed[i % 32] ^= b;
    }
    StdRng::from_seed(seed)
}

/// When the keys were made.
fn created() -> Timestamp {
    Timestamp::from_secs(1_700_000_000)
}

/// A key named `name`, with a signing subkey of `subkey` if any.
fn generate(
    name: &str,
    version: KeyVersion,
    key_type: KeyType,
    subkey: Option<KeyType>,
) -> SignedSecretKey {
    let mut params = SecretKeyParamsBuilder::default();
    params
        .version(version)
        .key_type(key_type)
        .created_at(created())
        .can_certify(true)
        .can_sign(true)
        .primary_user_id(format!("binstall-test-{name} <{name}@example.com>"));
    if let Some(key_type) = subkey {
        params.subkey(
            SubkeyParamsBuilder::default()
                .version(version)
                .key_type(key_type)
                .created_at(created())
                .can_sign(true)
                .build()
                .unwrap(),
        );
    }
    params.build().unwrap().generate(rng(name)).unwrap()
}

/// A key of `key_type`, which rPGP refuses to make keys of because it is
/// too weak: binding signatures aren't checked, so its user ID and its
/// self-signature come from an Ed25519 key.
fn generate_weak(name: &str, key_type: KeyType) -> SignedSecretKey {
    let mut secret = generate(name, KeyVersion::V4, KeyType::Ed25519Legacy, None);
    let (public, private) = key_type.generate(rng(name)).unwrap();
    let public =
        pgp::packet::PubKeyInner::new(KeyVersion::V4, key_type.to_alg(), created(), None, public)
            .and_then(pgp::packet::PublicKey::from_inner)
            .unwrap();
    secret.primary_key = pgp::packet::SecretKey::new(public, private).unwrap();
    secret
}

fn armored(cert: &SignedPublicKey) -> String {
    cert.to_armored_string(ArmorOptions::default()).unwrap()
}

/// A signature over `data` by `key`, with the subpackets GnuPG writes,
/// changed by `edit`.
///
/// Takes any key as `&dyn`, so it's only compiled once: rPGP implements
/// its key traits for `Box<&dyn SigningKey>`.
fn sign_with(
    key: &dyn SigningKey,
    data: &[u8],
    edit: impl FnOnce(&mut SignatureConfig),
) -> Vec<u8> {
    let key = Box::new(key);
    let mut config = SignatureConfig::from_key(rng(""), &key, SignatureType::Binary).unwrap();
    config.hashed_subpackets = subpackets(Timestamp::now(), key.fingerprint(), None);
    edit(&mut config);
    let signature = config.sign(&key, &Password::empty(), data).unwrap();
    DetachedSignature::new(signature).to_bytes().unwrap()
}

/// A signature of [`MESSAGE`] made at `at` by the signing subkey of
/// `secret` if it has one, else by its primary key.
fn sign_at(secret: &SignedSecretKey, at: Timestamp) -> Vec<u8> {
    let at = |c: &mut SignatureConfig| {
        c.hashed_subpackets[0] =
            Subpacket::regular(SubpacketData::SignatureCreationTime(at)).unwrap();
    };
    let key = secret
        .secret_subkeys
        .first()
        .map_or(&secret.primary_key as &dyn SigningKey, |subkey| &subkey.key);
    sign_with(key, MESSAGE, at)
}

/// A revocation signature of type `typ` by `key`.
fn revocation(key: &pgp::packet::SecretKey, typ: SignatureType) -> SignatureConfig {
    let mut config = SignatureConfig::from_key(rng(""), key, typ).unwrap();
    config.hashed_subpackets =
        vec![Subpacket::regular(SubpacketData::SignatureCreationTime(created())).unwrap()];
    config
}

/// A self-signature by `key` of type `typ`, made `later` seconds from now,
/// saying that the key expires `days` days after it was made, if any.
///
/// rPGP dates the self-signatures of the keys it makes now, so with `later`
/// at 1 or more this one is newer than those.
fn self_signature(
    key: &pgp::packet::SecretKey,
    typ: SignatureType,
    later: u32,
    days: Option<u32>,
) -> SignatureConfig {
    let mut config = SignatureConfig::from_key(rng(""), key, typ).unwrap();
    let made = Timestamp::from_secs(Timestamp::now().as_secs() + later);
    config.hashed_subpackets = subpackets(made, key.fingerprint(), days);
    config
}

/// The hashed subpackets GnuPG writes in a signature made at `made` by the
/// key `issuer`, and with `days`, that the key expires that many days after
/// it was made.
fn subpackets(made: Timestamp, issuer: Fingerprint, days: Option<u32>) -> Vec<Subpacket> {
    [
        SubpacketData::SignatureCreationTime(made),
        SubpacketData::IssuerFingerprint(issuer),
    ]
    .into_iter()
    .chain(days.map(|days| SubpacketData::KeyExpirationTime((DAY * days).try_into().unwrap())))
    .map(|data| Subpacket::regular(data).unwrap())
    .collect()
}

const DAY: Duration = Duration::from_hours(24);

/// A key, its certificate and a signature of [`MESSAGE`] by its signing
/// subkey if it has one, else by its primary key.
pub(super) struct Fixture {
    secret: SignedSecretKey,
    pub(super) key: String,
    sig: Vec<u8>,
}

impl Fixture {
    fn new(secret: SignedSecretKey) -> Self {
        Self::with_cert(secret.to_public_key(), secret)
    }

    /// With `cert` as its certificate, e.g. with a revocation added.
    fn with_cert(cert: SignedPublicKey, secret: SignedSecretKey) -> Self {
        Self::signed_at(cert, secret, Timestamp::now())
    }

    /// [`Fixture::with_cert`], with the signature made when the key was.
    fn signed_when_made(cert: SignedPublicKey, secret: SignedSecretKey) -> Self {
        Self::signed_at(cert, secret, created())
    }

    fn signed_at(cert: SignedPublicKey, secret: SignedSecretKey, at: Timestamp) -> Self {
        let sig = sign_at(&secret, at);
        Self {
            key: armored(&cert),
            secret,
            sig,
        }
    }

    /// A signature by the primary key, changed by `edit`.
    fn sign_with(&self, edit: impl FnOnce(&mut SignatureConfig)) -> Vec<u8> {
        sign_with(&self.secret.primary_key, MESSAGE, edit)
    }
}

pub(super) struct Fixtures {
    pub(super) ed25519: Fixture,
    rsa3072: Fixture,
    pub(super) nistp256: Fixture,
    nistp384: Fixture,
    nistp521: Fixture,
    secp256k1: Fixture,
    ed448: Fixture,
    ed448_v6: Fixture,
    /// Signed by its Ed25519 subkey; the primary key is a 2048-bit RSA one.
    subkey: Fixture,
    v6: Fixture,
    rsa1024: Fixture,
    dsa1024: Fixture,
    pub(super) revoked: Fixture,
    revoked_subkey: Fixture,
    /// Keys that expire a day after they were made, signed then: the primary
    /// key, the subkey, and the primary key of one signed by its subkey.
    expiring: Fixture,
    expiring_subkey: Fixture,
    expiring_primary: Fixture,
    /// A key whose expiry was put off from one day to ten.
    extended: Fixture,
    /// [`Fixtures::expiring`], whose user ID it then revoked.
    expiring_revoked_user: Fixture,
    /// Both the Ed25519 and the RSA-3072 certificates, in one armored block.
    two_certs: String,
}

pub(super) static FIXTURES: LazyLock<Fixtures> = LazyLock::new(|| {
    use KeyVersion::{V4, V6};

    let key = |name, key_type| Fixture::new(generate(name, V4, key_type, None));
    let ed25519 = key("ed25519", KeyType::Ed25519Legacy);
    let rsa3072 = key("rsa3072", KeyType::Rsa(3072));
    let two_certs = {
        let certs = vec![
            ed25519.secret.to_public_key(),
            rsa3072.secret.to_public_key(),
        ];
        let mut armored = Vec::new();
        armor::write(&certs, BlockType::PublicKey, &mut armored, None, true).unwrap();
        String::from_utf8(armored).unwrap()
    };

    let revoked = {
        let secret = generate("revoked", V4, KeyType::Ed25519Legacy, None);
        let mut cert = secret.to_public_key();
        let key = &secret.primary_key;
        let revocation = revocation(key, SignatureType::KeyRevocation)
            .sign_key(key, &Password::empty(), &cert.primary_key)
            .unwrap();
        cert.details.revocation_signatures.push(revocation);
        Fixture::with_cert(cert, secret)
    };
    let revoked_subkey = {
        let secret = generate(
            "revoked-subkey",
            V4,
            KeyType::Ed25519Legacy,
            Some(KeyType::Ed25519Legacy),
        );
        let mut cert = secret.to_public_key();
        let key = &secret.primary_key;
        let subkey = &mut cert.public_subkeys[0];
        let revocation = revocation(key, SignatureType::SubkeyRevocation)
            .sign_subkey_binding(key, &cert.primary_key, &Password::empty(), &subkey.key)
            .unwrap();
        subkey.signatures.push(revocation);
        Fixture::with_cert(cert, secret)
    };

    // A key with direct-key self-signatures saying it expires after each of
    // `days`, newest last, and a signing subkey if `subkey`.
    let expiring = |name, days: &[u32], subkey: bool| {
        let subkey = subkey.then_some(KeyType::Ed25519Legacy);
        let secret = generate(name, V4, KeyType::Ed25519Legacy, subkey);
        let mut cert = secret.to_public_key();
        let key = &secret.primary_key;
        for (later, days) in (1..).zip(days) {
            let signature = self_signature(key, SignatureType::Key, later, Some(*days))
                .sign_key(key, &Password::empty(), &cert.primary_key)
                .unwrap();
            cert.details.direct_signatures.push(signature);
        }
        (secret, cert)
    };
    let expiring_subkey = {
        let (secret, mut cert) = expiring("expiring-subkey", &[], true);
        let key = &secret.primary_key;
        let subkey = &mut cert.public_subkeys[0];
        let binding = self_signature(key, SignatureType::SubkeyBinding, 1, Some(1))
            .sign_subkey_binding(key, &cert.primary_key, &Password::empty(), &subkey.key)
            .unwrap();
        subkey.signatures.push(binding);
        Fixture::signed_when_made(cert, secret)
    };
    let expiring_revoked_user = {
        let (secret, mut cert) = expiring("expiring-revoked-user", &[1], false);
        let key = &secret.primary_key;
        let user = &mut cert.details.users[0];
        let revocation = self_signature(key, SignatureType::CertRevocation, 2, None)
            .sign_certification(
                key,
                &cert.primary_key,
                &Password::empty(),
                Tag::UserId,
                &user.id,
            )
            .unwrap();
        user.signatures.push(revocation);
        Fixture::signed_when_made(cert, secret)
    };
    let [expiring, expiring_primary, extended] = [
        ("expiring", &[1][..], false),
        ("expiring-primary", &[1], true),
        ("extended", &[1, 10], false),
    ]
    .map(|(name, days, subkey)| {
        let (secret, cert) = expiring(name, days, subkey);
        Fixture::signed_when_made(cert, secret)
    });

    Fixtures {
        ed25519,
        rsa3072,
        nistp256: key("nistp256", KeyType::ECDSA(ECCCurve::P256)),
        nistp384: key("nistp384", KeyType::ECDSA(ECCCurve::P384)),
        nistp521: key("nistp521", KeyType::ECDSA(ECCCurve::P521)),
        secp256k1: key("secp256k1", KeyType::ECDSA(ECCCurve::Secp256k1)),
        ed448: key("ed448", KeyType::Ed448),
        ed448_v6: Fixture::new(generate("ed448-v6", V6, KeyType::Ed448, None)),
        subkey: Fixture::new(generate(
            "subkey",
            V4,
            KeyType::Rsa(2048),
            Some(KeyType::Ed25519Legacy),
        )),
        v6: Fixture::new(generate("v6", V6, KeyType::Ed25519, None)),
        rsa1024: Fixture::new(generate_weak("rsa1024", KeyType::Rsa(1024))),
        dsa1024: key("dsa1024", KeyType::Dsa(DsaKeySize::B1024)),
        revoked,
        revoked_subkey,
        expiring,
        expiring_subkey,
        expiring_primary,
        extended,
        expiring_revoked_user,
        two_certs,
    }
});

fn verify(key: &str, signature: &[u8], message: &[u8]) -> Result<bool> {
    verify_uploaded(key, signature, message, None)
}

/// [`verify`], for a package uploaded at `uploaded`, if known.
fn verify_uploaded(
    key: &str,
    signature: &[u8],
    message: &[u8],
    uploaded: Option<SystemTime>,
) -> Result<bool> {
    verify_when(key, signature, message, uploaded, None)
}

/// [`verify_uploaded`], with the crate version published at `pubtime`.
fn verify_when(
    key: &str,
    signature: &[u8],
    message: &[u8],
    uploaded: Option<SystemTime>,
    pubtime: Option<&str>,
) -> Result<bool> {
    check(key, signature, message, uploaded, pubtime).map(|res| res.is_ok())
}

/// `Err` if the signature can't be used at all, `Ok(Err)` if it doesn't
/// verify `message`, uploaded at `uploaded` and published at `pubtime` if
/// known.
fn check(
    key: &str,
    signature: &[u8],
    message: &[u8],
    uploaded: Option<SystemTime>,
    pubtime: Option<&str>,
) -> Result<Result<Verified>> {
    let mut verifier = OpenPgpVerifier::new(key, signature)?;
    if let Some(pubtime) = pubtime {
        verifier.set_pubtime(pubtime);
    }
    let mut data_verifier = verifier.data_verifier();
    if let Some(uploaded) = uploaded {
        data_verifier.last_modified(uploaded);
    }
    // Feed in two chunks to exercise the streaming path.
    let (a, b) = message.split_at(message.len() / 2);
    data_verifier.update(&Bytes::copy_from_slice(a));
    data_verifier.update(&Bytes::copy_from_slice(b));
    Ok(data_verifier.finish())
}

/// What verified [`MESSAGE`] signed with `signature`.
fn verified_message(key: &str, signature: &[u8]) -> Verified {
    check(key, signature, MESSAGE, None, None).unwrap().unwrap()
}

/// A signature by the Ed25519 key, changed by `edit`.
fn ed25519_sig(edit: impl FnOnce(&mut SignatureConfig)) -> Vec<u8> {
    FIXTURES.ed25519.sign_with(edit)
}

fn valid() -> Vec<(&'static str, Vec<u8>)> {
    let f = &*FIXTURES;
    let notation = ed25519_sig(|c| {
        let notation = SubpacketData::Notation(Notation {
            readable: true,
            name: "test@example.com".into(),
            value: "value".into(),
        });
        c.hashed_subpackets
            .push(Subpacket::regular(notation).unwrap());
    });
    // Expires a day after it was made, or never (zero), as GnuPG writes it.
    let expiring = |expires: Duration| {
        ed25519_sig(|c| {
            c.hashed_subpackets.push(
                Subpacket::critical(SubpacketData::SignatureExpirationTime(
                    // Zero is `NoExpiration`, written as 0.
                    if expires.is_zero() {
                        ExpirationDuration::NoExpiration
                    } else {
                        expires.try_into().unwrap()
                    },
                ))
                .unwrap(),
            )
        })
    };
    vec![
        (&f.ed25519.key, f.ed25519.sig.clone()),
        (
            &f.ed25519.key,
            DetachedSignature::from_bytes(&*f.ed25519.sig)
                .unwrap()
                .to_armored_bytes(ArmorOptions::default())
                .unwrap(),
        ),
        (&f.rsa3072.key, f.rsa3072.sig.clone()),
        (&f.nistp256.key, f.nistp256.sig.clone()),
        (
            &f.nistp256.key,
            f.nistp256.sign_with(|c| c.hash_alg = HashAlgorithm::Sha512),
        ),
        (&f.nistp384.key, f.nistp384.sig.clone()),
        (&f.nistp521.key, f.nistp521.sig.clone()),
        (&f.secp256k1.key, f.secp256k1.sig.clone()),
        (&f.ed448.key, f.ed448.sig.clone()),
        (&f.ed448_v6.key, f.ed448_v6.sig.clone()),
        (&f.subkey.key, f.subkey.sig.clone()),
        // Signed by the RSA-2048 primary key: the smallest accepted RSA size.
        (&f.subkey.key, f.subkey.sign_with(|_| {})),
        (&f.v6.key, f.v6.sig.clone()),
        // Two signatures in one file: either key verifies it.
        (
            &f.ed25519.key,
            [&f.ed25519.sig[..], &f.rsa3072.sig].concat(),
        ),
        (
            &f.rsa3072.key,
            [&f.ed25519.sig[..], &f.rsa3072.sig].concat(),
        ),
        // Two certificates in one block: either one's signature verifies.
        (&f.two_certs, f.ed25519.sig.clone()),
        (&f.two_certs, f.rsa3072.sig.clone()),
        // A notation that isn't critical is ignored.
        (&f.ed25519.key, notation),
        (&f.ed25519.key, expiring(DAY)),
        (&f.ed25519.key, expiring(Duration::ZERO)),
    ]
    .into_iter()
    .map(|(key, sig)| (key.as_str(), sig))
    .collect()
}

#[test]
fn valid_signatures() {
    for (i, (key, sig)) in valid().iter().enumerate() {
        assert!(verify(key, sig, MESSAGE).unwrap(), "fixture {i}");
    }
}

/// RFC 9980 post-quantum v6 keys. SLH-DSA-SHAKE-128f and 256s go through
/// the same code, and are slower to make.
#[test]
fn post_quantum() {
    let mut tampered = MESSAGE.to_vec();
    tampered.push(b'!');
    for (name, key_type) in [
        ("mldsa65-ed25519", KeyType::MlDsa65Ed25519),
        ("mldsa87-ed448", KeyType::MlDsa87Ed448),
        ("slhdsa-shake128s", KeyType::SlhDsaShake128s),
    ] {
        let Fixture { key, sig, .. } = Fixture::new(generate(name, KeyVersion::V6, key_type, None));
        assert!(verify(&key, &sig, MESSAGE).unwrap(), "{name}");
        assert!(!verify(&key, &sig, &tampered).unwrap(), "{name}");
        assert!(
            !verify(&key, &self::tampered(&sig), MESSAGE).unwrap(),
            "{name}"
        );
        let certs = parse_certs(&key).unwrap();
        assert!(
            signing_keys(&certs[0], Timestamp::now()).all(|k| weak_key(k).is_none()),
            "{name}"
        );
    }
}

/// `sig` with its last byte changed: the signature's own bytes, which no
/// hash covers.
fn tampered(sig: &[u8]) -> Vec<u8> {
    let mut sig = sig.to_vec();
    *sig.last_mut().unwrap() ^= 1;
    sig
}

/// Only the key's check can refuse these: the hash, and its first two
/// bytes in the signature, still match.
#[test]
fn tampered_signature() {
    let f = &*FIXTURES;
    for (name, fixture) in [
        ("ed25519", &f.ed25519),
        ("rsa3072", &f.rsa3072),
        ("nistp256", &f.nistp256),
        ("nistp384", &f.nistp384),
        ("nistp521", &f.nistp521),
        ("secp256k1", &f.secp256k1),
        ("ed448", &f.ed448),
        ("ed448-v6", &f.ed448_v6),
        ("subkey", &f.subkey),
        ("v6", &f.v6),
    ] {
        assert!(
            verify(&fixture.key, &fixture.sig, MESSAGE).unwrap(),
            "{name}"
        );
        assert!(
            !verify(&fixture.key, &tampered(&fixture.sig), MESSAGE).unwrap(),
            "{name}"
        );
    }
}

#[test]
fn tampered_message() {
    let mut message = MESSAGE.to_vec();
    message.push(b'!');
    for (i, (key, sig)) in valid().iter().enumerate() {
        assert!(!verify(key, sig, &message).unwrap(), "fixture {i}");
    }
}

#[test]
fn info() {
    let f = &*FIXTURES;
    let verifier = OpenPgpVerifier::new(&f.subkey.key, &f.subkey.sig).unwrap();
    let info = verified_message(&f.subkey.key, &f.subkey.sig).info;
    // The primary key's fingerprint, not the signing subkey's.
    let fingerprint = format!("{:X}", verifier.certs[0].fingerprint());
    assert_eq!(fingerprint.len(), 40);
    assert_eq!(
        info,
        format!("OpenPGP key {fingerprint} (binstall-test-subkey <subkey@example.com>)")
    );

    let verifier = OpenPgpVerifier::new(&f.v6.key, &f.v6.sig).unwrap();
    assert_eq!(format!("{:X}", verifier.certs[0].fingerprint()).len(), 64);

    // The certificate that verified the package.
    assert!(
        verified_message(&f.two_certs, &f.rsa3072.sig)
            .info
            .ends_with("(binstall-test-rsa3072 <rsa3072@example.com>)")
    );
}

#[test]
fn weak_keys() {
    let f = &*FIXTURES;
    // What each signing key of the certificate is warned about.
    let weak = |key: &str| {
        let certs = parse_certs(key).unwrap();
        signing_keys(&certs[0], Timestamp::now())
            .map(weak_key)
            .collect::<Vec<_>>()
    };
    assert_eq!(weak(&f.ed25519.key), [Some(WeakKey::Ed25519)]);
    assert_eq!(weak(&f.v6.key), [Some(WeakKey::Ed25519)]);
    assert_eq!(weak(&f.nistp256.key), [Some(WeakKey::P256)]);
    assert_eq!(weak(&f.secp256k1.key), [Some(WeakKey::Secp256k1)]);
    assert_eq!(weak(&f.rsa1024.key), [Some(WeakKey::Rsa(1024))]);
    assert_eq!(weak(&f.dsa1024.key), [Some(WeakKey::Dsa(1024))]);
    assert_eq!(
        weak(&f.subkey.key),
        [Some(WeakKey::Rsa(2048)), Some(WeakKey::Ed25519)]
    );
    assert_eq!(weak(&f.rsa3072.key), [None]);
    assert_eq!(weak(&f.nistp384.key), [None]);
    assert_eq!(weak(&f.nistp521.key), [None]);
    assert_eq!(weak(&f.ed448.key), [None]);
    assert_eq!(weak(&f.ed448_v6.key), [None]);
}

/// The warning names the (sub)key that verified the package.
#[test]
fn weak_key_warning() {
    let f = &*FIXTURES;
    let verifier = OpenPgpVerifier::new(&f.subkey.key, &f.subkey.sig).unwrap();
    // Made by the Ed25519 subkey, not the RSA primary key.
    let subkey = verifier.certs[0].public_subkeys[0].fingerprint();
    assert_eq!(
        verified_message(&f.subkey.key, &f.subkey.sig)
            .weak_key
            .unwrap(),
        format!(
            "an Ed25519 key {subkey:X}; a P-384, P-521, Ed448 or post-quantum key is recommended"
        )
    );

    assert_eq!(
        verified_message(&f.rsa3072.key, &f.rsa3072.sig).weak_key,
        None
    );
}

#[test]
fn wrong_key() {
    let f = &*FIXTURES;
    assert!(OpenPgpVerifier::new(&f.ed25519.key, &f.rsa3072.sig).is_err());
    assert!(OpenPgpVerifier::new(&f.nistp256.key, &f.ed25519.sig).is_err());
    assert!(OpenPgpVerifier::new(&f.ed25519.key, &f.subkey.sig).is_err());
}

#[test]
fn rejected_signatures() {
    let f = &*FIXTURES;
    let rejected = |sig: Vec<u8>| OpenPgpVerifier::new(&f.ed25519.key, &sig).is_err();
    assert!(!rejected(ed25519_sig(|_| {})));
    // SHA-1 (which rPGP only makes with RSA) and text mode.
    let sha1 = f.rsa3072.sign_with(|c| c.hash_alg = HashAlgorithm::Sha1);
    assert!(OpenPgpVerifier::new(&f.rsa3072.key, &sha1).is_err());
    assert!(rejected(ed25519_sig(|c| c.typ = SignatureType::Text)));
    // No creation time.
    assert!(rejected(ed25519_sig(|c| {
        c.hashed_subpackets.remove(0);
    })));
    // A critical notation, which can't be honoured, and a critical policy
    // URL, which GnuPG accepts but isn't read here.
    for data in [
        SubpacketData::Notation(Notation {
            readable: true,
            name: "test@example.com".into(),
            value: "value".into(),
        }),
        SubpacketData::PolicyURI("https://example.com/policy".into()),
    ] {
        assert!(rejected(ed25519_sig(|c| {
            c.hashed_subpackets.push(Subpacket::critical(data).unwrap())
        })));
    }
    // Hashes aws-lc has no RSA or ECDSA pair with.
    let sha512 = f
        .secp256k1
        .sign_with(|c| c.hash_alg = HashAlgorithm::Sha512);
    assert!(OpenPgpVerifier::new(&f.secp256k1.key, &sha512).is_err());
    let sha3 = f
        .rsa3072
        .sign_with(|c| c.hash_alg = HashAlgorithm::Sha3_256);
    let err = OpenPgpVerifier::new(&f.rsa3072.key, &sha3).err().unwrap();
    assert!(
        format!("{err:?}").contains("SHA3-256 signatures by key"),
        "{err:?}"
    );
    // RSA and DSA under 2048 bits.
    assert!(OpenPgpVerifier::new(&f.rsa1024.key, &f.rsa1024.sig).is_err());
    assert!(OpenPgpVerifier::new(&f.dsa1024.key, &f.dsa1024.sig).is_err());
    // Revoked keys and subkeys.
    assert!(OpenPgpVerifier::new(&f.revoked.key, &f.revoked.sig).is_err());
    assert!(OpenPgpVerifier::new(&f.revoked_subkey.key, &f.revoked_subkey.sig).is_err());
}

/// A signature must not have expired when the package was uploaded (or now,
/// if its server doesn't say), and its key neither then nor when it was made.
#[test]
fn expiry() {
    let f = &*FIXTURES;
    let hour = Duration::from_hours(1);
    let accepted = |f: &Fixture, sig: &[u8], uploaded| {
        verify_uploaded(&f.key, sig, MESSAGE, uploaded).unwrap()
    };

    // Made two hours ago, expired an hour after.
    let made = Timestamp::from_secs(Timestamp::now().as_secs() - 2 * hour.as_secs() as u32);
    let sig = ed25519_sig(|c| {
        c.hashed_subpackets[0] =
            Subpacket::regular(SubpacketData::SignatureCreationTime(made)).unwrap();
        c.hashed_subpackets.push(
            Subpacket::regular(SubpacketData::SignatureExpirationTime(
                hour.try_into().unwrap(),
            ))
            .unwrap(),
        );
    });
    let made = SystemTime::from(made);
    assert!(!accepted(&f.ed25519, &sig, None));
    assert!(accepted(&f.ed25519, &sig, Some(made + hour / 2)));
    assert!(!accepted(&f.ed25519, &sig, Some(made + 2 * hour)));

    let born = SystemTime::from(created());
    for f in [
        &f.expiring,
        &f.expiring_subkey,
        &f.expiring_primary,
        &f.expiring_revoked_user,
    ] {
        // Signed while the key was alive: old releases keep installing.
        assert!(accepted(f, &f.sig, None));
        assert!(accepted(f, &f.sig, Some(born + hour)));
        assert!(!accepted(f, &f.sig, Some(born + 2 * DAY)));
        // Signed after the key had expired.
        let late = sign_at(
            &f.secret,
            Timestamp::from_secs(created().as_secs() + 2 * DAY.as_secs() as u32),
        );
        assert!(!accepted(f, &late, None));
        assert!(!accepted(f, &late, Some(born + hour)));
    }
    // Only the newest self-signature counts.
    assert!(accepted(&f.extended, &f.extended.sig, Some(born + 2 * DAY)));
    assert!(!accepted(
        &f.extended,
        &f.extended.sig,
        Some(born + 11 * DAY)
    ));
    // These keys don't expire.
    let now = Some(SystemTime::now());
    assert!(accepted(&f.ed25519, &f.ed25519.sig, now));
    assert!(accepted(&f.subkey, &f.subkey.sig, now));
}

/// Without Last-Modified, expiry is checked when the crate version was
/// published, if the signature was made before then.
#[test]
fn expiry_when_published() {
    let f = &*FIXTURES;
    let hour = Duration::from_hours(1);
    let pubtime = |at: SystemTime| jiff::Timestamp::try_from(at).unwrap().to_string();
    let accepted = |f: &Fixture, sig: &[u8], uploaded, published: Option<SystemTime>| {
        verify_when(
            &f.key,
            sig,
            MESSAGE,
            uploaded,
            published.map(pubtime).as_deref(),
        )
        .unwrap()
    };

    // Made two hours ago, expired an hour after.
    let made = Timestamp::from_secs(Timestamp::now().as_secs() - 2 * hour.as_secs() as u32);
    let sig = ed25519_sig(|c| {
        c.hashed_subpackets[0] =
            Subpacket::regular(SubpacketData::SignatureCreationTime(made)).unwrap();
        c.hashed_subpackets.push(
            Subpacket::regular(SubpacketData::SignatureExpirationTime(
                hour.try_into().unwrap(),
            ))
            .unwrap(),
        );
    });
    let made = SystemTime::from(made);
    assert!(accepted(&f.ed25519, &sig, None, Some(made + hour / 2)));
    assert!(!accepted(&f.ed25519, &sig, None, Some(made + 2 * hour)));
    // Last-Modified comes first.
    assert!(!accepted(
        &f.ed25519,
        &sig,
        Some(made + 2 * hour),
        Some(made + hour / 2)
    ));
    // Signed after it was published, so as if there were no time at all.
    assert!(!accepted(&f.ed25519, &sig, None, Some(made - hour)));
    // An invalid time is ignored.
    let (key, sig) = (&f.ed25519.key, &f.ed25519.sig);
    assert!(verify_when(key, sig, MESSAGE, None, Some("yesterday")).unwrap());

    let born = SystemTime::from(created());
    let f = &f.expiring;
    assert!(accepted(f, &f.sig, None, Some(born + hour)));
    assert!(!accepted(f, &f.sig, None, Some(born + 2 * DAY)));
}

/// [`SignatureVerifier::with_pubtime`] passes the publish time on.
#[test]
fn signature_verifier_pubtime() {
    use crate::signing::SignatureVerifier;

    let f = &*FIXTURES;
    let published = |pubtime| {
        let verifier = OpenPgpVerifier::new(&f.ed25519.key, &f.ed25519.sig).unwrap();
        match SignatureVerifier::OpenPgp(Box::new(verifier)).with_pubtime(pubtime) {
            SignatureVerifier::OpenPgp(verifier) => verifier.published,
            _ => unreachable!(),
        }
    };
    assert_eq!(
        published(Some("2023-06-27T04:27:43Z")),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_687_840_063))
    );
    assert_eq!(published(Some("yesterday")), None);
    assert_eq!(published(None), None);
}

/// Revocations in the published keys apply too, if made by the key.
#[test]
fn published_revocations() {
    let f = &*FIXTURES;
    let verifier = |pubkey: &str, sig: &[u8], other: &[&str]| {
        let other: Vec<_> = other
            .iter()
            .flat_map(|p| parse_certs(p).unwrap_or_default())
            .collect();
        OpenPgpVerifier::with_revocations(pubkey, sig, &other)
    };
    let accepted = |pubkey: &str, sig: &[u8], other: &[&str]| {
        let verifier = verifier(pubkey, sig, other).unwrap();
        let mut data_verifier = verifier.data_verifier();
        data_verifier.update(&Bytes::from_static(MESSAGE));
        data_verifier.finish().is_ok()
    };

    for revoked in [&f.revoked, &f.revoked_subkey] {
        let unrevoked = armored(&revoked.secret.to_public_key());
        assert!(accepted(&unrevoked, &revoked.sig, &[]));
        assert!(verifier(&unrevoked, &revoked.sig, &[&revoked.key]).is_err());
        // Other keys, and invalid ones, change nothing.
        assert!(accepted(
            &unrevoked,
            &revoked.sig,
            &[&f.ed25519.key, "junk"]
        ));
    }

    // Revocations not made by the key are ignored.
    let secret = &f.revoked.secret;
    let other = &f.ed25519.secret.primary_key;
    let mut cert = secret.to_public_key();
    let forged = revocation(other, SignatureType::KeyRevocation)
        .sign_key(other, &Password::empty(), &cert.primary_key)
        .unwrap();
    cert.details.revocation_signatures.push(forged);
    let unrevoked = armored(&secret.to_public_key());
    assert!(accepted(&unrevoked, &f.revoked.sig, &[&armored(&cert)]));

    // A key superseded or retired made the signatures before that.
    let key = &secret.primary_key;
    let made = |secs| {
        f.revoked.sign_with(|c| {
            c.hashed_subpackets[0] = Subpacket::regular(SubpacketData::SignatureCreationTime(
                Timestamp::from_secs(created().as_secs() + secs),
            ))
            .unwrap();
        })
    };
    for code in [RevocationCode::KeySuperseded, RevocationCode::KeyRetired] {
        let mut cert = secret.to_public_key();
        let mut config = revocation(key, SignatureType::KeyRevocation);
        config.hashed_subpackets = [
            SubpacketData::SignatureCreationTime(Timestamp::from_secs(created().as_secs() + 60)),
            SubpacketData::RevocationReason(code, "rotated".into()),
        ]
        .into_iter()
        .map(|data| Subpacket::regular(data).unwrap())
        .collect();
        let soft = config
            .sign_key(key, &Password::empty(), &cert.primary_key)
            .unwrap();
        cert.details.revocation_signatures.push(soft);
        let soft = armored(&cert);
        for pubkey in [&soft, &unrevoked] {
            let other: &[&str] = if pubkey == &soft { &[] } else { &[&soft] };
            assert!(accepted(pubkey, &made(0), other));
            assert!(verifier(pubkey, &made(60), other).is_err());
        }
    }

    // Revocations of a v6 key, and ones by keys or over hashes too weak for
    // package signatures, apply too: a forged one could only stop installs.
    use KeyVersion::{V4, V6};
    // Bound by another primary key, but `pubkey` is trusted: bindings aren't
    // checked.
    let signing_subkey = generate(
        "weak-subkey",
        V4,
        KeyType::Ed25519Legacy,
        Some(KeyType::Ed25519Legacy),
    );
    let with_subkey = |secret: &SignedSecretKey| {
        let mut secret = secret.clone();
        secret.secret_subkeys = signing_subkey.secret_subkeys.clone();
        secret
    };
    // A key, the hash of its revocations, and whether they can be verified:
    // aws-lc has no RSA over SHA-224, so that one is ignored with a warning.
    let cases = [
        (
            generate("v6-revoked", V6, KeyType::Ed25519, Some(KeyType::Ed25519)),
            HashAlgorithm::Sha256,
            true,
        ),
        (with_subkey(&f.rsa3072.secret), HashAlgorithm::Sha1, true),
        (with_subkey(&f.rsa3072.secret), HashAlgorithm::Sha224, false),
        (with_subkey(&f.rsa1024.secret), HashAlgorithm::Sha256, true),
        // As GnuPG makes them for RSA-1024 keys.
        (with_subkey(&f.rsa1024.secret), HashAlgorithm::Sha512, true),
        // As GnuPG makes them for DSA-1024 keys.
        (with_subkey(&f.dsa1024.secret), HashAlgorithm::Sha1, true),
    ];
    for (secret, hash, verifiable) in cases {
        let key = &secret.primary_key;
        let cert = secret.to_public_key();
        let unrevoked = armored(&cert);
        // Made by the subkey.
        let sig = sign_at(&secret, Timestamp::now());
        assert!(accepted(&unrevoked, &sig, &[]));
        let revoked_by = |revoked: &SignedPublicKey| {
            let revoked = armored(revoked);
            if verifiable {
                verifier(&unrevoked, &sig, &[&revoked]).is_err()
            } else {
                accepted(&unrevoked, &sig, &[&revoked])
            }
        };

        let mut revoked = cert.clone();
        let mut config = revocation(key, SignatureType::KeyRevocation);
        config.hash_alg = hash;
        let revocation_sig = config
            .sign_key(key, &Password::empty(), &cert.primary_key)
            .unwrap();
        revoked.details.revocation_signatures.push(revocation_sig);
        assert!(revoked_by(&revoked), "{hash:?}");

        let mut revoked = cert.clone();
        let mut config = revocation(key, SignatureType::SubkeyRevocation);
        config.hash_alg = hash;
        let revoked_subkey = &mut revoked.public_subkeys[0];
        let revocation_sig = config
            .sign_subkey_binding(
                key,
                &cert.primary_key,
                &Password::empty(),
                &revoked_subkey.key,
            )
            .unwrap();
        revoked_subkey.signatures.push(revocation_sig);
        assert!(revoked_by(&revoked), "{hash:?}");
    }
}

/// The keys that could have made the signature are looked up, and the
/// revocations found apply.
#[tokio::test]
async fn published_lookup() {
    let f = &*FIXTURES;
    let rsa = parse_certs(&f.rsa3072.key).unwrap()[0].fingerprint();
    let verifier = OpenPgpVerifier::with_lookup(&f.two_certs, &f.rsa3072.sig, async |signers| {
        let signers: Vec<_> = signers.iter().map(|cert| cert.fingerprint()).collect();
        assert_eq!(signers, [rsa]);
        Vec::new()
    });
    assert!(verifier.await.is_ok());

    let revoked = &f.revoked;
    let unrevoked = armored(&revoked.secret.to_public_key());
    let verifier = OpenPgpVerifier::with_lookup(&unrevoked, &revoked.sig, async |_| Vec::new());
    assert!(verifier.await.is_ok());
    let verifier = OpenPgpVerifier::with_lookup(&unrevoked, &revoked.sig, async |_| {
        parse_certs(&revoked.key).unwrap()
    });
    assert!(verifier.await.is_err());
}

/// Only the keys that could have made the signature are looked up.
#[test]
fn signers_of_signature() {
    let f = &*FIXTURES;
    let found = signers(&f.two_certs, &f.rsa3072.sig);
    assert_eq!(found.len(), 1);
    assert_eq!(
        armored(&found[0]),
        armored(&f.rsa3072.secret.to_public_key())
    );
    assert!(signers(&f.two_certs, b"junk").is_empty());
}

#[test]
fn malformed() {
    let f = &*FIXTURES;
    let (key, sig) = (&f.ed25519.key, &f.ed25519.sig);
    assert!(OpenPgpVerifier::new(key, b"").is_err());
    assert!(OpenPgpVerifier::new(key, &sig[..sig.len() - 1]).is_err());
    assert!(OpenPgpVerifier::new("", sig).is_err());
    assert!(OpenPgpVerifier::new(&key.replace("PUBLIC KEY", "PRIVATE KEY"), sig).is_err());
    // rPGP also reads a key from an ARMORED FILE block (`gpg --enarmor`).
    assert!(OpenPgpVerifier::new(&key.replace("PUBLIC KEY BLOCK", "ARMORED FILE"), sig).is_ok());
    // An armored signature must be a SIGNATURE block.
    let armored = DetachedSignature::from_bytes(&**sig)
        .unwrap()
        .to_armored_string(ArmorOptions::default())
        .unwrap();
    assert!(OpenPgpVerifier::new(key, armored.as_bytes()).is_ok());
    let message = armored.replace("PGP SIGNATURE", "PGP MESSAGE");
    assert!(OpenPgpVerifier::new(key, message.as_bytes()).is_err());
    let file = armored.replace("PGP SIGNATURE", "PGP ARMORED FILE");
    assert!(OpenPgpVerifier::new(key, file.as_bytes()).is_err());
    // A minisign signature.
    assert!(OpenPgpVerifier::new(key, b"untrusted comment: x\nRUQ=\n").is_err());
    // Marker packets are skipped, packets of other types refused.
    let marker = [&[0xca, 3, b'P', b'G', b'P'][..], sig].concat();
    assert!(OpenPgpVerifier::new(key, &marker).is_ok());
    let literal = [&[0xcb, 6, b'b', 0, 0, 0, 0, 0][..], sig].concat();
    assert!(OpenPgpVerifier::new(key, &literal).is_err());
}

#[test]
fn one_armored_block() {
    let f = &*FIXTURES;
    let sig = &f.ed25519.sig;
    // rPGP would only read the first block.
    let two = format!("{}{}", f.ed25519.key, f.rsa3072.key);
    assert!(OpenPgpVerifier::new(&two, sig).is_err());
    // As when GnuPG's revocation certificate is appended to the key.
    let revocation = format!(
        "{}\n-----BEGIN PGP PUBLIC KEY BLOCK-----\nComment: This is a revocation certificate\n\n-----END PGP PUBLIC KEY BLOCK-----\n",
        f.ed25519.key
    );
    assert!(OpenPgpVerifier::new(&revocation, sig).is_err());
    // rPGP would only read the first signature.
    let armored = DetachedSignature::from_bytes(&**sig)
        .unwrap()
        .to_armored_bytes(ArmorOptions::default())
        .unwrap();
    assert!(OpenPgpVerifier::new(&f.ed25519.key, &armored.repeat(2)).is_err());
}

#[test]
fn signature_limit() {
    let f = &*FIXTURES;
    // Only the first MAX_SIGNATURES signatures are read.
    let signatures = |others: usize| {
        let mut signatures = f.rsa3072.sig.repeat(others);
        signatures.extend_from_slice(&f.ed25519.sig);
        signatures
    };
    assert!(verify(&f.ed25519.key, &signatures(MAX_SIGNATURES - 1), MESSAGE).unwrap());
    assert!(OpenPgpVerifier::new(&f.ed25519.key, &signatures(MAX_SIGNATURES)).is_err());
}

/// A key made and a signature made by GnuPG, if it is installed.
#[test]
fn gnupg() {
    let home = tempfile::tempdir().unwrap();
    let gpg = |args: &[&str]| {
        std::process::Command::new("gpg")
            .arg("--homedir")
            .arg(home.path())
            .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", ""])
            .args(args)
            .output()
    };
    let Ok(output) = gpg(&["--version"]) else {
        eprintln!("gpg is not installed, skipping");
        return;
    };
    assert!(output.status.success());

    let message = home.path().join("message");
    std::fs::write(&message, MESSAGE).unwrap();
    let message = message.to_str().unwrap();
    let run = |args: &[&str]| {
        let output = gpg(args).unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let check = |uid: &str| {
        let key = String::from_utf8(run(&["--armor", "--export", uid])).unwrap();
        let sig = run(&[
            "--local-user",
            uid,
            "--detach-sign",
            "--output",
            "-",
            message,
        ]);
        assert!(verify(&key, &sig, MESSAGE).unwrap(), "{uid}");
        assert!(!verify(&key, &sig, b"tampered").unwrap(), "{uid}");
    };
    for algo in ["ed25519", "nistp384", "rsa3072"] {
        let uid = format!("{algo}@example.com");
        run(&["--quick-gen-key", &uid, algo, "sign", "never"]);
        check(&uid);
    }

    // A certification-only primary key with a signing subkey.
    let uid = "subkey@example.com";
    run(&["--quick-gen-key", uid, "nistp384", "cert", "never"]);
    let colons = String::from_utf8(run(&["--with-colons", "--list-keys", uid])).unwrap();
    let fingerprint = colons
        .lines()
        .find_map(|line| line.strip_prefix("fpr:"))
        .unwrap()
        .trim_matches(':');
    run(&["--quick-add-key", fingerprint, "ed25519", "sign", "never"]);
    check(uid);
}

/// Subkey revocations made by another key, several revocations of one key,
/// and the subkeys of a superseded primary key.
#[test]
fn revocation_combinations() {
    let f = &*FIXTURES;
    let verifier = |pubkey: &str, sig: &[u8], other: &[&str]| {
        let other: Vec<_> = other
            .iter()
            .flat_map(|p| parse_certs(p).unwrap_or_default())
            .collect();
        OpenPgpVerifier::with_revocations(pubkey, sig, &other)
    };
    let accepted = |pubkey: &str, sig: &[u8], other: &[&str]| {
        let verifier = verifier(pubkey, sig, other).unwrap();
        let mut data_verifier = verifier.data_verifier();
        data_verifier.update(&Bytes::from_static(MESSAGE));
        data_verifier.finish().is_ok()
    };
    let at = |secs| {
        move |c: &mut SignatureConfig| {
            c.hashed_subpackets[0] = Subpacket::regular(SubpacketData::SignatureCreationTime(
                Timestamp::from_secs(created().as_secs() + secs),
            ))
            .unwrap();
        }
    };
    let soft = |key: &pgp::composed::SignedSecretKey, cert: &SignedPublicKey| {
        let mut config = revocation(&key.primary_key, SignatureType::KeyRevocation);
        config.hashed_subpackets = [
            SubpacketData::SignatureCreationTime(Timestamp::from_secs(created().as_secs() + 60)),
            SubpacketData::RevocationReason(RevocationCode::KeySuperseded, "rotated".into()),
        ]
        .into_iter()
        .map(|data| Subpacket::regular(data).unwrap())
        .collect();
        config
            .sign_key(&key.primary_key, &Password::empty(), &cert.primary_key)
            .unwrap()
    };

    // A subkey revocation not made by the primary key is ignored.
    {
        let secret = &f.revoked_subkey.secret;
        let other = &f.ed25519.secret.primary_key;
        let mut cert = secret.to_public_key();
        let primary = cert.primary_key.clone();
        let subkey = &mut cert.public_subkeys[0];
        let forged = revocation(other, SignatureType::SubkeyRevocation)
            .sign_subkey_binding(other, &primary, &Password::empty(), &subkey.key)
            .unwrap();
        subkey.signatures.push(forged);
        let unrevoked = armored(&secret.to_public_key());
        assert!(accepted(
            &unrevoked,
            &f.revoked_subkey.sig,
            &[&armored(&cert)]
        ));
    }

    // Superseded, then compromised: the hard one wins.
    {
        let secret = &f.revoked.secret;
        let mut cert = secret.to_public_key();
        let s = soft(secret, &cert);
        cert.details.revocation_signatures.push(s);
        let hard = revocation(&secret.primary_key, SignatureType::KeyRevocation)
            .sign_key(&secret.primary_key, &Password::empty(), &cert.primary_key)
            .unwrap();
        cert.details.revocation_signatures.push(hard);
        let both = armored(&cert);
        let unrevoked = armored(&secret.to_public_key());
        let sig = f.revoked.sign_with(at(0));
        assert!(verifier(&both, &sig, &[]).is_err());
        assert!(verifier(&unrevoked, &sig, &[&both]).is_err());
    }

    // Primary key superseded: its subkeys' later signatures are refused.
    {
        let secret = &f.revoked_subkey.secret;
        let mut cert = secret.to_public_key();
        let s = soft(secret, &cert);
        cert.details.revocation_signatures.push(s);
        let pubkey = armored(&cert);
        let sub = &secret.secret_subkeys[0].key;
        assert!(accepted(&pubkey, &sign_with(sub, MESSAGE, at(0)), &[]));
        assert!(verifier(&pubkey, &sign_with(sub, MESSAGE, at(60)), &[]).is_err());
    }
}
