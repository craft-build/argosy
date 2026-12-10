//! Store errors. Callers branch on these: damage to content is never handled
//! like damage to a rebuildable index.

use std::path::{Path, PathBuf};
use std::{fmt, io};

use super::Digest;

/// The store's result type.
pub type Result<T> = std::result::Result<T, StoreError>;

/// Everything that can go wrong in the store.
#[non_exhaustive]
#[derive(Debug)]
pub enum StoreError {
    /// The filesystem refused an operation.
    Io { path: PathBuf, source: io::Error },
    /// A content file or manifest does not match its own digest or layout.
    Corrupt { path: PathBuf, reason: String },
    /// Written by a newer argosy. Never overwritten by this one.
    UnsupportedVersion { path: PathBuf, version: u32 },
    /// A manifest lists a pack that is not on disk.
    MissingPack { id: Digest },
    /// A local version that retention has dropped, so history no longer
    /// holds it.
    VersionGone { pack: Digest },
    /// A local edit's [`super::Expect`] did not hold; nothing was written.
    Conflict { path: String, found: Option<Digest> },
    /// A bundle file path that is not plain, relative, and `/`-separated, or
    /// that clashes with another path in the bundle.
    InvalidPath { path: String },
    /// A project slug, bundle name, or commit that cannot be stored.
    InvalidName { name: String },
    /// Passages or vectors that do not fit the pack or the spec.
    InvalidIndex { reason: String },
    /// No such file in the pack.
    NotFound { path: String },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "I/O error on `{}`: {source}", path.display()),
            Self::Corrupt { path, reason } => {
                write!(f, "`{}` is damaged: {reason}", path.display())
            }
            Self::UnsupportedVersion { path, version } => write!(
                f,
                "`{}` uses store format {version}; upgrade argosy to read it",
                path.display()
            ),
            Self::MissingPack { id } => write!(f, "pack `{id}` is missing from the store"),
            Self::VersionGone { pack } => write!(
                f,
                "version `{pack}` of the local bundle is no longer kept: history holds the \
                 newest {} versions and the last version of each day for {} days",
                super::retention::KEPT_PREVIOUS,
                super::retention::KEPT_DAYS
            ),
            Self::Conflict { path, found: None } => {
                write!(f, "`{path}` does not exist (it may have been deleted)")
            }
            Self::Conflict {
                path,
                found: Some(found),
            } => write!(f, "`{path}` changed since it was read (now `{found}`)"),
            Self::InvalidPath { path } => write!(f, "invalid bundle file path `{path}`"),
            Self::InvalidName { name } => write!(f, "invalid store name `{name}`"),
            Self::InvalidIndex { reason } => write!(f, "invalid index input: {reason}"),
            Self::NotFound { path } => write!(f, "no file `{path}` in this bundle"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Attaches `path` to an I/O error.
pub(super) fn io_at(path: &Path) -> impl FnOnce(io::Error) -> StoreError + '_ {
    move |source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    }
}
