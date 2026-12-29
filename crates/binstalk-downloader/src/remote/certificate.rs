use std::path::Path;

#[cfg(feature = "__tls")]
use binstalk_types::errors::ResultExt;
use binstalk_types::{errors::Result, fs::Fs};
#[cfg(feature = "__tls")]
use reqwest::tls;
#[cfg(feature = "__tls")]
use rustls_pki_types::{CertificateDer, pem::PemObject};
use tracing::warn;

#[derive(Clone, Debug)]
pub struct Certificate {
    #[cfg(feature = "__tls")]
    pub(super) reqwest: tls::Certificate,
    /// The same certificates, also trusted for DNS over TLS.
    #[cfg(all(feature = "rustls", feature = "hickory-dns"))]
    pub(super) der: Vec<CertificateDer<'static>>,
}

#[cfg_attr(not(feature = "__tls"), allow(unused_variables))]
impl Certificate {
    /// Create a Certificate from a binary DER encoded certificate
    pub fn from_der(der: impl AsRef<[u8]>) -> Result<Self> {
        let der = der.as_ref();
        Ok(Self {
            #[cfg(feature = "__tls")]
            reqwest: tls::Certificate::from_der(der)?,
            #[cfg(all(feature = "rustls", feature = "hickory-dns"))]
            der: vec![CertificateDer::from(der.to_vec())],
        })
    }

    /// Create a Certificate from a PEM encoded certificate
    pub fn from_pem(pem: impl AsRef<[u8]>) -> Result<Self> {
        let pem = pem.as_ref();
        Ok(Self {
            #[cfg(feature = "__tls")]
            reqwest: tls::Certificate::from_pem(pem)?,
            #[cfg(all(feature = "rustls", feature = "hickory-dns"))]
            der: CertificateDer::pem_slice_iter(pem).collect::<Result<_, _>>()?,
        })
    }

    /// Create a Certificate for each certificate of a PEM encoded bundle,
    /// skipping any text between them. Fails if any certificate's PEM
    /// armor or base64 is malformed.
    pub fn from_pem_bundle(pem: impl AsRef<[u8]>) -> Result<Vec<Self>> {
        #[cfg(not(feature = "__tls"))]
        return Ok(Vec::new());

        #[cfg(feature = "__tls")]
        CertificateDer::pem_slice_iter(pem.as_ref())
            .map(|der| Self::from_der(der.or_raise_simple_msg("invalid certificate encoding")?))
            .collect()
    }

    /// The certificates of a PEM bundle or a DER file, none if it is neither.
    pub fn load(fs: &dyn Fs, path: &Path) -> Result<Vec<Self>> {
        use std::io::{BufRead, BufReader, Read};

        const PEM: &[u8] = b"-----BEGIN CERTIFICATE-----";
        // The SEQUENCE header of a certificate, with a 2-byte length.
        const DER: &[u8] = b"\x30\x82";
        // Text before the first certificate of a bundle, such as the comments
        // of curl's cacert.pem, is skipped (rustls and OpenSSL skip it too),
        // up to this size.
        const MAX_PREAMBLE: u64 = 64 * 1024;

        let mut file = BufReader::new(fs.open(path)?);
        let mut buffer = Vec::new();

        let is_der = file.fill_buf()?.starts_with(DER);
        if !is_der {
            // Only the head decides the type: the rest of a file that is not a
            // certificate is never read.
            let mut preamble = (&mut file).take(MAX_PREAMBLE);
            while !buffer.starts_with(PEM) {
                buffer.clear();
                if preamble.read_until(b'\n', &mut buffer)? == 0 {
                    warn!(
                        "Unable to load {}: Expected pem or der certificate",
                        path.display()
                    );

                    return Ok(Vec::new());
                }
            }
        }

        file.read_to_end(&mut buffer)?;
        if is_der {
            Self::from_der(&buffer).map(|cert| vec![cert])
        } else {
            Self::from_pem_bundle(&buffer)
        }
    }
}

#[cfg(all(test, feature = "rustls", feature = "hickory-dns"))]
mod tests {
    use std::{
        fs,
        num::{NonZeroU16, NonZeroU64},
    };

    use binstalk::fs::NativeFs;
    use binstalk_types::errors::Exn;

    use super::*;
    use crate::remote::Client;

    const PEM: &str = include_str!("../../../bin/tests/root-certificates/isrg-root-x2.pem");
    const DER: &[u8] = include_bytes!("../../../bin/tests/root-certificates/isrg-root-x2.der");

    /// DoT trusts `--root-certificates` through the DER kept here.
    #[test]
    fn pem_bundle_keeps_each_der() {
        let certs = Certificate::from_pem_bundle(format!("{PEM}\ncomment\n{PEM}")).unwrap();
        assert_eq!(certs.len(), 2);
        for cert in certs {
            assert_eq!(cert.der.len(), 1);
            assert_eq!(cert.der[0].as_ref(), DER);
        }
    }

    #[test]
    #[cfg(any(feature = "rustls", feature = "native-tls"))]
    fn root_certificate_types() {
        const PEM: &[u8] = include_bytes!("../../../bin/tests/root-certificates/isrg-root-x2.pem");
        const DER: &[u8] = include_bytes!("../../../bin/tests/root-certificates/isrg-root-x2.der");

        let dir = tempfile::TempDir::new().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _rt = rt.enter();
        let read = |contents: &[u8]| {
            let path = dir.path().join("cert");
            fs::write(&path, contents).unwrap();
            let certs = Certificate::load(&NativeFs::default(), &path)?;
            let count = certs.len();
            // With rustls, certificates are only parsed here.
            Client::new(
                "binstall-test",
                None,
                false,
                Default::default(),
                NonZeroU16::new(1).unwrap(),
                NonZeroU64::new(1).unwrap(),
                certs,
            )
            .unwrap();
            Ok::<_, Exn>(count)
        };
        let crlf = String::from_utf8(PEM.to_vec())
            .unwrap()
            .replace('\n', "\r\n");

        assert_eq!(read(PEM).unwrap(), 1);
        assert_eq!(read(crlf.as_bytes()).unwrap(), 1);
        assert_eq!(read(&[PEM, PEM].concat()).unwrap(), 2);
        assert_eq!(read(DER).unwrap(), 1);

        // Bundles with text before their certificates: curl's comments,
        // the `openssl x509 -text` dumps of LibreSSL's cert.pem.
        let curl = b"##\n## Bundle of CA Root Certificates\n##\n\n";
        assert_eq!(read(&[&curl[..], PEM, b"\n", PEM].concat()).unwrap(), 2);
        let libressl = b"### ISRG\n\n=== /C=US/O=ISRG/CN=ISRG Root X2\nCertificate:\n    Data:\n";
        assert_eq!(read(&[&libressl[..], PEM].concat()).unwrap(), 1);

        // Other files are skipped.
        assert_eq!(read(b"").unwrap(), 0);
        assert_eq!(read(b"hello\n").unwrap(), 0);
        assert_eq!(read(b"# only a comment").unwrap(), 0);
        assert_eq!(read(&PEM[..20]).unwrap(), 0);
        assert_eq!(read(&[&b"   "[..], PEM].concat()).unwrap(), 0);
        assert_eq!(read(&[&b"\n"[..], DER].concat()).unwrap(), 0);
        // So is a certificate after more text than a bundle starts with:
        // its armor line must start within the first 64 KiB.
        let preamble = |len| [&vec![b'#'; len][..], b"\n", PEM].concat();
        assert_eq!(read(&preamble(64 * 1024 - 1 - 27)).unwrap(), 1);
        assert_eq!(read(&preamble(64 * 1024 - 1)).unwrap(), 0);

        // Broken base64 is an error, even after a good certificate.
        let broken = String::from_utf8(PEM.to_vec())
            .unwrap()
            .replacen("MII", "!II", 1);
        read(broken.as_bytes()).unwrap_err();
        read(&[PEM, broken.as_bytes()].concat()).unwrap_err();
    }
}
