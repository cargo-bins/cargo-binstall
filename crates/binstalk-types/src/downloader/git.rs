use std::{fmt, ops::Deref, path::Path, sync::Arc};

use compact_str::CompactString;

use super::Url;
use crate::errors::Result;

/// The reference that [`Git::fetch_head`] fetches to.
pub const FETCHED_HEAD: &str = "refs/remotes/origin/HEAD";

/// Tells a failed [`Git::shallow_clone`] from other errors.
#[derive(Clone, Copy, Debug)]
pub struct CloneFailed;

impl fmt::Display for CloneFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("git clone failed")
    }
}

impl std::error::Error for CloneFailed {}

/// The operations of git, all of which block. Once cancelled, those that have to receive
/// objects fail.
pub trait Git: fmt::Debug + Send + Sync {
    /// Clone only the commit of `reference` and check it out in `path`, an empty directory.
    ///
    /// Returns its hash, or an error with a [`CloneFailed`].
    fn shallow_clone(
        &self,
        url: &Url,
        reference: &GitReference,
        path: &Path,
    ) -> Result<CompactString>;

    /// Fetch the `HEAD` of `url` as [`FETCHED_HEAD`] into the clone at `path`, which stays
    /// shallow or full, or into a new shallow one if `init`.
    ///
    /// Also returns whether anything had to be fetched.
    fn fetch_head(
        &self,
        url: &Url,
        path: &Path,
        init: bool,
    ) -> Result<(Box<dyn GitRepository>, bool)>;

    /// Open the repository at `path`.
    fn open(&self, path: &Path) -> Result<Box<dyn GitRepository>>;

    /// Cancel the operation that is running and all later ones.
    fn cancel(&self);
}

impl dyn Git {
    /// Cancel it when the returned guard is dropped, such as with the future that waits for
    /// an operation. The task that runs the operation needs a clone of the `Arc` in it.
    pub fn cancel_on_drop(self: Arc<Self>) -> CancelGitOnDrop {
        CancelGitOnDrop::new(self)
    }
}

/// Cancels the [`Git`] in it when dropped.
#[derive(Debug)]
#[must_use = "it is cancelled at once if this is dropped"]
pub struct CancelGitOnDrop<T: Git + ?Sized = dyn Git>(Arc<T>);

impl<T: Git + ?Sized> CancelGitOnDrop<T> {
    pub fn new(git: Arc<T>) -> Self {
        Self(git)
    }
}

impl<T: Git + ?Sized> Deref for CancelGitOnDrop<T> {
    type Target = Arc<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Git + ?Sized> Drop for CancelGitOnDrop<T> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// An open git repository. Reading it blocks.
pub trait GitRepository: fmt::Debug + Send + Sync {
    fn git_dir(&self) -> &Path;

    /// The content of the file `path` at `reference`, or `None` if there is none.
    fn read(&self, reference: &str, path: &Path) -> Result<Option<Vec<u8>>>;
}

/// Which commit to check out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GitReference {
    /// The commit the remote `HEAD` points to.
    #[default]
    DefaultBranch,
    /// `--branch`
    Branch(CompactString),
    /// `--tag`
    Tag(CompactString),
    /// `--rev`
    Rev(CompactString),
}
