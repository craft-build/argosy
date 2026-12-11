//! The project engine's lifecycle: open, ensure, edit, delete, a model flip,
//! and the plan's gates — no embedding for a second project, one embedding per
//! passage across two processes, and content that stays searchable when the
//! model fails.

use std::cell::Cell;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::*;
use crate::bundle::{Argosy, Namespace};
use crate::context::QualifiedConceptId;
use crate::error::{Error, Result as IndexResult};
use crate::index::chunk::ChunkConfig;
use crate::index::tests::{MockEmbedder, fixture, make_argosy, write_file};
use crate::index::{EmbeddingProvider, Filter, Query, SearchHit, hybrid_fetch_k};
use crate::package::pack_files;

/// The slug every test's project goes by.
pub(super) const SLUG: &str = "p";

// --- Fixtures ---

/// A bundle manifest naming the argosy `name`.
pub(super) fn manifest(name: &str) -> String {
    format!("---\ntype: Argosy Manifest\nname: {name}\nargosy_version: \"0.3.1\"\n---\n# {name}\n")
}

/// Writes `dir`'s files as `slug`'s local bundle.
pub(super) fn put_all(store: &Store, slug: &str, dir: impl AsRef<Path>) {
    let edits: Vec<Edit> = pack_files(dir.as_ref())
        .unwrap()
        .into_iter()
        .map(|file| Edit::Put {
            file,
            expect: Expect::Any,
        })
        .collect();
    store.commit_local_edits(slug, edits).unwrap();
}

/// The fixture's bundles in a store: `local` as `SLUG`'s own, `vendor` as its
/// import.
pub(super) fn install(store: &Store, local: &TempDir, imported: &TempDir) {
    put_all(store, SLUG, local);
    store
        .install_project(
            SLUG,
            "vendor",
            pinned(""),
            pack_files(imported.path()).unwrap(),
        )
        .unwrap();
}

/// A project holding the fixture, and the store it is in.
pub(super) fn project() -> (Scratch, TempDir, TempDir) {
    let scratch = Scratch::new();
    let (local, imported, _ctx) = fixture();
    install(&scratch.store(), &local, &imported);
    (scratch, local, imported)
}

pub(super) fn open<P: EmbeddingProvider>(store: &Store, provider: P) -> ProjectEngine<P> {
    ProjectEngine::open(store, SLUG, provider, EngineSettings::default()).unwrap()
}

pub(super) fn with_mock(store: &Store) -> ProjectEngine<MockEmbedder> {
    open(store, MockEmbedder::new())
}

pub(super) fn ensure<P: EmbeddingProvider>(engine: &mut ProjectEngine<P>) -> EnsureReport {
    engine.ensure_indexed(|_| {}).unwrap()
}

/// The vectors segment the mock model's engine builds.
pub(super) fn vectors_spec(model: &str) -> IndexSpec {
    IndexSpec {
        identity: ModelIdentity::simple(model),
        mode: IndexMode::Vectors,
        chunker: ChunkConfig::default().identity(),
    }
}

/// Where a build of the local bundle keeps its finished batches.
fn journal<P: EmbeddingProvider>(store: &Store, engine: &ProjectEngine<P>) -> PathBuf {
    let pack = engine.snapshot().project.local.unwrap().pack;
    store
        .project_dir(SLUG)
        .unwrap()
        .join("index")
        .join(IndexSegment::partial_name(
            pack,
            &vectors_spec("mock-embedder@1"),
        ))
}

// --- Edits ---

/// Rewrites `files` in the local bundle and commits them.
pub(super) fn edit(store: &Store, local: &TempDir, files: &[(&str, &str)]) {
    for (path, text) in files {
        write_file(local.path(), path, text);
    }
    let edits = files
        .iter()
        .map(|(path, text)| put(path, text, Expect::Any))
        .collect();
    store.commit_local_edits(SLUG, edits).unwrap();
}

pub(super) fn add(store: &Store, local: &TempDir, path: &str, text: &str) {
    edit(store, local, &[(path, text)]);
}

pub(super) fn delete(store: &Store, local: &TempDir, path: &str) {
    fs::remove_file(local.path().join(path)).unwrap();
    let edit = Edit::Delete {
        path: path.to_string(),
        expect: Expect::Any,
    };
    store.commit_local_edits(SLUG, vec![edit]).unwrap();
}

/// `count` extra documents, one passage each, written and committed.
fn add_many(store: &Store, local: &TempDir, prefix: &str, count: usize) {
    let files: Vec<(String, String)> = (0..count)
        .map(|n| {
            (
                format!("document/{prefix}-{n}.md"),
                format!("---\ntype: Note\n---\n{prefix} document {n}.\n"),
            )
        })
        .collect();
    for (path, text) in &files {
        write_file(local.path(), path, text);
    }
    let edits = files
        .iter()
        .map(|(path, text)| put(path, text, Expect::Any))
        .collect();
    store.commit_local_edits(SLUG, edits).unwrap();
}

/// A concept long enough to split under the default budget.
fn long_concept() -> String {
    let filler = "word ".repeat(90);
    format!(
        "---\ntype: Note\ndescription: A long architecture note.\n---\n\
         # Architecture\n\nIntro prose.\n\n\
         ## Ingestion\n\n{filler}\n\n\
         ### Retries\n\n{filler}\n\n\
         ## Storage\n\n{filler}\n"
    )
}

// --- Reading ---

pub(super) fn status_of<P: EmbeddingProvider>(engine: &mut ProjectEngine<P>) -> EngineStatus {
    engine.status().unwrap()
}

pub(super) fn bundle<'a>(status: &'a EngineStatus, name: &str) -> &'a BundleStatus {
    status
        .bundles
        .iter()
        .find(|bundle| bundle.name == name)
        .unwrap_or_else(|| panic!("no bundle {name:?} in {:?}", names(status)))
}

pub(super) fn names(status: &EngineStatus) -> Vec<&str> {
    status
        .bundles
        .iter()
        .map(|bundle| bundle.name.as_str())
        .collect()
}

pub(super) fn search<P: EmbeddingProvider>(
    engine: &mut ProjectEngine<P>,
    text: &str,
) -> Vec<SearchHit> {
    engine.search(&Query::unscoped(text, 10)).unwrap()
}

/// What identifies a hit, with its score.
pub(super) fn keyed(hits: &[SearchHit]) -> Vec<(String, Namespace, String, u32, f32)> {
    hits.iter()
        .map(|hit| {
            (
                hit.concept.argosy.clone(),
                hit.concept.namespace.clone(),
                hit.concept.id.to_string(),
                hit.chunk_ordinal,
                hit.score,
            )
        })
        .collect()
}

/// The lexical leg's hits, as the engine maps them.
pub(super) fn lexical_hits<P: EmbeddingProvider>(
    engine: &mut ProjectEngine<P>,
    text: &str,
) -> Vec<SearchHit> {
    let visible = engine.visible();
    let hits = lexical_leg(text, &visible, hybrid_fetch_k(10), &Filter::default());
    engine.hits_of(hits).unwrap()
}

/// Every `(argosy, namespace)` pair with a passage in the loaded segments.
fn indexed(engine: &ProjectEngine<impl EmbeddingProvider>) -> Vec<(String, Namespace)> {
    let mut out: Vec<_> = engine
        .visible()
        .iter()
        .flat_map(|shown| {
            shown.segment.passages().iter().map(move |passage| {
                (
                    shown.argosy.to_string(),
                    Namespace::from_dir_name(passage.path.split('/').next().unwrap_or_default()),
                )
            })
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

// --- Test doubles ---

/// A `MockEmbedder` whose `embed` fails on the `fail_on`-th call. Queries
/// still embed: a session keeps searching while its model refuses documents.
pub(super) struct Failing {
    inner: MockEmbedder,
    calls: Cell<usize>,
    fail_on: Cell<usize>,
}

impl Failing {
    pub(super) fn new(fail_on: usize) -> Self {
        Self {
            inner: MockEmbedder::new(),
            calls: Cell::new(0),
            fail_on: Cell::new(fail_on),
        }
    }

    fn embedded(&self) -> usize {
        self.inner.embed_calls()
    }
}

impl EmbeddingProvider for Failing {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn dimensions(&self) -> usize {
        self.inner.dimensions()
    }

    fn embed(&self, texts: &[String]) -> IndexResult<Vec<Vec<f32>>> {
        let call = self.calls.get() + 1;
        self.calls.set(call);
        if call == self.fail_on.get() {
            return Err(Error::Index {
                reason: "simulated embedding failure".to_string(),
            });
        }
        self.inner.embed(texts)
    }

    fn embed_query(&self, texts: &[String]) -> IndexResult<Vec<Vec<f32>>> {
        self.inner.embed_query(texts)
    }
}

/// A `MockEmbedder` that takes its time over each batch, so two processes
/// building one project overlap.
struct Slow {
    inner: MockEmbedder,
}

impl EmbeddingProvider for Slow {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn dimensions(&self) -> usize {
        self.inner.dimensions()
    }

    fn embed(&self, texts: &[String]) -> IndexResult<Vec<Vec<f32>>> {
        thread::sleep(Duration::from_millis(300));
        self.inner.embed(texts)
    }

    fn embed_query(&self, texts: &[String]) -> IndexResult<Vec<Vec<f32>>> {
        self.inner.embed_query(texts)
    }
}

// --- Status ---

#[test]
fn status_after_ensure_is_complete() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    let status = status_of(&mut engine);
    assert!(status.complete, "{status:?}");
    assert_eq!(status.model_id, "mock-embedder@1");
    assert!(status.excluded.is_empty());
    assert_eq!(names(&status), ["local", "vendor"]);
    let local = bundle(&status, "local");
    assert_eq!(
        (local.concepts, local.passages, local.state),
        (4, 4, IndexState::Vectors)
    );
    assert_eq!(local.origin, Origin::Local);
    assert_eq!(local.pack, engine.snapshot().project.local.unwrap().pack);
    let vendor = bundle(&status, "vendor");
    assert_eq!(
        (vendor.concepts, vendor.passages, vendor.state),
        (1, 1, IndexState::Vectors)
    );
    assert_eq!(vendor.origin, Origin::Project);
}

#[test]
fn status_after_edits_names_the_bundles_to_build() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    edit(
        &store,
        &local,
        &[
            ("memory/gotchas.md", "Edited build notes.\n"),
            (
                "document/new-note.md",
                "---\ntype: Note\n---\nA new note.\n",
            ),
        ],
    );
    delete(&store, &local, "skill/deploy.md");
    let embedded = engine.provider().embed_calls();

    let status = status_of(&mut engine);
    assert!(!status.complete);
    let to_build = bundle(&status, "local");
    assert_eq!(
        to_build.state,
        IndexState::Missing,
        "the edited bundle is the one to build"
    );
    assert_eq!((to_build.concepts, to_build.passages), (0, 0));
    assert_eq!(
        to_build.pack,
        store.snapshot(SLUG).unwrap().project.local.unwrap().pack
    );
    assert_eq!(bundle(&status, "vendor").state, IndexState::Vectors);
    assert_eq!(
        engine.provider().embed_calls(),
        embedded,
        "status embeds nothing"
    );
    assert_eq!(engine.provider().query_embed_calls(), 0);

    let report = ensure(&mut engine);
    assert_eq!(report.built, ["local"]);
    assert_eq!(report.unchanged, 1);
    let status = status_of(&mut engine);
    assert!(status.complete);
    assert_eq!(bundle(&status, "local").concepts, 4);
}

#[test]
fn status_under_another_model_says_nothing_is_indexed() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let mut first = with_mock(&store);
    ensure(&mut first);

    let mut second = open(&store, MockEmbedder::with_model_id("mock-embedder@2"));
    let status = status_of(&mut second);
    assert!(!status.complete);
    assert_eq!(status.model_id, "mock-embedder@2");
    assert!(
        status
            .bundles
            .iter()
            .all(|bundle| bundle.state == IndexState::LexicalOnly),
        "the first model's vectors are nobody else's: {:?}",
        status.bundles
    );

    ensure(&mut second);
    let status = status_of(&mut second);
    assert!(status.complete);
    assert_eq!(first.provider().embed_calls(), 5);
    assert_eq!(second.provider().embed_calls(), 5);
}

// --- Building ---

#[test]
fn progress_reports_each_builds_batches_and_only_what_changed() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let (local, imported, _ctx) = fixture();
    for n in 0..62 {
        write_file(
            local.path(),
            &format!("document/extra-{n}.md"),
            &format!("---\ntype: Note\n---\nExtra document {n}.\n"),
        );
    }
    put_all(&store, SLUG, &local);
    store
        .install_project(
            SLUG,
            "vendor",
            pinned(""),
            pack_files(imported.path()).unwrap(),
        )
        .unwrap();

    let mut engine = with_mock(&store);
    let mut events = Vec::new();
    let report = engine
        .ensure_indexed(|at| events.push((at.done, at.total)))
        .unwrap();
    assert_eq!(report.built, ["local", "vendor"]);
    assert_eq!(report.passages, 67);
    assert_eq!(report.embedded, 67);
    // Per build, after each batch, with no leading zero.
    assert_eq!(events, [(32, 66), (64, 66), (66, 66), (1, 1)]);
    assert_eq!(engine.provider().embed_calls(), 67);

    events.clear();
    let report = engine
        .ensure_indexed(|at| events.push((at.done, at.total)))
        .unwrap();
    assert_eq!(events, [], "a no-op ensure reports nothing");
    assert!(report.built.is_empty());
    assert_eq!(report.unchanged, 2);
    assert_eq!(engine.provider().embed_calls(), 67);

    edit(
        &store,
        &local,
        &[("document/extra-0.md", "Changed document.\n")],
    );
    events.clear();
    let report = engine
        .ensure_indexed(|at| events.push((at.done, at.total)))
        .unwrap();
    assert_eq!(events, [(1, 1)]);
    assert_eq!(report.built, ["local"]);
    assert_eq!(report.unchanged, 1);
    assert_eq!(engine.provider().embed_calls(), 68);
}

#[test]
fn an_interrupted_build_is_reported_and_resumes_without_embedding_twice() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    let mut engine = open(&store, Failing::new(usize::MAX));
    ensure(&mut engine);
    add_many(&store, &local, "new", 35);

    // The first batch lands; the model fails on the second.
    engine.provider().fail_on.set(4);
    let mut events = Vec::new();
    let report = engine
        .ensure_indexed(|at| events.push((at.done, at.total)))
        .unwrap();
    assert_eq!(events, [(32, 35)], "only committed batches are reported");
    assert!(report.built.is_empty());
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].bundle, "local");
    assert!(
        report.errors[0]
            .reason
            .contains("simulated embedding failure"),
        "{}",
        report.errors[0].reason
    );
    assert_eq!(report.lexical_only, ["local"]);
    assert_eq!(report.unchanged, 1);
    assert_eq!(engine.provider().embedded(), 37);
    let status = status_of(&mut engine);
    assert_eq!(
        (
            bundle(&status, "local").state,
            bundle(&status, "local").passages
        ),
        (IndexState::LexicalOnly, 39),
        "every new document is searchable by BM25 meanwhile"
    );
    assert_eq!(bundle(&status, "vendor").state, IndexState::Vectors);
    let journal = journal(&store, &engine);
    assert!(journal.exists(), "finished batches are kept");

    engine.provider().fail_on.set(usize::MAX);
    events.clear();
    let report = engine
        .ensure_indexed(|at| events.push((at.done, at.total)))
        .unwrap();
    assert_eq!(report.built, ["local"]);
    assert_eq!(report.embedded, 3, "only the texts the journal lacks");
    assert_eq!(events, [(3, 3)]);
    assert!(report.errors.is_empty());
    assert!(report.lexical_only.is_empty());
    assert_eq!(engine.provider().embedded(), 40);
    assert!(
        !journal.exists(),
        "the journal goes once the segment is in place"
    );
    let status = status_of(&mut engine);
    assert!(status.complete);
    assert_eq!(bundle(&status, "local").passages, 39);
}

#[test]
fn first_ensure_indexes_every_default_namespace_concept_and_records_the_model() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);

    let report = ensure(&mut engine);
    assert_eq!(report.built, ["local", "vendor"]);
    assert_eq!(
        (report.unchanged, report.passages, report.embedded),
        (0, 5, 5)
    );
    assert_eq!(report.model_id, "mock-embedder@1");
    assert!(report.lexical_only.is_empty() && report.errors.is_empty());

    // Four local concepts, one per namespace, plus vendor's locking; vendor's
    // memory/ is skipped by the default walk.
    assert_eq!(
        indexed(&engine),
        [
            ("local".to_string(), Namespace::Document),
            ("local".to_string(), Namespace::Skill),
            ("local".to_string(), Namespace::Memory),
            ("local".to_string(), Namespace::Styleguide),
            ("vendor".to_string(), Namespace::Document),
        ]
    );
}

#[test]
fn a_second_ensure_with_no_changes_builds_and_embeds_nothing() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);
    ensure(&mut engine);
    let before = engine.provider().embed_calls();

    let report = ensure(&mut engine);
    assert!(report.built.is_empty());
    assert_eq!(report.unchanged, 2);
    assert_eq!((report.passages, report.embedded), (0, 0));
    assert!(report.warnings.is_empty());
    assert_eq!(
        engine.provider().embed_calls(),
        before,
        "NFR-4: an unchanged concept costs one hash, never an embed"
    );
}

#[test]
fn editing_one_concept_reembeds_only_its_changed_passages_and_deleting_removes_them() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    edit(
        &store,
        &local,
        &[(
            "memory/gotchas.md",
            "---\ntype: Note\ndescription: Build gotchas.\ntags: [build]\n---\nCargo needs a \
             workspace.\n",
        )],
    );
    let report = ensure(&mut engine);
    assert_eq!(
        report.built,
        ["local"],
        "IDX-11: only the changed concept is stale"
    );
    assert_eq!(report.unchanged, 1);
    assert_eq!(
        report.embedded, 1,
        "the rest is lent by the segment this one replaces"
    );
    let status = status_of(&mut engine);
    assert_eq!(bundle(&status, "local").passages, 4);
    let qid = QualifiedConceptId::from_uri("argosy://local/memory/gotchas").unwrap();
    let hits = search(&mut engine, "Cargo workspace build gotchas");
    let hit = hits
        .iter()
        .find(|hit| hit.concept == qid)
        .expect("the edited concept is indexed");
    assert!(hit.passage.contains("workspace"), "{}", hit.passage);
    assert!(!hit.passage.contains("lockfile"));

    delete(&store, &local, "memory/gotchas.md");
    let report = ensure(&mut engine);
    assert_eq!(report.built, ["local"]);
    assert_eq!(report.embedded, 0);
    let status = status_of(&mut engine);
    assert_eq!(bundle(&status, "local").passages, 3);
    let hits = search(&mut engine, "Cargo lockfile build gotchas");
    assert!(
        hits.iter().all(|hit| hit.concept != qid),
        "a deleted concept must disappear from search"
    );
}

#[test]
fn flipping_the_model_rebuilds_every_bundle_and_lends_nothing_from_the_old_one() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let mut first = with_mock(&store);
    ensure(&mut first);

    let mut second = open(&store, MockEmbedder::with_model_id("mock-embedder@2"));
    let mut events = Vec::new();
    let report = second
        .ensure_indexed(|at| events.push((at.done, at.total)))
        .unwrap();
    assert_eq!(
        report.built,
        ["local", "vendor"],
        "IDX-12: every bundle is stale under the new identity"
    );
    assert_eq!(
        (report.unchanged, report.passages, report.embedded),
        (0, 5, 5)
    );
    assert_eq!(events, [(4, 4), (1, 1)]);
    assert_eq!(report.model_id, "mock-embedder@2");
    let status = status_of(&mut second);
    assert!(status.complete);
    assert_eq!(status.model_id, "mock-embedder@2");

    // Old and new vectors never interleave: each engine searches on its own.
    assert_eq!(first.provider().embed_calls(), 5);
    assert!(!search(&mut second, "architecture").is_empty());
    assert!(!search(&mut first, "architecture").is_empty());
    // Both models' segments sit side by side, with the one lexical-only file.
    assert_eq!(
        files_in(&store.project_dir(SLUG).unwrap().join("index"), "idx").len(),
        3
    );
    assert_eq!(files_in(&store.shared().join("index"), "idx").len(), 3);
}

// --- Multi-passage concepts ---

#[test]
fn a_long_concept_indexes_every_passage_and_counts_them() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    add(&store, &local, "document/long.md", &long_concept());
    let mut engine = with_mock(&store);

    let report = ensure(&mut engine);
    let status = status_of(&mut engine);
    let (local, vendor) = (bundle(&status, "local"), bundle(&status, "vendor"));
    assert_eq!(local.concepts, 5, "five fixture concepts plus the long one");
    assert!(
        local.passages > 5,
        "the long concept expanded into several passages: {status:?}"
    );
    assert_eq!(report.passages, local.passages + vendor.passages);
}

#[test]
fn a_long_concept_is_retrievable_past_its_first_paragraph() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    add(
        &store,
        &local,
        "document/long.md",
        &format!(
            "---\ntype: Note\n---\n# Architecture\n\nIntro.\n\n## Early\n\n{}\n\n## Late \
             Section\n\nquasar telemetry handshake protocol\n",
            "word ".repeat(200)
        ),
    );
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    let hits = search(&mut engine, "quasar telemetry handshake");
    let top = hits.first().expect("the tail passage is retrievable");
    assert_eq!(top.concept.id.as_str(), "document/long");
    assert!(
        top.passage.contains("quasar telemetry"),
        "the hit is the passage, not the concept head: {}",
        top.passage
    );
    assert_eq!(top.heading_path, "Architecture › Late Section");
    assert!(top.start_line > 1);
    assert!(top.end_line >= top.start_line);
}

#[test]
fn editing_one_section_reembeds_only_the_concept_holding_it() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    add(&store, &local, "document/long.md", &long_concept());
    let mut engine = with_mock(&store);
    ensure(&mut engine);
    let embedded = engine.provider().embed_calls();

    // Same length, different words: the passage's hash must still change.
    let edited = long_concept().replace("## Storage", "## Persistence");
    edit(&store, &local, &[("document/long.md", &edited)]);
    let report = ensure(&mut engine);

    assert_eq!(
        report.built,
        ["local"],
        "IDX-11 holds at concept granularity"
    );
    assert_eq!(report.unchanged, 1);
    assert!(
        report.embedded > 0 && report.embedded < report.passages,
        "the changed concept re-embedded its changed passages, and nothing else: {report:?}"
    );
    assert!(engine.provider().embed_calls() > embedded);
}

#[test]
fn deleting_a_long_concept_removes_every_passage() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    add(&store, &local, "document/long.md", &long_concept());
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    delete(&store, &local, "document/long.md");
    let report = ensure(&mut engine);
    assert_eq!(report.built, ["local"]);
    assert_eq!(bundle(&status_of(&mut engine), "local").passages, 4);
    let hits = search(&mut engine, "quasar");
    assert!(
        hits.iter()
            .all(|hit| hit.concept.id.as_str() != "document/long"),
        "no orphan passage"
    );
}

// --- Stripped invisible characters ---

#[test]
fn ensure_flags_stripped_concepts_once_and_leaves_the_pack_as_written() {
    let scratch = Scratch::new();
    let store = scratch.store();
    const POISONED: &str = concat!(
        "---\ntype: Note\ndescription: The \u{200B}architecture.\n---\n",
        "The service \u{2063}architecture.\n"
    );
    let local = make_argosy("local", &[("document/poisoned.md", POISONED)]);
    put_all(&store, SLUG, &local);
    let mut engine = with_mock(&store);

    let report = ensure(&mut engine);
    assert_eq!(report.warnings.len(), 1, "one line per poisoned concept");
    let warning = &report.warnings[0];
    assert!(
        warning.starts_with("argosy://local/document/poisoned: stripped 2 invisible"),
        "names the concept and the count: {warning}"
    );
    assert!(
        warning.contains("the on-disk file is unchanged"),
        "says what stripping does not touch: {warning}"
    );
    // Only the indexed text changed.
    let pack = &engine.snapshot().bundles[0].pack;
    assert_eq!(
        pack.read("document/poisoned.md").unwrap(),
        POISONED.as_bytes(),
        "the pack holds the payload as written"
    );

    let again = ensure(&mut engine);
    assert!(again.warnings.is_empty(), "got {:?}", again.warnings);
    assert_eq!(again.unchanged, 1);
}

// --- What the plan calls "done when" ---

#[test]
fn a_second_project_a_shared_import_and_a_reopen_embed_nothing() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let (local, imported, _ctx) = fixture();
    put_all(&store, SLUG, &local);
    // The vendor's content as a global, and another bundle as this project's import.
    store
        .install_global("vendor", pinned(""), pack_files(imported.path()).unwrap())
        .unwrap();
    let shared = make_argosy(
        "shared",
        &[(
            "document/shared.md",
            "---\ntype: Note\n---\nA bundle two projects import.\n",
        )],
    );
    let shared_files = pack_files(shared.path()).unwrap();
    store
        .install_project(SLUG, "ours", pinned(""), shared_files.clone())
        .unwrap();

    let mut first = with_mock(&store);
    assert_eq!(ensure(&mut first).embedded, 6);

    // A fresh open of the first project has nothing to build.
    let mut reopened = with_mock(&store);
    let report = ensure(&mut reopened);
    assert_eq!((report.unchanged, report.embedded), (3, 0));
    assert_eq!(reopened.provider().embed_calls(), 0);

    // A second project on the same global embeds only its own content.
    store
        .commit_local_edits(
            "q",
            vec![
                put("argosy.md", &manifest("second"), Expect::Absent),
                put(
                    "memory/own.md",
                    "---\ntype: Note\n---\nOnly this project's.\n",
                    Expect::Absent,
                ),
            ],
        )
        .unwrap();
    let mut second =
        ProjectEngine::open(&store, "q", MockEmbedder::new(), EngineSettings::default()).unwrap();
    let report = ensure(&mut second);
    assert_eq!(report.built, ["second"]);
    assert_eq!((report.unchanged, report.embedded), (1, 1));
    assert_eq!(second.provider().embed_calls(), 1);

    // A project import of content another project imported shares its storage
    // and its segment.
    store
        .install_project("three", "theirs", pinned(""), shared_files)
        .unwrap();
    let mut third = ProjectEngine::open(
        &store,
        "three",
        MockEmbedder::new(),
        EngineSettings::default(),
    )
    .unwrap();
    let report = ensure(&mut third);
    assert_eq!((report.unchanged, report.embedded), (2, 0));
    assert_eq!(third.provider().embed_calls(), 0);
    assert_eq!(names(&status_of(&mut third)), ["shared", "vendor"]);

    assert_eq!(files_in(&store.shared().join("packs"), "pack").len(), 2);
    assert_eq!(
        files_in(&store.shared().join("index"), "idx").len(),
        4,
        "per pack, one lexical-only and one vectors segment, however many projects list it"
    );
}

/// The process [`two_processes_opening_a_new_project_embed_each_passage_once`]
/// starts; does nothing on its own.
#[test]
#[ignore = "helper process for two_processes_opening_a_new_project_embed_each_passage_once"]
fn build_child() {
    let Ok(root) = env::var("ARGOSY_BUILD_ROOT") else {
        return;
    };
    let store = Store::open(Path::new(&root).join("store")).unwrap();
    let mut engine = ProjectEngine::open(
        &store,
        SLUG,
        Slow {
            inner: MockEmbedder::new(),
        },
        EngineSettings::default(),
    )
    .unwrap();
    let report = engine.ensure_indexed(|_| {}).unwrap();
    assert!(report.errors.is_empty(), "{report:?}");
    let count = engine.provider().inner.embed_calls();
    let mut out =
        fs::File::create(Path::new(&root).join(format!("embedded-{}", std::process::id())))
            .unwrap();
    writeln!(out, "{count}").unwrap();
}

#[test]
fn two_processes_opening_a_new_project_embed_each_passage_once() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let (local, imported, _ctx) = fixture();
    install(&store, &local, &imported);
    let start = || {
        Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::engine::build_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ARGOSY_BUILD_ROOT", &scratch.0)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut children: Vec<Child> = (0..2).map(|_| start()).collect();
    let deadline = Instant::now() + Duration::from_secs(120);
    for child in &mut children {
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "a builder did not finish");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            child.try_wait().unwrap().unwrap().success(),
            "a builder failed"
        );
    }

    let mut counts = Vec::new();
    for entry in fs::read_dir(&scratch.0).unwrap() {
        let path = entry.unwrap().path();
        let counted = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("embedded-"));
        if counted {
            counts.push(
                fs::read_to_string(&path)
                    .unwrap()
                    .trim()
                    .parse::<usize>()
                    .unwrap(),
            );
        }
    }
    counts.sort_unstable();
    assert_eq!(counts.len(), 2, "each builder wrote its count");
    assert_eq!(
        counts.iter().sum::<usize>(),
        5,
        "each passage text was embedded once, whatever the interleaving: {counts:?}"
    );
    assert!(status_of(&mut with_mock(&store)).complete);
}

#[test]
fn a_failed_embedding_leaves_content_readable_and_bm25_working() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    let mut engine = open(&store, Failing::new(1));

    let report = ensure(&mut engine);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].bundle, "local");
    assert!(
        report.errors[0]
            .reason
            .contains("simulated embedding failure"),
        "carries the error chain an `index_error` reports: {}",
        report.errors[0].reason
    );
    // Phase 1 ran for every bundle before the model was asked.
    assert_eq!(report.lexical_only, ["local", "vendor"]);
    let status = status_of(&mut engine);
    assert!(
        status
            .bundles
            .iter()
            .all(|bundle| { bundle.state == IndexState::LexicalOnly && bundle.passages > 0 })
    );

    // The content reads, as written.
    let pack = &engine.snapshot().bundles[0].pack;
    assert_eq!(
        pack.read("document/arch.md").unwrap(),
        fs::read(local.path().join("document/arch.md")).unwrap()
    );

    // BM25 finds it, and no model is loaded for the query.
    let hits = search(&mut engine, "Cargo lockfile build gotchas");
    assert!(!hits.is_empty());
    assert_eq!(engine.provider().inner.query_embed_calls(), 0);
}

#[test]
fn a_bundle_without_vectors_for_the_current_model_takes_part_in_bm25_only() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let mut first = with_mock(&store);
    ensure(&mut first);

    // Opened under a second model before any build: no query embed, and the
    // lexical hits alone.
    let mut second = open(&store, MockEmbedder::with_model_id("mock-embedder@2"));
    let hits = search(&mut second, "Cargo lockfile build gotchas");
    assert!(!hits.is_empty());
    assert_eq!(second.provider().query_embed_calls(), 0);
    let words = lexical_hits(&mut second, "Cargo lockfile build gotchas");
    assert_eq!(
        hits.iter().map(|hit| &hit.concept).collect::<Vec<_>>(),
        words.iter().map(|hit| &hit.concept).collect::<Vec<_>>(),
        "the fused list is the lexical leg's"
    );

    // After a build, the vectors are the second model's.
    ensure(&mut second);
    let hits = search(&mut second, "Cargo lockfile build gotchas");
    assert_eq!(second.provider().query_embed_calls(), 1);
    assert!(
        hits.iter().all(|hit| hit.score < 0.04),
        "fused scores, not cosine: {hits:?}"
    );
    let status = status_of(&mut second);
    assert!(status.complete);
    assert_eq!(status.model_id, "mock-embedder@2");
    assert_eq!(
        second
            .visible()
            .iter()
            .map(|shown| (shown.argosy, shown.segment.dimensions()))
            .collect::<Vec<_>>(),
        [("local", 128), ("vendor", 128)]
    );
}

#[test]
fn refresh_sees_another_processs_pull_and_keeps_unchanged_segments() {
    let (scratch, _local, imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);
    ensure(&mut engine);
    let vendor_before = engine.visible()[1].segment.passages().as_ptr();

    // Another handle, as another process's pull: a global installed and
    // indexed, its clone then deleted.
    let other = Store::open(scratch.0.join("store")).unwrap();
    let extra = make_argosy(
        "extra",
        &[(
            "document/extra.md",
            "---\ntype: Note\n---\nZephyr winds over the harbor.\n",
        )],
    );
    other
        .install_global("extra", pinned(""), pack_files(extra.path()).unwrap())
        .unwrap();
    let bundle = other
        .snapshot(SLUG)
        .unwrap()
        .bundles
        .into_iter()
        .find(|bundle| bundle.name.as_deref() == Some("extra"))
        .unwrap();
    let argosy = Argosy::open(extra.path()).unwrap();
    let inputs = super::super::passages::passages(
        &argosy,
        &[Namespace::Document, Namespace::Skill, Namespace::Styleguide],
        ChunkConfig::default(),
    )
    .unwrap()
    .inputs;
    let embedder = MockEmbedder::new();
    other
        .ensure_index(
            SLUG,
            &bundle,
            &vectors_spec("mock-embedder@1"),
            32,
            |_| Ok(inputs.clone()),
            &[],
            |texts: &[&str]| -> Result<Vec<Vec<f32>>> {
                let texts: Vec<String> = texts.iter().map(|text| text.to_string()).collect();
                Ok(embedder.embed(&texts).unwrap())
            },
            |_| {},
        )
        .unwrap();
    drop(extra);
    drop(imported);

    let hits = search(&mut engine, "zephyr harbor winds");
    assert!(
        hits.iter().any(|hit| hit.concept.argosy == "extra"),
        "{:?}",
        keyed(&hits)
    );
    let status = status_of(&mut engine);
    assert_eq!(names(&status), ["local", "vendor", "extra"]);
    assert!(status.complete);
    assert_eq!(
        engine.visible()[1].segment.passages().as_ptr(),
        vendor_before,
        "a bundle whose pack did not change kept its loaded segment"
    );
    let report = ensure(&mut engine);
    assert_eq!((report.unchanged, report.embedded), (3, 0));
}

#[test]
fn vectors_are_lent_by_the_previous_segment_and_by_other_bundles() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    // An edit re-embeds only the changed passage: the rest is lent by the
    // segment the build replaces, which this engine still holds.
    edit(
        &store,
        &local,
        &[(
            "document/arch.md",
            "---\ntype: Note\n---\nThe service architecture, revised.\n",
        )],
    );
    let report = ensure(&mut engine);
    assert_eq!(report.embedded, 1);

    // A fresh engine holds no superseded segment: the previous version's
    // segment on disk lends instead.
    edit(
        &store,
        &local,
        &[(
            "document/arch.md",
            "---\ntype: Note\n---\nThe service architecture, third time.\n",
        )],
    );
    let mut fresh = with_mock(&store);
    let report = ensure(&mut fresh);
    assert_eq!(report.built, ["local"]);
    assert_eq!(report.embedded, 1, "lent by `manifest.previous`");

    // A second bundle whose text repeats the first's embeds nothing.
    let echo = make_argosy(
        "echo",
        &[(
            "document/arch.md",
            "---\ntype: Note\n---\nThe service architecture, third time.\n",
        )],
    );
    store
        .install_project(SLUG, "echo", pinned(""), pack_files(echo.path()).unwrap())
        .unwrap();
    let report = ensure(&mut engine);
    assert_eq!(report.built, ["echo"]);
    assert_eq!(report.embedded, 0);
    assert_eq!(
        bundle(&status_of(&mut engine), "echo").state,
        IndexState::Vectors
    );
}

#[test]
fn a_bundle_that_cannot_be_chunked_is_reported_and_the_others_are_indexed() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let broken = make_argosy(
        "broken",
        &[("document/bad.md", "---\n: [unclosed\n---\nbody\n")],
    );
    store
        .install_project(
            SLUG,
            "broken",
            pinned(""),
            pack_files(broken.path()).unwrap(),
        )
        .unwrap();
    let mut engine = with_mock(&store);

    let report = ensure(&mut engine);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].bundle, "broken");
    assert!(
        report.errors[0].reason.contains("document/bad.md"),
        "{}",
        report.errors[0].reason
    );
    assert!(report.lexical_only.is_empty(), "it has no segment at all");
    let status = status_of(&mut engine);
    assert_eq!(names(&status), ["local", "vendor"]);
    assert!(
        status
            .bundles
            .iter()
            .all(|bundle| bundle.state == IndexState::Vectors),
        "the rest are indexed"
    );
    assert!(!status.complete);
    assert_eq!(status.excluded.len(), 1);
    assert_eq!(status.excluded[0].name, "broken");
    assert!(!search(&mut engine, "Cargo lockfile build gotchas").is_empty());
}

#[test]
fn search_does_not_wait_for_a_build() {
    /// A model that parks inside its first batch until released.
    struct Parked {
        inner: MockEmbedder,
        release: Mutex<Option<mpsc::Receiver<()>>>,
        parked: mpsc::Sender<()>,
    }

    impl EmbeddingProvider for Parked {
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }

        fn dimensions(&self) -> usize {
            self.inner.dimensions()
        }

        fn embed(&self, texts: &[String]) -> IndexResult<Vec<Vec<f32>>> {
            let _ = self.parked.send(());
            let release = self.release.lock().unwrap().take();
            if let Some(release) = release {
                release.recv_timeout(Duration::from_secs(60)).unwrap();
            }
            self.inner.embed(texts)
        }

        fn embed_query(&self, texts: &[String]) -> IndexResult<Vec<Vec<f32>>> {
            self.inner.embed_query(texts)
        }
    }

    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let (parked, parked_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let builder = ProjectEngine::open(
        &store,
        SLUG,
        Parked {
            inner: MockEmbedder::new(),
            release: Mutex::new(Some(release_rx)),
            parked,
        },
        EngineSettings::default(),
    )
    .unwrap();
    let mut builder = builder;
    let building = thread::spawn(move || builder.ensure_indexed(|_| {}).unwrap());
    // The builder holds the build lock, inside the model.
    parked_rx.recv_timeout(Duration::from_secs(20)).unwrap();

    let mut reader = with_mock(&store);
    let started = Instant::now();
    let hits = search(&mut reader, "Cargo lockfile build gotchas");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "search waited for the build"
    );
    assert!(
        !hits.is_empty(),
        "the lexical-only segment serves meanwhile"
    );
    assert_eq!(reader.provider().query_embed_calls(), 0);
    assert_eq!(
        bundle(&status_of(&mut reader), "local").state,
        IndexState::LexicalOnly
    );

    release.send(()).unwrap();
    let report = building.join().unwrap();
    assert_eq!(report.built, ["local", "vendor"]);

    let hits = search(&mut reader, "Cargo lockfile build gotchas");
    assert!(!hits.is_empty());
    assert_eq!(
        reader.provider().query_embed_calls(),
        1,
        "the finished vectors segment is picked up on the next search"
    );
}

// --- Refresh ---

/// Installs `dir` as `SLUG`'s import `name`, and returns its pack id.
fn imported(store: &Store, name: &str, dir: &TempDir) -> Digest {
    store
        .install_project(SLUG, name, pinned(""), pack_files(dir.path()).unwrap())
        .unwrap()
}

/// Flips one bit of `content` where it sits in the pack `id`. The file table,
/// which is what the pack id vouches for, is left as it was: the file is
/// found corrupt only as it is read.
fn damage(store: &Store, id: Digest, content: &[u8]) {
    let pack = Pack::open(
        &store.area(SLUG, Origin::Project).unwrap().join("packs"),
        id,
    )
    .unwrap();
    let mut whole = fs::read(pack.path()).unwrap();
    let at = whole
        .windows(content.len())
        .position(|window| window == content)
        .expect("the content is in the pack")
        + content.len()
        - 3;
    whole[at] ^= 1;
    fs::write(pack.path(), whole).unwrap();
}

#[test]
fn refresh_says_whether_a_manifest_moved() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);
    assert!(!engine.refresh().unwrap(), "nothing moved since open");
    ensure(&mut engine);
    assert!(!engine.refresh().unwrap(), "a build moves no manifest");

    // Another handle, as another process's pull.
    let extra = make_argosy(
        "extra",
        &[("document/extra.md", "---\ntype: Note\n---\nZephyr winds.\n")],
    );
    Store::open(scratch.0.join("store"))
        .unwrap()
        .install_global("extra", pinned(""), pack_files(extra.path()).unwrap())
        .unwrap();
    assert!(engine.refresh().unwrap(), "a manifest moved");
    assert!(!engine.refresh().unwrap(), "and no other since");
}

#[test]
fn a_reload_that_fails_leaves_the_engine_on_what_it_had() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let mut engine = with_mock(&store);
    ensure(&mut engine);
    let shown = |engine: &ProjectEngine<MockEmbedder>| {
        engine
            .visible()
            .iter()
            .map(|shown| (shown.argosy.to_string(), shown.segment.passages().as_ptr()))
            .collect::<Vec<_>>()
    };
    let before = shown(&engine);
    assert_eq!(before.len(), 2);

    // Another process imports a bundle that goes by a loaded bundle's name.
    let twin = make_argosy(
        "local",
        &[("document/twin.md", "---\ntype: Note\n---\nA twin.\n")],
    );
    imported(&store, "twin", &twin);

    let error = engine.refresh().unwrap_err();
    assert!(
        matches!(
            &error,
            Error::DuplicateArgosyName { name } if name == "local"
        ),
        "{error:#}"
    );
    assert_eq!(shown(&engine), before, "the engine still holds what it had");
    // What refreshes says so too, rather than answering from half a project.
    assert!(matches!(
        engine.search(&Query::unscoped("Cargo lockfile build gotchas", 10)),
        Err(Error::DuplicateArgosyName { .. })
    ));
    assert!(
        matches!(engine.status(), Err(Error::DuplicateArgosyName { .. })),
        "each refresh tries the reload again"
    );
    assert!(
        matches!(
            ProjectEngine::open(&store, SLUG, MockEmbedder::new(), EngineSettings::default()),
            Err(Error::DuplicateArgosyName { .. })
        ),
        "and a fresh engine is refused the project"
    );

    assert!(store.remove_project_import(SLUG, "twin").unwrap());
    assert!(engine.refresh().unwrap());
    assert_eq!(names(&status_of(&mut engine)), ["local", "vendor"]);
    assert_eq!(shown(&engine), before, "nothing was reopened");
}

#[test]
fn open_bundles_lists_local_first_with_names_origins_and_commits() {
    let (scratch, local, _imported) = project();
    let store = scratch.store();
    let note = "---\ntype: Note\n---\nA note with no manifest above it.\n";
    let headless = make_argosy("headless", &[("document/note.md", note)]);
    fs::remove_file(headless.path().join("argosy.md")).unwrap();
    imported(&store, "headless", &headless);
    let global = make_argosy(
        "global",
        &[("document/g.md", "---\ntype: Note\n---\nGlobal.\n")],
    );
    let commit = "0123456789abcdef0123456789abcdef01234567";
    store
        .install_global("global", pinned(commit), pack_files(global.path()).unwrap())
        .unwrap();
    let mut engine = with_mock(&store);

    let opened = engine.open_bundles().unwrap();
    let pinned_commit = format!("{commit:0<40}");
    assert_eq!(
        opened
            .iter()
            .map(|bundle| {
                (
                    bundle.name.as_str(),
                    bundle.origin,
                    bundle.commit.as_deref().map(str::to_string),
                )
            })
            .collect::<Vec<_>>(),
        [
            ("local", Origin::Local, None),
            ("vendor", Origin::Project, Some("0".repeat(40))),
            ("global", Origin::Global, Some(pinned_commit)),
        ]
    );
    assert_eq!(
        opened[0].argosy.read("memory/gotchas.md").unwrap(),
        Some(fs::read(local.path().join("memory/gotchas.md")).unwrap()),
        "the local bundle reads through its own handle"
    );
    assert!(
        opened[0].argosy.root().is_none(),
        "opened from a pack, not a directory"
    );
    assert_eq!(engine.slug(), SLUG);
    assert_eq!(
        engine.store().project_dir(SLUG).unwrap(),
        store.project_dir(SLUG).unwrap()
    );
    assert_eq!(engine.excluded().len(), 1);
    assert_eq!(engine.excluded()[0].name, "headless");
    assert!(
        opened.iter().all(|bundle| bundle.name != "headless"),
        "an excluded bundle is absent"
    );

    // A write elsewhere is seen on the next call.
    store
        .commit_local_edits(
            SLUG,
            vec![put(
                "document/later.md",
                "---\ntype: Note\n---\nLater.\n",
                Expect::Absent,
            )],
        )
        .unwrap();
    let opened = engine.open_bundles().unwrap();
    assert_eq!(
        opened[0].argosy.read("document/later.md").unwrap(),
        Some(b"---\ntype: Note\n---\nLater.\n".to_vec())
    );
}

#[test]
fn a_bundle_that_will_not_open_is_excluded_until_a_reload_opens_it_or_it_leaves() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let note = "---\ntype: Note\n---\nA note with no manifest above it.\n";
    let headless = make_argosy("headless", &[("document/note.md", note)]);
    fs::remove_file(headless.path().join("argosy.md")).unwrap();
    imported(&store, "headless", &headless);

    // `open` excludes it; the rest still open.
    let mut engine = with_mock(&store);
    let status = status_of(&mut engine);
    assert_eq!(names(&status), ["local", "vendor"]);
    assert_eq!(status.excluded.len(), 1);
    assert_eq!(status.excluded[0].name, "headless");
    assert!(
        status.excluded[0].reason.contains("argosy.md"),
        "{}",
        status.excluded[0].reason
    );

    // Nothing moved: the same exclusion.
    ensure(&mut engine);
    assert!(!engine.refresh().unwrap());
    assert_eq!(status_of(&mut engine).excluded, status.excluded);

    // Replaced under the same name by a pack that opens: no longer excluded.
    let whole = make_argosy("whole", &[("document/note.md", note)]);
    imported(&store, "headless", &whole);
    assert!(engine.refresh().unwrap());
    assert!(status_of(&mut engine).excluded.is_empty());
    assert_eq!(names(&status_of(&mut engine)), ["local", "whole", "vendor"]);
    ensure(&mut engine);
    assert!(status_of(&mut engine).complete);

    // One that is excluded and then removed leaves the status with it.
    imported(&store, "spare", &headless);
    assert!(engine.refresh().unwrap());
    let status = status_of(&mut engine);
    assert_eq!(status.excluded.len(), 1);
    assert_eq!(
        status.excluded[0].name, "spare",
        "best effort: its checkout name"
    );
    assert!(store.remove_project_import(SLUG, "spare").unwrap());
    assert!(engine.refresh().unwrap());
    assert!(status_of(&mut engine).excluded.is_empty());
}

#[test]
fn a_corrupt_concept_file_is_its_bundles_failure_not_the_stores() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    let note = "---\ntype: Note\n---\nA note a stray bit will land in.\n";
    let damaged = make_argosy("damaged", &[("document/bad.md", note)]);
    let pack = imported(&store, "damaged", &damaged);
    damage(&store, pack, note.as_bytes());

    // Seen as the bundle is loaded, before anything is built or served from
    // it; the rest of the project opens.
    let mut engine = with_mock(&store);
    let status = status_of(&mut engine);
    assert_eq!(names(&status), ["local", "vendor"]);
    assert_eq!(status.excluded.len(), 1);
    assert_eq!(status.excluded[0].name, "damaged");
    assert!(
        status.excluded[0].reason.contains("document/bad.md"),
        "{}",
        status.excluded[0].reason
    );
    let report = ensure(&mut engine);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.built, ["local", "vendor"], "the rest are indexed");
    assert!(!search(&mut engine, "Cargo lockfile build gotchas").is_empty());
}
