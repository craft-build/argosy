//! The store commands: `init`, `import`, `export`, `history`, and a project
//! brought over from the layout before the store.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use predicates::prelude::*;

use tempfile::TempDir;

use super::common::*;

const NOTE: &str = "---\ntype: Memory\ndescription: Hand-edited.\n---\nOriginal words.\n";

/// Every file under `dir`, by bundle-relative path: the bundle's content, the
/// derived `.argosy/` cache left out.
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, rel: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let child = rel.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() == ".argosy" || entry.file_name() == ".git" {
                    continue;
                }
                walk(&path, &child, out);
            } else {
                out.insert(
                    child.to_string_lossy().replace('\\', "/"),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, Path::new(""), &mut out);
    out
}

/// A project directory with nothing installed.
fn bare_project(scratch: &TempDir) -> (PathBuf, PathBuf) {
    let project = scratch.path().join("project");
    fs::create_dir_all(&project).unwrap();
    (project, xdg_state_home(scratch))
}

/// A copy of the fixture with `path` holding `content`.
fn changed_fixture(scratch: &TempDir, path: &str, content: &str) -> PathBuf {
    let dir = scratch.path().join("incoming");
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    copy_dir(&fixture("valid-acme-billing"), &dir);
    fs::write(dir.join(path), content).unwrap();
    dir
}

#[test]
fn import_needs_a_local_bundle_and_export_gives_back_what_it_took_in() {
    let scratch = TempDir::new().unwrap();
    let (project, xdg) = bare_project(&scratch);

    // Nothing to load into: the instruction to create one.
    argosy_bin()
        .args(["import", fixture("valid-acme-billing").to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("argosy init"));

    init_and_import(&project, &xdg, &fixture("valid-acme-billing"));
    let out = scratch.path().join("out");
    let output = argosy_bin()
        .args(["--json", "export", "acme-billing", out.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .get_output()
        .clone();
    let exported: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(exported["name"], "acme-billing");
    assert_eq!(exported["argosy_version"], "0.3.1");
    assert_eq!(exported["origin"], "local");
    assert!(exported["files"].as_u64().unwrap() > 0);
    // Byte for byte what went in: export is the backup path.
    assert_eq!(tree(&out), tree(&fixture("valid-acme-billing")));

    // Never over a directory that is already there, and never a name nobody holds.
    argosy_bin()
        .args(["export", "acme-billing", out.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .failure()
        .stderr(predicate::str::contains("already exists"));
    argosy_bin()
        .args([
            "export",
            "no-such",
            scratch.path().join("x").to_str().unwrap(),
        ])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .failure()
        .stderr(predicate::str::contains("no active argosy named"));
}

#[test]
fn import_refuses_to_overwrite_until_told_to() {
    let scratch = TempDir::new().unwrap();
    let (project, xdg) = bare_project(&scratch);
    let original = tree(&fixture("valid-acme-billing"));
    init_and_import(&project, &xdg, &fixture("valid-acme-billing"));
    let incoming = changed_fixture(
        &scratch,
        "document/architecture.md",
        "---\ntype: Reference\ndescription: Changed on disk.\n---\nOther words.\n",
    );

    // A differing file is refused whole: nothing else is taken either.
    argosy_bin()
        .args(["import", incoming.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("1 file(s)"))
        .stderr(predicate::str::contains("document/architecture.md"))
        .stderr(predicate::str::contains("--overwrite"));
    let out = scratch.path().join("before");
    argosy_bin()
        .args(["export", "acme-billing", out.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();
    assert_eq!(tree(&out), original, "nothing was imported");

    // Told to replace: one file replaced, the rest already there.
    let output = argosy_bin()
        .args([
            "--json",
            "import",
            "--overwrite",
            incoming.to_str().unwrap(),
        ])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .get_output()
        .clone();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["replaced"],
        serde_json::json!(["document/architecture.md"])
    );
    assert_eq!(report["added"], serde_json::json!([]));
    assert_eq!(report["unchanged"], original.len() - 1);
    let out = scratch.path().join("after");
    argosy_bin()
        .args(["export", "acme-billing", out.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();
    assert_eq!(tree(&out), tree(&incoming));
}

#[test]
fn import_refuses_files_that_would_break_the_bundle() {
    let scratch = TempDir::new().unwrap();
    let (project, xdg) = bare_project(&scratch);
    let original = tree(&fixture("valid-acme-billing"));
    init_and_import(&project, &xdg, &fixture("valid-acme-billing"));
    // One concept no write would accept, beside a sound one.
    let incoming = changed_fixture(&scratch, "document/broken.md", "# No frontmatter\n");

    argosy_bin()
        .args(["import", "--overwrite", incoming.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "would make the local bundle invalid",
        ))
        .stderr(predicate::str::contains("DOC-1"))
        .stderr(predicate::str::contains("document/broken.md"));
    let out = scratch.path().join("out");
    argosy_bin()
        .args(["export", "acme-billing", out.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();
    assert_eq!(tree(&out), original, "nothing was imported");
}

#[test]
fn history_lists_kept_versions_and_export_writes_one_back() {
    let scratch = TempDir::new().unwrap();
    let (project, xdg) = bare_project(&scratch);
    init_and_import(&project, &xdg, &fixture("valid-acme-billing"));
    let first = changed_fixture(&scratch, "memory/gotchas.md", NOTE);
    argosy_bin()
        .args(["import", "--overwrite", first.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();
    let second = changed_fixture(
        &scratch,
        "memory/gotchas.md",
        "---\ntype: Memory\ndescription: Hand-edited.\n---\nSecond edit.\n",
    );
    argosy_bin()
        .args(["import", "--overwrite", second.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();

    argosy_bin()
        .args(["history"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "acme-billing: 3 kept version(s) before the current one",
        ))
        .stdout(predicate::str::contains("changed: memory/gotchas.md"));
    let output = argosy_bin()
        .args(["--json", "history"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .get_output()
        .clone();
    let history: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let versions = history["versions"].as_array().unwrap();
    // `init`, the import, and the first edit: three versions back.
    assert_eq!(versions.len(), 3);
    assert_eq!(
        versions[0]["changed"],
        serde_json::json!(["memory/gotchas.md"])
    );
    let version = versions[0]["version"].as_str().unwrap().to_string();

    // The version before the last edit reads back as it was.
    let out = scratch.path().join("then");
    argosy_bin()
        .args([
            "export",
            "acme-billing",
            out.to_str().unwrap(),
            "--version",
            &version,
        ])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains("kept older version"));
    assert_eq!(
        fs::read_to_string(out.join("memory/gotchas.md")).unwrap(),
        NOTE
    );
    // One retention no longer keeps is named, not guessed at.
    argosy_bin()
        .args([
            "export",
            "acme-billing",
            scratch.path().join("gone").to_str().unwrap(),
            "--version",
            &format!("{:0>64}", "ab"),
        ])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .failure()
        .stderr(predicate::str::contains("no longer kept"));
}

/// The project at `project` as an argosy from before the store left it: its
/// bundle in the slot's `default` directory, a derived `index.db` beside it.
fn old_layout(xdg: &Path, project: &Path, extra: &[(&str, &str)]) -> PathBuf {
    let slot = state(xdg).join("projects").join(slug(project));
    fs::create_dir_all(&slot).unwrap();
    fs::write(
        slot.join(".project-root"),
        project.canonicalize().unwrap().to_string_lossy().as_bytes(),
    )
    .unwrap();
    let local = slot.join("default");
    copy_dir(&fixture("valid-acme-billing"), &local);
    for (path, content) in extra {
        let path = local.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fs::write(slot.join("index.db"), "sqlite bytes").unwrap();
    slot
}

#[test]
fn a_project_from_before_the_store_is_brought_over_by_its_first_command() {
    let scratch = TempDir::new().unwrap();
    let (project, xdg) = bare_project(&scratch);
    let slot = old_layout(
        &xdg,
        &project,
        &[(
            "memory/hand-edited.md",
            "---\ntype: Memory\ndescription: A.\n---\nA.\n",
        )],
    );
    let original = tree(&slot.join("default"));

    // Until the project is opened, the catalog names it as not migrated.
    argosy_bin()
        .args(["catalog"])
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains("Not migrated yet"))
        .stdout(predicate::str::contains(slug(&project)));

    // The first command that opens the project brings it over.
    argosy_bin()
        .args(["validate"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "brought this project's local bundle into the store",
        ))
        .stdout(predicate::str::contains("OK: acme-billing 0.3.1"));
    assert!(!slot.join("default").exists());
    assert!(slot.join("default.pre-store/argosy.md").is_file());
    assert!(
        slot.join("index.db").is_file(),
        "the old index is left for later"
    );
    assert!(!project.join(".argosy").exists(), "tree stays argosy-free");

    // Byte for byte, both ways.
    let out = scratch.path().join("out");
    argosy_bin()
        .args(["export", "acme-billing", out.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();
    assert_eq!(tree(&out), original);
    assert_eq!(tree(&slot.join("default.pre-store")), original);
    assert!(tree(&slot.join("default.pre-store")).len() == original.len());

    // The catalog lists it as a project now, and nothing is said again.
    argosy_bin()
        .args(["catalog"])
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Local bundle: acme-billing (writable)",
        ))
        .stdout(predicate::str::contains("Not migrated yet").not());
    argosy_bin()
        .args(["validate"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stderr(predicate::str::is_empty());
}

/// `argosy cleanup` lists the `default.pre-store` directory and the
/// `index.db` a migration leaves, deletes nothing without a yes, and deletes
/// exactly those with `--yes`; the store itself is untouched.
#[test]
fn cleanup_lists_what_earlier_versions_left_and_deletes_it_only_once_told_to() {
    let scratch = TempDir::new().unwrap();
    let (project, xdg) = bare_project(&scratch);
    let slot = old_layout(&xdg, &project, &[]);
    fs::write(slot.join("index.db-wal"), "wal").unwrap();
    argosy_bin()
        .args(["validate"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();
    fs::write(slot.join("notes.txt"), "not argosy's").unwrap();

    // Listed, and nothing deleted: stdin is not a terminal here.
    let listed = slot.join("default.pre-store").display().to_string();
    argosy_bin()
        .args(["cleanup"])
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains(&listed))
        .stdout(predicate::str::contains("index.db"))
        .stdout(predicate::str::contains("2 thing(s)"))
        .stderr(predicate::str::contains(
            "nothing was deleted: run again with `--yes` to delete these",
        ));
    assert!(slot.join("default.pre-store/argosy.md").is_file());
    assert!(slot.join("index.db").is_file());

    // JSON names each one.
    let output = argosy_bin()
        .args(["--json", "cleanup"])
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    let leftovers = json["leftovers"].as_array().unwrap();
    assert_eq!(leftovers.len(), 2);
    assert_eq!(leftovers[0]["kind"], "old-local-bundle");
    assert_eq!(leftovers[1]["kind"], "old-index");
    assert_eq!(json["deleted"].as_array().unwrap().len(), 0);
    assert!(slot.join("index.db").is_file());

    // Told to: both go, the write-ahead log with the index, and nothing else.
    argosy_bin()
        .args(["cleanup", "--yes"])
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains("deleted 2 thing(s)"));
    assert!(!slot.join("default.pre-store").exists());
    assert!(!slot.join("index.db").exists());
    assert!(!slot.join("index.db-wal").exists());
    assert!(slot.join(".project-root").is_file());
    assert!(slot.join("notes.txt").is_file());

    // Nothing left, and the store still serves the project.
    argosy_bin()
        .args(["cleanup"])
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing to clean up"));
    argosy_bin()
        .args(["validate"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains("OK: acme-billing 0.3.1"));
}

#[test]
fn what_an_older_argosy_writes_into_default_again_is_merged_or_reported() {
    let scratch = TempDir::new().unwrap();
    let (project, xdg) = bare_project(&scratch);
    let slot = old_layout(
        &xdg,
        &project,
        &[(
            "memory/hand-edited.md",
            "---\ntype: Memory\ndescription: A.\n---\nOriginal.\n",
        )],
    );
    argosy_bin()
        .args(["validate"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();

    // An older argosy, still running, writes into `default` again: one file
    // changed, one new.
    fs::create_dir_all(slot.join("default/memory")).unwrap();
    fs::write(
        slot.join("default/memory/hand-edited.md"),
        "---\ntype: Memory\ndescription: A.\n---\nChanged.\n",
    )
    .unwrap();
    fs::write(
        slot.join("default/memory/fresh.md"),
        "---\ntype: Memory\ndescription: Fresh.\n---\nFresh.\n",
    )
    .unwrap();
    argosy_bin()
        .args(["validate"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stderr(predicate::str::contains("`memory/hand-edited.md` differs"))
        .stderr(predicate::str::contains("1 file(s)"))
        .stderr(predicate::str::contains("taken in"));
    // The directory stays: a person decides.
    assert!(slot.join("default").is_dir());

    // Told to, `import --overwrite` takes its version. The directory is
    // still never moved: an older argosy may write there again.
    argosy_bin()
        .args([
            "import",
            "--overwrite",
            slot.join("default").to_str().unwrap(),
        ])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains("1 replaced"));
    argosy_bin()
        .args(["validate"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stderr(predicate::str::contains("holds nothing the store lacks"));
    assert!(slot.join("default").is_dir());
    assert!(slot.join("default.pre-store/argosy.md").is_file());
    let out = scratch.path().join("out");
    argosy_bin()
        .args(["export", "acme-billing", out.to_str().unwrap()])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(out.join("memory/hand-edited.md")).unwrap(),
        "---\ntype: Memory\ndescription: A.\n---\nChanged.\n"
    );
}
