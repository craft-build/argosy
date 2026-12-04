//! Shared fixtures and backend doubles for the MCP integration tests: a real
//! rmcp client over a real rmcp `ServerHandler`, plus local public-trait doubles
//! (the crate's `pub(crate)` doubles are invisible from an integration test).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use argosy::Namespace;
use argosy::context::{ProjectContext, QualifiedConceptId};
use argosy::index::{EmbeddingProvider, EmbeddingUnit, Filter, Index, SearchHit, VectorStore};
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

/// In-memory cosine store over the public [`VectorStore`] trait.
#[derive(Default)]
pub(crate) struct MemVec {
    model_id: Option<String>,
    dimensions: Option<usize>,
    units: HashMap<(QualifiedConceptId, u32), EmbeddingUnit>,
}

pub(crate) fn matches_filter(unit: &EmbeddingUnit, filter: &Filter) -> bool {
    let qid = &unit.concept;
    if let Some(ns) = &filter.namespaces
        && !ns.contains(&qid.namespace)
    {
        return false;
    }
    if let Some(argosies) = &filter.argosies
        && !argosies.contains(&qid.argosy)
    {
        return false;
    }
    if let Some(types) = &filter.concept_types
        && unit
            .meta
            .concept_type
            .as_ref()
            .is_none_or(|t| !types.contains(t))
    {
        return false;
    }
    if let Some(tags) = &filter.tags {
        if tags.is_empty() {
            return false;
        }
        if !tags.iter().any(|t| unit.meta.tags.contains(t)) {
            return false;
        }
    }
    if let Some(language) = &filter.language
        && unit.meta.language.as_deref() != Some(language.as_str())
    {
        return false;
    }
    if let Some(category) = &filter.category
        && unit.meta.category.as_deref() != Some(category.as_str())
    {
        return false;
    }
    true
}

impl VectorStore for MemVec {
    fn model_id(&self) -> Option<&str> {
        self.model_id.as_deref()
    }

    fn set_model_id(&mut self, id: &str) -> Result<()> {
        self.model_id = Some(id.to_string());
        Ok(())
    }

    fn recorded_dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    fn upsert(&mut self, units: &[EmbeddingUnit]) -> Result<()> {
        // Replace each concept's units wholesale, like the sqlite store.
        let replaced: std::collections::HashSet<&QualifiedConceptId> =
            units.iter().map(|u| &u.concept).collect();
        self.units.retain(|(qid, _), _| !replaced.contains(qid));
        for unit in units {
            if self.dimensions.is_none() && !unit.vector.is_empty() {
                self.dimensions = Some(unit.vector.len());
            }
            self.units
                .insert((unit.concept.clone(), unit.chunk_ordinal), unit.clone());
        }
        Ok(())
    }

    fn remove_concept(&mut self, concept: &QualifiedConceptId) -> Result<()> {
        self.units.retain(|(qid, _), _| qid != concept);
        Ok(())
    }

    fn unit_hashes(&self) -> Result<HashMap<QualifiedConceptId, String>> {
        let mut out = HashMap::new();
        for unit in self.units.values() {
            out.insert(unit.concept.clone(), unit.text_hash.clone());
        }
        Ok(out)
    }

    fn clear(&mut self) -> Result<()> {
        self.units.clear();
        self.model_id = None;
        self.dimensions = None;
        Ok(())
    }

    fn search(&self, vector: &[f32], k: usize, filter: &Filter) -> Result<Vec<SearchHit>> {
        let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
        let norm = |a: &[f32]| dot(a, a).sqrt();
        let qnorm = norm(vector);
        let mut hits: Vec<SearchHit> = self
            .units
            .values()
            .filter(|u| matches_filter(u, filter))
            .map(|u| {
                let denom = qnorm * norm(&u.vector);
                let score = if denom > 0.0 {
                    dot(vector, &u.vector) / denom
                } else {
                    0.0
                };
                SearchHit {
                    concept: u.concept.clone(),
                    score,
                    meta: u.meta.clone(),
                    chunk_ordinal: u.chunk_ordinal,
                    heading_path: u.heading_path.clone(),
                    start_line: u.start_line,
                    end_line: u.end_line,
                    passage: u.passage.clone(),
                }
            })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(k);
        Ok(hits)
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

pub(crate) struct Rig {
    pub(crate) _local: TempDir,
    pub(crate) _imported: TempDir,
    /// The cwd passed to tool calls (any root maps to the fixture session).
    pub(crate) cwd: PathBuf,
    pub(crate) state: McpState<FakeEmbedder, MemVec>,
}

pub(crate) fn rig() -> Rig {
    let local = fixture_copy("valid-acme-billing");
    let imported = import_fixture();
    let factory: SessionFactory<FakeEmbedder, MemVec> = {
        let local_root = local.path().to_path_buf();
        let imported_root = imported.path().to_path_buf();
        // Grants the import its claimed tier; an unconfigured import reads `unverified`.
        let trust = argosy::trust::TrustPolicy::from_caps(
            [(
                "acme-shared".to_string(),
                argosy::trust::TrustTier::MachineConfirmed,
            )]
            .into_iter()
            .collect(),
        );
        Arc::new(move |_root| {
            let context = ProjectContext::open(&local_root, [imported_root.clone()])?;
            let mut index = Index::new(FakeEmbedder, MemVec::default());
            index.reconcile(&context)?;
            Ok(ProjectSession::new(context, index).with_trust_policy(trust.clone()))
        })
    };
    Rig {
        cwd: local.path().to_path_buf(),
        _local: local,
        _imported: imported,
        state: McpState::new(factory),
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
