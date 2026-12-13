//! [sshsig] signatures, as made by `ssh-keygen -Y sign -n file`, verified
//! with [`ssh_key`].
//!
//! [sshsig]: https://github.com/openssh/openssh-portable/blob/master/PROTOCOL.sshsig

use binstalk_downloader::download::DataVerifier;
use bytes::Bytes;
use signature::Verifier;
use ssh_key::{
    EcdsaCurve, HashAlg, PublicKey, Signature, SshSig,
    public::{KeyData, RsaPublicKey},
    sha2::{Sha256, Sha512, digest::DynDigest},
};
use tracing::trace;

use super::Verified;
use crate::FetchError;

/// The namespace binstall accepts. `ssh-keygen` documents `file` as the
/// namespace for signing files, and checking it stops a signature made for
/// another purpose (a git commit, say) from being reused for a package.
const NAMESPACE: &str = "file";

pub struct SshVerifier {
    key: PublicKey,
    hash_alg: HashAlg,
    signature: Signature,
}

impl SshVerifier {
    pub fn new(pubkey: &str, signature: &[u8]) -> Result<Self, FetchError> {
        trace!(key=?pubkey, "parsing ssh public key");
        let key = PublicKey::from_openssh(pubkey.trim()).map_err(|err| {
            FetchError::invalid_signature(format_args!(
                "Package public key is not a valid OpenSSH public key: {err}"
            ))
        })?;

        trace!(?signature, "parsing ssh signature");
        let pem = rewrap(signature);
        let signature = SshSig::from_pem(pem.as_deref().unwrap_or(signature)).map_err(|err| {
            FetchError::invalid_signature(format_args!(
                "Signature file is not a valid SSH signature: {err}"
            ))
        })?;

        if signature.public_key() != key.key_data() {
            return Err(FetchError::invalid_signature(
                "Signature was made by a different SSH key than the package's public key",
            ));
        }
        if signature.namespace() != NAMESPACE {
            return Err(FetchError::invalid_signature(format_args!(
                "Signature has namespace {:?}, expected \"file\" (`ssh-keygen -Y sign -n file`)",
                signature.namespace()
            )));
        }

        if !matches!(signature.hash_alg(), HashAlg::Sha256 | HashAlg::Sha512) {
            return Err(FetchError::invalid_signature(format_args!(
                "Signature uses unsupported hash algorithm {}",
                signature.hash_alg()
            )));
        }

        let mut sig = signature.signature().clone();
        match key.key_data() {
            KeyData::Ed25519(_) | KeyData::Ecdsa(_) | KeyData::MlDsa44Ed25519(_) => (),
            KeyData::Rsa(rsa) => {
                let bits = rsa_bits(rsa);
                // The `rsa` crate verifies keys of at most 8192 bits.
                if !(2048..=8192).contains(&bits) {
                    return Err(FetchError::invalid_signature(format_args!(
                        "RSA key has {bits} bits, only 2048 to 8192 are supported"
                    )));
                }
                // Like OpenSSH, left-pad a signature shorter than the modulus.
                let (len, data) = (bits.div_ceil(8), sig.as_bytes());
                if data.len() < len {
                    let mut padded = vec![0; len - data.len()];
                    padded.extend_from_slice(data);
                    sig = Signature::new(sig.algorithm(), padded).map_err(|err| {
                        FetchError::invalid_signature(format_args!(
                            "Signature file is not a valid SSH signature: {err}"
                        ))
                    })?;
                }
            }
            _ => {
                return Err(FetchError::invalid_signature(format_args!(
                    "Unsupported SSH key type {}",
                    key.algorithm()
                )));
            }
        }

        Ok(Self {
            key,
            hash_alg: signature.hash_alg(),
            signature: sig,
        })
    }

    pub fn data_verifier(&self) -> SshDataVerifier<'_> {
        let hasher: Box<dyn DynDigest + Send> = match self.hash_alg {
            HashAlg::Sha256 => Box::new(Sha256::default()),
            // `new` only accepts SHA-256 and SHA-512.
            _ => Box::new(Sha512::default()),
        };
        SshDataVerifier {
            verifier: self,
            hasher,
        }
    }

    /// Verify the signature over the message whose hash is `message_hash`.
    fn verify(&self, message_hash: &[u8]) -> Result<Verified, FetchError> {
        // What sshsig signs: the magic, then namespace, reserved (signed
        // empty whatever the signature holds, as OpenSSH does), hash
        // algorithm and message hash as SSH strings.
        let mut signed = b"SSHSIG".to_vec();
        for field in [
            NAMESPACE.as_bytes(),
            b"",
            self.hash_alg.as_str().as_bytes(),
            message_hash,
        ] {
            signed.extend_from_slice(&u32::try_from(field.len()).unwrap().to_be_bytes());
            signed.extend_from_slice(field);
        }

        self.key
            .key_data()
            .verify(&signed, &self.signature)
            .map_err(|err| {
                FetchError::invalid_signature(format_args!(
                    "SSH signature does not match the package: {err}"
                ))
            })?;
        Ok(Verified {
            info: format!(
                "{} key {}",
                self.key.algorithm(),
                self.key.fingerprint(HashAlg::Sha256)
            ),
            weak_key: weak_key(self.key.key_data()).map(|weak| {
                format!("{weak} key; a P-384, P-521 or post-quantum key is recommended")
            }),
        })
    }
}

/// OpenSSH reads any line wrapping, `ssh-key` only the 70 columns that
/// `ssh-keygen` writes (Go's `encoding/pem` writes 64), so re-wrap the armor.
fn rewrap(signature: &[u8]) -> Option<Vec<u8>> {
    const BEGIN: &[u8] = b"-----BEGIN SSH SIGNATURE-----";
    const END: &[u8] = b"-----END SSH SIGNATURE-----";
    let body = signature
        .trim_ascii()
        .strip_prefix(BEGIN)?
        .strip_suffix(END)?;
    let mut pem = Vec::with_capacity(signature.len() + body.len() / 70 + 2);
    pem.extend_from_slice(BEGIN);
    for (i, &b) in body.iter().filter(|b| !b.is_ascii_whitespace()).enumerate() {
        if i % 70 == 0 {
            pem.push(b'\n');
        }
        pem.push(b);
    }
    pem.push(b'\n');
    pem.extend_from_slice(END);
    Some(pem)
}

fn rsa_bits(rsa: &RsaPublicKey) -> usize {
    match rsa.n().as_bytes() {
        n @ [first, ..] => n.len() * 8 - first.leading_zeros() as usize,
        _ => 0,
    }
}

/// What `key` is, if it is an Ed25519, P-256 or under 3072-bit RSA key: such
/// keys are accepted with a warning.
fn weak_key(key: &KeyData) -> Option<String> {
    match key {
        KeyData::Ed25519(_) => Some("an Ed25519".into()),
        KeyData::Ecdsa(ecdsa) => (ecdsa.curve() == EcdsaCurve::NistP256).then(|| "a P-256".into()),
        KeyData::Rsa(rsa) => {
            let bits = rsa_bits(rsa);
            (bits < 3072).then(|| format!("a {bits}-bit RSA"))
        }
        _ => None,
    }
}

pub struct SshDataVerifier<'a> {
    verifier: &'a SshVerifier,
    hasher: Box<dyn DynDigest + Send>,
}

impl DataVerifier for SshDataVerifier<'_> {
    fn update(&mut self, data: &Bytes) {
        self.hasher.update(data);
    }
}

impl SshDataVerifier<'_> {
    pub fn finish(self) -> Result<Verified, FetchError> {
        self.verifier.verify(&self.hasher.finalize())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io::Write,
        process::{Command, Stdio},
        sync::LazyLock,
    };

    use ssh_key::{
        Algorithm, LineEnding,
        encoding::{Decode, Decoder, Encode},
        private::MlDsa44Ed25519Keypair,
        public::{Ed25519PublicKey, SkEd25519},
    };

    use super::*;

    const MESSAGE: &[u8] = b"binstall sshsig test message\n";

    /// Runs the `ssh-keygen` on `PATH` with `stdin`, and returns its output.
    fn ssh_keygen(args: &[&str], stdin: &[u8]) -> String {
        let mut child = Command::new("ssh-keygen")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("ssh-keygen is needed to run these tests");
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "ssh-keygen {args:?} failed");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Public keys and signatures of [`MESSAGE`] made by `ssh-keygen -Y sign`,
    /// as a package author would, by name. Made once for all tests.
    static FIXTURES: LazyLock<HashMap<&str, (String, String)>> = LazyLock::new(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| {
            dir.path()
                .join(name)
                .into_os_string()
                .into_string()
                .unwrap()
        };
        let sign = |name: &str, args: &[&str]| {
            let path = path(name);
            ssh_keygen(&[&["-Y", "sign", "-f", &path], args].concat(), MESSAGE)
        };

        let mut fixtures = HashMap::new();
        for (name, args) in [
            ("ed25519", &["-t", "ed25519"][..]),
            ("ecdsa256", &["-t", "ecdsa", "-b", "256"]),
            ("ecdsa384", &["-t", "ecdsa", "-b", "384"]),
            ("ecdsa521", &["-t", "ecdsa", "-b", "521"]),
            ("rsa", &["-t", "rsa", "-b", "3072"]),
            // Too short to be trusted.
            ("rsa1024", &["-t", "rsa", "-b", "1024"]),
        ] {
            let path = path(name);
            ssh_keygen(&[&["-q", "-N", "", "-f", &path], args].concat(), b"");
            let pubkey = std::fs::read_to_string(format!("{path}.pub")).unwrap();
            fixtures.insert(name, (pubkey, sign(name, &["-n", "file"])));
        }
        let pubkey = |name| fixtures[name].0.clone();
        let extra = [
            // The default message hash is sha512; cover sha256 too.
            (
                "rsa-sha256",
                (
                    pubkey("rsa"),
                    sign("rsa", &["-n", "file", "-O", "hashalg=sha256"]),
                ),
            ),
            // A signature for another purpose must not be accepted.
            (
                "ed25519-git-namespace",
                (pubkey("ed25519"), sign("ed25519", &["-n", "git"])),
            ),
        ];
        fixtures.extend(extra);
        fixtures
    });

    fn fixture(name: &str) -> (&'static str, &'static [u8]) {
        let (key, sig) = &FIXTURES[name];
        (key, sig.as_bytes())
    }

    /// `Err` if the signature can't be used at all, `Ok(Err)` if it doesn't
    /// match `message`.
    fn verified(
        key: &str,
        signature: &[u8],
        message: &[u8],
    ) -> Result<Result<Verified, FetchError>, FetchError> {
        let verifier = SshVerifier::new(key, signature)?;
        let mut data_verifier = verifier.data_verifier();
        // Feed in two chunks to exercise the streaming path.
        let (a, b) = message.split_at(message.len() / 2);
        data_verifier.update(&Bytes::copy_from_slice(a));
        data_verifier.update(&Bytes::copy_from_slice(b));
        Ok(data_verifier.finish())
    }

    fn verify(key: &str, signature: &[u8], message: &[u8]) -> Result<bool, FetchError> {
        verified(key, signature, message).map(|res| res.is_ok())
    }

    const VALID: &[&str] = &[
        "ed25519",
        "ecdsa256",
        "ecdsa384",
        "ecdsa521",
        "rsa",
        "rsa-sha256",
    ];

    #[test]
    fn valid_signatures() {
        for name in VALID {
            let (key, sig) = fixture(name);
            assert!(verify(key, sig, MESSAGE).unwrap(), "{name}");
        }
    }

    #[test]
    fn tampered_message() {
        let mut message = MESSAGE.to_vec();
        message.push(b'!');
        for name in VALID {
            let (key, sig) = fixture(name);
            assert!(!verify(key, sig, &message).unwrap(), "{name}");
        }
    }

    #[test]
    fn info() {
        let (key, sig) = fixture("ed25519");
        let info = verified(key, sig, MESSAGE).unwrap().unwrap().info;
        let fingerprint = ssh_keygen(&["-l", "-f", "-"], key.as_bytes());
        let fingerprint = fingerprint.split_whitespace().nth(1).unwrap();
        assert_eq!(info, format!("ssh-ed25519 key {fingerprint}"));
    }

    #[test]
    fn wrong_key() {
        let (key, _) = fixture("ed25519");
        let (_, sig) = fixture("ecdsa256");
        assert!(SshVerifier::new(key, sig).is_err());
    }

    #[test]
    fn wrong_namespace() {
        let (key, sig) = fixture("ed25519-git-namespace");
        assert!(SshVerifier::new(key, sig).is_err());
    }

    #[test]
    fn mismatched_key_type() {
        let (key, sig) = fixture("ed25519");
        let key = key.replacen("ssh-ed25519", "ssh-rsa", 1);
        assert!(SshVerifier::new(&key, sig).is_err());
    }

    #[test]
    fn malformed() {
        let (key, sig) = fixture("ed25519");
        assert!(SshVerifier::new(key, b"").is_err());
        assert!(
            SshVerifier::new(
                key,
                b"-----BEGIN SSH SIGNATURE-----\n-----END SSH SIGNATURE-----"
            )
            .is_err()
        );
        assert!(SshVerifier::new("ssh-ed25519 !!!", sig).is_err());
    }

    /// OpenSSH ignores the reserved field of the signature, as it isn't
    /// signed, and so does binstall.
    #[test]
    fn reserved_is_ignored() {
        let (key, sig) = fixture("ed25519");
        let mut blob = Vec::new();
        SshSig::from_pem(sig).unwrap().encode(&mut blob).unwrap();
        // Skip the magic, the version, the public key and the namespace.
        let mut pos = 6 + 4;
        for _ in 0..2 {
            pos += 4 + u32::from_be_bytes(blob[pos..pos + 4].try_into().unwrap()) as usize;
        }
        assert_eq!(blob[pos..pos + 4], [0; 4], "reserved is not empty");
        blob.splice(pos..pos + 4, *b"\0\0\0\x01x");
        let sig = SshSig::decode(&mut Decoder::new(blob.as_slice()).unwrap()).unwrap();
        assert_eq!(sig.reserved(), b"x");
        let sig = sig.to_pem(LineEnding::LF).unwrap();
        assert!(verify(key, sig.as_bytes(), MESSAGE).unwrap());
    }

    /// Some agents strip the leading zero of an RSA signature. `ssh-keygen`
    /// always pads it to the modulus size, but OpenSSH left-pads it and
    /// accepts it, and so does binstall.
    #[test]
    fn short_rsa_signature() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("key")
            .into_os_string()
            .into_string()
            .unwrap();
        ssh_keygen(
            &["-q", "-N", "", "-t", "rsa", "-b", "2048", "-f", &path],
            b"",
        );
        let key = std::fs::read_to_string(format!("{path}.pub")).unwrap();
        // About 1 in 256 signatures starts with a zero byte.
        let (message, sig) = (0..)
            .find_map(|i| {
                let message = format!("{i}").into_bytes();
                let sig = ssh_keygen(&["-Y", "sign", "-n", "file", "-f", &path], &message);
                let sig = SshSig::from_pem(sig).unwrap();
                (sig.signature_bytes()[0] == 0).then_some((message, sig))
            })
            .unwrap();
        let short = Signature::new(sig.algorithm(), &sig.signature_bytes()[1..]).unwrap();
        let short = SshSig::new(
            sig.public_key().clone(),
            sig.namespace(),
            sig.hash_alg(),
            short,
        )
        .unwrap()
        .to_pem(LineEnding::LF)
        .unwrap();
        assert!(verify(&key, short.as_bytes(), &message).unwrap());
        assert!(!verify(&key, short.as_bytes(), MESSAGE).unwrap());
    }

    /// Any line wrapping is read, as OpenSSH does.
    #[test]
    fn rewrapped() {
        let (key, sig) = fixture("ed25519");
        let sig = std::str::from_utf8(sig).unwrap();
        let body: String = sig.lines().filter(|l| !l.starts_with("-----")).collect();
        for width in [64, 76] {
            let lines: Vec<_> = body
                .as_bytes()
                .chunks(width)
                .map(|l| std::str::from_utf8(l).unwrap())
                .collect();
            let sig = format!(
                "-----BEGIN SSH SIGNATURE-----\n{}\n-----END SSH SIGNATURE-----\n",
                lines.join("\n")
            );
            assert!(verify(key, sig.as_bytes(), MESSAGE).unwrap(), "{width}");
        }
        let crlf = sig.replace('\n', "\r\n");
        assert!(verify(key, crlf.as_bytes(), MESSAGE).unwrap());
    }

    /// Security keys are refused before the package is downloaded.
    #[test]
    fn security_key() {
        // Refused before verification, so needs no real key or signature.
        let key = KeyData::SkEd25519(SkEd25519::new(Ed25519PublicKey([1; 32]), "ssh:"));
        let sig = Signature::new(Algorithm::SkEd25519, [1; 64 + 5]).unwrap();
        let sig = SshSig::new(key.clone(), NAMESPACE, HashAlg::Sha512, sig)
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap();
        let key = PublicKey::new(key, "").to_openssh().unwrap();
        assert!(SshVerifier::new(&key, sig.as_bytes()).is_err());
    }

    #[test]
    fn weak_keys() {
        let weak = |name| {
            let key = PublicKey::from_openssh(fixture(name).0.trim()).unwrap();
            weak_key(key.key_data())
        };
        assert_eq!(weak("ed25519").as_deref(), Some("an Ed25519"));
        assert_eq!(weak("ecdsa256").as_deref(), Some("a P-256"));
        assert_eq!(weak("rsa1024").as_deref(), Some("a 1024-bit RSA"));
        for name in ["ecdsa384", "ecdsa521", "rsa"] {
            assert_eq!(weak(name), None, "{name}");
        }
    }

    /// An RSA key and signature of `bits`, refused or not before
    /// verification, so the signature is not a real one.
    fn crafted_rsa(bits: usize) -> (String, String) {
        let mut n = vec![0xff; bits / 8];
        n[0] = 0x80;
        let key = KeyData::Rsa(
            RsaPublicKey::new(
                ssh_key::Mpint::from_bytes(&[1, 0, 1]).unwrap(),
                ssh_key::Mpint::from_bytes(&[&[0][..], &n].concat()).unwrap(),
            )
            .unwrap(),
        );
        let sig = Signature::new(
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha512),
            },
            n,
        )
        .unwrap();
        let sig = SshSig::new(key.clone(), NAMESPACE, HashAlg::Sha512, sig)
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap();
        (PublicKey::new(key, "").to_openssh().unwrap(), sig)
    }

    #[test]
    fn rsa_key_size() {
        let (key, sig) = fixture("rsa1024");
        assert!(SshVerifier::new(key, sig).is_err());
        let (key, sig) = crafted_rsa(8192);
        assert!(SshVerifier::new(&key, sig.as_bytes()).is_ok());
        let (key, sig) = crafted_rsa(8200);
        assert!(SshVerifier::new(&key, sig.as_bytes()).is_err());
    }

    /// The largest RSA keys are verified too. Not a fixture, as making the key
    /// takes seconds.
    #[test]
    fn rsa8192() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("key")
            .into_os_string()
            .into_string()
            .unwrap();
        ssh_keygen(
            &["-q", "-N", "", "-t", "rsa", "-b", "8192", "-f", &path],
            b"",
        );
        let key = std::fs::read_to_string(format!("{path}.pub")).unwrap();
        let sig = ssh_keygen(&["-Y", "sign", "-n", "file", "-f", &path], MESSAGE);
        assert!(verify(&key, sig.as_bytes(), MESSAGE).unwrap());
        assert!(!verify(&key, sig.as_bytes(), b"tampered").unwrap());
    }

    /// The post-quantum hybrid. Signed with `ssh-key`, since only OpenSSH 10.6
    /// and newer make these keys; with `ssh-keygen` too where it can.
    #[test]
    fn mldsa44_ed25519() {
        let keypair = MlDsa44Ed25519Keypair::from_seed(&[42; 64]).unwrap();
        let key_data = KeyData::from(keypair.public.clone());
        let key = PublicKey::new(key_data.clone(), "").to_openssh().unwrap();
        let sig = ssh_key::PrivateKey::from(keypair)
            .sign(NAMESPACE, HashAlg::Sha512, MESSAGE)
            .unwrap()
            .to_pem(LineEnding::LF)
            .unwrap();
        assert!(verify(&key, sig.as_bytes(), MESSAGE).unwrap());
        assert!(!verify(&key, sig.as_bytes(), b"tampered").unwrap());
        assert_eq!(weak_key(&key_data), None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("key")
            .into_os_string()
            .into_string()
            .unwrap();
        let made = Command::new("ssh-keygen")
            .args(["-q", "-N", "", "-t", "mldsa44-ed25519", "-f", &path])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        if made {
            let key = std::fs::read_to_string(format!("{path}.pub")).unwrap();
            let sig = ssh_keygen(&["-Y", "sign", "-n", "file", "-f", &path], MESSAGE);
            assert!(verify(&key, sig.as_bytes(), MESSAGE).unwrap());
        } else {
            eprintln!("ssh-keygen can't make mldsa44-ed25519 keys, skipped it");
        }
    }
}
