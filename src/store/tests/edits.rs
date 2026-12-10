//! Edits to the local bundle through [`StoredArgosy`]: what another process
//! sees, and what the store keeps after many of them.

use std::time::Instant;

use super::engine::{SLUG, ensure, install, project, search, with_mock};
use super::*;
use crate::concept::ConceptId;
use crate::index::tests::MockEmbedder;
use crate::local::StoredArgosy;

/// The process [`a_write_is_visible_to_another_process_on_its_next_call`]
/// starts; does nothing on its own.
#[test]
#[ignore = "helper process for a_write_is_visible_to_another_process_on_its_next_call"]
fn edit_child() {
    let Ok(root) = env::var("ARGOSY_EDIT_ROOT") else {
        return;
    };
    let store = Store::open(Path::new(&root).join("store")).unwrap();
    let local = StoredArgosy::open(&store, SLUG).unwrap();
    local
        .write_memory(
            &"memory/from-the-child".parse().unwrap(),
            &"---\ntype: Note\n---\nWritten by another process entirely.\n"
                .parse()
                .unwrap(),
            Expect::Absent,
        )
        .unwrap();
    let mut engine =
        ProjectEngine::open(&store, SLUG, MockEmbedder::new(), EngineSettings::default()).unwrap();
    let report = engine.ensure_indexed(|_| {}).unwrap();
    assert!(report.errors.is_empty(), "{report:?}");
}

#[test]
fn a_write_is_visible_to_another_process_on_its_next_call() {
    let (scratch, local, imported) = project();
    let store = scratch.store();
    install(&store, &local, &imported);
    let mut engine = with_mock(&store);
    ensure(&mut engine);
    let needle = "written by another process";
    assert!(
        search(&mut engine, needle)
            .iter()
            .all(|hit| hit.concept.id.as_str() != "memory/from-the-child")
    );

    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "store::tests::edits::edit_child",
            "--ignored",
            "--nocapture",
        ])
        .env("ARGOSY_EDIT_ROOT", &scratch.0)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "the editing process did not finish"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        child.try_wait().unwrap().unwrap().success(),
        "the editing process failed"
    );

    // The parent's engine was open throughout: its next call finds the note,
    // with the segment the child built.
    let embedded_before = engine.provider().embed_calls();
    let hits = search(&mut engine, needle);
    assert!(
        hits.iter()
            .any(|hit| hit.concept.id.as_str() == "memory/from-the-child"),
        "{hits:?}"
    );
    // The parent embedded one text after the child's write: this query, and
    // not the child's passage again.
    assert_eq!(engine.provider().embed_calls(), embedded_before + 1);
    assert_eq!(engine.provider().query_embed_calls(), 2);
    let bundles = engine.open_bundles().unwrap();
    assert_eq!(
        bundles[0].argosy.read("memory/from-the-child.md").unwrap(),
        Some(b"---\ntype: Note\n---\nWritten by another process entirely.\n".to_vec())
    );
}

/// The retention rule, as file counts: the current pack, the kept previous
/// ones, and at most two segments per pack; no journal of a finished build.
fn assert_bounded(store: &Store) {
    let dir = store.project_dir(SLUG).unwrap();
    let manifest = Manifest::load(&dir).unwrap();
    let listed: BTreeSet<String> = manifest
        .local
        .iter()
        .map(|local| local.pack.to_string())
        .chain(manifest.previous.iter().map(|kept| kept.pack.to_string()))
        .collect();
    let packs: BTreeSet<String> = files_in(&dir.join("packs"), "pack")
        .into_iter()
        .map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap()
                .trim_end_matches(".pack")
                .to_string()
        })
        .collect();
    assert_eq!(
        packs, listed,
        "every pack on disk is one the manifest lists"
    );
    let bound = 1 + KEPT_PREVIOUS + KEPT_DAYS as usize + 1;
    assert!(
        packs.len() <= bound,
        "{} packs against a bound of {bound}",
        packs.len()
    );
    let segments = files_in(&dir.join("index"), "idx");
    assert!(
        segments.len() <= 2 * packs.len(),
        "{} segments for {} packs",
        segments.len(),
        packs.len()
    );
    for segment in &segments {
        let name = segment.file_name().and_then(|n| n.to_str()).unwrap();
        let pack = name.split('.').next().unwrap();
        assert!(packs.contains(pack), "{name} belongs to a kept pack");
    }
    let journals: Vec<PathBuf> = fs::read_dir(dir.join("index"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(files::PARTIAL_SUFFIX))
        })
        .collect();
    assert!(journals.is_empty(), "no journal lingers: {journals:?}");
}

#[test]
fn edits_leave_the_store_bounded_by_retention() {
    let (scratch, local, imported) = project();
    let store = scratch.store();
    install(&store, &local, &imported);
    let written = StoredArgosy::open(&store, SLUG).unwrap();
    let mut engine = with_mock(&store);
    ensure(&mut engine);

    let id: ConceptId = "memory/edited-often".parse().unwrap();
    for n in 0..60 {
        let concept = format!(
            "---\ntype: Note\n---\nEdit {n} of the often-edited note, which mentions zinc whiskers.\n"
        )
        .parse()
        .unwrap();
        let out = written.write_memory(&id, &concept, Expect::Any).unwrap();
        assert_eq!(out.created, n == 0);
        let report = engine.ensure_indexed(|_| {}).unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.lexical_only, Vec::<String>::new());
        // Searchable when the call returns, through the handle that wrote.
        let hits = search(&mut engine, "often-edited note");
        assert!(hits.iter().any(|hit| hit.concept.id == id), "edit {n}");
    }
    assert!(
        search(&mut engine, "zinc whiskers edited")
            .iter()
            .any(|hit| hit.concept.id == id)
    );
    assert_bounded(&store);
    let history = store.history(SLUG).unwrap();
    assert_eq!(history.len(), KEPT_PREVIOUS);
    assert!(
        history
            .iter()
            .all(|kept| kept.changed == ["memory/edited-often.md"]),
        "{history:?}"
    );
}

/// The perf gate of `docs/store_impl.md`, PR 6: 1,000 one-passage documents,
/// then 1,000 edits, each committed and indexed by the edit's own call.
/// Reports the median and p90 of each; the bound must hold at the end.
#[test]
#[ignore = "release-mode timing gate; its numbers go in the PR body"]
fn thousand_edits_on_a_thousand_passages() {
    const NOTES: usize = 1_000;
    const TOPICS: [&str; 8] = [
        "billing",
        "ledger",
        "settlement",
        "processor",
        "retries",
        "invoices",
        "refunds",
        "fees",
    ];
    let scratch = Scratch::new();
    let store = scratch.store();
    let manifest = "---\ntype: Argosy Manifest\nname: big\nargosy_version: \"0.3.1\"\n---\n# big\n";
    let edits: Vec<Edit> = once(put("argosy.md", manifest, Expect::Absent))
        .chain((0..NOTES).map(|n| {
            put(
                &format!("document/note-{n:04}.md"),
                &format!(
                    "---\ntype: Note\ndescription: Note {n}.\n---\nPassage number {n} of a \
                     thousand, about {} and ledger reconciliation.\n",
                    TOPICS[n % TOPICS.len()]
                ),
                Expect::Absent,
            )
        }))
        .collect();
    store.commit_local_edits(SLUG, edits).unwrap();
    let local = StoredArgosy::open(&store, SLUG).unwrap();
    let mut engine =
        ProjectEngine::open(&store, SLUG, MockEmbedder::new(), EngineSettings::default()).unwrap();
    let started = Instant::now();
    let report = engine.ensure_indexed(|_| {}).unwrap();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.passages, NOTES);
    let first_build = started.elapsed();

    let mut commits = Vec::with_capacity(NOTES);
    let mut whole = Vec::with_capacity(NOTES);
    let mut embedded = 0;
    for n in 0..NOTES {
        let concept = format!(
            "---\ntype: Note\ndescription: Note {n}, revised.\n---\nPassage number {n} revised, \
             with the token rev{n}.\n"
        )
        .parse()
        .unwrap();
        let started = Instant::now();
        local
            .write_document(
                &format!("document/note-{n:04}").parse().unwrap(),
                &concept,
                Expect::Any,
            )
            .unwrap();
        commits.push(started.elapsed());
        let report = engine.ensure_indexed(|_| {}).unwrap();
        assert!(report.errors.is_empty(), "{report:?}");
        embedded += report.embedded;
        whole.push(started.elapsed());
    }
    assert_eq!(embedded, NOTES, "one embed per edit");

    let stats = |times: &mut Vec<Duration>| {
        times.sort();
        (
            times[times.len() / 2],
            times[times.len() * 9 / 10],
            times[times.len() - 1],
        )
    };
    let (commit_median, commit_p90, commit_max) = stats(&mut commits);
    let (whole_median, whole_p90, whole_max) = stats(&mut whole);
    eprintln!(
        "first build of {NOTES} passages: {first_build:?}\n\
         commit: median {commit_median:?}, p90 {commit_p90:?}, max {commit_max:?}\n\
         commit + index: median {whole_median:?}, p90 {whole_p90:?}, max {whole_max:?}"
    );
    assert_bounded(&store);
    // Every note says "revised"; the one with the token ranks first.
    let hits = search(&mut engine, "rev999 revised");
    assert!(!hits.is_empty());
    assert_eq!(
        hits[0].concept.id.as_str(),
        "document/note-0999",
        "{hits:?}"
    );
    let last = "---\ntype: Note\ndescription: Note 999, revised.\n---\nPassage number 999 revised, with the token rev999.\n";
    assert_eq!(
        engine
            .snapshot()
            .bundles
            .iter()
            .find(|bundle| bundle.origin == Origin::Local)
            .and_then(|bundle| bundle.pack.entry("document/note-0999.md"))
            .map(|entry| entry.len),
        Some(last.len() as u64),
        "the last edit is what the current pack holds"
    );
}
