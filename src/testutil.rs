//! Test-only helpers shared across modules' unit tests.

use std::fs;
use std::ops::Deref;
use std::path::Path;

use tempfile::TempDir;

use crate::bundle::Argosy;
use crate::package::pack_files;
use crate::store::{Edit, Expect, Pack, Store, StoreError};

fn copy_dir_all(src: &Path, dst: &Path) {
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&to).unwrap();
            copy_dir_all(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// Copies a fixture into a fresh tempdir so tests never mutate `tests/fixtures/` directly.
pub(crate) fn fixture_copy(name: &str) -> TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let dst = tempfile::tempdir().unwrap();
    copy_dir_all(&src, dst.path());
    dst
}

/// `dir`'s files as the store holds them: a pack written through
/// [`Store::commit_local`], with the scratch store that must outlive it (the
/// pack keeps its file open, which Windows refuses to delete).
pub(crate) fn pack_of(dir: &Path) -> (Pack, TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let store = Store::open(scratch.path().join("store")).unwrap();
    let edits: Vec<Edit> = pack_files(dir)
        .unwrap()
        .into_iter()
        .map(|file| Edit::Put {
            file,
            expect: Expect::Any,
        })
        .collect();
    store
        .commit_local::<_, StoreError>("test", |_| Ok(((), edits)))
        .unwrap();
    let pack = store
        .snapshot("test")
        .unwrap()
        .bundles
        .into_iter()
        .next()
        .unwrap()
        .pack;
    (pack, scratch)
}

/// `dir`'s files as a store-held local argosy ([`crate::StoredArgosy`]), with
/// the scratch store that must outlive it.
pub(crate) fn stored_of(dir: &Path) -> (crate::StoredArgosy, TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let store = Store::open(scratch.path().join("store")).unwrap();
    let edits: Vec<Edit> = pack_files(dir)
        .unwrap()
        .into_iter()
        .map(|file| Edit::Put {
            file,
            expect: Expect::Any,
        })
        .collect();
    store.commit_local_edits("p", edits).unwrap();
    (crate::StoredArgosy::open(&store, "p").unwrap(), scratch)
}

/// [`pack_of`], opened for reading; panics if the bundle does not open.
pub(crate) struct Packed {
    argosy: Argosy,
    _store: TempDir,
}

impl Deref for Packed {
    type Target = Argosy;

    fn deref(&self) -> &Argosy {
        &self.argosy
    }
}

pub(crate) fn packed(dir: &Path) -> Packed {
    let (pack, store) = pack_of(dir);
    Packed {
        argosy: Argosy::from_pack(pack).unwrap(),
        _store: store,
    }
}
