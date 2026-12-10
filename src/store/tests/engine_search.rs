//! Search semantics over the engine: the width guards, namespace and facet
//! filters, cross-argosy scoping, the default walk, and what a hit carries.

use crate::bundle::Namespace;
use crate::error::Error;
use crate::index::tests::{MockEmbedder, make_argosy};
use crate::index::{Filter, Query};
use crate::package::pack_files;

use super::engine::{
    Failing, SLUG, bundle, ensure, install, keyed, lexical_hits, open, project, put_all, search,
    status_of, with_mock,
};
use super::*;

/// The fixture as a project nothing has built yet.
fn unbuilt() -> (Scratch, ProjectEngine<MockEmbedder>) {
    let (scratch, _local, _imported) = project();
    let engine = open(&scratch.store(), MockEmbedder::new());
    (scratch, engine)
}

// --- Width guards ---

#[test]
fn search_against_segments_built_with_a_different_width_is_a_rebuild_hint() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    // A 128-dim provider against segments a 64-dim one built is the stale
    // half of a model switch.
    ensure(&mut open(&store, MockEmbedder::new().with_dimension(64)));
    let err = open(&store, MockEmbedder::new())
        .search(&Query::unscoped("architecture", 10))
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("different embedding model"), "{msg}");
    assert!(msg.contains("argosy index build"), "{msg}");

    // Matching width searches normally.
    assert!(
        open(&store, MockEmbedder::new().with_dimension(64))
            .search(&Query::unscoped("architecture", 10))
            .is_ok()
    );

    // So does a project with nothing indexed: there are no vectors to compare.
    let (_scratch, mut engine) = unbuilt();
    assert!(search(&mut engine, "architecture").is_empty());
    assert_eq!(
        engine.provider().query_embed_calls(),
        0,
        "nothing has vectors, so no model is loaded"
    );
}

#[test]
fn a_provider_with_a_learned_width_is_guarded_after_embedding() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    ensure(&mut open(&store, MockEmbedder::new().with_dimension(64)));

    // Custom ONNX entries report 0 until the first embed: the guard must
    // compare the vector actually produced, not the static width.
    let err = open(&store, MockEmbedder::new().with_unknown_dimensions())
        .search(&Query::unscoped("architecture", 10))
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("store holds 64-dim vectors"), "{msg}");
    assert!(msg.contains("emits 128"), "{msg}");
    assert!(msg.contains("argosy index build"), "{msg}");

    // A learned width that matches searches normally.
    assert!(
        open(
            &store,
            MockEmbedder::new()
                .with_unknown_dimensions()
                .with_dimension(64)
        )
        .search(&Query::unscoped("architecture", 10))
        .is_ok()
    );

    // Names are validated before anything embeds: no model load for a typo.
    let mut engine = open(&store, MockEmbedder::new().with_unknown_dimensions());
    let query = Query {
        text: "architecture".into(),
        k: 10,
        filter: Filter {
            argosies: Some(vec!["no-such-argosy".into()]),
            ..Filter::default()
        },
    };
    let err = engine.search(&query).unwrap_err();
    assert!(matches!(err, Error::UnknownArgosy { .. }), "{err:#}");
    assert_eq!(engine.provider().query_embed_calls(), 0);
}

// --- Namespace and facet filters ---

#[test]
fn namespace_filter_scopes_search_to_the_selected_namespaces() {
    let (_scratch, mut engine) = unbuilt();
    ensure(&mut engine);

    // Search is query-side: asymmetric models depend on the `embed_query`/`embed` split.
    let (q_before, e_before) = (
        engine.provider().query_embed_calls(),
        engine.provider().embed_calls(),
    );
    let hits = search(&mut engine, "naming case style");
    assert!(!hits.is_empty());
    assert_eq!(engine.provider().query_embed_calls(), q_before + 1);
    assert_eq!(
        engine.provider().embed_calls(),
        e_before + 1,
        "default embed_query delegates to embed"
    );

    let mut query = Query::unscoped("naming case style", 10);
    query.filter.namespaces = Some(vec![Namespace::Styleguide]);
    let hits = engine.search(&query).unwrap();

    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].concept.namespace, Namespace::Styleguide);
    assert_eq!(hits[0].concept.argosy, "local");
    assert_eq!(hits[0].concept.id.as_str(), "styleguide/rust/naming/case");

    query.filter.namespaces = Some(vec![Namespace::Skill]);
    let hits = engine.search(&query).unwrap();
    assert!(
        hits.iter().all(|h| h.concept.namespace == Namespace::Skill),
        "{:?}",
        keyed(&hits)
    );
}

#[test]
fn facet_filters_narrow_individually_and_compose_with_semantics() {
    let (_scratch, mut engine) = unbuilt();
    ensure(&mut engine);

    let mut query = Query::unscoped("service", 10);

    query.filter.language = Some("rust".to_string());
    let hits = engine.search(&query).unwrap();
    assert_eq!(hits.len(), 1, "only the styleguide rule declares language");
    assert_eq!(hits[0].meta.language.as_deref(), Some("rust"));
    query.filter.category = Some("naming".to_string());
    let hits = engine.search(&query).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].meta.category.as_deref(), Some("naming"));
    assert_eq!(
        hits[0].meta.concept_type.as_deref(),
        Some("Styleguide Rule")
    );
    query.filter.language = None;
    query.filter.category = None;

    // tags (any-of): only the imported locking note is tagged `database`.
    query.filter.tags = Some(vec!["database".to_string()]);
    let hits = engine.search(&query).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].concept.argosy, "vendor");
    assert!(hits[0].meta.tags.contains(&"database".to_string()));
    query.filter.tags = None;

    // concept_types: only the deploy entry point is a Skill.
    query.filter.concept_types = Some(vec!["Skill".to_string()]);
    let hits = engine.search(&query).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].concept.id.as_str(), "skill/deploy");
    query.filter.concept_types = None;

    // Semantic + structured in one call.
    let mut query = Query::unscoped("database locking retries", 10);
    query.filter.namespaces = Some(vec![Namespace::Document]);
    let hits = engine.search(&query).unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].concept.argosy, "vendor");
    assert!(
        hits.iter()
            .all(|h| h.concept.namespace == Namespace::Document),
        "{:?}",
        keyed(&hits)
    );
    assert!(
        hits[0].score > hits[1].score,
        "ranking follows similarity to the query"
    );
}

// --- Unscoped search across argosys ---

#[test]
fn unscoped_search_spans_argosys_with_score_only_ranking_and_no_precedence_boost() {
    // Identical text in both argosies must tie exactly — the search path never sees precedence.
    const SAME: &str = "---\ntype: Note\ndescription: Shared body.\n---\nalpha beta gamma.\n";
    let scratch = Scratch::new();
    let store = scratch.store();
    let local = make_argosy("local", &[("document/shared.md", SAME)]);
    let imported = make_argosy("vendor", &[("document/shared.md", SAME)]);
    install(&store, &local, &imported);
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    let hits = search(&mut engine, "alpha beta gamma");
    assert_eq!(hits.len(), 2, "QRY-6: unscoped search spans both argosies");
    let origins: Vec<&str> = hits.iter().map(|h| h.concept.argosy.as_str()).collect();
    assert!(origins.contains(&"local") && origins.contains(&"vendor"));
    assert_eq!(
        hits[0].score, hits[1].score,
        "identical text ⇒ identical score; no precedence reweighting"
    );

    let mut query = Query::unscoped("alpha beta gamma", 10);
    query.filter.argosies = Some(vec!["vendor".to_string()]);
    let hits = engine.search(&query).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].concept.argosy, "vendor");
}

#[test]
fn scoping_search_to_an_inactive_argosy_is_an_error_not_an_empty_result() {
    let (_scratch, mut engine) = unbuilt();
    ensure(&mut engine);

    let mut query = Query::unscoped("anything", 10);
    query.filter.argosies = Some(vec!["ghost".to_string()]);
    let err = engine.search(&query).unwrap_err();
    assert!(
        matches!(err, Error::UnknownArgosy { ref name } if name == "ghost"),
        "inactive argosy names must surface a config error, got {err}"
    );
}

// --- Local memory search, imported memory excluded (default walk) ---

#[test]
fn local_memory_is_searchable_but_imported_memory_stays_out_of_the_default_walk() {
    let (_scratch, mut engine) = unbuilt();
    ensure(&mut engine);

    // The two memory notes share identical text, so only the walk rule can separate them.
    let hits = search(&mut engine, "Cargo lockfile build gotchas");
    let memory_hits: Vec<_> = hits
        .iter()
        .filter(|h| h.concept.namespace == Namespace::Memory)
        .collect();
    assert_eq!(memory_hits.len(), 1, "exactly one memory note is indexed");
    assert_eq!(memory_hits[0].concept.argosy, "local");

    // An imported argosy without memory/ contributes none either.
    let scratch = Scratch::new();
    let store = scratch.store();
    let local2 = make_argosy("local2", &[]);
    let plain = make_argosy(
        "plain",
        &[(
            "document/x.md",
            "---\ntype: Note\n---\nThe service architecture.\n",
        )],
    );
    put_all(&store, "q", &local2);
    store
        .install_project("q", "plain", pinned(""), pack_files(plain.path()).unwrap())
        .unwrap();
    let mut engine =
        ProjectEngine::open(&store, "q", MockEmbedder::new(), EngineSettings::default()).unwrap();
    ensure(&mut engine);
    assert!(
        engine
            .visible()
            .iter()
            .flat_map(|shown| shown.segment.passages())
            .all(|passage| !passage.path.starts_with("memory/")),
        "an empty local bundle and an import without memory/ index no memory"
    );
    // The local bundle is built too, empty as it is: the project is complete.
    let status = status_of(&mut engine);
    assert!(status.complete, "{status:?}");
    assert_eq!(bundle(&status, "local2").passages, 0);
}

// --- Explicit namespace selection (imported memory honored) ---

#[test]
fn an_explicit_namespace_selection_is_honored_for_every_bundle() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let local = make_argosy(
        "local",
        &[(
            "document/arch.md",
            "---\ntype: Note\n---\nThe service architecture.\n",
        )],
    );
    let imported = make_argosy(
        "vendor",
        &[(
            "memory/vendor-notes.md",
            "---\ntype: Note\n---\nCargo needs a lockfile.\n",
        )],
    );
    install(&store, &local, &imported);

    // Explicit memory selection overrides the default local-only memory rule.
    let mut engine = ProjectEngine::open(
        &store,
        SLUG,
        MockEmbedder::new(),
        EngineSettings {
            namespaces: Some(vec![Namespace::Memory]),
            ..EngineSettings::default()
        },
    )
    .unwrap();
    let report = ensure(&mut engine);
    assert_eq!(report.passages, 1);
    assert_eq!(report.embedded, 1);
    let hits = search(&mut engine, "Cargo lockfile");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].concept.argosy, "vendor");
    assert_eq!(hits[0].concept.namespace, Namespace::Memory);
    // The status reports the one build; nothing was asked of the local bundle's documents.
    let status = status_of(&mut engine);
    assert!(status.complete);
    assert_eq!(bundle(&status, "local").passages, 0);
    assert_eq!(bundle(&status, "vendor").passages, 1);
}

// --- Segments and hits ---

#[test]
fn bm25_is_the_same_over_a_lexical_only_and_a_full_segment() {
    let (scratch, _local, _imported) = project();
    let store = scratch.store();
    // A model that fails leaves every bundle with its lexical-only segment.
    let mut lexical = open(&store, Failing::new(1));
    assert_eq!(ensure(&mut lexical).lexical_only.len(), 2);
    let before = lexical_hits(&mut lexical, "Cargo lockfile build gotchas service");
    assert!(before.len() >= 2, "{:?}", keyed(&before));

    // The vectors build beside it changes nothing BM25 sees.
    let mut full = with_mock(&store);
    ensure(&mut full);
    assert_eq!(
        lexical.visible()[0].segment.passages(),
        full.visible()[0].segment.passages(),
        "same passages"
    );
    let after = lexical_hits(&mut full, "Cargo lockfile build gotchas service");
    assert_eq!(keyed(&before), keyed(&after));
}

#[test]
fn hits_carry_the_passage_as_written() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let section = |heading: &str| {
        format!(
            "## {heading}\r\n\r\n{}\r\n\r\n",
            "lorem ipsum dolor sit amet ".repeat(25)
        )
    };
    let text = format!(
        "---\r\ntype: Note\r\n---\r\n# Guide\r\n\r\nIntro.\r\n\r\n{}{}## Teardown\r\n\r\nquasar \
         telemetry handshake\r\n",
        section("Setup"),
        section("Retries")
    );
    let local = make_argosy("local", &[("document/crlf.md", &text)]);
    put_all(&store, SLUG, &local);
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    let hits = search(&mut engine, "quasar telemetry handshake");
    let top = &hits[0];
    assert_eq!(top.concept.id.as_str(), "document/crlf");
    assert_eq!(top.concept.namespace, Namespace::Document);
    assert!(
        top.passage.starts_with("## Teardown\r\n"),
        "the passage as written, with no `Concept:` prefix: {:?}",
        top.passage
    );
    assert!(top.passage.contains("quasar telemetry"));
    assert_eq!(top.heading_path, "Guide › Teardown");
    assert!(top.chunk_ordinal > 0);
    assert!(top.start_line > 1);
    assert!(top.end_line >= top.start_line);

    // Every hit is its pack's bytes over the passage's range, and the rest of
    // it matches the segment.
    let pack = &engine.snapshot().bundles[0].pack;
    let segment = engine.visible()[0].segment;
    assert!(segment.passages().len() >= 2, "the document was split");
    for hit in &hits {
        let path = format!("{}.md", hit.concept.id);
        let passage = segment
            .passages()
            .iter()
            .find(|passage| passage.path == path && passage.ordinal == hit.chunk_ordinal)
            .unwrap();
        let bytes = pack.read(&passage.path).unwrap();
        assert_eq!(
            hit.passage.as_bytes(),
            &bytes[passage.start as usize..passage.end as usize]
        );
        assert_eq!(
            (hit.start_line, hit.end_line),
            (passage.start_line, passage.end_line)
        );
        assert_eq!(hit.heading_path, passage.heading_path);
    }
}
