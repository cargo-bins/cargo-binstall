//! The parts of the OpenPGP format binstall reads, from [RFC 9580]: ASCII
//! armor, and the packets of certificates (public keys, user IDs, subkeys
//! and their signatures) and of detached signatures.
//!
//! [RFC 9580]: https://www.rfc-editor.org/rfc/rfc9580

use aws_lc_rs::digest;
use base64::{Engine, engine::general_purpose::STANDARD};

use super::key::KeyMaterial;

/// The hash algorithms binstall accepts in signatures, from
/// [RFC 9580 section 9.5]: none of under 256 bits.
///
/// [RFC 9580 section 9.5]: https://www.rfc-editor.org/rfc/rfc9580#section-9.5
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum HashAlgorithm {
    Sha256,
    Sha384,
    Sha512,
    Sha3_256,
    Sha3_512,
}

/// The name of the hash algorithm `id`, for errors.
pub(super) fn hash_name(id: u8) -> String {
    match id {
        1 => "MD5".into(),
        2 => "SHA-1".into(),
        3 => "RIPEMD-160".into(),
        11 => "SHA-224".into(),
        _ => match HashAlgorithm::from_id(id) {
            Some(hash) => hash.name().into(),
            None => format!("hash algorithm {id}"),
        },
    }
}

impl HashAlgorithm {
    fn from_id(id: u8) -> Option<Self> {
        Some(match id {
            8 => Self::Sha256,
            9 => Self::Sha384,
            10 => Self::Sha512,
            12 => Self::Sha3_256,
            14 => Self::Sha3_512,
            _ => return None,
        })
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Sha256 => "SHA-256",
            Self::Sha384 => "SHA-384",
            Self::Sha512 => "SHA-512",
            Self::Sha3_256 => "SHA3-256",
            Self::Sha3_512 => "SHA3-512",
        }
    }

    pub(super) fn digest_algorithm(self) -> &'static digest::Algorithm {
        match self {
            Self::Sha256 => &digest::SHA256,
            Self::Sha384 => &digest::SHA384,
            Self::Sha512 => &digest::SHA512,
            Self::Sha3_256 => &digest::SHA3_256,
            Self::Sha3_512 => &digest::SHA3_512,
        }
    }

    /// The salt length of v6 signatures, from RFC 9580 section 9.5.
    fn salt_len(self) -> usize {
        match self {
            Self::Sha256 | Self::Sha3_256 => 16,
            Self::Sha384 => 24,
            Self::Sha512 | Self::Sha3_512 => 32,
        }
    }
}

/// Signature types, from [RFC 9580 section 5.2.1].
///
/// [RFC 9580 section 5.2.1]: https://www.rfc-editor.org/rfc/rfc9580#section-5.2.1
pub(super) mod signature_type {
    pub const BINARY: u8 = 0x00;
    pub const TEXT: u8 = 0x01;
    pub const CERT_GENERIC: u8 = 0x10;
    pub const CERT_POSITIVE: u8 = 0x13;
    pub const SUBKEY_BINDING: u8 = 0x18;
    pub const DIRECT_KEY: u8 = 0x1F;
    pub const KEY_REVOCATION: u8 = 0x20;
    pub const SUBKEY_REVOCATION: u8 = 0x28;
}

/// Signature subpacket types, from [RFC 9580 section 5.2.3.7].
///
/// [RFC 9580 section 5.2.3.7]: https://www.rfc-editor.org/rfc/rfc9580#section-5.2.3.7
pub(super) mod subpacket {
    pub const CREATION_TIME: u8 = 2;
    pub const EXPIRATION_TIME: u8 = 3;
    pub const KEY_EXPIRATION_TIME: u8 = 9;
    pub const ISSUER_KEY_ID: u8 = 16;
    pub const ISSUER_FINGERPRINT: u8 = 33;
}

/// The name of the subpacket type `typ`, for errors: those a critical
/// subpacket of a signature over data could be.
pub(super) fn subpacket_name(typ: u8) -> String {
    match typ {
        20 => "Notation Data".into(),
        28 => "Signer's User ID".into(),
        31 => "Signature Target".into(),
        35 => "Intended Recipient Fingerprint".into(),
        _ => format!("type {typ}"),
    }
}

/// Reads big-endian integers, MPIs and the like.
pub(super) struct Reader<'a>(pub(super) &'a [u8]);

impl<'a> Reader<'a> {
    pub(super) fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let (taken, rest) = self.0.split_at_checked(len).ok_or("truncated")?;
        self.0 = rest;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    /// A multiprecision integer ([RFC 9580 section 3.2]), without leading
    /// zeros.
    ///
    /// [RFC 9580 section 3.2]: https://www.rfc-editor.org/rfc/rfc9580#section-3.2
    pub(super) fn mpi(&mut self) -> Result<&'a [u8], String> {
        let bits = usize::from(self.u16()?);
        let int = self.take(bits.div_ceil(8))?;
        Ok(&int[int.iter().take_while(|&&b| b == 0).count()..])
    }

    /// A curve OID, as a length octet and the OID's DER contents.
    pub(super) fn oid(&mut self) -> Result<&'a [u8], String> {
        let len = self.u8()?;
        if len == 0 || len == 0xFF {
            return Err("invalid curve OID".into());
        }
        self.take(len.into())
    }

    pub(super) fn finish(&self) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("trailing data".into())
        }
    }
}

/// How many armored blocks `data` has.
pub(super) fn armored_blocks(data: &[u8]) -> usize {
    data.split(|&b| b == b'\n')
        .filter(|line| line.trim_ascii_start().starts_with(b"-----BEGIN "))
        .count()
}

/// The binary data in the armored block of `data` ([RFC 9580 section 6]),
/// which must be one of the `types`, e.g. `PGP SIGNATURE`. Its CRC24, if
/// any, is ignored, as section 6.1 says.
///
/// [RFC 9580 section 6]: https://www.rfc-editor.org/rfc/rfc9580#section-6
pub(super) fn dearmor(data: &[u8], types: &[&str]) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(data).map_err(|_| "armor is not UTF-8")?;
    let mut lines = text.lines().map(str::trim);
    let typ = lines
        .find_map(|line| line.strip_prefix("-----BEGIN ")?.strip_suffix("-----"))
        .ok_or("no armor header line")?;
    if !types.contains(&typ) {
        return Err(format!("unexpected armor block type: {typ}"));
    }
    // Armor headers, e.g. `Comment: ...`, then an empty line.
    let mut lines = lines
        .skip_while(|line| line.contains(':'))
        .skip_while(|line| line.is_empty());
    let mut base64 = String::new();
    let end = format!("-----END {typ}-----");
    loop {
        match lines.next() {
            Some(line) if line == end => break,
            // The CRC24, before the armor tail.
            Some(line) if line.starts_with('=') && line.len() == 5 => {
                if lines.next() != Some(&end) {
                    return Err("no armor tail line".into());
                }
                break;
            }
            Some(line) => base64.push_str(line),
            None => return Err("no armor tail line".into()),
        }
    }
    STANDARD
        .decode(base64)
        .map_err(|err| format!("invalid base64: {err}"))
}

/// Packet tags, from [RFC 9580 section 5].
///
/// [RFC 9580 section 5]: https://www.rfc-editor.org/rfc/rfc9580#section-5
mod tag {
    pub const SIGNATURE: u8 = 2;
    pub const PUBLIC_KEY: u8 = 6;
    pub const MARKER: u8 = 10;
    pub const TRUST: u8 = 12;
    pub const USER_ID: u8 = 13;
    pub const PUBLIC_SUBKEY: u8 = 14;
    pub const USER_ATTRIBUTE: u8 = 17;
    pub const PADDING: u8 = 21;
}

/// The packets in `data`, as their tags and bodies ([RFC 9580 section 4.2]),
/// leaving out those that carry nothing (marker, trust and padding packets)
/// and the unknown non-critical ones (tags 40 to 63), which [section 4.3]
/// says to ignore.
///
/// [RFC 9580 section 4.2]: https://www.rfc-editor.org/rfc/rfc9580#section-4.2
/// [section 4.3]: https://www.rfc-editor.org/rfc/rfc9580#section-4.3
fn packets(data: &[u8]) -> impl Iterator<Item = Result<(u8, &[u8]), String>> {
    let mut r = Reader(data);
    std::iter::from_fn(move || {
        (!r.0.is_empty()).then(|| {
            let header = r.u8()?;
            let (tag, len) = match header {
                // OpenPGP format.
                0xC0.. => {
                    let tag = header & 0x3F;
                    let len = match r.u8()? {
                        len @ ..192 => usize::from(len),
                        first @ 192..224 => {
                            ((usize::from(first) - 192) << 8) + usize::from(r.u8()?) + 192
                        }
                        255 => r.u32()? as usize,
                        // Partial lengths are only for data packets.
                        _ => return Err("partial body length in a key or signature".into()),
                    };
                    (tag, len)
                }
                // Legacy format.
                0x80.. => {
                    let tag = (header >> 2) & 0x0F;
                    let len = match header & 3 {
                        0 => usize::from(r.u8()?),
                        1 => usize::from(r.u16()?),
                        2 => r.u32()? as usize,
                        _ => return Err("indeterminate packet length".into()),
                    };
                    (tag, len)
                }
                _ => return Err("not an OpenPGP packet".into()),
            };
            Ok((tag, r.take(len)?))
        })
    })
    .filter(|packet| {
        !matches!(
            packet,
            Ok((tag::MARKER | tag::TRUST | tag::PADDING | 40..=63, _))
        )
    })
}

/// A public key or subkey ([RFC 9580 section 5.5.2]), v4 or v6.
///
/// [RFC 9580 section 5.5.2]: https://www.rfc-editor.org/rfc/rfc9580#section-5.5.2
pub(super) struct PublicKey {
    pub(super) version: u8,
    /// When it was made, in seconds since the epoch.
    pub(super) created: u32,
    pub(super) algorithm: u8,
    pub(super) material: KeyMaterial,
    pub(super) fingerprint: Vec<u8>,
}

impl PublicKey {
    pub(super) fn parse(body: &[u8]) -> Result<Self, String> {
        let mut r = Reader(body);
        let version = r.u8()?;
        let created = r.u32()?;
        let algorithm = r.u8()?;
        let fingerprint = match version {
            // RFC 9580 section 5.5.4.
            4 => {
                let len = u16::try_from(body.len()).map_err(|_| "key too long")?;
                let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
                ctx.update(&[0x99]);
                ctx.update(&len.to_be_bytes());
                ctx.update(body);
                ctx.finish()
            }
            6 => {
                let len = r.u32()?;
                if len as usize != r.0.len() {
                    return Err("invalid key material length".into());
                }
                let mut ctx = digest::Context::new(&digest::SHA256);
                ctx.update(&[0x9B]);
                ctx.update(&(body.len() as u32).to_be_bytes());
                ctx.update(body);
                ctx.finish()
            }
            _ => return Err(format!("unsupported key version {version}")),
        };
        Ok(Self {
            version,
            created,
            algorithm,
            material: KeyMaterial::parse(version, algorithm, r.0)?,
            fingerprint: fingerprint.as_ref().to_vec(),
        })
    }

    /// Whether `fingerprint`, prefixed with a key version as in an Issuer
    /// Fingerprint subpacket, is this key's.
    fn is_fingerprint(&self, fingerprint: &[u8]) -> bool {
        fingerprint.split_first() == Some((&self.version, &self.fingerprint))
    }

    /// Its key ID: the low 64 bits of a v4 fingerprint, the high 64 bits of
    /// a v6 one.
    pub(super) fn key_id(&self) -> &[u8] {
        match self.version {
            4 => &self.fingerprint[12..],
            _ => &self.fingerprint[..8],
        }
    }
}

/// A signature subpacket ([RFC 9580 section 5.2.3.7]).
///
/// [RFC 9580 section 5.2.3.7]: https://www.rfc-editor.org/rfc/rfc9580#section-5.2.3.7
pub(super) struct Subpacket<'a> {
    pub(super) critical: bool,
    pub(super) typ: u8,
    pub(super) data: &'a [u8],
}

/// The subpackets in a subpacket `area`, read as they're needed.
fn subpackets(area: &[u8]) -> impl Iterator<Item = Result<Subpacket<'_>, String>> {
    let mut r = Reader(area);
    std::iter::from_fn(move || {
        (!r.0.is_empty()).then(|| {
            let len = match r.u8()? {
                len @ ..192 => usize::from(len),
                first @ 192..255 => ((usize::from(first) - 192) << 8) + usize::from(r.u8()?) + 192,
                255 => r.u32()? as usize,
            };
            let (&typ, data) = r.take(len)?.split_first().ok_or("empty subpacket")?;
            Ok(Subpacket {
                critical: typ & 0x80 != 0,
                typ: typ & 0x7F,
                data,
            })
        })
    })
}

/// A v4 or v6 signature ([RFC 9580 section 5.2.3]).
///
/// [RFC 9580 section 5.2.3]: https://www.rfc-editor.org/rfc/rfc9580#section-5.2.3
pub(super) struct Signature {
    pub(super) version: u8,
    pub(super) typ: u8,
    pub(super) key_algorithm: u8,
    /// The hash algorithm, or its ID if binstall doesn't accept it.
    pub(super) hash: Result<HashAlgorithm, u8>,
    /// What is hashed after the data: the fields from the version to the
    /// hashed subpackets.
    hashed: Vec<u8>,
    /// Where the hashed subpacket area starts in `hashed`.
    hashed_area_start: usize,
    unhashed_area: Vec<u8>,
    /// The first two bytes of the hash.
    pub(super) left16: [u8; 2],
    /// Hashed before the data, by v6 signatures.
    pub(super) salt: Vec<u8>,
    /// The algorithm-specific signature, e.g. MPIs.
    pub(super) material: Vec<u8>,
}

impl Signature {
    pub(super) fn parse(body: &[u8]) -> Result<Self, String> {
        let mut r = Reader(body);
        let version = r.u8()?;
        if version != 4 && version != 6 {
            return Err(format!("unsupported signature version {version}"));
        }
        let typ = r.u8()?;
        let key_algorithm = r.u8()?;
        let hash_id = r.u8()?;
        let area_len = |r: &mut Reader| -> Result<usize, String> {
            Ok(if version == 4 {
                r.u16()?.into()
            } else {
                r.u32()? as usize
            })
        };
        let len = area_len(&mut r)?;
        let hashed_area_start = body.len() - r.0.len();
        let hashed_area = r.take(len)?;
        let hashed = body[..body.len() - r.0.len()].to_vec();
        let len = area_len(&mut r)?;
        let unhashed_area = r.take(len)?.to_vec();
        // Checked once here, so that they can be read without errors later.
        for subpacket in subpackets(hashed_area).chain(subpackets(&unhashed_area)) {
            subpacket?;
        }
        let left16 = r.take(2)?.try_into().unwrap();
        let hash = HashAlgorithm::from_id(hash_id).ok_or(hash_id);
        let salt = if version == 6 {
            let len = r.u8()?;
            let salt = r.take(len.into())?.to_vec();
            if hash.is_ok_and(|hash| hash.salt_len() != salt.len()) {
                return Err(format!("salt length {len} is invalid"));
            }
            salt
        } else {
            Vec::new()
        };
        Ok(Self {
            version,
            typ,
            key_algorithm,
            hash,
            hashed,
            hashed_area_start,
            unhashed_area,
            left16,
            salt,
            material: r.0.to_vec(),
        })
    }

    /// The subpackets of the hashed area, which the signature covers.
    pub(super) fn hashed_subpackets(&self) -> impl Iterator<Item = Subpacket<'_>> {
        subpackets(&self.hashed[self.hashed_area_start..]).flatten()
    }

    /// The first hashed subpacket of type `typ`.
    fn hashed(&self, typ: u8) -> Option<&[u8]> {
        self.hashed_subpackets()
            .find(|p| p.typ == typ)
            .map(|p| p.data)
    }

    /// A hashed time subpacket of type `typ`, in seconds.
    fn time(&self, typ: u8) -> Option<u32> {
        Some(u32::from_be_bytes(self.hashed(typ)?.try_into().ok()?))
    }

    /// When it was made, in seconds since the epoch.
    pub(super) fn created(&self) -> Option<u32> {
        self.time(subpacket::CREATION_TIME)
    }

    /// How long after it was made it expires, never if zero.
    pub(super) fn expires_after(&self) -> Option<u32> {
        self.time(subpacket::EXPIRATION_TIME)
    }

    /// How long after the key was made it expires, never if zero.
    pub(super) fn key_expires_after(&self) -> Option<u32> {
        self.time(subpacket::KEY_EXPIRATION_TIME)
    }

    /// The issuer subpackets of type `typ`, hashed or not: they're only
    /// hints.
    fn issuers(&self, typ: u8) -> impl Iterator<Item = &[u8]> {
        self.hashed_subpackets()
            .chain(subpackets(&self.unhashed_area).flatten())
            .filter(move |p| p.typ == typ)
            .map(|p| p.data)
    }

    /// The fingerprints of the key that made it, as it says, each prefixed
    /// with the key version.
    fn issuer_fingerprints(&self) -> impl Iterator<Item = &[u8]> {
        self.issuers(subpacket::ISSUER_FINGERPRINT)
    }

    /// The key IDs of the key that made it, as it says.
    fn issuer_key_ids(&self) -> impl Iterator<Item = &[u8]> {
        self.issuers(subpacket::ISSUER_KEY_ID)
    }

    /// Whether it says it was made by `key`: by its fingerprint, else by
    /// its key ID, else not at all.
    pub(super) fn may_be_issued_by(&self, key: &PublicKey) -> bool {
        if self.issuer_fingerprints().next().is_some() {
            self.issuer_fingerprints().any(|f| key.is_fingerprint(f))
        } else if self.issuer_key_ids().next().is_some() {
            self.issuer_key_ids().any(|id| id == key.key_id())
        } else {
            true
        }
    }

    /// Whether it says it was made by `key`, by fingerprint or key ID.
    pub(super) fn names_issuer(&self, key: &PublicKey) -> bool {
        self.issuer_fingerprints().any(|f| key.is_fingerprint(f))
            || self.issuer_key_ids().any(|id| id == key.key_id())
    }

    /// Hash what the signature covers after the data, as
    /// [RFC 9580 section 5.2.4] says, and check the first two bytes of the
    /// hash.
    ///
    /// [RFC 9580 section 5.2.4]: https://www.rfc-editor.org/rfc/rfc9580#section-5.2.4
    pub(super) fn finish_hash(&self, mut ctx: digest::Context) -> Option<digest::Digest> {
        ctx.update(&self.hashed);
        ctx.update(&[self.version, 0xFF]);
        ctx.update(&u32::try_from(self.hashed.len()).ok()?.to_be_bytes());
        let digest = ctx.finish();
        digest.as_ref().starts_with(&self.left16).then_some(digest)
    }
}

/// An OpenPGP certificate ([RFC 9580 section 10.1]): a primary key and
/// what follows it, up to the next primary key.
///
/// [RFC 9580 section 10.1]: https://www.rfc-editor.org/rfc/rfc9580#section-10.1
pub(super) struct Cert {
    pub(super) primary: PublicKey,
    /// Whether it has a key revocation signature.
    pub(super) revoked: bool,
    /// Signatures directly on the primary key, e.g. direct-key ones.
    pub(super) signatures: Vec<Signature>,
    pub(super) users: Vec<User>,
    pub(super) subkeys: Vec<Subkey>,
}

pub(super) struct User {
    pub(super) id: Vec<u8>,
    pub(super) signatures: Vec<Signature>,
}

pub(super) struct Subkey {
    pub(super) key: PublicKey,
    /// Whether it has a subkey revocation signature.
    pub(super) revoked: bool,
    pub(super) signatures: Vec<Signature>,
}

/// Upper-case hex, as GnuPG shows fingerprints.
pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// The type of the signature `body`, also for versions binstall can't read.
fn signature_type(body: &[u8]) -> Option<u8> {
    match body.first()? {
        // v2 has the v3 layout.
        2 | 3 => body.get(2).copied(),
        _ => body.get(1).copied(),
    }
}

impl Cert {
    /// The certificates in `data`, binary, and why any were left out.
    ///
    /// Revocations are found by their type alone, as they're trusted
    /// unchecked anyway. Any other v4 or v6 signature that can't be read
    /// could say when the key expires, so its certificate (or subkey) is
    /// left out, as are those with keys binstall can't read; signatures of
    /// other versions are skipped. It's an error if no certificate is left.
    pub(super) fn parse_many(data: &[u8]) -> Result<(Vec<Self>, Vec<String>), String> {
        /// What the packets that follow are about.
        enum About {
            /// Nothing yet: the first packet must be a public key.
            Start,
            Primary,
            User,
            Subkey,
            /// A user attribute, or a subkey that's left out.
            Nothing,
            /// A certificate that's left out: its packets are ignored.
            Skipped,
        }

        let mut certs: Vec<Self> = Vec::new();
        let mut about = About::Start;
        let mut left_out = Vec::new();
        for packet in packets(data) {
            let (tag, body) = packet?;
            if tag == tag::PUBLIC_KEY {
                about = match PublicKey::parse(body) {
                    Ok(primary) => {
                        certs.push(Self {
                            primary,
                            revoked: false,
                            signatures: Vec::new(),
                            users: Vec::new(),
                            subkeys: Vec::new(),
                        });
                        About::Primary
                    }
                    Err(err) => {
                        left_out.push(format!("a certificate that can't be read: {err}"));
                        About::Skipped
                    }
                };
                continue;
            }
            match about {
                About::Start => {
                    return Err("certificate does not start with a public key".into());
                }
                About::Skipped => continue,
                _ => {}
            }
            let cert = certs.last_mut().expect("a certificate was started");
            match tag {
                tag::SIGNATURE => {
                    let typ = signature_type(body);
                    match about {
                        About::Primary if typ == Some(signature_type::KEY_REVOCATION) => {
                            cert.revoked = true;
                        }
                        About::Subkey if typ == Some(signature_type::SUBKEY_REVOCATION) => {
                            cert.subkeys.last_mut().unwrap().revoked = true;
                        }
                        _ => {}
                    }
                    let signatures = match about {
                        About::Primary => &mut cert.signatures,
                        About::User => &mut cert.users.last_mut().unwrap().signatures,
                        About::Subkey => &mut cert.subkeys.last_mut().unwrap().signatures,
                        About::Nothing => continue,
                        About::Start | About::Skipped => unreachable!(),
                    };
                    match Signature::parse(body) {
                        Ok(signature) => signatures.push(signature),
                        Err(_) if !matches!(body.first(), Some(4 | 6)) => {}
                        Err(err) if matches!(about, About::Subkey) => {
                            let subkey = cert.subkeys.pop().unwrap();
                            left_out.push(format!(
                                "subkey {}: invalid signature: {err}",
                                hex(&subkey.key.fingerprint)
                            ));
                            about = About::Nothing;
                        }
                        Err(err) => {
                            let cert = certs.pop().unwrap();
                            left_out.push(format!(
                                "certificate {}: invalid signature: {err}",
                                hex(&cert.primary.fingerprint)
                            ));
                            about = About::Skipped;
                        }
                    }
                }
                tag::USER_ID => {
                    cert.users.push(User {
                        id: body.to_vec(),
                        signatures: Vec::new(),
                    });
                    about = About::User;
                }
                tag::USER_ATTRIBUTE => about = About::Nothing,
                tag::PUBLIC_SUBKEY => {
                    about = match PublicKey::parse(body) {
                        Ok(key) => {
                            cert.subkeys.push(Subkey {
                                key,
                                revoked: false,
                                signatures: Vec::new(),
                            });
                            About::Subkey
                        }
                        Err(_) => About::Nothing,
                    };
                }
                _ => return Err(format!("unexpected packet with tag {tag} in a certificate")),
            }
        }
        if certs.is_empty() && !left_out.is_empty() {
            return Err(format!("left out {}", left_out.join("; left out ")));
        }
        Ok((certs, left_out))
    }
}

/// The first `max` signatures in `data`, binary, each as is or why it can't
/// be read.
pub(super) fn parse_signatures(
    data: &[u8],
    max: usize,
) -> Result<Vec<Result<Signature, String>>, String> {
    packets(data)
        .take(max)
        .map(|packet| match packet? {
            (tag::SIGNATURE, body) => Ok(Signature::parse(body)),
            (tag, _) => Err(format!("unexpected packet with tag {tag} in a signature")),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packet in the OpenPGP format, with a 1-, 2- or 5-octet length.
    fn packet(tag: u8, body: &[u8]) -> Vec<u8> {
        let len = body.len();
        let header = match len {
            ..192 => vec![len as u8],
            192..8384 => vec![((len - 192) >> 8) as u8 + 192, (len - 192) as u8],
            _ => [&[255][..], &(len as u32).to_be_bytes()].concat(),
        };
        [&[0xC0 | tag][..], &header, body].concat()
    }

    /// A v4 Ed25519 key.
    fn key(seed: u8) -> Vec<u8> {
        [&[4, 0, 0, 0, 0, 27][..], &[seed; 32]].concat()
    }

    /// A v3 signature of type `typ`; its fields aren't read.
    fn v3_signature(typ: u8) -> Vec<u8> {
        [&[3, 5, typ][..], &[0; 20]].concat()
    }

    fn certs(packets: &[Vec<u8>]) -> Result<Vec<Cert>, String> {
        Cert::parse_many(&packets.concat()).map(|(certs, _)| certs)
    }

    #[test]
    fn framing() {
        let user_id = |len| packet(tag::USER_ID, &vec![b'a'; len]);
        for len in [0, 191, 192, 8383, 8384, 70_000] {
            let certs = certs(&[packet(tag::PUBLIC_KEY, &key(1)), user_id(len)]).unwrap();
            assert_eq!(certs[0].users[0].id.len(), len);
        }
        // Legacy format, with 1-, 2- and 4-octet lengths.
        let body = key(1);
        let legacy = |len_type: u8, len: &[u8]| {
            [&[0x80 | (tag::PUBLIC_KEY << 2) | len_type][..], len, &body].concat()
        };
        let len = body.len() as u32;
        for data in [
            legacy(0, &[len as u8]),
            legacy(1, &(len as u16).to_be_bytes()),
            legacy(2, &len.to_be_bytes()),
        ] {
            assert_eq!(Cert::parse_many(&data).unwrap().0.len(), 1);
        }
        // Indeterminate and partial lengths.
        assert!(Cert::parse_many(&legacy(3, &[])).is_err());
        let partial = [&[0xC0 | tag::PUBLIC_KEY, 0xE0][..], &body].concat();
        assert!(Cert::parse_many(&partial).is_err());
        // Truncated.
        let whole = packet(tag::PUBLIC_KEY, &body);
        assert!(Cert::parse_many(&whole[..whole.len() - 1]).is_err());
        assert!(Cert::parse_many(&[0x3F]).is_err());
    }

    /// Unknown packets are ignored if they aren't critical (tags 40 to 63),
    /// as are marker, trust and padding ones.
    #[test]
    fn unknown_packets() {
        let primary = packet(tag::PUBLIC_KEY, &key(1));
        for tag in [tag::MARKER, tag::TRUST, tag::PADDING, 40, 63] {
            assert_eq!(
                certs(&[primary.clone(), packet(tag, b"x")]).unwrap().len(),
                1
            );
        }
        assert!(certs(&[primary.clone(), packet(39, b"x")]).is_err());
        assert!(certs(&[packet(tag::USER_ID, b"a"), primary]).is_err());
    }

    /// Revocations count by their type alone, also those that can't be read.
    #[test]
    fn revocations() {
        let primary = packet(tag::PUBLIC_KEY, &key(1));
        let subkey = packet(tag::PUBLIC_SUBKEY, &key(2));
        let revocation = packet(
            tag::SIGNATURE,
            &v3_signature(signature_type::KEY_REVOCATION),
        );
        let certs_ = certs(&[primary.clone(), revocation]).unwrap();
        assert!(certs_[0].revoked);
        // v2 has the v3 layout.
        let mut v2 = v3_signature(signature_type::KEY_REVOCATION);
        v2[0] = 2;
        let certs_ = certs(&[primary.clone(), packet(tag::SIGNATURE, &v2)]).unwrap();
        assert!(certs_[0].revoked);

        let revocation = packet(
            tag::SIGNATURE,
            &v3_signature(signature_type::SUBKEY_REVOCATION),
        );
        let certs_ = certs(&[primary.clone(), subkey.clone(), revocation]).unwrap();
        assert!(!certs_[0].revoked);
        assert!(certs_[0].subkeys[0].revoked);

        // v4 ones that can't be read leave out their certificate or subkey.
        let broken = |typ| packet(tag::SIGNATURE, &[4, typ, 27]);
        let revoked = broken(signature_type::KEY_REVOCATION);
        assert!(certs(&[primary.clone(), revoked]).is_err());
        let revoked = broken(signature_type::SUBKEY_REVOCATION);
        let (certs_, left_out) = Cert::parse_many(&[primary, subkey, revoked].concat()).unwrap();
        assert!(certs_[0].subkeys.is_empty());
        assert_eq!(left_out.len(), 1, "{left_out:?}");
    }

    /// A v4 Ed25519 signature body with the hashed subpacket `area`.
    fn v4_signature(area: &[u8]) -> Vec<u8> {
        let len = u16::try_from(area.len()).unwrap().to_be_bytes();
        [&[4, 0, 27, 8][..], &len, area, &[0, 0], &[0; 2], &[0; 64]].concat()
    }

    /// Issuer Fingerprints are prefixed with the key version, which must
    /// match too.
    #[test]
    fn issuer_fingerprint() {
        let key = PublicKey::parse(&key(1)).unwrap();
        let issued_by = |version: u8| {
            let data = [&[version][..], &key.fingerprint].concat();
            let subpacket = [
                &[data.len() as u8 + 1, subpacket::ISSUER_FINGERPRINT][..],
                &data,
            ];
            Signature::parse(&v4_signature(&subpacket.concat()))
                .unwrap()
                .may_be_issued_by(&key)
        };
        assert!(issued_by(4));
        assert!(!issued_by(6));
    }

    /// Subpackets are all checked when the signature is read.
    #[test]
    fn invalid_subpackets() {
        assert!(Signature::parse(&v4_signature(&[])).is_ok());
        // Empty, and longer than the area.
        assert!(Signature::parse(&v4_signature(&[0])).is_err());
        assert!(Signature::parse(&v4_signature(&[5, subpacket::CREATION_TIME])).is_err());
    }

    /// A certificate binstall can't read is left out, unless it's the only
    /// one.
    #[test]
    fn unreadable_certificates() {
        let v5 = packet(tag::PUBLIC_KEY, &[5, 0, 0, 0, 0, 28]);
        let user_id = packet(tag::USER_ID, b"a");
        let primary = packet(tag::PUBLIC_KEY, &key(1));
        let certs_ = certs(&[
            v5.clone(),
            user_id.clone(),
            primary.clone(),
            user_id.clone(),
        ]);
        let certs_ = certs_.unwrap();
        assert_eq!(certs_.len(), 1);
        assert_eq!(certs_[0].users.len(), 1);
        assert_eq!(certs(&[primary, v5.clone()]).unwrap().len(), 1);
        assert_eq!(
            certs(&[v5, user_id]).err().unwrap(),
            "left out a certificate that can't be read: unsupported key version 5"
        );
    }
}
