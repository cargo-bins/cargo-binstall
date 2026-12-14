//! Keys that SSH and OpenPGP signatures are accepted from with a warning.

use std::fmt;

/// A key that a signature is accepted from with a warning: Ed25519, P-256,
/// secp256k1, or RSA or DSA under 3072 bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WeakKey {
    Ed25519,
    P256,
    #[cfg_attr(
        not(any(feature = "openpgp-signing", test)),
        expect(dead_code, reason = "only OpenPGP has such keys")
    )]
    Secp256k1,
    Rsa(usize),
    #[cfg_attr(
        not(any(feature = "openpgp-signing", test)),
        expect(dead_code, reason = "only OpenPGP has such keys")
    )]
    Dsa(usize),
}

impl WeakKey {
    /// RSA and DSA keys need this many bits to be accepted without a
    /// warning.
    const STRONG_BITS: usize = 3072;

    /// A weak RSA key, if `bits` is under [`Self::STRONG_BITS`].
    pub(super) fn rsa(bits: usize) -> Option<Self> {
        (bits < Self::STRONG_BITS).then_some(Self::Rsa(bits))
    }

    /// A weak DSA key, if `bits` is under [`Self::STRONG_BITS`].
    #[cfg_attr(
        not(any(feature = "openpgp-signing", test)),
        expect(dead_code, reason = "only OpenPGP has DSA keys")
    )]
    pub(super) fn dsa(bits: usize) -> Option<Self> {
        (bits < Self::STRONG_BITS).then_some(Self::Dsa(bits))
    }

    /// What to warn about a package signed with this key, named `key`, when
    /// one of the `stronger` keys is recommended.
    pub(super) fn warning(self, key: impl fmt::Display, stronger: &str) -> String {
        format!("{self} key {key}; {stronger} key is recommended")
    }
}

/// The size in bits of the RSA modulus `n`, big-endian without leading
/// zeros.
#[cfg_attr(
    not(any(feature = "ssh-signing", test)),
    expect(dead_code, reason = "OpenPGP gets it from rPGP")
)]
pub(super) fn rsa_bits(n: &[u8]) -> usize {
    match n {
        [first, ..] => n.len() * 8 - first.leading_zeros() as usize,
        [] => 0,
    }
}

impl fmt::Display for WeakKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ed25519 => f.write_str("an Ed25519"),
            Self::P256 => f.write_str("a P-256"),
            Self::Secp256k1 => f.write_str("a secp256k1"),
            Self::Rsa(bits) => write!(f, "a {bits}-bit RSA"),
            Self::Dsa(bits) => write!(f, "a {bits}-bit DSA"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsa_dsa_bits() {
        assert_eq!(WeakKey::rsa(2048), Some(WeakKey::Rsa(2048)));
        assert_eq!(WeakKey::rsa(3071), Some(WeakKey::Rsa(3071)));
        assert_eq!(WeakKey::rsa(3072), None);
        assert_eq!(WeakKey::dsa(2048), Some(WeakKey::Dsa(2048)));
        assert_eq!(WeakKey::dsa(3072), None);
    }

    #[test]
    fn modulus_bits() {
        assert_eq!(rsa_bits(&[]), 0);
        assert_eq!(rsa_bits(&[1]), 1);
        assert_eq!(rsa_bits(&[0x80, 0]), 16);
        assert_eq!(rsa_bits(&[0x7F; 256]), 2047);
    }

    #[test]
    fn display() {
        for (key, name) in [
            (WeakKey::Ed25519, "an Ed25519"),
            (WeakKey::P256, "a P-256"),
            (WeakKey::Secp256k1, "a secp256k1"),
            (WeakKey::Rsa(2048), "a 2048-bit RSA"),
            (WeakKey::Dsa(1024), "a 1024-bit DSA"),
        ] {
            assert_eq!(key.to_string(), name);
        }
    }

    #[test]
    fn warning() {
        assert_eq!(
            WeakKey::Rsa(2048).warning("SHA256:x", "a P-384"),
            "a 2048-bit RSA key SHA256:x; a P-384 key is recommended"
        );
    }
}
