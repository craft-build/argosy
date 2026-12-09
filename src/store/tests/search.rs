//! The SQLite and segment legs side by side: the same corpus in both, and
//! every query, filter and `k` must give the same hits and scores. Runs only
//! with `default-index`, where SQLite is compiled in.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::iter::once;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::*;
use crate::bundle::{Argosy, Namespace};
use crate::concept::{Concept, ConceptId};
use crate::context::{ProjectContext, QualifiedConceptId};
use crate::error::Result as IndexResult;
use crate::index::chunk;
use crate::index::sqlite::SqliteVecStore;
use crate::index::tests::{MockEmbedder, fixture, make_argosy};
use crate::index::{
    EmbeddingProvider, EmbeddingUnit, EvalDataset, EvalReport, Filter, Index,
    LEXICAL_ONLY_MODEL_ID, LexicalOnlyProvider, Query, SearchHit, Thresholds, UnitMeta,
    VectorStore, eval::run_eval, rrf_fuse,
};

/// What a hit is keyed by in both stores.
type Key = (String, String, String, u32);

/// The default namespace walk `Index::new` uses.
const NAMESPACES: [Namespace; 4] = [
    Namespace::Document,
    Namespace::Skill,
    Namespace::Styleguide,
    Namespace::Memory,
];

fn workspace(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(name)
}

// --- The chunk loop PR 5 will own ---

/// `UnitMeta::from_concept`'s fields, as a segment stores them.
fn fields_of(concept: &Concept) -> ConceptFields {
    ConceptFields {
        concept_type: concept.concept_type().map(str::to_string),
        description: concept.description().map(str::to_string),
        tags: concept.tags().iter().map(|tag| tag.to_string()).collect(),
        language: concept.frontmatter_str("language").map(str::to_string),
        category: concept.frontmatter_str("category").map(str::to_string),
        verified: concept.frontmatter_str("verified").map(str::to_string),
    }
}

/// Every passage of `argosy` under `namespaces`, in `gather_concepts`'s walk
/// order, with `embed_text` the chunk's text.
fn passages_of(
    argosy: &Argosy,
    namespaces: &[Namespace],
    chunk_config: chunk::ChunkConfig,
) -> IndexResult<Vec<PassageInput>> {
    let mut out = Vec::new();
    for namespace in namespaces {
        for (id, concept) in argosy.concepts(namespace)? {
            let fallback = id.as_str().rsplit('/').next().unwrap_or_default();
            for chunk in chunk::chunk_concept(&concept, fallback, chunk_config) {
                out.push(PassageInput {
                    path: format!("{}.md", id.as_str()),
                    ordinal: chunk.ordinal,
                    start: chunk.start_byte,
                    end: chunk.end_byte,
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    heading_path: chunk.heading_path,
                    embed_text: chunk.text,
                    fields: fields_of(&concept),
                });
            }
        }
    }
    Ok(out)
}

// --- The two stores over one project ---

/// The loaded segments of every visible argosy, as a [`VectorStore`], so
/// `Index::search`, `rrf_fuse` and `run_eval` run over the legs unchanged.
/// Writes are not implemented: segments are built, not upserted.
struct Segments {
    model_id: String,
    visible: Vec<(String, IndexSegment)>,
    packs: Vec<Pack>,
}

impl Segments {
    /// One segment per visible argosy of `ctx`, packs written under `dir`:
    /// embedded with `embedder`, or lexical-only without one.
    fn build(ctx: &ProjectContext, dir: &Path, embedder: Option<&MockEmbedder>) -> Self {
        let chunk_config = chunk::ChunkConfig::default();
        let spec = IndexSpec {
            identity: ModelIdentity::simple(
                embedder.map_or(LEXICAL_ONLY_MODEL_ID, MockEmbedder::model_id),
            ),
            mode: if embedder.is_some() {
                IndexMode::Vectors
            } else {
                IndexMode::LexicalOnly
            },
            chunker: chunk_config.identity(),
        };
        let mut segments = Self {
            model_id: spec.identity.model.clone(),
            visible: Vec::new(),
            packs: Vec::new(),
        };
        let mut visit = |name: &str, argosy: &Argosy, is_local: bool| {
            let files =
                crate::package::pack_files(argosy.root().expect("a directory bundle")).unwrap();
            let id = Pack::write(dir, files).unwrap();
            let pack = Pack::open(dir, id).unwrap();
            let namespaces: Vec<Namespace> = NAMESPACES
                .iter()
                .filter(|namespace| is_local || **namespace != Namespace::Memory)
                .cloned()
                .collect();
            let inputs = passages_of(argosy, &namespaces, chunk_config).unwrap();
            let known: HashMap<Digest, Vec<f32>> = match embedder {
                Some(embedder) => {
                    let texts: Vec<String> = inputs
                        .iter()
                        .map(|input| input.embed_text.clone())
                        .collect();
                    let vectors = embedder.embed(&texts).unwrap();
                    inputs
                        .iter()
                        .zip(&vectors)
                        .map(|(input, vector)| {
                            (Digest::of(input.embed_text.as_bytes()), vector.clone())
                        })
                        .collect()
                }
                None => HashMap::new(),
            };
            let width = embedder.map_or(0, |_| 128);
            let segment = IndexSegment::assemble(&pack, &spec, width, inputs, &known).unwrap();
            segments.visible.push((name.to_string(), segment));
            segments.packs.push(pack);
        };
        let local: &Argosy = ctx.local();
        visit(local.manifest().name(), local, true);
        for argosy in ctx.imported() {
            visit(argosy.manifest().name(), argosy, false);
        }
        segments
    }

    fn shown(&self) -> Vec<Visible<'_>> {
        self.visible
            .iter()
            .map(|(name, segment)| Visible {
                argosy: name,
                segment,
            })
            .collect()
    }

    fn hit(&self, hit: Hit) -> IndexResult<SearchHit> {
        let (argosy, segment) = &self.visible[hit.bundle];
        let passage = &segment.passages()[hit.passage];
        let source = self.packs[hit.bundle]
            .read(&passage.path)
            .expect("a passage's file is in its pack");
        let text = std::str::from_utf8(&source[passage.start as usize..passage.end as usize])
            .map_err(|_| {
                crate::error::IndexSnafu {
                    reason: format!("`{}` is not UTF-8 at its passage", passage.path),
                }
                .build()
            })?;
        let fields = segment.fields(&passage.path).cloned().unwrap_or_default();
        Ok(SearchHit {
            concept: key_of(argosy, passage),
            score: hit.score,
            meta: UnitMeta {
                concept_type: fields.concept_type,
                description: fields.description,
                tags: fields.tags,
                language: fields.language,
                category: fields.category,
            },
            chunk_ordinal: passage.ordinal,
            heading_path: passage.heading_path.clone(),
            start_line: passage.start_line,
            end_line: passage.end_line,
            passage: text.to_string(),
        })
    }
}

/// A passage's concept, from its path: what `gather_concepts` would record.
fn key_of(argosy: &str, passage: &Passage) -> QualifiedConceptId {
    QualifiedConceptId {
        argosy: argosy.to_string(),
        namespace: Namespace::from_dir_name(passage.path.split('/').next().unwrap_or_default()),
        id: ConceptId::try_from(Path::new(&passage.path)).expect("a concept path"),
    }
}

impl VectorStore for Segments {
    fn model_id(&self) -> Option<&str> {
        Some(&self.model_id)
    }

    fn recorded_dimensions(&self) -> Option<usize> {
        self.visible
            .first()
            .map(|(_, segment)| segment.dimensions() as usize)
    }

    fn set_model_id(&mut self, id: &str) -> IndexResult<()> {
        self.model_id = id.to_string();
        Ok(())
    }

    fn upsert(&mut self, _: &[EmbeddingUnit]) -> IndexResult<()> {
        panic!("segments are built from a pack, not upserted")
    }

    fn remove_concept(&mut self, _: &QualifiedConceptId) -> IndexResult<()> {
        panic!("segments are built from a pack, not edited")
    }

    fn unit_hashes(&self) -> IndexResult<HashMap<QualifiedConceptId, String>> {
        // One entry per concept: the first passage's embed hash stands in for
        // the concept hash SQLite stores on every row.
        let mut out = HashMap::new();
        for (argosy, segment) in &self.visible {
            for passage in segment.passages() {
                out.entry(key_of(argosy, passage))
                    .or_insert_with(|| passage.embed_hash.to_string());
            }
        }
        Ok(out)
    }

    fn clear(&mut self) -> IndexResult<()> {
        panic!("segments are built from a pack, not cleared")
    }

    fn search(&self, vector: &[f32], k: usize, filter: &Filter) -> IndexResult<Vec<SearchHit>> {
        let shown = self.shown();
        let hits = vector_leg(vector, &shown, k, filter).map_err(|error| {
            crate::error::IndexSnafu {
                reason: error.to_string(),
            }
            .build()
        })?;
        hits.into_iter().map(|hit| self.hit(hit)).collect()
    }

    fn lexical_search(&self, text: &str, k: usize, filter: &Filter) -> IndexResult<Vec<SearchHit>> {
        let shown = self.shown();
        lexical_leg(text, &shown, k, filter)
            .into_iter()
            .map(|hit| self.hit(hit))
            .collect()
    }
}

/// The same project in both stores.
struct Both {
    ctx: ProjectContext,
    sqlite: Index<MockEmbedder, SqliteVecStore>,
    segments: Segments,
    embedder: MockEmbedder,
    // Kept alive for the SQLite file and the packs.
    _dirs: (TempDir, TempDir),
}

fn both(ctx: ProjectContext) -> Both {
    let dirs = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let embedder = MockEmbedder::new();
    let mut sqlite = Index::new(
        MockEmbedder::new(),
        SqliteVecStore::open(dirs.0.path().join("index.db")).unwrap(),
    );
    sqlite.reconcile(&ctx).unwrap();
    let segments = Segments::build(&ctx, dirs.1.path(), Some(&embedder));
    Both {
        ctx,
        sqlite,
        segments,
        embedder,
        _dirs: dirs,
    }
}

// --- Corpora ---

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

/// The tie group of `list` from `start`: its keys, and where it ends. A
/// neighbour closer than `tie` is in the same group.
fn group(list: &[(Key, f32)], start: usize, tie: f32) -> (BTreeSet<Key>, usize) {
    let mut end = start;
    while end + 1 < list.len() && (list[end + 1].1 - list[end].1).abs() < tie {
        end += 1;
    }
    (
        list[start..=end]
            .iter()
            .map(|(key, _)| key.clone())
            .collect(),
        end + 1,
    )
}

/// The first three hits, for failure messages.
fn top(hits: &[SearchHit]) -> Vec<(String, f32, String)> {
    hits[..hits.len().min(3)]
        .iter()
        .map(|hit| {
            (
                hit.concept.id.to_string(),
                hit.score,
                hit.passage[..hit.passage.len().min(60)].to_string(),
            )
        })
        .collect()
}

/// Same hits, same scores, same order except across ties (`tie` is what
/// counts as one): a group cut by `k` may pick other members.
fn assert_same(sqlite: &[SearchHit], store: &[SearchHit], tie: f32, what: &str) {
    let (a, b) = (keyed(sqlite), keyed(store));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].0 == b[j].0 {
            assert!(
                (a[i].1 - b[j].1).abs() <= tie,
                "{what}: {i} {:?}: {} vs {}\n  sqlite: {:?}\n  store:  {:?}",
                a[i].0,
                a[i].1,
                b[j].1,
                top(sqlite),
                top(store),
            );
            i += 1;
            j += 1;
            continue;
        }
        let (ga, next_a) = group(&a, i, tie);
        let (gb, next_b) = group(&b, j, tie);
        if next_a == a.len() && next_b == b.len() {
            // Both cut by `k` inside one tie group: other members, same score.
            let _ = (ga, gb);
        } else {
            assert_eq!(ga, gb, "{what}: tie groups at {i} differ");
        }
        assert!(
            (a[i].1 - b[j].1).abs() <= tie,
            "{what}: tied scores {} vs {}",
            a[i].1,
            b[j].1
        );
        i = next_a;
        j = next_b;
    }
    assert_eq!(
        (i, j),
        (a.len(), b.len()),
        "{what}: lengths {} vs {}",
        a.len(),
        b.len()
    );
}

/// Every passage of `ctx`'s argosies named in `names`, as the default walk
/// sees them: the local bundle whole, imports without their memory.
fn words(ctx: &ProjectContext, names: &[&str]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let local: &Argosy = ctx.local();
    for (argosy, is_local) in
        once((local, true)).chain(ctx.imported().map(|argosy| (argosy, false)))
    {
        if !is_local && !names.contains(&argosy.manifest().name()) {
            continue;
        }
        let namespaces: Vec<Namespace> = NAMESPACES
            .iter()
            .filter(|namespace| is_local || **namespace != Namespace::Memory)
            .cloned()
            .collect();
        for input in passages_of(argosy, &namespaces, chunk::ChunkConfig::default()).unwrap() {
            for word in input.embed_text.split(|c: char| !c.is_alphanumeric()) {
                if !word.is_empty() {
                    out.insert(word.to_string());
                }
            }
        }
    }
    out
}

/// The manifest names of every visible argosy, local first.
fn names(ctx: &ProjectContext) -> Vec<String> {
    let local: &Argosy = ctx.local();
    once(local)
        .chain(ctx.imported())
        .map(|argosy| argosy.manifest().name().to_string())
        .collect()
}

fn filters(ctx: &ProjectContext) -> Vec<Filter> {
    let names = names(ctx);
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

/// The queries every filter and `k` run with.
fn matrix_queries(words: &BTreeSet<String>) -> Vec<String> {
    let mut queries: Vec<String> = Vec::new();
    let dataset: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(workspace("evals/retrieval.json")).unwrap())
            .unwrap();
    for query in dataset["queries"].as_array().unwrap() {
        queries.push(query["query"].as_str().unwrap().to_string());
    }
    let sample: Vec<&String> = words.iter().step_by((words.len() / 12).max(1)).collect();
    for pair in sample.windows(2) {
        queries.push(format!("{} {}", pair[0], pair[1]));
    }
    queries.extend([
        "USR-1042".to_string(),
        "snake_case CamelCase kebab-case".to_string(),
        "a1-b2 v1.2".to_string(),
        "CAFÉ RÉSUMÉ Zürich".to_string(),
        "cafe\u{301} resume\u{301}".to_string(),
        "中文 한국어 テスト".to_string(),
        "a🚀b 🚀 😁".to_string(),
        "שָׁלוֹם".to_string(),
        "שָׁלוֹם תַּג".to_string(),
        "ש ל ו ם".to_string(),
        "shalom".to_string(),
        "ภาษาไทย ทดสอบ".to_string(),
        "omnipresent".to_string(),
        "omnipresent alpha".to_string(),
        "same term in id".to_string(),
        "document/code document/accents.md".to_string(),
        "skill/rotate".to_string(),
        "Sentence 150".to_string(),
        (1..=33)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" "),
        "omnipresent omnipresent omnipresent".to_string(),
        "!!! --- ...".to_string(),
        "\u{5B0}".to_string(),
        "".to_string(),
    ]);
    queries
}

/// vec0 caps `k` at 4,096, so SQLite can only show the first stretch of a
/// full ranking; the store has no such limit.
const SQLITE_K_CAP: usize = 4096;

fn check(both: &Both, query: &str, filter: &Filter, k: usize, what: &str) {
    let vector = both.embedder.embed(&[query.to_string()]).unwrap().remove(0);
    let sqlite = both
        .sqlite
        .store()
        .search(&vector, k.min(SQLITE_K_CAP), filter)
        .unwrap();
    let store = both.segments.search(&vector, k, filter).unwrap();
    let store = &store[..store.len().min(sqlite.len().max(k.min(SQLITE_K_CAP)))];
    // vec0 reports the L2 distance; over unit vectors its square is 2 − 2·cosine.
    // A query with no tokens embeds to the zero vector, where nothing ties or
    // ranks: only the hit set can be compared.
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    let tie = if (norm - 1.0).abs() < 1e-6 {
        1e-5
    } else {
        f32::INFINITY
    };
    let cosine: Vec<SearchHit> = sqlite
        .iter()
        .cloned()
        .map(|mut hit| {
            hit.score = 1.0 - hit.score * hit.score / 2.0;
            hit
        })
        .collect();
    assert_same(
        &cosine,
        store,
        tie,
        &format!("{what}: vector leg of {query:?}"),
    );

    let sqlite = both
        .sqlite
        .store()
        .lexical_search(query, k, filter)
        .unwrap();
    let store = both.segments.lexical_search(query, k, filter).unwrap();
    let mut a = keyed(&sqlite);
    let mut b = keyed(&store);
    a.sort_by(|x, y| x.0.cmp(&y.0));
    b.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(
        a.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        b.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        "{what}: lexical hits of {query:?} with {filter:?}"
    );
    for ((_, x), (_, y)) in a.iter().zip(&b) {
        assert!(
            (x - y).abs() <= 1e-6 * y.abs().max(1.0),
            "{what}: {query:?}: {x} vs {y}"
        );
    }
    assert_same(
        &sqlite,
        &store,
        1e-6,
        &format!("{what}: lexical leg of {query:?}"),
    );
}

/// Small `k` must be a prefix of the store's own full ranking.
fn check_prefixes(both: &Both, query: &str, filter: &Filter) {
    let vector = both.embedder.embed(&[query.to_string()]).unwrap().remove(0);
    let full = both.segments.search(&vector, 10_000, filter).unwrap();
    let lexical_full = both.segments.lexical_search(query, 10_000, filter).unwrap();
    for k in [1usize, 3, 5, 10] {
        assert_eq!(
            keyed(&both.segments.search(&vector, k, filter).unwrap()),
            keyed(&full)[..k.min(full.len())],
            "{query:?}"
        );
        assert_eq!(
            keyed(&both.segments.lexical_search(query, k, filter).unwrap()),
            keyed(&lexical_full)[..k.min(lexical_full.len())],
            "{query:?}"
        );
    }
}

#[test]
fn the_legs_match_sqlite_on_the_eval_corpus() {
    let (_dir, ctx) = corpus_a();
    let both = both(ctx);
    let words = words(&both.ctx, &["argosy-docs"]);
    for filter in filters(&both.ctx) {
        for query in matrix_queries(&words) {
            for k in [1, 3, 5, 10, 10_000] {
                check(&both, &query, &filter, k, "corpus a");
            }
            check_prefixes(&both, &query, &filter);
        }
    }
    for word in &words {
        for k in [5, 10_000] {
            check(&both, word, &Filter::default(), k, "corpus a words");
        }
    }
}

#[test]
fn the_legs_match_sqlite_on_a_project_with_rule_imports() {
    let (_local, _imported, ctx) = corpus_b();
    let both = both(ctx);
    let names = names(&both.ctx);
    let words = words(
        &both.ctx,
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    for filter in filters(&both.ctx) {
        for query in matrix_queries(&words) {
            for k in [1, 3, 5, 10, 10_000] {
                check(&both, &query, &filter, k, "corpus b");
            }
        }
    }
    for word in &words {
        check(&both, word, &Filter::default(), 10_000, "corpus b words");
    }
}

#[test]
fn the_legs_match_sqlite_on_a_tricky_corpus() {
    let (_dir, ctx) = corpus_c();
    let both = both(ctx);
    let words = words(&both.ctx, &["tricky"]);
    for filter in filters(&both.ctx) {
        for query in matrix_queries(&words) {
            for k in [1, 3, 5, 10, 10_000] {
                check(&both, &query, &filter, k, "corpus c");
            }
        }
    }
    for word in &words {
        for k in [5, 10_000] {
            check(&both, word, &Filter::default(), k, "corpus c words");
        }
    }
}

// --- The tokenizer against FTS5's own ---

/// What FTS5's `unicode61` makes of `text`, through a scratch table and
/// `fts5vocab`.
fn fts5_tokens(conn: &rusqlite::Connection, text: &str) -> BTreeSet<String> {
    conn.execute_batch("DELETE FROM t").unwrap();
    conn.execute("INSERT INTO t(rowid, body) VALUES (1, ?1)", [text])
        .unwrap();
    let mut stmt = conn.prepare("SELECT term FROM v WHERE doc = 1").unwrap();
    let terms = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<BTreeSet<_>>>()
        .unwrap();
    stmt.finalize().unwrap();
    terms
}

#[test]
fn the_tokenizer_splits_as_fts5_does() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE t USING fts5(body, tokenize='unicode61');
         CREATE VIRTUAL TABLE v USING fts5vocab(t, 'row');",
    )
    .unwrap();
    for text in [
        "Café café cafe\u{301} ÉCOLE",
        "USR-1042 snake_case a1-b2 v1.2 1,000",
        "İ ı ß ẞ Σ ς ΣAS ἀς ᾈ",
        "² ¹½ x² º ª aºb ʰx",
        "中文 日本語語 ab中",
        "a\u{E000}b \u{F8FF}c",
        "😀 😁a 🏳️\u{200D}🌈 x😀y",
        "e\u{300} \u{300} a\u{301}b",
        "שָׁלוֹם עוֹלָם תַּג",
        "ภาษาไทย ทดสอบ",
        "soft\u{AD}hyphen \u{34F}x",
    ] {
        let mut ours = Vec::new();
        super::super::unicode61::tokenize(text, &mut ours);
        let ours: BTreeSet<String> = ours.into_iter().collect();
        assert_eq!(fts5_tokens(&conn, text), ours, "{text:?}");
    }
}

/// One row per BMP code point: FTS5's `(term, doc)` vocabulary equals ours.
#[test]
fn unicode61_sweep_matches_fts5_vocabulary() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE t USING fts5(body, tokenize='unicode61');
         CREATE VIRTUAL TABLE v USING fts5vocab(t, 'instance');",
    )
    .unwrap();
    let texts: Vec<(u32, String)> = (0..0x1_0000)
        .filter_map(|code| char::from_u32(code).map(|c| (code, c.to_string())))
        .collect();
    conn.execute_batch("BEGIN").unwrap();
    {
        let mut stmt = conn
            .prepare("INSERT INTO t(rowid, body) VALUES (?1, ?2)")
            .unwrap();
        for (code, text) in &texts {
            stmt.execute(rusqlite::params![*code as i64, text]).unwrap();
        }
        stmt.finalize().unwrap();
    }
    conn.execute_batch("COMMIT").unwrap();
    let mut stmt = conn.prepare("SELECT term, doc FROM v").unwrap();
    let theirs: BTreeSet<(String, u32)> = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u32))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    stmt.finalize().unwrap();
    let mut ours: BTreeSet<(String, u32)> = BTreeSet::new();
    let mut tokens = Vec::new();
    for (code, text) in &texts {
        tokens.clear();
        super::super::unicode61::tokenize(text, &mut tokens);
        for token in &tokens {
            ours.insert((token.clone(), *code));
        }
    }
    let only_theirs: Vec<_> = theirs.difference(&ours).take(20).collect();
    let only_ours: Vec<_> = ours.difference(&theirs).take(20).collect();
    assert!(
        theirs == ours,
        "{} vs {} terms; only FTS5's: {only_theirs:?}; only ours: {only_ours:?}",
        theirs.len(),
        ours.len()
    );
}

#[test]
fn an_empty_quoted_term_matches_nothing_in_either() {
    // What FTS5 does with `""` in the OR list, probed: nothing, and the
    // other terms score as if it were absent.
    let (_dir, ctx) = corpus_c();
    let both = both(ctx);
    for query in ["\u{5B0}", "omnipresent \u{5B0}", "\u{5B0} omnipresent"] {
        check(&both, query, &Filter::default(), 10_000, "empty term");
    }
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

/// The CI lexical job's floors over a lexical-only segment: no model, the
/// fusion and eval paths unchanged.
#[test]
fn the_retrieval_eval_passes_its_lexical_floors_over_segments() {
    let ctx = ProjectContext::open(workspace("evals/corpus"), []).unwrap();
    let dir = TempDir::new().unwrap();
    let segments = Segments::build(&ctx, dir.path(), None);
    assert_eq!(segments.visible[0].1.dimensions(), 0);
    let index = Index::new(LexicalOnlyProvider, segments);
    let mut floors = Thresholds::new();
    floors.with_recall(5, 0.9).with_mrr(0.75);
    let report = run_eval(&index, &ctx, &dataset(Some(floors))).unwrap();
    print_report(&report);
    assert!(report.passed, "{report:?}");
}

/// The dataset's own floors with the default model, over a `Vectors` segment
/// the store built with the real embedder.
#[test]
#[ignore = "embeds the corpus with the default model; run locally in release, numbers in the PR"]
fn the_retrieval_eval_passes_its_floors_with_the_default_model() {
    use crate::config::Config;
    use crate::index::animist::LazyAnimistProvider;

    let scratch = Scratch::new();
    let store = scratch.store();
    let files = crate::package::pack_files(&workspace("evals/corpus")).unwrap();
    store
        .install_global("argosy-docs", pinned(""), files)
        .unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let bundle = &snapshot.bundles[0];
    let ctx = ProjectContext::open(workspace("evals/corpus"), []).unwrap();
    let chunk_config = chunk::ChunkConfig::default();
    let inputs = passages_of(ctx.local(), &NAMESPACES, chunk_config).unwrap();

    let config = Config::default();
    let cache = std::env::var_os("ARGOSY_EMBED_CACHE_DIR")
        .is_none()
        .then(|| config.embed_cache_dir())
        .flatten();
    let provider = LazyAnimistProvider::from_config(&config, cache).unwrap();
    let spec = IndexSpec {
        identity: provider.spec().identity(),
        mode: IndexMode::Vectors,
        chunker: chunk_config.identity(),
    };
    let segment = store
        .ensure_index(
            "p",
            bundle,
            &spec,
            32,
            |_| Ok(inputs.clone()),
            &[],
            |texts: &[&str]| {
                let texts: Vec<String> = texts.iter().map(|text| text.to_string()).collect();
                provider
                    .embed(&texts)
                    .map_err(|error| StoreError::InvalidIndex {
                        reason: error.to_string(),
                    })
            },
            |_| {},
        )
        .unwrap();
    let pack = store
        .snapshot("p")
        .unwrap()
        .bundles
        .into_iter()
        .next()
        .expect("the installed bundle")
        .pack;
    let segments = Segments {
        model_id: provider.model_id().to_string(),
        visible: vec![("argosy-docs".to_string(), segment)],
        packs: vec![pack],
    };
    let index = Index::new(provider, segments);
    let report = run_eval(&index, &ctx, &dataset(None)).unwrap();
    print_report(&report);
    assert!(report.passed, "{report:?}");
}

// --- The speed gate ---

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

/// A synthetic local bundle of `count` passages, each a file of its own.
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

fn bench_spec() -> IndexSpec {
    IndexSpec {
        identity: ModelIdentity::simple(BENCH_MODEL),
        mode: IndexMode::Vectors,
        chunker: chunk::ChunkConfig::default().identity(),
    }
}

fn bench_embedder() -> MockEmbedder {
    MockEmbedder::with_model_id(BENCH_MODEL).with_dimension(384)
}

/// The process [`fresh_process_open_and_search_is_no_slower_than_sqlite`]
/// starts; prints the microseconds its role took, and for the store roles
/// what checking the segment's digest costs on top. Does nothing on its own.
#[test]
#[ignore = "helper process for fresh_process_open_and_search_is_no_slower_than_sqlite"]
fn bench_child() {
    let (Ok(root), Ok(role), Ok(bundle), Ok(index)) = (
        env::var("ARGOSY_BENCH_ROOT"),
        env::var("ARGOSY_BENCH_ROLE"),
        env::var("ARGOSY_BENCH_BUNDLE"),
        env::var("ARGOSY_BENCH_INDEX"),
    ) else {
        return;
    };
    let root = Path::new(&root);
    let started = Instant::now();
    let embedder = bench_embedder();
    let query = || Query::unscoped(BENCH_QUERY, 10);
    let (elapsed, verifying) = match role.as_str() {
        "sqlite" => {
            let ctx = ProjectContext::open(Path::new(&bundle), []).unwrap();
            let index = Index::new(
                bench_embedder(),
                SqliteVecStore::open(root.join("index.db")).unwrap(),
            );
            assert_eq!(index.search(&ctx, &query()).unwrap().len(), 10);
            (started.elapsed().as_micros(), 0)
        }
        role @ ("store" | "filtered") => {
            let store = Store::open(root.join("store")).unwrap();
            let snapshot = store.snapshot("p").unwrap();
            let spec = bench_spec();
            let mut segments = Segments {
                model_id: BENCH_MODEL.to_string(),
                visible: Vec::new(),
                packs: Vec::new(),
            };
            for bundle in &snapshot.bundles {
                let segment = store.load_index("p", bundle, &spec).unwrap().unwrap();
                segments
                    .visible
                    .push((bundle.name.clone().unwrap_or_default(), segment));
            }
            for bundle in snapshot.bundles {
                segments.packs.push(bundle.pack);
            }
            let filter = if role == "filtered" {
                Filter {
                    namespaces: Some(vec![Namespace::Document]),
                    ..Filter::default()
                }
            } else {
                Filter::default()
            };
            let vector = embedder
                .embed_query(&[BENCH_QUERY.to_string()])
                .unwrap()
                .remove(0);
            // `hybrid_fetch_k(10)`, the depth `Index::search` fetches per leg.
            let fetch = 40;
            let vectors = segments.search(&vector, fetch, &filter).unwrap();
            let lexical = segments
                .lexical_search(BENCH_QUERY, fetch, &filter)
                .unwrap();
            let hits = rrf_fuse(&[vectors, lexical], 10);
            assert_eq!(hits.len(), 10);
            if role == "filtered" {
                assert!(
                    hits.iter()
                        .all(|hit| hit.concept.namespace == Namespace::Document)
                );
            }
            let elapsed = started.elapsed().as_micros();
            // Checking the segment's digest against its body, which SQLite's
            // open does not do: the gate judges the rest.
            let verifying = Instant::now();
            let bytes = fs::read(index).unwrap();
            Digest::of(&bytes[44..]);
            (elapsed, verifying.elapsed().as_micros())
        }
        other => panic!("unknown role {other}"),
    };
    println!("bench {role} {elapsed} {verifying}");
}

/// Fresh processes: SQLite's open plus one search, against the store's
/// snapshot, segment loads, both legs and fusion. Checking a segment's digest
/// against its body is the one thing SQLite's open does not do, so it is
/// measured beside the rest and left out of the bound: the store's median
/// without it must be at most 1.5× SQLite's at 1,000 and 5,000 passages, and
/// one filtered search at 5,000 must work (SQLite's vec0 caps `k` at 4,096 on
/// the full ranking a filter needs). Prints the medians.
#[test]
#[ignore = "a timing gate; run locally in release"]
fn fresh_process_open_and_search_is_no_slower_than_sqlite() {
    use std::process::Command;

    let scratch = Scratch::new();
    let run = |root: &Path, role: &str, bundle: &Path, index: &Path| -> (u128, u128) {
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::search::bench_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ARGOSY_BENCH_ROOT", root)
            .env("ARGOSY_BENCH_ROLE", role)
            .env("ARGOSY_BENCH_BUNDLE", bundle)
            .env("ARGOSY_BENCH_INDEX", index)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{role}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut numbers = stdout
            .lines()
            .find_map(|line| line.strip_prefix(&format!("bench {role} ")))
            .unwrap_or_else(|| panic!("no timing in {stdout}"))
            .split_whitespace()
            .map(|number| number.parse::<u128>().unwrap());
        (numbers.next().unwrap(), numbers.next().unwrap_or_default())
    };
    let median = |mut samples: Vec<u128>| -> u128 {
        samples.sort();
        samples[samples.len() / 2]
    };

    let mut results = Vec::new();
    for count in [1_000, 5_000] {
        let root = scratch.0.join(format!("bench-{count}"));
        fs::create_dir_all(&root).unwrap();
        let bundle_dir = bench_bundle(count);
        let ctx = ProjectContext::open(bundle_dir.path(), []).unwrap();
        let mut sqlite = Index::new(
            bench_embedder(),
            SqliteVecStore::open(root.join("index.db")).unwrap(),
        );
        assert_eq!(sqlite.reconcile(&ctx).unwrap().passages, count);

        let store = Store::open(root.join("store")).unwrap();
        let files = crate::package::pack_files(bundle_dir.path()).unwrap();
        store.install_global("bench", pinned(""), files).unwrap();
        let snapshot = store.snapshot("p").unwrap();
        let bundle = &snapshot.bundles[0];
        let embedder = bench_embedder();
        let inputs = passages_of(ctx.local(), &NAMESPACES, chunk::ChunkConfig::default()).unwrap();
        assert_eq!(inputs.len(), count);
        let segment = store
            .ensure_index(
                "p",
                bundle,
                &bench_spec(),
                64,
                |_| -> Result<Vec<PassageInput>> { Ok(inputs.clone()) },
                &[],
                |texts: &[&str]| -> Result<Vec<Vec<f32>>> {
                    let texts: Vec<String> = texts.iter().map(|text| text.to_string()).collect();
                    Ok(embedder.embed(&texts).unwrap())
                },
                |_| {},
            )
            .unwrap();
        assert_eq!(segment.passages().len(), count);
        let index = files_in(&store.shared().join("index"), "idx")[0].clone();

        let (mut sqlite, mut store, mut verifying) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..7 {
            let (elapsed, _) = run(&root, "sqlite", bundle_dir.path(), &index);
            sqlite.push(elapsed);
            let (elapsed, check) = run(&root, "store", bundle_dir.path(), &index);
            store.push(elapsed);
            verifying.push(check);
        }
        let (sqlite, store, verifying) = (median(sqlite), median(store), median(verifying));
        eprintln!(
            "{count} passages: sqlite {sqlite} µs, store {store} µs of which checking the \
             segment's digest {verifying} µs"
        );
        if count == 5_000 {
            let (filtered, check) = run(&root, "filtered", bundle_dir.path(), &index);
            eprintln!(
                "5,000 passages, filtered: store {filtered} µs ({check} µs of it the digest)"
            );
        }
        results.push((count, sqlite, store, verifying));
    }
    for (count, sqlite, store, verifying) in results {
        assert!(
            store - verifying <= sqlite * 3 / 2,
            "{count} passages: the store took {} µs against SQLite's {sqlite} µs, besides \
             {verifying} µs checking the digest",
            store - verifying
        );
    }
}
