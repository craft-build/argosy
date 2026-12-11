//! Shared fixtures and backend doubles for the MCP integration tests: a real
//! rmcp client over a real rmcp `ServerHandler`, plus local public-trait doubles
//! (the crate's `pub(crate)` doubles are invisible from an integration test).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use argosy::Namespace;
use argosy::index::EmbeddingProvider;
use argosy::mcp::{McpState, ProjectSession, SessionFactory};
use argosy::{Concept, LocalArgosy, Result};
use tempfile::TempDir;

pub(crate) const DIM: usize = 64;

/// Deterministic token-bucket embedder: normalized tokens hash into dimensions.
///
/// Overlapping texts score positively under cosine similarity.
pub(crate) struct FakeEmbedder;

impl FakeEmbedder {
    fn embed_one(text: &str) -> Vec<f32> {
        let mut v = vec![0f32; DIM];
        let normalized: String = text
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        for token in normalized.split_whitespace() {
            let mut hash: u32 = 0x811c_9dc5;
            for byte in token.bytes() {
                hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
            }
            v[(hash as usize) % DIM] += 1.0;
        }
        v
    }
}

impl EmbeddingProvider for FakeEmbedder {
    fn model_id(&self) -> &str {
        "fake-embedder@1"
    }

    fn dimensions(&self) -> usize {
        DIM
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| Self::embed_one(t)).collect())
    }
}

/// Copies a shared fixture into a fresh tempdir: tests must never mutate `tests/fixtures/`.
pub(crate) fn fixture_copy(name: &str) -> TempDir {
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
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let dst = tempfile::tempdir().unwrap();
    copy_dir_all(&src, dst.path());
    dst
}

/// An imported argosy with one `machine-confirmed` skill.
pub(crate) fn import_fixture() -> TempDir {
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

/// The slug the rig's project goes by in its store.
pub(crate) const SLUG: &str = "p";

/// The commit the rig's import is pinned to.
pub(crate) fn import_commit() -> String {
    format!("{:0>40}", "c0ffee")
}

pub(crate) struct Rig {
    /// The scratch directory: the store's parent, kept alive for the test.
    pub(crate) _scratch: TempDir,
    /// The store holding the rig's project; the code-tool tests write to it.
    #[allow(dead_code)] // unread in a build without `code-tools`
    pub(crate) store: argosy::store::Store,
    /// The cwd passed to tool calls (any root maps to the fixture session).
    pub(crate) cwd: PathBuf,
    pub(crate) state: McpState<FakeEmbedder>,
}

/// The fixture's files, as the store holds them.
fn edits(dir: &Path) -> Vec<argosy::store::Edit> {
    use argosy::store::{Edit, Expect};
    argosy::package::pack_files(dir)
        .unwrap()
        .into_iter()
        .map(|file| Edit::Put {
            file,
            expect: Expect::Any,
        })
        .collect()
}

/// A store holding the rig's project: `valid-acme-billing` committed as its
/// local bundle, `acme-shared` installed as its import.
pub(crate) fn rig_store(scratch: &TempDir) -> argosy::store::Store {
    use argosy::store::{Integrity, Pin, Store};
    let store = Store::open(scratch.path().join("store")).unwrap();
    store
        .commit_local_edits(SLUG, edits(fixture_copy("valid-acme-billing").path()))
        .unwrap();
    store
        .install_project(
            SLUG,
            "acme-shared",
            Pin {
                url: "https://github.com/acme/shared".to_string(),
                reference: "main".to_string(),
                commit: import_commit(),
                integrity: Integrity::NoSidecar,
            },
            argosy::package::pack_files(import_fixture().path()).unwrap(),
        )
        .unwrap();
    store
}

pub(crate) fn rig() -> Rig {
    use argosy::store::{EngineSettings, ProjectEngine};
    let scratch = tempfile::tempdir().unwrap();
    let store = rig_store(&scratch);
    // Grants the import its claimed tier; an unconfigured import reads `unverified`.
    let trust = argosy::trust::TrustPolicy::from_caps(
        [(
            "acme-shared".to_string(),
            argosy::trust::TrustTier::MachineConfirmed,
        )]
        .into_iter()
        .collect(),
    );
    let opened = store.clone();
    let factory: SessionFactory<FakeEmbedder> = Arc::new(move |_root| {
        let mut engine =
            ProjectEngine::open(&opened, SLUG, FakeEmbedder, EngineSettings::default())?;
        engine.ensure_indexed(|_| {})?;
        Ok(ProjectSession::new(engine)?.with_trust_policy(trust.clone()))
    });
    Rig {
        cwd: scratch.path().join("project"),
        state: McpState::new(factory),
        store,
        _scratch: scratch,
    }
}

pub(crate) fn call(name: &str, arguments: serde_json::Value) -> rmcp::model::CallToolRequestParams {
    let mut params = rmcp::model::CallToolRequestParams::new(name.to_string());
    params.arguments = Some(arguments.as_object().expect("object args").clone());
    params
}

/// Unwraps a completed tool result; this server never emits MRTR task/input outcomes.
pub(crate) fn complete(response: rmcp::model::CallToolResponse) -> rmcp::model::CallToolResult {
    match response {
        rmcp::model::CallToolResponse::Complete(result) => result,
        other => panic!("expected a complete result, got {other:?}"),
    }
}

pub(crate) fn structured(result: &rmcp::model::CallToolResult) -> serde_json::Value {
    result
        .structured_content
        .clone()
        .expect("structured output present")
}

/// Serves rmcp's minimal client over `io` as a protocol `2026-07-28` peer.
///
/// That revision replaced the `initialize` handshake with `server/discover`,
/// and rmcp strips the SEP-2549 cache hints from results sent to a peer still
/// on the handshake — so tests asserting `ttlMs`/`cacheScope` must connect
/// this way, never through `ServiceExt::serve`.
pub(crate) async fn modern_client(
    io: tokio::io::DuplexStream,
) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    use rmcp::{ClientLifecycleMode, ClientServiceExt};

    ().serve_with_lifecycle(
        io,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
        },
    )
    .await
    .expect("discover handshake on 2026-07-28")
}
