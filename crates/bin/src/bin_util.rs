use std::{
    mem,
    pin::pin,
    process::{ExitCode, Termination},
    time::Duration,
};

use binstalk::{
    errors::{Error, Exit, IoResultExt, Result, exit_code},
    fs::NativeFs,
    helpers::{remote::is_hickory_dns_error, tasks::AutoAbortJoinHandle},
};
use tokio::{runtime::Runtime, sync::Mutex, time::timeout};
use tracing::{error, info, warn};

use crate::{report::report, signal::cancel_on_user_sig_term};

/// How long exiting after Ctrl-C or an error waits before it says why, or leaves temporary
/// files.
const PATIENCE: Duration = Duration::from_secs(3);

/// Held while crates are installed and recorded, and for good once it exits after Ctrl-C or
/// an error.
pub static INSTALLING: Mutex<()> = Mutex::const_new(());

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
    f: impl FnOnce(NativeFs) -> Result<Option<AutoAbortJoinHandle<Result<()>>>>,
) -> Result<()> {
    let rt = Runtime::new().or_raise_io()?;
    let guard = rt.enter();

    let fs = NativeFs::default();
    // Dropped before the runtime, which waits for its blocking tasks.
    let cancel = fs.cancel_on_drop();

    let Some(handle) = f(fs)? else {
        return Ok(());
    };
    let result = rt.block_on(cancel_on_user_sig_term(handle)).flatten();

    if result.is_err() {
        drop(cancel);
        let installing = rt.block_on(async {
            let mut finished = pin!(INSTALLING.lock());
            if let Ok(installing) = timeout(PATIENCE, &mut finished).await {
                return installing;
            }
            warn!("Finishing what is being installed, so that it is complete and recorded");
            finished.await
        });
        // Never unlocked, so an abandoned thread can't begin to install.
        mem::forget(installing);
        // A thread blocked by the file system can't be cancelled, and only temporary files
        // are left if it is abandoned.
        drop(guard);
        rt.shutdown_timeout(PATIENCE);
    }
    result
}
