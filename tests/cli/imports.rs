//! `update` / `remove` / `sync` and the pull lockfile: the pin contract.

use std::fs;
use std::path::Path;
use std::process::Command;

use argosy::lockfile::Lockfile;
use argosy::store::imports::Scope;
use predicates::prelude::*;

use tempfile::TempDir;

use super::common::*;

/// Runs git in `dir`, panicking with git's stderr on failure.
fn git(dir: &Path, args: &[&str]) {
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
}

fn commit(dir: &Path, message: &str) {
    git(
        dir,
        &["-c", "user.name=t", "-c", "user.email=t@t", "add", "-A"],
    );
    git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--quiet",
            "-m",
            message,
        ],
    );
}

fn head_sha(dir: &Path) -> String {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A project cwd plus its isolated XDG state home, and a book repo whose
/// first commit already carries a skill file.
struct Setup {
    scratch: TempDir,
    project: std::path::PathBuf,
    xdg: std::path::PathBuf,
    repo: std::path::PathBuf,
}

impl Setup {
    fn new() -> Self {
        let scratch = TempDir::new().unwrap();
        let repo = fixture_copy("valid-acme-billing", &scratch);
        fs::create_dir_all(repo.join("skill")).unwrap();
        fs::write(repo.join("skill/one.md"), "old line\n").unwrap();
        git(&repo, &["init", "--quiet", "-b", "main"]);
        commit(&repo, "one");

        let project = scratch.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let xdg = xdg_state_home(&scratch);
        Self {
            scratch,
            project,
            xdg,
            repo,
        }
    }

    fn url(&self) -> &str {
        self.repo.to_str().unwrap()
    }

    /// The project's directory in the store: its manifest and `argosy.lock`.
    fn store(&self) -> std::path::PathBuf {
        project_dir(&self.xdg, &self.project)
    }

    /// What the manifest lists for an import, when it lists it.
    fn import(&self, name: &str) -> Option<argosy::store::Import> {
        store(&self.xdg)
            .manifest(&Scope::project(slug(&self.project)))
            .unwrap()
            .imports
            .get(name)
            .cloned()
    }

    /// The pack file an import is stored as.
    fn pack(&self, name: &str) -> std::path::PathBuf {
        pack_path(&self.xdg, &self.project, name)
    }

    fn argosy(&self) -> assert_cmd::Command {
        let mut cmd = argosy_bin();
        cmd.current_dir(&self.project)
            .env("XDG_STATE_HOME", &self.xdg);
        cmd
    }
}

#[test]
fn pull_records_a_pin_in_the_lockfile() {
    let setup = Setup::new();

    setup
        .argosy()
        .args(["pull", "--json", setup.url(), "company-rules"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"commit\""));

    let lock = Lockfile::load(&setup.store()).unwrap();
    let entry = lock.entry("company-rules").unwrap();
    assert_eq!(entry.url, setup.url());
    assert_eq!(entry.commit, head_sha(&setup.repo));
    assert_eq!(entry.integrity, "no sidecar");
    assert!(!entry.reference.is_empty());
}

#[test]
fn pull_reproduces_the_pin_when_the_checkout_is_missing() {
    let setup = Setup::new();
    setup
        .argosy()
        .args(["pull", setup.url(), "company-rules"])
        .assert()
        .success();
    let pinned = head_sha(&setup.repo);

    // Upstream moves past the pin…
    fs::write(setup.repo.join("skill/one.md"), "new line\n").unwrap();
    commit(&setup.repo, "two");

    // …and its pack disappears: re-pulling reproduces the pinned commit,
    // not the new HEAD.
    fs::remove_file(setup.pack("company-rules")).unwrap();
    setup
        .argosy()
        .args(["pull", setup.url(), "company-rules"])
        .assert()
        .success();

    assert_eq!(
        setup.import("company-rules").unwrap().pin.commit,
        pinned,
        "the pin wins over the remote's HEAD"
    );
    assert!(setup.pack("company-rules").is_file(), "the pack is back");
    let lock = Lockfile::load(&setup.store()).unwrap();
    assert_eq!(lock.entry("company-rules").unwrap().commit, pinned);
}

#[test]
fn pull_refuses_a_pinned_name_from_a_different_url() {
    let setup = Setup::new();
    setup
        .argosy()
        .args(["pull", setup.url(), "company-rules"])
        .assert()
        .success();
    // A distinct second remote (a separate path, not the same fixture copy).
    let other = setup.scratch.path().join("other-remote");
    copy_dir(&fixture("valid-acme-billing"), &other);
    git_commit_all(&other);
    fs::remove_file(setup.pack("company-rules")).unwrap();

    setup
        .argosy()
        .args(["pull", other.to_str().unwrap(), "company-rules"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("is pinned to"));
}

#[test]
fn update_previews_then_applies_the_reviewed_change() {
    let setup = Setup::new();
    setup
        .argosy()
        .args(["pull", setup.url(), "company-rules"])
        .assert()
        .success();
    fs::write(setup.repo.join("skill/one.md"), "new line\n").unwrap();
    commit(&setup.repo, "two");
    let second = head_sha(&setup.repo);

    // Dry run: the diff is shown, nothing moves.
    setup
        .argosy()
        .args(["update", "--dry-run", "company-rules"])
        .assert()
        .success()
        .stdout(predicate::str::contains("-old line"))
        .stdout(predicate::str::contains("+new line"))
        .stdout(predicate::str::contains("dry run"));
    let lock = Lockfile::load(&setup.store()).unwrap();
    assert_ne!(lock.entry("company-rules").unwrap().commit, second);

    // Applied: the pin moves and the lockfile says so.
    setup
        .argosy()
        .args(["update", "--yes", "company-rules"])
        .assert()
        .success()
        .stdout(predicate::str::contains("moved the pin"));
    assert_eq!(setup.import("company-rules").unwrap().pin.commit, second);
    assert_eq!(
        Lockfile::load(&setup.store())
            .unwrap()
            .entry("company-rules")
            .unwrap()
            .commit,
        second,
        "the lockfile follows the manifest"
    );

    // No change left.
    setup
        .argosy()
        .args(["update", "company-rules"])
        .assert()
        .success()
        .stdout(predicate::str::contains("already at"));
}

#[test]
fn update_refuses_to_move_a_pin_without_confirmation() {
    let setup = Setup::new();
    setup
        .argosy()
        .args(["pull", setup.url(), "company-rules"])
        .assert()
        .success();
    let first = head_sha(&setup.repo);
    fs::write(setup.repo.join("skill/one.md"), "new line\n").unwrap();
    commit(&setup.repo, "two");

    // assert_cmd pipes stdin, so this is the non-terminal path.
    setup
        .argosy()
        .args(["update", "company-rules"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "refusing to move the pin without confirmation",
        ));

    assert_eq!(
        setup.import("company-rules").unwrap().pin.commit,
        first,
        "the refusal moved nothing"
    );
}

#[test]
fn remove_drops_the_entry_its_pin_and_its_pack() {
    let setup = Setup::new();
    setup
        .argosy()
        .args(["pull", setup.url(), "company-rules"])
        .assert()
        .success();
    let pack = setup.pack("company-rules");
    assert!(pack.is_file());

    setup
        .argosy()
        .args(["remove", "company-rules"])
        .assert()
        .success()
        .stdout(predicate::str::contains("removed `company-rules`"));

    // No other project lists the pack, so its storage goes too.
    assert!(!pack.exists(), "the pack is freed");
    assert!(setup.import("company-rules").is_none());
    assert!(
        Lockfile::load(&setup.store())
            .unwrap()
            .entry("company-rules")
            .is_none()
    );

    setup
        .argosy()
        .args(["remove", "company-rules"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no import"));
}

#[test]
fn sync_materializes_carried_pins_and_reports_drift() {
    let machine_a = Setup::new();
    machine_a
        .argosy()
        .args(["pull", machine_a.url(), "company-rules"])
        .assert()
        .success();
    let carried = machine_a.store().join("argosy.lock");
    let first_pin = Lockfile::load(&machine_a.store())
        .unwrap()
        .entry("company-rules")
        .unwrap()
        .clone();

    // A second machine with an empty state adopts the carried pin…
    let machine_b = Setup::new();
    machine_b
        .argosy()
        .args(["sync", "--from", carried.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("pulled"))
        .stdout(predicate::str::contains("company-rules"));
    assert_eq!(
        machine_b.import("company-rules").unwrap().pin.commit,
        first_pin.commit,
        "sync fetches at the pin, not at HEAD"
    );

    // …and is at pin on a second run.
    machine_b
        .argosy()
        .args(["sync"])
        .assert()
        .success()
        .stdout(predicate::str::contains("at pin"));

    // Machine A moves its pin; adopting it on B leaves B's checkout at the
    // old commit: drift, reported with a hint.
    fs::write(machine_a.repo.join("skill/one.md"), "new line\n").unwrap();
    commit(&machine_a.repo, "two");
    machine_a
        .argosy()
        .args(["update", "--yes", "company-rules"])
        .assert()
        .success();
    machine_b
        .argosy()
        .args(["sync", "--from", carried.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("drifted"))
        .stdout(predicate::str::contains("argosy update company-rules"));

    // Moving the drifted checkout to the adopted pin is an ordinary update.
    machine_b
        .argosy()
        .args(["update", "--yes", "company-rules"])
        .assert()
        .success()
        .stdout(predicate::str::contains("moved the pin"));
    machine_b
        .argosy()
        .args(["sync"])
        .assert()
        .success()
        .stdout(predicate::str::contains("at pin"));
}

#[test]
fn update_reconciles_a_stale_pin() {
    let setup = Setup::new();
    setup
        .argosy()
        .args(["pull", setup.url(), "company-rules"])
        .assert()
        .success();
    let head = head_sha(&setup.repo);

    // A pin that disagrees with the checkout (a crash between apply and
    // the lock write leaves exactly this state).
    let mut lock = Lockfile::load(&setup.store()).unwrap();
    let mut entry = lock.entry("company-rules").unwrap().clone();
    entry.commit = "0123456789abcdef0123456789abcdef01234567".to_string();
    lock.upsert("company-rules", entry);
    lock.save(&setup.store()).unwrap();

    setup
        .argosy()
        .args(["update", "company-rules"])
        .assert()
        .success()
        .stdout(predicate::str::contains("already at"))
        .stdout(predicate::str::contains("reconciled the pin"));

    // The manifest is the pin; the lockfile was written back from it.
    assert_eq!(setup.import("company-rules").unwrap().pin.commit, head);
    assert_eq!(
        Lockfile::load(&setup.store())
            .unwrap()
            .entry("company-rules")
            .unwrap()
            .commit,
        head
    );
    setup
        .argosy()
        .args(["sync"])
        .assert()
        .success()
        .stdout(predicate::str::contains("at pin"));
}

/// A packaged remote whose clones carry an integrity sidecar, committed as
/// a git repo, plus the standard project/store layout.
fn packaged_setup(scratch: TempDir) -> Setup {
    let source = scratch.path().join("packaged-source");
    fs::create_dir_all(source.join("skill")).unwrap();
    fs::write(
        source.join("argosy.md"),
        "---\ntype: Argosy Manifest\nname: sealed-rules\nargosy_version: \"1.0.0\"\n---\n# sealed\n",
    )
    .unwrap();
    fs::write(source.join("skill/one.md"), "old line\n").unwrap();
    let repo = scratch.path().join("sealed-repo");
    argosy::package::package(
        &argosy::Argosy::open(&source).unwrap(),
        &repo,
        &argosy::package::PackageOptions::default(),
    )
    .unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    commit(&repo, "one");

    let project = scratch.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let xdg = xdg_state_home(&scratch);
    Setup {
        scratch,
        project,
        xdg,
        repo,
    }
}

#[test]
fn sync_reports_integrity_failure_for_a_tampered_pack() {
    let setup = packaged_setup(TempDir::new().unwrap());
    setup
        .argosy()
        .args(["pull", setup.url(), "company-rules"])
        .assert()
        .success();

    // Tamper the stored pack: "at pin" alone would present a book as healthy
    // that the serving path excludes.
    let pack = setup.pack("company-rules");
    let mut bytes = fs::read(&pack).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&pack, bytes).unwrap();

    setup
        .argosy()
        .args(["sync"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("integrity failed"))
        .stdout(predicate::str::contains(
            "sync: 0 pulled, 0 at pin, 0 drifted, 1 failed",
        ));
}

#[test]
fn sync_fails_loudly_when_a_carried_pin_cannot_be_reproduced() {
    let setup = Setup::new();
    // A carried lockfile pins a commit no remote ever had.
    let carried = setup.scratch.path().join("carried");
    fs::create_dir_all(&carried).unwrap();
    let mut lock = Lockfile::empty();
    lock.upsert(
        "company-rules",
        argosy::lockfile::LockEntry {
            url: setup.url().to_string(),
            reference: "main".to_string(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            integrity: "no sidecar".to_string(),
        },
    );
    lock.save(&carried).unwrap();

    setup
        .argosy()
        .args([
            "sync",
            "--from",
            carried.join("argosy.lock").to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stdout(predicate::str::contains("failed"))
        .stdout(predicate::str::contains("force-pushed"));

    // A failed fetch stores nothing and lists nothing.
    assert!(setup.import("company-rules").is_none());
    assert!(
        !state(&setup.xdg).join("store/shared/packs").exists()
            || fs::read_dir(state(&setup.xdg).join("store/shared/packs"))
                .unwrap()
                .next()
                .is_none(),
        "no pack was written"
    );
}
