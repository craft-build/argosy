//! Where an opened bundle's files come from: a directory, or a content pack
//! in the store. Readers ask a [`BundleFiles`] and never join onto a root.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

use snafu::ResultExt;

use crate::error::{Error, IoSnafu, Result};
use crate::store::{Pack, PackEntry, PackFile, StoreError};

use super::walk::{WalkEntry, WalkResult, sorted_walk};

/// What an entry is, as the filesystem reports it without following links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Dir,
    File,
    Symlink,
    /// Anything else a directory can hold (a socket, a fifo): present, never read.
    Other,
}

/// What the two forms of bundle storage agree on.
///
/// Paths are relative to the bundle root. A directory never exposes a
/// symlink: its target may lie outside the bundle, or bring outside content
/// in, so a link — or anything reached through one — is invisible. A pack
/// holds plain files only, since links were materialized or refused when it
/// was written, and no empty directories: a directory exists there iff a
/// file lives under it.
pub(crate) trait BundleFiles {
    /// The bundle's directory, for the few steps that write or checkpoint
    /// files beside it; `None` for a pack.
    fn root(&self) -> Option<&Path>;

    /// What sits at `rel`; `None` if nothing does, or a parent component
    /// is a symlink or not a directory.
    fn kind(&self, rel: &Path) -> Option<EntryKind>;

    /// The content of the regular file at `rel`: `None` unless `kind` is
    /// [`EntryKind::File`].
    fn read(&self, rel: &Path) -> Result<Option<Vec<u8>>>;

    /// The entries directly inside the directory at `rel`, sorted by name,
    /// without the derivative `.argosy/` and `.git/`. An unreadable
    /// directory is an error; `rel` is taken to exist.
    fn read_dir(&self, rel: &Path) -> Result<Vec<(OsString, EntryKind)>>;

    /// Every entry under `rel`, sorted by relative path; read failures are
    /// collected, never fatal.
    fn walk(&self, rel: &Path) -> WalkResult;
}

/// A bundle's files listed by `/`-separated path: a pack, or the files an
/// import would leave, before they are stored anywhere.
pub(crate) trait Listed {
    /// The paths at or after `prefix` that lie under it, in path order.
    fn paths_from<'a>(&'a self, prefix: &str) -> Vec<&'a str>;

    /// Whether a file is listed at exactly `path`.
    fn has(&self, path: &str) -> bool;

    /// The content at `path`; `None` when there is no such file.
    fn read_listed(&self, path: &str) -> Result<Option<Vec<u8>>>;
}

/// A bundle's files before they are stored: what an import would leave.
pub(crate) struct Staged<'a>(pub(crate) &'a [PackFile]);

impl Listed for Staged<'_> {
    fn paths_from<'a>(&'a self, prefix: &str) -> Vec<&'a str> {
        let mut paths: Vec<&str> = self.0.iter().map(|file| file.path.as_str()).collect();
        paths.sort_unstable();
        let start = paths.partition_point(|path| *path < prefix);
        paths[start..]
            .iter()
            .take_while(|path| path.starts_with(prefix))
            .copied()
            .collect()
    }

    fn has(&self, path: &str) -> bool {
        self.0.iter().any(|file| file.path == path)
    }

    fn read_listed(&self, path: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .0
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.bytes.clone()))
    }
}

/// A bundle's files as [`Argosy`](super::Argosy) owns them.
#[derive(Debug)]
pub(crate) enum Source {
    Directory(PathBuf),
    Pack(Pack),
}

impl Source {
    pub(crate) fn directory(root: impl Into<PathBuf>) -> Self {
        Self::Directory(root.into())
    }
}

impl BundleFiles for Source {
    fn root(&self) -> Option<&Path> {
        match self {
            Self::Directory(root) => Some(root),
            Self::Pack(_) => None,
        }
    }

    fn kind(&self, rel: &Path) -> Option<EntryKind> {
        match self {
            Self::Directory(root) => locate(root, rel).map(|(_, kind)| kind),
            Self::Pack(pack) => pack.kind(rel),
        }
    }

    fn read(&self, rel: &Path) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Directory(root) => match locate(root, rel) {
                Some((path, EntryKind::File)) => {
                    fs::read(&path).map(Some).context(IoSnafu { path })
                }
                _ => Ok(None),
            },
            // The inherent `Pack::read` takes a pack path; the trait's takes a `Path`.
            Self::Pack(pack) => BundleFiles::read(pack, rel),
        }
    }

    fn read_dir(&self, rel: &Path) -> Result<Vec<(OsString, EntryKind)>> {
        match self {
            Self::Directory(root) => read_directory(root, rel),
            Self::Pack(pack) => pack.read_dir(rel),
        }
    }

    fn walk(&self, rel: &Path) -> WalkResult {
        match self {
            Self::Directory(root) => sorted_walk(root, rel),
            Self::Pack(pack) => pack.walk(rel),
        }
    }
}

/// Directories that are never bundle content: a derived index and git's own
/// state. The walk skips them at any depth, and a pack never stores them.
fn is_derived(name: &str) -> bool {
    name == ".argosy" || name == ".git"
}

/// `rel` as a pack lists paths: `/`-separated.
fn posix(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

/// What every path under `rel` starts with; nothing for the root.
fn prefix(rel: &Path) -> String {
    if rel.as_os_str().is_empty() {
        String::new()
    } else {
        format!("{}/", posix(rel))
    }
}

/// The entries at or after `prefix` whose path lies under it.
fn under<'a>(pack: &'a Pack, prefix: &str) -> impl Iterator<Item = &'a PackEntry> + 'a {
    let start = pack
        .entries()
        .partition_point(|entry| entry.path.as_str() < prefix);
    let rest = &pack.entries()[start..];
    let end = rest.partition_point(|entry| entry.path.starts_with(prefix));
    rest[..end].iter()
}

impl Listed for Pack {
    fn paths_from<'a>(&'a self, prefix: &str) -> Vec<&'a str> {
        under(self, prefix)
            .map(|entry| entry.path.as_str())
            .collect()
    }

    fn has(&self, path: &str) -> bool {
        self.entry(path).is_some()
    }

    fn read_listed(&self, path: &str) -> Result<Option<Vec<u8>>> {
        match Pack::read(self, path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(StoreError::NotFound { .. }) => Ok(None),
            Err(StoreError::Io { path, source }) => Err(Error::Io { path, source }),
            Err(source) => Err(Error::Store { source }),
        }
    }
}

/// Every bundle of listed files reads the same way: a directory exists
/// where a file lives under it, and nothing else does.
impl<T: Listed> BundleFiles for T {
    fn root(&self) -> Option<&Path> {
        None
    }

    fn kind(&self, rel: &Path) -> Option<EntryKind> {
        if rel.as_os_str().is_empty() {
            return Some(EntryKind::Dir);
        }
        let path = posix(rel);
        if self.has(&path) {
            return Some(EntryKind::File);
        }
        self.paths_from(&prefix(rel))
            .first()
            .map(|_| EntryKind::Dir)
    }

    fn read(&self, rel: &Path) -> Result<Option<Vec<u8>>> {
        self.read_listed(&posix(rel))
    }

    fn read_dir(&self, rel: &Path) -> Result<Vec<(OsString, EntryKind)>> {
        let prefix = prefix(rel);
        let mut out: Vec<(OsString, EntryKind)> = Vec::new();
        for path in self.paths_from(&prefix) {
            let rest = &path[prefix.len()..];
            // Sorted by path, so a directory's entries are consecutive.
            let (name, kind) = match rest.split_once('/') {
                Some((dir, _)) => (dir, EntryKind::Dir),
                None => (rest, EntryKind::File),
            };
            if is_derived(name) || out.last().is_some_and(|(last, _)| last == name) {
                continue;
            }
            out.push((name.to_string().into(), kind));
        }
        // Name order, as the directory form lists them: path order would put
        // `deploy-notes.md` before `deploy/`, since `-` sorts below `/`.
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn walk(&self, rel: &Path) -> WalkResult {
        let prefix = prefix(rel);
        let mut walk = WalkResult::default();
        let mut dirs: HashSet<PathBuf> = HashSet::new();
        for path in self.paths_from(&prefix) {
            let rest = &path[prefix.len()..];
            let mut components = rest.split('/');
            let file = components.next_back().unwrap_or_default();
            let mut path = rel.to_path_buf();
            let mut derived = false;
            for component in components {
                path.push(component);
                if is_derived(component) {
                    derived = true;
                    break;
                }
                if dirs.insert(path.clone()) {
                    walk.entries.push(WalkEntry {
                        rel: path.clone(),
                        is_dir: true,
                        is_symlink: false,
                    });
                }
            }
            if !derived {
                path.push(file);
                walk.entries.push(WalkEntry {
                    rel: path,
                    is_dir: false,
                    is_symlink: false,
                });
            }
        }
        // `PathBuf` order is component-wise, unlike the pack's string order.
        walk.entries.sort_by(|a, b| a.rel.cmp(&b.rel));
        walk
    }
}

/// The real path at `rel` and what it is: `None` if a parent component is
/// missing, a symlink, or not a directory, or if `rel` is not a plain
/// relative path.
fn locate(root: &Path, rel: &Path) -> Option<(PathBuf, EntryKind)> {
    let mut path = root.to_path_buf();
    let mut components = rel.components().peekable();
    if components.peek().is_none() {
        let meta = fs::symlink_metadata(root).ok()?;
        return meta.file_type().is_dir().then_some((path, EntryKind::Dir));
    }
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return None;
        };
        path.push(name);
        let file_type = fs::symlink_metadata(&path).ok()?.file_type();
        if components.peek().is_some() {
            if !file_type.is_dir() {
                return None;
            }
        } else {
            return Some((path, kind_of(file_type)));
        }
    }
    None
}

fn kind_of(file_type: fs::FileType) -> EntryKind {
    if file_type.is_dir() {
        EntryKind::Dir
    } else if file_type.is_file() {
        EntryKind::File
    } else if file_type.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::Other
    }
}

fn read_directory(root: &Path, rel: &Path) -> Result<Vec<(OsString, EntryKind)>> {
    let dir = root.join(rel);
    let entries = fs::read_dir(&dir).context(IoSnafu {
        path: dir.to_path_buf(),
    })?;
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.context(IoSnafu {
            path: dir.to_path_buf(),
        })?;
        let name = entry.file_name();
        if is_derived(&name.to_string_lossy()) {
            continue;
        }
        let file_type = entry.file_type().context(IoSnafu { path: entry.path() })?;
        out.push((name, kind_of(file_type)));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// A path the reader can name in an error: absolute for a directory,
/// bundle-relative for a pack.
pub(crate) fn error_path(files: &impl BundleFiles, rel: &Path) -> PathBuf {
    files
        .root()
        .map_or_else(|| rel.to_path_buf(), |root| root.join(rel))
}
