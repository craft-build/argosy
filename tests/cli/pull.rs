//! `pull` tests.

use std::fs;

use argosy::store::imports::Scope;
use predicates::prelude::*;

use tempfile::TempDir;

use super::common::*;

#[test]
fn pull_clones_a_remote_bundle_into_the_project() {
    let scratch = TempDir::new().unwrap();
    let repo = fixture_copy("valid-acme-billing", &scratch);
    git_commit_all(&repo);
    let project = scratch.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let xdg = xdg_state_home(&scratch);

    argosy_bin()
        .args(["pull", repo.to_str().unwrap(), "company-rules"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .success()
        .stdout(predicate::str::contains("pulled acme-billing 0.3.1 into"))
        .stdout(predicate::str::contains("company-rules"));
    // Stored as a pack and listed in the project's manifest: no checkout anywhere.
    let import = store(&xdg)
        .manifest(&Scope::project(slug(&project)))
        .unwrap()
        .imports["company-rules"]
        .clone();
    assert!(
        state(&xdg)
            .join("store/shared/packs")
            .join(format!("{}.pack", import.pack))
            .is_file()
    );
    assert!(!project.join(".argosy").exists(), "tree stays argosy-free");

    argosy_bin()
        .args(["pull", repo.to_str().unwrap(), "company-rules"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("refusing to overwrite"));
}

#[test]
fn pull_of_a_non_argosy_repo_leaves_no_checkout() {
    let scratch = TempDir::new().unwrap();
    let repo = scratch.path().join("plain-repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("README.md"), "not a bundle").unwrap();
    git_commit_all(&repo);
    let project = scratch.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let xdg = xdg_state_home(&scratch);

    argosy_bin()
        .args(["pull", repo.to_str().unwrap(), "notargosy"])
        .current_dir(&project)
        .env("XDG_STATE_HOME", &xdg)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("not an argosy"));
    assert!(
        !store(&xdg)
            .manifest(&Scope::project(slug(&project)))
            .unwrap()
            .imports
            .contains_key("notargosy")
    );
}

#[test]
fn pull_global_installs_into_the_user_store() {
    let scratch = TempDir::new().unwrap();
    let repo = fixture_copy("valid-acme-billing", &scratch);
    git_commit_all(&repo);
    let fake_home = scratch.path().join("home");

    argosy_bin()
        .args(["pull", "--global", repo.to_str().unwrap(), "shared-rules"])
        .current_dir(scratch.path())
        .env("HOME", &fake_home)
        .assert()
        .success();
    let store = argosy::store::Store::at(&fake_home.join(".local/state/argosy")).unwrap();
    let global = store.manifest(&Scope::Global).unwrap();
    assert!(global.imports.contains_key("shared-rules"));
    assert!(
        fake_home
            .join(".local/state/argosy/store/global/argosy.lock")
            .is_file(),
        "the lockfile is written beside the global manifest"
    );
}

// All index tests are gated: without `default-index` the binary refuses the subcommand.
