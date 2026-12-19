use std::{num::NonZeroUsize, thread::available_parallelism};

use jobslot::Client;
use once_cell::sync::OnceCell;

use crate::errors::{IoResultExt, Result};

#[derive(Debug)]
pub struct LazyJobserverClient(OnceCell<Client>);

impl LazyJobserverClient {
    /// This must be called at the start of the program since
    /// `Client::from_env` requires that.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        // Safety:
        //
        // Client::from_env is unsafe because from_raw_fd is unsafe.
        // It doesn't do anything that is actually unsafe, like
        // dereferencing pointer.
        let opt = unsafe { Client::from_env() };
        Self(opt.map_or_else(OnceCell::new, OnceCell::with_value))
    }

    /// Creating the client only makes a pipe (a semaphore on Windows), so it
    /// doesn't block.
    pub fn get(&self) -> Result<&Client> {
        self.0.get_or_try_init(|| {
            let ncore = available_parallelism().map(NonZeroUsize::get).unwrap_or(1);
            Client::new(ncore).or_raise_io()
        })
    }
}
