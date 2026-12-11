//! The machine-wide argosy store: bundle content, passages, and vectors in one
//! directory shared by every project and every argosy process.
//!
//! ```text
//! <root>/
//!   shared/            every pulled bundle, whoever imported it
//!     LOCK
//!     packs/<pack>.pack
//!     index/<pack>.<spec>.idx
//!   global/MANIFEST    the bundles every project sees
//!   projects/<slug>/   the writable local bundle, plus this project's imports
//!     LOCK
//!     MANIFEST
//!     packs/  index/
//! ```
//!
//! Two file kinds, with different promises:
//!
//! - A **pack** ([`Pack`]) holds a bundle's files byte for byte. For a local
//!   bundle it is the only copy, so it is never rebuilt, guessed at, or
//!   overwritten.
//! - An **index segment** ([`IndexSegment`]) holds passages and vectors. It is
//!   derived: a missing, damaged, or unknown one is rebuilt from its pack.
//!   A build in progress keeps its finished batches in a `<pack>.<spec>.partial`
//!   journal beside the segment, so a killed build resumes.
//!
//! Both are immutable and named by what they contain. The only mutable state
//! is each scope's [`Manifest`], replaced by an atomic rename, which is the
//! commit point. Readers therefore take no lock.
//!
//! Locks are taken inside the methods here, always shared before project, so
//! callers cannot deadlock. Each is a whole-file lock on its own file, released
//! by the OS when a process dies. Network filesystems are not supported.
//!
//! [`ProjectEngine`] sits on top: one project's snapshot and loaded segments,
//! with the refresh, build, search and status paths its callers use.

pub mod cleanup;
mod codec;
mod digest;
mod engine;
mod error;
mod export;
mod files;
pub mod imports;
mod index;
mod journal;
mod manifest;
pub(crate) mod migrate;
mod pack;
mod passages;
mod project;
mod retention;
mod search;
#[cfg(test)]
mod tests;
mod unicode61;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::iter::once;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub use digest::Digest;
pub use engine::{
    BuildError, BundleStatus, EngineSettings, EngineStatus, EnsureReport, Excluded, IndexState,
    OpenBundle, ProjectEngine, specs,
};
pub use error::{Result, StoreError};
pub use export::Exported;
pub use index::{
    ConceptFields, IndexMode, IndexSegment, IndexSpec, ModelIdentity, Passage, PassageInput,
};
pub use manifest::{Import, Integrity, Local, Manifest, Pin, Version};
pub use migrate::{Migration, OldLocal};
pub use pack::{Pack, PackDiff, PackEntry, PackFile};
pub use project::Project;
pub use search::{Hit, Visible, lexical_leg, vector_leg};

use error::io_at;
use files::FileLock;
use index::Record;
use journal::Journal;
use retention::keep;

/// What a local edit requires of the file it replaces, so two sessions editing
/// one document cannot silently overwrite each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// Last writer wins.
    Any,
    /// The file must not exist yet.
    Absent,
    /// The file must still have this digest.
    Is(Digest),
}

/// One change to a local bundle.
#[derive(Debug, Clone)]
pub enum Edit {
    /// Creates or replaces a file.
    Put { file: PackFile, expect: Expect },
    /// Removes a file; a missing one is a [`StoreError::Conflict`].
    Delete { path: String, expect: Expect },
}

/// Where a visible bundle came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The project's own writable bundle.
    Local,
    /// Imported by this project only.
    Project,
    /// Installed for every project.
    Global,
}

/// One bundle visible to a project, with its pack open.
#[derive(Debug)]
pub struct Bundle {
    /// The checkout name; `None` for the local bundle.
    pub name: Option<String>,
    /// Which scope lists the bundle.
    pub origin: Origin,
    /// What was pulled for a pulled bundle; `None` for the local one.
    pub pin: Option<Pin>,
    /// The bundle's content.
    pub pack: Pack,
}

/// The local bundle as a [`Store::commit_local`] closure sees it: read while
/// the project lock is held, so nothing can change it before the edits
/// computed from it are applied.
#[derive(Debug)]
pub struct LocalContent<'a> {
    files: &'a BTreeMap<String, PackFile>,
}

impl<'a> LocalContent<'a> {
    /// The content at `path`.
    pub fn get(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(|file| file.bytes.as_slice())
    }

    /// The digest of the content at `path`: what [`Expect::Is`] checks.
    pub fn digest(&self, path: &str) -> Option<Digest> {
        self.files.get(path).map(|file| Digest::of(&file.bytes))
    }

    /// Every path, sorted.
    pub fn paths(&self) -> impl Iterator<Item = &'a str> {
        self.files.keys().map(String::as_str)
    }

    /// Every file, sorted by path.
    pub fn files(&self) -> impl Iterator<Item = &'a PackFile> {
        self.files.values()
    }

    /// Whether the bundle has no files.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// What [`Store::commit_local`] did: the bundle's new pack, the paths its
/// edits touched, and the closure's own result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit<T> {
    /// The pack now listed as the local bundle.
    pub pack: Digest,
    /// Each edited path, once, in the order the edits named them.
    pub applied: Vec<String>,
    /// What the closure returned.
    pub value: T,
}

/// How far an index build is, for whoever is waiting on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildProgress {
    /// Distinct texts embedded so far.
    pub done: usize,
    /// Distinct texts the build needs.
    pub total: usize,
}

/// Everything one project can see, at one moment.
///
/// Scoping is structural: a bundle outside the two manifests is never opened,
/// so no query can forget to filter it out.
#[derive(Debug)]
pub struct Snapshot {
    /// The project's manifest as read.
    pub project: Manifest,
    /// The global manifest as read.
    pub global: Manifest,
    /// Local first, then project imports, then globals.
    pub bundles: Vec<Bundle>,
    /// Pulled bundles a manifest lists whose pack cannot be opened, so they
    /// are not in `bundles`. The rest of the project still opens; these are
    /// reported, as [`ProjectEngine::excluded`] reports them.
    pub damaged: Vec<DamagedImport>,
}

/// A pulled bundle a manifest lists whose pack is missing, damaged, or written
/// by a newer argosy.
#[derive(Debug)]
pub struct DamagedImport {
    /// The checkout name.
    pub name: String,
    /// Which scope lists it.
    pub origin: Origin,
    /// The pack it looked for.
    pub pack: Digest,
    /// Why the pack could not be opened.
    pub error: StoreError,
}

/// One kept version of a project's local bundle, and what changed when the
/// next version replaced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct History {
    /// The version, with when it was the local bundle and when it stopped.
    pub version: Version,
    /// The paths added, changed or removed between this version and the one
    /// that replaced it, once each.
    pub changed: Vec<String>,
}

/// One index segment file on disk, known by its name alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentFile {
    /// The spec the segment was built for.
    pub spec: Digest,
    /// When the segment was written.
    pub modified: SystemTime,
}

/// A handle on the store directory; cheap, and holds no lock.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Opens the store at `root`, creating its directories (owner-only on Unix,
    /// since it holds private memory).
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let store = Self { root: root.into() };
        for dir in [
            store.root.clone(),
            store.shared().join("packs"),
            store.shared().join("index"),
            store.global_dir(),
            store.root.join("projects"),
        ] {
            files::create_private_dir(&dir)?;
        }
        Ok(store)
    }

    /// The store under `state_root`: `<state_root>/store`, beside the
    /// `projects/` slots that predate it.
    pub fn at(state_root: &Path) -> Result<Self> {
        Self::open(state_root.join("store"))
    }

    /// [`Self::at`] for a reader: nothing is created, so a state root
    /// without a store reads as one that lists nothing.
    pub fn existing(state_root: &Path) -> Result<Self> {
        Ok(Self {
            root: state_root.join("store"),
        })
    }

    /// The user's store, under the argosy state directory.
    pub fn open_default() -> crate::error::Result<Self> {
        Ok(Self::at(&crate::pull::state_dir()?)?)
    }

    /// The directory this store is in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory of `scope`'s manifest.
    pub fn scope_dir(&self, scope: &imports::Scope) -> Result<PathBuf> {
        match scope {
            imports::Scope::Global => Ok(self.global_dir()),
            imports::Scope::Project(slug) => self.project_dir(slug),
        }
    }

    /// Whether the project has an index at all: a segment on disk for any
    /// version of its local bundle, kept or superseded, or for a bundle it
    /// lists. This is what decides whether a write brings the index up to
    /// date, rather than leaving a first build to `index build` or to a
    /// session's open.
    pub fn has_index(&self, slug: &str) -> bool {
        let any = |dir: &Path| {
            fs::read_dir(dir).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().ends_with(".idx"))
            })
        };
        if any(&self.root.join("projects").join(slug).join("index")) {
            return true;
        }
        self.snapshot(slug).is_ok_and(|snapshot| {
            snapshot.bundles.iter().any(|bundle| {
                self.segments(slug, bundle.origin, bundle.pack.id())
                    .is_ok_and(|listed| !listed.is_empty())
            })
        })
    }

    /// A second handle on the pack of a bundle that `origin`'s scope lists,
    /// as a reader takes it: the manifest's own handle stays what the
    /// store's calls use.
    pub fn open_pack(&self, slug: &str, origin: Origin, pack: Digest) -> Result<Pack> {
        Pack::open(&self.area(slug, origin)?.join("packs"), pack)
    }

    /// `scope`'s manifest as it is on disk. A scope never written to reads
    /// as the default.
    pub fn manifest(&self, scope: &imports::Scope) -> Result<Manifest> {
        Manifest::load(&self.scope_dir(scope)?)
    }

    /// The index segment files on disk for the pack `pack` of a bundle in
    /// `origin`'s scope, by spec. Read by name only: nothing is opened or
    /// checked.
    pub fn segments(
        &self,
        slug: &str,
        origin: Origin,
        pack_id: Digest,
    ) -> Result<Vec<SegmentFile>> {
        let dir = self.area(slug, origin)?.join("index");
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir).map_err(io_at(&dir))? {
            let entry = entry.map_err(io_at(&dir))?;
            let Some((pack, spec)) = files::segment_name(&entry.file_name()) else {
                continue;
            };
            if pack != pack_id {
                continue;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            out.push(SegmentFile { spec, modified });
        }
        Ok(out)
    }

    fn shared(&self) -> PathBuf {
        self.root.join("shared")
    }

    fn global_dir(&self) -> PathBuf {
        self.root.join("global")
    }

    /// The project's directory. The slug becomes a path component, so anything
    /// but a plain name is refused.
    pub(crate) fn project_dir(&self, slug: &str) -> Result<PathBuf> {
        let plain = !slug.is_empty()
            && slug != "."
            && slug != ".."
            && !slug.contains(['/', '\\', ':', '\0'])
            && !slug.chars().any(char::is_control);
        if !plain {
            return Err(StoreError::InvalidName {
                name: slug.to_string(),
            });
        }
        Ok(self.root.join("projects").join(slug))
    }

    fn lock_shared(&self) -> Result<FileLock> {
        FileLock::acquire(&self.shared().join("LOCK"))
    }

    fn lock_project(&self, slug: &str) -> Result<(FileLock, PathBuf)> {
        let dir = self.project_dir(slug)?;
        for sub in ["packs", "index"] {
            files::create_private_dir(&dir.join(sub))?;
        }
        Ok((FileLock::acquire(&dir.join("LOCK"))?, dir))
    }

    /// The directory holding `origin`'s packs and index segments.
    pub(crate) fn area(&self, slug: &str, origin: Origin) -> Result<PathBuf> {
        match origin {
            Origin::Local => self.project_dir(slug),
            Origin::Project | Origin::Global => Ok(self.shared()),
        }
    }

    /// Opens every bundle `slug` can see. Takes no lock and never waits for a
    /// writer.
    ///
    /// An import whose pack cannot be opened is left out and listed in
    /// [`Snapshot::damaged`], so one damaged import does not stop the rest of
    /// the project opening. The local bundle is the one a project cannot work
    /// without, so damage there is an error.
    pub fn snapshot(&self, slug: &str) -> Result<Snapshot> {
        let project_dir = self.project_dir(slug)?;
        loop {
            let project = Manifest::load(&project_dir)?;
            let global = Manifest::load(&self.global_dir())?;
            // A pack can be retired between reading the manifest and opening
            // it. If the manifests moved on, so do we. On Windows a deleted
            // file's name lingers while another process still holds it, and
            // opening it is refused rather than reported absent.
            let moved = || -> Result<bool> {
                Ok(Manifest::load(&project_dir)? != project
                    || Manifest::load(&self.global_dir())? != global)
            };
            let local = match &project.local {
                Some(local) => match Pack::open(&project_dir.join("packs"), local.pack) {
                    Ok(pack) => Some(pack),
                    Err(error @ (StoreError::MissingPack { .. } | StoreError::Io { .. })) => {
                        if moved()? {
                            continue;
                        }
                        return Err(error);
                    }
                    Err(error) => return Err(error),
                },
                None => None,
            };
            let mut bundles = Vec::new();
            if let Some(pack) = local {
                bundles.push(Bundle {
                    name: None,
                    origin: Origin::Local,
                    pin: None,
                    pack,
                });
            }
            let mut damaged = Vec::new();
            for (manifest, origin) in [(&project, Origin::Project), (&global, Origin::Global)] {
                for (name, import) in &manifest.imports {
                    match Pack::open(&self.shared().join("packs"), import.pack) {
                        Ok(pack) => bundles.push(Bundle {
                            name: Some(name.clone()),
                            origin,
                            pin: Some(import.pin.clone()),
                            pack,
                        }),
                        Err(error) => damaged.push(DamagedImport {
                            name: name.clone(),
                            origin,
                            pack: import.pack,
                            error,
                        }),
                    }
                }
            }
            if damaged.iter().any(|damaged| {
                matches!(
                    damaged.error,
                    StoreError::MissingPack { .. } | StoreError::Io { .. }
                )
            }) && moved()?
            {
                continue;
            }
            return Ok(Snapshot {
                project,
                global,
                bundles,
                damaged,
            });
        }
    }

    /// True iff neither manifest has changed since `snapshot` was taken: the
    /// cheap check a long-lived server makes before each query.
    pub fn is_current(&self, slug: &str, snapshot: &Snapshot) -> Result<bool> {
        Ok(
            Manifest::load(&self.project_dir(slug)?)? == snapshot.project
                && Manifest::load(&self.global_dir())? == snapshot.global,
        )
    }

    /// Installs or replaces a bundle every project sees, recording `pin` as
    /// what was pulled. The caller has already verified `files` against the
    /// bundle's sidecar, and says so in `pin`.
    pub fn install_global(&self, name: &str, pin: Pin, files: Vec<PackFile>) -> Result<Digest> {
        let _shared = self.lock_shared()?;
        self.install(&self.global_dir(), name, pin, files)
    }

    /// Installs or replaces a bundle only `slug` sees. Its storage is still
    /// shared: a second project importing the same content adds one manifest
    /// line.
    pub fn install_project(
        &self,
        slug: &str,
        name: &str,
        pin: Pin,
        files: Vec<PackFile>,
    ) -> Result<Digest> {
        let _shared = self.lock_shared()?;
        let (_project, dir) = self.lock_project(slug)?;
        self.install(&dir, name, pin, files)
    }

    fn install(&self, scope: &Path, name: &str, pin: Pin, files: Vec<PackFile>) -> Result<Digest> {
        Manifest::check_import(name, &pin)?;
        let mut manifest = Manifest::load(scope)?;
        let pack = Pack::write(&self.shared().join("packs"), files)?;
        manifest
            .imports
            .insert(name.to_string(), Import { pack, pin });
        manifest.commit(scope)?;
        Ok(pack)
    }

    /// Stops listing a global bundle; returns whether it was listed. Its
    /// storage goes at the next [`Store::collect_garbage`].
    pub fn remove_global(&self, name: &str) -> Result<bool> {
        let _shared = self.lock_shared()?;
        Self::uninstall(&self.global_dir(), name)
    }

    /// Stops listing one of `slug`'s imports; returns whether it was listed.
    pub fn remove_project_import(&self, slug: &str, name: &str) -> Result<bool> {
        let _shared = self.lock_shared()?;
        let (_project, dir) = self.lock_project(slug)?;
        Self::uninstall(&dir, name)
    }

    fn uninstall(scope: &Path, name: &str) -> Result<bool> {
        let mut manifest = Manifest::load(scope)?;
        let found = manifest.imports.remove(name).is_some();
        if found {
            manifest.commit(scope)?;
        }
        Ok(found)
    }

    /// Applies edits to the project's local bundle, all or nothing, creating
    /// the bundle on first use. Only writers of the same project wait.
    ///
    /// `edit` runs with the project lock held and sees the bundle's current
    /// content, so an edit computed from a document is computed from the
    /// latest version of it, not from what an earlier read saw. The
    /// expectations on the edits it returns are then checked here, whatever
    /// the closure did; a failed one changes nothing.
    ///
    /// The closure may fail with any `E` the store's errors convert into, so
    /// validation done under the lock keeps its own error variant.
    ///
    /// When this returns `Ok`, the change is on disk and visible to every
    /// process.
    pub fn commit_local<T, E>(
        &self,
        slug: &str,
        edit: impl FnOnce(&LocalContent<'_>) -> std::result::Result<(T, Vec<Edit>), E>,
    ) -> std::result::Result<Commit<T>, E>
    where
        E: From<StoreError>,
    {
        let (_project, dir) = self.lock_project(slug)?;
        let packs = dir.join("packs");
        let mut manifest = Manifest::load(&dir)?;
        let mut content: BTreeMap<String, PackFile> = match &manifest.local {
            Some(local) => Pack::open(&packs, local.pack)?
                .read_all()?
                .into_iter()
                .map(|file| (file.path.clone(), file))
                .collect(),
            None => BTreeMap::new(),
        };
        let (value, edits) = edit(&LocalContent { files: &content })?;
        let mut applied: Vec<String> = Vec::new();
        for edit in edits {
            let (path, expect) = match &edit {
                Edit::Put { file, expect } => (file.path.clone(), *expect),
                Edit::Delete { path, expect } => (path.clone(), *expect),
            };
            let found = content.get(&path).map(|file| Digest::of(&file.bytes));
            let met = match expect {
                Expect::Any => true,
                Expect::Absent => found.is_none(),
                Expect::Is(digest) => found == Some(digest),
            };
            if !met || (matches!(edit, Edit::Delete { .. }) && found.is_none()) {
                return Err(StoreError::Conflict { path, found }.into());
            }
            if !applied.contains(&path) {
                applied.push(path.clone());
            }
            match edit {
                Edit::Put { file, .. } => content.insert(path, file),
                Edit::Delete { .. } => content.remove(&path),
            };
        }

        let id = Pack::write(&packs, content.into_values().collect())?;
        let commit = Commit {
            pack: id,
            applied,
            value,
        };
        if manifest.local.is_some_and(|local| local.pack == id) {
            return Ok(commit);
        }
        let now = SystemTime::now();
        if let Some(old) = manifest.local.replace(Local {
            pack: id,
            since: now,
        }) {
            manifest
                .previous
                .retain(|kept| kept.pack != id && kept.pack != old.pack);
            manifest.previous.insert(
                0,
                Version {
                    pack: old.pack,
                    since: old.since,
                    saved: now,
                },
            );
            manifest.previous = keep(&manifest.previous, now);
        }
        manifest.commit(&dir)?;

        // The commit has happened: failing to tidy up must not report otherwise.
        let keep: HashSet<Digest> = manifest
            .local
            .iter()
            .map(|local| local.pack)
            .chain(manifest.previous.iter().map(|version| version.pack))
            .collect();
        let _ = files::sweep(&packs, &keep);
        let _ = files::sweep(&dir.join("index"), &keep);
        Ok(commit)
    }

    /// [`Store::commit_local`] for edits computed from content read before
    /// the lock was taken. The [`Expect`] on each edit is what stands between
    /// that read and another session's write in between.
    pub fn commit_local_edits(&self, slug: &str, edits: Vec<Edit>) -> Result<Commit<()>> {
        self.commit_local::<_, StoreError>(slug, |_| Ok(((), edits)))
    }

    /// The project's local bundle, opened; `None` before its first write.
    ///
    /// Takes no lock and opens only the local pack, so a reader of the local
    /// bundle does not pay for every import.
    pub(crate) fn open_local(&self, slug: &str) -> Result<Option<Pack>> {
        let dir = self.project_dir(slug)?;
        loop {
            let Some(local) = Manifest::load(&dir)?.local else {
                return Ok(None);
            };
            match Pack::open(&dir.join("packs"), local.pack) {
                // Swept between the manifest read and the open, by a commit
                // that had already replaced it: go by the newer manifest.
                Err(error @ StoreError::MissingPack { .. }) => {
                    if Manifest::load(&dir)?
                        .local
                        .is_some_and(|now| now.pack == local.pack)
                    {
                        return Err(error);
                    }
                }
                found => return found.map(Some),
            }
        }
    }

    /// The project's kept local versions, newest first, each with the paths
    /// that changed when the next version replaced it.
    ///
    /// Takes no lock and reads no content: each version's file table is
    /// compared with the table of the pack that replaced it. The current
    /// version is not listed; it is what [`Snapshot::project`] names.
    pub fn history(&self, slug: &str) -> Result<Vec<History>> {
        let dir = self.project_dir(slug)?;
        loop {
            let manifest = Manifest::load(&dir)?;
            // A commit between reading the manifest and opening a pack can
            // retire the pack: then go by the newer manifest.
            match retained_history(&dir, &manifest) {
                Err(error @ StoreError::MissingPack { .. }) => {
                    if Manifest::load(&dir)? == manifest {
                        return Err(error);
                    }
                }
                found => return found,
            }
        }
    }

    /// `path` as the local version `version` held it: from the current pack
    /// when `version` is the local one, else from a kept previous one.
    /// `Ok(None)` for a path that version lacked; a version retention has
    /// dropped is [`StoreError::VersionGone`].
    pub fn read_version(&self, slug: &str, version: Digest, path: &str) -> Result<Option<Vec<u8>>> {
        let kept = self.kept_pack(slug, version)?;
        match kept.read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(StoreError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The pack of a local version `slug` still keeps: the current one or a
    /// previous one. A version retention has dropped is
    /// [`StoreError::VersionGone`].
    pub(crate) fn kept_pack(&self, slug: &str, version: Digest) -> Result<Pack> {
        let dir = self.project_dir(slug)?;
        loop {
            let manifest = Manifest::load(&dir)?;
            let listed = manifest.local.is_some_and(|local| local.pack == version)
                || manifest.previous.iter().any(|kept| kept.pack == version);
            if !listed {
                return Err(StoreError::VersionGone { pack: version });
            }
            match Pack::open(&dir.join("packs"), version) {
                // Swept between the manifest read and the open: a newer
                // manifest says whether it is still kept.
                Err(error @ StoreError::MissingPack { .. }) => {
                    if Manifest::load(&dir)? == manifest {
                        return Err(error);
                    }
                }
                found => return found,
            }
        }
    }

    /// Deletes shared packs, and their index segments, that no manifest lists,
    /// and index segments of live packs built for specs not in
    /// `wanted_specs` once they are a month old. Returns how many files went.
    ///
    /// One unreadable project manifest stops the whole run: its references are
    /// unknown, so nothing is provably unused.
    pub fn collect_garbage(&self, wanted_specs: &HashSet<Digest>) -> Result<usize> {
        let _shared = self.lock_shared()?;
        let global = Manifest::load(&self.global_dir())?;
        let projects = self.root.join("projects");
        let mut listed: Vec<(PathBuf, Manifest)> = Vec::new();
        for entry in fs::read_dir(&projects).map_err(io_at(&projects))? {
            // Stray files, such as `.DS_Store`, are not projects.
            let path = entry.map_err(io_at(&projects))?.path();
            if path.is_dir() {
                let manifest = Manifest::load(&path)?;
                listed.push((path, manifest));
            }
        }
        let live: HashSet<Digest> = listed
            .iter()
            .map(|(_, manifest)| manifest)
            .chain(once(&global))
            .flat_map(|manifest| manifest.imports.values().map(|import| import.pack))
            .collect();
        let shared_index = self.shared().join("index");
        let mut removed = files::sweep(&self.shared().join("packs"), &live)?
            + files::sweep(&shared_index, &live)?
            + files::sweep_stale_specs(&shared_index, &live, wanted_specs)?;
        for (dir, _) in listed {
            // Under the project's lock, from a manifest read now: a commit or
            // a build that landed since the survey is not swept as unlisted.
            let _project = FileLock::acquire(&dir.join("LOCK"))?;
            let manifest = Manifest::load(&dir)?;
            let live: HashSet<Digest> = manifest
                .local
                .iter()
                .map(|local| local.pack)
                .chain(manifest.previous.iter().map(|version| version.pack))
                .chain(manifest.imports.values().map(|import| import.pack))
                .collect();
            let index = dir.join("index");
            removed += files::sweep(&index, &live)?
                + files::sweep_stale_specs(&index, &live, wanted_specs)?;
        }
        Ok(removed)
    }

    /// The stored index segment for `bundle` under `spec`, or `None` when it has
    /// to be built: missing, damaged, or written by another format version.
    pub fn load_index(
        &self,
        slug: &str,
        bundle: &Bundle,
        spec: &IndexSpec,
    ) -> Result<Option<IndexSegment>> {
        let dir = self.area(slug, bundle.origin)?.join("index");
        IndexSegment::load(&dir, &bundle.pack, spec, None)
    }

    /// Loads `bundle`'s index segment, building it if needed.
    ///
    /// Any process may call this, for shared bundles too: it writes derived
    /// data only and cannot change content. Vectors come first from `reuse`,
    /// then from `embed`, called once per batch of at most `batch` distinct
    /// texts. Each batch is saved before the next starts, so a killed build
    /// resumes without embedding anything twice. `progress` hears after each
    /// batch. A lexical-only spec calls neither: there is nothing to embed.
    ///
    /// Processes that need the same area built take turns, so each vector is
    /// computed once; searches and commits do not wait for them.
    #[allow(clippy::too_many_arguments)] // Each is a separate input to the build.
    pub fn ensure_index<E>(
        &self,
        slug: &str,
        bundle: &Bundle,
        spec: &IndexSpec,
        batch: usize,
        passages: impl FnOnce(&Pack) -> std::result::Result<Vec<PassageInput>, E>,
        reuse: &[&IndexSegment],
        embed: impl FnMut(&[&str]) -> std::result::Result<Vec<Vec<f32>>, E>,
        progress: impl FnMut(BuildProgress),
    ) -> std::result::Result<IndexSegment, E>
    where
        E: From<StoreError>,
    {
        if let Some(segment) = self.load_index(slug, bundle, spec)? {
            return Ok(segment);
        }
        let dir = self.area(slug, bundle.origin)?.join("index");
        let _build = FileLock::acquire(&dir.join("BUILD"))?;
        if let Some(segment) = self.load_index(slug, bundle, spec)? {
            return Ok(segment);
        }
        let inputs = passages(&bundle.pack)?;
        let journal_path = dir.join(IndexSegment::partial_name(bundle.pack.id(), spec));
        let (segment, journal) = match spec.mode {
            IndexMode::LexicalOnly => (
                IndexSegment::assemble(&bundle.pack, spec, 0, inputs, &HashMap::new())?,
                None,
            ),
            IndexMode::Vectors => embed_all(
                &bundle.pack,
                spec,
                inputs,
                reuse,
                batch,
                &journal_path,
                embed,
                progress,
            )?,
        };
        segment.write(&dir)?;
        // The segment is in place; only now may its batches go.
        if journal.is_some() {
            let _ = fs::remove_file(&journal_path);
        }
        Ok(segment)
    }
}

/// Embeds what nothing lends, a batch at a time, saving each batch to
/// `journal_path` before the next. Returns the finished segment and the
/// open journal: the caller removes the journal once the segment is in
/// place, and not before.
#[allow(clippy::too_many_arguments)]
fn embed_all<E>(
    pack: &Pack,
    spec: &IndexSpec,
    inputs: Vec<PassageInput>,
    reuse: &[&IndexSegment],
    batch: usize,
    journal_path: &Path,
    mut embed: impl FnMut(&[&str]) -> std::result::Result<Vec<Vec<f32>>, E>,
    mut progress: impl FnMut(BuildProgress),
) -> std::result::Result<(IndexSegment, Option<Journal>), E>
where
    E: From<StoreError>,
{
    let invalid = |reason: String| E::from(StoreError::InvalidIndex { reason });
    let mut known: HashMap<Digest, Vec<f32>> = HashMap::new();
    let mut width: Option<u32> = None;
    IndexSegment::lend(reuse, spec, &mut width, &mut known);
    let mut journal: Option<Journal> = None;
    match Journal::resume(journal_path)? {
        Some((resumed, records)) if width.is_none_or(|width| width == resumed.width) => {
            width = Some(resumed.width);
            known.extend(records);
            journal = Some(resumed);
        }
        _ => {}
    }
    // Nothing has been embedded yet, so whatever fixed the width so far is
    // only what earlier runs saw: the first batch confirms it, or the build
    // starts over without those vectors.
    let mut provisional = width.is_some();

    let mut missing = IndexSegment::missing(&inputs, &known);
    let (mut total, mut next) = (missing.len(), 0);
    let mut done;
    while next < missing.len() {
        let end = (next + batch.max(1)).min(missing.len());
        let texts: Vec<&str> = missing[next..end].iter().map(|(_, text)| *text).collect();
        let vectors = embed(&texts)?;
        let learned = vectors.first().map_or(0, Vec::len);
        if vectors.len() != texts.len()
            || vectors
                .iter()
                .any(|v| v.len() != learned || !v.iter().all(|x| x.is_finite()))
        {
            return Err(invalid(format!(
                "expected {} finite vectors of one width from `{}`",
                texts.len(),
                spec.model()
            )));
        }
        let mut restart = false;
        if width.is_none() || provisional {
            if learned == 0 {
                return Err(invalid(format!("`{}` returned no vectors", spec.model())));
            }
            if provisional && width != Some(learned as u32) {
                // Lent vectors and the journal were written for a model of
                // another width: none of them are this one's.
                drop(journal.take());
                known.clear();
                width = Some(learned as u32);
                IndexSegment::lend(reuse, spec, &mut width, &mut known);
                restart = true;
            }
            width = Some(learned as u32);
            provisional = false;
        } else if width != Some(learned as u32) {
            let width = width.unwrap_or(0);
            return Err(invalid(format!(
                "`{}` gave {learned}-wide vectors where {width} were expected",
                spec.model()
            )));
        }
        let records: Vec<Record> = missing[next..end]
            .iter()
            .zip(vectors)
            .map(|((hash, _), vector)| (*hash, vector))
            .collect();
        let journal = match &mut journal {
            Some(journal) => journal,
            None => journal.insert(Journal::start(journal_path, width.unwrap_or(0))?),
        };
        journal.append(&records)?;
        known.extend(records);
        if restart {
            missing = IndexSegment::missing(&inputs, &known);
            (next, done, total) = (0, 0, missing.len());
        } else {
            (next, done) = (end, end);
        }
        progress(BuildProgress { done, total });
    }
    let segment = IndexSegment::assemble(pack, spec, width.unwrap_or(0), inputs, &known)?;
    Ok((segment, journal))
}

/// [`Store::history`] for one manifest reading: each kept version against the
/// pack that replaced it, reading file tables only.
fn retained_history(dir: &Path, manifest: &Manifest) -> Result<Vec<History>> {
    let packs = dir.join("packs");
    let mut out = Vec::with_capacity(manifest.previous.len());
    for (at, version) in manifest.previous.iter().enumerate() {
        let newer = match at.checked_sub(1) {
            Some(before) => manifest.previous[before].pack,
            // The newest kept version was replaced by the current one.
            None => match manifest.local {
                Some(local) => local.pack,
                None => break,
            },
        };
        let old = Pack::open(&packs, version.pack)?;
        let new = Pack::open(&packs, newer)?;
        let theirs: BTreeMap<String, Digest> = new
            .entries()
            .iter()
            .map(|entry| (entry.path.clone(), entry.digest))
            .collect();
        let diff = old.diff(&theirs);
        out.push(History {
            version: *version,
            changed: diff
                .added
                .into_iter()
                .chain(diff.changed)
                .chain(diff.removed)
                .collect(),
        });
    }
    Ok(out)
}
