//! What earlier versions left under the state directory that nothing reads
//! any more, and what `argosy cleanup` does with it: list it, delete it once
//! a person says so. Two kinds remain. A project's local bundle as an
//! earlier argosy kept it, which the migration renamed aside
//! (`default.pre-store`, `default.pre-store.1`, ...) and kept only so that a
//! person, a backup or a downgrade still has it; and the SQLite index that
//! project's `index.db` was, with the files SQLite kept beside it while it
//! was open.
//!
//! Nothing here takes a lock. A `pre-store` directory exists only once the
//! store holds its bundle, and nothing has opened an `index.db` since.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::bundle::is_real_dir;
use crate::error::Result;

use super::error::io_at;
use super::migrate::is_pre_store_name;

/// The files a project's SQLite index consisted of: the database, and the
/// write-ahead log and shared-memory file SQLite kept beside it while open.
pub const INDEX_DB_FILES: [&str; 3] = ["index.db", "index.db-wal", "index.db-shm"];

/// What a leftover is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeftoverKind {
    /// A project's local bundle as an earlier argosy kept it, renamed aside
    /// by the migration.
    OldLocalBundle,
    /// A project's SQLite index.
    OldIndex,
}

impl LeftoverKind {
    /// What it is, for a listing.
    pub fn describe(self) -> &'static str {
        match self {
            Self::OldLocalBundle => {
                "the local bundle as an earlier argosy kept it, renamed aside by the migration"
            }
            Self::OldIndex => "the SQLite index earlier versions built",
        }
    }
}

/// One thing under the state directory that no version reads any more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Leftover {
    /// What it is.
    pub kind: LeftoverKind,
    /// Where it is: the directory itself, or `index.db` with its sidecars
    /// beside it.
    pub path: PathBuf,
    /// The project slot it is in.
    pub project: String,
    /// Its size on disk in bytes, sidecars included.
    pub bytes: u64,
}

/// Every leftover in the project slots under `state_root`, by project then
/// path. Nothing in the store itself is ever one.
pub fn leftovers(state_root: &Path) -> Result<Vec<Leftover>> {
    let projects = state_root.join("projects");
    let entries = match fs::read_dir(&projects) {
        Ok(entries) => entries,
        // A state root nothing has written to yet has nothing to clean.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_at(&projects)(error).into()),
    };
    let mut slots: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_at(&projects))?;
        if is_real_dir(&entry.path()) {
            slots.push(entry.path());
        }
    }
    slots.sort();
    let mut out = Vec::new();
    for slot in slots {
        let project = slot
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut names: Vec<String> = Vec::new();
        for entry in fs::read_dir(&slot).map_err(io_at(&slot))? {
            let entry = entry.map_err(io_at(&slot))?;
            if let Ok(name) = entry.file_name().into_string() {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            let path = slot.join(&name);
            if is_pre_store_name(&name) && is_real_dir(&path) {
                out.push(Leftover {
                    kind: LeftoverKind::OldLocalBundle,
                    path,
                    project: project.clone(),
                    bytes: directory_bytes(&slot.join(&name)),
                });
            }
        }
        let index = slot.join(INDEX_DB_FILES[0]);
        if is_regular_file(&index) {
            let bytes = INDEX_DB_FILES
                .iter()
                .map(|file| file_bytes(&slot.join(file)))
                .sum();
            out.push(Leftover {
                kind: LeftoverKind::OldIndex,
                path: index,
                project,
                bytes,
            });
        }
    }
    Ok(out)
}

/// What became of a removal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removal {
    /// What was deleted.
    pub removed: Vec<Leftover>,
    /// What was not, and why. Anything else in the list was still deleted.
    pub failed: Vec<(Leftover, String)>,
    /// The bytes the deleted leftovers took.
    pub freed: u64,
}

/// Deletes each of `targets`, which must be what [`leftovers`] listed: a
/// directory removed whole, or an `index.db` with its sidecars. Anything
/// that is no longer shaped like its listing is left alone and reported.
pub fn remove(targets: &[Leftover]) -> Removal {
    let mut removal = Removal::default();
    for target in targets {
        let name = target
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let gone = match target.kind {
            LeftoverKind::OldLocalBundle
                if is_pre_store_name(&name) && is_real_dir(&target.path) =>
            {
                fs::remove_dir_all(&target.path)
            }
            LeftoverKind::OldIndex
                if name == INDEX_DB_FILES[0] && is_regular_file(&target.path) =>
            {
                remove_index(&target.path)
            }
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "no longer what it was listed as",
            )),
        };
        match gone {
            Ok(()) => {
                removal.freed += target.bytes;
                removal.removed.push(target.clone());
            }
            Err(error) => removal.failed.push((
                target.clone(),
                format!("{}: {error}", target.path.display()),
            )),
        }
    }
    removal
}

/// Removes `index.db` and the files SQLite kept beside it; one that is
/// already gone is no error.
fn remove_index(index: &Path) -> std::io::Result<()> {
    for file in INDEX_DB_FILES {
        match fs::remove_file(index.with_file_name(file)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Whether `path` is a regular file; a symlink is not.
fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn file_bytes(path: &Path) -> u64 {
    fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .map_or(0, |meta| meta.len())
}

/// The bytes the regular files under `dir` take, links followed nowhere.
/// What cannot be read counts as nothing.
fn directory_bytes(dir: &Path) -> u64 {
    fn walk(dir: &Path, out: &mut u64) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                walk(&entry.path(), out);
            } else if kind.is_file()
                && let Ok(meta) = entry.metadata()
            {
                *out += meta.len();
            }
        }
    }
    let mut out = 0;
    walk(dir, &mut out);
    out
}
