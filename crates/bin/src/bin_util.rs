use std::{
    process::{ExitCode, Termination},
    time::Duration,
};

use binstalk::{
    errors::{Error, Exit, IoResultExt, Result, exit_code},
    helpers::{remote::is_hickory_dns_error, tasks::AutoAbortJoinHandle},
};
use tokio::runtime::Runtime;
use tracing::{error, info, warn};

use crate::{report::report, signal::cancel_on_user_sig_term};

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

                error!("Fatal error:");
                println!("{:?}", report(&err));

                if is_hickory_dns_error(err.frame()) {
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
    let rt = Runtime::new().or_raise_io()?;
    let guard = rt.enter();

    let Some(handle) = f()? else {
        return Ok(());
    };
    let res = rt.block_on(cancel_on_user_sig_term(handle)).flatten();

    if res.is_err() {
        // Dropping the runtime waits for its blocking tasks. That lets them
        // clean up, or finish an install, but a git fetch from a server that
        // never answers may never end.
        drop(guard);
        rt.shutdown_timeout(Duration::from_secs(5));
    }

    res
}
