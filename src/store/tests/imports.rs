//! Pull, update, remove and sync on the store: the scenarios `pull.rs` and
//! `tests/cli/imports.rs` cover for checkouts, run against packs and
//! manifests, and the plan's gate, a kill at every step.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use semver::Version;
use tempfile::TempDir;

use super::super::imports::{
    Change, PreparedUpdate, Scope, SyncOutcome, SyncStatus, prepare_update, pull, remove, sync,
};
use super::engine::{Failing, SLUG, ensure, names, put_all, search, status_of, with_mock};
use super::*;
use crate::bundle::Argosy;
use crate::error::Error;
use crate::index::tests::{MockEmbedder, make_argosy};
use crate::lockfile::{LockEntry, Lockfile};
use crate::package::{INTEGRITY_FILENAME, PackageOptions, pack_files};

// --- Fixtures ---

const MANIFEST_VERSION: &str = "0.3.1";
const SKILL: &str = "---\ntype: Skill\ndescription: Deploy the service.\n---\nold line\n";
const GUIDE: &str = "---\ntype: Note\n---\nGuide.\n";

/// A project with a local bundle, so there is a project to index.
fn project() -> (Scratch, TempDir) {
    let scratch = Scratch::new();
    let local = make_argosy(
        "local",
        &[(
            "document/arch.md",
            "---\ntype: Note\n---\nThe service architecture.\n",
        )],
    );
    put_all(&scratch.store(), SLUG, local.path());
    (scratch, local)
}

fn scope() -> Scope {
    Scope::project(SLUG)
}

/// Runs git in `dir`, panicking with git's stderr on failure.
fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn commit_all(dir: &Path, message: &str) {
    let user = ["-c", "user.name=t", "-c", "user.email=t@t"];
    git(dir, &[user.as_slice(), &["add", "-A"]].concat());
    git(
        dir,
        &[
            user.as_slice(),
            &["commit", "--quiet", "--no-gpg-sign", "-m", message],
        ]
        .concat(),
    );
}

/// Rewrites history so no commit of the old `main` is left to fetch.
fn orphan_history(dir: &Path) {
    git(dir, &["checkout", "--quiet", "--orphan", "fresh"]);
    fs::write(dir.join("skill/one.md"), "unrelated\n").unwrap();
    commit_all(dir, "unrelated");
    git(dir, &["branch", "-D", "main"]);
    // A local clone hardlinks every object, reachable or not; prune so the
    // vanished commit is genuinely absent.
    git(dir, &["reflog", "expire", "--expire=now", "--all"]);
    git(dir, &["gc", "--quiet", "--prune=now"]);
}

fn head(dir: &Path) -> String {
    String::from_utf8(git(dir, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_string()
}

/// Keeps every file in `dir` byte for byte through a clone, whatever the
/// machine's `core.autocrlf` says: a stored bundle must equal the clone it
/// came from, and a sidecar is computed over the bytes as committed.
fn keep_line_endings(dir: &Path) {
    fs::write(dir.join(".gitattributes"), "* -text\n").unwrap();
}

/// A git repo on `main` holding the argosy `name`, hand-rolled: no sidecar.
fn book(name: &str) -> TempDir {
    let dir = make_argosy(
        name,
        &[("skill/one.md", SKILL), ("document/guide.md", GUIDE)],
    );
    keep_line_endings(dir.path());
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    commit_all(dir.path(), "one");
    dir
}

/// A git repo holding a packaged copy of the argosy `name`, so clones carry a
/// sidecar.
fn packaged(name: &str) -> TempDir {
    let source = make_argosy(
        name,
        &[("skill/one.md", SKILL), ("document/guide.md", GUIDE)],
    );
    // Packaged with the rest, so the sidecar lists it.
    keep_line_endings(source.path());
    let dir = TempDir::new().unwrap();
    crate::package::package(
        &Argosy::open(source.path()).unwrap(),
        dir.path(),
        &PackageOptions::default(),
    )
    .unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    commit_all(dir.path(), "one");
    dir
}

fn url_of(repo: &TempDir) -> String {
    repo.path().to_str().unwrap().to_string()
}

/// The index step as a caller runs it: an engine over the project the scope
/// names, with the mock model.
fn build(store: &Store, slug: &str) -> crate::error::Result<EnsureReport> {
    let mut engine =
        ProjectEngine::open(store, slug, MockEmbedder::new(), EngineSettings::default())?;
    engine.ensure_indexed(|_| {})
}

/// A build step that builds nothing, for a test that cares only what was
/// fetched. [`sync`] alone skips it when it fetched nothing, which
/// [`SyncReport::index`] shows.
fn no_build(_: &Store, _: &str) -> crate::error::Result<EnsureReport> {
    Ok(EnsureReport {
        model_id: String::new(),
        built: Vec::new(),
        unchanged: 0,
        passages: 0,
        embedded: 0,
        lexical_only: Vec::new(),
        errors: Vec::new(),
        warnings: Vec::new(),
    })
}

/// What `name` is listed as in the project's imports.
fn import_of(store: &Store, name: &str) -> Import {
    store.snapshot(SLUG).unwrap().project.imports[name].clone()
}

fn packs(store: &Store) -> Vec<PathBuf> {
    files_in(&store.shared().join("packs"), "pack")
}

fn pack_path(store: &Store, id: Digest) -> PathBuf {
    store.shared().join("packs").join(format!("{id}.pack"))
}

fn project_lockfile(store: &Store) -> Lockfile {
    Lockfile::load(&store.project_dir(SLUG).unwrap()).unwrap()
}

fn scratch_entries(store: &Store) -> Vec<String> {
    fs::read_dir(store.root.join("scratch"))
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Flips one bit of `content` where it sits in the pack `id`. The file table
/// is left as it was, so the pack opens and the file is found corrupt only as
/// it is read: what tampering with a stored bundle looks like.
fn damage(store: &Store, id: Digest, content: &[u8]) {
    let mut whole = fs::read(pack_path(store, id)).unwrap();
    let at = whole
        .windows(content.len())
        .position(|window| window == content)
        .expect("the content is in the pack")
        + content.len()
        - 3;
    whole[at] ^= 1;
    fs::write(pack_path(store, id), whole).unwrap();
}

// --- Pull ---

#[test]
fn pull_stores_a_pack_lists_the_pin_writes_the_lockfile_and_builds_vectors() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let url = url_of(&remote);

    let pulled = pull(&store, &scope(), "shared", &url, build).unwrap();

    assert_eq!(pulled.name, "remote-rules");
    assert_eq!(
        pulled.argosy_version,
        Version::parse(MANIFEST_VERSION).unwrap()
    );
    assert_eq!(pulled.change, Change::Added);
    assert_eq!(
        pulled.pin,
        Pin {
            url: url.clone(),
            reference: "main".to_string(),
            commit: head(remote.path()),
            integrity: Integrity::NoSidecar,
        }
    );
    assert!(pulled.warnings.is_empty(), "{:?}", pulled.warnings);
    // What the first session would build, the pull builds now.
    let report = pulled.index.as_ref().unwrap();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.built, ["local", "remote-rules"]);

    let snapshot = store.snapshot(SLUG).unwrap();
    let import = &snapshot.project.imports["shared"];
    assert_eq!(
        (import.pack, import.pin.clone()),
        (pulled.pack, pulled.pin.clone())
    );
    let bundle = snapshot
        .bundles
        .iter()
        .find(|bundle| bundle.name.as_deref() == Some("shared"))
        .unwrap();
    assert_eq!(bundle.origin, Origin::Project);
    assert_eq!(
        bundle.pack.read_all().unwrap(),
        pack_files(remote.path()).unwrap(),
        "every file, byte for byte"
    );
    assert_eq!(packs(&store).len(), 1);
    // The clone is gone.
    assert_eq!(scratch_entries(&store), Vec::<String>::new());
    // `argosy.lock` says what the manifest says.
    assert_eq!(
        project_lockfile(&store).entry("shared"),
        Some(&LockEntry::from(&pulled.pin))
    );
}

#[test]
fn a_second_project_pulling_the_same_content_stores_one_pack_and_embeds_nothing() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let remote = book("remote-rules");
    let url = url_of(&remote);
    let embedded = Cell::new(0);
    let counting = |store: &Store, slug: &str| {
        let mut engine =
            ProjectEngine::open(store, slug, MockEmbedder::new(), EngineSettings::default())?;
        let report = engine.ensure_indexed(|_| {})?;
        embedded.set(engine.provider().embed_calls());
        Ok(report)
    };

    let first = pull(&store, &Scope::project("one"), "shared", &url, counting).unwrap();
    assert_eq!(
        embedded.get(),
        first.index.as_ref().unwrap().passages,
        "it embedded what it built"
    );

    let second = pull(&store, &Scope::project("two"), "shared", &url, counting).unwrap();
    assert_eq!(second.pack, first.pack, "the same content is one pack");
    assert_eq!(
        (embedded.get(), second.index.as_ref().unwrap().unchanged),
        (0, 1),
        "nothing to embed again"
    );
    assert_eq!(packs(&store).len(), 1);
    assert_eq!(files_in(&store.shared().join("index"), "idx").len(), 2);
}

#[test]
fn a_global_pull_builds_vectors_as_a_project_that_sees_only_globals() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");

    let pulled = pull(&store, &Scope::Global, "shared", &url_of(&remote), build).unwrap();

    let report = pulled.index.as_ref().unwrap();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(
        report.built,
        ["remote-rules"],
        "only the globals are that project's to build"
    );
    assert_eq!(files_in(&store.shared().join("index"), "idx").len(), 2);
    // The builder is a project that exists nowhere.
    assert!(!store.project_dir("global").unwrap().exists());

    // A project's own engine finds the segments and embeds nothing for them.
    let mut engine = with_mock(&store);
    let report = ensure(&mut engine);
    assert_eq!(report.built, ["local"], "{report:?}");
    assert_eq!(
        report.unchanged, 1,
        "the global's vectors are already there"
    );
}

#[test]
fn pull_refuses_a_stored_name_and_unsafe_names() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let url = url_of(&remote);
    pull(&store, &scope(), "shared", &url, no_build).unwrap();
    let before = store.snapshot(SLUG).unwrap();
    let lockfile = fs::read_to_string(Lockfile::path(&store.project_dir(SLUG).unwrap())).unwrap();

    let err = pull(&store, &scope(), "shared", &url, no_build).unwrap_err();
    assert!(
        err.to_string().contains("already exists")
            && err.to_string().contains("refusing to overwrite")
            && err.to_string().contains("argosy update shared"),
        "{err:#}"
    );
    for bad in ["bad name", "bad/name", "-shared", "."] {
        let err = pull(&store, &scope(), bad, &url, no_build).unwrap_err();
        assert!(
            err.to_string().contains("invalid checkout name"),
            "{bad}: {err:#}"
        );
    }
    for (bad, expected) in [
        ("default", "reserved for the project-local bundle"),
        ("argosy.lock", "reserved for the import lockfile"),
    ] {
        let err = pull(&store, &scope(), bad, &url, no_build).unwrap_err();
        assert!(err.to_string().contains(expected), "{bad}: {err:#}");
    }
    // An option-like URL is refused before git is run.
    let err = pull(&store, &scope(), "other", "--upload-pack=evil", no_build).unwrap_err();
    assert!(err.to_string().contains("invalid clone url"), "{err:#}");

    let after = store.snapshot(SLUG).unwrap();
    assert_eq!(
        (after.project, after.global),
        (before.project, before.global)
    );
    assert_eq!(
        fs::read_to_string(Lockfile::path(&store.project_dir(SLUG).unwrap())).unwrap(),
        lockfile
    );
    assert_eq!(scratch_entries(&store), Vec::<String>::new());
}

#[test]
fn a_repo_that_is_not_an_argosy_stores_nothing() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let remote = TempDir::new().unwrap();
    fs::write(remote.path().join("README.md"), "not a bundle").unwrap();
    git(remote.path(), &["init", "--quiet", "-b", "main"]);
    commit_all(remote.path(), "one");

    let err = pull(
        &store,
        &Scope::Global,
        "notargosy",
        &url_of(&remote),
        no_build,
    )
    .unwrap_err();

    assert!(matches!(err, Error::NotAnArgosy { .. }), "{err:#}");
    assert!(err.to_string().contains("not an argosy"), "{err:#}");
    assert_eq!(store.snapshot(SLUG).unwrap().global, Manifest::default());
    assert!(packs(&store).is_empty());
    assert_eq!(scratch_entries(&store), Vec::<String>::new());
}

#[test]
fn a_sidecar_is_verified_before_it_is_trusted() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let sealed = packaged("sealed-rules");
    let url = url_of(&sealed);

    let pulled = pull(&store, &Scope::Global, "shared", &url, no_build).unwrap();

    assert_eq!(pulled.pin.integrity, Integrity::Verified);
    // The sidecar is stored with the bundle, byte for byte.
    let bundle = &store.snapshot(SLUG).unwrap().bundles[0];
    assert!(bundle.pack.entry(INTEGRITY_FILENAME).is_some());
    assert_eq!(
        Lockfile::load(&store.global_dir()).unwrap().entry("shared"),
        Some(&LockEntry {
            integrity: "verified".to_string(),
            ..LockEntry::from(&pulled.pin)
        })
    );

    // Upstream commits content that disagrees with its own sidecar.
    fs::write(sealed.path().join("document/guide.md"), "Injected.\n").unwrap();
    commit_all(sealed.path(), "tamper");

    let err = pull(&store, &Scope::Global, "tampered", &url, no_build).unwrap_err();

    assert!(matches!(err, Error::IntegrityMismatch { .. }), "{err:#}");
    assert!(err.to_string().contains("integrity"), "{err:#}");
    let global = store.snapshot(SLUG).unwrap().global.clone();
    assert_eq!(global.imports.len(), 1, "a refused clone stores nothing");
    assert_eq!(packs(&store).len(), 1);
    assert_eq!(scratch_entries(&store), Vec::<String>::new());
}

#[test]
fn a_recorded_pin_wins_over_the_remote_head_and_restores_a_missing_pack() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let url = url_of(&remote);
    let first = pull(&store, &scope(), "shared", &url, no_build).unwrap();
    // Upstream moves past the pin.
    fs::write(remote.path().join("skill/one.md"), "new line\n").unwrap();
    commit_all(remote.path(), "two");

    // The pack goes missing.
    let path = pack_path(&store, first.pack);
    fs::remove_file(&path).unwrap();
    assert_eq!(store.snapshot(SLUG).unwrap().damaged.len(), 1);

    let restored = pull(&store, &scope(), "shared", &url, build).unwrap();

    assert_eq!(restored.change, Change::Unchanged);
    assert_eq!(
        restored.pin, first.pin,
        "the pin wins over the remote's HEAD"
    );
    assert_eq!(restored.pack, first.pack);
    assert!(path.exists(), "the pack is back");
    assert_eq!(restored.warnings, Vec::<String>::new());
    assert!(restored.index.is_some(), "what the pull restored, it built");

    // With the pack sound, the same pull is refused, as a checkout would be.
    let err = pull(&store, &scope(), "shared", &url, no_build).unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err:#}");
}

#[test]
fn pull_refuses_a_pinned_name_from_another_url() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let other = book("other-rules");
    pull(&store, &scope(), "shared", &url_of(&remote), no_build).unwrap();
    // A different remote with nothing to do with the pin, and the stored pack
    // gone, so that re-fetching is otherwise what a pull would do.
    fs::remove_file(&packs(&store)[0]).unwrap();

    let err = pull(&store, &scope(), "shared", &url_of(&other), no_build).unwrap_err();

    assert!(
        err.to_string().contains("is pinned to")
            && err.to_string().contains("refusing to pull it from")
            && err.to_string().contains("argosy remove shared"),
        "{err:#}"
    );
    assert_eq!(
        store.snapshot(SLUG).unwrap().damaged.len(),
        1,
        "nothing was fetched"
    );
}

#[test]
fn a_pin_the_remote_no_longer_has_fails_and_stores_nothing() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let url = url_of(&remote);
    pull(&store, &scope(), "shared", &url, no_build).unwrap();
    orphan_history(remote.path());
    fs::remove_file(&packs(&store)[0]).unwrap();
    let before = store.snapshot(SLUG).unwrap().project;

    let err = pull(&store, &scope(), "shared", &url, no_build).unwrap_err();

    assert!(err.to_string().contains("force-pushed"), "{err:#}");
    assert!(packs(&store).is_empty());
    assert_eq!(store.snapshot(SLUG).unwrap().project, before);

    // `sync` says the same, and changes nothing.
    let report = sync(&store, &scope(), None, no_build).unwrap();
    assert_eq!(report.outcomes.len(), 1);
    assert_eq!(report.outcomes[0].status, SyncStatus::Failed);
    assert!(
        report.outcomes[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("force-pushed")),
        "{report:?}"
    );
    assert_eq!((report.adopted, report.lockfile_rewritten), (0, false));
    assert!(packs(&store).is_empty(), "a failed fetch stores nothing");
}

#[test]
fn a_model_that_is_down_leaves_the_bundle_stored_searchable_and_unbuilt() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let down = |_: &Store, _: &str| -> crate::error::Result<EnsureReport> {
        Err(Error::Validation {
            reason: "the model is offline".to_string(),
        })
    };

    let pulled = pull(&store, &scope(), "shared", &url_of(&remote), down).unwrap();

    assert!(pulled.index.is_none());
    assert_eq!(pulled.warnings.len(), 1, "{:?}", pulled.warnings);
    assert!(
        pulled.warnings[0].contains("model is offline")
            && pulled.warnings[0].contains("a later session builds"),
        "{}",
        pulled.warnings[0]
    );
    assert_eq!(import_of(&store, "shared").pack, pulled.pack);

    // A later session builds them.
    let mut engine = with_mock(&store);
    let report = ensure(&mut engine);
    assert!(
        report.built.contains(&"remote-rules".to_string()),
        "{report:?}"
    );
    assert!(
        search(&mut engine, "deploy service")
            .iter()
            .any(|hit| hit.concept.argosy == "remote-rules")
    );

    // A model that fails part-way is the same warning, naming the bundle;
    // what it left is searchable by BM25 in the meantime.
    let (scratch, _local) = project();
    let store = scratch.store();
    let failing = |store: &Store, slug: &str| {
        let mut engine =
            ProjectEngine::open(store, slug, Failing::new(1), EngineSettings::default())?;
        engine.ensure_indexed(|_| {})
    };

    let pulled = pull(&store, &scope(), "shared", &url_of(&remote), failing).unwrap();

    let report = pulled.index.as_ref().unwrap();
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(pulled.warnings.len(), 1, "{:?}", pulled.warnings);
    assert!(
        pulled.warnings[0].contains(&format!(
            "`{}` is stored, but has no vectors yet",
            report.errors[0].bundle
        )) && pulled.warnings[0].contains("simulated embedding failure"),
        "{}",
        pulled.warnings[0]
    );
    let mut engine = with_mock(&store);
    ensure(&mut engine);
    assert!(
        search(&mut engine, "deploy service")
            .iter()
            .any(|hit| hit.concept.argosy == "remote-rules")
    );
}

// --- Update ---

/// Pulls `remote` as the project's import `shared`, then moves `remote` past
/// the pin: a skill edit, a new rule, and a document change.
fn pulled_then_moved(store: &Store, remote: &TempDir) -> (Pin, String) {
    let first = pull(store, &scope(), "shared", &url_of(remote), no_build)
        .unwrap()
        .pin;
    fs::write(remote.path().join("skill/one.md"), "new line\n").unwrap();
    fs::create_dir(remote.path().join("styleguide")).unwrap();
    fs::write(remote.path().join("styleguide/rule.md"), "# rule\n").unwrap();
    fs::write(remote.path().join("document/guide.md"), "Guide, revised.\n").unwrap();
    commit_all(remote.path(), "two");
    (first, head(remote.path()))
}

#[test]
fn update_previews_the_review_diff_and_moves_the_pin() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let (first, second) = pulled_then_moved(&store, &remote);

    let PreparedUpdate::Ready(update) = prepare_update(&store, &scope(), "shared", None).unwrap()
    else {
        panic!("a moved ref must prepare a Ready update");
    };
    let plan = update.plan();
    assert_eq!(plan.from_commit.as_deref(), Some(first.commit.as_str()));
    assert_eq!(plan.to_commit, second);
    assert!(!plan.up_to_date);
    assert_eq!(plan.url, url_of(&remote));
    assert_eq!(plan.reference, "main");
    assert_eq!(
        (plan.counts.skill, plan.counts.styleguide, plan.counts.other),
        (1, 1, 1)
    );
    assert!(
        plan.review_diff.contains("skill/one.md")
            && plan.review_diff.contains("-old line")
            && plan.review_diff.contains("+new line"),
        "{}",
        plan.review_diff
    );
    // `styleguide/` did not exist before, so it reports wholesale.
    assert!(
        plan.review_diff
            .contains("## styleguide/ appears in the new commit"),
        "{}",
        plan.review_diff
    );
    // Headers name bundle paths, not the store's scratch directories.
    assert!(
        !plan.review_diff.contains("before/") && !plan.review_diff.contains("clone/"),
        "no scratch paths leak into headers: {}",
        plan.review_diff
    );
    // While it is only prepared, the project sees the old version, and the
    // clone is gone already.
    assert_eq!(import_of(&store, "shared").pin, first);
    assert_eq!(scratch_entries(&store), Vec::<String>::new());

    let applied = update.apply(build).unwrap();

    assert_eq!(applied.plan.to_commit, second);
    assert!(applied.warnings.is_empty(), "{:?}", applied.warnings);
    assert_eq!(
        applied.index.as_ref().map(|report| report.errors.len()),
        Some(0)
    );
    let import = import_of(&store, "shared");
    assert_eq!(import.pin.commit, second);
    assert_eq!(import.pack, applied.pack);
    assert_eq!(
        project_lockfile(&store).entry("shared"),
        Some(&LockEntry::from(&import.pin))
    );
    let bundle = store
        .snapshot(SLUG)
        .unwrap()
        .bundles
        .into_iter()
        .find(|bundle| bundle.name.as_deref() == Some("shared"))
        .unwrap();
    assert_eq!(bundle.pack.read("skill/one.md").unwrap(), b"new line\n");

    // The ref has not moved again: preparing once more is UpToDate.
    match prepare_update(&store, &scope(), "shared", None).unwrap() {
        PreparedUpdate::UpToDate { plan, .. } => assert!(plan.up_to_date),
        PreparedUpdate::Ready(_) => panic!("no change left to apply"),
    }
}

#[test]
fn a_prepared_update_changes_nothing_until_it_is_applied() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let (first, _) = pulled_then_moved(&store, &remote);
    let before = store.snapshot(SLUG).unwrap();
    let lockfile = fs::read_to_string(Lockfile::path(&store.project_dir(SLUG).unwrap())).unwrap();

    let PreparedUpdate::Ready(update) = prepare_update(&store, &scope(), "shared", None).unwrap()
    else {
        panic!("expected a Ready update");
    };
    drop(update);

    let after = store.snapshot(SLUG).unwrap();
    assert_eq!(
        (after.project, after.global),
        (before.project, before.global)
    );
    assert_eq!(import_of(&store, "shared").pin, first);
    assert_eq!(packs(&store).len(), 1);
    assert_eq!(
        fs::read_to_string(Lockfile::path(&store.project_dir(SLUG).unwrap())).unwrap(),
        lockfile
    );
    assert_eq!(scratch_entries(&store), Vec::<String>::new());
}

#[test]
fn update_refuses_a_tampered_candidate_and_keeps_the_stored_version() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let sealed = packaged("sealed-rules");
    let first = pull(&store, &scope(), "shared", &url_of(&sealed), no_build)
        .unwrap()
        .pin;
    // Upstream commits content that disagrees with its own sidecar.
    fs::write(sealed.path().join("document/guide.md"), "Injected.\n").unwrap();
    commit_all(sealed.path(), "tamper");

    let err = prepare_update(&store, &scope(), "shared", None).unwrap_err();

    assert!(err.to_string().contains("integrity"), "{err:#}");
    assert_eq!(import_of(&store, "shared").pin, first);
    assert_eq!(packs(&store).len(), 1);
    assert_eq!(scratch_entries(&store), Vec::<String>::new());
}

#[test]
fn update_compares_trees_so_a_force_push_cannot_hide_the_change() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let (first, _) = pulled_then_moved(&store, &remote);
    // Rewrite history: the stored commit is no ancestor of the new one.
    git(
        remote.path(),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--quiet",
            "--no-gpg-sign",
            "--amend",
            "-m",
            "rewritten history",
        ],
    );
    let rewritten = head(remote.path());
    assert!(!rewritten.starts_with(&first.commit));

    let PreparedUpdate::Ready(update) = prepare_update(&store, &scope(), "shared", None).unwrap()
    else {
        panic!("a rewritten remote must still prepare a Ready update");
    };
    let plan = update.plan();
    assert_eq!(plan.from_commit.as_deref(), Some(first.commit.as_str()));
    assert_eq!(plan.to_commit, rewritten);
    assert_eq!(plan.counts.skill, 1, "{:?}", plan.counts);
    assert!(
        plan.review_diff.contains("skill/one.md") && plan.review_diff.contains("+new line"),
        "{}",
        plan.review_diff
    );
    update.apply(no_build).unwrap();
    assert_eq!(import_of(&store, "shared").pin.commit, rewritten);
}

#[test]
fn an_update_refuses_to_replace_a_pin_that_moved_under_it() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    pulled_then_moved(&store, &remote);
    let PreparedUpdate::Ready(update) = prepare_update(&store, &scope(), "shared", None).unwrap()
    else {
        panic!("expected a Ready update");
    };
    // Meanwhile another process moves the pin.
    let elsewhere = book("elsewhere");
    store
        .install_project(
            SLUG,
            "shared",
            pinned("cafe"),
            pack_files(elsewhere.path()).unwrap(),
        )
        .unwrap();
    let moved = import_of(&store, "shared");

    let err = update.apply(no_build).unwrap_err();

    assert!(
        err.to_string()
            .contains("changed while it was being updated")
            && err.to_string().contains("cafe"),
        "{err:#}"
    );
    assert_eq!(
        import_of(&store, "shared"),
        moved,
        "the other version stays"
    );
    assert_eq!(
        packs(&store).len(),
        2,
        "the candidate was never written; only what was there and what the other process stored"
    );
}

// --- Remove ---

#[test]
fn remove_drops_the_entry_then_cleans_up_what_no_scope_lists() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let pulled = pull(&store, &scope(), "shared", &url_of(&remote), build).unwrap();
    let named = |dir: &Path| -> Vec<PathBuf> {
        files_in(dir, "idx")
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&pulled.pack.to_string())
            })
            .collect()
    };
    assert_eq!(
        named(&store.shared().join("index")).len(),
        2,
        "a lexical-only and a vectors segment"
    );
    let own_index = store.project_dir(SLUG).unwrap().join("index");
    assert_eq!(files_in(&own_index, "idx").len(), 2, "the local bundle's");

    let removed = remove(&store, &scope(), "shared", &HashSet::new()).unwrap();

    assert_eq!((removed.pin, removed.pack), (pulled.pin, pulled.pack));
    assert_eq!(removed.freed, 3, "the pack and its two segments");
    assert_eq!(removed.warnings, Vec::<String>::new());
    assert!(packs(&store).is_empty());
    assert!(named(&store.shared().join("index")).is_empty());
    assert_eq!(
        files_in(&own_index, "idx").len(),
        2,
        "the local bundle's own index stays"
    );
    let snapshot = store.snapshot(SLUG).unwrap();
    assert!(snapshot.project.imports.is_empty());
    assert!(snapshot.project.local.is_some());
    assert_eq!(
        fs::read_to_string(Lockfile::path(&store.project_dir(SLUG).unwrap())).unwrap(),
        "schema = 1u32\n",
        "a scope whose pins were all removed"
    );

    let err = remove(&store, &scope(), "shared", &HashSet::new()).unwrap_err();
    assert!(
        err.to_string()
            .contains("no import `shared` in this project's imports"),
        "{err:#}"
    );
    for (bad, expected) in [
        ("default", "reserved for the project-local bundle"),
        ("argosy.lock", "reserved for the import lockfile"),
        ("bad/name", "invalid checkout name"),
    ] {
        let err = remove(&store, &scope(), bad, &HashSet::new()).unwrap_err();
        assert!(err.to_string().contains(expected), "{bad}: {err:#}");
    }
    assert!(
        remove(&store, &Scope::Global, "shared", &HashSet::new())
            .unwrap_err()
            .to_string()
            .contains("in the global store")
    );
}

#[test]
fn removing_an_import_keeps_the_pack_another_scope_still_lists() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let remote = book("remote-rules");
    let url = url_of(&remote);
    let mine = pull(&store, &Scope::project("one"), "shared", &url, no_build).unwrap();
    pull(&store, &Scope::Global, "everyones", &url, no_build).unwrap();

    let removed = remove(&store, &Scope::project("one"), "shared", &HashSet::new()).unwrap();

    assert_eq!(removed.freed, 0, "the global scope still uses the pack");
    assert_eq!(packs(&store).len(), 1);
    assert!(
        store
            .snapshot("two")
            .unwrap()
            .bundles
            .iter()
            .any(|bundle| bundle.pack.id() == mine.pack)
    );
    let removed = remove(&store, &Scope::Global, "everyones", &HashSet::new()).unwrap();
    assert_eq!(removed.freed, 1);
    assert!(packs(&store).is_empty());
}

// --- Sync ---

#[test]
fn sync_adopts_carried_pins_reports_drift_and_ends_at_pin() {
    let remote = book("remote-rules");
    let url = url_of(&remote);
    // Machine A pulls, and carries its lockfile.
    let machine_a = Scratch::new();
    let a = pull(&machine_a.store(), &scope(), "shared", &url, build).unwrap();
    let carried = machine_a.0.join("carried.lock");
    let carry = || {
        fs::copy(
            Lockfile::path(&machine_a.store().project_dir(SLUG).unwrap()),
            &carried,
        )
        .unwrap();
    };
    carry();

    // A second machine with an empty store adopts the carried pin…
    let machine_b = Scratch::new();
    let b = machine_b.store();
    let report = sync(&b, &scope(), Some(&carried), build).unwrap();
    assert_eq!(
        report.outcomes,
        [SyncOutcome {
            name: "shared".to_string(),
            status: SyncStatus::Pulled,
            detail: Some(format!("remote-rules at {}", &a.pin.commit[..12])),
        }]
    );
    // The commit that stored it wrote the lockfile after itself.
    assert_eq!((report.adopted, report.lockfile_rewritten), (1, false));
    assert!(report.index.is_some(), "what sync fetched, it built");
    assert_eq!(
        import_of(&b, "shared"),
        import_of(&machine_a.store(), "shared")
    );
    assert_eq!(project_lockfile(&b), project_lockfile(&machine_a.store()));

    // …and is at pin on a second run, which builds nothing.
    let report = sync(&b, &scope(), None, no_build).unwrap();
    assert_eq!(
        report.outcomes,
        [SyncOutcome {
            name: "shared".to_string(),
            status: SyncStatus::AtPin,
            detail: None,
        }]
    );
    assert_eq!((report.adopted, report.lockfile_rewritten), (0, false));
    assert!(report.index.is_none());

    // Machine A moves its pin. Adopting it on B is drift, reported with a
    // hint; B's own pin does not move without the review.
    fs::write(remote.path().join("skill/one.md"), "new line\n").unwrap();
    commit_all(remote.path(), "two");
    let PreparedUpdate::Ready(update) =
        prepare_update(&machine_a.store(), &scope(), "shared", None).unwrap()
    else {
        panic!("machine A has an update to apply");
    };
    let moved = update.plan().to_commit.clone();
    update.apply(no_build).unwrap();
    carry();
    // B's own pack is gone too: the review the hint leads to needs it.
    let at = import_of(&b, "shared");
    fs::remove_file(pack_path(&b, at.pack)).unwrap();

    let report = sync(&b, &scope(), Some(&carried), no_build).unwrap();
    assert_eq!(report.outcomes.len(), 1);
    assert_eq!(report.outcomes[0].status, SyncStatus::Drifted);
    assert!(
        pack_path(&b, at.pack).exists(),
        "restored at B's own pin first"
    );
    assert!(report.index.is_some(), "what it restored, it built");
    let detail = report.outcomes[0].detail.as_deref().unwrap();
    assert!(
        detail.contains("a carried lockfile pins")
            && detail.contains("argosy update shared")
            && detail.contains("argosy remove shared"),
        "{detail}"
    );
    assert!(!report.outcomes[0].status.is_failure());
    assert_eq!(import_of(&b, "shared"), at, "B's own pin did not move");

    // Moving to the carried pin is an ordinary update: the diff is shown
    // first, and only applying it moves the pin.
    let PreparedUpdate::Ready(update) = prepare_update(&b, &scope(), "shared", None).unwrap()
    else {
        panic!("B is behind its carried pin");
    };
    assert!(update.plan().review_diff.contains("-old line"));
    update.apply(no_build).unwrap();
    assert_eq!(import_of(&b, "shared").pin.commit, moved);

    let report = sync(&b, &scope(), None, no_build).unwrap();
    assert_eq!(report.outcomes[0].status, SyncStatus::AtPin);
}

#[test]
fn sync_reports_a_tampered_pack_and_never_replaces_it() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let sealed = packaged("sealed-rules");
    let pulled = pull(&store, &scope(), "shared", &url_of(&sealed), no_build).unwrap();
    // Tamper the stored copy: it is still the pack the pin names, but a file
    // is not what it was. "At pin" alone would present a book as healthy.
    damage(&store, pulled.pack, b"old line");
    let path = pack_path(&store, pulled.pack);
    let tampered = fs::read(&path).unwrap();

    let report = sync(&store, &scope(), None, no_build).unwrap();

    assert_eq!(report.outcomes.len(), 1);
    assert_eq!(report.outcomes[0].status, SyncStatus::IntegrityFailed);
    let detail = report.outcomes[0].detail.as_deref().unwrap();
    assert!(
        detail.contains("skill/one.md") && detail.contains("argosy pull"),
        "{detail}"
    );
    assert!(report.outcomes[0].status.is_failure());
    assert_eq!(
        fs::read(&path).unwrap(),
        tampered,
        "damage is reported, never replaced"
    );

    // The repair the message names works.
    remove(&store, &scope(), "shared", &HashSet::new()).unwrap();
    let repaired = pull(&store, &scope(), "shared", &url_of(&sealed), no_build).unwrap();
    assert_eq!(repaired.pack, pulled.pack);
    assert_eq!(
        sync(&store, &scope(), None, no_build).unwrap().outcomes[0].status,
        SyncStatus::AtPin
    );
}

#[test]
fn sync_fetches_a_pack_that_is_missing_or_damaged_as_a_file() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let pulled = pull(&store, &scope(), "shared", &url_of(&remote), no_build).unwrap();
    let path = pack_path(&store, pulled.pack);
    let good = fs::read(&path).unwrap();
    let listed = import_of(&store, "shared");

    // Missing. A session that had it excluded sees it back on its next call.
    fs::remove_file(&path).unwrap();
    let mut engine = with_mock(&store);
    assert_eq!(names(&status_of(&mut engine)), ["local"]);
    let report = sync(&store, &scope(), None, build).unwrap();
    assert_eq!(report.outcomes.len(), 1);
    assert_eq!(report.outcomes[0].status, SyncStatus::Pulled);
    assert!(
        report.outcomes[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("restored")),
        "{report:?}"
    );
    assert!(report.index.is_some(), "what sync fetched, it built");
    assert_eq!(fs::read(&path).unwrap(), good);
    assert_eq!(
        import_of(&store, "shared"),
        listed,
        "the manifest already said what it is"
    );
    assert!(engine.refresh().unwrap(), "the generation moved");
    assert_eq!(names(&status_of(&mut engine)), ["local", "remote-rules"]);

    // Damaged as a file: its table no longer vouches for it.
    let mut broken = good.clone();
    broken[30] ^= 1;
    fs::write(&path, &broken).unwrap();
    let report = sync(&store, &scope(), None, build).unwrap();
    assert_eq!(report.outcomes[0].status, SyncStatus::Pulled);
    assert_eq!(
        fs::read(&path).unwrap(),
        good,
        "replaced by the fetched bundle"
    );

    assert_eq!(
        sync(&store, &scope(), None, no_build).unwrap().outcomes[0].status,
        SyncStatus::AtPin
    );
}

#[test]
fn sync_fails_loudly_when_a_pin_cannot_be_reproduced() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    pull(&store, &scope(), "shared", &url_of(&remote), no_build).unwrap();
    orphan_history(remote.path());
    let listed = import_of(&store, "shared");
    fs::remove_file(&packs(&store)[0]).unwrap();

    let report = sync(&store, &scope(), None, no_build).unwrap();

    assert_eq!(report.outcomes.len(), 1);
    assert_eq!(report.outcomes[0].status, SyncStatus::Failed);
    assert!(
        report.outcomes[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("force-pushed")),
        "{report:?}"
    );
    assert_eq!(import_of(&store, "shared"), listed, "the pin stays");
    assert!(packs(&store).is_empty(), "a failed fetch stores nothing");

    // A carried pin for a remote that is not there is the same failure, and
    // leaves the scope as it was.
    let mut lock = Lockfile::empty();
    lock.upsert(
        "ghost",
        LockEntry::from(&Pin {
            url: scratch.0.join("nowhere").to_str().unwrap().to_string(),
            reference: "main".to_string(),
            commit: "0".repeat(40),
            integrity: Integrity::Verified,
        }),
    );
    let carried = scratch.0.join("carried");
    lock.save(&carried).unwrap();
    let report = sync(&store, &scope(), Some(&Lockfile::path(&carried)), no_build).unwrap();
    assert_eq!(report.outcomes.len(), 2);
    assert_eq!(
        report
            .outcomes
            .iter()
            .map(|outcome| outcome.status)
            .collect::<Vec<_>>(),
        [SyncStatus::Failed, SyncStatus::Failed]
    );
    assert_eq!(report.adopted, 0);
    assert_eq!(store.snapshot(SLUG).unwrap().project.imports.len(), 1);
}

#[test]
fn sync_and_an_up_to_date_update_write_the_lockfile_back_from_the_manifest() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let pulled = pull(&store, &scope(), "shared", &url_of(&remote), no_build).unwrap();
    let dir = store.project_dir(SLUG).unwrap();
    let expected = LockEntry::from(&pulled.pin);

    // A process that died between the manifest and the lockfile leaves the
    // lockfile one change behind.
    let mut lagging = Lockfile::empty();
    lagging.upsert("shared", LockEntry::from(&pinned("beef")));
    lagging.save(&dir).unwrap();
    assert!(
        sync(&store, &scope(), None, no_build)
            .unwrap()
            .lockfile_rewritten
    );
    assert_eq!(project_lockfile(&store).entry("shared"), Some(&expected));

    // An up-to-date update brings it back in line too.
    lagging.save(&dir).unwrap();
    match prepare_update(&store, &scope(), "shared", None).unwrap() {
        PreparedUpdate::UpToDate { .. } => {}
        PreparedUpdate::Ready(_) => panic!("nothing moved upstream"),
    }
    assert_eq!(project_lockfile(&store).entry("shared"), Some(&expected));

    // So does a lockfile that cannot be read at all: the manifest is what counts.
    fs::write(Lockfile::path(&dir), "import {").unwrap();
    assert!(
        sync(&store, &scope(), None, no_build)
            .unwrap()
            .lockfile_rewritten
    );
    assert_eq!(project_lockfile(&store).entry("shared"), Some(&expected));
}

#[test]
fn a_carried_lockfile_with_no_pins_is_an_error() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let carried = scratch.0.join("carried");
    Lockfile::empty().save(&carried).unwrap();

    let err = sync(&store, &scope(), Some(&Lockfile::path(&carried)), no_build).unwrap_err();

    assert!(
        err.to_string().contains("holds no pins; nothing to adopt"),
        "{err:#}"
    );
    let report = sync(&store, &scope(), None, no_build).unwrap();
    assert_eq!(report.outcomes, []);
    assert!(report.index.is_none());
}

// --- Damage ---

#[test]
fn an_import_whose_pack_cannot_be_opened_is_reported_and_the_rest_still_open() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let alpha = book("alpha");
    let beta = book("beta");
    pull(&store, &Scope::Global, "alpha", &url_of(&alpha), no_build).unwrap();
    let beta_pack = pull(&store, &Scope::Global, "beta", &url_of(&beta), no_build)
        .unwrap()
        .pack;
    let whole = store.snapshot(SLUG).unwrap();
    assert_eq!(whole.bundles.len(), 3);
    assert!(whole.damaged.is_empty());
    let path = pack_path(&store, beta_pack);
    let good = fs::read(&path).unwrap();

    // Missing: reported, with the way back.
    fs::remove_file(&path).unwrap();
    let snapshot = store.snapshot(SLUG).unwrap();
    assert_eq!(snapshot.bundles.len(), 2);
    assert_eq!(snapshot.damaged.len(), 1);
    assert_eq!(snapshot.damaged[0].name, "beta");
    assert_eq!(snapshot.damaged[0].origin, Origin::Global);
    assert_eq!(snapshot.damaged[0].pack, beta_pack);
    assert!(matches!(
        snapshot.damaged[0].error,
        StoreError::MissingPack { .. }
    ));
    let mut engine = with_mock(&store);
    let status = status_of(&mut engine);
    assert_eq!(names(&status), ["local", "alpha"]);
    assert_eq!(status.excluded.len(), 1);
    assert_eq!(status.excluded[0].name, "beta");
    assert_eq!(
        status.excluded[0].reason,
        format!("pack `{beta_pack}` is missing from the store; `argosy sync` fetches it again")
    );
    let report = ensure(&mut engine);
    assert_eq!(report.built, ["local", "alpha"], "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    drop(engine);
    fs::write(&path, &good).unwrap();
    assert_eq!(store.snapshot(SLUG).unwrap().bundles.len(), 3);

    // Damaged as a file: the same report.
    let mut broken = good.clone();
    broken[30] ^= 1;
    fs::write(&path, &broken).unwrap();
    let snapshot = store.snapshot(SLUG).unwrap();
    assert_eq!(snapshot.damaged.len(), 1);
    assert!(matches!(
        snapshot.damaged[0].error,
        StoreError::Corrupt { .. }
    ));
    let status = status_of(&mut with_mock(&store));
    assert!(
        status.excluded[0].reason.contains("fetches it again"),
        "{}",
        status.excluded[0].reason
    );

    // A newer format is reported and left for the argosy that can read it.
    let mut newer = good.clone();
    newer[8..12].copy_from_slice(&2u32.to_le_bytes());
    fs::write(&path, &newer).unwrap();
    let status = status_of(&mut with_mock(&store));
    assert!(status.excluded[0].reason.contains("upgrade argosy"));
    assert!(!status.excluded[0].reason.contains("sync"));
    assert_eq!(fs::read(&path).unwrap(), newer, "never replaced");
    // A pull refuses it before cloning anything.
    let before = scratch_entries(&store);
    let err = pull(&store, &Scope::Global, "beta", &url_of(&beta), no_build).unwrap_err();
    assert!(err.to_string().contains("upgrade argosy"), "{err:#}");
    assert_eq!(scratch_entries(&store), before);
    fs::write(&path, &good).unwrap();
    assert_eq!(
        status_of(&mut with_mock(&store)).excluded,
        Vec::<Excluded>::new()
    );

    // The local bundle is the one a project cannot work without: damage
    // there is an error, not an exclusion.
    let local = store
        .project_dir(SLUG)
        .unwrap()
        .join("packs")
        .join(format!("{}.pack", whole.project.local.unwrap().pack));
    fs::remove_file(&local).unwrap();
    assert!(matches!(
        store.snapshot(SLUG),
        Err(StoreError::MissingPack { .. })
    ));
}

#[test]
fn a_tampered_import_is_excluded_where_a_segment_was_built_for_it() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    let pulled = pull(&store, &scope(), "shared", &url_of(&remote), build).unwrap();
    let mut engine = with_mock(&store);
    assert!(
        search(&mut engine, "deploy service")
            .iter()
            .any(|hit| hit.concept.argosy == "remote-rules")
    );

    // A stray bit in the skill file, under the segment built for the sound
    // pack. Without the check at load, the first hit on that file would fail
    // the whole search.
    damage(&store, pulled.pack, b"old line");
    let mut engine = with_mock(&store);
    let status = status_of(&mut engine);
    assert_eq!(names(&status), ["local"]);
    assert_eq!(status.excluded.len(), 1);
    assert_eq!(status.excluded[0].name, "shared");
    assert!(
        status.excluded[0].reason.contains("skill/one.md"),
        "{}",
        status.excluded[0].reason
    );
    let report = ensure(&mut engine);
    assert_eq!((report.built.len(), report.unchanged), (0, 1), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    let hits = search(&mut engine, "deploy service");
    assert!(!hits.is_empty(), "the rest of the project still answers");
    assert!(hits.iter().all(|hit| hit.concept.argosy == "local"));
    drop(engine);

    // Repair is remove and pull again, after which the project is whole.
    remove(&store, &scope(), "shared", &HashSet::new()).unwrap();
    pull(&store, &scope(), "shared", &url_of(&remote), build).unwrap();
    assert_eq!(
        names(&status_of(&mut with_mock(&store))),
        ["local", "remote-rules"]
    );
}

// --- Scratch ---

/// Sets a directory's modification time, to age a killed process's leftover.
fn age_dir(dir: &Path, ago: Duration) {
    #[cfg(unix)]
    let file = fs::File::open(dir).unwrap();
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt as _;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(BACKUP_SEMANTICS)
            .open(dir)
            .unwrap()
    };
    file.set_modified(SystemTime::now() - ago).unwrap();
}

#[test]
fn scratch_a_killed_pull_left_goes_at_the_next_one() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let dir = store.root.join("scratch");
    fs::create_dir_all(&dir).unwrap();
    let stale = dir.join("1-0");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join("clone"), "").unwrap();
    age_dir(&stale, Duration::from_secs(2 * 86_400));
    let fresh = dir.join("2-0");
    fs::create_dir(&fresh).unwrap();

    pull(
        &store,
        &scope(),
        "shared",
        &url_of(&book("remote-rules")),
        no_build,
    )
    .unwrap();

    assert!(!stale.exists(), "a day-old leftover goes");
    assert!(
        fresh.exists(),
        "a recent one is somebody's work in progress"
    );
}

// --- Locks ---

#[test]
fn a_pull_waits_for_the_shared_lock_and_for_its_projects() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let remote = book("remote-rules");

    // A project import takes the shared lock first.
    let held = store.lock_shared().unwrap();
    let (done, finished) = mpsc::channel();
    let (worker, url) = (store.clone(), url_of(&remote));
    thread::spawn(move || {
        let _ = done.send(pull(&worker, &scope(), "shared", &url, no_build).map(|p| p.pack));
    });
    assert!(
        finished.recv_timeout(Duration::from_millis(300)).is_err(),
        "a project pull did not wait for the shared lock"
    );
    drop(held);
    finished
        .recv_timeout(Duration::from_secs(60))
        .unwrap()
        .unwrap();

    // Then its project's, so no writer is mid-commit.
    let (project, _dir) = store.lock_project(SLUG).unwrap();
    let (done, finished) = mpsc::channel();
    let (worker, url) = (store.clone(), url_of(&remote));
    thread::spawn(move || {
        let _ = done.send(pull(&worker, &scope(), "second", &url, no_build).map(|p| p.pack));
    });
    assert!(
        finished.recv_timeout(Duration::from_millis(300)).is_err(),
        "a project pull did not wait for the project's lock"
    );
    drop(project);
    finished
        .recv_timeout(Duration::from_secs(60))
        .unwrap()
        .unwrap();

    // A global pull takes the shared lock alone: it goes through while a
    // project is locked.
    let (_project, _dir) = store.lock_project(SLUG).unwrap();
    pull(&store, &Scope::Global, "shared", &url_of(&remote), no_build).unwrap();
}

// --- Kills ---

/// The two versions the killed processes move a pin between.
struct Two {
    /// The remote, kept alive for the children.
    _remote: TempDir,
    commits: [String; 2],
    files: [Vec<PackFile>; 2],
    ids: [Digest; 2],
}

impl Two {
    /// A store holding `repo` as the project's import `shared` at its first
    /// commit; a second commit makes the other version, and `main` stays on
    /// it. The child processes find the repo's path in `remote-path`.
    fn setup() -> (Scratch, Self) {
        let (scratch, _local) = project();
        let store = scratch.store();
        let remote = book("remote-rules");
        pull(&store, &scope(), "shared", &url_of(&remote), build).unwrap();
        let first_files = pack_files(remote.path()).unwrap();
        let first = head(remote.path());
        fs::write(remote.path().join("skill/one.md"), "new line\n").unwrap();
        commit_all(remote.path(), "two");
        let files = [first_files, pack_files(remote.path()).unwrap()];
        let ids_dir = scratch.0.join("ids");
        fs::create_dir_all(&ids_dir).unwrap();
        let ids = [
            Pack::write(&ids_dir, files[0].clone()).unwrap(),
            Pack::write(&ids_dir, files[1].clone()).unwrap(),
        ];
        fs::write(scratch.0.join("remote-path"), url_of(&remote)).unwrap();
        let commits = [first, head(remote.path())];
        let two = Self {
            _remote: remote,
            commits,
            files,
            ids,
        };
        for (name, commit) in ["a", "b"].iter().zip(&two.commits) {
            fs::write(scratch.0.join(name), commit).unwrap();
        }
        (scratch, two)
    }

    fn side_of(&self, commit: &str) -> usize {
        match self.commits.iter().position(|known| known == commit) {
            Some(side) => side,
            None => panic!("a commit there never was: {commit}"),
        }
    }

    /// What any reader must see: the pin names one of the two commits, the
    /// pack it names is that commit's bundle and whole, the rest of the
    /// project opens, and the lockfile is whole. Says which version the pin
    /// names; `None` while another process has the pack away to restore it.
    fn check(&self, store: &Store) -> Option<String> {
        let snapshot = store.snapshot(SLUG).unwrap();
        let import = snapshot.project.imports["shared"].clone();
        let side = self.side_of(&import.pin.commit);
        assert_eq!(import.pack, self.ids[side], "the pin and the pack disagree");
        assert!(snapshot.project.local.is_some());
        assert!(
            snapshot
                .bundles
                .iter()
                .any(|bundle| bundle.origin == Origin::Local),
            "the rest of the project still opens"
        );
        let lock = project_lockfile(store);
        if let Some(entry) = lock.entry("shared") {
            assert!(self.commits.contains(&entry.commit), "{entry:?}");
        }
        match Pack::open(&store.shared().join("packs"), import.pack) {
            Ok(pack) => {
                pack.verify().unwrap();
                assert_eq!(pack.read_all().unwrap(), self.files[side]);
                Some(import.pin.commit.clone())
            }
            // The snapshot read the manifest, then another process took the
            // pack away to restore it. On Windows the name lingers delete
            // pending while the snapshot still holds it, and opening it is
            // refused rather than reported absent.
            Err(StoreError::MissingPack { .. } | StoreError::Io { .. }) => None,
            Err(error) => panic!("{error}"),
        }
    }
}

/// The test binary running `test` with `env`, in `cwd`.
fn child_command(test: &str, env: &[(&str, String)], cwd: &Path) -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--exact", test, "--ignored", "--nocapture"])
        .current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

/// The root the kill tests' children work under, as an env pair.
fn root_env(scratch: &Scratch, key: &'static str) -> (&'static str, String) {
    (key, scratch.0.to_str().unwrap().to_string())
}

/// The process [`a_kill_at_every_step_leaves_the_old_version_or_the_new_one`]
/// and [`kills_during_updates_leave_the_old_version_or_the_new_one`] start.
/// It moves the pin to the other version. With `ARGOSY_KILL_AFTER` it does so
/// once, failing loudly on anything unexpected; until then it goes back and
/// forth, and the races it loses with other children are outcomes, not
/// failures.
#[test]
#[ignore = "helper process for the kill tests"]
fn update_child() {
    let Ok(root) = env::var("ARGOSY_UPDATE_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let store = Store::open(root.join("store")).unwrap();
    let repo = fs::read_to_string(root.join("remote-path")).unwrap();
    let (a, b) = (
        fs::read_to_string(root.join("a")).unwrap(),
        fs::read_to_string(root.join("b")).unwrap(),
    );
    let once = env::var("ARGOSY_KILL_AFTER").is_ok();
    // Races with another child that moved the pin first, or that has the
    // pack away to restore it.
    let lost_race = |error: &Error| {
        let text = error.to_string();
        text.contains("changed while it was being") || text.contains("cannot be read")
    };
    loop {
        let current = import_of(&store, "shared").pin.commit;
        git(
            Path::new(&repo),
            &[
                "update-ref",
                "refs/heads/main",
                if current == a { &b } else { &a },
            ],
        );
        let prepared = match prepare_update(&store, &scope(), "shared", None) {
            Ok(PreparedUpdate::Ready(update)) => Some(update),
            Ok(PreparedUpdate::UpToDate { .. }) => None,
            Err(error) if !once && lost_race(&error) => None,
            Err(error) => panic!("{error:#}"),
        };
        if let Some(update) = prepared {
            match update.apply(build) {
                Ok(_) => {}
                Err(error) if !once && lost_race(&error) => {}
                Err(error) => panic!("{error:#}"),
            }
        }
        if once {
            return;
        }
    }
}

/// The process [`kills_during_updates_leave_the_old_version_or_the_new_one`]
/// starts: a sync that keeps finding the pack gone, as a partial copy or a
/// damaged disk leaves it, and fetching it again.
#[test]
#[ignore = "helper process for the kill tests"]
fn sync_child() {
    let Ok(root) = env::var("ARGOSY_SYNC_ROOT") else {
        return;
    };
    let store = Store::open(Path::new(&root).join("store")).unwrap();
    loop {
        thread::sleep(Duration::from_millis(40));
        let _ = fs::remove_file(pack_path(&store, import_of(&store, "shared").pack));
        let _ = sync(&store, &scope(), None, build);
    }
}

#[test]
fn a_kill_at_every_step_leaves_the_old_version_or_the_new_one() {
    let (scratch, versions) = Two::setup();
    let store = scratch.store();

    for step in [
        "before-verify",
        "before-pack",
        "before-commit",
        "before-lockfile",
        "before-index",
    ] {
        let from = versions.check(&store).unwrap();
        let output = child_command(
            "store::tests::imports::update_child",
            &[
                root_env(&scratch, "ARGOSY_UPDATE_ROOT"),
                ("ARGOSY_KILL_AFTER", step.to_string()),
            ],
            &scratch.0,
        )
        .stdout(Stdio::null())
        .output()
        .unwrap();
        assert!(!output.status.success(), "{step}: the child ran through");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reached = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("argosy: before "))
            .next_back();
        assert_eq!(reached, Some(step), "{step}:\n{stderr}");

        // Wherever it stopped, the store holds the old version or the new.
        versions.check(&store);
        // And it goes on from there: the next commands find it sound, and
        // the move completes.
        let report = sync(&store, &scope(), None, no_build).unwrap();
        assert_eq!(report.outcomes.len(), 1);
        assert!(
            matches!(
                report.outcomes[0].status,
                SyncStatus::AtPin | SyncStatus::Pulled
            ),
            "{step}: {report:?}"
        );
        assert_eq!(report.lockfile_rewritten, step == "before-lockfile");
        match prepare_update(&store, &scope(), "shared", None).unwrap() {
            PreparedUpdate::Ready(update) => {
                update.apply(no_build).unwrap();
            }
            PreparedUpdate::UpToDate { .. } => {}
        }
        let to = versions.check(&store).unwrap();
        assert_ne!(to, from, "{step}: the move completes");
    }
}

/// Updaters and a sync are killed at random while this process reads. Every
/// read must see one version or the other, never a mix, and the store must
/// end sound.
///
/// `ARGOSY_UPDATE_KILL_SECONDS` lengthens the run.
#[test]
fn kills_during_updates_leave_the_old_version_or_the_new_one() {
    let (scratch, versions) = Two::setup();
    let store = scratch.store();
    let seconds = env::var("ARGOSY_UPDATE_KILL_SECONDS").map_or(4, |s| s.parse().unwrap());
    let roles = [
        ("store::tests::imports::update_child", "ARGOSY_UPDATE_ROOT"),
        ("store::tests::imports::update_child", "ARGOSY_UPDATE_ROOT"),
        ("store::tests::imports::sync_child", "ARGOSY_SYNC_ROOT"),
    ];
    let start = |role: &(&'static str, &'static str)| -> Child {
        child_command(role.0, &[root_env(&scratch, role.1)], &scratch.0)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut children: Vec<Child> = roles.iter().map(start).collect();

    let deadline = Instant::now() + Duration::from_secs(seconds);
    thread::scope(|scope| {
        scope.spawn(|| {
            let (mut reads, mut seen) = (0u64, [0usize; 2]);
            while Instant::now() < deadline {
                if let Some(at) = versions.check(&store) {
                    seen[versions.side_of(&at)] += 1;
                }
                reads += 1;
            }
            eprintln!("{reads} reads, versions seen {seen:?}");
            assert!(reads > 0);
        });

        let mut died_alone = None;
        let (mut random, mut kills) = (0x2545_F491_4F6C_DD1D_u64, 0);
        while Instant::now() < deadline {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            thread::sleep(Duration::from_millis(15 + random % 100));
            let victim = (random >> 32) as usize % children.len();
            if let Some(status) = children[victim].try_wait().unwrap() {
                died_alone = Some((roles[victim].0, status));
                break;
            }
            children[victim].kill().unwrap();
            children[victim].wait().unwrap();
            children[victim] = start(&roles[victim]);
            kills += 1;
        }
        for child in &mut children {
            let _ = child.kill();
            child.wait().unwrap();
        }
        assert_eq!(died_alone, None, "a process failed without being killed");
        eprintln!("{kills} kills");
    });

    // The store ends where the last command left it: sound, and one command
    // away from whole if a killed sync had the pack away.
    versions.check(&store);
    let report = sync(&store, &scope(), None, build).unwrap();
    assert!(
        matches!(
            report.outcomes[0].status,
            SyncStatus::AtPin | SyncStatus::Pulled
        ),
        "{report:?}"
    );
    versions.check(&store).unwrap();
    match prepare_update(&store, &scope(), "shared", None).unwrap() {
        PreparedUpdate::Ready(update) => {
            update.apply(build).unwrap();
        }
        PreparedUpdate::UpToDate { .. } => {}
    }
    versions.check(&store).unwrap();
}

/// The process [`two_processes_pulling_one_name_store_it_once`] starts.
#[test]
#[ignore = "helper process for two_processes_pulling_one_name_store_it_once"]
fn pull_child() {
    let Ok(root) = env::var("ARGOSY_PULL_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let store = Store::open(root.join("store")).unwrap();
    let url = fs::read_to_string(root.join("url")).unwrap();
    let outcome = match pull(&store, &scope(), "shared", &url, build) {
        Ok(pulled) => format!("ok {:?}", pulled.change),
        Err(error) => format!("err {error}"),
    };
    fs::write(
        root.join(format!("outcome-{}", std::process::id())),
        outcome,
    )
    .unwrap();
}

#[test]
fn two_processes_pulling_one_name_store_it_once() {
    let (scratch, _local) = project();
    let store = scratch.store();
    let remote = book("remote-rules");
    fs::write(scratch.0.join("url"), url_of(&remote)).unwrap();
    let env = [root_env(&scratch, "ARGOSY_PULL_ROOT")];
    let children: Vec<Child> = (0..2)
        .map(|_| {
            child_command("store::tests::imports::pull_child", &env, &scratch.0)
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success(), "a pulling process failed");
    }

    // Both succeed, the second finding the first's work; or the second,
    // arriving late, is refused as a pull over an existing import. Never a
    // torn or doubled store.
    let outcomes: Vec<String> = fs::read_dir(&scratch.0)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("outcome-"))
        .map(|entry| fs::read_to_string(entry.path()).unwrap())
        .collect();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert_eq!(
        outcomes.iter().filter(|o| *o == "ok Added").count(),
        1,
        "{outcomes:?}"
    );
    assert!(
        outcomes.iter().all(|o| {
            o == "ok Added"
                || o == "ok Unchanged"
                || (o.starts_with("err") && o.contains("already exists"))
        }),
        "{outcomes:?}"
    );
    assert_eq!(packs(&store).len(), 1);
    assert_eq!(
        project_lockfile(&store).entry("shared"),
        Some(&LockEntry::from(&import_of(&store, "shared").pin))
    );
    assert_eq!(scratch_entries(&store), Vec::<String>::new());
}
