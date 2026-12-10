//! Unit tests for the MCP surface: the rig opens one local fixture argosy
//! (`acme-billing`) plus one imported fixture argosy (`acme-shared`).

mod ask;
mod conflicts;
mod promote;
mod prompts;
mod reports;
mod resources;
mod search;
mod sessions;
mod skills;
mod writes;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tempfile::TempDir;

use super::*;
use crate::LocalArgosy;
use crate::bundle::Namespace;
use crate::concept::Concept;
use crate::context::ProjectContext;
use crate::error::Error;
use crate::index::tests::{MemStore, MockEmbedder};
use crate::index::{EmbeddingProvider, Index};
use crate::package::pack_files;
use crate::store::{Edit, EngineSettings, Expect, Integrity, Pin, ProjectEngine, Store};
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

/// The slug the store arm's project goes by.
const SLUG: &str = "p";

/// Which way a rig's project is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arm {
    /// Argosys in directories, indexed by `Index`.
    Directory,
    /// Argosys in a store, indexed by `ProjectEngine`.
    Store,
}

struct Rig {
    /// The local fixture as a directory: the directory arm's bundle, and what
    /// the store arm committed.
    local: TempDir,
    imported: TempDir,
    /// The store holding the `Store` arm's project, and the scratch dir it is in.
    store: Option<(Store, TempDir)>,
    state: McpState<MockEmbedder, MemStore>,
}

impl Rig {
    fn arm(&self) -> Arm {
        if self.store.is_some() {
            Arm::Store
        } else {
            Arm::Directory
        }
    }

    /// The local bundle's file at `path`, if it has one.
    fn local_bytes(&self, path: &str) -> Option<Vec<u8>> {
        match &self.store {
            Some((store, _)) => crate::StoredArgosy::open(store, SLUG)
                .unwrap()
                .read(path)
                .unwrap(),
            None => fs::read(self.local.path().join(path)).ok(),
        }
    }

    /// Writes straight to the local bundle, outside any session: seeding a
    /// test's starting point.
    fn write_local(&self, namespace: Namespace, id: &crate::ConceptId, concept: &Concept) {
        match &self.store {
            Some((store, _)) => {
                crate::StoredArgosy::open(store, SLUG)
                    .unwrap()
                    .write_concept(namespace, id, concept, Expect::Any)
                    .unwrap();
            }
            None => {
                LocalArgosy::open(self.local.path())
                    .unwrap()
                    .write_concept(namespace, id, concept)
                    .unwrap();
            }
        }
    }

    /// The local bundle's root on disk: the directory arm only.
    fn local_root(&self) -> PathBuf {
        assert!(
            self.store.is_none(),
            "a store-held bundle has no root on disk"
        );
        self.local.path().to_path_buf()
    }

    /// A fresh state over this rig's argosys under a provider `make` builds
    /// for each session: its first session reconciles from scratch.
    fn fresh_state_with<P: EmbeddingProvider>(
        &self,
        make: impl Fn() -> P + Send + Sync + 'static,
    ) -> McpState<P, MemStore> {
        match &self.store {
            Some((store, _)) => {
                let store = store.clone();
                McpState::new(Arc::new(move |_root| {
                    let mut engine =
                        ProjectEngine::open(&store, SLUG, make(), EngineSettings::default())?;
                    engine.ensure_indexed(|_| {})?;
                    ProjectSession::on_store(engine)
                }))
            }
            None => {
                let local = self.local.path().to_path_buf();
                let imported = vec![self.imported.path().to_path_buf()];
                McpState::new(Arc::new(move |_root| {
                    let context = ProjectContext::open(&local, imported.clone())?;
                    let mut index = Index::new(make(), MemStore::new());
                    index.reconcile(&context)?;
                    Ok(ProjectSession::new(context, index))
                }))
            }
        }
    }

    /// A fresh state over this rig's argosys: its first session reconciles
    /// from scratch.
    fn fresh_state(&self, trust: crate::trust::TrustPolicy) -> McpState<MockEmbedder, MemStore> {
        match &self.store {
            Some((store, _)) => McpState::new(store_factory(store.clone(), trust)),
            None => McpState::new(factory_with_trust(
                self.local.path().to_path_buf(),
                vec![self.imported.path().to_path_buf()],
                trust,
            )),
        }
    }
}

/// A session factory over fixed roots: every cwd maps to the same fixture session, freshly
/// opened and cached on first use.
fn factory(local: PathBuf, imported: Vec<PathBuf>) -> SessionFactory<MockEmbedder, MemStore> {
    factory_with_trust(local, imported, crate::trust::TrustPolicy::new())
}

/// [`factory`] with an explicit provenance trust policy.
fn factory_with_trust(
    local: PathBuf,
    imported: Vec<PathBuf>,
    trust: crate::trust::TrustPolicy,
) -> SessionFactory<MockEmbedder, MemStore> {
    Arc::new(move |_root| {
        let context = ProjectContext::open(&local, imported.clone())?;
        let mut index = Index::new(MockEmbedder::new(), MemStore::new());
        index.reconcile(&context)?;
        Ok(ProjectSession::new(context, index).with_trust_policy(trust.clone()))
    })
}

/// [`factory`] over a store-held project: the engine indexes on first open,
/// as the directory arm's `reconcile` does.
fn store_factory(
    store: Store,
    trust: crate::trust::TrustPolicy,
) -> SessionFactory<MockEmbedder, MemStore> {
    Arc::new(move |_root| {
        let mut engine =
            ProjectEngine::open(&store, SLUG, MockEmbedder::new(), EngineSettings::default())?;
        engine.ensure_indexed(|_| {})?;
        Ok(ProjectSession::on_store(engine)?.with_trust_policy(trust.clone()))
    })
}

fn rig() -> Rig {
    rig_with_trust(crate::trust::TrustPolicy::new())
}

/// [`rig`] granting `acme-shared` a configured trust cap — the tier its fixture skill claims.
fn rig_with_trust(trust: crate::trust::TrustPolicy) -> Rig {
    let local = fixture_copy("valid-acme-billing");
    let imported = import_fixture();
    let state = McpState::new(factory_with_trust(
        local.path().to_path_buf(),
        vec![imported.path().to_path_buf()],
        trust,
    ));
    Rig {
        local,
        imported,
        store: None,
        state,
    }
}

/// A rig over a store: the `valid-acme-billing` fixture committed as `SLUG`'s
/// local bundle, `acme-shared` installed as its import.
fn store_rig(trust: crate::trust::TrustPolicy) -> Rig {
    let local = fixture_copy("valid-acme-billing");
    let imported = import_fixture();
    let scratch = tempfile::tempdir().unwrap();
    let store = Store::open(scratch.path().join("store")).unwrap();
    let edits: Vec<Edit> = pack_files(local.path())
        .unwrap()
        .into_iter()
        .map(|file| Edit::Put {
            file,
            expect: Expect::Any,
        })
        .collect();
    store.commit_local_edits(SLUG, edits).unwrap();
    store
        .install_project(
            SLUG,
            "acme-shared",
            Pin {
                url: "https://github.com/acme/shared".to_string(),
                reference: "main".to_string(),
                commit: format!("{:0<40}", "c0ffee"),
                integrity: Integrity::NoSidecar,
            },
            pack_files(imported.path()).unwrap(),
        )
        .unwrap();
    let state = McpState::new(store_factory(store.clone(), trust));
    Rig {
        local,
        imported,
        store: Some((store, scratch)),
        state,
    }
}

/// Runs `body` on a rig per arm, so a test proves both hold the same
/// behaviour; a failure names the arm it failed on.
fn each_rig(body: impl Fn(&mut Rig)) {
    for arm in [Arm::Directory, Arm::Store] {
        let mut rig = match arm {
            Arm::Directory => rig(),
            Arm::Store => store_rig(crate::trust::TrustPolicy::new()),
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&mut rig)));
        if outcome.is_err() {
            panic!("the {arm:?} arm failed; its own panic is above");
        }
    }
}

/// The cwd every rig test passes — the factory ignores it, so a constant stands in.
fn project() -> PathBuf {
    PathBuf::from("/project")
}
