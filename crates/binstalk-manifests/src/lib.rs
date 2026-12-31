//! Manifest formats and utilities.
//!
//! There are three types of manifests Binstall may deal with:
//! - manifests that define how to fetch and install a package
//!   ([Cargo.toml's `[metadata.binstall]`][cargo_toml_binstall]);
//! - manifests that record which packages _are_ installed ([Cargo's `.crates.toml` and
//!   `.crates2.json` and Binstall's `crates-v1.json`][crates_manifests]);
//! - manifests that specify which packages _to_ install (currently none).
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod binstall_crates_v1;
pub mod binstall_settings;
pub mod cargo_config;
mod cargo_crates_v1;
mod cargo_crates_v2;
pub mod cargo_credentials;
/// Cargo's `.crates.toml` and `.crates2.json` and Binstall's `crates-v1.json`.
pub mod crates_manifests;
pub mod netrc;
pub mod old_bins;
mod overwrite;

pub use binstalk_types::{cargo_toml_binstall, crate_info};
