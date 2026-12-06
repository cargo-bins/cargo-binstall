#![cfg_attr(docsrs, feature(doc_cfg))]

pub use bytes;
pub mod download;
pub mod remote;
pub mod temp_dir;
mod utils;

#[cfg(any(test, feature = "__test-server"))]
#[doc(hidden)]
pub mod test_server;
