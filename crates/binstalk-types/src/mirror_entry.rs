use std::fmt;

use crate::SecretString;

/// A mirror as a `FROM = TO` entry, as `--mirror` and binstall.toml's
/// `[mirrors]` write it.
///
/// Its `Debug` must not show `TO`'s credentials: the settings holding it are
/// logged.
pub trait MirrorEntry: Sized + fmt::Debug {
    /// Why an entry is invalid. It must not hold `TO`, which may have
    /// credentials.
    type Error: fmt::Display;

    fn from_entry(from: &str, to: SecretString) -> Result<Self, Self::Error>;

    /// `FROM` and `TO` to write back, `TO` with its credentials.
    fn entry(&self) -> (&str, &str);
}
