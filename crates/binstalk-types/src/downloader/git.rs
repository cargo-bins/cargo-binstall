use std::{fmt, path::Path, sync::Arc};

use compact_str::CompactString;

use super::Url;
use crate::errors::Result;

/// The reference that [`Git::fetch_head`] fetches to.
pub const FETCHED_HEAD: &str = "refs/remotes/origin/HEAD";

/// The operations of git, all of which block. Once cancelled, those that have to receive
/// objects fail.
pub trait Git: fmt::Debug + Send + Sync {
    /// Clone only the commit of `reference` and check it out in `path`, an empty directory.
    ///
    /// Returns its hash.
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

    /// Cancel the operation that is running and all later ones, see [`CancelGitOnDrop`].
    fn cancel(&self);
}

/// Cancels a [`Git`] when dropped, such as with the future that waits for it.
#[derive(Debug)]
#[must_use = "it is cancelled at once if this is dropped"]
pub struct CancelGitOnDrop(pub Arc<dyn Git>);

impl Drop for CancelGitOnDrop {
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
