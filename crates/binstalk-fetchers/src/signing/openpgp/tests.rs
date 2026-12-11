use super::*;

/// Fixtures made by `tests/openpgp/generate.sh`, with GnuPG and Sequoia.
const MESSAGE: &[u8] = include_bytes!("../../../tests/openpgp/message");

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../../tests/openpgp/", $name)).as_slice()
    };
}

macro_rules! key {
    ($name:literal) => {
        include_str!(concat!("../../../tests/openpgp/", $name, ".asc"))
    };
}

fn verify(key: &str, signature: &[u8], message: &[u8]) -> Result<bool, FetchError> {
    let verifier = OpenPgpVerifier::new(key, signature)?;
    let mut data_verifier = verifier.data_verifier();
    // Feed in two chunks to exercise the streaming path.
    let (a, b) = message.split_at(message.len() / 2);
    data_verifier.update(&Bytes::copy_from_slice(a));
    data_verifier.update(&Bytes::copy_from_slice(b));
    Ok(data_verifier.validate())
}

const VALID: &[(&str, &[u8])] = &[
    (key!("ed25519"), fixture!("ed25519.sig")),
    (key!("ed25519"), fixture!("ed25519.sig.asc")),
    (key!("rsa3072"), fixture!("rsa3072.sig")),
    (key!("nistp256"), fixture!("nistp256.sig")),
    (key!("nistp256"), fixture!("nistp256-sha512.sig")),
    (key!("nistp384"), fixture!("nistp384.sig")),
    (key!("nistp521"), fixture!("nistp521.sig")),
    (key!("subkey"), fixture!("subkey.sig")),
    (key!("dsa-primary"), fixture!("dsa-primary.sig")),
    (key!("ed25519"), fixture!("two-signers.sig")),
    (key!("rsa3072"), fixture!("two-signers.sig")),
    (key!("v6"), fixture!("v6.sig")),
    (key!("two-certs"), fixture!("ed25519.sig")),
    (key!("two-certs"), fixture!("rsa3072.sig")),
    (key!("notation"), fixture!("notation.sig")),
];

#[test]
fn valid_signatures() {
    for (i, (key, sig)) in VALID.iter().enumerate() {
        assert!(verify(key, sig, MESSAGE).unwrap(), "fixture {i}");
    }
}

/// RFC 9980 post-quantum v6 keys, made with rPGP.
const POST_QUANTUM: &[(&str, &[u8])] = &[
    (key!("mldsa65-ed25519"), fixture!("mldsa65-ed25519.sig")),
    (key!("mldsa87-ed448"), fixture!("mldsa87-ed448.sig")),
    (key!("slhdsa-shake128s"), fixture!("slhdsa-shake128s.sig")),
];

#[test]
fn post_quantum() {
    let mut tampered = MESSAGE.to_vec();
    tampered.push(b'!');
    for (i, (key, sig)) in POST_QUANTUM.iter().enumerate() {
        assert!(verify(key, sig, MESSAGE).unwrap(), "fixture {i}");
        assert!(!verify(key, sig, &tampered).unwrap(), "fixture {i}");
    }
}

#[test]
fn tampered_message() {
    let mut message = MESSAGE.to_vec();
    message.push(b'!');
    for (i, (key, sig)) in VALID.iter().enumerate() {
        assert!(!verify(key, sig, &message).unwrap(), "fixture {i}");
    }
}

#[test]
fn info() {
    let verifier = OpenPgpVerifier::new(key!("subkey"), fixture!("subkey.sig")).unwrap();
    let info = verifier.info();
    // The primary key's fingerprint, not the signing subkey's.
    let fingerprint = format!("{:X}", verifier.certs[0].fingerprint());
    assert_eq!(fingerprint.len(), 40);
    assert_eq!(
        info,
        format!("OpenPGP key {fingerprint} (binstall-test-subkey <subkey@example.com>)")
    );

    let verifier = OpenPgpVerifier::new(key!("v6"), fixture!("v6.sig")).unwrap();
    assert_eq!(format!("{:X}", verifier.certs[0].fingerprint()).len(), 64);

    let verifier = OpenPgpVerifier::new(key!("dsa-primary"), fixture!("dsa-primary.sig")).unwrap();
    let primary = include_str!("../../../tests/openpgp/dsa-primary.fingerprint").trim();
    assert!(verifier.info().contains(primary), "{}", verifier.info());

    // The certificate that verified the package.
    let verifier = OpenPgpVerifier::new(key!("two-certs"), fixture!("rsa3072.sig")).unwrap();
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
    // What each signing key of the certificate is warned about.
    let weak = |key: &str| {
        let certs = parse_certs(key).unwrap();
        signing_keys(&certs[0]).map(weak_key).collect::<Vec<_>>()
    };
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(weak(key!("ed25519")), [some("an Ed25519")]);
    assert_eq!(weak(key!("nistp256")), [some("a P-256")]);
    assert_eq!(weak(key!("rsa1024")), [some("a 1024-bit RSA")]);
    assert_eq!(
        weak(key!("dsa-primary")),
        [some("a 2048-bit DSA"), some("an Ed25519")]
    );
    assert_eq!(weak(key!("rsa3072")), [None]);
    assert_eq!(weak(key!("nistp384")), [None]);
    assert_eq!(weak(key!("nistp521")), [None]);
    for (key, _) in POST_QUANTUM {
        assert!(weak(key).iter().all(Option::is_none));
    }
}

/// The warning names the (sub)key that verified the package, once it has.
#[test]
fn weak_key_warning() {
    let verifier = OpenPgpVerifier::new(key!("dsa-primary"), fixture!("dsa-primary.sig")).unwrap();
    assert_eq!(verifier.weak_key(), None);
    let mut data_verifier = verifier.data_verifier();
    data_verifier.update(&Bytes::from_static(MESSAGE));
    assert!(data_verifier.validate());
    drop(data_verifier);
    // Made by the Ed25519 subkey, not the DSA primary key.
    let subkey = verifier.certs[0].public_subkeys[0].fingerprint();
    assert_eq!(
        verifier.weak_key().unwrap(),
        format!(
            "an Ed25519 key {subkey:X}; a P-384, P-521, Ed448 or post-quantum key is recommended"
        )
    );

    let verifier = OpenPgpVerifier::new(key!("rsa3072"), fixture!("rsa3072.sig")).unwrap();
    let mut data_verifier = verifier.data_verifier();
    data_verifier.update(&Bytes::from_static(MESSAGE));
    assert!(data_verifier.validate());
    drop(data_verifier);
    assert_eq!(verifier.weak_key(), None);
}

#[test]
fn wrong_key() {
    assert!(OpenPgpVerifier::new(key!("ed25519"), fixture!("rsa3072.sig")).is_err());
    assert!(OpenPgpVerifier::new(key!("nistp256"), fixture!("ed25519.sig")).is_err());
    assert!(OpenPgpVerifier::new(key!("ed25519"), fixture!("subkey.sig")).is_err());
}

#[test]
fn rejected_signatures() {
    // SHA-1 and text mode.
    assert!(OpenPgpVerifier::new(key!("ed25519"), fixture!("ed25519-sha1.sig")).is_err());
    assert!(OpenPgpVerifier::new(key!("ed25519"), fixture!("ed25519-text.sig")).is_err());
    // RSA and DSA under 2048 bits.
    assert!(OpenPgpVerifier::new(key!("rsa1024"), fixture!("rsa1024.sig")).is_err());
    assert!(OpenPgpVerifier::new(key!("dsa1024"), fixture!("dsa1024.sig")).is_err());
    // Revoked keys and subkeys.
    assert!(OpenPgpVerifier::new(key!("revoked"), fixture!("revoked.sig")).is_err());
    assert!(OpenPgpVerifier::new(key!("revoked-subkey"), fixture!("revoked-subkey.sig")).is_err());
    // A critical notation, which can't be honoured.
    assert!(OpenPgpVerifier::new(key!("notation"), fixture!("notation-critical.sig")).is_err());
    // No creation time.
    assert!(OpenPgpVerifier::new(key!("ed25519"), fixture!("no-creation-time.sig")).is_err());
    // A critical policy URL, which GnuPG accepts but isn't read here.
    assert!(OpenPgpVerifier::new(key!("notation"), fixture!("policy-critical.sig")).is_err());
    // rPGP can't verify Brainpool curves.
    assert!(!verify(key!("brainpool"), fixture!("brainpool.sig"), MESSAGE).unwrap());
}

#[test]
fn malformed() {
    let key = key!("ed25519");
    let sig = fixture!("ed25519.sig");
    assert!(OpenPgpVerifier::new(key, b"").is_err());
    assert!(OpenPgpVerifier::new(key, &sig[..sig.len() - 1]).is_err());
    assert!(OpenPgpVerifier::new("", sig).is_err());
    assert!(OpenPgpVerifier::new(&key.replace("PUBLIC KEY", "PRIVATE KEY"), sig).is_err());
    // A minisign signature.
    assert!(OpenPgpVerifier::new(key, b"untrusted comment: x\nRUQ=\n").is_err());
}

#[test]
fn one_armored_block() {
    let sig = fixture!("ed25519.sig");
    // rPGP would only read the first block.
    let two = format!("{}{}", key!("ed25519"), key!("rsa3072"));
    assert!(OpenPgpVerifier::new(&two, sig).is_err());
    // As when GnuPG's revocation certificate is appended to the key.
    let revocation = format!(
        "{}\n-----BEGIN PGP PUBLIC KEY BLOCK-----\nComment: This is a revocation certificate\n\n-----END PGP PUBLIC KEY BLOCK-----\n",
        key!("ed25519")
    );
    assert!(OpenPgpVerifier::new(&revocation, sig).is_err());
    // rPGP would only read the first signature.
    let sig = fixture!("ed25519.sig.asc");
    let two = [sig, sig].concat();
    assert!(OpenPgpVerifier::new(key!("ed25519"), &two).is_err());
}

#[test]
fn signature_limit() {
    // Only the first MAX_SIGNATURES signatures are read.
    let signatures = |others: usize| {
        let mut signatures = fixture!("rsa3072.sig").repeat(others);
        signatures.extend_from_slice(fixture!("ed25519.sig"));
        signatures
    };
    assert!(verify(key!("ed25519"), &signatures(MAX_SIGNATURES - 1), MESSAGE).unwrap());
    assert!(OpenPgpVerifier::new(key!("ed25519"), &signatures(MAX_SIGNATURES)).is_err());
}
