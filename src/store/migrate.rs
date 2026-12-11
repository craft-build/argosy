//! Bringing over what argosy installed before the store: a project's
//! `default` bundle and its checkouts, and the global checkouts.
//!
//! Nothing here rebuilds or guesses at content. A bundle is read file by
//! file, written as a pack, read back and compared with what was read and
//! with the directory it came from, and only then listed. The old local
//! bundle is renamed aside, never deleted, so an older argosy that is still
//! running, or a person with a backup, still has it.
//!
//! Every step asks what is already true, so a process killed anywhere leaves
//! the old layout or the new one, and the next open goes on from there:
//!
//! 1. `<state>/projects/<slug>/default` is there and no local bundle is
//!    listed. Its files become a pack, verified against the directory. Any
//!    failure stops before anything is listed, and the old layout is all
//!    there is.
//! 2. Each old checkout the manifest does not list becomes a pack the same
//!    way. One that fails its integrity check is reported and left.
//! 3. One manifest names the local pack and the new imports.
//! 4. `default` is renamed to `default.pre-store`.
//! 5. `argosy.lock` is written back from the manifest.
//!
//! Steps 4 and 5 finish a move that step 3 made authoritative, so they run
//! on every open that finds the old layout, not only on the one that changed
//! something: a process killed between the commit and either of them is
//! resumed by the next.
//!
//! The renamed directory is also what tells a finished move from an
//! interrupted one. Once `default.pre-store` exists, a `default` beside it
//! was written again by an older argosy: its files that the store lacks are
//! committed, files that differ are reported, and the directory is left
//! where it is — never moved, since that older argosy may still be writing.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use snafu::ResultExt;

use crate::error::{IoSnafu, Result};
use crate::lockfile::{LockEntry, Lockfile};
use crate::package::{pack_files, sidecar_is_regular_file, validate_integrity};
use crate::pull::{LOCAL_ARGOSY_NAME, checkout_head_commit, checkout_remote};

use super::error::{StoreError, io_at};
use super::imports::{Scope, checkpoint, warn_lockfile, write_lockfile};
use super::{Digest, Edit, Expect, Import, Integrity, Local, Manifest, Pack, PackFile, Pin, Store};

/// What the old local bundle directory is renamed to: `default.<this>`.
pub(crate) const PRE_STORE: &str = "pre-store";

/// The file an earlier argosy wrote beside every checkout it pulled,
/// `<name>.import-integrity`: the SHA-256 of the sidecar it had verified.
const STAMP_SUFFIX: &str = ".import-integrity";

/// What that file said of a book that shipped no sidecar.
const STAMP_NO_SIDECAR: &str = "absent";

/// Whether `name` is the old local bundle directory renamed aside, once or
/// with a counter: `default.pre-store`, `default.pre-store.1`, ...
pub(crate) fn is_pre_store_name(name: &str) -> bool {
    name == format!("{LOCAL_ARGOSY_NAME}.{PRE_STORE}")
        || name.starts_with(&format!("{LOCAL_ARGOSY_NAME}.{PRE_STORE}."))
}

/// What an open brought over from before the store, and what it had to say.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Migration {
    /// Global checkouts stored now, by checkout name.
    pub globals: Vec<String>,
    /// What became of the old local bundle directory, when there was one.
    pub local: Option<OldLocal>,
    /// The project's checkouts stored now, by checkout name.
    pub imports: Vec<String>,
    /// What was left where it is and why; what was taken from a `default` an
    /// older argosy wrote into again; what could not be finished.
    pub warnings: Vec<String>,
    /// What was found and needs no action, said once per open.
    pub notes: Vec<String>,
}

/// What became of a project's old local bundle directory: renamed aside
/// either way, never deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OldLocal {
    /// It became the project's local bundle in the store, and the directory
    /// moved to this path.
    Adopted(PathBuf),
    /// The store already held it, byte for byte (a rename that did not
    /// finish, or a copy an older argosy wrote again): the directory moved
    /// to this path.
    Redundant(PathBuf),
}

impl OldLocal {
    /// Where the directory is now.
    pub fn path(&self) -> &Path {
        match self {
            Self::Adopted(path) | Self::Redundant(path) => path,
        }
    }
}

impl Migration {
    /// Whether nothing was brought over and nothing was said.
    pub fn is_empty(&self) -> bool {
        self.notes().is_empty() && self.local.is_none() && self.imports.is_empty()
    }

    /// What happened, one line each, for a log: what was brought over,
    /// then what was left where it was or differs.
    pub fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.globals.is_empty() {
            notes.push(format!(
                "brought {} global bundle(s) installed before the store into it: {}",
                self.globals.len(),
                self.globals.join(", ")
            ));
        }
        match &self.local {
            Some(OldLocal::Adopted(aside)) => notes.push(format!(
                "brought this project's local bundle into the store; the old directory is \
                 kept at `{}`, and `argosy cleanup` deletes it once nothing needs it",
                aside.display()
            )),
            Some(OldLocal::Redundant(aside)) => notes.push(format!(
                "the store already held this project's local bundle; the old directory beside \
                 it was moved to `{}`, and `argosy cleanup` deletes it once nothing needs it",
                aside.display()
            )),
            None => {}
        }
        if !self.imports.is_empty() {
            notes.push(format!(
                "brought {} import(s) installed before the store into it: {}",
                self.imports.len(),
                self.imports.join(", ")
            ));
        }
        notes.extend(self.notes.iter().cloned());
        notes.extend(self.warnings.iter().cloned());
        notes
    }

    /// Takes what `other` found into this report.
    pub(crate) fn absorb(&mut self, other: Self) {
        self.globals.extend(other.globals);
        self.local = other.local;
        self.imports.extend(other.imports);
        self.warnings.extend(other.warnings);
        self.notes.extend(other.notes);
    }
}

impl Store {
    /// Brings the global checkouts installed before the store over: each
    /// directory under `<state_root>/global`, the old global store, that the
    /// global manifest does not list becomes a pack and an entry, under the
    /// shared lock. The directories are left where they are, so an older
    /// argosy that is still running keeps its rules.
    pub fn migrate_globals(&self, state_root: &Path) -> Result<Migration> {
        let old = state_root.join("global");
        let mut report = Migration::default();
        if !old.is_dir() {
            return Ok(report);
        }
        let _shared = self.lock_shared()?;
        let dir = self.global_dir();
        let mut manifest = Manifest::load(&dir)?;
        let lock = Lockfile::load(&old).unwrap_or_else(|_| Lockfile::empty());
        for (name, path) in checkouts(&old)? {
            if manifest.imports.contains_key(&name) {
                continue;
            }
            match stage_checkout(self, &path, &name, lock.entry(&name), &mut report.warnings) {
                Ok(import) => {
                    manifest.imports.insert(name.clone(), import);
                    report.globals.push(name);
                }
                Err(reason) => report
                    .warnings
                    .push(left_where_it_is(&name, &path, &reason)),
            }
        }
        if !report.globals.is_empty() {
            checkpoint("migrate-globals-before-commit");
            manifest.commit(&dir)?;
        }
        // Whether or not this open changed anything: the old layout is here,
        // so a move interrupted before its lockfile is finished now. Writes
        // nothing when the file already says what the manifest says.
        checkpoint("migrate-globals-before-lockfile");
        warn_lockfile(&mut report.warnings, &write_lockfile(&dir, &manifest));
        Ok(report)
    }

    /// Brings the project `slug`'s old layout under `<state_root>/projects/<slug>`
    /// over; see this module's steps. Takes the shared lock, then the
    /// project's.
    pub fn migrate_project(&self, state_root: &Path, slug: &str) -> Result<Migration> {
        let slot = state_root.join("projects").join(slug);
        let mut report = Migration::default();
        if !slot.is_dir() {
            return Ok(report);
        }
        // Written by an older argosy into a `default` that reappeared; taken
        // in once the locks are down, as any other write is.
        let taken = {
            let (_shared, _project, dir) = self.lock_scope(&Scope::project(slug))?;
            self.migrate_project_locked(&slot, &dir, &mut report)?
        };
        if !taken.is_empty() {
            let edits: Vec<Edit> = taken
                .into_iter()
                .map(|file| Edit::Put {
                    file,
                    expect: Expect::Absent,
                })
                .collect();
            // Another session may have written one of them in between: then
            // it is there, which is all that was wanted.
            match self.commit_local_edits(slug, edits) {
                Ok(_) | Err(StoreError::Conflict { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(report)
    }

    /// [`Store::migrate_project`] under the locks.
    fn migrate_project_locked(
        &self,
        slot: &Path,
        dir: &Path,
        report: &mut Migration,
    ) -> Result<Vec<PackFile>> {
        let mut manifest = Manifest::load(dir)?;
        let mut changed = false;
        let default = slot.join(LOCAL_ARGOSY_NAME);
        let mut taken = Vec::new();
        let mut differs = false;
        // Whether this open made the directory the local bundle, as against
        // finding the store already held it.
        let mut adopted = false;
        let default_existed = default.is_dir();
        if default_existed {
            let files =
                pack_files(&default).map_err(|error| not_copied(&default, format!("{error:#}")))?;
            if !files.is_empty() {
                match manifest.local {
                    None => {
                        let id = staged(&dir.join("packs"), Some(&default), &files)
                            .map_err(|error| not_copied(&default, error.to_string()))?;
                        checkpoint("migrate-after-local-pack");
                        manifest.local = Some(Local {
                            pack: id,
                            since: SystemTime::now(),
                        });
                        changed = true;
                        adopted = true;
                    }
                    Some(local) => {
                        // The rename did not finish, or an older argosy wrote
                        // here since: the store is the copy of record.
                        let stored = Pack::open(&dir.join("packs"), local.pack)?;
                        let stored = stored.read_all()?;
                        for file in &files {
                            match stored.iter().find(|have| have.path == file.path) {
                                Some(have) if have == file => {}
                                Some(_) => {
                                    differs = true;
                                    report.warnings.push(format!(
                                        "`{}` differs from the stored copy of this project's local \
                                         bundle; the stored one is kept and `{}` was left where it \
                                         is — `argosy export` it to compare, or `argosy import \
                                         --overwrite` that directory to take its version",
                                        file.path,
                                        default.display()
                                    ));
                                }
                                None => taken.push(file.clone()),
                            }
                        }
                    }
                }
            }
        }
        let lock = Lockfile::load(slot).unwrap_or_else(|_| Lockfile::empty());
        let old_checkouts = checkouts(slot)?;
        for (name, path) in &old_checkouts {
            if manifest.imports.contains_key(name) {
                continue;
            }
            match stage_checkout(self, path, name, lock.entry(name), &mut report.warnings) {
                Ok(import) => {
                    manifest.imports.insert(name.clone(), import);
                    report.imports.push(name.clone());
                    changed = true;
                }
                Err(reason) => report.warnings.push(left_where_it_is(name, path, &reason)),
            }
        }
        if changed {
            checkpoint("migrate-before-commit");
            manifest.commit(dir)?;
        }
        // Only a directory the store holds completely goes aside, and only
        // when no move finished before: `default.pre-store` beside a
        // `default` means an older argosy wrote the directory again, and it
        // may still be writing, so it stays.
        let finished_before = entries(slot)?
            .iter()
            .any(|name| name.starts_with(&format!("{LOCAL_ARGOSY_NAME}.{PRE_STORE}")));
        if manifest.local.is_some() && default.is_dir() {
            if differs || !taken.is_empty() {
                // Reported above; left where it is.
            } else if finished_before {
                report.notes.push(format!(
                    "`{}` holds nothing the store lacks; it was left where it is, since an older \
                     argosy may still write there, and can be deleted by hand",
                    default.display()
                ));
            } else {
                checkpoint("migrate-before-rename");
                let aside = free_sibling(slot, &format!("{LOCAL_ARGOSY_NAME}.{PRE_STORE}"));
                match fs::rename(&default, &aside) {
                    Ok(()) if adopted => report.local = Some(OldLocal::Adopted(aside)),
                    Ok(()) => report.local = Some(OldLocal::Redundant(aside)),
                    Err(error) => report.warnings.push(format!(
                        "the store now holds this project's local bundle, but `{}` could not be \
                         renamed aside ({error}); the next command that opens the project finishes \
                         that",
                        default.display()
                    )),
                }
            }
        }
        // Whether or not this open changed anything: the old layout is here
        // (a `default`, or checkouts), so a move interrupted between its
        // commit and its lockfile is finished now. Writes nothing when the
        // file already says what the manifest says.
        if changed || default_existed || !old_checkouts.is_empty() {
            checkpoint("migrate-before-lockfile");
            warn_lockfile(&mut report.warnings, &write_lockfile(dir, &manifest));
        }
        if !taken.is_empty() {
            report.warnings.push(format!(
                "{} file(s) in `{}` were not in the store — an older argosy wrote them after the \
                 bundle moved — and were taken in",
                taken.len(),
                default.display()
            ));
        }
        Ok(taken)
    }
}

/// Writes `files` as a pack in `dir` and proves the copy: the pack is opened
/// and read back, every file equal to what was read, and every file still
/// equal to the one on disk under `from`, when given.
fn staged(dir: &Path, from: Option<&Path>, files: &[PackFile]) -> super::error::Result<Digest> {
    let id = Pack::write(dir, files.to_vec())?;
    let pack = Pack::open(dir, id)?;
    let back = pack.read_all()?;
    if back != files {
        return Err(StoreError::Corrupt {
            path: pack.path().to_path_buf(),
            reason: "the stored copy is not what was read from the bundle".to_string(),
        });
    }
    if let Some(from) = from {
        for file in files {
            let path = from.join(&file.path);
            let on_disk = fs::read(&path).map_err(io_at(&path))?;
            if on_disk != file.bytes {
                return Err(StoreError::Corrupt {
                    path,
                    reason: format!("`{}` changed while the bundle was being copied", file.path),
                });
            }
        }
    }
    Ok(id)
}

/// Whether the old checkout at `path` is as its pull left it. Argosy writes
/// no stamps any more, since a pack's id does the job, but one from before
/// the store is judged by the stamp beside it: a sidecar rewritten since the
/// pull, one that appeared on a book pulled without one, or one that went
/// missing are all refused. A checkout without a stamp follows the standing
/// rule: a present sidecar is verified, an absent one was never packaged.
fn verified_as_pulled(path: &Path) -> std::result::Result<(), String> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "checkout".to_string());
    let stamp = path.with_file_name(format!("{name}{STAMP_SUFFIX}"));
    let stamp = fs::read_to_string(stamp)
        .ok()
        .map(|text| text.trim().to_string());
    let sidecar = path.join(crate::package::INTEGRITY_FILENAME);
    match (stamp.as_deref(), sidecar_is_regular_file(path)) {
        (None, false) => Ok(()),
        (None, true) => validate_integrity(path)
            .map(|_| ())
            .map_err(|error| format!("{error:#}")),
        (Some(STAMP_NO_SIDECAR), false) => Ok(()),
        (Some(STAMP_NO_SIDECAR), true) => Err(
            "an integrity sidecar appeared after it was pulled (the book was pulled without \
             one)"
                .to_string(),
        ),
        (Some(expected), true) => {
            let bytes = fs::read(&sidecar)
                .map_err(|error| format!("its integrity sidecar cannot be read: {error}"))?;
            if crate::hash::sha256_hex(&bytes) != expected {
                return Err(
                    "the integrity sidecar changed since it was pulled (rewritten or \
                     re-committed upstream)"
                        .to_string(),
                );
            }
            validate_integrity(path)
                .map(|_| ())
                .map_err(|error| format!("{error:#}"))
        }
        (Some(_), false) => Err(
            "the integrity sidecar is missing, though it was verified when the book was \
             pulled"
                .to_string(),
        ),
    }
}

/// Reads the checkout at `path` as a pull accepts one and stages its pack:
/// its integrity check must pass, and its pin comes from `entry`, or from its
/// own git remote and HEAD when the old lockfile has no entry for it.
/// `Err` is why it is not served, in a sentence that follows its name.
fn stage_checkout(
    store: &Store,
    path: &Path,
    name: &str,
    entry: Option<&LockEntry>,
    warnings: &mut Vec<String>,
) -> std::result::Result<Import, String> {
    verified_as_pulled(path).map_err(|reason| format!("fails its integrity check ({reason})"))?;
    let files = pack_files(path).map_err(|error| format!("could not be read ({error:#})"))?;
    let integrity = if sidecar_is_regular_file(path) {
        validate_integrity(path)
            .map_err(|error| format!("has an integrity sidecar that does not match ({error:#})"))?;
        Integrity::Verified
    } else {
        Integrity::NoSidecar
    };
    let head = checkout_head_commit(path);
    let (url, reference) = match entry {
        Some(entry) => (entry.url.clone(), entry.reference.clone()),
        None => checkout_remote(path).ok_or_else(|| {
            "has no pin in `argosy.lock` and no git remote to derive one from".to_string()
        })?,
    };
    let commit = entry
        .map(|entry| entry.commit.clone())
        .or_else(|| head.clone())
        .ok_or_else(|| "carries no readable git commit to pin".to_string())?;
    if let (Some(entry), Some(head)) = (entry, &head)
        && entry.commit != *head
    {
        warnings.push(format!(
            "`{name}` sits at commit {head} but its pin says `{}`; it was stored as it is on \
             disk, and the pin was kept",
            entry.commit
        ));
    }
    let pin = Pin {
        url,
        reference,
        commit,
        integrity,
    };
    Manifest::check_import(name, &pin).map_err(|error| format!("cannot be listed ({error})"))?;
    let pack = staged(&store.shared().join("packs"), Some(path), &files)
        .map_err(|error| format!("could not be copied into the store ({error})"))?;
    Ok(Import { pack, pin })
}

/// Every entry name directly under `dir`.
fn entries(dir: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).context(IoSnafu {
        path: dir.to_path_buf(),
    })? {
        let entry = entry.context(IoSnafu {
            path: dir.to_path_buf(),
        })?;
        out.push(entry.file_name().to_string_lossy().into_owned());
    }
    out.sort();
    Ok(out)
}

/// The old layout's checkouts directly under `dir`: every subdirectory
/// holding an `argosy.md`, sorted by name. The local bundle, in place or
/// renamed aside, and dot directories are not checkouts.
fn checkouts(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).context(IoSnafu {
        path: dir.to_path_buf(),
    })? {
        let entry = entry.context(IoSnafu {
            path: dir.to_path_buf(),
        })?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || name == LOCAL_ARGOSY_NAME || is_pre_store_name(&name) {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        if path.join("argosy.md").is_file() {
            out.push((name, path));
        }
    }
    out.sort();
    Ok(out)
}

/// A path beside the others named `name` in `dir` that nothing holds:
/// `name`, else `name.1`, `name.2`, and so on.
fn free_sibling(dir: &Path, name: &str) -> PathBuf {
    (0..)
        .map(|counter| {
            if counter == 0 {
                dir.join(name)
            } else {
                dir.join(format!("{name}.{counter}"))
            }
        })
        .find(|path| !path.exists())
        .expect("a free name is found within usize iterations")
}

/// The error for a bundle that could not be copied: nothing was listed, and
/// the directory is as it was.
fn not_copied(from: &Path, reason: String) -> crate::error::Error {
    crate::error::ValidationSnafu {
        reason: format!(
            "the bundle at `{}` could not be copied into the store ({reason}); nothing was \
             changed and it was left as it was",
            from.display()
        ),
    }
    .build()
}

/// Why one old checkout is not served, with what to do about it.
fn left_where_it_is(name: &str, path: &Path, reason: &str) -> String {
    format!(
        "`{name}` (`{}`) was installed before the store and {reason}; it was left where it is \
         and is not served — remove it and `argosy pull` it again",
        path.display()
    )
}
