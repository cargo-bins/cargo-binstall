use std::{
    error::Error as StdError,
    iter,
    process::{ExitCode, Termination},
    time::Duration,
};

use binstalk::{
    errors::{Error, Exit, Frame, Result, ResultExt, exit_code},
    helpers::{remote::HickoryDnsError, tasks::AutoAbortJoinHandle},
};
use tokio::runtime::Runtime;
use tracing::{error, info, warn};

use crate::{report::Report, signal::cancel_on_user_sig_term};

pub enum MainExit {
    Success(Option<Duration>),
    Error(Error),
}

impl Termination for MainExit {
    fn report(self) -> ExitCode {
        match self {
            Self::Success(spent) => {
                if let Some(spent) = spent {
                    info!("Done in {spent:?}");
                }
                ExitCode::SUCCESS
            }
            Self::Error(err) => {
                let code = exit_code(&err);

                if err.downcast_ref::<Exit>() == Some(&Exit::UserAbort) {
                    warn!("Installation cancelled");
                    return code;
                }

                let hickory_dns_failed = is_hickory_dns_error(err.frame());
                error!("Fatal error:");
                println!("{:?}", miette::Report::new(Report(err)));

                if hickory_dns_failed {
                    println!(
                        "The built-in hickory-dns resolver could not resolve a hostname. If other programs \
                        on this machine can, retry with `--dns system` (or `BINSTALL_DNS=system`) to use \
                        the operating system's resolver instead."
                    );
                }

                code
            }
        }
    }
}

/// Whether hickory-dns failed anywhere in `frame`. It is in the `source()`
/// chain of the HTTP error, which the tree keeps only as text.
fn is_hickory_dns_error(frame: &Frame) -> bool {
    let error: &(dyn StdError + 'static) = frame.error();
    iter::successors(Some(error), |&err| err.source()).any(|err| err.is::<HickoryDnsError>())
        || frame.children().iter().any(is_hickory_dns_error)
}

impl MainExit {
    pub fn new(res: Result<()>, done: Option<Duration>) -> Self {
        res.map(|()| MainExit::Success(done))
            .unwrap_or_else(MainExit::Error)
    }
}

/// This function would start a tokio multithreading runtime,
/// then `block_on` the task it returns.
///
/// It will cancel the future if user requested cancellation
/// via signal.
pub fn run_tokio_main(
    f: impl FnOnce() -> Result<Option<AutoAbortJoinHandle<Result<()>>>>,
) -> Result<()> {
    let rt = Runtime::new().or_raise_err(Exit::Io)?;
    let _guard = rt.enter();

    if let Some(handle) = f()? {
        rt.block_on(cancel_on_user_sig_term(handle))?
    } else {
        Ok(())
    }
}
