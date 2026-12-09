//! The two retrieval legs over loaded segments, reproducing SQLite's
//! rankings: the vector leg is a dot product (vec0 reports squared L2, which
//! over unit vectors is `2 − 2·cosine`), and the lexical leg is FTS5's BM25
//! over the segments' postings, with `N` and the token total summed over
//! every distinct pack passed in, whatever the filter. Filters apply before
//! the top `k` are taken, and ties break by argosy name, path and ordinal, so
//! a ranking never depends on segment order.
//!
//! [`rrf_fuse`](crate::index::rrf_fuse) fuses the legs as before.

use std::borrow::Cow;
use std::collections::HashSet;

use crate::bundle::Namespace;
use crate::index::Filter;

use super::error::{Result, StoreError};
use super::index::{ConceptFields, IndexSegment, Lexical};
use super::unicode61;

/// One bundle's segment under the name a project knows it by (its manifest
/// name).
#[derive(Clone, Copy)]
pub struct Visible<'a> {
    /// The bundle's manifest name.
    pub argosy: &'a str,
    /// Its loaded index segment.
    pub segment: &'a IndexSegment,
}

/// A ranked passage of one leg: which visible bundle, which passage; higher
/// is better. The vector leg scores a cosine; the lexical leg scores BM25,
/// positive, as SQLite's store reports it after negating FTS5's value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    /// The index into the `visible` slice the leg was given.
    pub bundle: usize,
    /// The passage, as an index into [`IndexSegment::passages`].
    pub passage: usize,
    /// The leg's score, as `f32`.
    pub score: f32,
}

/// The `k` passages of every visible segment nearest to `query` under
/// `filter`, best first. A lexical-only segment takes no part; a segment of
/// another width is an error.
pub fn vector_leg(
    query: &[f32],
    visible: &[Visible<'_>],
    k: usize,
    filter: &Filter,
) -> Result<Vec<Hit>> {
    if k == 0 || query.is_empty() {
        return Ok(Vec::new());
    }
    let mut ranked = Vec::new();
    for (bundle, visible) in visible.iter().enumerate() {
        let segment = visible.segment;
        if segment.dimensions() == 0 {
            continue;
        }
        if usize::try_from(segment.dimensions()).ok() != Some(query.len()) {
            return Err(StoreError::InvalidIndex {
                reason: format!(
                    "query vector of dimension {} does not match the {} dimensions of `{}`'s segment",
                    query.len(),
                    segment.dimensions(),
                    visible.argosy
                ),
            });
        }
        for row in allowed_rows(segment, visible.argosy, filter) {
            let mut score = 0.0f32;
            for (x, y) in segment.vector(row).iter().zip(query) {
                score += x * y;
            }
            ranked.push(Ranked {
                score: f64::from(score),
                hit: Hit {
                    bundle,
                    passage: row,
                    score,
                },
            });
        }
    }
    Ok(finish(ranked, visible, k))
}

/// BM25's `k1`, FTS5's value.
const K1: f64 = 1.2;
/// BM25's `b`, FTS5's value.
const B: f64 = 0.75;
/// The floor FTS5 puts under a negative IDF.
const IDF_FLOOR: f64 = 1e-6;
/// The most terms OR-ed into one FTS5 MATCH; past this a query costs more to
/// plan than it can ever return.
const MAX_FTS_TERMS: usize = 32;

/// The `k` passages that `query` matches best under `filter`, scored with
/// FTS5's BM25 over every visible segment: each maximal alphanumeric run of
/// the query is one quoted term (the first 32), the rows' IDF and average
/// length come from every distinct pack whatever the filter, and the score
/// is positive, as SQLite's store reports it (FTS5 returns it negated).
pub fn lexical_leg(query: &str, visible: &[Visible<'_>], k: usize, filter: &Filter) -> Vec<Hit> {
    if k == 0 {
        return Vec::new();
    }
    let phrases = query_phrases(query);
    if phrases.is_empty() {
        return Vec::new();
    }
    let distinct = distinct_segments(visible);
    let rows: u64 = distinct
        .iter()
        .map(|segment| u64::try_from(segment.passages().len()).unwrap_or(u64::MAX))
        .sum();
    if rows == 0 {
        return Vec::new();
    }
    let tokens: u64 = distinct
        .iter()
        .map(|segment| segment.lexical().total_tokens())
        .sum();
    let avgdl = tokens as f64 / rows as f64;
    let idf: Vec<f64> = phrases
        .iter()
        .map(|phrase| {
            let hits: u64 = distinct
                .iter()
                .map(|segment| {
                    u64::try_from(phrase_postings(segment.lexical(), phrase).len())
                        .unwrap_or(u64::MAX)
                })
                .sum();
            let mut idf = (((rows - hits) as f64 + 0.5) / (hits as f64 + 0.5)).ln();
            if idf <= 0.0 {
                idf = IDF_FLOOR;
            }
            idf
        })
        .collect();

    let mut ranked = Vec::new();
    for (bundle, visible) in visible.iter().enumerate() {
        let lexical = visible.segment.lexical();
        let postings: Vec<Cow<'_, [[u32; 2]]>> = phrases
            .iter()
            .map(|phrase| phrase_postings(lexical, phrase))
            .collect();
        for row in allowed_rows(visible.segment, visible.argosy, filter) {
            let row = u32::try_from(row).expect("a segment holds fewer than 2^32 passages");
            let length = f64::from(lexical.doc_len(row as usize));
            let (mut score, mut matched) = (0.0f64, false);
            for (index, list) in postings.iter().enumerate() {
                let Some(tf) = tf_in(list, row) else {
                    continue;
                };
                matched = true;
                let tf = f64::from(tf);
                score +=
                    idf[index] * ((tf * (K1 + 1.0)) / (tf + K1 * (1.0 - B + B * length / avgdl)));
            }
            if matched {
                ranked.push(Ranked {
                    score,
                    hit: Hit {
                        bundle,
                        passage: row as usize,
                        score: score as f32,
                    },
                });
            }
        }
    }
    finish(ranked, visible, k)
}

/// Every visible segment once, in first-seen order.
fn distinct_segments<'a>(visible: &[Visible<'a>]) -> Vec<&'a IndexSegment> {
    let mut seen = HashSet::new();
    visible
        .iter()
        .map(|visible| visible.segment)
        .filter(|segment| seen.insert(segment.pack()))
        .collect()
}

/// The `(row, instances)` postings of `phrase` in `lexical`: borrowed for
/// the one-token phrases every query term is in practice.
fn phrase_postings<'a>(lexical: &'a Lexical, phrase: &[String]) -> Cow<'a, [[u32; 2]]> {
    match phrase {
        [term] => Cow::Borrowed(lexical.tf(term).unwrap_or(&[])),
        _ => Cow::Owned(lexical.phrase_postings(phrase)),
    }
}

/// The frequency of a term in `row`, from its postings, or `None` when the
/// row lacks the term.
fn tf_in(postings: &[[u32; 2]], row: u32) -> Option<u32> {
    postings
        .binary_search_by_key(&row, |[found, _]| *found)
        .ok()
        .map(|at| postings[at][1])
}

/// The rows of `segment` that pass `filter`, in order.
fn allowed_rows(segment: &IndexSegment, argosy: &str, filter: &Filter) -> Vec<usize> {
    (0..segment.passages().len())
        .filter(|row| {
            let passage = &segment.passages()[*row];
            segment
                .fields(&passage.path)
                .is_some_and(|fields| matches(filter, argosy, &passage.path, fields))
        })
        .collect()
}

/// `push_filter_sql`'s semantics: an unset field constrains nothing, and an
/// empty allow-list matches nothing.
fn matches(filter: &Filter, argosy: &str, path: &str, fields: &ConceptFields) -> bool {
    let namespace = Namespace::from_dir_name(path.split('/').next().unwrap_or_default());
    if let Some(namespaces) = &filter.namespaces
        && !namespaces.contains(&namespace)
    {
        return false;
    }
    if let Some(argosies) = &filter.argosies
        && !argosies.iter().any(|name| name == argosy)
    {
        return false;
    }
    if let Some(types) = &filter.concept_types
        && !types
            .iter()
            .any(|wanted| fields.concept_type.as_deref() == Some(wanted.as_str()))
    {
        return false;
    }
    if let Some(tags) = &filter.tags
        && !tags.iter().any(|wanted| fields.tags.contains(wanted))
    {
        return false;
    }
    if let Some(language) = &filter.language
        && fields.language.as_deref() != Some(language.as_str())
    {
        return false;
    }
    if let Some(category) = &filter.category
        && fields.category.as_deref() != Some(category.as_str())
    {
        return false;
    }
    true
}

/// `fts_match_expr`'s terms, each as the tokens FTS5 makes of it: every
/// maximal alphanumeric run of `text`, the first 32, duplicates kept; a term
/// that tokenizes to nothing matches nothing and is dropped.
fn query_phrases(text: &str) -> Vec<Vec<String>> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .take(MAX_FTS_TERMS)
        .map(|term| {
            let mut tokens = Vec::new();
            unicode61::tokenize(term, &mut tokens);
            tokens
        })
        .filter(|tokens| !tokens.is_empty())
        .collect()
}

/// A hit with the width it was ranked at: FTS5 sorts on the `f64` and only
/// then narrows to `f32`.
struct Ranked {
    score: f64,
    hit: Hit,
}

/// Sorts by score, breaking ties by argosy name, path and ordinal, and keeps
/// the first `k`.
fn finish(mut ranked: Vec<Ranked>, visible: &[Visible<'_>], k: usize) -> Vec<Hit> {
    let key = |ranked: &Ranked| {
        let passage = &visible[ranked.hit.bundle].segment.passages()[ranked.hit.passage];
        (
            visible[ranked.hit.bundle].argosy,
            passage.path.as_str(),
            passage.ordinal,
        )
    };
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| key(a).cmp(&key(b)))
    });
    ranked.truncate(k);
    ranked.into_iter().map(|ranked| ranked.hit).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use tempfile::TempDir;

    use super::super::index::{IndexMode, IndexSpec, ModelIdentity, PassageInput};
    use super::super::{Digest, Pack, PackFile};
    use super::*;

    type Doc = (&'static str, String, ConceptFields, Vec<f32>);

    fn fields(tags: &[&str], language: Option<&str>) -> ConceptFields {
        ConceptFields {
            concept_type: Some("Note".to_string()),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            language: language.map(str::to_string),
            ..ConceptFields::default()
        }
    }

    fn doc(path: &'static str, text: &str, tags: &[&str], vector: Vec<f32>) -> Doc {
        (path, text.to_string(), fields(tags, None), vector)
    }

    /// One passage per document, laid out as SQLite's `units` rows would be.
    fn segment(dir: &Path, name: &str, lexical_only: bool, docs: Vec<Doc>) -> IndexSegment {
        let files: Vec<PackFile> = docs
            .iter()
            .map(|(path, text, _, _)| PackFile {
                path: (*path).to_string(),
                bytes: text.as_bytes().to_vec(),
                executable: false,
            })
            .collect();
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let id = Pack::write(&dir, files).unwrap();
        let pack = Pack::open(&dir, id).unwrap();
        let inputs: Vec<PassageInput> = docs
            .iter()
            .map(|(path, text, fields, _)| PassageInput {
                path: (*path).to_string(),
                ordinal: 0,
                start: 0,
                end: text.len() as u64,
                start_line: 1,
                end_line: 1,
                heading_path: String::new(),
                embed_text: text.clone(),
                fields: fields.clone(),
            })
            .collect();
        let known: HashMap<Digest, Vec<f32>> = docs
            .iter()
            .map(|(_, text, _, vector)| (Digest::of(text.as_bytes()), vector.clone()))
            .collect();
        let spec = IndexSpec {
            identity: ModelIdentity::simple("m"),
            mode: if lexical_only {
                IndexMode::LexicalOnly
            } else {
                IndexMode::Vectors
            },
            chunker: "test@1".to_string(),
        };
        let width = if lexical_only {
            0
        } else {
            docs[0].3.len() as u32
        };
        IndexSegment::assemble(&pack, &spec, width, inputs, &known).unwrap()
    }

    fn list<'a>(segments: &'a [IndexSegment]) -> Vec<Visible<'a>> {
        ["a", "b", "c", "d"]
            .iter()
            .zip(segments)
            .map(|(name, segment)| Visible {
                argosy: name,
                segment,
            })
            .collect()
    }

    fn ids(hits: &[Hit], visible: &[Visible<'_>]) -> Vec<(usize, String)> {
        hits.iter()
            .map(|hit| {
                (
                    hit.bundle,
                    visible[hit.bundle].segment.passages()[hit.passage]
                        .path
                        .clone(),
                )
            })
            .collect()
    }

    /// `a`: "the quick brown fox", "the lazy dog", "park bench"; `b` is
    /// lexical-only; `c`: a single document with a private-use term.
    struct Corpus {
        _dir: TempDir,
        segments: Vec<IndexSegment>,
    }

    fn corpus() -> Corpus {
        let dir = TempDir::new().unwrap();
        let segments = vec![
            segment(
                dir.path(),
                "one",
                false,
                vec![
                    doc(
                        "document/fox.md",
                        "the quick brown fox",
                        &["animal"],
                        vec![1.0, 0.0],
                    ),
                    doc(
                        "document/dog.md",
                        "the lazy dog",
                        &["animal", "yellow"],
                        vec![0.0, 1.0],
                    ),
                    doc("memory/park.md", "park bench", &["place"], vec![0.5, 0.5]),
                ],
            ),
            segment(
                dir.path(),
                "two",
                true,
                vec![doc("skill/deploy.md", "fox deploy", &["skill"], Vec::new())],
            ),
            segment(
                dir.path(),
                "three",
                false,
                vec![doc(
                    "document/private.md",
                    "a\u{E000}b secret",
                    &[],
                    vec![0.0, 0.0, 1.0],
                )],
            ),
        ];
        Corpus {
            _dir: dir,
            segments,
        }
    }

    #[test]
    fn the_vector_leg_ranks_by_dot_product_and_breaks_ties_deterministically() {
        let corpus = corpus();
        let visible = list(&corpus.segments[..1]);
        let hits = vector_leg(&[1.0, 0.0], &visible, 10, &Filter::default()).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.score).collect::<Vec<_>>(),
            [1.0, 0.5, 0.0]
        );
        assert_eq!(
            ids(&hits, &visible),
            [
                (0, "document/fox.md".to_string()),
                (0, "memory/park.md".to_string()),
                (0, "document/dog.md".to_string()),
            ]
        );
        // k truncates after ranking.
        assert_eq!(
            vector_leg(&[1.0, 0.0], &visible, 1, &Filter::default())
                .unwrap()
                .len(),
            1
        );
        assert!(
            vector_leg(&[1.0, 0.0], &visible, 0, &Filter::default())
                .unwrap()
                .is_empty()
        );
        assert!(
            vector_leg(&[], &visible, 5, &Filter::default())
                .unwrap()
                .is_empty()
        );

        // A lexical-only segment takes no part, and another width is refused.
        let visible = list(&corpus.segments[..2]);
        assert_eq!(
            vector_leg(&[1.0, 0.0], &visible, 10, &Filter::default())
                .unwrap()
                .len(),
            3
        );
        let visible = list(&corpus.segments);
        let error = vector_leg(&[1.0, 0.0], &visible, 10, &Filter::default()).unwrap_err();
        assert!(
            matches!(&error, StoreError::InvalidIndex { reason } if reason.contains("`c`")),
            "{error}"
        );
        let wide = list(&corpus.segments[2..]);
        assert_eq!(
            vector_leg(&[0.0, 0.0, 1.0], &wide, 10, &Filter::default())
                .unwrap()
                .len(),
            1
        );

        // Ties: argosy name, then path, then ordinal.
        let dir = TempDir::new().unwrap();
        let same = || {
            vec![
                doc("document/b.md", "same", &[], vec![1.0, 1.0]),
                doc("document/a.md", "same", &[], vec![1.0, 1.0]),
            ]
        };
        let segments = [
            segment(dir.path(), "z", false, same()),
            segment(dir.path(), "y", false, same()),
        ];
        let visible = vec![
            Visible {
                argosy: "z",
                segment: &segments[0],
            },
            Visible {
                argosy: "y",
                segment: &segments[1],
            },
        ];
        let hits = vector_leg(&[1.0, 1.0], &visible, 10, &Filter::default()).unwrap();
        assert_eq!(
            ids(&hits, &visible),
            [
                (1, "document/a.md".to_string()),
                (1, "document/b.md".to_string()),
                (0, "document/a.md".to_string()),
                (0, "document/b.md".to_string()),
            ]
        );
    }

    #[test]
    fn the_lexical_leg_scores_fts5s_bm25_by_hand() {
        let dir = TempDir::new().unwrap();
        let segments = vec![segment(
            dir.path(),
            "one",
            false,
            vec![
                doc("a.md", "the quick brown fox", &[], vec![1.0]),
                doc("b.md", "the lazy dog", &[], vec![1.0]),
                doc("c.md", "park bench", &[], vec![1.0]),
            ],
        )];
        let visible = list(&segments);
        // Three rows of 5, 4 and 3 tokens (the concept id is indexed beside
        // the passage): avgdl is 4, and a term in one row has IDF ln(5/3),
        // which for a row of average length is the whole score.
        let hits = lexical_leg("dog", &visible, 10, &Filter::default());
        assert_eq!(ids(&hits, &visible), [(0, "b.md".to_string())]);
        assert!((hits[0].score - (5.0f64 / 3.0).ln() as f32).abs() < 1e-6);

        // Two rows only: every IDF floors at 1e-6, and a shorter row still
        // wins: 2.2e-6 / (1 + 1.2·(0.25 + 0.75·D/4.5)).
        let segments = vec![segment(
            dir.path(),
            "two",
            false,
            vec![
                doc("a.md", "the quick brown fox", &[], vec![1.0]),
                doc("b.md", "the lazy dog", &[], vec![1.0]),
            ],
        )];
        let visible = list(&segments);
        let hits = lexical_leg("dog", &visible, 10, &Filter::default());
        assert_eq!(ids(&hits, &visible), [(0, "b.md".to_string())]);
        assert!((hits[0].score - 1.047_619e-6).abs() < 1e-12);
        let hits = lexical_leg("the", &visible, 10, &Filter::default());
        assert_eq!(
            ids(&hits, &visible),
            [(0, "b.md".to_string()), (0, "a.md".to_string())]
        );
        assert!(
            (hits[0].score - 1.047_619e-6).abs() < 1e-12,
            "{}",
            hits[0].score
        );
        assert!(
            (hits[1].score - 0.956_522e-6).abs() < 1e-12,
            "{}",
            hits[1].score
        );
    }

    #[test]
    fn the_lexical_leg_reads_queries_like_fts_match_expr() {
        let corpus = corpus();
        let visible = list(&corpus.segments);
        // Case, accents and punctuation fold away; the concept id and a
        // private-use run are terms; OR-ed terms widen the result.
        let hits = lexical_leg("Fox!", &visible, 10, &Filter::default());
        assert_eq!(
            ids(&hits, &visible),
            [
                (0, "document/fox.md".to_string()),
                (1, "skill/deploy.md".to_string())
            ],
            "twice in the row (passage and concept id) outranks the shorter row"
        );
        let hits = lexical_leg("a\u{E000}b secret", &visible, 10, &Filter::default());
        assert_eq!(
            ids(&hits, &visible),
            [(2, "document/private.md".to_string())]
        );
        // Two terms in one row: their scores add.
        let hits = lexical_leg("fox deploy", &visible, 10, &Filter::default());
        assert_eq!(ids(&hits, &visible)[0], (1, "skill/deploy.md".to_string()));
        let one = lexical_leg("deploy", &visible, 10, &Filter::default());
        assert!(
            hits[0].score > one[0].score,
            "{:?} vs {:?}",
            hits[0].score,
            one[0].score
        );

        // No indexable term: nothing matches, as the vector leg owns the query.
        for query in ["", "!!! ---", "\u{5B0}", "\"\""] {
            assert!(
                lexical_leg(query, &visible, 10, &Filter::default()).is_empty(),
                "{query:?}"
            );
        }
        assert!(lexical_leg("fox", &visible, 0, &Filter::default()).is_empty());
    }

    #[test]
    fn a_quoted_term_that_splits_into_tokens_is_a_phrase() {
        let dir = TempDir::new().unwrap();
        let segments = vec![segment(
            dir.path(),
            "one",
            false,
            vec![
                // U+05B0 counts as alphanumeric for Rust but separates for unicode61.
                doc("a.md", "x\u{5B0}y z", &[], vec![1.0]),
                doc("b.md", "x y", &[], vec![1.0]),
                doc("c.md", "y x", &[], vec![1.0]),
                doc("d.md", "x w y", &[], vec![1.0]),
            ],
        )];
        let visible = list(&segments);
        let hits = lexical_leg("x\u{5B0}y", &visible, 10, &Filter::default());
        let mut found = ids(&hits, &visible);
        found.sort();
        assert_eq!(
            found,
            [(0, "a.md".to_string()), (0, "b.md".to_string())],
            "adjacent tokens only, wherever they sit"
        );
        // The shorter row scores higher, as with any term.
        assert_eq!(ids(&hits, &visible)[0], (0, "b.md".to_string()));
        // A term that splits and folds away entirely matches nothing.
        assert!(lexical_leg("\u{5B0}", &visible, 10, &Filter::default()).is_empty());
    }

    #[test]
    fn filters_apply_before_the_top_k() {
        let dir = TempDir::new().unwrap();
        let docs: Vec<Doc> = (0..10)
            .map(|i| {
                doc(
                    format!("document/d{i}.md").leak(),
                    "dup dup",
                    &["same"],
                    vec![1.0, 0.0],
                )
            })
            .chain([doc(
                "memory/other.md",
                "dup dup",
                &["other"],
                vec![0.0, 1.0],
            )])
            .collect();
        let segments = vec![segment(dir.path(), "one", false, docs)];
        let visible = list(&segments);
        let tags = |tag: &str| Filter {
            tags: Some(vec![tag.to_string()]),
            ..Filter::default()
        };
        for k in [1usize, 3, 5, 10] {
            let hits = lexical_leg("dup", &visible, k, &tags("other"));
            assert_eq!(ids(&hits, &visible), [(0, "memory/other.md".to_string())]);
            let hits = vector_leg(&[1.0, 0.0], &visible, k, &tags("other")).unwrap();
            assert_eq!(ids(&hits, &visible), [(0, "memory/other.md".to_string())]);
            assert!(
                ids(
                    &lexical_leg("dup", &visible, k, &Filter::default()),
                    &visible
                )
                .iter()
                .all(|(_, path)| path.ends_with("d.md") || path.starts_with("document/d"))
            );
        }
        // Every filter, and every empty list.
        let corpus = corpus();
        let visible = list(&corpus.segments);
        let vectors = list(&corpus.segments[..2]);
        let namespaces = |names: Vec<Namespace>| Filter {
            namespaces: Some(names),
            ..Filter::default()
        };
        let hits = lexical_leg("fox", &visible, 10, &namespaces(vec![Namespace::Skill]));
        assert_eq!(ids(&hits, &visible), [(1, "skill/deploy.md".to_string())]);
        let hits = lexical_leg(
            "fox",
            &visible,
            10,
            &Filter {
                argosies: Some(vec!["a".to_string()]),
                ..Filter::default()
            },
        );
        assert_eq!(ids(&hits, &visible), [(0, "document/fox.md".to_string())]);
        let hits = lexical_leg(
            "secret",
            &visible,
            10,
            &Filter {
                concept_types: Some(vec!["Note".to_string()]),
                ..Filter::default()
            },
        );
        assert_eq!(
            ids(&hits, &visible),
            [(2, "document/private.md".to_string())]
        );
        let hits = lexical_leg(
            "fox",
            &visible,
            10,
            &Filter {
                tags: Some(vec!["yellow".to_string()]),
                ..Filter::default()
            },
        );
        assert!(hits.is_empty(), "the dog has the tag but not the term");
        let hits = lexical_leg(
            "dog",
            &visible,
            10,
            &Filter {
                tags: Some(vec!["yellow".to_string()]),
                ..Filter::default()
            },
        );
        assert_eq!(ids(&hits, &visible), [(0, "document/dog.md".to_string())]);
        let hits = vector_leg(
            &[1.0, 0.0],
            &vectors,
            10,
            &Filter {
                language: Some("rust".to_string()),
                ..Filter::default()
            },
        )
        .unwrap();
        assert!(hits.is_empty());
        for empty in [
            Filter {
                namespaces: Some(Vec::new()),
                ..Filter::default()
            },
            Filter {
                argosies: Some(Vec::new()),
                ..Filter::default()
            },
            Filter {
                concept_types: Some(Vec::new()),
                ..Filter::default()
            },
            Filter {
                tags: Some(Vec::new()),
                ..Filter::default()
            },
        ] {
            assert!(lexical_leg("fox", &visible, 10, &empty).is_empty());
            assert!(
                vector_leg(&[1.0, 0.0], &vectors, 10, &empty)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn totals_come_from_every_segment_whatever_the_filter() {
        let corpus = corpus();
        let visible = list(&corpus.segments);
        let unfiltered = lexical_leg("fox", &visible, 10, &Filter::default());
        let filtered = lexical_leg(
            "fox",
            &visible,
            10,
            &Filter {
                argosies: Some(vec!["a".to_string()]),
                ..Filter::default()
            },
        );
        assert_eq!(
            ids(&filtered, &visible),
            [(0, "document/fox.md".to_string())]
        );
        let fox = unfiltered
            .iter()
            .find(|hit| hit.passage == 0 && hit.bundle == 0)
            .unwrap();
        assert_eq!(filtered[0].score, fox.score, "{unfiltered:?}");

        // A pack listed twice is one table's worth of rows: the score is the
        // single listing's, while each listing has its own hit.
        let twice = vec![visible[0], visible[0], visible[1], visible[2]];
        let hits = lexical_leg("fox", &twice, 10, &Filter::default());
        assert_eq!(hits.len(), 3, "each listing has its own hit");
        let foxes: Vec<f32> = hits
            .iter()
            .filter(|hit| hit.bundle < 2)
            .map(|hit| hit.score)
            .collect();
        assert_eq!(foxes, [fox.score, fox.score]);
    }

    #[test]
    fn a_long_query_keeps_the_first_32_terms() {
        let dir = TempDir::new().unwrap();
        let segments = vec![segment(
            dir.path(),
            "one",
            false,
            vec![
                doc("a.md", "t32", &[], vec![1.0]),
                doc("b.md", "t33", &[], vec![1.0]),
            ],
        )];
        let visible = list(&segments);
        let terms = |count: usize| {
            (1..=count)
                .map(|i| format!("t{i}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let hits = lexical_leg(&terms(32), &visible, 10, &Filter::default());
        assert_eq!(
            ids(&hits, &visible),
            [(0, "a.md".to_string())],
            "the 32nd term counts"
        );
        let hits = lexical_leg(&terms(33), &visible, 10, &Filter::default());
        assert_eq!(
            ids(&hits, &visible),
            [(0, "a.md".to_string())],
            "the 33rd term is the one left out"
        );
        let hits = lexical_leg(
            &format!("{} t33", terms(31)),
            &visible,
            10,
            &Filter::default(),
        );
        assert_eq!(
            ids(&hits, &visible),
            [(0, "b.md".to_string())],
            "as the 32nd it counts"
        );
        // Duplicates are kept, and score twice.
        let hits = lexical_leg("t32 t32", &visible, 10, &Filter::default());
        assert_eq!(ids(&hits, &visible), [(0, "a.md".to_string())]);
        let once = lexical_leg("t32", &visible, 10, &Filter::default());
        assert!((hits[0].score - 2.0 * once[0].score).abs() < 1e-6);
    }
}
