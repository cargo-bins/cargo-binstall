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
    types::{KeyVersion, Password, SigningKey, Timestamp},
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
fn sign_with(
    key: &impl SigningKey,
    data: &[u8],
    edit: impl FnOnce(&mut SignatureConfig),
) -> Vec<u8> {
    let mut config = SignatureConfig::from_key(rng(""), key, SignatureType::Binary).unwrap();
    config.hashed_subpackets = vec![
        Subpacket::regular(SubpacketData::SignatureCreationTime(Timestamp::now())).unwrap(),
        Subpacket::regular(SubpacketData::IssuerFingerprint(key.fingerprint())).unwrap(),
    ];
    edit(&mut config);
    let signature = config.sign(key, &Password::empty(), data).unwrap();
    DetachedSignature::new(signature).to_bytes().unwrap()
}

fn sign(key: &impl SigningKey) -> Vec<u8> {
    sign_with(key, MESSAGE, |_| {})
}

/// A revocation signature of type `typ` by `key`.
fn revocation(key: &impl SigningKey, typ: SignatureType) -> SignatureConfig {
    let mut config = SignatureConfig::from_key(rng(""), key, typ).unwrap();
    config.hashed_subpackets =
        vec![Subpacket::regular(SubpacketData::SignatureCreationTime(created())).unwrap()];
    config
}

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
        let sig = match secret.secret_subkeys.first() {
            Some(subkey) => sign(&subkey.key),
            None => sign(&secret.primary_key),
        };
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
    nistp256: Fixture,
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
        two_certs,
    }
});

fn verify(key: &str, signature: &[u8], message: &[u8]) -> Result<bool, FetchError> {
    let verifier = OpenPgpVerifier::new(key, signature)?;
    let mut data_verifier = verifier.data_verifier();
    // Feed in two chunks to exercise the streaming path.
    let (a, b) = message.split_at(message.len() / 2);
    data_verifier.update(&Bytes::copy_from_slice(a));
    data_verifier.update(&Bytes::copy_from_slice(b));
    Ok(data_verifier.validate())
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
    // Expires a day after it was made, or never (0), as GnuPG writes it.
    let expiring = |secs: u64| {
        ed25519_sig(|c| {
            c.hashed_subpackets.push(
                Subpacket::critical(SubpacketData::SignatureExpirationTime(
                    Duration::from_secs(secs).try_into().unwrap(),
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
        (&f.ed25519.key, expiring(86400)),
        (&f.ed25519.key, expiring(0)),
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
    let info = verifier.info();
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
    let verifier = OpenPgpVerifier::new(&f.two_certs, &f.rsa3072.sig).unwrap();
    let mut data_verifier = verifier.data_verifier();
    data_verifier.update(&Bytes::from_static(MESSAGE));
    assert!(data_verifier.validate());
    drop(data_verifier);
    assert!(
        verifier
            .info()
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
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(weak(&f.ed25519.key), [some("an Ed25519")]);
    assert_eq!(weak(&f.v6.key), [some("an Ed25519")]);
    assert_eq!(weak(&f.nistp256.key), [some("a P-256")]);
    assert_eq!(weak(&f.secp256k1.key), [some("a secp256k1")]);
    assert_eq!(weak(&f.rsa1024.key), [some("a 1024-bit RSA")]);
    assert_eq!(weak(&f.dsa1024.key), [some("a 1024-bit DSA")]);
    assert_eq!(
        weak(&f.subkey.key),
        [some("a 2048-bit RSA"), some("an Ed25519")]
    );
    assert_eq!(weak(&f.rsa3072.key), [None]);
    assert_eq!(weak(&f.nistp384.key), [None]);
    assert_eq!(weak(&f.nistp521.key), [None]);
    assert_eq!(weak(&f.ed448.key), [None]);
    assert_eq!(weak(&f.ed448_v6.key), [None]);
}

/// The warning names the (sub)key that verified the package, once it has.
#[test]
fn weak_key_warning() {
    let f = &*FIXTURES;
    let verifier = OpenPgpVerifier::new(&f.subkey.key, &f.subkey.sig).unwrap();
    assert_eq!(verifier.weak_key(), None);
    let mut data_verifier = verifier.data_verifier();
    data_verifier.update(&Bytes::from_static(MESSAGE));
    assert!(data_verifier.validate());
    drop(data_verifier);
    // Made by the Ed25519 subkey, not the RSA primary key.
    let subkey = verifier.certs[0].public_subkeys[0].fingerprint();
    assert_eq!(
        verifier.weak_key().unwrap(),
        format!("an Ed25519 key {subkey:X}; a P-384, P-521 or Ed448 key is recommended")
    );

    let verifier = OpenPgpVerifier::new(&f.rsa3072.key, &f.rsa3072.sig).unwrap();
    let mut data_verifier = verifier.data_verifier();
    data_verifier.update(&Bytes::from_static(MESSAGE));
    assert!(data_verifier.validate());
    drop(data_verifier);
    assert_eq!(verifier.weak_key(), None);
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
    // Expired.
    assert!(rejected(ed25519_sig(|c| {
        let created = Timestamp::from_secs(Timestamp::now().as_secs() - 7200);
        c.hashed_subpackets[0] =
            Subpacket::regular(SubpacketData::SignatureCreationTime(created)).unwrap();
        c.hashed_subpackets.push(
            Subpacket::regular(SubpacketData::SignatureExpirationTime(
                Duration::from_secs(3600).try_into().unwrap(),
            ))
            .unwrap(),
        );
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
    // RSA and DSA under 2048 bits.
    assert!(OpenPgpVerifier::new(&f.rsa1024.key, &f.rsa1024.sig).is_err());
    assert!(OpenPgpVerifier::new(&f.dsa1024.key, &f.dsa1024.sig).is_err());
    // Revoked keys and subkeys.
    assert!(OpenPgpVerifier::new(&f.revoked.key, &f.revoked.sig).is_err());
    assert!(OpenPgpVerifier::new(&f.revoked_subkey.key, &f.revoked_subkey.sig).is_err());
}

/// Revocations from another version's `pubkey` apply too, if made by the key.
#[test]
fn other_version_revocations() {
    let f = &*FIXTURES;
    let verifier = |pubkey: &str, sig: &[u8], other: &[&str]| {
        let revocations = OpenPgpRevocations::new("foo v2.0.0".into(), other.iter().copied());
        OpenPgpVerifier::with_revocations(pubkey, sig, &revocations)
    };
    let accepted = |pubkey: &str, sig: &[u8], other: &[&str]| {
        let verifier = verifier(pubkey, sig, other).unwrap();
        let mut data_verifier = verifier.data_verifier();
        data_verifier.update(&Bytes::from_static(MESSAGE));
        data_verifier.validate()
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
    // A minisign signature.
    assert!(OpenPgpVerifier::new(key, b"untrusted comment: x\nRUQ=\n").is_err());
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

/// Scratch tests for the re-review (not committed).
#[test]
fn review2_scratch() {
    let f = &*FIXTURES;
    let verifier = |pubkey: &str, sig: &[u8], other: &[&str]| {
        let revocations = OpenPgpRevocations::new("foo v2.0.0".into(), other.iter().copied());
        OpenPgpVerifier::with_revocations(pubkey, sig, &revocations)
    };
    let accepted = |pubkey: &str, sig: &[u8], other: &[&str]| {
        let verifier = verifier(pubkey, sig, other).unwrap();
        let mut data_verifier = verifier.data_verifier();
        data_verifier.update(&Bytes::from_static(MESSAGE));
        data_verifier.validate()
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

    // (a) A subkey revocation not made by the primary key is ignored.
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
        assert!(
            accepted(&unrevoked, &f.revoked_subkey.sig, &[&armored(&cert)]),
            "a"
        );
    }

    // (b) Superseded, then compromised: the hard one wins.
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
        assert!(verifier(&both, &sig, &[]).is_err(), "b own");
        assert!(verifier(&unrevoked, &sig, &[&both]).is_err(), "b newest");
    }

    // (c) Primary key superseded: its subkeys' later signatures are refused.
    {
        let secret = &f.revoked_subkey.secret;
        let mut cert = secret.to_public_key();
        let s = soft(secret, &cert);
        cert.details.revocation_signatures.push(s);
        let pubkey = armored(&cert);
        let sub = &secret.secret_subkeys[0].key;
        assert!(
            accepted(&pubkey, &sign_with(sub, MESSAGE, at(0)), &[]),
            "c before"
        );
        assert!(
            verifier(&pubkey, &sign_with(sub, MESSAGE, at(60)), &[]).is_err(),
            "c after"
        );
    }
}
