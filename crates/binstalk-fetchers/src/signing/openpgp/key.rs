//! OpenPGP public key material, and verifying signatures with it: aws-lc
//! for RSA, ECDSA, Ed25519 and ML-DSA, and small RustCrypto crates for the
//! algorithms aws-lc doesn't have (Ed448, SLH-DSA and DSA).
//!
//! The formats are in [RFC 9580 section 5.5.5] (key material) and
//! [section 5.2.3] (signature material), and [RFC 9980] for the
//! post-quantum algorithms.
//!
//! [RFC 9580 section 5.5.5]: https://www.rfc-editor.org/rfc/rfc9580#section-5.5.5
//! [section 5.2.3]: https://www.rfc-editor.org/rfc/rfc9580#section-5.2.3
//! [RFC 9980]: https://www.rfc-editor.org/rfc/rfc9980

use aws_lc_rs::{
    digest::Digest,
    signature::{self as aws, UnparsedPublicKey, VerificationAlgorithm},
};

use super::packet::{HashAlgorithm, Reader};
use crate::signing::weak_key::WeakKey;

/// Public-key algorithm IDs, from [RFC 9580 section 9.1] and [RFC 9980].
///
/// [RFC 9580 section 9.1]: https://www.rfc-editor.org/rfc/rfc9580#section-9.1
/// [RFC 9980]: https://www.rfc-editor.org/rfc/rfc9980
mod algorithm {
    pub const RSA: u8 = 1;
    pub const RSA_SIGN_ONLY: u8 = 3;
    pub const DSA: u8 = 17;
    pub const ECDSA: u8 = 19;
    pub const EDDSA_LEGACY: u8 = 22;
    pub const ED25519: u8 = 27;
    pub const ED448: u8 = 28;
    pub const MLDSA65_ED25519: u8 = 30;
    pub const MLDSA87_ED448: u8 = 31;
    pub const SLHDSA_SHAKE_128S: u8 = 32;
    pub const SLHDSA_SHAKE_128F: u8 = 33;
    pub const SLHDSA_SHAKE_256S: u8 = 34;
}

/// The key material of the signing algorithms binstall verifies.
pub(super) enum KeyMaterial {
    /// The modulus and exponent, without leading zeros.
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    /// The prime `p` is kept for its size; the key for verifying.
    Dsa {
        p_bits: usize,
        key: Box<dsa::VerifyingKey>,
    },
    /// The curve, and the key as an uncompressed SEC1 point.
    Ecdsa(Curve, Vec<u8>),
    /// Ed25519, as the legacy EdDSA (22) algorithm, whose signatures are
    /// MPIs, or the RFC 9580 Ed25519 (27) one.
    Ed25519 {
        key: Vec<u8>,
        legacy: bool,
    },
    Ed448(Box<cx448::VerifyingKey>),
    MlDsa65Ed25519 {
        ed25519: Vec<u8>,
        ml_dsa: Vec<u8>,
    },
    MlDsa87Ed448 {
        ed448: Box<cx448::VerifyingKey>,
        ml_dsa: Vec<u8>,
    },
    SlhDsa(SlhDsa),
    /// An encryption-only key, or one binstall doesn't support.
    Unsupported,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Curve {
    P256,
    P384,
    P521,
    Secp256k1,
}

pub(super) enum SlhDsa {
    Shake128s(Box<slh_dsa::VerifyingKey<slh_dsa::Shake128s>>),
    Shake128f(Box<slh_dsa::VerifyingKey<slh_dsa::Shake128f>>),
    Shake256s(Box<slh_dsa::VerifyingKey<slh_dsa::Shake256s>>),
}

/// ML-DSA key and signature sizes, from FIPS 204.
const MLDSA65_KEY: usize = 1952;
const MLDSA65_SIGNATURE: usize = 3309;
const MLDSA87_KEY: usize = 2592;
const MLDSA87_SIGNATURE: usize = 4627;
/// Ed448 key and signature sizes, from RFC 8032.
const ED448_KEY: usize = 57;
const ED448_SIGNATURE: usize = 114;

impl Curve {
    /// The curve with the OID `oid`, as OpenPGP encodes it (without the DER
    /// tag and length).
    fn from_oid(oid: &[u8]) -> Option<Self> {
        Some(match oid {
            [0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07] => Self::P256,
            [0x2B, 0x81, 0x04, 0x00, 0x22] => Self::P384,
            [0x2B, 0x81, 0x04, 0x00, 0x23] => Self::P521,
            [0x2B, 0x81, 0x04, 0x00, 0x0A] => Self::Secp256k1,
            _ => return None,
        })
    }

    /// The size of a coordinate.
    fn size(self) -> usize {
        match self {
            Self::P256 | Self::Secp256k1 => 32,
            Self::P384 => 48,
            Self::P521 => 66,
        }
    }

    /// The aws-lc algorithm verifying signatures on this curve over a
    /// `hash` digest, for the pairs that both [RFC 9580 section 5.2.3.2]
    /// allows (a hash at least as long as the curve, 512 bits for P-521) and
    /// aws-lc has: those GnuPG and Sequoia make.
    ///
    /// [RFC 9580 section 5.2.3.2]: https://www.rfc-editor.org/rfc/rfc9580#section-5.2.3.2
    fn algorithm(self, hash: HashAlgorithm) -> Option<&'static aws::EcdsaVerificationAlgorithm> {
        use HashAlgorithm::*;
        Some(match (self, hash) {
            (Self::P256, Sha256) => &aws::ECDSA_P256_SHA256_ASN1,
            (Self::P256, Sha384) => &aws::ECDSA_P256_SHA384_ASN1,
            (Self::P256, Sha512) => &aws::ECDSA_P256_SHA512_ASN1,
            (Self::P384, Sha384) => &aws::ECDSA_P384_SHA384_ASN1,
            (Self::P384, Sha512) => &aws::ECDSA_P384_SHA512_ASN1,
            (Self::P521, Sha512) => &aws::ECDSA_P521_SHA512_ASN1,
            (Self::P521, Sha3_512) => &aws::ECDSA_P521_SHA3_512_ASN1,
            (Self::Secp256k1, Sha256) => &aws::ECDSA_P256K1_SHA256_ASN1,
            (Self::Secp256k1, Sha3_256) => &aws::ECDSA_P256K1_SHA3_256_ASN1,
            _ => return None,
        })
    }
}

impl KeyMaterial {
    /// Parses the key material of a `version` `algorithm` key.
    pub(super) fn parse(version: u8, algorithm: u8, material: &[u8]) -> Result<Self, String> {
        use algorithm::*;

        // RFC 9580 section 5.5.5.5: legacy EdDSA only in v4 keys. RFC 9980
        // sections 5.3.1 and 6.2.1: the post-quantum ones only in v6 keys.
        let allowed = match algorithm {
            EDDSA_LEGACY => version == 4,
            MLDSA65_ED25519..=SLHDSA_SHAKE_256S => version == 6,
            _ => true,
        };
        if !allowed {
            return Ok(Self::Unsupported);
        }
        let mut r = Reader(material);
        let key = match algorithm {
            RSA | RSA_SIGN_ONLY => {
                let n = r.mpi()?.to_vec();
                let e = r.mpi()?.to_vec();
                Self::Rsa { n, e }
            }
            DSA => {
                let (p, q, g, y) = (r.mpi()?, r.mpi()?, r.mpi()?, r.mpi()?);
                // Capped as rPGP does, as checking the key takes a modular
                // exponentiation of this size.
                if p.len() > 4096 / 8 || q.len() > 256 / 8 || g.len() > p.len() || y.len() > p.len()
                {
                    return Err("DSA key is too large".into());
                }
                let [p, q, g, y] = [p, q, g, y].map(dsa::BigUint::from_bytes_be);
                let p_bits = p.bits();
                let components = dsa::Components::from_components(p, q, g)
                    .map_err(|_| "invalid DSA parameters")?;
                let key = dsa::VerifyingKey::from_components(components, y)
                    .map_err(|_| "invalid DSA key")?;
                Self::Dsa {
                    p_bits,
                    key: Box::new(key),
                }
            }
            ECDSA => {
                let curve = r.oid()?;
                let point = r.mpi()?;
                match Curve::from_oid(curve) {
                    // As OpenPGP writes it: an uncompressed point.
                    Some(curve) if point.len() == 1 + 2 * curve.size() && point[0] == 4 => {
                        Self::Ecdsa(curve, point.to_vec())
                    }
                    Some(_) => return Err("invalid ECDSA point".into()),
                    None => Self::Unsupported,
                }
            }
            EDDSA_LEGACY => {
                // The OID of Ed25519Legacy, and a point prefixed with 0x40.
                const ED25519_LEGACY: &[u8] =
                    &[0x2B, 0x06, 0x01, 0x04, 0x01, 0xDA, 0x47, 0x0F, 0x01];
                let curve = r.oid()?;
                let point = r.mpi()?;
                match point {
                    [0x40, key @ ..] if curve == ED25519_LEGACY && key.len() == 32 => {
                        Self::Ed25519 {
                            key: key.to_vec(),
                            legacy: true,
                        }
                    }
                    _ if curve == ED25519_LEGACY => return Err("invalid EdDSA point".into()),
                    _ => Self::Unsupported,
                }
            }
            ED25519 => Self::Ed25519 {
                key: r.take(32)?.to_vec(),
                legacy: false,
            },
            ED448 => Self::Ed448(ed448_key(r.take(ED448_KEY)?)?),
            MLDSA65_ED25519 => Self::MlDsa65Ed25519 {
                ed25519: r.take(32)?.to_vec(),
                ml_dsa: r.take(MLDSA65_KEY)?.to_vec(),
            },
            MLDSA87_ED448 => Self::MlDsa87Ed448 {
                ed448: ed448_key(r.take(ED448_KEY)?)?,
                ml_dsa: r.take(MLDSA87_KEY)?.to_vec(),
            },
            SLHDSA_SHAKE_128S | SLHDSA_SHAKE_128F => {
                let key = r.take(32)?;
                Self::SlhDsa(if algorithm == SLHDSA_SHAKE_128S {
                    SlhDsa::Shake128s(slh_dsa_key(key)?)
                } else {
                    SlhDsa::Shake128f(slh_dsa_key(key)?)
                })
            }
            SLHDSA_SHAKE_256S => Self::SlhDsa(SlhDsa::Shake256s(slh_dsa_key(r.take(64)?)?)),
            _ => return Ok(Self::Unsupported),
        };
        r.finish()?;
        Ok(key)
    }

    /// Bit length of an RSA modulus or DSA prime, which binstall needs 2048
    /// to 8192 of.
    pub(super) fn bits(&self) -> Option<usize> {
        match self {
            Self::Rsa { n, .. } => Some(bit_len(n)),
            Self::Dsa { p_bits, .. } => Some(*p_bits),
            _ => None,
        }
    }

    /// What is weak about the key, if anything: such keys are accepted with
    /// a warning.
    pub(super) fn weak(&self) -> Option<WeakKey> {
        match self {
            Self::Rsa { n, .. } => WeakKey::rsa(bit_len(n)),
            Self::Dsa { p_bits, .. } => WeakKey::dsa(*p_bits),
            Self::Ecdsa(Curve::P256, _) => Some(WeakKey::P256),
            Self::Ecdsa(Curve::Secp256k1, _) => Some(WeakKey::Secp256k1),
            Self::Ed25519 { .. } => Some(WeakKey::Ed25519),
            _ => None,
        }
    }

    /// Whether binstall supports the key's algorithm.
    pub(super) fn is_supported(&self) -> bool {
        !matches!(self, Self::Unsupported)
    }

    /// Whether signatures by this key over a `hash` digest are accepted:
    /// aws-lc only has some pairs of RSA or ECDSA curve and hash, and RFC
    /// 9580 needs hashes as long as the curve for ECDSA and Ed448.
    pub(super) fn accepts(&self, hash: HashAlgorithm) -> bool {
        match self {
            Self::Rsa { .. } => rsa_parameters(hash).is_some(),
            Self::Ecdsa(curve, _) => curve.algorithm(hash).is_some(),
            // RFC 9580 section 5.2.3.5.
            Self::Ed448(_) => matches!(hash, HashAlgorithm::Sha512 | HashAlgorithm::Sha3_512),
            Self::Unsupported => false,
            _ => true,
        }
    }

    /// Whether `signature`, the signature material of a signature by this
    /// key, verifies the `hash` digest `digest`.
    pub(super) fn verify(&self, hash: HashAlgorithm, digest: &Digest, signature: &[u8]) -> bool {
        self.try_verify(hash, digest, signature).is_some()
    }

    fn try_verify(&self, hash: HashAlgorithm, digest: &Digest, signature: &[u8]) -> Option<()> {
        let mut r = Reader(signature);
        let message = digest.as_ref();
        let ok = match self {
            Self::Rsa { n, e } => {
                // Left-padded to the size of the modulus, as it may be
                // shorter.
                let sig = left_pad(r.mpi().ok()?, n.len())?;
                r.finish().ok()?;
                UnparsedPublicKey::new(rsa_parameters(hash)?, der_sequence(&[n, e]))
                    .verify_digest(digest, &sig)
                    .is_ok()
            }
            Self::Dsa { key, .. } => {
                use dsa::signature::hazmat::PrehashVerifier;
                let rr = dsa::BigUint::from_bytes_be(r.mpi().ok()?);
                let s = dsa::BigUint::from_bytes_be(r.mpi().ok()?);
                r.finish().ok()?;
                let sig = dsa::Signature::from_components(rr, s).ok()?;
                key.verify_prehash(message, &sig).is_ok()
            }
            Self::Ecdsa(curve, point) => {
                let rs = [r.mpi().ok()?, r.mpi().ok()?];
                r.finish().ok()?;
                UnparsedPublicKey::new(curve.algorithm(hash)?, point)
                    .verify_digest(digest, &der_sequence(&rs))
                    .is_ok()
            }
            Self::Ed25519 { key, legacy } => {
                // Legacy EdDSA signatures are `r` and `s` as MPIs, so
                // possibly shorter than 32 bytes each; others are native.
                let sig = if *legacy {
                    [left_pad(r.mpi().ok()?, 32)?, left_pad(r.mpi().ok()?, 32)?].concat()
                } else {
                    r.take(64).ok()?.to_vec()
                };
                r.finish().ok()?;
                verify(&aws::ED25519, key, message, &sig)
            }
            Self::Ed448(key) => {
                let sig = r.take(ED448_SIGNATURE).ok()?;
                r.finish().ok()?;
                verify_ed448(key, message, sig)
            }
            // Both halves sign the digest, as RFC 9980 section 5.2 says.
            Self::MlDsa65Ed25519 { ed25519, ml_dsa } => {
                let ed_sig = r.take(64).ok()?;
                let ml_sig = r.take(MLDSA65_SIGNATURE).ok()?;
                r.finish().ok()?;
                verify(&aws::ED25519, ed25519, message, ed_sig)
                    && verify(&aws::ML_DSA_65, ml_dsa, message, ml_sig)
            }
            Self::MlDsa87Ed448 { ed448, ml_dsa } => {
                let ed_sig = r.take(ED448_SIGNATURE).ok()?;
                let ml_sig = r.take(MLDSA87_SIGNATURE).ok()?;
                r.finish().ok()?;
                verify_ed448(ed448, message, ed_sig)
                    && verify(&aws::ML_DSA_87, ml_dsa, message, ml_sig)
            }
            Self::SlhDsa(key) => {
                use slh_dsa::signature::Verifier;
                let sig = r.0;
                match key {
                    SlhDsa::Shake128s(key) => key.verify(message, &sig.try_into().ok()?).is_ok(),
                    SlhDsa::Shake128f(key) => key.verify(message, &sig.try_into().ok()?).is_ok(),
                    SlhDsa::Shake256s(key) => key.verify(message, &sig.try_into().ok()?).is_ok(),
                }
            }
            Self::Unsupported => false,
        };
        ok.then_some(())
    }
}

/// The aws-lc RSA PKCS #1 v1.5 parameters for a `hash` digest, for keys of
/// 2048 to 8192 bits.
fn rsa_parameters(hash: HashAlgorithm) -> Option<&'static aws::RsaParameters> {
    match hash {
        HashAlgorithm::Sha256 => Some(&aws::RSA_PKCS1_2048_8192_SHA256),
        HashAlgorithm::Sha384 => Some(&aws::RSA_PKCS1_2048_8192_SHA384),
        HashAlgorithm::Sha512 => Some(&aws::RSA_PKCS1_2048_8192_SHA512),
        _ => None,
    }
}

fn verify(
    algorithm: &'static dyn VerificationAlgorithm,
    key: &[u8],
    message: &[u8],
    sig: &[u8],
) -> bool {
    UnparsedPublicKey::new(algorithm, key)
        .verify(message, sig)
        .is_ok()
}

fn ed448_key(key: &[u8]) -> Result<Box<cx448::VerifyingKey>, String> {
    let key = key.try_into().map_err(|_| "invalid Ed448 key")?;
    cx448::VerifyingKey::from_bytes(key)
        .map(Box::new)
        .map_err(|_| "invalid Ed448 key".into())
}

/// Ed448 with no context, as RFC 9580 section 5.2.3.5 and RFC 9980 use it.
fn verify_ed448(key: &cx448::VerifyingKey, message: &[u8], sig: &[u8]) -> bool {
    sig.try_into()
        .ok()
        .and_then(|sig| cx448::Signature::from_bytes(sig).ok())
        .is_some_and(|sig| key.verify_raw(&sig, message).is_ok())
}

fn slh_dsa_key<P: slh_dsa::ParameterSet>(
    key: &[u8],
) -> Result<Box<slh_dsa::VerifyingKey<P>>, String> {
    slh_dsa::VerifyingKey::try_from(key)
        .map(Box::new)
        .map_err(|_| "invalid SLH-DSA key".into())
}

/// Bit length of a big-endian integer without leading zeros.
fn bit_len(int: &[u8]) -> usize {
    match int {
        [first, ..] => int.len() * 8 - first.leading_zeros() as usize,
        [] => 0,
    }
}

/// `int`, left-padded with zeros to `len` bytes, if it isn't longer.
fn left_pad(int: &[u8], len: usize) -> Option<Vec<u8>> {
    let pad = len.checked_sub(int.len())?;
    Some([&vec![0; pad][..], int].concat())
}

/// The DER encoding of a SEQUENCE of the non-negative INTEGERs `ints`
/// (big-endian, without leading zeros): an RSA public key (n, e) for
/// aws-lc, or an ECDSA signature (r, s).
fn der_sequence(ints: &[&[u8]]) -> Vec<u8> {
    fn header(out: &mut Vec<u8>, tag: u8, len: usize) {
        out.push(tag);
        if len < 0x80 {
            out.push(len as u8);
        } else {
            let bytes = len.to_be_bytes();
            let bytes = &bytes[bytes.iter().take_while(|&&b| b == 0).count()..];
            out.push(0x80 | bytes.len() as u8);
            out.extend_from_slice(bytes);
        }
    }

    let mut body = Vec::new();
    for int in ints {
        // A zero, or a leading zero byte to keep the top bit clear, as an
        // INTEGER is signed.
        let pad = int.first().is_none_or(|b| b & 0x80 != 0);
        header(&mut body, 0x02, int.len() + usize::from(pad));
        if pad {
            body.push(0);
        }
        body.extend_from_slice(int);
    }
    let mut out = Vec::with_capacity(body.len() + 6);
    header(&mut out, 0x30, body.len());
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der() {
        assert_eq!(
            der_sequence(&[&[1], &[0x80]]),
            [0x30, 7, 2, 1, 1, 2, 2, 0, 0x80]
        );
        assert_eq!(der_sequence(&[&[]]), [0x30, 3, 2, 1, 0]);
        let long = der_sequence(&[&[1; 300]]);
        assert_eq!(long[..8], [0x30, 0x82, 1, 48, 2, 0x82, 1, 44]);
        assert_eq!(long.len(), 8 + 300);
    }

    /// RFC 9580 and RFC 9980 tie some algorithms to key versions.
    #[test]
    fn key_versions() {
        let ed25519_legacy = [
            &[
                9, 0x2B, 0x06, 0x01, 0x04, 0x01, 0xDA, 0x47, 0x0F, 0x01, 1, 7, 0x40,
            ][..],
            &[1; 32],
        ]
        .concat();
        let supported = |version, algorithm, material: &[u8]| {
            !matches!(
                KeyMaterial::parse(version, algorithm, material).unwrap(),
                KeyMaterial::Unsupported
            )
        };
        assert!(supported(4, algorithm::EDDSA_LEGACY, &ed25519_legacy));
        assert!(!supported(6, algorithm::EDDSA_LEGACY, &ed25519_legacy));
        let ml_dsa = [&[1; 32][..], &[1; MLDSA65_KEY]].concat();
        assert!(supported(6, algorithm::MLDSA65_ED25519, &ml_dsa));
        assert!(!supported(4, algorithm::MLDSA65_ED25519, &ml_dsa));
        assert!(!supported(4, algorithm::SLHDSA_SHAKE_128S, &[1; 32]));
    }

    /// RFC 9580 needs ECDSA hashes as long as the curve (512 bits for
    /// P-521), and aws-lc has no RSA or ECDSA over SHA3 but two.
    #[test]
    fn hashes() {
        use HashAlgorithm::*;
        let ecdsa = |curve| KeyMaterial::Ecdsa(curve, Vec::new());
        let accepted = |key: KeyMaterial| {
            [Sha256, Sha384, Sha512, Sha3_256, Sha3_512]
                .into_iter()
                .filter(|&hash| key.accepts(hash))
                .collect::<Vec<_>>()
        };
        assert_eq!(accepted(ecdsa(Curve::P256)), [Sha256, Sha384, Sha512]);
        assert_eq!(accepted(ecdsa(Curve::P384)), [Sha384, Sha512]);
        assert_eq!(accepted(ecdsa(Curve::P521)), [Sha512, Sha3_512]);
        assert_eq!(accepted(ecdsa(Curve::Secp256k1)), [Sha256, Sha3_256]);
        let rsa = KeyMaterial::Rsa {
            n: Vec::new(),
            e: Vec::new(),
        };
        assert_eq!(accepted(rsa), [Sha256, Sha384, Sha512]);
        let ed448 = cx448::SigningKey::from(&cx448::SecretKey::from([1; 57])).verifying_key();
        let ed448 = KeyMaterial::Ed448(Box::new(ed448));
        assert_eq!(accepted(ed448), [Sha512, Sha3_512]);
    }
}
