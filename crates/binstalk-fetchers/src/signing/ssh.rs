//! [sshsig] signatures, as made by `ssh-keygen -Y sign -n file`, verified
//! with aws-lc.
//!
//! [sshsig]: https://github.com/openssh/openssh-portable/blob/master/PROTOCOL.sshsig

use aws_lc_rs::{
    digest,
    signature::{
        ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED, ECDSA_P521_SHA512_FIXED, ED25519,
        ML_DSA_44, ParsedPublicKey, PqdsaVerifier, RSA_PKCS1_2048_8192_SHA256,
        RSA_PKCS1_2048_8192_SHA512, RsaPublicKeyComponents, UnparsedPublicKey,
    },
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use tracing::trace;

use super::{
    Verified,
    hashing::Hashing,
    weak_key::{WeakKey, rsa_bits},
};
use crate::FetchError;

/// The namespace binstall accepts. `ssh-keygen` documents `file` as the
/// namespace for signing files, and checking it stops a signature made for
/// another purpose (a git commit, say) from being reused for a package.
const NAMESPACE: &str = "file";

pub struct SshVerifier {
    /// The key as SSH encodes it, which its fingerprint is a hash of.
    blob: Vec<u8>,
    key: Key,
    hash: Hash,
    signature: Signature,
}

/// The keys binstall verifies signatures of.
#[derive(PartialEq)]
enum Key {
    Ed25519(Vec<u8>),
    /// The curve, and the key as an uncompressed SEC1 point.
    Ecdsa(Curve, Vec<u8>),
    /// The exponent and modulus, without leading zeros.
    Rsa {
        e: Vec<u8>,
        n: Vec<u8>,
    },
    /// The post-quantum hybrid of OpenSSH 10.6: the ML-DSA-44 key, then the
    /// Ed25519 key, as [draft-ietf-sshm-composite-sigs] lays them out.
    ///
    /// [draft-ietf-sshm-composite-sigs]: https://www.ietf.org/archive/id/draft-ietf-sshm-composite-sigs-01.html
    MlDsa44Ed25519(Vec<u8>),
}

#[derive(Clone, Copy, PartialEq)]
enum Curve {
    P256,
    P384,
    P521,
}

#[derive(Clone, Copy)]
enum Hash {
    Sha256,
    Sha512,
}

/// A signature, in the form aws-lc verifies.
struct Signature {
    bytes: Vec<u8>,
    /// For an RSA key: whether it hashes with SHA-512 rather than SHA-256.
    rsa_sha512: bool,
}

/// ML-DSA-44 key and signature sizes, from FIPS 204.
const MLDSA44_KEY: usize = 1312;
const MLDSA44_SIGNATURE: usize = 2420;

impl SshVerifier {
    pub fn new(pubkey: &str, signature: &[u8]) -> Result<Self, FetchError> {
        trace!(key=?pubkey, "parsing ssh public key");
        let (blob, key) = parse_public_key(pubkey).map_err(|err| {
            FetchError::invalid_signature(format_args!(
                "Package public key is not a valid OpenSSH public key: {err}"
            ))
        })?;
        if let Key::Rsa { n, .. } = &key {
            let bits = rsa_bits(n);
            // aws-lc verifies keys of 2048 to 8192 bits.
            if !(2048..=8192).contains(&bits) {
                return Err(FetchError::invalid_signature(format_args!(
                    "RSA key has {bits} bits, only 2048 to 8192 are supported"
                )));
            }
        }

        trace!(?signature, "parsing ssh signature");
        let invalid = |err: &dyn std::fmt::Display| {
            FetchError::invalid_signature(format_args!(
                "Signature file is not a valid SSH signature: {err}"
            ))
        };
        let sig_blob = decode_pem(signature).ok_or_else(|| invalid(&"no PEM-armored base64"))?;
        let signature = SshSig::parse(&sig_blob).map_err(|err| invalid(&err))?;

        // Compared as keys, as OpenSSH does: the same key can be encoded
        // differently, e.g. an RSA mpint with an extra leading zero.
        let signer = Key::parse(signature.public_key)
            .map_err(|err| invalid(&format_args!("its public key is invalid: {err}")))?;
        if signer != key {
            return Err(FetchError::invalid_signature(
                "Signature was made by a different SSH key than the package's public key",
            ));
        }
        if signature.namespace != NAMESPACE.as_bytes() {
            return Err(FetchError::invalid_signature(format_args!(
                "Signature has namespace {:?}, expected \"file\" (`ssh-keygen -Y sign -n file`)",
                String::from_utf8_lossy(signature.namespace)
            )));
        }
        let hash = match signature.hash_algorithm {
            b"sha256" => Hash::Sha256,
            b"sha512" => Hash::Sha512,
            other => {
                return Err(FetchError::invalid_signature(format_args!(
                    "Signature uses unsupported hash algorithm {}",
                    String::from_utf8_lossy(other)
                )));
            }
        };

        let signature = key
            .signature(signature.algorithm, signature.signature)
            .map_err(|err| invalid(&err))?;

        Ok(Self {
            blob,
            key,
            hash,
            signature,
        })
    }

    pub fn data_verifier(&self) -> SshDataVerifier<'_> {
        let algorithm = match self.hash {
            Hash::Sha256 => &digest::SHA256,
            Hash::Sha512 => &digest::SHA512,
        };
        Hashing::new(self, algorithm)
    }

    /// What is weak about the key, if anything, and what to use instead.
    pub fn weak_key(&self) -> Option<String> {
        self.key
            .weak()
            .map(|weak| weak.warning(self.fingerprint(), "a P-384, P-521 or post-quantum"))
    }

    pub fn info(&self) -> String {
        format!("{} key {}", self.key.name(), self.fingerprint())
    }

    /// The key's fingerprint, as `ssh-keygen -l` shows it.
    fn fingerprint(&self) -> String {
        let hash = digest::digest(&digest::SHA256, &self.blob);
        format!("SHA256:{}", STANDARD_NO_PAD.encode(hash))
    }

    /// Verify the signature over the message whose hash is `message_hash`.
    fn verify(&self, message_hash: &[u8]) -> Result<(), FetchError> {
        // What sshsig signs: the magic, then namespace, reserved (signed
        // empty whatever the signature holds, as OpenSSH does), hash
        // algorithm and message hash as SSH strings.
        let hash = match self.hash {
            Hash::Sha256 => "sha256",
            Hash::Sha512 => "sha512",
        };
        let mut signed = b"SSHSIG".to_vec();
        for field in [NAMESPACE.as_bytes(), b"", hash.as_bytes(), message_hash] {
            signed.extend_from_slice(&u32::try_from(field.len()).unwrap().to_be_bytes());
            signed.extend_from_slice(field);
        }

        self.key.verify(&signed, &self.signature).ok_or_else(|| {
            FetchError::invalid_signature("SSH signature does not match the package")
        })
    }
}

/// An OpenSSH public key line: type, base64 key, and an optional comment.
/// Returns the key as SSH encodes it, and the key.
fn parse_public_key(line: &str) -> Result<(Vec<u8>, Key), String> {
    let mut fields = line.split_ascii_whitespace();
    let (Some(algorithm), Some(base64)) = (fields.next(), fields.next()) else {
        return Err("expected a key type and a base64 key".into());
    };
    let blob = STANDARD
        .decode(base64)
        .map_err(|err| format!("invalid base64: {err}"))?;
    let key = Key::parse(&blob)?;
    if key.name() != algorithm {
        return Err(format!(
            "{algorithm} line holds a key of type {}",
            key.name()
        ));
    }
    Ok((blob, key))
}

/// The base64 inside the PEM armor of `signature`. OpenSSH reads any line
/// wrapping, and so does binstall.
fn decode_pem(signature: &[u8]) -> Option<Vec<u8>> {
    let body = signature
        .trim_ascii()
        .strip_prefix(b"-----BEGIN SSH SIGNATURE-----")?
        .strip_suffix(b"-----END SSH SIGNATURE-----")?;
    let base64: Vec<u8> = body
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    STANDARD.decode(base64).ok()
}

/// The fields of an sshsig signature, as [PROTOCOL.sshsig] lays them out.
///
/// [PROTOCOL.sshsig]: https://github.com/openssh/openssh-portable/blob/master/PROTOCOL.sshsig
struct SshSig<'a> {
    public_key: &'a [u8],
    namespace: &'a [u8],
    hash_algorithm: &'a [u8],
    /// The signature's type, e.g. `rsa-sha2-512`.
    algorithm: &'a str,
    signature: &'a [u8],
}

impl<'a> SshSig<'a> {
    fn parse(blob: &'a [u8]) -> Result<Self, String> {
        const TRUNCATED: &str = "truncated or malformed";
        let mut r = Reader(blob.strip_prefix(b"SSHSIG").ok_or("no SSHSIG magic")?);
        // As OpenSSH, accept any version up to the current one.
        let version = r.u32().ok_or(TRUNCATED)?;
        if version > 1 {
            return Err(format!("unsupported version {version}"));
        }
        let public_key = r.slice().ok_or(TRUNCATED)?;
        let namespace = r.slice().ok_or(TRUNCATED)?;
        // Reserved: OpenSSH ignores it, as it isn't signed.
        r.slice().ok_or(TRUNCATED)?;
        let hash_algorithm = r.slice().ok_or(TRUNCATED)?;
        let mut signature = Reader(r.slice().ok_or(TRUNCATED)?);
        r.finish().ok_or("trailing data")?;
        let algorithm = signature.str().ok_or(TRUNCATED)?;
        let sig = signature.slice().ok_or(TRUNCATED)?;
        signature.finish().ok_or("trailing data in the signature")?;
        Ok(Self {
            public_key,
            namespace,
            hash_algorithm,
            algorithm,
            signature: sig,
        })
    }
}

/// Reads the SSH wire encoding ([RFC 4251 section 5]).
///
/// [RFC 4251 section 5]: https://www.rfc-editor.org/rfc/rfc4251#section-5
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn u32(&mut self) -> Option<u32> {
        let (int, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(u32::from_be_bytes(*int))
    }

    /// A length-prefixed byte slice, which RFC 4251 calls a string.
    fn slice(&mut self) -> Option<&'a [u8]> {
        let len = usize::try_from(self.u32()?).ok()?;
        let (slice, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(slice)
    }

    fn str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.slice()?).ok()
    }

    /// A slice of exactly `len` bytes.
    fn sized(&mut self, len: usize) -> Option<&'a [u8]> {
        self.slice().filter(|slice| slice.len() == len)
    }

    /// A positive mpint, without leading zeros: never empty, as zero is no
    /// valid RSA or ECDSA integer.
    fn mpint(&mut self) -> Option<&'a [u8]> {
        let int = self.slice()?;
        if int.first().is_some_and(|b| b & 0x80 != 0) {
            return None;
        }
        let int = &int[int.iter().take_while(|&&b| b == 0).count()..];
        (!int.is_empty()).then_some(int)
    }

    fn finish(self) -> Option<()> {
        self.0.is_empty().then_some(())
    }
}

impl Curve {
    /// The SSH key type of the curve's keys.
    fn key_type(self) -> &'static str {
        match self {
            Self::P256 => "ecdsa-sha2-nistp256",
            Self::P384 => "ecdsa-sha2-nistp384",
            Self::P521 => "ecdsa-sha2-nistp521",
        }
    }

    /// The size of a coordinate, and of `r` and `s` in a signature.
    fn size(self) -> usize {
        match self {
            Self::P256 => 32,
            Self::P384 => 48,
            Self::P521 => 66,
        }
    }
}

impl Key {
    /// Parses the SSH encoding of a key.
    fn parse(blob: &[u8]) -> Result<Self, String> {
        let mut r = Reader(blob);
        let algorithm = r.str().ok_or("malformed key")?;
        let key = match algorithm {
            "ssh-ed25519" => r.sized(32).map(|key| Self::Ed25519(key.to_vec())),
            "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521" => {
                let curve = match r.str() {
                    Some("nistp256") => Some(Curve::P256),
                    Some("nistp384") => Some(Curve::P384),
                    Some("nistp521") => Some(Curve::P521),
                    _ => None,
                };
                // As OpenSSH writes it: uncompressed, on the curve the type names.
                curve
                    .filter(|curve| curve.key_type() == algorithm)
                    .and_then(|curve| {
                        let point = r.sized(1 + 2 * curve.size())?;
                        (point[0] == 4).then(|| Self::Ecdsa(curve, point.to_vec()))
                    })
            }
            "ssh-rsa" => r.mpint().zip(r.mpint()).map(|(e, n)| Self::Rsa {
                e: e.to_vec(),
                n: n.to_vec(),
            }),
            "ssh-mldsa44-ed25519" => r
                .sized(MLDSA44_KEY + 32)
                .map(|key| Self::MlDsa44Ed25519(key.to_vec())),
            _ => return Err(format!("unsupported SSH key type {algorithm}")),
        };
        key.filter(|_| r.finish().is_some())
            .ok_or_else(|| format!("malformed {algorithm} key"))
    }

    /// The key's SSH type, e.g. `ssh-ed25519`.
    fn name(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => "ssh-ed25519",
            Self::Ecdsa(curve, _) => curve.key_type(),
            Self::Rsa { .. } => "ssh-rsa",
            Self::MlDsa44Ed25519(_) => "ssh-mldsa44-ed25519",
        }
    }

    /// Checks that `signature`, of the type named `algorithm`, is one this
    /// key can make, and returns it in the form aws-lc verifies.
    fn signature(&self, algorithm: &str, signature: &[u8]) -> Result<Signature, String> {
        let wrong_type = || format!("{algorithm} signature for a key of type {}", self.name());
        let sized = |len| {
            (signature.len() == len)
                .then(|| signature.to_vec())
                .ok_or_else(|| format!("{algorithm} signature is not {len} bytes long"))
        };
        let bytes = match self {
            Self::Rsa { n, .. } => {
                let rsa_sha512 = match algorithm {
                    "rsa-sha2-256" => false,
                    "rsa-sha2-512" => true,
                    "ssh-rsa" => return Err("ssh-rsa (SHA-1) signatures are not supported".into()),
                    _ => return Err(wrong_type()),
                };
                // Like OpenSSH, left-pad a signature shorter than the modulus.
                let pad = n
                    .len()
                    .checked_sub(signature.len())
                    .ok_or("RSA signature is longer than the key")?;
                return Ok(Signature {
                    bytes: [&vec![0; pad][..], signature].concat(),
                    rsa_sha512,
                });
            }
            _ if algorithm != self.name() => return Err(wrong_type()),
            Self::Ed25519(_) => sized(64)?,
            Self::MlDsa44Ed25519(_) => sized(MLDSA44_SIGNATURE + 64)?,
            // `r` and `s` as mpints, which aws-lc takes padded to the
            // curve's size.
            Self::Ecdsa(curve, _) => {
                let size = curve.size();
                let mut r = Reader(signature);
                let mut fixed = Vec::with_capacity(2 * size);
                for _ in 0..2 {
                    let int = r
                        .mpint()
                        .filter(|int| int.len() <= size)
                        .ok_or("invalid ECDSA signature")?;
                    fixed.resize(fixed.len() + size - int.len(), 0);
                    fixed.extend_from_slice(int);
                }
                r.finish().ok_or("invalid ECDSA signature")?;
                fixed
            }
        };
        Ok(Signature {
            bytes,
            rsa_sha512: false,
        })
    }

    fn verify(&self, message: &[u8], signature: &Signature) -> Option<()> {
        let bytes = &signature.bytes;
        match self {
            Self::Ed25519(key) => UnparsedPublicKey::new(&ED25519, key)
                .verify(message, bytes)
                .ok(),
            Self::Ecdsa(curve, point) => {
                let algorithm = match curve {
                    Curve::P256 => &ECDSA_P256_SHA256_FIXED,
                    Curve::P384 => &ECDSA_P384_SHA384_FIXED,
                    Curve::P521 => &ECDSA_P521_SHA512_FIXED,
                };
                UnparsedPublicKey::new(algorithm, point)
                    .verify(message, bytes)
                    .ok()
            }
            Self::Rsa { e, n } => {
                let params = if signature.rsa_sha512 {
                    &RSA_PKCS1_2048_8192_SHA512
                } else {
                    &RSA_PKCS1_2048_8192_SHA256
                };
                RsaPublicKeyComponents { n, e }
                    .verify(params, message, bytes)
                    .ok()
            }
            Self::MlDsa44Ed25519(key) => verify_mldsa44_ed25519(key, message, bytes),
        }
    }

    /// What is weak about the key, if anything: such keys are accepted with
    /// a warning.
    fn weak(&self) -> Option<WeakKey> {
        match self {
            Self::Ed25519(_) => Some(WeakKey::Ed25519),
            Self::Ecdsa(curve, _) => (*curve == Curve::P256).then_some(WeakKey::P256),
            Self::Rsa { n, .. } => WeakKey::rsa(rsa_bits(n)),
            Self::MlDsa44Ed25519(_) => None,
        }
    }
}

/// Both halves of the hybrid must verify, each over the same message
/// representative `M'`, as [draft-ietf-sshm-composite-sigs] specifies:
///
/// ```text
/// M' = "CompositeAlgorithmSignatures2025" || label || 0 || SHA-512(message)
/// ```
///
/// where the 0 is the length of the empty context SSH uses. ML-DSA-44 also
/// takes the label as its FIPS 204 context.
///
/// [draft-ietf-sshm-composite-sigs]: https://www.ietf.org/archive/id/draft-ietf-sshm-composite-sigs-01.html
fn verify_mldsa44_ed25519(key: &[u8], message: &[u8], signature: &[u8]) -> Option<()> {
    const LABEL: &[u8] = b"COMPSIG-MLDSA44-Ed25519-SHA512";
    let representative = [
        &b"CompositeAlgorithmSignatures2025"[..],
        LABEL,
        &[0],
        digest::digest(&digest::SHA512, message).as_ref(),
    ]
    .concat();
    let (mldsa_key, ed25519_key) = key.split_at(MLDSA44_KEY);
    let (mldsa_sig, ed25519_sig) = signature.split_at(MLDSA44_SIGNATURE);
    let mldsa_key = ParsedPublicKey::new(&ML_DSA_44, mldsa_key).ok()?;
    PqdsaVerifier::new(&mldsa_key)
        .ok()?
        .verify_with_context(&representative, LABEL, mldsa_sig)
        .ok()?;
    UnparsedPublicKey::new(&ED25519, ed25519_key)
        .verify(&representative, ed25519_sig)
        .ok()
}

pub type SshDataVerifier<'a> = Hashing<'a, SshVerifier>;

impl SshDataVerifier<'_> {
    pub fn finish(self) -> Result<Verified, FetchError> {
        let (verifier, digest) = self.into_parts();
        verifier.verify(digest.as_ref())?;
        Ok(Verified {
            info: verifier.info(),
            weak_key: verifier.weak_key(),
        })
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

    use binstalk_downloader::download::DataVerifier;
    use bytes::Bytes;
    use ssh_key::{
        Algorithm, HashAlg, LineEnding, PublicKey, Signature, SshSig,
        encoding::{Decode, Decoder, Encode},
        private::MlDsa44Ed25519Keypair,
        public::{Ed25519PublicKey, KeyData, RsaPublicKey, SkEd25519},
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

    fn verify(key: &str, signature: &[u8], message: &[u8]) -> Result<bool, FetchError> {
        let verifier = SshVerifier::new(key, signature)?;
        let mut data_verifier = verifier.data_verifier();
        // Feed in two chunks to exercise the streaming path.
        let (a, b) = message.split_at(message.len() / 2);
        data_verifier.update(&Bytes::copy_from_slice(a));
        data_verifier.update(&Bytes::copy_from_slice(b));
        Ok(data_verifier.finish().is_ok())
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

    /// Cross-checks with `ssh-keygen -Y check-novalidate` and with ssh-key,
    /// which binstall used before: each signature, with one bit changed in
    /// every third byte or emptied, must be accepted or refused as both do.
    #[test]
    fn cross_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sig");
        let openssh = |sig: &[u8]| {
            std::fs::write(&path, sig).unwrap();
            let mut child = Command::new("ssh-keygen")
                .args(["-q", "-Y", "check-novalidate", "-n", "file", "-s"])
                .arg(&path)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            // ssh-keygen exits without reading the message when it can't
            // parse the signature.
            let _ = child.stdin.take().unwrap().write_all(MESSAGE);
            child.wait().unwrap().success()
        };
        let ssh_key = |key: &PublicKey, sig: &[u8]| {
            SshSig::from_pem(sig).is_ok_and(|sig| key.verify(NAMESPACE, MESSAGE, &sig).is_ok())
        };

        for name in VALID {
            let (key, sig) = fixture(name);
            let public_key = PublicKey::from_openssh(key).unwrap();
            assert!(openssh(sig) && ssh_key(&public_key, sig), "{name}");
            let blob = decode_pem(sig).unwrap();
            // Every third byte, to keep the number of ssh-keygen runs down.
            for i in (0..blob.len()).step_by(3).chain([blob.len()]) {
                let mut blob = blob.clone();
                match blob.get_mut(i) {
                    Some(b) => *b ^= 1,
                    None => blob.clear(),
                }
                let sig = format!(
                    "-----BEGIN SSH SIGNATURE-----\n{}\n-----END SSH SIGNATURE-----\n",
                    STANDARD.encode(&blob)
                );
                let sig = sig.as_bytes();
                let ours = verify(key, sig, MESSAGE).unwrap_or(false);
                assert_eq!(ours, openssh(sig), "{name}, byte {i}: OpenSSH");
                assert_eq!(ours, ssh_key(&public_key, sig), "{name}, byte {i}: ssh-key");
            }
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
        let info = SshVerifier::new(key, sig).unwrap().info();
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

    /// The fields of the sshsig `signature` of `name`: version, public key,
    /// namespace, reserved, hash algorithm, and signature.
    fn sig_fields(name: &str) -> (u32, Vec<Vec<u8>>) {
        let blob = decode_pem(fixture(name).1).unwrap();
        let mut r = Reader(&blob[6..]);
        let version = r.u32().unwrap();
        let fields = (0..5).map(|_| r.slice().unwrap().to_vec()).collect();
        (version, fields)
    }

    /// Encodes `fields` as SSH strings.
    fn ssh_strings(fields: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for field in fields {
            out.extend_from_slice(&u32::try_from(field.len()).unwrap().to_be_bytes());
            out.extend_from_slice(field);
        }
        out
    }

    /// An sshsig signature in PEM, from its fields, with `trailing` after them.
    fn sig_pem(version: u32, fields: &[Vec<u8>], trailing: &[u8]) -> Vec<u8> {
        let fields: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
        let blob = [
            &b"SSHSIG"[..],
            &version.to_be_bytes(),
            &ssh_strings(&fields),
            trailing,
        ]
        .concat();
        format!(
            "-----BEGIN SSH SIGNATURE-----\n{}\n-----END SSH SIGNATURE-----\n",
            STANDARD.encode(blob)
        )
        .into_bytes()
    }

    /// Versions up to the current one are accepted, as OpenSSH does, and
    /// nothing may follow the fields.
    #[test]
    fn version_and_trailing_data() {
        let (key, _) = fixture("ed25519");
        let (_, fields) = sig_fields("ed25519");
        for version in [0, 1] {
            assert!(verify(key, &sig_pem(version, &fields, b""), MESSAGE).unwrap());
        }
        assert!(SshVerifier::new(key, &sig_pem(2, &fields, b"")).is_err());
        assert!(SshVerifier::new(key, &sig_pem(1, &fields, b"x")).is_err());

        let mut inner = fields.clone();
        inner[4].push(0);
        assert!(SshVerifier::new(key, &sig_pem(1, &inner, b"")).is_err());
        let mut key_blob = fields;
        key_blob[0].push(0);
        assert!(SshVerifier::new(key, &sig_pem(1, &key_blob, b"")).is_err());
    }

    /// The signer's key is compared as a key, as OpenSSH does: the same RSA
    /// key with an extra leading zero in its exponent is accepted.
    #[test]
    fn signer_key_encoding() {
        let (key, _) = fixture("rsa");
        let (version, mut fields) = sig_fields("rsa");
        let mut r = Reader(&fields[0]);
        let (algorithm, e, n) = (r.slice().unwrap(), r.slice().unwrap(), r.slice().unwrap());
        fields[0] = ssh_strings(&[algorithm, &[&[0][..], e].concat(), n]);
        assert!(verify(key, &sig_pem(version, &fields, b""), MESSAGE).unwrap());
    }

    /// ECDSA `r` and `s` are mpints, so of any length up to the curve's
    /// size, with a leading zero when their top bit is set.
    #[test]
    fn ecdsa_integers() {
        let (key, _) = fixture("ecdsa256");
        let (version, fields) = sig_fields("ecdsa256");
        let mut r = Reader(&fields[4]);
        let algorithm = r.slice().unwrap();
        let mut ints = Reader(r.slice().unwrap());
        let (int_r, int_s) = (ints.slice().unwrap(), ints.slice().unwrap());
        let with_r = |int_r: &[u8]| {
            let mut fields = fields.clone();
            fields[4] = ssh_strings(&[algorithm, &ssh_strings(&[int_r, int_s])]);
            sig_pem(version, &fields, b"")
        };
        let bare = &int_r[int_r.iter().take_while(|&&b| b == 0).count()..];
        // Redundant leading zeros are accepted, as OpenSSH does.
        for zeros in [1, 33 - bare.len()] {
            let padded = [&vec![0; zeros][..], bare].concat();
            assert!(verify(key, &with_r(&padded), MESSAGE).unwrap(), "{zeros}");
        }
        // A value longer than the curve's size is refused.
        let too_long = [&[1][..], &[0; 32]].concat();
        assert!(SshVerifier::new(key, &with_r(&too_long)).is_err());
        // So is zero, with or without a zero byte.
        assert!(SshVerifier::new(key, &with_r(&[])).is_err());
        assert!(SshVerifier::new(key, &with_r(&[0])).is_err());
    }

    #[test]
    fn wrong_signature_algorithm() {
        let (key, _) = fixture("rsa");
        let (version, mut fields) = sig_fields("rsa");
        let mut r = Reader(&fields[4]);
        r.slice().unwrap();
        let sig = r.slice().unwrap().to_vec();
        for algorithm in ["ssh-rsa", "ssh-ed25519"] {
            fields[4] = ssh_strings(&[algorithm.as_bytes(), &sig]);
            assert!(SshVerifier::new(key, &sig_pem(version, &fields, b"")).is_err());
        }
        // Longer than the modulus.
        fields[4] = ssh_strings(&[b"rsa-sha2-512", &[&[0][..], &sig].concat()]);
        assert!(SshVerifier::new(key, &sig_pem(version, &fields, b"")).is_err());
    }

    #[test]
    fn weak_keys() {
        let weak = |name| parse_public_key(fixture(name).0).unwrap().1.weak();
        assert_eq!(weak("ed25519"), Some(WeakKey::Ed25519));
        assert_eq!(weak("ecdsa256"), Some(WeakKey::P256));
        assert_eq!(weak("rsa1024"), Some(WeakKey::Rsa(1024)));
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
        assert_eq!(parse_public_key(&key).unwrap().1.weak(), None);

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
