//! Shared types for Binstall's package metadata, install records, and secrets.

pub mod cargo_toml_binstall;
pub mod crate_info;
pub mod secrets;
pub mod temp_dir;

pub use maybe_owned;
pub use secrets::{RedactUrl, Redacted, SecretString, SecretUrl, ZeroizableUrl, redact_url};
pub use temp_dir::{TempDir, WeakTempDir};
