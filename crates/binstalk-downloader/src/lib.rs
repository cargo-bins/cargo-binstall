#![cfg_attr(test, allow(clippy::disallowed_methods))]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub use bytes;
pub mod download;
pub mod remote;
mod utils;

#[cfg(feature = "__test-server")]
#[doc(hidden)]
pub mod fake_remote;
#[cfg(any(test, feature = "__test-server"))]
#[doc(hidden)]
pub mod test_server;
