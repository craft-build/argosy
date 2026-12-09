//! Index segments: one pack's passages and vectors, for one model and chunker.
//!
//! ```text
//! "ARGIDX\0\0"  version u32  body digest  body
//! body: pack id, spec id, dimensions, count, vectors, passages
//! ```
//!
//! Derived data: anything wrong with a segment means "build it again".

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::{fs, io};

use super::codec::{Decoder, Encoder, Malformed};
use super::error::{Result, StoreError, io_at};
use super::{Digest, Pack, files};

const MAGIC: &[u8; 8] = b"ARGIDX\0\0";
const VERSION: u32 = 1;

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
}

/// A pack's passages and vectors, in memory.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexSegment {
    pack: Digest,
    spec: IndexSpec,
    dimensions: u32,
    passages: Vec<Passage>,
    vectors: Vec<f32>,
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
    /// `known`. Every passage needs one when `dimensions` is not 0.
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
        input.finish()?;
        Ok(Self {
            pack: pack.id(),
            spec: spec.clone(),
            dimensions,
            passages,
            vectors,
        })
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
