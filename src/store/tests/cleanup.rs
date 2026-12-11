//! `cleanup`: what it lists, what it deletes, and what it leaves alone.

use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::store::cleanup::{INDEX_DB_FILES, Leftover, LeftoverKind, leftovers, remove};

const SLOT: &str = "craft-1a2b3c4d";

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// A state root with two project slots. `SLOT`'s holds what a migration and
/// an older argosy leave beside each other: the local bundle renamed aside,
/// then renamed aside again once the older argosy wrote a `default` back;
/// the SQLite index and its write-ahead log; and what must stay, the new
/// `default`, a checkout, the lockfile and the sidecar. Two things that only
/// look like leftovers are there too: a symlink and a file with a leftover's
/// name. The other slot has nothing to clean.
fn migrated_state() -> (Scratch, PathBuf, PathBuf) {
    let scratch = Scratch::new();
    let state = scratch.0.join("argosy");
    let slot = state.join("projects").join(SLOT);
    write(
        &slot.join("default.pre-store/memory/gotchas.md"),
        "12345678\n",
    );
    write(
        &slot.join("default.pre-store/skill/deploy.md"),
        "12345678901234567890\n",
    );
    write(&slot.join("default.pre-store.1/argosy.md"), "12345\n");
    write(&slot.join("index.db"), "0123456789");
    write(&slot.join("index.db-wal"), "0123");
    write(&slot.join("default/argosy.md"), "written again\n");
    write(&slot.join("shared/argosy.md"), "a checkout\n");
    write(&slot.join("argosy.lock"), "pins\n");
    write(&slot.join(".project-root"), "/projects/craft\n");
    write(
        &slot.join("default.pre-store.3"),
        "a file, not a directory\n",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(slot.join("default"), slot.join("default.pre-store.2")).unwrap();
    let other = state.join("projects").join("other-00000000");
    write(&other.join(".project-root"), "/projects/other\n");
    (scratch, state, slot)
}

fn listed(state: &Path, name: &str, kind: LeftoverKind, bytes: u64) -> Leftover {
    Leftover {
        kind,
        path: state.join("projects").join(SLOT).join(name),
        project: SLOT.to_string(),
        bytes,
    }
}

#[test]
fn leftovers_are_the_renamed_bundles_and_sqlite_indexes_of_every_project() {
    let (_scratch, state, _slot) = migrated_state();
    assert_eq!(
        leftovers(&state).unwrap(),
        vec![
            listed(
                &state,
                "default.pre-store",
                LeftoverKind::OldLocalBundle,
                9 + 21
            ),
            listed(
                &state,
                "default.pre-store.1",
                LeftoverKind::OldLocalBundle,
                6
            ),
            listed(&state, "index.db", LeftoverKind::OldIndex, 10 + 4),
        ]
    );
    // A state root nothing has written to has nothing to clean.
    assert!(leftovers(&state.join("nowhere")).unwrap().is_empty());
}

#[test]
fn remove_deletes_what_was_listed_and_nothing_else() {
    let (_scratch, state, slot) = migrated_state();
    let before = leftovers(&state).unwrap();

    let removal = remove(&before);

    assert_eq!(removal.removed, before);
    assert!(removal.failed.is_empty(), "{:?}", removal.failed);
    assert_eq!(removal.freed, 9 + 21 + 6 + 10 + 4);
    for leftover in &before {
        assert!(!leftover.path.exists(), "{}", leftover.path.display());
    }
    for file in INDEX_DB_FILES {
        assert!(!slot.join(file).exists(), "{file} went with the index");
    }
    // What an older argosy, the store and the catalog still read.
    for kept in [
        "default/argosy.md",
        "shared/argosy.md",
        "argosy.lock",
        ".project-root",
        "default.pre-store.3",
    ] {
        assert!(slot.join(kept).exists(), "{kept} was not listed");
    }
    #[cfg(unix)]
    assert!(
        fs::symlink_metadata(slot.join("default.pre-store.2"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(leftovers(&state).unwrap().is_empty());
    assert_eq!(remove(&[]), Default::default());
}

#[test]
fn a_target_that_is_no_longer_what_it_was_listed_as_is_left_alone() {
    let (_scratch, state, slot) = migrated_state();
    let before = leftovers(&state).unwrap();
    // The directory swapped for a link to the bundle that must stay.
    fs::remove_dir_all(slot.join("default.pre-store.1")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(slot.join("default"), slot.join("default.pre-store.1")).unwrap();
    #[cfg(not(unix))]
    fs::write(
        slot.join("default.pre-store.1"),
        "a file where a directory was",
    )
    .unwrap();
    // And two listings nobody was given: the checkout and the lockfile.
    let mut targets = before.clone();
    targets.push(Leftover {
        kind: LeftoverKind::OldLocalBundle,
        path: slot.join("shared"),
        project: SLOT.to_string(),
        bytes: 0,
    });
    targets.push(Leftover {
        kind: LeftoverKind::OldIndex,
        path: slot.join("argosy.lock"),
        project: SLOT.to_string(),
        bytes: 0,
    });

    let removal = remove(&targets);

    let removed: Vec<&PathBuf> = removal.removed.iter().map(|l| &l.path).collect();
    assert_eq!(
        removed,
        vec![&before[0].path, &before[2].path],
        "the sound ones went"
    );
    let failed: Vec<&PathBuf> = removal.failed.iter().map(|(l, _)| &l.path).collect();
    assert_eq!(
        failed,
        vec![
            &before[1].path,
            &slot.join("shared"),
            &slot.join("argosy.lock")
        ]
    );
    for (_, why) in &removal.failed {
        assert!(why.contains("no longer what it was listed as"), "{why}");
    }
    // The link was not followed, and neither was anything else.
    assert!(slot.join("default/argosy.md").is_file());
    assert!(slot.join("shared/argosy.md").is_file());
    assert!(slot.join("argosy.lock").is_file());
}
