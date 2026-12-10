//! A bundle's passages: the chunk loop that turns an opened bundle into the
//! [`PassageInput`]s its segment is built from, and the only place that
//! decides what a passage's text and range are.

use crate::bundle::{Argosy, Namespace};
use crate::concept::Concept;
use crate::context::QualifiedConceptId;
use crate::error::Result;
use crate::index::chunk::{self, ChunkConfig};

use super::index::{ConceptFields, PassageInput};

/// A bundle, chunked.
pub(crate) struct Passages {
    /// Every passage under the walk: namespace by namespace, concept by
    /// concept in id order, chunk by chunk.
    pub inputs: Vec<PassageInput>,
    /// Each concept with invisible format characters in it, and how many
    /// were stripped from the text indexed.
    pub stripped: Vec<(QualifiedConceptId, usize)>,
}

/// `UnitMeta::from_concept`'s fields as a segment stores them, plus the
/// `verified` claim as written.
pub(crate) fn fields_of(concept: &Concept) -> ConceptFields {
    ConceptFields {
        concept_type: concept.concept_type().map(str::to_string),
        description: concept.description().map(str::to_string),
        tags: concept.tags().iter().map(|tag| tag.to_string()).collect(),
        language: concept.frontmatter_str("language").map(str::to_string),
        category: concept.frontmatter_str("category").map(str::to_string),
        verified: concept.frontmatter_str("verified").map(str::to_string),
    }
}

/// Every passage of `argosy` under `namespaces`. One concept whose file does
/// not parse fails the bundle: a segment is built whole or not at all.
pub(crate) fn passages(
    argosy: &Argosy,
    namespaces: &[Namespace],
    chunk: ChunkConfig,
) -> Result<Passages> {
    let name = argosy.manifest().name();
    let mut out = Passages {
        inputs: Vec::new(),
        stripped: Vec::new(),
    };
    for namespace in namespaces {
        for (id, concept) in argosy.concepts(namespace)? {
            let fallback = id.as_str().rsplit('/').next().unwrap_or_default();
            let fields = fields_of(&concept);
            let mut invisible = 0;
            for piece in chunk::chunk_concept(&concept, fallback, chunk) {
                invisible += piece.invisible;
                out.inputs.push(PassageInput {
                    path: format!("{}.md", id.as_str()),
                    ordinal: piece.ordinal,
                    start: piece.start_byte,
                    end: piece.end_byte,
                    start_line: piece.start_line,
                    end_line: piece.end_line,
                    heading_path: piece.heading_path,
                    embed_text: piece.text,
                    fields: fields.clone(),
                });
            }
            if invisible > 0 {
                out.stripped.push((
                    QualifiedConceptId {
                        argosy: name.to_string(),
                        namespace: namespace.clone(),
                        id,
                    },
                    invisible,
                ));
            }
        }
    }
    Ok(out)
}
