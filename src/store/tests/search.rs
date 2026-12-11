//! The search legs against what SQLite returned for the same corpora,
//! recorded in `tests/fixtures/search/` before `index/sqlite` was removed, so
//! the rankings stay pinned without it: every leg's full ranking on every
//! corpus, as a digest of its order with each run of tied scores sorted by
//! key; each leg's top ten with its scores; how many passages each filter
//! passes and each query matches; and FTS5's `unicode61` vocabulary for
//! every BMP code point.
//!
//! `<corpus>.jsonl` holds one JSON record per line: `rec: corpus` (the local
//! bundle's name and its passage count), `filter` (how many passages the
//! filter with that index passes), `query` (the text of each matrix query),
//! one `case` per query and filter (the lexical leg's size at every depth,
//! and for the unfiltered case whether the query embeds to the zero vector,
//! the digests and the top ten), and `word` (each single-word query's
//! lexical digest and size). A key is `<argosy>/<concept id>#<ordinal>`. A
//! cosine is compared to within 1e-5 and a BM25 score to within 1e-6
//! relative: SQLite's carry float noise where the store's are exact.
//!
//! What no recording can pin is checked against the engine's own legs: that
//! a small `k` gives a prefix of the full ranking, that a filter leaves hits
//! out without reordering or rescoring the rest, and that a search is the
//! fusion of its two legs.

use std::collections::BTreeSet;
use std::fs;
use std::iter::once;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tempfile::TempDir;

use super::engine::{SLUG, put_all};
use super::*;
use crate::bundle::{Argosy, Namespace};
use crate::context::ProjectContext;
use crate::index::tests::{MockEmbedder, fixture, make_argosy};
use crate::index::{
    EmbeddingProvider, EvalDataset, EvalReport, Filter, LexicalOnlyProvider, Query, SearchHit,
    Thresholds, rrf_fuse,
};

/// What a hit is keyed by: argosy, namespace directory, concept id, passage.
type Key = (String, String, String, u32);

/// How many of each unfiltered leg are kept with their scores.
const PINNED: usize = 10;

/// More passages than any corpus has: a leg's whole ranking.
const EVERYTHING: usize = 10_000;

/// The `k` a ranking is cut at besides the whole of it.
const SMALL_K: [usize; 4] = [1, 3, 5, 10];

fn workspace(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(name)
}

// --- Corpora ---

/// Writes `ctx`'s project into `store`: the local bundle as the project's
/// own, each import under a checkout name of its own.
fn write_project(store: &Store, ctx: &ProjectContext) {
    let local: &Argosy = ctx.local();
    put_all(store, SLUG, local.root().expect("a directory bundle"));
    for (at, argosy) in ctx.imported().enumerate() {
        store
            .install_project(
                SLUG,
                &format!("import-{at}"),
                pinned(""),
                crate::package::pack_files(argosy.root().expect("a directory bundle")).unwrap(),
            )
            .unwrap();
    }
}

/// `evals/corpus` as the local bundle.
fn corpus_a() -> (TempDir, ProjectContext) {
    let ctx = ProjectContext::open(workspace("evals/corpus"), []).unwrap();
    (TempDir::new().unwrap(), ctx)
}

/// The `acme-billing` fixture (it has `language`/`category` rules) as a
/// project import beside `index::tests::fixture`'s local bundle and vendor.
fn corpus_b() -> (TempDir, TempDir, ProjectContext) {
    let (local, imported, _) = fixture();
    let ctx = ProjectContext::open(
        local.path(),
        [
            imported.path().to_path_buf(),
            workspace("tests/fixtures/valid-acme-billing"),
        ],
    )
    .unwrap();
    (local, imported, ctx)
}

const ACCENTS: &str = "---\ntype: Note\ndescription: Accents precomposed and decomposed.\ntags: [accents, i18n]\nverified: true\n---\nCafé café and cafe\u{301}: the omnipresent résumé, a Résumé, and the Zürich Strasse (Straße).\n";
const CJK: &str = "---\ntype: Note\ntags: [i18n]\n---\n中文 日本語語 한국어 테스트 ab中 omnipresent; the id says document/cjk.\n";
const EMOJI: &str = "---\ntype: Skill\ndescription: Deploy with emoji.\ntags: [deploy]\n---\n# Deploy\n\nDeploy 🚀 the service: 😁 a🚀b 🏳️\u{FE0F}\u{200D}🌈 done, omnipresent. See document/emoji.\n";
const CODE: &str = "---\ntype: Note\ntags: [code]\n---\nUse `USR-1042`, `snake_case`, `CamelCase`, `kebab-case`, `a1-b2` and `v1.2`: omnipresent; see `document/accents.md` and document/code.\n";
const EVERYWHERE: &str =
    "---\ntype: Note\n---\nThe word omnipresent is in every passage, and nowhere else.\n";
const REPEAT: &str = "---\ntype: Note\n---\nalpha alpha alpha alpha alpha. Omnipresent.\n";
const IN_ID: &str = "---\ntype: Note\n---\nThe term same-term-in-id appears here; omnipresent.\n";
const SHORT: &str = "---\ntype: Note\n---\nomnipresent\n";
const HEBREW: &str =
    "---\ntype: Note\ndescription: Hebrew with points.\n---\nשָׁלוֹם עוֹלָם, תַּג: omnipresent.\n";
const THAI: &str = "---\ntype: Note\n---\nภาษาไทย ทดสอบ omnipresent\n";
/// The same letters apart: FTS5 matches a term whose points split it as a
/// phrase, so this row must not surface for `שָׁלוֹם` or `ภาษาไทย`.
const SPACED: &str = "---\ntype: Note\n---\nש ל ו ם ת ג ภ า ษ า ไ ท ย apart, omnipresent.\n";
const RULE: &str = "---\ntype: Styleguide Rule\ndescription: Naming case.\nlanguage: rust\ncategory: naming\ntags: [style]\nverified: false\n---\n## Good\n\nsnake_case identifiers, omnipresent.\n\n## Bad\n\nCamelCase identifiers.\n";
const RULE_PY: &str = "---\ntype: Styleguide Rule\ndescription: Imports.\nlanguage: python\ncategory: imports\ntags: [style, imports]\n---\nOne import per line, omnipresent.\n";
const SKILL: &str = "---\ntype: Skill\ndescription: Rotate keys.\ntags: [deploy, keys]\nverified: true\n---\n# Rotate keys\n\nRotate the API keys quarterly; omnipresent. See `skill/rotate`.\n";
const MEMORY: &str =
    "---\ntype: Session Note\n---\nGotcha: the omnipresent lockfile is required.\n";

/// The long passage's body: `count` numbered sentences.
fn long_body(count: usize) -> String {
    (0..count)
        .map(|i| {
            format!(
                "Sentence {i} of the long passage mentions omnipresent and topic{}.\n",
                i % 7
            )
        })
        .collect()
}

/// A long passage so the chunker splits it.
fn long(count: usize) -> String {
    format!("---\ntype: Note\n---\n# Long\n\n{}", long_body(count))
}

/// A tricky bundle: accents in both spellings, CJK, emoji, identifiers, a
/// term in every passage (the IDF floor), a term five times in one passage,
/// terms in an id and its passage, very short and very long passages,
/// scripts whose marks Rust keeps inside a term, and `verified` claims.
fn corpus_c() -> (TempDir, ProjectContext) {
    let files: Vec<(&str, String)> = vec![
        ("document/accents.md", ACCENTS.to_string()),
        ("document/cjk.md", CJK.to_string()),
        ("document/emoji.md", EMOJI.to_string()),
        ("document/code.md", CODE.to_string()),
        ("document/everywhere.md", EVERYWHERE.to_string()),
        ("document/repeat.md", REPEAT.to_string()),
        ("document/same-term-in-id.md", IN_ID.to_string()),
        ("document/short.md", SHORT.to_string()),
        ("document/hebrew.md", HEBREW.to_string()),
        ("document/thai.md", THAI.to_string()),
        ("document/spaced.md", SPACED.to_string()),
        ("document/long.md", long(150)),
        ("styleguide/rust/naming/case.md", RULE.to_string()),
        ("styleguide/python/imports.md", RULE_PY.to_string()),
        ("skill/rotate.md", SKILL.to_string()),
        ("memory/gotchas.md", MEMORY.to_string()),
    ];
    let owned: Vec<(String, String)> = files.into_iter().map(|(p, t)| (p.to_string(), t)).collect();
    let refs: Vec<(&str, &str)> = owned
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let local = make_argosy("tricky", &refs);
    let ctx = ProjectContext::open(local.path(), []).unwrap();
    (local, ctx)
}

/// The filter matrix: every kind of constraint, each alone and composed,
/// and empty allow-lists.
fn filters(ctx: &ProjectContext) -> Vec<Filter> {
    let names: Vec<String> = once(ctx.local().manifest().name().to_string())
        .chain(
            ctx.imported()
                .map(|argosy| argosy.manifest().name().to_string()),
        )
        .collect();
    let list = || Filter::default();
    vec![
        list(),
        Filter {
            namespaces: Some(vec![Namespace::Document, Namespace::Styleguide]),
            ..list()
        },
        Filter {
            argosies: Some(names.clone()),
            ..list()
        },
        Filter {
            argosies: Some(names[..names.len().min(2)].to_vec()),
            ..list()
        },
        Filter {
            concept_types: Some(vec!["Note".to_string(), "Skill".to_string()]),
            ..list()
        },
        Filter {
            tags: Some(vec![
                "style".to_string(),
                "deploy".to_string(),
                "rust".to_string(),
            ]),
            ..list()
        },
        Filter {
            language: Some("rust".to_string()),
            ..list()
        },
        Filter {
            category: Some("naming".to_string()),
            ..list()
        },
        Filter {
            namespaces: Some(Vec::new()),
            ..list()
        },
        Filter {
            argosies: Some(Vec::new()),
            ..list()
        },
        Filter {
            concept_types: Some(Vec::new()),
            ..list()
        },
        Filter {
            tags: Some(Vec::new()),
            ..list()
        },
        Filter {
            namespaces: Some(vec![Namespace::Document, Namespace::Skill]),
            argosies: Some(names[..names.len().min(2)].to_vec()),
            ..list()
        },
        Filter {
            tags: Some(vec!["style".to_string()]),
            language: Some("rust".to_string()),
            ..list()
        },
        Filter {
            concept_types: Some(vec!["Styleguide Rule".to_string()]),
            category: Some("imports".to_string()),
            ..list()
        },
    ]
}

// --- The fixture ---

/// What counts as one score, comparing a leg with its recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tie {
    /// A cosine: vec0's distance carries float noise where the store's is exact.
    Cosine,
    /// A BM25 score, relative: FTS5's likewise.
    Lexical,
}

impl Tie {
    fn within(self, a: f32, b: f32) -> bool {
        match self {
            Self::Cosine => (a - b).abs() <= 1e-5,
            Self::Lexical => (a - b).abs() <= 1e-6 * b.abs().max(1.0),
        }
    }
}

/// One record of a corpus's fixture file.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "rec", rename_all = "lowercase")]
enum Record {
    Corpus {
        name: String,
        /// The local bundle's manifest name.
        local: String,
        /// How many passages the corpus has, as the default walk chunks it.
        passages: usize,
    },
    Filter {
        f: usize,
        /// How many passages the filter passes.
        n: usize,
    },
    Query {
        q: usize,
        text: String,
    },
    Case {
        q: usize,
        f: usize,
        /// Passages with a query term among those the filter passes: the
        /// lexical leg's size at every depth.
        nl: usize,
        /// Only on the unfiltered case from here on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tied: Option<bool>,
        /// Each leg's whole ranking in order, each run of tied scores sorted
        /// by key: the first 16 hex digits of the SHA-256 of that listing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        v: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        l: Option<String>,
        /// Each leg's first [`PINNED`] hits as the fixture spells their keys.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tv: Option<Vec<(String, f32)>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tl: Option<Vec<(String, f32)>>,
    },
    Word {
        text: String,
        nl: usize,
        l: String,
    },
}

/// One unfiltered case, kept by query index.
#[derive(Debug, Clone, Default)]
struct Pinned {
    nl: usize,
    tied: bool,
    v: String,
    l: String,
    tv: Vec<(Key, f32)>,
    tl: Vec<(Key, f32)>,
}

/// A corpus's recording.
#[derive(Debug, Default)]
struct Fixture {
    local: String,
    passages: usize,
    /// How many passages each filter passes, by index.
    filters: Vec<usize>,
    queries: Vec<String>,
    /// The unfiltered case of each query, by index.
    unfiltered: Vec<Pinned>,
    /// The lexical leg's size under each filter, by `(query, filter)`.
    lexical: std::collections::HashMap<(usize, usize), usize>,
    words: Vec<(String, usize, String)>,
}

fn corpus(file: &str) -> Fixture {
    let text = fs::read_to_string(workspace(&format!("tests/fixtures/search/{file}.jsonl")))
        .unwrap_or_else(|error| panic!("{}: {error}", file));
    let mut fixture = Fixture::default();
    for line in text.lines() {
        match serde_json::from_str::<Record>(line).unwrap_or_else(|error| panic!("{file}: {error}"))
        {
            Record::Corpus {
                local, passages, ..
            } => {
                fixture.local = local;
                fixture.passages = passages;
            }
            Record::Filter { f, n } => {
                assert_eq!(f, fixture.filters.len(), "{file}: filters in order");
                fixture.filters.push(n);
            }
            Record::Query { q, text } => {
                assert_eq!(q, fixture.queries.len(), "{file}: queries in order");
                fixture.queries.push(text);
            }
            Record::Case {
                q,
                f,
                nl,
                tied,
                v,
                l,
                tv,
                tl,
            } => {
                let known = (q, f, nl);
                assert!(
                    fixture.lexical.insert((q, f), nl).is_none(),
                    "{file}: {known:?} twice"
                );
                if f == 0 {
                    assert_eq!(q, fixture.unfiltered.len(), "{file}: cases in order");
                    fixture.unfiltered.push(Pinned {
                        nl,
                        tied: tied.unwrap_or(false),
                        v: v.unwrap_or_default(),
                        l: l.unwrap_or_default(),
                        tv: tv.map_or_default(|entries| {
                            entries
                                .iter()
                                .map(|(key, score)| (parsed(key), *score))
                                .collect()
                        }),
                        tl: tl.map_or_default(|entries| {
                            entries
                                .iter()
                                .map(|(key, score)| (parsed(key), *score))
                                .collect()
                        }),
                    });
                }
            }
            Record::Word { text, nl, l } => fixture.words.push((text, nl, l)),
        }
    }
    assert!(!fixture.queries.is_empty(), "{file}: no queries");
    fixture
}

/// A key as the fixture spells it: `<argosy>/<concept id>#<ordinal>`.
fn spelled(key: &Key) -> String {
    format!("{}/{}#{}", key.0, key.2, key.3)
}

fn parsed(text: &str) -> Key {
    let (path, ordinal) = text.rsplit_once('#').expect("a key ends in `#<ordinal>`");
    let (argosy, id) = path.split_once('/').expect("a key starts with `<argosy>/`");
    (
        argosy.to_string(),
        Namespace::from_dir_name(id.split('/').next().unwrap_or_default())
            .as_dir_name()
            .to_string(),
        id.to_string(),
        ordinal.parse().expect("an ordinal"),
    )
}

// --- Comparison ---

fn keyed(hits: &[SearchHit]) -> Vec<(Key, f32)> {
    hits.iter()
        .map(|hit| {
            (
                (
                    hit.concept.argosy.clone(),
                    hit.concept.namespace.as_dir_name().to_string(),
                    hit.concept.id.as_str().to_string(),
                    hit.chunk_ordinal,
                ),
                hit.score,
            )
        })
        .collect()
}

/// The tie group of `list` from `start`, sorted by key, and where it ends. A
/// neighbour within `tie` of the one before it is in the same group.
fn group(list: &[(Key, f32)], start: usize, tie: Tie) -> (Vec<Key>, usize) {
    let mut end = start;
    while end + 1 < list.len() && tie.within(list[end + 1].1, list[end].1) {
        end += 1;
    }
    let mut keys: Vec<Key> = list[start..=end]
        .iter()
        .map(|(key, _)| key.clone())
        .collect();
    keys.sort();
    (keys, end + 1)
}

/// The first three hits, for failure messages.
fn top(list: &[(Key, f32)]) -> Vec<(String, f32)> {
    list[..list.len().min(3)]
        .iter()
        .map(|(key, score)| (spelled(key), *score))
        .collect()
}

/// Same hits, same scores, same order except across ties: a group cut by
/// `k` may pick other members.
fn assert_same(expected: &[(Key, f32)], found: &[(Key, f32)], tie: Tie, what: &str) {
    let (mut i, mut j) = (0, 0);
    while i < expected.len() && j < found.len() {
        if expected[i].0 == found[j].0 {
            assert!(
                tie.within(expected[i].1, found[j].1),
                "{what}: {i} {:?}: {} vs {}\n  recorded: {:?}\n  found:    {:?}",
                expected[i].0,
                expected[i].1,
                found[j].1,
                top(expected),
                top(found),
            );
            i += 1;
            j += 1;
            continue;
        }
        let (ga, next_a) = group(expected, i, tie);
        let (gb, next_b) = group(found, j, tie);
        if next_a == expected.len() && next_b == found.len() {
            // Both cut by `k` inside one tie group: other members, same score.
            let _ = (ga, gb);
        } else {
            assert_eq!(ga, gb, "{what}: tie groups at {i} differ");
        }
        assert!(
            tie.within(expected[i].1, found[j].1),
            "{what}: tied scores {} vs {}",
            expected[i].1,
            found[j].1
        );
        i = next_a;
        j = next_b;
    }
    assert_eq!(
        (i, j),
        (expected.len(), found.len()),
        "{what}: lengths {} vs {}",
        expected.len(),
        found.len()
    );
}

/// `part` is `whole` with some hits left out and the rest in order,
/// scoring just the same.
fn assert_restriction(part: &[(Key, f32)], whole: &[(Key, f32)], what: &str) {
    let mut j = 0;
    for (key, score) in part {
        while j < whole.len() && &whole[j].0 != key {
            j += 1;
        }
        let Some((_, whole_score)) = whole.get(j) else {
            panic!(
                "{what}: {} is ranked under the filter but not without it",
                spelled(key)
            );
        };
        assert_eq!(
            score,
            whole_score,
            "{what}: {} scores {score} under the filter and {whole_score} without it",
            spelled(key)
        );
        j += 1;
    }
}

/// A leg's whole ranking in order, each run of tied scores sorted by key, as
/// a short digest: what the fixture pins a full ranking by.
fn digest(list: &[(Key, f32)], tie: Tie) -> String {
    let mut text = String::new();
    let mut start = 0;
    while start < list.len() {
        let (keys, next) = group(list, start, tie);
        for key in &keys {
            text.push_str(&spelled(key));
            text.push('\n');
        }
        start = next;
    }
    crate::hash::sha256_hex(text.as_bytes())[..16].to_string()
}

// --- The engine ---

/// The corpus as a project in the store, indexed once with the mock embedder.
struct Indexed {
    ctx: ProjectContext,
    engine: ProjectEngine<MockEmbedder>,
    embedder: MockEmbedder,
    _scratch: Scratch,
}

fn indexed(ctx: ProjectContext) -> Indexed {
    let scratch = Scratch::new();
    write_project(&scratch.store(), &ctx);
    let mut engine = ProjectEngine::open(
        &scratch.store(),
        SLUG,
        MockEmbedder::new(),
        EngineSettings::default(),
    )
    .unwrap();
    engine.ensure_indexed(|_| {}).unwrap();
    Indexed {
        ctx,
        engine,
        embedder: MockEmbedder::new(),
        _scratch: scratch,
    }
}

impl Indexed {
    fn vector_leg(&self, vector: &[f32], k: usize, filter: &Filter) -> Vec<SearchHit> {
        let visible = self.engine.visible();
        self.engine
            .hits_of(vector_leg(vector, &visible, k, filter).unwrap())
            .unwrap()
    }

    fn lexical_leg(&self, query: &str, k: usize, filter: &Filter) -> Vec<SearchHit> {
        let visible = self.engine.visible();
        self.engine
            .hits_of(lexical_leg(query, &visible, k, filter))
            .unwrap()
    }

    fn lexical(&self, query: &str, k: usize, filter: &Filter) -> Vec<(Key, f32)> {
        keyed(&self.lexical_leg(query, k, filter))
    }

    fn embed(&self, query: &str) -> Vec<f32> {
        self.embedder.embed(&[query.to_string()]).unwrap().remove(0)
    }
}

/// That a small `k` gives a prefix of the leg's whole ranking, and that a
/// search is the fusion of exactly the two legs at the engine's own depth.
fn check_ranking(store: &mut Indexed, query: &str, filter: &Filter, what: &str) {
    let vector = store.embed(query);
    let whole = (
        keyed(&store.vector_leg(&vector, EVERYTHING, filter)),
        store.lexical(query, EVERYTHING, filter),
    );
    for k in SMALL_K {
        let prefix = keyed(&store.vector_leg(&vector, k, filter));
        assert_eq!(
            prefix,
            &whole.0[..k.min(whole.0.len())],
            "{what}: the vector leg at k = {k} is not a prefix of the whole ranking"
        );
        let prefix = store.lexical(query, k, filter);
        assert_eq!(
            prefix,
            &whole.1[..k.min(whole.1.len())],
            "{what}: the lexical leg at k = {k} is not a prefix of the whole ranking"
        );
    }
    for k in SMALL_K.into_iter().chain(once(EVERYTHING)) {
        let fetch = crate::index::hybrid_fetch_k(k);
        let expected = rrf_fuse(
            &[
                store.vector_leg(&vector, fetch, filter),
                store.lexical_leg(query, fetch, filter),
            ],
            k,
        );
        let found = store
            .engine
            .search(&Query {
                text: query.to_string(),
                k,
                filter: filter.clone(),
            })
            .unwrap();
        assert_eq!(
            keyed(&found),
            keyed(&expected),
            "{what}: the search at k = {k} is not the fusion of its legs"
        );
    }
}

/// Every query, filter and `k` of one corpus against its recording.
fn check_corpus(file: &str, ctx: ProjectContext) {
    let mut fixture = corpus(file);
    assert_eq!(
        fixture.local,
        ctx.local().manifest().name(),
        "{file}: the local bundle"
    );
    let mut store = indexed(ctx);
    let filters = filters(&store.ctx);
    assert_eq!(
        fixture.filters.len(),
        filters.len(),
        "{file}: the filter matrix changed"
    );
    for (qi, query) in fixture.queries.iter().enumerate() {
        let pinned = std::mem::take(&mut fixture.unfiltered[qi]);
        let what = format!("{file}: {query:?}");
        let none = &filters[0];
        let vector = store.embed(query);
        let whole = (
            keyed(&store.vector_leg(&vector, EVERYTHING, none)),
            store.lexical(query, EVERYTHING, none),
        );
        assert_eq!(
            whole.0.len(),
            fixture.passages,
            "{what}: the vector leg ranks every passage"
        );
        assert_eq!(whole.1.len(), pinned.nl, "{what}: lexical hits");
        if pinned.tied {
            assert!(
                whole.0.iter().all(|(_, score)| score.abs() <= 1e-5),
                "{what}: a query with no tokens ties every passage at zero: {:?}",
                top(&whole.0)
            );
        } else {
            assert_same(
                &pinned.tv,
                &whole.0[..PINNED.min(whole.0.len())],
                Tie::Cosine,
                &what,
            );
        }
        assert_same(
            &pinned.tl,
            &whole.1[..PINNED.min(whole.1.len())],
            Tie::Lexical,
            &what,
        );
        assert_eq!(
            digest(&whole.0, Tie::Cosine),
            pinned.v,
            "{what}: vector leg"
        );
        assert_eq!(
            digest(&whole.1, Tie::Lexical),
            pinned.l,
            "{what}: lexical leg"
        );
        check_ranking(&mut store, query, none, &what);

        for (fi, filter) in filters.iter().enumerate().skip(1) {
            let what = format!("{what} under filter {fi}");
            let part = (
                keyed(&store.vector_leg(&vector, EVERYTHING, filter)),
                store.lexical(query, EVERYTHING, filter),
            );
            assert_eq!(part.0.len(), fixture.filters[fi], "{what}: passages passed");
            assert_eq!(
                part.1.len(),
                fixture.lexical[&(qi, fi)],
                "{what}: lexical hits"
            );
            assert_restriction(&part.0, &whole.0, &what);
            assert_restriction(&part.1, &whole.1, &what);
            check_ranking(&mut store, query, filter, &what);
        }
    }
    for (word, nl, l) in &fixture.words {
        let what = format!("{file}: {word:?}");
        let whole = store.lexical(word, EVERYTHING, &filters[0]);
        assert_eq!(whole.len(), *nl, "{what}: lexical hits");
        assert_eq!(digest(&whole, Tie::Lexical), *l, "{what}: lexical leg");
        check_ranking(&mut store, word, &filters[0], &what);
    }
}

#[test]
fn the_legs_match_sqlite_on_the_eval_corpus() {
    let (_dir, ctx) = corpus_a();
    check_corpus("eval-corpus", ctx);
}

#[test]
fn the_legs_match_sqlite_on_a_project_with_rule_imports() {
    let (_local, _imported, ctx) = corpus_b();
    check_corpus("rule-imports", ctx);
}

#[test]
fn the_legs_match_sqlite_on_a_tricky_corpus() {
    let (_dir, ctx) = corpus_c();
    check_corpus("tricky", ctx);
}

#[test]
fn a_key_round_trips_through_its_spelling() {
    let key: Key = (
        "argosy-docs".to_string(),
        "document".to_string(),
        "document/architecture".to_string(),
        3,
    );
    assert_eq!(parsed(&spelled(&key)), key);
}

// --- The tokenizer against FTS5's recorded vocabulary ---

/// `fts5-unicode61.json`: what FTS5's `unicode61` tokenizer made of each
/// sample text, and of every one-character document in the BMP.
#[derive(Deserialize)]
struct Tokenizer {
    /// `(text, its distinct terms)`.
    samples: Vec<(String, Vec<String>)>,
    /// The vocabulary of one-character documents, as runs over code points:
    /// `[first, last]` yields no term; `[first, last, delta]` yields the one
    /// term `U+(code point + delta)` for each; `[code point, [terms]]` is
    /// spelled out. Non-characters inside a run are skipped.
    sweep: Vec<serde_json::Value>,
}

fn tokenizer() -> Tokenizer {
    serde_json::from_str(
        &fs::read_to_string(workspace("tests/fixtures/search/fts5-unicode61.json")).unwrap(),
    )
    .unwrap()
}

fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    super::super::unicode61::tokenize(text, &mut out);
    out
}

#[test]
fn the_tokenizer_splits_as_fts5_did() {
    for (text, expected) in tokenizer().samples {
        let expected: BTreeSet<String> = expected.into_iter().collect();
        assert_eq!(
            tokens(&text).into_iter().collect::<BTreeSet<_>>(),
            expected,
            "{text:?}"
        );
    }
}

/// One row per BMP code point: FTS5's `(term, doc)` vocabulary, as recorded.
#[test]
fn unicode61_gives_fts5s_vocabulary_for_every_bmp_code_point() {
    let mut covered = 0usize;
    let numbers = |run: &[serde_json::Value]| -> Option<Vec<i64>> {
        run.iter()
            .map(|value| value.as_i64())
            .collect::<Option<Vec<_>>>()
    };
    for run in tokenizer().sweep {
        let run = run.as_array().expect("a sweep entry is an array");
        let mut expected = |code: u32, terms: &[String]| {
            let Some(c) = char::from_u32(code) else {
                return;
            };
            covered += 1;
            assert_eq!(tokens(&c.to_string()), terms, "U+{code:04X}");
        };
        if let Some([first, last]) = numbers(run).as_deref() {
            let term = Vec::new();
            for code in (*first as u32)..=(*last as u32) {
                expected(code, &term);
            }
        } else if let Some([first, last, delta]) = numbers(run).as_deref() {
            for code in (*first as u32)..=(*last as u32) {
                let folded = (i64::from(code) + delta) as u32;
                let term = char::from_u32(folded)
                    .map(|c| vec![c.to_string()])
                    .unwrap_or_default();
                expected(code, &term);
            }
        } else if let [code, terms] = run.as_slice() {
            let terms: Vec<String> = terms
                .as_array()
                .expect("a spelled-out entry lists its terms")
                .iter()
                .map(|term| term.as_str().expect("a term").to_string())
                .collect();
            expected(code.as_u64().unwrap() as u32, &terms);
        } else {
            panic!("malformed sweep entry {run:?}");
        }
    }
    assert_eq!(
        covered,
        0x1_0000 - 0x800,
        "every BMP code point but the surrogates"
    );
}

// --- The retrieval eval over segments ---

fn dataset(floors: Option<Thresholds>) -> EvalDataset {
    let mut dataset: EvalDataset =
        serde_json::from_str(&fs::read_to_string(workspace("evals/retrieval.json")).unwrap())
            .unwrap();
    if let Some(floors) = floors {
        dataset.min = floors;
    }
    dataset
}

fn print_report(report: &EvalReport) {
    for (k, recall) in &report.recall_at_k {
        eprintln!("recall@{k} = {recall:.3}");
    }
    eprintln!("mrr = {:.3}", report.mrr);
    for check in &report.checks {
        eprintln!(
            "{}: observed {:.3}, required {:.3}, passed {}",
            check.metric, check.observed, check.required, check.passed
        );
    }
}

/// The CI lexical job's floors through the engine, in lexical mode: no model,
/// the fusion and eval paths unchanged.
#[test]
fn the_retrieval_eval_passes_its_lexical_floors_over_the_engine() {
    let ctx = ProjectContext::open(workspace("evals/corpus"), []).unwrap();
    let scratch = Scratch::new();
    write_project(&scratch.store(), &ctx);
    let mut engine = ProjectEngine::open(
        &scratch.store(),
        SLUG,
        LexicalOnlyProvider,
        EngineSettings::default(),
    )
    .unwrap();
    let built = engine.ensure_indexed(|_| {}).unwrap();
    assert!(built.built == ["argosy-docs"], "{built:?}");
    assert_eq!(built.embedded, 0);
    let status = engine.status().unwrap();
    assert!(
        status.complete
            && status
                .bundles
                .iter()
                .all(|bundle| bundle.state == IndexState::LexicalOnly)
    );
    let mut floors = Thresholds::new();
    floors.with_recall(5, 0.9).with_mrr(0.75);
    let report = engine.eval(&dataset(Some(floors))).unwrap();
    print_report(&report);
    assert!(report.passed, "{report:?}");
}

/// The dataset's own floors with the default model, through the engine and a
/// `Vectors` segment it built.
#[test]
#[ignore = "embeds the corpus with the default model; run locally in release, numbers in the PR"]
fn the_retrieval_eval_passes_its_floors_with_the_default_model() {
    use crate::config::Config;
    use crate::index::animist::LazyAnimistProvider;

    let scratch = Scratch::new();
    let store = scratch.store();
    store
        .commit_local_edits(
            SLUG,
            crate::package::pack_files(&workspace("evals/corpus"))
                .unwrap()
                .into_iter()
                .map(|file| Edit::Put {
                    file,
                    expect: Expect::Absent,
                })
                .collect(),
        )
        .unwrap();
    let config = Config::default();
    let cache = std::env::var_os("ARGOSY_EMBED_CACHE_DIR")
        .is_none()
        .then(|| config.embed_cache_dir())
        .flatten();
    let provider = LazyAnimistProvider::from_config(&config, cache).unwrap();
    let mut engine =
        ProjectEngine::open(&store, SLUG, provider, EngineSettings::default()).unwrap();
    let built = engine.ensure_indexed(|_| {}).unwrap();
    assert!(built.errors.is_empty(), "{built:?}");
    let report = engine.eval(&dataset(None)).unwrap();
    print_report(&report);
    assert!(report.passed, "{report:?}");
}

// --- Many passages ---

const BENCH_MODEL: &str = "bench-384@1";
const BENCH_QUERY: &str = "w3 w17 w250 w999 w1";

/// A Zipflish document of about `words` words over a 1,000-word vocabulary.
fn bench_document(random: &mut u64, words: usize) -> String {
    let mut next = move || {
        *random ^= *random << 13;
        *random ^= *random >> 7;
        *random ^= *random << 17;
        *random
    };
    let mut text = format!(
        "---\ntype: Note\n---\n# Doc\n\nDocument number {}.\n\n",
        next() % 10_000
    );
    for _ in 0..words {
        // Squaring skews towards the common words, as Zipf would.
        let unit = (next() % 10_000) as f64 / 10_000.0;
        let index = (unit * unit * 1000.0) as u64;
        text.push_str(&format!("w{index} "));
    }
    text
}

/// A synthetic local bundle of `count` passages, each a file of its own,
/// alternating between `document/` and `memory/`.
fn bench_bundle(count: usize) -> TempDir {
    let mut random = 0x2545_F491_4F6C_DD1D_u64;
    let files: Vec<(String, String)> = (0..count)
        .map(|i| {
            let path = if i % 2 == 0 {
                format!("document/d{i}.md")
            } else {
                format!("memory/m{i}.md")
            };
            let text = if i % 7 == 0 {
                format!("{}topic0 common", bench_document(&mut random, 150))
            } else {
                bench_document(&mut random, 150)
            };
            (path, text)
        })
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    make_argosy("bench", &refs)
}

fn bench_embedder() -> MockEmbedder {
    MockEmbedder::with_model_id(BENCH_MODEL).with_dimension(384)
}

/// Filters apply before the top `k` are taken, with no cap on the way: over
/// 5,000 passages a filter that passes thousands still ranks every one, where
/// the SQLite store's vector search capped `k` at 4,096.
#[test]
fn a_filtered_search_over_5_000_passages_ranks_every_match() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let bundle = bench_bundle(5_000);
    store
        .commit_local_edits(
            "p",
            crate::package::pack_files(bundle.path())
                .unwrap()
                .into_iter()
                .map(|file| Edit::Put {
                    file,
                    expect: Expect::Absent,
                })
                .collect(),
        )
        .unwrap();
    let mut engine =
        ProjectEngine::open(&store, "p", bench_embedder(), EngineSettings::default()).unwrap();
    let built = engine.ensure_indexed(|_| {}).unwrap();
    assert_eq!(built.passages, 5_000);
    assert!(built.errors.is_empty(), "{built:?}");

    let filter = Filter {
        namespaces: Some(vec![Namespace::Document]),
        ..Filter::default()
    };
    let hits = engine
        .search(&Query {
            text: BENCH_QUERY.to_string(),
            k: EVERYTHING,
            filter,
        })
        .unwrap();
    assert_eq!(hits.len(), 2_500);
    assert!(
        hits.iter()
            .all(|hit| hit.concept.namespace == Namespace::Document)
    );
    let scores: Vec<f32> = hits.iter().map(|hit| hit.score).collect();
    assert!(
        scores.windows(2).all(|pair| pair[0] >= pair[1]),
        "best first: {scores:?}"
    );
    let unfiltered = engine
        .search(&Query::unscoped(BENCH_QUERY, EVERYTHING))
        .unwrap();
    assert_eq!(unfiltered.len(), 5_000);
}
