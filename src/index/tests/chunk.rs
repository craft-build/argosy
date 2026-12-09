//! The heading chunker: structure, breadcrumbs, line ranges, and the
//! short-concept fast path.

use super::*;
use crate::index::chunk::{CHUNKER_VERSION, Chunk, ChunkConfig, chunk_concept, estimate_tokens};

fn concept(body: &str, description: Option<&str>) -> Concept {
    let frontmatter = match description {
        Some(d) => format!("---\ntype: Note\ndescription: {d}\n---\n"),
        None => "---\ntype: Note\n---\n".to_string(),
    };
    format!("{frontmatter}{body}").parse().unwrap()
}

/// A body long enough to force heading chunking under the test budget.
fn long_body() -> String {
    let filler = "word ".repeat(40);
    format!(
        "# Architecture\n\n\
         The service handles billing.\n\n\
         ## Ingestion\n\n\
         {filler}\n\n\
         ### Retries\n\n\
         {filler}\n\n\
         ## Storage\n\n\
         {filler}\n"
    )
}

#[test]
fn short_concepts_stay_one_chunk_with_title_prefix() {
    let c = concept("# Deploy\n\nDeploy steps.\n", Some("Deploy the service."));
    let chunks = chunk_concept(&c, "deploy", ChunkConfig::default());
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].ordinal, 0);
    assert_eq!(chunks[0].heading_path, "");
    assert_eq!((chunks[0].start_line, chunks[0].end_line), (1, 3));
    assert!(chunks[0].text.starts_with("Concept: Deploy"));
    assert!(chunks[0].text.contains("Description: Deploy the service."));
    assert!(chunks[0].text.contains("Deploy steps."));
}

#[test]
fn long_concepts_split_by_heading_with_breadcrumbs_and_line_ranges() {
    let body = long_body();
    let c = concept(&body, None);
    let chunks = chunk_concept(&c, "arch", ChunkConfig { max_tokens: 80 });

    assert!(chunks.len() >= 4, "one chunk per section: {chunks:#?}");
    for (index, chunk) in chunks.iter().enumerate() {
        assert_eq!(chunk.ordinal as usize, index);
        assert!(
            estimate_tokens(&chunk.text) <= 80 + 8,
            "chunk {} over budget: {}",
            chunk.ordinal,
            estimate_tokens(&chunk.text)
        );
        assert!(chunk.text.starts_with("Concept: Architecture"));
    }
    let breadcrumbs: Vec<&str> = chunks.iter().map(|c| c.heading_path.as_str()).collect();
    assert!(breadcrumbs.contains(&"Architecture"), "{breadcrumbs:?}");
    assert!(
        breadcrumbs.contains(&"Architecture › Ingestion › Retries"),
        "nested breadcrumb carries its parents: {breadcrumbs:?}"
    );
    assert!(breadcrumbs.contains(&"Architecture › Storage"));

    let body_lines: Vec<&str> = c.body().lines().collect();
    let mut covered = 0u32;
    for chunk in &chunks {
        assert!(chunk.start_line >= 1 && chunk.end_line >= chunk.start_line);
        assert!(chunk.end_line as usize <= body_lines.len(), "{chunk:?}");
        assert_eq!(chunk.start_line, covered + 1, "no gaps: {chunk:?}");
        covered = chunk.end_line;
    }
    // Trailing blank lines are not part of the final chunk.
    assert_eq!(
        covered as usize,
        body_lines
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .map(|i| i + 1)
            .unwrap()
            .max(1)
    );
}

#[test]
fn hashes_inside_fenced_code_are_not_headings() {
    let body = format!(
        "# Install\n\n```bash\n# not a heading\npip install x\n```\n\n{}",
        "word ".repeat(120)
    );
    let c = concept(&body, None);
    let chunks = chunk_concept(&c, "install", ChunkConfig { max_tokens: 100 });
    assert!(
        chunks.iter().all(|c| c.heading_path == "Install"),
        "the shell comment never becomes a breadcrumb: {chunks:#?}"
    );
}

#[test]
fn an_over_long_section_splits_at_paragraphs_not_mid_paragraph() {
    let para = "alpha beta gamma delta epsilon zeta eta theta ";
    let body = format!(
        "# Setup\n\n{}\n\n{}\n\n{}\n",
        para.repeat(8).trim(),
        para.repeat(8).trim(),
        para.repeat(8).trim()
    );
    let c = concept(&body, None);
    let chunks = chunk_concept(&c, "setup", ChunkConfig { max_tokens: 60 });
    assert!(chunks.len() >= 2, "{chunks:#?}");
    for chunk in &chunks {
        assert!(chunk.text.contains("alpha beta gamma"), "{chunk:?}");
        assert_eq!(chunk.heading_path, "Setup");
    }
}

#[test]
fn title_falls_back_to_description_then_id() {
    let c = concept("Plain body with no heading.\n", Some("Described note."));
    let chunks = chunk_concept(&c, "note", ChunkConfig::default());
    assert!(chunks[0].text.starts_with("Concept: Described note."));

    let c = concept("Plain body with no heading.\n", None);
    let chunks = chunk_concept(&c, "fallback-id", ChunkConfig::default());
    assert!(chunks[0].text.starts_with("Concept: fallback-id"));
}

#[test]
fn a_smaller_budget_rechunks_and_changes_the_concept_hash() {
    // A budget change must flow into the concept hash, so it re-embeds through the diff.
    let body = long_body();
    let c = concept(&body, None);
    let tight = chunk_concept(&c, "arch", ChunkConfig { max_tokens: 60 });
    let loose = chunk_concept(&c, "arch", ChunkConfig { max_tokens: 200 });
    assert!(tight.len() > loose.len(), "budget shapes the chunking");
    assert_ne!(concept_hash(&tight), concept_hash(&loose));
}

#[test]
fn every_non_blank_body_line_is_covered_exactly_once() {
    // A mixed body: prose, nested headings, an empty section, a code-fence `#`, long paragraphs.
    let body = format!(
        "Intro paragraph.\n\n\
         ## Empty Section\n\n\
         ## Code\n\n\
         ```sh\n# not a heading\ncargo test\n```\n\n\
         ### Long\n\n{}\n\n{}\n\n\
         ## Trailing Heading\n",
        "alpha beta ".repeat(60).trim(),
        "gamma delta ".repeat(60).trim()
    );
    let c = concept(&body, None);
    let chunks = chunk_concept(&c, "mixed", ChunkConfig { max_tokens: 70 });
    assert!(chunks.len() >= 4, "{chunks:#?}");

    let lines: Vec<&str> = c.body().lines().collect();
    let mut previous_end = 0u32;
    for chunk in &chunks {
        assert!(
            chunk.start_line > previous_end,
            "ranges must not overlap: {chunk:?} after end {previous_end}"
        );
        previous_end = chunk.end_line;
    }
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let line_no = index as u32 + 1;
        let covering = chunks
            .iter()
            .filter(|c| c.start_line <= line_no && line_no <= c.end_line)
            .count();
        assert_eq!(
            covering, 1,
            "line {line_no} (#{line:?}) covered {covering} times"
        );
    }
    // No chunk is a bare heading: empty sections fold forward, trailing headings fold back.
    for chunk in &chunks {
        let body = chunk
            .text
            .split_once("\n\n")
            .map(|(_, body)| body)
            .unwrap_or_default();
        assert!(
            body.lines().any(|l| !l.trim_start().starts_with('#')),
            "not a heading-only passage: {chunk:?}"
        );
    }
}

// --- byte ranges ---

/// What a ranged `read` returns for a chunk: its body lines joined with `\n`.
fn line_slice(concept: &Concept, chunk: &Chunk) -> String {
    let lines: Vec<&str> = concept.body().lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    lines[chunk.start_line as usize - 1..chunk.end_line as usize].join("\n")
}

/// Every chunk's byte range slices out the same text as its line range (what
/// a ranged `read` returns, line endings joined with `\n`), and the ranges
/// walk the source in order without overlapping.
fn assert_byte_exact(source: &str, concept: &Concept, chunks: &[Chunk]) {
    assert!(!chunks.is_empty());
    assert!(source.is_char_boundary(concept.body_offset()));
    let mut previous_end = concept.body_offset() as u64;
    for chunk in chunks {
        assert!(chunk.start_byte >= previous_end, "overlaps: {chunk:?}");
        assert!(chunk.end_byte >= chunk.start_byte, "{chunk:?}");
        assert!(chunk.end_byte as usize <= source.len(), "{chunk:?}");
        assert_eq!(
            chunk.source_text(source).replace("\r\n", "\n"),
            line_slice(concept, chunk),
            "byte range and line range disagree: {chunk:?}"
        );
        previous_end = chunk.end_byte;
    }
}

/// A body long enough to chunk under a small budget, with multi-byte
/// characters, combining marks, a non-breaking space and a fenced `#`.
fn mixed_body(sep: &str) -> String {
    let para = "配置 retrieval — naïve café, 日本語のテキスト, emoji 🦀🦀 and again and again ";
    format!(
        "# 架構 — Architecture{s}{s}\
         Intro with a combining e\u{301} and a non-breaking space\u{a0}here.{s}{s}\
         ## Setup{s}{s}```sh{s}# not a heading{s}```{s}{s}{}{s}{s}\
         ### Retries{s}{s}{}{s}{s}\
         ## Storage{s}{s}{}{s}",
        para.repeat(3).trim(),
        para.repeat(4).trim(),
        para.repeat(3).trim(),
        s = sep
    )
}

#[test]
fn byte_ranges_slice_to_the_same_text_as_line_ranges() {
    let frontmatter = "---\ntype: Note\ndescription: Déploiement 🚀 — 運用\ntags: [café]\n---\n";
    let crlf = |text: &str| text.replace('\n', "\r\n");
    let lf = format!("{frontmatter}{}", mixed_body("\n"));
    let cases: Vec<(&str, String)> = vec![
        ("lf", lf.clone()),
        ("crlf", crlf(&lf)),
        ("bom", format!("\u{feff}{lf}")),
        ("bom + crlf", format!("\u{feff}{}", crlf(&lf))),
        ("no frontmatter", mixed_body("\n")),
        ("trailing blank lines", format!("{lf}\n\n\n")),
    ];
    for (name, source) in &cases {
        let concept: Concept = source.parse().unwrap();
        for max_tokens in [48, 60, 220, 256] {
            let chunks = chunk_concept(&concept, "mixed", ChunkConfig { max_tokens });
            if max_tokens <= 60 {
                assert!(chunks.len() >= 3, "{name} at {max_tokens}: {chunks:#?}");
            }
            assert_byte_exact(source, &concept, &chunks);
        }
    }
}

#[test]
fn an_empty_body_chunks_to_an_empty_range() {
    for source in ["---\ntype: Note\n---\n", "---\ntype: Note\n---\n\n\n", ""] {
        let concept: Concept = source.parse().unwrap();
        let chunks = chunk_concept(&concept, "empty", ChunkConfig::default());
        assert_eq!(chunks.len(), 1, "{source:?}");
        assert_eq!(chunks[0].source_text(source), "");
        assert_eq!(chunks[0].start_byte as usize, concept.body_offset());
        assert_byte_exact(source, &concept, &chunks);
    }
}

fn collect_markdown(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_markdown(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

#[test]
fn byte_ranges_hold_over_the_eval_corpus_and_every_fixture() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_markdown(&root.join("evals/corpus"), &mut files);
    collect_markdown(&root.join("tests/fixtures"), &mut files);
    files.sort();
    assert!(
        files.len() > 50,
        "the sweep must see both trees: {}",
        files.len()
    );

    let (mut parsed, mut passages) = (0, 0);
    for path in &files {
        let bytes = fs::read(path).unwrap();
        let source = std::str::from_utf8(&bytes).unwrap();
        // The malformed fixtures are there to fail; they have no passages.
        let Ok(concept) = Concept::from_str(source) else {
            continue;
        };
        parsed += 1;
        for max_tokens in [60, 220, 256] {
            let chunks = chunk_concept(&concept, "fixture", ChunkConfig { max_tokens });
            assert_byte_exact(source, &concept, &chunks);
            passages += chunks.len();
        }
    }
    assert!(parsed > 50, "fixtures parsed: {parsed}");
    assert!(passages > 150, "passages checked: {passages}");
}

// --- chunker identity ---

#[test]
fn chunker_identity_carries_its_version_and_budget() {
    let default = ChunkConfig::default();
    assert_eq!(
        default.identity(),
        format!("{CHUNKER_VERSION}:max_tokens={}", default.max_tokens)
    );
    assert_eq!(
        default.identity(),
        ChunkConfig { max_tokens: 220 }.identity()
    );
    assert_ne!(
        default.identity(),
        ChunkConfig { max_tokens: 221 }.identity()
    );
}
