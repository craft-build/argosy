//! Pull, update, remove and sync on the store.
//!
//! Git still does the fetching; what changes is where an accepted clone ends
//! up. Each command has two phases. Everything slow or fallible — resolving a
//! ref, cloning, the sidecar check, the review diff — runs before any lock, in
//! a scratch directory under the store that goes when the call returns. Then,
//! under the scope's lock, the pack is written and made durable, the manifest
//! entry is committed by an atomic rename, and `argosy.lock` is written back
//! from the manifest. A process killed anywhere before the rename leaves the
//! old version; after it, the new one, with its pack already on disk.
//!
//! A commit finds the scope as it left it. The entry a pull or an update was
//! prepared against is compared under the lock, so two pulls of one name
//! cannot overwrite each other's pin, and an update prepared against one
//! version refuses to replace another.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use semver::Version;
use snafu::{ResultExt, ensure};

use crate::bundle::Argosy;
use crate::error::{Error, IoSnafu, NotAnArgosySnafu, Result, ValidationSnafu};
use crate::lockfile::{LockEntry, Lockfile};
use crate::package::{pack_files, sidecar_is_regular_file, validate_integrity};
use crate::pull::{
    ChangeCounts, LOCAL_ARGOSY_NAME, REVIEW_NAMESPACES, UpdatePlan, checkout_head_commit,
    checkout_remote, clone_url_to, default_remote_branch, ensure_valid_commit_id, git_in_dir,
    is_safe_checkout_name, normalize_diff_paths, resolve_remote_commit,
};

use super::error::StoreError;
use super::files::{self, FileLock};
use super::pack::write_file;
use super::{Digest, EnsureReport, Import, Integrity, Manifest, Pack, PackFile, Pin, Store};

/// The directory under the store root that holds clones in progress.
const SCRATCH_DIR: &str = "scratch";

/// How long a scratch directory is left before a later pull, update or sync
/// removes it. A process killed mid-clone leaves one; a live one is this far
/// into its work at most.
const SCRATCH_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The project a global pull builds its vectors for. Shared segments live in
/// one place whoever builds them, so it only has to be a project that exists
/// nowhere: it has no local bundle and no imports, and sees the globals alone.
const GLOBAL_BUILDER: &str = "global";

/// Which manifests list a pulled bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// `global/MANIFEST`: every project sees it.
    Global,
    /// `projects/<slug>/MANIFEST`: only that project does. Its storage is
    /// shared either way, so a second project importing the same content adds
    /// one manifest line.
    Project(String),
}

impl Scope {
    /// A project's own imports.
    pub fn project(slug: impl Into<String>) -> Self {
        Self::Project(slug.into())
    }

    /// The project whose engine builds the vectors after a change.
    fn builder(&self) -> &str {
        match self {
            Self::Global => GLOBAL_BUILDER,
            Self::Project(slug) => slug,
        }
    }
}

/// Where a scope is, for messages.
fn in_words(scope: &Scope) -> &'static str {
    match scope {
        Scope::Global => "the global store",
        Scope::Project(_) => "this project's imports",
    }
}

/// What a commit did to the scope's manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The scope did not list the bundle before.
    Added,
    /// It listed another version of it.
    Moved,
    /// It already listed this very version: the pack was restored, or was
    /// sound all along.
    Unchanged,
}

/// What [`pull`] left in the store.
#[derive(Debug)]
pub struct Pulled {
    /// The bundle's manifest name.
    pub name: String,
    /// The bundle's `argosy_version`.
    pub argosy_version: Version,
    /// Exactly what was cloned, and what it was checked against.
    pub pin: Pin,
    /// The pack now stored.
    pub pack: Digest,
    /// What the pull did to the scope's manifest.
    pub change: Change,
    /// What went wrong that the stored bundle does not depend on: `argosy.lock`,
    /// the vectors.
    pub warnings: Vec<String>,
    /// What building the vectors did, when it ran.
    pub index: Option<EnsureReport>,
}

/// Pulls the argosy at `url` into the store as `name`.
///
/// A pin already recorded for `name` wins, as it does for a checkout: the
/// clone is made at the pinned commit, from the pinned URL and no other. A
/// bundle that is stored and sound is refused rather than pulled over; one
/// whose pack is gone is fetched again at its pin. The clone is checked as a
/// checkout is — it must be an argosy, and a sidecar it ships must verify —
/// before it is stored as a pack, and it is deleted before this returns.
///
/// `build` runs once the bundle is committed, so the first agent session does
/// not wait for its vectors. It gets the store and the project to build for.
/// A model that is down is a warning in [`Pulled::warnings`], never a failure.
pub fn pull(
    store: &Store,
    scope: &Scope,
    name: &str,
    url: &str,
    build: impl FnOnce(&Store, &str) -> Result<EnsureReport>,
) -> Result<Pulled> {
    check_name(name)?;
    check_url(url)?;
    sweep_scratch(&store.root);
    let recorded = Manifest::load(&store.scope_dir(scope)?)?
        .imports
        .get(name)
        .cloned();
    let (expected, at, reference) = match &recorded {
        Some(import) => {
            let pinned = &import.pin;
            ensure!(
                url == pinned.url,
                ValidationSnafu {
                    reason: format!(
                        "checkout `{name}` is pinned to `{}`; refusing to pull it from \
                         `{url}` — remove it first (`argosy remove {name}`) if the pin is \
                         really meant to change",
                        pinned.url
                    )
                }
            );
            match Pack::open(&store.shared().join("packs"), import.pack) {
                Ok(_) => {
                    return ValidationSnafu {
                        reason: format!(
                            "checkout `{name}` already exists, at `{}`; refusing to overwrite it \
                             (`argosy update {name}` moves the pin, `argosy remove {name}` \
                             drops it)",
                            pinned.commit
                        ),
                    }
                    .fail();
                }
                // Listed, but not there to read: the pin is fetched again.
                Err(StoreError::MissingPack { .. } | StoreError::Corrupt { .. }) => (
                    Some(import.clone()),
                    Some(pinned.commit.clone()),
                    pinned.reference.clone(),
                ),
                // A pack a newer argosy wrote is that argosy's to read. It is
                // refused, never replaced, so a pull could only fetch it and
                // fail: say so before the clone.
                Err(error) => return Err(error.into()),
            }
        }
        None => (None, None, String::new()),
    };
    let fetched = fetch(store, url, at.as_deref())?;
    // Updates follow the branch the clone tracks, read from its own git
    // config; a pin that already records one keeps it.
    let reference = match (&recorded, &fetched.remote) {
        (Some(_), _) => reference,
        (None, Some((_, tracked))) => tracked.clone(),
        (None, None) => default_remote_branch(url).unwrap_or_else(|_| "HEAD".to_string()),
    };
    let pin = fetched.pin(url, &reference);
    let stale = moved_without_us(name, "pulled");
    let committed =
        store.commit_import(scope, expected.as_ref(), name, pin, fetched.files, &stale)?;
    let mut warnings = Vec::new();
    warn_lockfile(&mut warnings, &committed.lockfile);
    let index = index_after(store, scope, build, &mut warnings);
    Ok(Pulled {
        name: fetched.name,
        argosy_version: fetched.argosy_version,
        pin: committed.pin,
        pack: committed.pack,
        change: committed.change,
        warnings,
        index,
    })
}

/// What preparing an update found.
#[derive(Debug)]
pub enum PreparedUpdate {
    /// The tracked ref resolves to the stored commit: there is nothing to
    /// apply.
    UpToDate {
        /// What was resolved, for the record.
        plan: UpdatePlan,
        /// Whether `argosy.lock` had fallen behind the manifest and was
        /// written back.
        lockfile_rewritten: bool,
    },
    /// A verified candidate is ready to commit. Show [`Update::plan`], then
    /// [`Update::apply`] to move the pin. Dropping the `Update` without
    /// applying it changes nothing.
    Ready(Box<Update>),
}

/// A prepared update: the candidate, verified and read into memory, against
/// the entry it was prepared for.
#[derive(Debug)]
pub struct Update {
    store: Store,
    scope: Scope,
    name: String,
    /// What the scope listed when the update was prepared. [`Update::apply`]
    /// refuses to replace anything else.
    before: Import,
    /// What the candidate is.
    pin: Pin,
    files: Vec<PackFile>,
    plan: UpdatePlan,
}

/// What an applied update did.
#[derive(Debug)]
pub struct Applied {
    /// The plan that was shown.
    pub plan: UpdatePlan,
    /// The pack now stored.
    pub pack: Digest,
    /// What went wrong that the stored bundle does not depend on: `argosy.lock`,
    /// the vectors.
    pub warnings: Vec<String>,
    /// What building the vectors did, when it ran.
    pub index: Option<EnsureReport>,
}

/// Prepares an update of the import `name`: resolves the tracked `reference`
/// at its pinned URL, clones the candidate, verifies it as a pull would, and
/// compares it with the stored pack. Nothing changes until [`Update::apply`].
///
/// Change counts come from the two file lists, digest against digest, and
/// read no stored content. The review diff needs real files, so the stored
/// `skill/` and `styleguide/` are written out beside the clone for
/// `git diff --no-index`.
pub fn prepare_update(
    store: &Store,
    scope: &Scope,
    name: &str,
    reference: Option<&str>,
) -> Result<PreparedUpdate> {
    check_name(name)?;
    let import = listed(&store.scope_dir(scope)?, scope, name)?;
    let url = import.pin.url.clone();
    let reference = reference.unwrap_or(&import.pin.reference).to_string();
    check_url(&url)?;
    check_reference(&reference)?;
    let to_commit = resolve_remote_commit(&url, &reference)?;
    let from_commit = import.pin.commit.clone();
    let up_to_date = from_commit == to_commit;
    let plan_of = |counts: ChangeCounts, review_diff: String| UpdatePlan {
        name: name.to_string(),
        url: url.clone(),
        reference: reference.clone(),
        from_commit: Some(from_commit.clone()),
        to_commit: to_commit.clone(),
        up_to_date,
        counts,
        review_diff,
    };
    if up_to_date {
        // The manifest is the pin. The lockfile may have lagged behind it, if
        // a process died between the two writes: bring it back in line.
        let lockfile_rewritten = store.reconcile_lockfile(scope).map_err(|error| {
            ValidationSnafu {
                reason: format!("`argosy.lock` was not written back from the manifest: {error}"),
            }
            .build()
        })?;
        return Ok(PreparedUpdate::UpToDate {
            plan: plan_of(ChangeCounts::default(), String::new()),
            lockfile_rewritten,
        });
    }

    sweep_scratch(&store.root);
    let stored = Pack::open(&store.shared().join("packs"), import.pack).map_err(|error| {
        ValidationSnafu {
            reason: format!(
                "the stored copy of `{name}` cannot be read ({error}); `argosy sync` fetches \
                 it again"
            ),
        }
        .build()
    })?;
    let scratch = Scratch::new(&store.root)?;
    let candidate = accept(&scratch, &url, Some(&to_commit))?;
    let files = pack_files(&candidate.clone)?;
    checkpoint("before-pack");
    let counts = change_counts(&stored, &files);
    let review_diff = review_diff(scratch.path(), &stored, &files)?;
    let pin = Pin {
        url: url.clone(),
        reference: reference.clone(),
        commit: to_commit.clone(),
        integrity: candidate.integrity,
    };
    Ok(PreparedUpdate::Ready(Box::new(Update {
        store: store.clone(),
        scope: scope.clone(),
        name: name.to_string(),
        before: import,
        pin,
        files,
        plan: plan_of(counts, review_diff),
    })))
}

impl Update {
    /// The prepared plan: what changed, and the diff to review.
    pub fn plan(&self) -> &UpdatePlan {
        &self.plan
    }

    /// Moves the pin: the candidate is stored as a pack and the manifest
    /// entry is committed, provided the scope still lists what it did when
    /// the update was prepared. `build` then runs as it does for [`pull`].
    pub fn apply(
        self,
        build: impl FnOnce(&Store, &str) -> Result<EnsureReport>,
    ) -> Result<Applied> {
        let stale = moved_without_us(&self.name, "updated");
        let committed = self.store.commit_import(
            &self.scope,
            Some(&self.before),
            &self.name,
            self.pin,
            self.files,
            &stale,
        )?;
        let mut warnings = Vec::new();
        warn_lockfile(&mut warnings, &committed.lockfile);
        let index = index_after(&self.store, &self.scope, build, &mut warnings);
        Ok(Applied {
            plan: self.plan,
            pack: committed.pack,
            warnings,
            index,
        })
    }
}

/// What [`remove`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    /// The pin that was dropped.
    pub pin: Pin,
    /// The pack it held.
    pub pack: Digest,
    /// Files deleted from storage that no manifest lists any more.
    pub freed: usize,
    /// What went wrong that the removed entry does not depend on: `argosy.lock`,
    /// storage that could not be cleaned up.
    pub warnings: Vec<String>,
}

/// Stops listing the import `name`, then cleans up the storage no manifest
/// uses any more. `wanted_specs` are the index specs still in use, as
/// [`Store::collect_garbage`] takes them.
pub fn remove(
    store: &Store,
    scope: &Scope,
    name: &str,
    wanted_specs: &HashSet<Digest>,
) -> Result<Removed> {
    check_name(name)?;
    let (shared, project, dir) = store.lock_scope(scope)?;
    let mut manifest = Manifest::load(&dir)?;
    let import = manifest
        .imports
        .remove(name)
        .ok_or_else(|| missing(name, scope))?;
    manifest.commit(&dir)?;
    let lockfile = write_lockfile(&dir, &manifest);
    drop(project);
    drop(shared);

    let (freed, mut warnings) = match store.collect_garbage(wanted_specs) {
        Ok(freed) => (freed, Vec::new()),
        Err(error) => (
            0,
            vec![format!(
                "`{name}` is no longer listed, but storage no manifest uses was not cleaned \
                 up: {error}"
            )],
        ),
    };
    warn_lockfile(&mut warnings, &lockfile);
    Ok(Removed {
        pin: import.pin,
        pack: import.pack,
        freed,
        warnings,
    })
}

/// How one import came out of [`sync`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatus {
    /// It was not stored, and was fetched at its pin.
    Pulled,
    /// It is stored, sound, and at its pin.
    AtPin,
    /// A carried lockfile pins it to another commit than the manifest does.
    Drifted,
    /// Its pack is there and does not match its own file list.
    IntegrityFailed,
    /// It could not be fetched, or its pack cannot be read at all.
    Failed,
}

impl SyncStatus {
    /// The spelling the sync report uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pulled => "pulled",
            Self::AtPin => "at pin",
            Self::Drifted => "drifted",
            Self::IntegrityFailed => "integrity failed",
            Self::Failed => "failed",
        }
    }

    /// Whether this import makes `sync` a failure.
    pub fn is_failure(self) -> bool {
        matches!(self, Self::IntegrityFailed | Self::Failed)
    }
}

impl std::fmt::Display for SyncStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One import as [`sync`] left it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SyncOutcome {
    /// The checkout name.
    pub name: String,
    /// How it came out.
    #[serde(serialize_with = "serialize_status")]
    pub status: SyncStatus,
    /// What happened, where there is more to say.
    pub detail: Option<String>,
}

fn serialize_status<S: serde::Serializer>(
    status: &SyncStatus,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(status.as_str())
}

/// What [`sync`] found and did.
#[derive(Debug)]
pub struct SyncReport {
    /// Every import the scope lists, and every carried one, by name.
    pub outcomes: Vec<SyncOutcome>,
    /// Carried pins that became imports.
    pub adopted: usize,
    /// Whether `argosy.lock` was written back from the manifest.
    pub lockfile_rewritten: bool,
    /// What went wrong that the stored bundles do not depend on: `argosy.lock`,
    /// the vectors.
    pub warnings: Vec<String>,
    /// What building the vectors did, when something was fetched and it ran.
    pub index: Option<EnsureReport>,
}

/// Compares the scope's pins with its stored packs and fetches what is
/// missing.
///
/// A carried `argosy.lock` (`from`, what `sync --from` takes) names imports
/// the scope does not list: each is fetched at its pinned commit and stored.
/// For one the scope does list, the manifest is authoritative: a carried pin
/// that names another commit is reported as drift, and moves only through
/// [`prepare_update`], which shows the diff first.
///
/// A listed import whose pack is missing, or damaged as a file, is fetched
/// again at its pin. One whose content does not match its own file list is
/// reported, never replaced: that is the tampering a sync exists to catch.
///
/// When it returns, `argosy.lock` says what the manifest says.
pub fn sync(
    store: &Store,
    scope: &Scope,
    from: Option<&Path>,
    build: impl FnOnce(&Store, &str) -> Result<EnsureReport>,
) -> Result<SyncReport> {
    sweep_scratch(&store.root);
    let dir = store.scope_dir(scope)?;
    let carried = match from {
        Some(path) => {
            let carried = Lockfile::load_from(path)?;
            ensure!(
                !carried.is_empty(),
                ValidationSnafu {
                    reason: format!("`{}` holds no pins; nothing to adopt", path.display()),
                }
            );
            Some(carried)
        }
        None => None,
    };
    let mut outcomes: BTreeMap<String, SyncOutcome> = BTreeMap::new();
    let mut warnings = Vec::new();
    let (mut adopted, mut fetched_any) = (0, false);

    // What the scope does not list yet: fetch it at the carried pin.
    let before = Manifest::load(&dir)?;
    for (name, entry) in carried.iter().flat_map(Lockfile::entries) {
        if before.imports.contains_key(name) {
            continue;
        }
        let outcome = fetch(store, &entry.url, Some(&entry.commit)).and_then(|fetched| {
            let bundle = fetched.name.clone();
            // What the clone was checked against is what the pin records,
            // not what the carried lockfile says a remote once shipped.
            let pin = fetched.pin(&entry.url, &entry.reference);
            let stale = moved_without_us(name, "pulled");
            let committed =
                store.commit_import(scope, None, name, pin.clone(), fetched.files, &stale)?;
            warn_lockfile(&mut warnings, &committed.lockfile);
            adopted += 1;
            fetched_any = true;
            Ok(SyncOutcome {
                name: name.to_string(),
                status: SyncStatus::Pulled,
                detail: Some(format!("{bundle} at {}", short(&pin.commit))),
            })
        });
        record(&mut outcomes, name, outcome);
    }

    // What it lists: there and sound first, then at what a carried lockfile
    // says. The order matters: a pack that is missing is fetched again at its
    // pin whatever the carried lockfile says, because that pack is what the
    // update's review diffs against.
    let packs = store.shared().join("packs");
    let after = Manifest::load(&dir);
    if let Err(error) = &after {
        // What was adopted above is committed. The report must say so, not be
        // lost to a re-read that failed.
        warnings.push(format!(
            "the scope's manifest could not be read back after {adopted} import(s) were \
             adopted: {error}; run `argosy sync` again to check the rest"
        ));
    }
    for (name, import) in after.iter().flat_map(|manifest| manifest.imports.iter()) {
        if outcomes.contains_key(name) {
            continue;
        }
        // The bundle's name, once a missing pack was fetched again.
        let restored = match Pack::open(&packs, import.pack) {
            Ok(pack) => {
                if let Err(error) = pack.verify() {
                    outcomes.insert(
                        name.clone(),
                        SyncOutcome {
                            name: name.clone(),
                            status: SyncStatus::IntegrityFailed,
                            detail: Some(format!(
                                "{error}; remove the import and `argosy pull` it again"
                            )),
                        },
                    );
                    continue;
                }
                None
            }
            // Not there to read: fetch the pin again, into the same place.
            Err(StoreError::MissingPack { .. } | StoreError::Corrupt { .. }) => {
                let pin = import.pin.clone();
                let fetched = fetch(store, &pin.url, Some(&pin.commit)).and_then(|fetched| {
                    store.restore_import(scope, import, name, fetched.files)?;
                    Ok(fetched.name)
                });
                match fetched {
                    Ok(bundle) => {
                        fetched_any = true;
                        Some(bundle)
                    }
                    Err(error) => {
                        record(&mut outcomes, name, Err(error));
                        continue;
                    }
                }
            }
            Err(error) => {
                record(&mut outcomes, name, Err(error.into()));
                continue;
            }
        };
        // The manifest is authoritative: a carried pin that names another
        // commit is drift, and moves only through an update's review.
        let drifted = carried
            .as_ref()
            .and_then(|lock| lock.entry(name))
            .filter(|entry| entry.commit != import.pin.commit);
        let (status, detail) = match (drifted, restored) {
            (Some(entry), _) => (
                SyncStatus::Drifted,
                Some(format!(
                    "at {} but a carried lockfile pins {}; run `argosy update {name}` to review \
                     and move the pin, or `argosy remove {name}`",
                    short(&import.pin.commit),
                    short(&entry.commit)
                )),
            ),
            (None, Some(bundle)) => (
                SyncStatus::Pulled,
                Some(format!(
                    "{bundle} restored at {}",
                    short(&import.pin.commit)
                )),
            ),
            (None, None) => (SyncStatus::AtPin, None),
        };
        outcomes.insert(
            name.clone(),
            SyncOutcome {
                name: name.clone(),
                status,
                detail,
            },
        );
    }

    let lockfile_rewritten = match store.reconcile_lockfile(scope) {
        Ok(rewritten) => rewritten,
        Err(error) => {
            warnings.push(format!(
                "`argosy.lock` was not written back from the manifest: {error}"
            ));
            false
        }
    };
    let index = if fetched_any {
        index_after(store, scope, build, &mut warnings)
    } else {
        None
    };
    Ok(SyncReport {
        outcomes: outcomes.into_values().collect(),
        adopted,
        lockfile_rewritten,
        warnings,
        index,
    })
}

/// Records `outcome` for `name`: what it says, or the error that stopped it.
fn record(outcomes: &mut BTreeMap<String, SyncOutcome>, name: &str, outcome: Result<SyncOutcome>) {
    let outcome = outcome.unwrap_or_else(|error| SyncOutcome {
        name: name.to_string(),
        status: SyncStatus::Failed,
        detail: Some(format!("{error:#}")),
    });
    outcomes.insert(name.to_string(), outcome);
}

// --- What a commit does, under the lock ---

/// What [`Store::commit_import`] did.
struct Committed {
    pin: Pin,
    pack: Digest,
    change: Change,
    /// Whether `argosy.lock` had to be written, and whether it could be.
    lockfile: std::result::Result<bool, String>,
}

impl Store {
    /// `scope`'s locks, shared before project, and its directory.
    pub(super) fn lock_scope(
        &self,
        scope: &Scope,
    ) -> super::error::Result<(FileLock, Option<FileLock>, PathBuf)> {
        let shared = self.lock_shared()?;
        match scope {
            Scope::Global => Ok((shared, None, self.global_dir())),
            Scope::Project(slug) => {
                let (project, dir) = self.lock_project(slug)?;
                Ok((shared, Some(project), dir))
            }
        }
    }

    /// Stores `files` and lists them as `name` with `pin`, provided the scope
    /// still lists what `expected` says it did: `None` for a name it did not
    /// list, or the entry a pinned pull or an update was prepared against.
    /// Anything else is `stale`'s to say.
    ///
    /// The pack is written and made durable before the manifest names it, and
    /// `argosy.lock` follows the manifest. An entry that already says exactly
    /// this is kept, but the manifest is committed all the same: a pack that
    /// was restored is a change in what a project can see, and an engine that
    /// had the bundle excluded reloads when the generation moves.
    fn commit_import(
        &self,
        scope: &Scope,
        expected: Option<&Import>,
        name: &str,
        pin: Pin,
        files: Vec<PackFile>,
        stale: &impl Fn(Option<&Import>) -> Error,
    ) -> Result<Committed> {
        let (_shared, _project, dir) = self.lock_scope(scope)?;
        let mut manifest = Manifest::load(&dir)?;
        let current = manifest.imports.get(name);
        // Another process pulled this very version meanwhile: the pack is
        // shared, so this one has nothing left to do but find it there.
        let concurrent = current != expected && current.is_some_and(|import| import.pin == pin);
        if current != expected && !concurrent {
            return Err(stale(current));
        }
        Manifest::check_import(name, &pin)?;
        let written = Pack::write(&self.shared().join("packs"), files)?;
        checkpoint("before-commit");
        let import = current
            .filter(|_| concurrent)
            .cloned()
            .unwrap_or(Import { pack: written, pin });
        let change = match (current, concurrent) {
            (None, _) => Change::Added,
            // A sound pack is left alone, so an equal entry means this very
            // version was stored all along or was just restored.
            (Some(before), _) if *before == import => Change::Unchanged,
            (Some(_), _) => Change::Moved,
        };
        if change != Change::Unchanged {
            manifest.imports.insert(name.to_string(), import.clone());
        }
        manifest.commit(&dir)?;
        checkpoint("before-lockfile");
        let lockfile = write_lockfile(&dir, &manifest);
        checkpoint("before-index");
        Ok(Committed {
            pin: import.pin,
            pack: import.pack,
            change,
            lockfile,
        })
    }

    /// Writes the pack a listed import names, for one whose own went missing
    /// or was damaged as a file. The manifest already says what it is, so its
    /// entries stay; only the generation moves, so that what excluded the
    /// bundle reloads. A clone at the pinned commit that is not the bundle
    /// that was stored is refused.
    fn restore_import(
        &self,
        scope: &Scope,
        import: &Import,
        name: &str,
        files: Vec<PackFile>,
    ) -> Result<()> {
        let (_shared, _project, dir) = self.lock_scope(scope)?;
        let mut manifest = Manifest::load(&dir)?;
        if manifest.imports.get(name) != Some(import) {
            return Err(moved_without_us(name, "fetched")(
                manifest.imports.get(name),
            ));
        }
        let pack = Pack::write(&self.shared().join("packs"), files)?;
        ensure!(
            pack == import.pack,
            ValidationSnafu {
                reason: format!(
                    "`{name}` was fetched again at its pinned commit `{}` and is not the bundle \
                     that was stored (pack `{pack}`, not `{}`); remove it and `argosy pull` it \
                     again",
                    import.pin.commit, import.pack
                ),
            }
        );
        manifest.commit(&dir)?;
        Ok(())
    }

    /// Writes `scope`'s `argosy.lock` from its manifest, under its lock, when
    /// the two differ.
    fn reconcile_lockfile(&self, scope: &Scope) -> std::result::Result<bool, String> {
        (|| -> super::error::Result<_> {
            let (_shared, _project, dir) = self.lock_scope(scope)?;
            let manifest = Manifest::load(&dir)?;
            Ok(write_lockfile(&dir, &manifest))
        })()
        .map_err(|error| error.to_string())?
    }
}

/// The error for a commit that found the scope's entry changed under it.
fn moved_without_us<'a>(
    name: &'a str,
    doing: &'static str,
) -> impl Fn(Option<&Import>) -> Error + 'a {
    move |now| {
        let reason = match now {
            None => {
                format!("`{name}` was removed while it was being {doing}; run the command again")
            }
            Some(import) => format!(
                "`{name}` changed while it was being {doing} and is now at `{}`; run the \
                 command again to go on from there",
                import.pin.commit
            ),
        };
        ValidationSnafu { reason }.build()
    }
}

/// There is no import of that name here.
fn missing(name: &str, scope: &Scope) -> Error {
    ValidationSnafu {
        reason: format!(
            "no import `{name}` in {}; `argosy pull <url> {name}` installs it",
            in_words(scope)
        ),
    }
    .build()
}

/// The import `name` as the manifest in `dir` lists it.
fn listed(dir: &Path, scope: &Scope, name: &str) -> Result<Import> {
    Manifest::load(dir)?
        .imports
        .get(name)
        .cloned()
        .ok_or_else(|| missing(name, scope))
}

/// `argosy.lock` for `manifest`: field for field what it lists.
fn lockfile_of(manifest: &Manifest) -> Lockfile {
    let mut lock = Lockfile::empty();
    for (name, import) in &manifest.imports {
        lock.upsert(name.clone(), LockEntry::from(&import.pin));
    }
    lock
}

impl From<&Pin> for LockEntry {
    fn from(pin: &Pin) -> Self {
        Self {
            url: pin.url.clone(),
            reference: pin.reference.clone(),
            commit: pin.commit.clone(),
            integrity: pin.integrity.to_string(),
        }
    }
}

/// Writes the scope's `argosy.lock` from its manifest when the two differ.
/// The manifest is authoritative, so a lockfile that cannot be read is
/// replaced too. Says whether it wrote.
pub(super) fn write_lockfile(dir: &Path, manifest: &Manifest) -> std::result::Result<bool, String> {
    let wanted = lockfile_of(manifest);
    if Lockfile::load(dir).is_ok_and(|current| current == wanted) {
        return Ok(false);
    }
    wanted
        .save(dir)
        .map(|()| true)
        .map_err(|error| format!("{error:#}"))
}

pub(super) fn warn_lockfile(
    warnings: &mut Vec<String>,
    lockfile: &std::result::Result<bool, String>,
) {
    if let Err(error) = lockfile {
        warnings.push(format!(
            "`argosy.lock` was not written back from the manifest: {error}"
        ));
    }
}

/// Runs the caller's build once a change is committed. The content is stored
/// either way, so a model that is down is a warning.
fn index_after(
    store: &Store,
    scope: &Scope,
    build: impl FnOnce(&Store, &str) -> Result<EnsureReport>,
    warnings: &mut Vec<String>,
) -> Option<EnsureReport> {
    checkpoint("before-index");
    let report = match build(store, scope.builder()) {
        Ok(report) => report,
        Err(error) => {
            warnings.push(format!(
                "stored, but its vectors were not built ({error:#}); a later session builds \
                 them"
            ));
            return None;
        }
    };
    warnings.extend(report.errors.iter().map(|error| {
        format!(
            "`{}` is stored, but has no vectors yet: {}",
            error.bundle, error.reason
        )
    }));
    Some(report)
}

// --- Fetching ---

/// A clone that passed every check a pull makes, read into memory. The clone
/// itself is gone by the time the caller has this.
struct Fetched {
    /// The bundle, as the store holds it.
    files: Vec<PackFile>,
    /// What integrity verification saw.
    integrity: Integrity,
    /// The bundle's manifest name and version.
    name: String,
    argosy_version: Version,
    /// The commit the clone sits on.
    commit: String,
    /// The clone's `origin` URL and the branch it tracks.
    remote: Option<(String, String)>,
}

impl Fetched {
    /// The pin for a clone of `url` whose updates follow `reference`.
    fn pin(&self, url: &str, reference: &str) -> Pin {
        Pin {
            url: url.to_string(),
            reference: reference.to_string(),
            commit: self.commit.clone(),
            integrity: self.integrity,
        }
    }
}

/// Clones `url` into a scratch directory, checks out `commit` when it is
/// pinned, and accepts the clone only if it is an argosy whose sidecar, when
/// it ships one, verifies. The directory goes whether or not it was.
fn fetch(store: &Store, url: &str, commit: Option<&str>) -> Result<Fetched> {
    let scratch = Scratch::new(&store.root)?;
    accept(&scratch, url, commit)?.read()
}

/// An accepted clone, still on disk.
struct Accepted {
    /// The clone, inside the scratch directory.
    clone: PathBuf,
    integrity: Integrity,
    /// The bundle's manifest name and version.
    name: String,
    argosy_version: Version,
    /// The commit the clone sits on.
    commit: String,
    /// The clone's `origin` URL and the branch it tracks.
    remote: Option<(String, String)>,
}

impl Accepted {
    /// The clone as the store holds it.
    fn read(self) -> Result<Fetched> {
        let files = pack_files(&self.clone)?;
        checkpoint("before-pack");
        Ok(Fetched {
            files,
            integrity: self.integrity,
            name: self.name,
            argosy_version: self.argosy_version,
            commit: self.commit,
            remote: self.remote,
        })
    }
}

/// [`fetch`]'s first half, for a caller that needs the clone a little longer:
/// an update's review diff reads it.
fn accept(scratch: &Scratch, url: &str, commit: Option<&str>) -> Result<Accepted> {
    check_url(url)?;
    if let Some(commit) = commit {
        ensure_valid_commit_id(commit)?;
    }
    let clone = scratch.path().join("clone");
    clone_url_to(url, &clone)?;
    checkpoint("before-verify");
    // Detach before acceptance, so what is opened, verified and stored is the
    // pinned tree, not the default branch.
    if let Some(commit) = commit
        && let Err(error) = git_in_dir(&clone, &["checkout", "--quiet", "--detach", commit])
    {
        return Err(match error {
            Error::Validation { reason } => ValidationSnafu {
                reason: format!(
                    "pinned commit `{commit}` could not be checked out from `{url}` (it \
                     may have been force-pushed away upstream): {reason}"
                ),
            }
            .build(),
            other => other,
        });
    }
    let argosy = Argosy::open(&clone).map_err(|error| {
        NotAnArgosySnafu {
            path: clone.clone(),
            reason: format!("the clone is not an argosy: {error:#}"),
        }
        .build()
    })?;
    // A missing sidecar is fine: never packaged, nothing to verify.
    let integrity = if sidecar_is_regular_file(&clone) {
        validate_integrity(&clone)?;
        Integrity::Verified
    } else {
        Integrity::NoSidecar
    };
    let commit = checkout_head_commit(&clone).ok_or_else(|| {
        ValidationSnafu {
            reason: format!(
                "the clone at `{}` carries no readable git commit; cannot pin it",
                clone.display()
            ),
        }
        .build()
    })?;
    let remote = checkout_remote(&clone);
    let manifest = argosy.manifest();
    Ok(Accepted {
        clone,
        integrity,
        name: manifest.name().to_string(),
        argosy_version: manifest.argosy_version().clone(),
        commit,
        remote,
    })
}

/// Changed files between the stored version and the candidate, by review
/// namespace: digests against digests, as a sidecar lists them, reading no
/// stored content.
fn change_counts(stored: &Pack, candidate: &[PackFile]) -> ChangeCounts {
    let theirs: BTreeMap<String, Digest> = candidate
        .iter()
        .map(|file| (file.path.clone(), Digest::of(&file.bytes)))
        .collect();
    let diff = stored.diff(&theirs);
    let mut counts = ChangeCounts::default();
    for path in diff.added.iter().chain(&diff.changed).chain(&diff.removed) {
        counts.bump(Path::new(path));
    }
    counts
}

/// The unified diff of the review namespaces between the stored version and
/// the candidate, with `## …` notes for a namespace that appears on one side
/// only; empty when nothing changed.
///
/// `git diff --no-index` needs real files, so the stored `skill/` and
/// `styleguide/` are written out under `scratch`. It compares tree with tree,
/// so upstream rewriting history hides nothing.
fn review_diff(scratch: &Path, stored: &Pack, candidate: &[PackFile]) -> Result<String> {
    export_review_namespaces(stored, &scratch.join("before"))?;
    let mut out = String::new();
    for ns in REVIEW_NAMESPACES {
        let prefix = format!("{ns}/");
        let (had, has) = (
            stored
                .entries()
                .iter()
                .filter(|entry| entry.path.starts_with(&prefix))
                .count(),
            candidate
                .iter()
                .filter(|file| file.path.starts_with(&prefix))
                .count(),
        );
        match (had, has) {
            (0, 0) => {}
            (0, added) => out.push_str(&format!(
                "## {ns}/ appears in the new commit and not in the current checkout ({added} \
                 file{} added wholesale)\n",
                if added == 1 { "" } else { "s" }
            )),
            (removed, 0) => out.push_str(&format!(
                "## {ns}/ is removed wholesale in the new commit ({removed} file{})\n",
                if removed == 1 { "" } else { "s" }
            )),
            (_, _) => {
                let (before, clone) = (format!("before/{ns}"), format!("clone/{ns}"));
                let output = Command::new("git")
                    .args(["diff", "--no-index"])
                    .arg(&before)
                    .arg(&clone)
                    .current_dir(scratch)
                    .output()
                    .context(IoSnafu {
                        path: scratch.to_path_buf(),
                    })?;
                match output.status.code() {
                    Some(0) => {}
                    Some(1) => out.push_str(&normalize_diff_paths(
                        &String::from_utf8_lossy(&output.stdout),
                        &before,
                        &clone,
                        ns,
                    )),
                    _ => {
                        return ValidationSnafu {
                            reason: format!(
                                "`git diff --no-index {before} {clone}` failed: {}",
                                String::from_utf8_lossy(&output.stderr).trim()
                            ),
                        }
                        .fail();
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Writes the stored bundle's review namespaces to `dest`, each file with its
/// execute bit, for a diff against the candidate's real files.
fn export_review_namespaces(pack: &Pack, dest: &Path) -> Result<()> {
    for entry in pack.entries() {
        if REVIEW_NAMESPACES
            .iter()
            .any(|ns| entry.path.starts_with(&format!("{ns}/")))
        {
            write_file(
                &dest.join(&entry.path),
                &pack.read(&entry.path)?,
                entry.executable,
            )?;
        }
    }
    Ok(())
}

// --- Scratch ---

/// A private directory under the store's `scratch/`, removed on drop. A
/// process killed before then leaves it, and the next pull, update or sync
/// removes what has been there for a day.
struct Scratch(PathBuf);

impl Scratch {
    fn new(root: &Path) -> Result<Self> {
        let dir = root.join(SCRATCH_DIR);
        files::create_private_dir(&dir)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = dir.join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                // A dead process's leftover, on a reused id.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => return Err(Error::Io { path, source }),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Removes scratch directories a day old or more. Best effort, as one a live
/// process still holds is at most a day into its work.
fn sweep_scratch(root: &Path) {
    let Ok(entries) = fs::read_dir(root.join(SCRATCH_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= SCRATCH_MAX_AGE);
        if stale {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

// --- Checks ---

/// The guards every checkout-creating path shares: a name that is safe
/// wherever a checkout name goes, and neither of the reserved ones.
fn check_name(name: &str) -> Result<()> {
    ensure!(
        is_safe_checkout_name(name),
        ValidationSnafu {
            reason: format!(
                "invalid checkout name `{name}`: only [A-Za-z0-9._-] are allowed, it must \
                 not start with `-` (it becomes the `argosy://` URI spelling and reaches \
                 git as a path)"
            )
        }
    );
    ensure!(
        name != LOCAL_ARGOSY_NAME,
        ValidationSnafu {
            reason: format!(
                "checkout name `{LOCAL_ARGOSY_NAME}` is reserved for the project-local bundle \
                 (create it with `argosy init`, never `argosy pull`)"
            )
        }
    );
    ensure!(
        name != crate::lockfile::LOCKFILE_NAME,
        ValidationSnafu {
            reason: format!(
                "checkout name `{}` is reserved for the import lockfile",
                crate::lockfile::LOCKFILE_NAME
            )
        }
    );
    Ok(())
}

fn check_url(url: &str) -> Result<()> {
    ensure!(
        !url.is_empty() && !url.starts_with('-'),
        ValidationSnafu {
            reason: format!(
                "invalid clone url `{url}`: pass a git URL or remote name, not an option"
            ),
        }
    );
    Ok(())
}

fn check_reference(reference: &str) -> Result<()> {
    ensure!(
        !reference.is_empty() && !reference.starts_with('-'),
        ValidationSnafu {
            reason: format!(
                "invalid ref `{reference}`: pass a branch, tag, or `HEAD`, not an option"
            ),
        }
    );
    Ok(())
}

/// The first 12 hex digits of a commit, as summaries spell one.
fn short(commit: &str) -> &str {
    &commit[..12.min(commit.len())]
}

/// Where a test can stop the process dead: `ARGOSY_KILL_AFTER` names what has
/// not happened yet. Each one is announced, so a test can see that the
/// process got as far as it meant to. It exits without unwinding, as a kill
/// does: no scratch directory is removed and no lock is released by code.
#[cfg(test)]
pub(super) fn checkpoint(before: &str) {
    if let Ok(after) = std::env::var("ARGOSY_KILL_AFTER") {
        eprintln!("argosy: before {before}");
        if after == before {
            std::process::exit(99);
        }
    }
}

#[cfg(not(test))]
pub(super) fn checkpoint(_: &str) {}
