//! Check that a downloaded executable can run on this system, before it
//! is installed.
//!
//! Detecting the host's targets says which *kinds* of binaries run here,
//! but a given binary can still need a dynamic loader the host lacks (a
//! musl binary linked dynamically on a glibc host), or a newer glibc than
//! the host's. [`check`] reads both from the binary, which it never runs.
//! For glibc, it runs a probe executable of its own instead, needing the
//! same versions from `libc.so.6`, so that glibc's loader decides, also
//! for a binary of another architecture run by an emulator with a sysroot
//! of its own. Only loaders it knows are run, so a binary naming another
//! one, e.g. in a Nix store, isn't checked for glibc versions, and
//! neither is any binary where the probe can't be run at all (no
//! executable memfd, and a `noexec` temporary directory). Shared
//! libraries other than glibc aren't checked: the user
//! may be expected to install them. When something can't be determined,
//! the binary passes. The check only does something on Linux and Android.

use std::{error::Error, fmt};

/// The most versions [`available_glibc_versions`] asks the host about:
/// what one probe holds, next to the version it adds of its own.
pub const MAX_GLIBC_VERSIONS: usize = 255;

cfg_select! {
    any(target_os = "linux", target_os = "android") => {
        mod linux;
        pub use linux::{available_glibc_versions, check};
    }
    _ => {
        /// Check whether the executable at `path` can run here: always
        /// `Ok` on this OS.
        pub async fn check(_path: &std::path::Path) -> Result<(), Incompatible> {
            Ok(())
        }

        /// The `versions` of glibc that binaries for `target` can need
        /// and still run here: none on this OS.
        pub async fn available_glibc_versions<'a, V: AsRef<str>>(
            _target: &str,
            _versions: &'a [V],
        ) -> Vec<&'a str> {
            Vec::new()
        }
    }
}

/// Why a binary can't run on this system.
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum Incompatible {
    /// The binary's dynamic loader (its `PT_INTERP`) isn't installed.
    Loader { interp: String },
    /// The binary needs a `GLIBC_*` version the system's `libc.so.6`
    /// doesn't define, e.g. `needed` is `2.39`, or `ABI_DT_RELR` (glibc
    /// 2.36).
    Glibc {
        needed: String,
        /// Always empty: glibc's loader, which now does the check,
        /// doesn't report which versions it has.
        #[deprecated(note = "always empty")]
        available: String,
    },
}

impl fmt::Display for Incompatible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loader { interp } if interp.contains("ld-musl-") => write!(
                f,
                "its dynamic loader {interp} is missing (it is dynamically linked against musl libc)"
            ),
            Self::Loader { interp } => write!(f, "its dynamic loader {interp} is missing"),
            Self::Glibc { needed, .. } => {
                write!(
                    f,
                    "it needs GLIBC_{needed}, which this system's glibc lacks"
                )
            }
        }
    }
}

impl Error for Incompatible {}
