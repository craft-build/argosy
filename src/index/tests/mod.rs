//! Test doubles and fixtures for the index: `MockEmbedder` and `MemStore` prove the
//! provider/store traits with no model and no SQLite. `pub(crate)` so other tests reuse them.

mod chunk;
mod eval;
mod reconcile;
mod sanitize;
mod search;

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use tempfile::TempDir;

use super::*;
use crate::concept::Concept;
use crate::context::ProjectContext;
use crate::error::Error;

// --- Test doubles ---

/// Deterministic provider: every text maps to a normalized 128-dim vector by hashing its tokens.
///
/// Identical texts score 1.0 against each other; overlapping texts score positively.
pub(crate) struct MockEmbedder {
    model_id: String,
    dimension: usize,
    /// `false` simulates a backend whose width is learned on load: it emits
    /// `dimension`-wide vectors but reports `0` until then.
    reports_dimensions: bool,
    embed_calls: Cell<usize>,
    query_embed_calls: Cell<usize>,
}

impl MockEmbedder {
    pub(crate) fn new() -> Self {
        Self::with_model_id("mock-embedder@1")
    }

    /// A provider with a different identity, to simulate model flips.
    pub(crate) fn with_model_id(model_id: &str) -> Self {
        Self {
            model_id: model_id.to_string(),
            dimension: 128,
            reports_dimensions: true,
            embed_calls: Cell::new(0),
            query_embed_calls: Cell::new(0),
        }
    }

    /// Reports `0` from `dimensions()` (like a custom ONNX entry before load).
    pub(crate) fn with_unknown_dimensions(mut self) -> Self {
        self.reports_dimensions = false;
        self
    }

    /// Emits vectors of `dimension` components instead of 128, for the
    /// width a real model has.
    pub(crate) fn with_dimension(mut self, dimension: usize) -> Self {
        self.dimension = dimension;
        self
    }

    pub(crate) fn embed_calls(&self) -> usize {
        self.embed_calls.get()
    }

    pub(crate) fn query_embed_calls(&self) -> usize {
        self.query_embed_calls.get()
    }
}

impl EmbeddingProvider for MockEmbedder {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimensions(&self) -> usize {
        if self.reports_dimensions {
            self.dimension
        } else {
            0
        }
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_calls.set(self.embed_calls.get() + texts.len());
        Ok(texts
            .iter()
            .map(|text| {
                let mut v = vec![0.0f32; self.dimension];
                for token in text.split_whitespace() {
                    // Lowercase and strip punctuation so prose tokens match query tokens.
                    let token = token
                        .trim_matches(|c: char| !c.is_alphanumeric())
                        .to_lowercase();
                    if token.is_empty() {
                        continue;
                    }
                    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                    for byte in token.bytes() {
                        h ^= u64::from(byte);
                        h = h.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    let dim = (h as usize) % self.dimension;
                    let sign = if h >> 63 == 0 { 1.0 } else { -1.0 };
                    let magnitude = 0.5 + ((h >> 22) as f32 / (u64::MAX >> 22) as f32);
                    v[dim] += sign * magnitude;
                }
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm > 0.0 {
                    for x in &mut v {
                        *x /= norm;
                    }
                }
                v
            })
            .collect())
    }

    fn embed_query(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.query_embed_calls
            .set(self.query_embed_calls.get() + texts.len());
        self.embed(texts)
    }
}

/// HashMap-backed store with brute-force cosine search and assertion bookkeeping.
///
/// Implements the filter-then-truncate contract the sqlite backend must match.
pub(crate) struct MemStore {
    model_id: Option<String>,
    dimensions: Option<usize>,
    /// Keyed by concept plus chunk ordinal, so multi-chunk concepts keep every passage.
    units: HashMap<(QualifiedConceptId, u32), EmbeddingUnit>,
    clears: usize,
    removals: Vec<QualifiedConceptId>,
}

impl MemStore {
    pub(crate) fn new() -> Self {
        Self {
            model_id: None,
            dimensions: None,
            units: HashMap::new(),
            clears: 0,
            removals: Vec::new(),
        }
    }

    /// Pretends the store's contents were embedded at `dims` wide (the model-switch guard).
    pub(crate) fn with_recorded_dimensions(mut self, dims: usize) -> Self {
        self.dimensions = Some(dims);
        self
    }

    /// Simulates a store holding vectors whose recorded width was lost.
    pub(crate) fn forget_dimensions_but_keep_units(&mut self) {
        self.dimensions = None;
        if self.units.is_empty() {
            let qid = QualifiedConceptId {
                argosy: "local".into(),
                namespace: Namespace::Document,
                id: "document/arch.md".parse().unwrap(),
            };
            self.units.insert(
                (qid.clone(), 0),
                EmbeddingUnit {
                    concept: qid,
                    vector: vec![0.0; 128],
                    text_hash: String::new(),
                    chunk_ordinal: 0,
                    meta: UnitMeta::default(),
                    heading_path: String::new(),
                    start_line: 0,
                    end_line: 0,
                    passage: String::new(),
                },
            );
        }
    }
}

impl VectorStore for MemStore {
    fn model_id(&self) -> Option<&str> {
        self.model_id.as_deref()
    }

    fn recorded_dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    fn set_model_id(&mut self, id: &str) -> Result<()> {
        self.model_id = Some(id.to_string());
        Ok(())
    }

    fn upsert(&mut self, units: &[EmbeddingUnit]) -> Result<()> {
        for unit in units {
            if self.dimensions.is_none() && !unit.vector.is_empty() {
                self.dimensions = Some(unit.vector.len());
            }
        }
        // Replace each concept's units wholesale, like the sqlite store.
        let replaced: std::collections::HashSet<&QualifiedConceptId> =
            units.iter().map(|u| &u.concept).collect();
        self.units.retain(|(qid, _), _| !replaced.contains(qid));
        for unit in units {
            self.units
                .insert((unit.concept.clone(), unit.chunk_ordinal), unit.clone());
        }
        Ok(())
    }

    fn remove_concept(&mut self, concept: &QualifiedConceptId) -> Result<()> {
        self.removals.push(concept.clone());
        self.units.retain(|(qid, _), _| qid != concept);
        Ok(())
    }

    fn unit_hashes(&self) -> Result<HashMap<QualifiedConceptId, String>> {
        Ok(self
            .units
            .values()
            .map(|unit| (unit.concept.clone(), unit.text_hash.clone()))
            .collect())
    }

    fn clear(&mut self) -> Result<()> {
        self.units.clear();
        self.model_id = None;
        self.dimensions = None;
        self.clears += 1;
        Ok(())
    }

    fn search(&self, vector: &[f32], k: usize, filter: &Filter) -> Result<Vec<SearchHit>> {
        let cosine = |a: &[f32], b: &[f32]| -> f32 {
            let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
            for (x, y) in a.iter().zip(b) {
                dot += x * y;
                na += x * x;
                nb += y * y;
            }
            if na == 0.0 || nb == 0.0 {
                0.0
            } else {
                dot / (na.sqrt() * nb.sqrt())
            }
        };
        let mut hits: Vec<SearchHit> = self
            .units
            .values()
            .filter(|unit| filter_matches(unit, filter))
            .map(|unit| SearchHit {
                concept: unit.concept.clone(),
                score: cosine(vector, &unit.vector),
                meta: unit.meta.clone(),
                chunk_ordinal: unit.chunk_ordinal,
                heading_path: unit.heading_path.clone(),
                start_line: unit.start_line,
                end_line: unit.end_line,
                passage: unit.passage.clone(),
            })
            .collect();
        // Descending similarity; ties keep walk order — the store never sees precedence.
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(k);
        Ok(hits)
    }
}

fn filter_matches(unit: &EmbeddingUnit, filter: &Filter) -> bool {
    if let Some(namespaces) = &filter.namespaces
        && !namespaces.contains(&unit.concept.namespace)
    {
        return false;
    }
    if let Some(argosies) = &filter.argosies
        && !argosies.contains(&unit.concept.argosy)
    {
        return false;
    }
    if let Some(types) = &filter.concept_types
        && !types
            .iter()
            .any(|t| unit.meta.concept_type.as_deref() == Some(t.as_str()))
    {
        return false;
    }
    if let Some(tags) = &filter.tags
        && !tags.iter().any(|t| unit.meta.tags.contains(t))
    {
        return false;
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

// --- Fixtures ---

/// Writes a minimal openable argosy (manifest + the given files) into a fresh tempdir.
///
/// Each entry of `files` is `(bundle-relative path, file content)`.
pub(crate) fn make_argosy(name: &str, files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let manifest = format!(
        "---\ntype: Argosy Manifest\nname: {name}\nargosy_version: \"0.3.1\"\n---\n# {name}\n"
    );
    write_file(dir.path(), "argosy.md", &manifest);
    for (rel, content) in files {
        write_file(dir.path(), rel, content);
    }
    dir
}

pub(crate) fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

const DOC_ARCH: &str = "---\ntype: Note\ndescription: The architecture.\ntags: [design, rust]\n---\nThe service architecture.\n";
const SKILL_DEPLOY: &str =
    "---\ntype: Skill\ndescription: Deploy the service.\n---\nDeploy steps.\n";
const MEMORY_GOTCHAS: &str =
    "---\ntype: Note\ndescription: Build gotchas.\ntags: [build]\n---\nCargo needs a lockfile.\n";
const RULE_CASE: &str = "---\ntype: Styleguide Rule\ndescription: Naming case.\nlanguage: rust\ncategory: naming\ntags: [style]\n---\n## Good\n```\nfoo\n```\n";
const DOC_LOCKING: &str = "---\ntype: Note\ndescription: Database locking.\ntags: [database]\n---\nLock ordering and retries.\n";

/// The standard fixture: one concept per default namespace, plus an imported argosy whose
/// `memory/` entry the default walk must skip.
pub(crate) fn fixture() -> (TempDir, TempDir, ProjectContext) {
    let local = make_argosy(
        "local",
        &[
            ("document/arch.md", DOC_ARCH),
            ("skill/deploy.md", SKILL_DEPLOY),
            ("memory/gotchas.md", MEMORY_GOTCHAS),
            ("styleguide/rust/naming/case.md", RULE_CASE),
        ],
    );
    let imported = make_argosy(
        "vendor",
        &[
            ("document/locking.md", DOC_LOCKING),
            ("memory/vendor-notes.md", MEMORY_GOTCHAS),
        ],
    );
    let ctx = ProjectContext::open(local.path(), [imported.path().to_path_buf()]).unwrap();
    (local, imported, ctx)
}

fn fresh_index() -> Index<MockEmbedder, MemStore> {
    Index::new(MockEmbedder::new(), MemStore::new())
}
