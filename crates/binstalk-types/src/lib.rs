//! Shared types for Binstall's package metadata, install records, and secrets.

pub mod cargo_toml_binstall;
pub mod crate_info;
#[cfg(feature = "exn")]
pub mod errors;
pub mod package_files;
pub mod secrets;
pub mod tasks;
pub mod temp_dir;

pub use maybe_owned;
pub use package_files::{LinkKind, PackageFile, PackageFiles};
pub use secrets::{RedactUrl, Redacted, SecretString, SecretUrl, ZeroizableUrl, redact_url};
pub use tasks::AutoAbortJoinHandle;
pub use temp_dir::{TempDir, WeakTempDir};
