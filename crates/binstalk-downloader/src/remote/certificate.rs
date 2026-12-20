use binstalk_types::errors::Result;
#[cfg(feature = "__tls")]
use reqwest::tls;
#[cfg(all(feature = "rustls", feature = "hickory-dns"))]
use rustls_crate::pki_types::{CertificateDer, pem::PemObject};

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

        // Split here, to keep each certificate's DER too.
        #[cfg(all(feature = "rustls", feature = "hickory-dns"))]
        return CertificateDer::pem_slice_iter(pem.as_ref())
            .map(|der| Self::from_der(der?))
            .collect();

        #[cfg(all(
            feature = "__tls",
            not(all(feature = "rustls", feature = "hickory-dns"))
        ))]
        Ok(tls::Certificate::from_pem_bundle(pem.as_ref())?
            .into_iter()
            .map(|reqwest| Self { reqwest })
            .collect())
    }
}
