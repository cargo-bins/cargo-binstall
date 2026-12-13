//! Hashing a package with aws-lc-rs as it downloads, for the verifiers that
//! only need its digest: SSH, Sigstore and GitHub attestations.

use aws_lc_rs::digest::{Algorithm, Context, Digest};
use binstalk_downloader::download::DataVerifier;
use bytes::Bytes;

/// Hashes a package as it downloads, for `verifier` to check its digest
/// once it is done.
pub(super) struct Hashing<'a, V> {
    verifier: &'a V,
    context: Context,
}

impl<'a, V> Hashing<'a, V> {
    pub(super) fn new(verifier: &'a V, algorithm: &'static Algorithm) -> Self {
        Self {
            verifier,
            context: Context::new(algorithm),
        }
    }

    /// The verifier, and the digest of the package.
    pub(super) fn finish(self) -> (&'a V, Digest) {
        (self.verifier, self.context.finish())
    }
}

impl<V: Sync> DataVerifier for Hashing<'_, V> {
    fn update(&mut self, data: &Bytes) {
        self.context.update(data);
    }
}
