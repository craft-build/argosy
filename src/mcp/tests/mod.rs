//! Unit tests for the MCP surface: the rig opens one local fixture argosy
//! (`acme-billing`) plus one imported fixture argosy (`acme-shared`).

mod ask;
mod conflicts;
mod partial;
mod promote;
mod prompts;
mod reports;
mod resources;
mod search;
mod sessions;
mod skills;
mod writes;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;

use super::*;
use crate::LocalArgosy;
use crate::bundle::Namespace;
use crate::concept::Concept;
use crate::error::Error;
use crate::index::EmbeddingProvider;
use crate::index::tests::MockEmbedder;
use crate::local::StoredArgosy;
use crate::package::pack_files;
use crate::store::{Edit, EngineSettings, Expect, Integrity, PackFile, Pin, ProjectEngine, Store};
use crate::testutil::fixture_copy;

/// An imported argosy named `acme-shared` with one verified skill.
fn import_fixture() -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let local = LocalArgosy::init(tmp.path(), Some("acme-shared"), None).unwrap();
    let skill: Concept = ("---\n\
         type: Skill\n\
         description: Audit the shared provisioner.\n\
         verified: machine-confirmed\n\
         ---\n\
         # Audit\n\n\
         Steps.\n")
        .parse()
        .unwrap();
    local
        .write_concept(
            Namespace::Skill,
            &"skill/shared-audit".parse().unwrap(),
            &skill,
        )
        .unwrap();
    tmp
}

/// The slug the rig's project goes by.
const SLUG: &str = "p";

/// One project in a store: the `valid-acme-billing` fixture committed as
/// its local bundle, `acme-shared` installed as its import, and a state over
/// them.
struct Rig {
    /// The fixtures as directories: what the store committed.
    _local: TempDir,
    _imported: TempDir,
    /// The store holding the project, and the scratch dir it is in.
    store: (Store, TempDir),
    state: McpState<MockEmbedder>,
}

/// The files of a directory, as the store holds them.
fn edits(dir: &Path) -> Vec<Edit> {
    pack_files(dir)
        .unwrap()
        .into_iter()
        .map(|file| Edit::Put {
            file,
            expect: Expect::Any,
        })
        .collect()
}

/// A store holding a project whose local bundle is the directory `local`.
/// Its second element must outlive the store.
fn store_of(local: &Path) -> (Store, TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let store = Store::open(scratch.path().join("store")).unwrap();
    store.commit_local_edits(SLUG, edits(local)).unwrap();
    (store, scratch)
}

/// The pin a test installs an import under: one commit, no sidecar.
fn pin() -> Pin {
    Pin {
        url: "https://github.com/acme/shared".to_string(),
        reference: "main".to_string(),
        commit: format!("{:0<40}", "c0ffee"),
        integrity: Integrity::NoSidecar,
    }
}

/// A store holding a project: `local` as its local bundle, and each
/// `(name, directory)` as an import.
fn store_with(local: &Path, imports: &[(&str, &Path)]) -> (Store, TempDir) {
    let (store, scratch) = store_of(local);
    for (name, dir) in imports {
        store
            .install_project(SLUG, name, pin(), pack_files(dir).unwrap())
            .unwrap();
    }
    (store, scratch)
}

/// A store holding the rig's project: the local fixture committed, the
/// import installed.
fn rig_store(local: &Path, imported: &Path) -> (Store, TempDir) {
    store_with(local, &[("acme-shared", imported)])
}

impl Rig {
    fn store(&self) -> &Store {
        &self.store.0
    }

    /// The local bundle as the store holds it.
    fn stored(&self) -> StoredArgosy {
        StoredArgosy::open(self.store(), SLUG).unwrap()
    }

    /// The local bundle's file at `path`, if it has one.
    fn local_bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.stored().read(path).unwrap()
    }

    /// Writes straight to the local bundle, outside any session: seeding a
    /// test's starting point.
    fn write_local(&self, namespace: Namespace, id: &crate::ConceptId, concept: &Concept) {
        self.stored()
            .write_concept(namespace, id, concept, Expect::Any)
            .unwrap();
    }

    /// Puts a file that is not a concept, such as a root `index.md`, into
    /// the local bundle.
    fn put_file(&self, path: &str, text: &str) {
        self.store()
            .commit_local_edits(
                SLUG,
                vec![Edit::Put {
                    file: PackFile {
                        path: path.to_string(),
                        bytes: text.as_bytes().to_vec(),
                        executable: false,
                    },
                    expect: Expect::Any,
                }],
            )
            .unwrap();
    }

    /// A fresh state over this rig's project under a provider `make` builds
    /// for each session: its first session indexes from scratch.
    fn fresh_state_with<P: EmbeddingProvider>(
        &self,
        make: impl Fn() -> P + Send + Sync + 'static,
    ) -> McpState<P> {
        let store = self.store().clone();
        McpState::new(Arc::new(move |_root| {
            let mut engine = ProjectEngine::open(&store, SLUG, make(), EngineSettings::default())?;
            engine.ensure_indexed(|_| {})?;
            ProjectSession::new(engine)
        }))
    }

    /// A fresh state over this rig's project: its first session indexes from
    /// scratch.
    fn fresh_state(&self, trust: crate::trust::TrustPolicy) -> McpState<MockEmbedder> {
        McpState::new(factory(self.store().clone(), trust))
    }
}

/// A session factory over a store-held project: the engine indexes on first
/// open, so a session's first search sees everything.
fn factory(store: Store, trust: crate::trust::TrustPolicy) -> SessionFactory<MockEmbedder> {
    Arc::new(move |_root| {
        let mut engine =
            ProjectEngine::open(&store, SLUG, MockEmbedder::new(), EngineSettings::default())?;
        engine.ensure_indexed(|_| {})?;
        Ok(ProjectSession::new(engine)?.with_trust_policy(trust.clone()))
    })
}

/// [`rig`] with the default trust policy: an import reads `unverified`.
fn rig() -> Rig {
    rig_with_trust(crate::trust::TrustPolicy::new())
}

/// A rig over a store: the `valid-acme-billing` fixture committed as the
/// project's local bundle, `acme-shared` installed as its import, granting
/// `acme-shared` the tier its fixture skill claims.
fn rig_with_trust(trust: crate::trust::TrustPolicy) -> Rig {
    let local = fixture_copy("valid-acme-billing");
    let imported = import_fixture();
    let store = rig_store(local.path(), imported.path());
    let state = McpState::new(factory(store.0.clone(), trust));
    Rig {
        _local: local,
        _imported: imported,
        store,
        state,
    }
}

/// Runs `body` on a fresh rig.
fn with_rig(mut body: impl FnMut(&mut Rig)) {
    body(&mut rig());
}

/// The cwd every rig test passes — the factory ignores it, so a constant stands in.
fn project() -> PathBuf {
    PathBuf::from("/project")
}
