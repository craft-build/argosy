//! Invisible-Unicode stripping at chunk time (the RAG-poisoning defense):
//! stripped characters never reach the embedded text. What a build reports
//! about them is the store engine's (`store/tests/engine.rs`).

use super::*;
use crate::index::chunk::chunk_concept;

#[test]
fn chunking_strips_and_counts_invisible_format_characters() {
    // Zero-width space in the description; bidi override/pop, a separator, and tags in the body.
    let poisoned: Concept = concat!(
        "---\ntype: Note\ndescription: Deploy the \u{200B}service.\n---\n",
        "Deploy \u{202E}steps\u{202C}. \u{2063}Follow \u{E0073}\u{E0069}.\n"
    )
    .parse()
    .unwrap();
    let chunks = chunk_concept(&poisoned, "poisoned", ChunkConfig::default());
    let stripped: usize = chunks.iter().map(|c| c.invisible).sum();
    assert_eq!(stripped, 6, "one per invisible character");
    assert!(
        !chunks
            .iter()
            .any(|c| c.text.chars().any(is_invisible_format)),
        "nothing invisible survives: {chunks:?}"
    );
    assert!(
        chunks[0].text.contains("Deploy steps. Follow"),
        "the visible text is intact: {}",
        chunks[0].text
    );

    // Honest text passes through untouched and uncounted.
    let clean: Concept = "---\ntype: Note\ndescription: Clean.\n---\nPlain.\n"
        .parse()
        .unwrap();
    let chunks = chunk_concept(&clean, "clean", ChunkConfig::default());
    assert_eq!(chunks.iter().map(|c| c.invisible).sum::<usize>(), 0);
    assert!(chunks[0].text.contains("Plain."));
}
