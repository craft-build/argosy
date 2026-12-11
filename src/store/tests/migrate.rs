//! Bringing the old layout over: the plan's scenarios, a byte-identical
//! export, and a kill at every step.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};

use tempfile::TempDir;

use super::engine::ensure;
use super::*;
use crate::bundle::Argosy;
use crate::index::tests::{MockEmbedder, make_argosy, write_file};
use crate::local::StoredArgosy;
use crate::lockfile::{LockEntry, Lockfile};
use crate::package::PackageOptions;
use crate::pull;

const SLUG_NAME: &str = "app";
const MEMORY: &str =
    "---\ntype: Memory\ndescription: Build gotchas.\n---\nCargo needs a lockfile.\n";
const SKILL: &str = "---\ntype: Skill\ndescription: Deploy the service.\n---\nDeploy steps.\n";
const GUIDE: &str = "---\ntype: Note\n---\nGuide.\n";

/// A project whose state is in the layout from before the store: a slot
/// under `<state>/projects/<slug>` holding a `default` directory and
/// checkouts, and nothing in the store.
struct Old {
    _scratch: TempDir,
    /// `<state>`, as `XDG_STATE_HOME/argosy` would be.
    state: PathBuf,
    project: PathBuf,
    slot: PathBuf,
}

impl Old {
    /// The project `name`, its slot recorded, nothing installed.
    fn empty(name: &str) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let state = scratch.path().join("argosy");
        let project = scratch.path().join(name);
        fs::create_dir_all(&project).unwrap();
        let slot = pull::record_project_root_at(&state, &project).unwrap();
        Self {
            _scratch: scratch,
            state,
            project,
            slot,
        }
    }

    /// The project with a local bundle holding `files`.
    fn with_local(name: &str, files: &[(&str, &str)]) -> Self {
        let old = Self::empty(name);
        let bundle = make_argosy(name, files);
        copy_tree(bundle.path(), &old.slot.join(pull::LOCAL_ARGOSY_NAME));
        old
    }

    fn slug(&self) -> String {
        pull::project_slug(&self.project)
    }

    fn store(&self) -> Store {
        Store::at(&self.state).unwrap()
    }

    fn manifest(&self) -> Manifest {
        self.store()
            .manifest(&crate::store::imports::Scope::project(self.slug()))
            .unwrap()
    }

    fn open(&self) -> Project {
        Project::open_at(&self.state, &self.project).unwrap()
    }

    /// The old local bundle directory.
    fn default(&self) -> PathBuf {
        self.slot.join(pull::LOCAL_ARGOSY_NAME)
    }

    /// Where the old local bundle was renamed to, if it was.
    fn aside(&self) -> Option<PathBuf> {
        entries(&self.slot)
            .into_iter()
            .find(|name| name.starts_with("default.pre-store"))
            .map(|name| self.slot.join(name))
    }
}

/// Every entry name directly under `dir`, sorted.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Every file under `dir`, by bundle-relative path: its bytes, and whether
/// it is executable.
fn tree(dir: &Path) -> BTreeMap<String, (Vec<u8>, bool)> {
    fn walk(dir: &Path, rel: &Path, out: &mut BTreeMap<String, (Vec<u8>, bool)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let child = rel.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() == ".git" {
                    continue;
                }
                walk(&path, &child, out);
            } else {
                out.insert(
                    child.to_string_lossy().replace('\\', "/"),
                    (fs::read(&path).unwrap(), executable(&path)),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, Path::new(""), &mut out);
    out
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).unwrap().permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = fs::metadata(entry.path()).unwrap().permissions().mode();
                fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
            }
        }
    }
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

/// A git repo on `main` holding the argosy `name`, hand-rolled: no sidecar.
/// Returns it and its URL.
fn book(name: &str) -> (TempDir, String) {
    let dir = make_argosy(
        name,
        &[("skill/one.md", SKILL), ("document/guide.md", GUIDE)],
    );
    // Keeps every file byte for byte through a clone, whatever the machine's
    // `core.autocrlf` says.
    fs::write(dir.path().join(".gitattributes"), "* -text\n").unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    commit_all(dir.path(), "one");
    let url = dir.path().to_str().unwrap().to_string();
    (dir, url)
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

fn head(dir: &Path) -> String {
    String::from_utf8(git(dir, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_string()
}

/// Clones `url` into `root` as the checkout `name`, as the old `argosy pull`
/// left it: the clone, and the stamp beside it. Returns the commit it sits on.
fn checkout(root: &Path, url: &str, name: &str) -> String {
    fs::create_dir_all(root).unwrap();
    let dest = root.join(name);
    pull::clone_url_to(url, &dest).unwrap();
    stamp(&dest);
    head(&dest)
}

/// Writes the file the old `argosy pull` left beside a checkout it accepted:
/// the SHA-256 of its sidecar, or `absent` when it shipped none.
fn stamp(checkout: &Path) {
    let sidecar = checkout.join(crate::package::INTEGRITY_FILENAME);
    let body = match fs::read(&sidecar) {
        Ok(bytes) => crate::hash::sha256_hex(&bytes),
        Err(_) => "absent".to_string(),
    };
    let name = checkout.file_name().unwrap().to_string_lossy();
    fs::write(
        checkout.with_file_name(format!("{name}.import-integrity")),
        body,
    )
    .unwrap();
}

/// Gives `dir` a sidecar that matches its contents as they are now, as a
/// book re-committed after a tamper would carry.
fn reseal(dir: &Path) {
    let out = tempfile::tempdir().unwrap();
    crate::package::package(
        &Argosy::open(dir).unwrap(),
        out.path(),
        &PackageOptions::default(),
    )
    .unwrap();
    fs::copy(
        out.path().join(crate::package::INTEGRITY_FILENAME),
        dir.join(crate::package::INTEGRITY_FILENAME),
    )
    .unwrap();
}

impl Old {
    fn checkout(&self, url: &str, name: &str) -> String {
        checkout(&self.slot, url, name)
    }
}

/// Adds a pin to the lockfile in `dir`, as the old `argosy pull` left one.
fn pin(dir: &Path, name: &str, entry: LockEntry) {
    let mut lock = Lockfile::load(dir).unwrap_or_else(|_| Lockfile::empty());
    lock.upsert(name, entry);
    lock.save(dir).unwrap();
}

/// A pin for `name` at `commit`, as the old `argosy pull` recorded one.
fn entry(url: &str, commit: &str) -> LockEntry {
    LockEntry {
        url: url.to_string(),
        reference: "main".to_string(),
        commit: commit.to_string(),
        integrity: "no sidecar".to_string(),
    }
}

/// Exports the project's local bundle to a fresh directory and returns the
/// tree it holds.
fn exported(old: &Old, name: &str) -> BTreeMap<String, (Vec<u8>, bool)> {
    let scratch = tempfile::tempdir().unwrap();
    let dest = scratch.path().join("out");
    old.store().export(&old.slug(), name, None, &dest).unwrap();
    tree(&dest)
}

/// A project with a local bundle and one checkout, both still in the old
/// layout: what every kill and race below starts from.
fn loaded() -> (Old, TempDir, String) {
    let old = Old::with_local(
        SLUG_NAME,
        &[
            ("memory/gotchas.md", MEMORY),
            ("skill/deploy.md", SKILL),
            ("document/guide.md", GUIDE),
        ],
    );
    let (repo, url) = book("rules");
    let commit = old.checkout(&url, "rules");
    pin(&old.slot, "rules", entry(&url, &commit));
    (old, repo, url)
}

#[test]
fn an_old_slot_with_nothing_installed_brings_nothing_over() {
    let old = Old::empty("bare");
    let project = old.open();
    assert!(project.migration().is_empty(), "{:?}", project.migration());
    assert_eq!(old.manifest(), Manifest::default());
    assert_eq!(entries(&old.slot), [".project-root"]);
    // Nothing to serve, and the usual instruction.
    let error = StoredArgosy::open(project.store(), project.slug()).unwrap_err();
    assert!(error.to_string().contains("argosy init"), "{error}");
}

#[test]
fn a_local_bundle_is_copied_verified_listed_and_renamed_aside() {
    let old = Old::with_local(
        "notes",
        &[
            ("memory/gotchas.md", MEMORY),
            ("skill/deploy.md", SKILL),
            ("skill/deploy.sh", "#!/bin/sh\necho deploy\n"),
        ],
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(
            old.default().join("skill/deploy.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    // Derived files of the old layout are not bundle content.
    fs::create_dir_all(old.default().join(".argosy")).unwrap();
    fs::write(old.default().join(".argosy/index.db"), "sqlite").unwrap();
    let on_disk = tree(&old.default());
    // What the bundle holds: the derived cache is not bundle content.
    let original: BTreeMap<String, (Vec<u8>, bool)> = on_disk
        .iter()
        .filter(|(path, _)| !path.starts_with(".argosy/"))
        .map(|(path, file)| (path.clone(), file.clone()))
        .collect();

    let project = old.open();
    let migration = project.migration();
    assert_eq!(migration.imports, Vec::<String>::new());
    assert_eq!(migration.warnings, Vec::<String>::new());
    let aside = migration.local.clone().expect("the directory was renamed");
    assert_eq!(aside, OldLocal::Adopted(old.slot.join("default.pre-store")));
    let aside = aside.path().to_path_buf();
    assert!(!old.default().exists());

    // The store holds exactly the files that were there, and the directory
    // keeps them too: nothing was deleted in this release.
    assert_eq!(exported(&old, "notes"), original);
    // The directory keeps everything, the old cache included.
    assert_eq!(tree(&aside), on_disk);
    let stored = StoredArgosy::open(project.store(), project.slug()).unwrap();
    assert_eq!(stored.name().unwrap(), "notes");

    // Opening again finds nothing left to do.
    assert!(old.open().migration().is_empty());
}

#[test]
fn checkouts_are_stored_with_their_pins_and_the_lockfile_follows_the_manifest() {
    let old = Old::with_local(SLUG_NAME, &[("memory/gotchas.md", MEMORY)]);
    let (repo, url) = book("rules");
    let first = old.checkout(&url, "rules");
    // A checkout the old lockfile has no entry for: pinned from its own git.
    old.checkout(&url, "again");
    pin(&old.slot, "rules", entry(&url, &first));
    drop(repo);

    let project = old.open();
    let mut migrated = project.migration().imports.clone();
    migrated.sort();
    assert_eq!(migrated, ["again", "rules"]);
    let manifest = old.manifest();
    let rules = &manifest.imports["rules"];
    assert_eq!(rules.pin.commit, first);
    assert_eq!(rules.pin.url, url);
    assert_eq!(rules.pin.reference, "main");
    assert_eq!(rules.pin.integrity, Integrity::NoSidecar);
    // The same content is one pack, whoever pulled it.
    let again = &manifest.imports["again"];
    assert_eq!(again.pack, rules.pack);
    assert_eq!(again.pin.commit, first);
    // The old checkouts stay where they are.
    assert!(old.slot.join("rules/argosy.md").is_file());
    assert!(old.slot.join("again/argosy.md").is_file());
    // `argosy.lock` in the store says what the manifest says.
    let scope = crate::store::imports::Scope::project(old.slug());
    let written = Lockfile::load(&old.store().scope_dir(&scope).unwrap()).unwrap();
    assert_eq!(written.entries().len(), 2);
    assert_eq!(written.entry("rules").unwrap().commit, first);
    assert!(old.open().migration().is_empty());
}

#[test]
fn a_damaged_checkout_is_reported_and_left_where_it_is() {
    let old = Old::with_local(SLUG_NAME, &[("memory/gotchas.md", MEMORY)]);
    let (sound, url) = book("rules");
    let commit = old.checkout(&url, "rules");
    pin(&old.slot, "rules", entry(&url, &commit));
    // A packaged book carries a sidecar; a file changed behind it is the
    // tampering a pull refuses.
    let source = make_argosy("sealed", &[("skill/one.md", SKILL)]);
    let sealed = tempfile::tempdir().unwrap();
    crate::package::package(
        &Argosy::open(source.path()).unwrap(),
        sealed.path(),
        &PackageOptions::default(),
    )
    .unwrap();
    git(sealed.path(), &["init", "--quiet", "-b", "main"]);
    commit_all(sealed.path(), "one");
    let sealed_url = sealed.path().to_str().unwrap().to_string();
    let sealed_commit = old.checkout(&sealed_url, "sealed");
    pin(&old.slot, "sealed", entry(&sealed_url, &sealed_commit));
    fs::write(old.slot.join("sealed/skill/one.md"), "Injected.\n").unwrap();
    drop(sound);

    let project = old.open();
    let migration = project.migration();
    assert_eq!(migration.imports, ["rules"]);
    let warning = migration
        .warnings
        .iter()
        .find(|warning| warning.contains("`sealed`"))
        .expect("the damaged checkout is named");
    assert!(warning.contains("integrity"), "{warning}");
    assert!(warning.contains("left where it is"), "{warning}");
    assert!(!old.manifest().imports.contains_key("sealed"));
    assert!(old.slot.join("sealed/argosy.md").is_file());
    // Reported again on the next open: nothing resolved it.
    assert!(old.open().migration().warnings.len() == 1);
}

/// A checkout from before the store is judged by the stamp the old `argosy
/// pull` left beside it, not by its sidecar alone: a sidecar rewritten to
/// match tampered content, one that appeared on a book pulled without one,
/// and one that went missing all leave their checkout where it is.
#[test]
fn a_checkout_changed_since_its_pull_is_reported_and_left_where_it_is() {
    let old = Old::with_local(SLUG_NAME, &[("memory/gotchas.md", MEMORY)]);
    let (_sound, url) = book("rules");
    let commit = old.checkout(&url, "rules"); // stamped `absent`
    pin(&old.slot, "rules", entry(&url, &commit));
    let source = make_argosy("sealed", &[("skill/one.md", SKILL)]);
    let sealed = tempfile::tempdir().unwrap();
    crate::package::package(
        &Argosy::open(source.path()).unwrap(),
        sealed.path(),
        &PackageOptions::default(),
    )
    .unwrap();
    git(sealed.path(), &["init", "--quiet", "-b", "main"]);
    commit_all(sealed.path(), "one");
    let sealed_url = sealed.path().to_str().unwrap().to_string();
    let sealed_commit = old.checkout(&sealed_url, "rewritten");
    pin(&old.slot, "rewritten", entry(&sealed_url, &sealed_commit));
    let stripped_commit = old.checkout(&sealed_url, "stripped");
    pin(&old.slot, "stripped", entry(&sealed_url, &stripped_commit));
    // Pulled without a sidecar, from the hand-rolled book.
    let bare_commit = old.checkout(&url, "bare");
    pin(&old.slot, "bare", entry(&url, &bare_commit));
    let sidecar = fs::read(old.slot.join("rewritten/argosy-integrity.txt")).unwrap();

    // Self-consistent, but not what was pulled.
    fs::write(old.slot.join("rewritten/skill/one.md"), "Injected.\n").unwrap();
    reseal(&old.slot.join("rewritten"));
    // Pulled without one; one is here now.
    fs::write(old.slot.join("bare/argosy-integrity.txt"), &sidecar).unwrap();
    // Pulled with one; it is gone now.
    fs::remove_file(old.slot.join("stripped/argosy-integrity.txt")).unwrap();

    let project = old.open();
    let migration = project.migration();
    assert_eq!(migration.imports, ["rules"]);
    for (name, why) in [
        ("rewritten", "changed since it was pulled"),
        ("bare", "appeared after it was pulled"),
        ("stripped", "is missing, though it was verified"),
    ] {
        let warning = migration
            .warnings
            .iter()
            .find(|warning| warning.contains(&format!("`{name}`")))
            .unwrap_or_else(|| panic!("`{name}` is not reported: {:?}", migration.warnings));
        assert!(warning.contains(why), "`{name}`: {warning}");
        assert!(warning.contains("left where it is"), "`{name}`: {warning}");
        assert!(!old.manifest().imports.contains_key(name));
        assert!(old.slot.join(name).join("argosy.md").is_file());
    }
    // Only the sound one is listed, by the manifest and by the lockfile.
    let names: Vec<String> = old.manifest().imports.keys().cloned().collect();
    assert_eq!(names, ["rules"]);
}

#[test]
fn a_checkout_that_drifted_from_its_pin_is_stored_as_it_is_and_reported() {
    let old = Old::with_local(SLUG_NAME, &[("memory/gotchas.md", MEMORY)]);
    let (repo, url) = book("rules");
    let pinned = old.checkout(&url, "rules");
    // The pin says a commit the checkout never moved to.
    fs::write(repo.path().join("skill/one.md"), "new line\n").unwrap();
    commit_all(repo.path(), "two");
    let ahead = head(repo.path());
    pin(&old.slot, "rules", entry(&url, &ahead));

    let project = old.open();
    let migration = project.migration();
    assert_eq!(migration.imports, ["rules"]);
    let warning = &migration.warnings[0];
    assert!(
        warning.contains(&pinned) && warning.contains(&ahead),
        "{warning}"
    );
    assert_eq!(old.manifest().imports["rules"].pin.commit, ahead);
    // The stored content is what was on disk.
    let pack = old.manifest().imports["rules"].pack;
    let stored = Pack::open(&old.store().shared().join("packs"), pack).unwrap();
    assert_eq!(stored.read("skill/one.md").unwrap(), SKILL.as_bytes());
}

#[test]
fn global_checkouts_migrate_once_and_stay_where_they_are() {
    let old = Old::with_local(SLUG_NAME, &[("memory/gotchas.md", MEMORY)]);
    let (repo, url) = book("shared");
    let global = old.state.join("global");
    let commit = checkout(&global, &url, "shared");
    pin(&global, "shared", entry(&url, &commit));
    drop(repo);

    let project = old.open();
    assert_eq!(project.migration().globals, ["shared"]);
    let global = old
        .store()
        .manifest(&crate::store::imports::Scope::Global)
        .unwrap();
    assert_eq!(global.imports["shared"].pin.commit, commit);
    assert!(old.state.join("global/shared/argosy.md").is_file());
    let written = Lockfile::load(&old.store().global_dir()).unwrap();
    assert_eq!(written.entry("shared").unwrap().commit, commit);
    assert!(old.open().migration().is_empty());
}

#[test]
fn a_default_an_older_argosy_wrote_again_is_merged_or_reported() {
    let old = Old::with_local(
        SLUG_NAME,
        &[
            ("memory/a.md", MEMORY),
            (
                "memory/c.md",
                "---\ntype: Memory\ndescription: C.\n---\nC.\n",
            ),
        ],
    );
    old.open();
    // An older argosy, still running, writes into `default/` again.
    let again = make_argosy(
        SLUG_NAME,
        &[
            (
                "memory/a.md",
                "---\ntype: Memory\ndescription: Changed.\n---\nChanged.\n",
            ),
            (
                "memory/b.md",
                "---\ntype: Memory\ndescription: B.\n---\nB.\n",
            ),
            (
                "memory/c.md",
                "---\ntype: Memory\ndescription: C.\n---\nC.\n",
            ),
        ],
    );
    copy_tree(again.path(), &old.default());

    let project = old.open();
    let warnings = &project.migration().warnings;
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("memory/a.md") && w.contains("differs")),
        "{warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("1 file(s)") && w.contains("taken in")),
        "{warnings:?}"
    );
    assert!(project.migration().local.is_none());
    let stored = StoredArgosy::open(project.store(), project.slug()).unwrap();
    assert_eq!(
        stored.read("memory/a.md").unwrap(),
        Some(MEMORY.as_bytes().to_vec())
    );
    assert!(stored.read("memory/b.md").unwrap().is_some());
    // `default` and the first renamed copy are both still there.
    assert!(old.default().is_dir());
    assert!(old.aside().is_some());

    // The next open has nothing left to take, and the difference is still
    // reported: a person has to decide it.
    let next = old.open();
    assert!(
        next.migration()
            .warnings
            .iter()
            .any(|w| w.contains("memory/a.md") && w.contains("differs")),
        "{:?}",
        next.migration()
    );
    assert!(
        !next
            .migration()
            .warnings
            .iter()
            .any(|w| w.contains("taken in")),
        "{:?}",
        next.migration()
    );
    assert!(next.migration().local.is_none());

    // Told to take the directory's version, the two agree again. The
    // directory is still never moved: a finished move leaves its mark, and
    // an older argosy may write there again.
    StoredArgosy::open(project.store(), project.slug())
        .unwrap()
        .import(old.default(), true)
        .unwrap();
    let next = old.open();
    assert!(next.migration().local.is_none());
    assert!(old.default().is_dir());
    assert_eq!(old.aside(), Some(old.slot.join("default.pre-store")));
    assert!(
        next.migration()
            .notes
            .iter()
            .any(|note| note.contains("holds nothing the store lacks")),
        "{:?}",
        next.migration()
    );
    // The next file it writes is taken in like the first.
    write_file(
        &old.default(),
        "memory/later.md",
        "---\ntype: Memory\ndescription: L.\n---\nL.\n",
    );
    let next = old.open();
    assert!(
        next.migration()
            .warnings
            .iter()
            .any(|w| w.contains("1 file(s)") && w.contains("taken in")),
        "{:?}",
        next.migration()
    );
    assert!(old.default().is_dir());
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_read_stops_before_anything_is_listed() {
    use std::os::unix::fs::PermissionsExt as _;
    let old = Old::with_local(SLUG_NAME, &[("memory/gotchas.md", MEMORY)]);
    let (repo, url) = book("rules");
    let commit = old.checkout(&url, "rules");
    pin(&old.slot, "rules", entry(&url, &commit));
    drop(repo);
    fs::set_permissions(
        old.default().join("memory"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();

    let error = Project::open_at(&old.state, &old.project).unwrap_err();
    fs::set_permissions(
        old.default().join("memory"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert!(error.to_string().contains("could not be copied"), "{error}");
    assert!(error.to_string().contains("nothing was changed"), "{error}");
    // The old layout is all there is.
    assert_eq!(old.manifest(), Manifest::default());
    assert!(old.default().join("memory/gotchas.md").is_file());
    assert!(old.aside().is_none());
    // Fixed, it goes on from there.
    let project = old.open();
    assert!(project.migration().local.is_some());
    assert_eq!(project.migration().imports, ["rules"]);
}

// --- Two processes, and a kill at every step ---

/// The process the race and kill tests start: opens the project once.
#[test]
#[ignore = "helper process for the migration tests"]
fn migrate_child() {
    let Ok(state) = env::var("ARGOSY_MIGRATE_STATE") else {
        return;
    };
    let project = PathBuf::from(env::var("ARGOSY_MIGRATE_PROJECT").unwrap());
    Project::open_at(Path::new(&state), &project).unwrap();
}

fn child(old: &Old, env: &[(&str, String)]) -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "store::tests::migrate::migrate_child",
            "--ignored",
            "--nocapture",
        ])
        .env("ARGOSY_MIGRATE_STATE", &old.state)
        .env("ARGOSY_MIGRATE_PROJECT", &old.project)
        .current_dir(&old.project);
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

/// What must hold wherever a migration stopped: the manifest is empty or
/// names the local bundle and every sound checkout together (one commit),
/// and a renamed copy never replaces a `default` that is still in place.
fn sound(old: &Old) -> bool {
    let manifest = old.manifest();
    let listed = manifest.local.is_some();
    if !listed {
        assert!(
            manifest.imports.is_empty(),
            "imports without a local: {manifest:?}"
        );
    } else {
        assert!(manifest.imports.contains_key("rules"), "{manifest:?}");
    }
    if let Some(aside) = old.aside() {
        assert!(
            !old.default().exists(),
            "both `{}` and `default` exist",
            aside.display()
        );
    }
    listed
}

/// What must hold of the lockfile: written from the manifest, so it names
/// the checkout the migration stored, whoever finished the move.
fn lockfile_sound(old: &Old) {
    let scope = crate::store::imports::Scope::project(old.slug());
    let written = Lockfile::load(&old.store().scope_dir(&scope).unwrap()).unwrap();
    let import = old.manifest().imports["rules"].clone();
    let entry = written
        .entry("rules")
        .expect("the lockfile names the import");
    assert_eq!(entry.commit, import.pin.commit);
    assert_eq!(entry.url, import.pin.url);
}

/// Where a killed migration left things is where the next one finds them:
/// the local bundle is listed, the old directory renamed aside, the lockfile
/// written, and the export is the original, byte for byte.
fn completes(old: &Old) {
    let project = old.open();
    assert!(project.migration().local.is_some() || old.aside().is_some());
    assert!(old.aside().is_some(), "the old directory is renamed aside");
    assert!(!old.default().exists());
    assert_eq!(project.migration().warnings, Vec::<String>::new());
    let manifest = old.manifest();
    assert!(manifest.imports.contains_key("rules"));
    lockfile_sound(old);
    let expected = tree(&old.aside().unwrap());
    assert_eq!(exported(old, SLUG_NAME), expected);
    // Searchable: the engine indexes what was brought over.
    let mut engine = ProjectEngine::open(
        &old.store(),
        &old.slug(),
        MockEmbedder::new(),
        EngineSettings::default(),
    )
    .unwrap();
    let report = ensure(&mut engine);
    assert!(report.errors.is_empty(), "{report:?}");
}

#[test]
fn two_processes_migrating_at_once_bring_the_bundle_over_once() {
    let (old, _repo, _url) = loaded();
    let original = tree(&old.default());

    let mut children = Vec::new();
    for _ in 0..4 {
        children.push(child(&old, &[]).stdout(Stdio::null()).spawn().unwrap());
    }
    for mut process in children {
        let status = process.wait().unwrap();
        assert!(status.success(), "a migrating child failed");
    }

    sound(&old);
    assert_eq!(old.aside(), Some(old.slot.join("default.pre-store")));
    assert_eq!(tree(&old.aside().unwrap()), original);
    assert_eq!(exported(&old, SLUG_NAME), original);
    assert_eq!(old.manifest().imports.len(), 1);
}

#[test]
fn a_kill_at_every_step_leaves_the_old_layout_or_the_new_one() {
    for step in [
        "migrate-after-local-pack",
        "migrate-before-commit",
        "migrate-before-rename",
        "migrate-before-lockfile",
    ] {
        let (old, _repo, _url) = loaded();
        let original = tree(&old.default());

        let output = child(&old, &[("ARGOSY_KILL_AFTER", step.to_string())])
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

        // Wherever it stopped, the old layout is intact or the store is
        // complete, never a mix; and the directory that holds the bundle
        // (in place or aside) is untouched.
        let listed = sound(&old);
        if !listed {
            assert_eq!(tree(&old.default()), original, "{step}: untouched");
        }
        if let Some(aside) = old.aside() {
            assert_eq!(tree(&aside), original, "{step}: untouched");
        }
        // Killed after the commit, the lockfile is one change behind: the
        // next open writes it back from the manifest, as `completes` checks.
        let scope = crate::store::imports::Scope::project(old.slug());
        let lagging = Lockfile::load(&old.store().scope_dir(&scope).unwrap())
            .unwrap_or_else(|_| Lockfile::empty())
            .entry("rules")
            .is_none();
        assert!(
            lagging,
            "{step}: the kill came before the lockfile was written"
        );
        // And the next open goes on from there to the same end.
        completes(&old);
    }
}

/// Kills migrating processes at random while this process checks every read.
///
/// `ARGOSY_MIGRATE_KILL_SECONDS` lengthens the run.
#[test]
fn kills_during_migration_leave_the_old_layout_or_the_new_one() {
    let (old, _repo, _url) = loaded();
    let original = tree(&old.default());
    let seconds: u64 = env::var("ARGOSY_MIGRATE_KILL_SECONDS")
        .map(|s| s.parse().unwrap())
        .unwrap_or(2);
    let state = old.state.clone();
    let project = old.project.clone();
    let start = Instant::now();
    let mut kills = 0;
    while start.elapsed() < Duration::from_secs(seconds) {
        let mut process = child(&old, &[]).stdout(Stdio::null()).spawn().unwrap();
        thread::sleep(Duration::from_millis(20));
        let _ = process.kill();
        let _ = process.wait();
        kills += 1;
        let probe = Old {
            _scratch: tempfile::tempdir().unwrap(),
            state: state.clone(),
            project: project.clone(),
            slot: old.slot.clone(),
        };
        sound(&probe);
    }
    assert!(kills > 0);
    // The directory that holds the bundle was never touched.
    match old.aside() {
        Some(aside) => assert_eq!(tree(&aside), original),
        None => assert_eq!(tree(&old.default()), original),
    }
    completes(&old);
}
