//! Shared types for Binstall's package metadata, install records, and secrets.

pub mod cargo_toml_binstall;
pub mod crate_info;
pub mod secrets;

pub use maybe_owned;
pub use secrets::{RedactUrlUserinfo, Redacted, SecretString, redact_url_userinfo};
