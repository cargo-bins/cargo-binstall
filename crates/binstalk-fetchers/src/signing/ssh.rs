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
use tracing::{error, trace};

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
            error!("Package public key is not a valid OpenSSH public key: {err}");
            FetchError::InvalidSignature
        })?;

        trace!(?signature, "parsing ssh signature");
        let pem = rewrap(signature);
        let signature = SshSig::from_pem(pem.as_deref().unwrap_or(signature)).map_err(|err| {
            error!("Signature file is not a valid SSH signature: {err}");
            FetchError::InvalidSignature
        })?;

        if signature.public_key() != key.key_data() {
            error!("Signature was made by a different SSH key than the package's public key");
            return Err(FetchError::InvalidSignature);
        }
        if signature.namespace() != NAMESPACE {
            error!(
                "Signature has namespace {:?}, expected \"file\" (`ssh-keygen -Y sign -n file`)",
                signature.namespace()
            );
            return Err(FetchError::InvalidSignature);
        }

        if !matches!(signature.hash_alg(), HashAlg::Sha256 | HashAlg::Sha512) {
            error!(
                "Signature uses unsupported hash algorithm {}",
                signature.hash_alg()
            );
            return Err(FetchError::InvalidSignature);
        }

        let mut sig = signature.signature().clone();
        match key.key_data() {
            KeyData::Ed25519(_) | KeyData::Ecdsa(_) | KeyData::MlDsa44Ed25519(_) => (),
            KeyData::Rsa(rsa) => {
                let bits = rsa_bits(rsa);
                // The `rsa` crate verifies keys of at most 8192 bits.
                if !(2048..=8192).contains(&bits) {
                    error!("RSA key has {bits} bits, only 2048 to 8192 are supported");
                    return Err(FetchError::InvalidSignature);
                }
                // Like OpenSSH, left-pad a signature shorter than the modulus.
                let (len, data) = (bits.div_ceil(8), sig.as_bytes());
                if data.len() < len {
                    let mut padded = vec![0; len - data.len()];
                    padded.extend_from_slice(data);
                    sig = Signature::new(sig.algorithm(), padded)
                        .map_err(|_| FetchError::InvalidSignature)?;
                }
            }
            _ => {
                error!("Unsupported SSH key type {}", key.algorithm());
                return Err(FetchError::InvalidSignature);
            }
        }

        Ok(Self {
            key,
            hash_alg: signature.hash_alg(),
            signature: sig,
        })
    }

    pub fn data_verifier(&self) -> Box<dyn DataVerifier + '_> {
        let hasher: Box<dyn DynDigest + Send + Sync> = match self.hash_alg {
            HashAlg::Sha256 => Box::new(Sha256::default()),
            // `new` only accepts SHA-256 and SHA-512.
            _ => Box::new(Sha512::default()),
        };
        Box::new(SshDataVerifier {
            verifier: self,
            hasher: Some(hasher),
        })
    }

    /// What is weak about the key, if anything, and what to use instead.
    pub fn weak_key(&self) -> Option<String> {
        weak_key(self.key.key_data())
            .map(|weak| format!("{weak} key; a P-384, P-521 or post-quantum key is recommended"))
    }

    pub fn info(&self) -> String {
        format!(
            "{} key {}",
            self.key.algorithm(),
            self.key.fingerprint(HashAlg::Sha256)
        )
    }

    /// Verify the signature over the message whose hash is `message_hash`.
    fn verify(&self, message_hash: &[u8]) -> bool {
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

        let result = self.key.key_data().verify(&signed, &self.signature);
        if let Err(err) = &result {
            error!("SSH signature does not match the package: {err}");
        }
        result.is_ok()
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

struct SshDataVerifier<'a> {
    verifier: &'a SshVerifier,
    hasher: Option<Box<dyn DynDigest + Send + Sync>>,
}

impl DataVerifier for SshDataVerifier<'_> {
    fn update(&mut self, data: &Bytes) {
        if let Some(hasher) = &mut self.hasher {
            hasher.update(data);
        }
    }

    fn validate(&mut self) -> bool {
        self.hasher
            .take()
            .is_some_and(|hasher| self.verifier.verify(&hasher.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixtures made with OpenSSH's `ssh-keygen -Y sign -n file`, see
    /// `tests/ssh/generate.py`.
    const MESSAGE: &[u8] = include_bytes!("../../tests/ssh/message");

    fn verify(key: &str, signature: &[u8], message: &[u8]) -> Result<bool, FetchError> {
        let verifier = SshVerifier::new(key, signature)?;
        let mut data_verifier = verifier.data_verifier();
        // Feed in two chunks to exercise the streaming path.
        let (a, b) = message.split_at(message.len() / 2);
        data_verifier.update(&Bytes::copy_from_slice(a));
        data_verifier.update(&Bytes::copy_from_slice(b));
        Ok(data_verifier.validate())
    }

    macro_rules! fixture {
        ($name:literal) => {
            (
                include_str!(concat!("../../tests/ssh/", $name, ".pub")),
                include_bytes!(concat!("../../tests/ssh/", $name, ".sig")).as_slice(),
            )
        };
    }

    const FIXTURES: &[(&str, &[u8])] = &[
        fixture!("ed25519"),
        fixture!("ecdsa256"),
        fixture!("ecdsa384"),
        fixture!("ecdsa521"),
        fixture!("rsa"),
        fixture!("rsa8192"),
        fixture!("rsa-sha256"),
        // An RSA signature one byte shorter than the modulus, left-padded.
        fixture!("rsa-short"),
        // A post-quantum hybrid.
        fixture!("mldsa44-ed25519"),
    ];

    #[test]
    fn valid_signatures() {
        for (key, sig) in FIXTURES {
            assert!(verify(key, sig, MESSAGE).unwrap(), "{key}");
        }
    }

    /// Keys and signatures made now by the `ssh-keygen` on `PATH`, as a
    /// package author would.
    #[test]
    fn ssh_keygen() {
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let message = dir.path().join("message");
        std::fs::write(&message, MESSAGE).unwrap();
        for (name, args) in [
            ("ed25519", &["-t", "ed25519"][..]),
            ("ecdsa256", &["-t", "ecdsa", "-b", "256"]),
            ("ecdsa384", &["-t", "ecdsa", "-b", "384"]),
            ("ecdsa521", &["-t", "ecdsa", "-b", "521"]),
            ("rsa", &["-t", "rsa", "-b", "3072"]),
        ] {
            let key = dir.path().join(name);
            let run = |command: &mut Command| {
                let status = command.stdin(Stdio::null()).status().unwrap();
                assert!(status.success(), "{name}: {command:?} failed");
            };
            run(Command::new("ssh-keygen")
                .args(["-q", "-N", ""])
                .args(args)
                .arg("-f")
                .arg(&key));
            run(Command::new("ssh-keygen")
                .args(["-q", "-Y", "sign", "-n", "file", "-f"])
                .arg(&key)
                .arg(&message));

            let pubkey = std::fs::read_to_string(key.with_extension("pub")).unwrap();
            // Taken out, or the next key's `ssh-keygen` would ask to overwrite it.
            let sig_path = message.with_extension("sig");
            let sig = std::fs::read(&sig_path).unwrap();
            std::fs::remove_file(sig_path).unwrap();
            assert!(verify(&pubkey, &sig, MESSAGE).unwrap(), "{name}");
            let mut tampered = MESSAGE.to_vec();
            tampered.push(b'!');
            assert!(!verify(&pubkey, &sig, &tampered).unwrap(), "{name}");
        }
    }

    #[test]
    fn tampered_message() {
        let mut message = MESSAGE.to_vec();
        message.push(b'!');
        for (key, sig) in FIXTURES {
            assert!(!verify(key, sig, &message).unwrap(), "{key}");
        }
    }

    #[test]
    fn info() {
        let (key, sig) = fixture!("ed25519");
        let info = SshVerifier::new(key, sig).unwrap().info();
        let expected = include_str!("../../tests/ssh/ed25519.fingerprint");
        assert_eq!(info, format!("ssh-ed25519 key {}", expected.trim()));
    }

    #[test]
    fn wrong_key() {
        let (key, _) = fixture!("ed25519");
        let (_, sig) = fixture!("ecdsa256");
        assert!(SshVerifier::new(key, sig).is_err());
    }

    #[test]
    fn wrong_namespace() {
        let (key, _) = fixture!("ed25519");
        let sig = include_bytes!("../../tests/ssh/ed25519-git-namespace.sig");
        assert!(SshVerifier::new(key, sig).is_err());
    }

    #[test]
    fn mismatched_key_type() {
        let (key, sig) = fixture!("ed25519");
        let key = key.replacen("ssh-ed25519", "ssh-rsa", 1);
        assert!(SshVerifier::new(&key, sig).is_err());
    }

    #[test]
    fn malformed() {
        let (key, _) = fixture!("ed25519");
        assert!(SshVerifier::new(key, b"").is_err());
        assert!(
            SshVerifier::new(
                key,
                b"-----BEGIN SSH SIGNATURE-----\n-----END SSH SIGNATURE-----"
            )
            .is_err()
        );
        assert!(SshVerifier::new("ssh-ed25519 !!!", fixture!("ed25519").1).is_err());
    }

    /// OpenSSH ignores the reserved field of the signature, and so does
    /// binstall: `ed25519-reserved.sig` is `ed25519.sig` with it set to `x`.
    #[test]
    fn reserved_is_ignored() {
        let (key, _) = fixture!("ed25519");
        let sig = include_bytes!("../../tests/ssh/ed25519-reserved.sig");
        assert!(verify(key, sig, MESSAGE).unwrap());
    }

    /// Any line wrapping is read, as OpenSSH does.
    #[test]
    fn rewrapped() {
        let (key, sig) = fixture!("ed25519");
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
        let (key, sig) = fixture!("sk-ed25519");
        assert!(SshSig::from_pem(sig).is_ok());
        assert!(SshVerifier::new(key, sig).is_err());
    }

    #[test]
    fn weak_keys() {
        let weak = |pubkey| weak_key(PublicKey::from_openssh(pubkey).unwrap().key_data());
        let key = |name: &str| {
            match name {
                "ed25519" => include_str!("../../tests/ssh/ed25519.pub"),
                "ecdsa256" => include_str!("../../tests/ssh/ecdsa256.pub"),
                "ecdsa384" => include_str!("../../tests/ssh/ecdsa384.pub"),
                "ecdsa521" => include_str!("../../tests/ssh/ecdsa521.pub"),
                "rsa" => include_str!("../../tests/ssh/rsa.pub"),
                "rsa-short" => include_str!("../../tests/ssh/rsa-short.pub"),
                "mldsa44-ed25519" => include_str!("../../tests/ssh/mldsa44-ed25519.pub"),
                _ => unreachable!(),
            }
            .trim()
        };
        assert_eq!(weak(key("ed25519")).as_deref(), Some("an Ed25519"));
        assert_eq!(weak(key("ecdsa256")).as_deref(), Some("a P-256"));
        assert_eq!(weak(key("rsa-short")).as_deref(), Some("a 2048-bit RSA"));
        for name in ["ecdsa384", "ecdsa521", "rsa", "mldsa44-ed25519"] {
            assert_eq!(weak(key(name)), None, "{name}");
        }
    }

    #[test]
    fn rsa_key_size() {
        for (key, sig) in [fixture!("rsa1024"), fixture!("rsa8200")] {
            assert!(SshVerifier::new(key, sig).is_err(), "{key}");
        }
    }
}
