//! Index segments: one pack's passages and vectors, for one model and chunker.
//!
//! ```text
//! "ARGIDX\0\0"  version u32  body digest (32)  body:
//!   pack id (32)  spec id (32)  dimensions u32  count u64
//!   vectors:   f32 × (count × dimensions)
//!   passages × count: path, ordinal, start, end, start_line, end_line, heading_path, embed_hash
//!   fields:    n u32, then n × (path, concept_type, description, tags, language, category,
//!              verified), sorted by path; an optional string is a u8 tag then its bytes
//!   lexical:
//!     total_tokens u64
//!     doc_len:    u32 × count, the tokens of each row's passage and concept id
//!     terms:      n u32, then n × (term, postings_len u32), sorted by term
//!     postings:   (row u32, tf u32) × Σ postings_len, row ascending within a term
//!     positions:  u32 × total_tokens: each posting's tf positions, in postings order
//! ```
//!
//! The positions are what a multi-token quoted term needs to be matched as
//! the phrase FTS5 makes of it: `fts_match_expr` splits on characters Rust
//! counts as alphanumeric but `unicode61` does not, and 1,061 code points
//! differ (combining vowel signs, Hebrew points, Thai tone marks), so a term
//! that splits into two tokens is a phrase. Positions of the concept id
//! column are offset by [`Lexical::COLUMN_BASE`] so that no phrase spans the
//! two indexed columns, as in FTS5.
//!
//! Derived data: anything wrong with a segment means "build it again".

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::{fs, io};

use super::codec::{Decoder, Encoder, Malformed};
use super::error::{Result, StoreError, io_at};
use super::unicode61;
use super::{Digest, Pack, files};
use crate::concept::ConceptId;

const MAGIC: &[u8; 8] = b"ARGIDX\0\0";
const VERSION: u32 = 2;

/// Everything that changes a document vector, and so which segments may lend
/// vectors to which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelIdentity {
    /// The backend's model id, as configured.
    pub model: String,
    /// The pinned weights revision; empty for a remote model.
    pub revision: String,
    /// A hash of the endpoint URL; empty when there is none. The URL itself
    /// stays out, so credentials never reach a file name.
    pub endpoint_hash: String,
    /// The text put before every document; empty when there is none.
    pub document_prefix: String,
}

impl ModelIdentity {
    /// A model with no revision, endpoint, or prefix that tells it apart.
    pub fn simple(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            revision: String::new(),
            endpoint_hash: String::new(),
            document_prefix: String::new(),
        }
    }

    /// The identity as one string, the form the index records and `index
    /// status` prints: the model id alone when nothing else tells its
    /// vectors apart, else the model id, `+`, and 16 hex of the remaining
    /// fields, length-delimited. Two identities render differently iff they
    /// differ.
    pub fn model_id(&self) -> String {
        let extras = [&self.revision, &self.endpoint_hash, &self.document_prefix];
        if extras.iter().all(|extra| extra.is_empty()) {
            return self.model.clone();
        }
        let mut buffer = Vec::new();
        for extra in extras {
            buffer.extend_from_slice(&(extra.len() as u64).to_le_bytes());
            buffer.extend_from_slice(extra.as_bytes());
        }
        format!("{}+{}", self.model, &crate::hash::sha256_hex(&buffer)[..16])
    }
}

/// Whether a segment holds vectors, or only the passages a lexical search
/// needs. A lexical-only segment is built when the model is unavailable, and
/// a full one beside it later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexMode {
    Vectors,
    LexicalOnly,
}

impl IndexMode {
    fn tag(self) -> u32 {
        match self {
            Self::Vectors => 0,
            Self::LexicalOnly => 1,
        }
    }
}

/// What, besides content, decides an index. Segments with different specs live
/// side by side, so changing a setting never damages the old index. The vector
/// width is not part of it: a custom model reports 0 until it has loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSpec {
    /// Everything that affects a document vector.
    pub identity: ModelIdentity,
    /// Whether the segment holds vectors.
    pub mode: IndexMode,
    /// The chunker's version and settings.
    pub chunker: String,
}

impl IndexSpec {
    /// The spec's identity.
    pub fn id(&self) -> Digest {
        let mut out = Encoder::default();
        let identity = &self.identity;
        out.str(&identity.model);
        out.str(&identity.revision);
        out.str(&identity.endpoint_hash);
        out.str(&identity.document_prefix);
        out.u32(self.mode.tag());
        out.str(&self.chunker);
        Digest::of(&out.0)
    }

    /// The model id, for messages.
    pub fn model(&self) -> &str {
        &self.identity.model
    }
}

/// Where a passage sits in its pack. The text is not repeated here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passage {
    /// The bundle file the passage comes from.
    pub path: String,
    /// The passage's position within its file, from 0.
    pub ordinal: u32,
    /// Byte range into the file, frontmatter included.
    pub start: u64,
    pub end: u64,
    /// 1-based inclusive body lines, frontmatter excluded: what `read` accepts.
    pub start_line: u32,
    pub end_line: u32,
    /// The heading breadcrumb; empty when there is none.
    pub heading_path: String,
    /// SHA-256 of the exact text embedded, prefix included. Under the same
    /// model, an equal hash means an equal vector.
    pub embed_hash: Digest,
}

/// The frontmatter a search can filter on, stored once per file. The `verified`
/// claim is kept as written: the effective trust tier depends on per-user
/// caps and on whether the bundle is local or imported, so it is derived, not
/// stored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConceptFields {
    /// The frontmatter `type`.
    pub concept_type: Option<String>,
    /// The frontmatter `description`.
    pub description: Option<String>,
    /// The frontmatter `tags`.
    pub tags: Vec<String>,
    /// The frontmatter `language` facet.
    pub language: Option<String>,
    /// The frontmatter `category` facet.
    pub category: Option<String>,
    /// The frontmatter `verified` claim.
    pub verified: Option<String>,
}

/// A passage to index. Its `embed_hash` is computed from `embed_text`.
#[derive(Debug, Clone)]
pub struct PassageInput {
    /// The bundle file the passage comes from.
    pub path: String,
    /// The passage's position within its file, from 0.
    pub ordinal: u32,
    /// Byte range into the file, frontmatter included; `end` is the first
    /// byte after the passage.
    pub start: u64,
    pub end: u64,
    /// 1-based inclusive body lines, frontmatter excluded: what `read` accepts.
    pub start_line: u32,
    pub end_line: u32,
    /// The heading breadcrumb; empty when there is none.
    pub heading_path: String,
    /// The text handed to the model: prefix plus cleaned-up passage.
    pub embed_text: String,
    /// The file's filterable frontmatter. Every passage of one file must
    /// carry the same fields.
    pub fields: ConceptFields,
}

/// A pack's passages and vectors, in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexSegment {
    pack: Digest,
    spec: IndexSpec,
    dimensions: u32,
    passages: Vec<Passage>,
    vectors: Vec<f32>,
    /// Sorted by path.
    fields: Vec<(String, ConceptFields)>,
    lexical: Lexical,
}

/// The word postings of one segment, as FTS5 would index them: per row, the
/// passage and the concept id, both through `unicode61`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Lexical {
    /// Tokens in the whole segment.
    total_tokens: u64,
    /// Tokens in each row, passage plus concept id.
    doc_len: Vec<u32>,
    /// Sorted by term.
    terms: Vec<String>,
    /// Postings per term, parallel to `terms`.
    lengths: Vec<u32>,
    /// `(row, tf)` per posting, row ascending within a term, terms in order.
    postings: Vec<[u32; 2]>,
    /// Each posting's `tf` positions ascending, in `postings` order.
    positions: Vec<u32>,
}

impl Lexical {
    /// Added to every position of the concept id column: no phrase reaches
    /// from one column into the other.
    pub(super) const COLUMN_BASE: u32 = 1 << 30;

    /// Tokens in the whole segment.
    pub(super) fn total_tokens(&self) -> u64 {
        self.total_tokens
    }

    /// Tokens in `row`: its passage plus its concept id.
    pub(super) fn doc_len(&self, row: usize) -> u32 {
        self.doc_len[row]
    }

    /// The `(row, tf)` postings of `term`, row ascending.
    pub(super) fn tf(&self, term: &str) -> Option<&[[u32; 2]]> {
        let index = self.term_index(term)?;
        let start = self.postings_start(index);
        Some(&self.postings[start..start + self.lengths[index] as usize])
    }

    /// The `(row, instances)` postings of `phrase`: its tokens adjacent and
    /// in one column, which is how FTS5 matches a quoted term that tokenizes
    /// to several tokens. Empty unless every token is indexed.
    pub(super) fn phrase_postings(&self, phrase: &[String]) -> Vec<[u32; 2]> {
        let indices: Option<Vec<usize>> = phrase.iter().map(|term| self.term_index(term)).collect();
        let Some(indices) = indices else {
            return Vec::new();
        };
        let tokens: Vec<Vec<(u32, &[u32])>> = indices
            .iter()
            .map(|&index| self.positioned(index).collect())
            .collect();
        let mut out = Vec::new();
        for (row, positions) in &tokens[0] {
            let mut others = Vec::with_capacity(tokens.len() - 1);
            for token in &tokens[1..] {
                match token.binary_search_by_key(row, |(other, _)| *other) {
                    Ok(at) => others.push(token[at].1),
                    Err(_) => break,
                }
            }
            if others.len() + 1 != tokens.len() {
                continue;
            }
            let instances = positions
                .iter()
                .filter(|position| {
                    others.iter().enumerate().all(|(offset, token)| {
                        token
                            .binary_search(&(*position + offset as u32 + 1))
                            .is_ok()
                    })
                })
                .count();
            if instances > 0 {
                out.push([*row, instances as u32]);
            }
        }
        out
    }

    /// Indexes `texts`, one `(passage, concept id)` pair per row.
    fn build(texts: &[(String, String)]) -> Result<Self> {
        let mut inverted: BTreeMap<String, Vec<(u32, Vec<u32>)>> = BTreeMap::new();
        let mut doc_len = Vec::with_capacity(texts.len());
        let mut tokens = Vec::new();
        for (row, (passage, concept_id)) in texts.iter().enumerate() {
            let row = u32::try_from(row).map_err(|_| too_many("passages"))?;
            tokens.clear();
            unicode61::tokenize(passage, &mut tokens);
            let passage_tokens = tokens.len();
            if passage_tokens >= Self::COLUMN_BASE as usize {
                return Err(too_many("tokens in a passage"));
            }
            unicode61::tokenize(concept_id, &mut tokens);
            doc_len.push(u32::try_from(tokens.len()).map_err(|_| too_many("tokens in a passage"))?);
            for (position, token) in tokens.iter().enumerate() {
                let position = if position < passage_tokens {
                    position as u32
                } else {
                    Self::COLUMN_BASE + (position - passage_tokens) as u32
                };
                let postings = inverted.entry(token.clone()).or_default();
                match postings.last_mut() {
                    Some((last_row, positions)) if *last_row == row => positions.push(position),
                    _ => postings.push((row, vec![position])),
                }
            }
        }
        let mut lexical = Self {
            total_tokens: doc_len.iter().map(|len| u64::from(*len)).sum(),
            doc_len,
            terms: Vec::with_capacity(inverted.len()),
            lengths: Vec::with_capacity(inverted.len()),
            postings: Vec::new(),
            positions: Vec::new(),
        };
        for (term, list) in inverted {
            lexical.terms.push(term);
            lexical
                .lengths
                .push(u32::try_from(list.len()).map_err(|_| too_many("rows per term"))?);
            for (row, positions) in list {
                lexical.postings.push([
                    row,
                    u32::try_from(positions.len())
                        .map_err(|_| too_many("occurrences of a term in a passage"))?,
                ]);
                lexical.positions.extend(positions);
            }
        }
        Ok(lexical)
    }

    fn term_index(&self, term: &str) -> Option<usize> {
        self.terms
            .binary_search_by(|probe| probe.as_str().cmp(term))
            .ok()
    }

    fn postings_start(&self, index: usize) -> usize {
        self.lengths[..index]
            .iter()
            .map(|length| *length as usize)
            .sum()
    }

    /// Each posting of the term at `index`, with its positions.
    fn positioned<'a>(&'a self, index: usize) -> impl Iterator<Item = (u32, &'a [u32])> + 'a {
        let start = self.postings_start(index);
        let postings = &self.postings[start..start + self.lengths[index] as usize];
        let at = self.postings[..start]
            .iter()
            .map(|posting| posting[1] as usize)
            .sum();
        let positions = &self.positions[at..];
        postings.iter().scan(0usize, move |at, [row, tf]| {
            let slice = &positions[*at..*at + *tf as usize];
            *at += *tf as usize;
            Some((*row, slice))
        })
    }
}

impl IndexSegment {
    fn file_name(pack: Digest, spec: &IndexSpec) -> String {
        format!("{pack}.{}.idx", spec.id())
    }

    /// Where a build of this pack under this spec keeps its finished batches
    /// until the segment is written.
    pub(super) fn partial_name(pack: Digest, spec: &IndexSpec) -> String {
        format!("{pack}.{}{}", spec.id(), super::files::PARTIAL_SUFFIX)
    }
}

fn too_many(what: &str) -> StoreError {
    StoreError::InvalidIndex {
        reason: format!("too many {what} for one segment"),
    }
}

/// One embedded text on its way into a journal or a segment.
pub(super) type Record = (Digest, Vec<f32>);

impl IndexSegment {
    /// Lends `spec` every vector in `reuse` whose model matches, fixing the
    /// width at the first lender's: a segment of another width is passed over.
    pub(super) fn lend(
        reuse: &[&IndexSegment],
        spec: &IndexSpec,
        width: &mut Option<u32>,
        known: &mut HashMap<Digest, Vec<f32>>,
    ) {
        for segment in reuse {
            let lends = segment.spec.identity == spec.identity
                && segment.dimensions > 0
                && width.is_none_or(|width| width == segment.dimensions);
            if lends {
                *width = Some(segment.dimensions);
                for (row, passage) in segment.passages.iter().enumerate() {
                    known.insert(passage.embed_hash, segment.vector(row).to_vec());
                }
            }
        }
    }

    /// The texts of `inputs` that `known` holds no vector for, each once, in
    /// passage order.
    pub(super) fn missing<'a>(
        inputs: &'a [PassageInput],
        known: &HashMap<Digest, Vec<f32>>,
    ) -> Vec<(Digest, &'a str)> {
        let mut seen: HashSet<Digest> = known.keys().copied().collect();
        inputs
            .iter()
            .filter_map(|input| {
                let hash = Digest::of(input.embed_text.as_bytes());
                seen.insert(hash)
                    .then_some((hash, input.embed_text.as_str()))
            })
            .collect()
    }

    /// Puts the segment together from `pack`'s passages and the vectors in
    /// `known`. Every passage needs one when `dimensions` is not 0, every
    /// path must be a concept id, and the passages of one path must agree on
    /// their fields.
    pub(super) fn assemble(
        pack: &Pack,
        spec: &IndexSpec,
        dimensions: u32,
        inputs: Vec<PassageInput>,
        known: &HashMap<Digest, Vec<f32>>,
    ) -> Result<Self> {
        let width = dimensions as usize;
        let mut vectors = Vec::with_capacity(inputs.len() * width);
        let mut passages = Vec::with_capacity(inputs.len());
        let mut fields: BTreeMap<String, ConceptFields> = BTreeMap::new();
        let mut texts = Vec::with_capacity(inputs.len());
        for input in inputs {
            let embed_hash = Digest::of(input.embed_text.as_bytes());
            if width > 0 {
                let vector = known
                    .get(&embed_hash)
                    .ok_or_else(|| StoreError::InvalidIndex {
                        reason: format!("no vector for a passage of `{}`", input.path),
                    })?;
                vectors.extend_from_slice(vector);
            }
            let concept_id = ConceptId::try_from(Path::new(&input.path)).map_err(|_| {
                StoreError::InvalidIndex {
                    reason: format!("`{}` is not a concept path", input.path),
                }
            })?;
            match fields.entry(input.path.clone()) {
                Entry::Occupied(entry) if *entry.get() != input.fields => {
                    return Err(StoreError::InvalidIndex {
                        reason: format!("passages of `{}` disagree on their fields", input.path),
                    });
                }
                Entry::Occupied(_) => {}
                Entry::Vacant(entry) => {
                    entry.insert(input.fields);
                }
            }
            texts.push((input.embed_text, concept_id.to_string()));
            passages.push(Passage {
                path: input.path,
                ordinal: input.ordinal,
                start: input.start,
                end: input.end,
                start_line: input.start_line,
                end_line: input.end_line,
                heading_path: input.heading_path,
                embed_hash,
            });
        }
        let segment = Self {
            pack: pack.id(),
            spec: spec.clone(),
            dimensions,
            passages,
            vectors,
            fields: fields.into_iter().collect(),
            lexical: Lexical::build(&texts)?,
        };
        if !segment.fits(pack) {
            return Err(StoreError::InvalidIndex {
                reason: "a passage lies outside its file".to_string(),
            });
        }
        Ok(segment)
    }

    /// Whether every passage is a range within a file of `pack`.
    fn fits(&self, pack: &Pack) -> bool {
        self.passages.iter().all(|passage| {
            passage.start <= passage.end
                && pack
                    .entry(&passage.path)
                    .is_some_and(|entry| passage.end <= entry.len)
        })
    }

    pub(super) fn write(&self, dir: &Path) -> Result<()> {
        let mut body = Encoder::default();
        body.raw(&self.pack.0);
        body.raw(&self.spec.id().0);
        body.u32(self.dimensions);
        body.u64(self.passages.len() as u64);
        for value in &self.vectors {
            body.raw(&value.to_le_bytes());
        }
        for passage in &self.passages {
            body.str(&passage.path);
            body.u32(passage.ordinal);
            body.u64(passage.start);
            body.u64(passage.end);
            body.u32(passage.start_line);
            body.u32(passage.end_line);
            body.str(&passage.heading_path);
            body.raw(&passage.embed_hash.0);
        }
        body.u32(self.fields.len() as u32);
        for (path, fields) in &self.fields {
            body.str(path);
            body.opt_str(&fields.concept_type);
            body.opt_str(&fields.description);
            body.u32(fields.tags.len() as u32);
            for tag in &fields.tags {
                body.str(tag);
            }
            body.opt_str(&fields.language);
            body.opt_str(&fields.category);
            body.opt_str(&fields.verified);
        }
        let lexical = &self.lexical;
        body.u64(lexical.total_tokens);
        for len in &lexical.doc_len {
            body.u32(*len);
        }
        body.u32(lexical.terms.len() as u32);
        for (term, length) in lexical.terms.iter().zip(&lexical.lengths) {
            body.str(term);
            body.u32(*length);
        }
        for [row, tf] in &lexical.postings {
            body.u32(*row);
            body.u32(*tf);
        }
        for position in &lexical.positions {
            body.u32(*position);
        }
        let mut header = Encoder::default();
        header.raw(MAGIC);
        header.u32(VERSION);
        header.raw(&Digest::of(&body.0).0);
        let name = Self::file_name(self.pack, &self.spec);
        files::write_atomic(dir, &name, &[&header.0, &body.0], |_| Ok(()))
    }

    /// `None` when there is no usable segment; only I/O trouble is an error.
    /// `width`, when given, is the width the caller needs: a segment of another
    /// width counts as absent.
    ///
    /// A segment that is used counts as fresh for [`files::touch`], so a spec
    /// in use is never swept as forgotten.
    pub(super) fn load(
        dir: &Path,
        pack: &Pack,
        spec: &IndexSpec,
        width: Option<u32>,
    ) -> Result<Option<Self>> {
        let path = dir.join(Self::file_name(pack.id(), spec));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_at(&path)(error)),
        };
        let segment = Self::decode(&bytes, pack, spec, width)
            .ok()
            .filter(|segment| segment.fits(pack));
        if segment.is_some() {
            files::touch(&path);
        }
        Ok(segment)
    }

    fn decode(
        bytes: &[u8],
        pack: &Pack,
        spec: &IndexSpec,
        width: Option<u32>,
    ) -> std::result::Result<Self, Malformed> {
        let mut input = Decoder(bytes);
        let header_ok = input.raw(MAGIC.len())? == MAGIC
            && input.u32()? == VERSION
            && Digest(input.array()?) == Digest::of(input.0)
            && Digest(input.array()?) == pack.id()
            && Digest(input.array()?) == spec.id();
        let dimensions = input.u32()?;
        if !header_ok || width.is_some_and(|width| width != dimensions) {
            return Err(Malformed);
        }
        let count = usize::try_from(input.u64()?).map_err(|_| Malformed)?;
        let vector_bytes = count
            .checked_mul(dimensions as usize)
            .and_then(|values| values.checked_mul(4))
            .ok_or(Malformed)?;
        let vectors = input
            .raw(vector_bytes)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        let mut passages = Vec::new();
        for _ in 0..count {
            passages.push(Passage {
                path: input.str()?,
                ordinal: input.u32()?,
                start: input.u64()?,
                end: input.u64()?,
                start_line: input.u32()?,
                end_line: input.u32()?,
                heading_path: input.str()?,
                embed_hash: Digest(input.array()?),
            });
        }
        let mut fields = Vec::new();
        for _ in 0..input.u32()? {
            let path = input.str()?;
            if fields
                .last()
                .is_some_and(|(before, _): &(String, ConceptFields)| {
                    before.as_str() >= path.as_str()
                })
            {
                return Err(Malformed);
            }
            let concept_type = input.opt_str()?;
            let description = input.opt_str()?;
            let mut tags = Vec::new();
            for _ in 0..input.u32()? {
                tags.push(input.str()?);
            }
            fields.push((
                path,
                ConceptFields {
                    concept_type,
                    description,
                    tags,
                    language: input.opt_str()?,
                    category: input.opt_str()?,
                    verified: input.opt_str()?,
                },
            ));
        }
        // Every passage carries its file's fields: the legs skip one without.
        if passages.iter().any(|passage| {
            fields
                .binary_search_by(|(path, _)| path.as_str().cmp(passage.path.as_str()))
                .is_err()
        }) {
            return Err(Malformed);
        }
        let lexical = Self::decode_lexical(&mut input, count)?;
        input.finish()?;
        Ok(Self {
            pack: pack.id(),
            spec: spec.clone(),
            dimensions,
            passages,
            vectors,
            fields,
            lexical,
        })
    }

    /// Reads the postings, refusing what could not have been written: lengths
    /// and totals must agree, rows must exist and ascend within a term, each
    /// row's occurrences add up to its length, and every term's occurrences
    /// sit at ascending positions.
    fn decode_lexical(
        input: &mut Decoder<'_>,
        count: usize,
    ) -> std::result::Result<Lexical, Malformed> {
        let total_tokens = input.u64()?;
        let mut doc_len = Vec::with_capacity(count.min(input.0.len() / 4));
        for _ in 0..count {
            doc_len.push(input.u32()?);
        }
        let terms = input.u32()? as usize;
        let mut names = Vec::with_capacity(terms.min(input.0.len() / 8));
        let mut lengths = Vec::with_capacity(names.capacity());
        for _ in 0..terms {
            let term = input.str()?;
            if names
                .last()
                .is_some_and(|before: &String| before.as_str() >= term.as_str())
            {
                return Err(Malformed);
            }
            names.push(term);
            lengths.push(input.u32()?);
        }
        let postings_total: u64 = lengths.iter().map(|length| u64::from(*length)).sum();
        if postings_total > (input.0.len() / 8) as u64 {
            return Err(Malformed);
        }
        let mut postings = Vec::with_capacity(postings_total as usize);
        let mut occurrences = 0u64;
        let words = input
            .raw(postings_total as usize * 8)?
            .as_chunks::<4>()
            .0
            .as_chunks::<2>()
            .0;
        let mut words = words.iter();
        for length in &lengths {
            // A term's rows ascend, as `tf_in` binary-searches them.
            let mut previous_row = None;
            for [row, tf] in words.by_ref().take(*length as usize) {
                let (row, tf) = (u32::from_le_bytes(*row), u32::from_le_bytes(*tf));
                if row as usize >= count
                    || tf == 0
                    || previous_row.is_some_and(|before| before >= row)
                {
                    return Err(Malformed);
                }
                previous_row = Some(row);
                occurrences += u64::from(tf);
                postings.push([row, tf]);
            }
        }
        if occurrences != total_tokens
            || doc_len.iter().map(|len| u64::from(*len)).sum::<u64>() != total_tokens
        {
            return Err(Malformed);
        }
        let mut per_row = vec![0u64; count];
        for [row, tf] in &postings {
            per_row[*row as usize] += u64::from(*tf);
        }
        if per_row
            .iter()
            .zip(&doc_len)
            .any(|(found, len)| *found != u64::from(*len))
        {
            return Err(Malformed);
        }
        let positions_len = usize::try_from(occurrences)
            .ok()
            .and_then(|occurrences| occurrences.checked_mul(4))
            .ok_or(Malformed)?;
        let positions = input
            .raw(positions_len)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_le_bytes(*bytes))
            .collect::<Vec<_>>();
        let mut at = 0;
        let mut previous = None;
        for [_, tf] in &postings {
            let end = at + *tf as usize;
            for position in &positions[at..end] {
                if previous.is_some_and(|before| before >= *position) {
                    return Err(Malformed);
                }
                previous = Some(*position);
            }
            previous = None;
            at = end;
        }
        Ok(Lexical {
            total_tokens,
            doc_len,
            terms: names,
            lengths,
            postings,
            positions,
        })
    }

    /// The pack the segment indexes.
    pub fn pack(&self) -> Digest {
        self.pack
    }

    /// The spec the segment was built under.
    pub fn spec(&self) -> &IndexSpec {
        &self.spec
    }

    /// The width of every vector; 0 for a lexical-only segment.
    pub fn dimensions(&self) -> u32 {
        self.dimensions
    }

    /// The passages, in the order they were indexed.
    pub fn passages(&self) -> &[Passage] {
        &self.passages
    }

    /// The filterable frontmatter of the file at `path`, when it has passages.
    pub fn fields(&self, path: &str) -> Option<&ConceptFields> {
        self.fields
            .binary_search_by(|(probe, _)| probe.as_str().cmp(path))
            .ok()
            .map(|at| &self.fields[at].1)
    }

    /// The word postings, for the lexical leg.
    pub(super) fn lexical(&self) -> &Lexical {
        &self.lexical
    }

    /// The vector of `passages()[row]`; empty for a lexical-only index.
    ///
    /// # Panics
    ///
    /// If `row` is out of range and the index has vectors.
    pub fn vector(&self, row: usize) -> &[f32] {
        let width = self.dimensions as usize;
        &self.vectors[row * width..(row + 1) * width]
    }
}
