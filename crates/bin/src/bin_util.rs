use std::{
    pin::pin,
    process::{ExitCode, Termination},
    time::Duration,
};

use binstalk::{
    errors::{Error, Exit, FrameExt, IoResultExt, Result, exit_code},
    fs::NativeFs,
    helpers::tasks::AutoAbortJoinHandle,
};
use binstalk_downloader::remote::{CloneFailed, is_hickory_dns_error};
use tokio::{runtime::Runtime, time::timeout};
use tracing::{error, info, warn};

use crate::{report::report, signal::cancel_on_user_sig_term};

/// How long exiting after Ctrl-C or an error waits before it says why, or leaves temporary
/// files.
const PATIENCE: Duration = Duration::from_secs(3);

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
                let code = if err.contains::<CloneFailed>() {
                    Exit::Git.into()
                } else {
                    exit_code(&err)
                };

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
///
/// Exiting after Ctrl-C or an error waits for what is uncancellable.
pub fn run_tokio_main(
    f: impl FnOnce(NativeFs) -> Result<Option<AutoAbortJoinHandle<Result<()>>>>,
) -> Result<()> {
    let rt = Runtime::new().or_raise_io()?;
    let guard = rt.enter();

    let fs = NativeFs::default();
    // Dropped before the runtime, which waits for its blocking tasks.
    let cancel = fs.cancel_on_drop();

    let Some(handle) = f(fs.clone())? else {
        return Ok(());
    };
    let result = rt.block_on(cancel_on_user_sig_term(handle)).flatten();

    if result.is_err() {
        drop(cancel);
        rt.block_on(async {
            let mut finished = pin!(fs.wait_for_uncancellable());
            if timeout(PATIENCE, &mut finished).await.is_err() {
                warn!("Finishing what can't be stopped halfway, such as installing a crate and recording it");
                finished.await
            }
        });
        // A thread blocked by the file system can't be cancelled, and only temporary files
        // are left if it is abandoned.
        drop(guard);
        rt.shutdown_timeout(PATIENCE);
    }
    result
}
