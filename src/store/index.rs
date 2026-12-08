//! Index segments: one pack's passages and vectors, for one model and chunker.
//!
//! ```text
//! "ARGIDX\0\0"  version u32  body digest  body
//! body: pack id, spec id, dimensions, count, vectors, passages
//! ```
//!
//! Derived data: anything wrong with a segment means "build it again".

use std::collections::HashMap;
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

fn file_name(pack: Digest, spec: &IndexSpec) -> String {
    format!("{pack}.{}.idx", spec.id())
}

impl IndexSegment {
    /// Indexes `pack`, taking vectors from `reuse` where the model and embedded
    /// text match, and calling `embed` once for the distinct rest. The width
    /// is whatever those vectors turn out to be: 0 for a lexical-only spec.
    pub(super) fn build<E: From<StoreError>>(
        pack: &Pack,
        spec: &IndexSpec,
        inputs: Vec<PassageInput>,
        reuse: &[&IndexSegment],
        embed: impl FnOnce(&[&str]) -> std::result::Result<Vec<Vec<f32>>, E>,
    ) -> std::result::Result<Self, E> {
        let lexical = spec.mode == IndexMode::LexicalOnly;
        let hashes: Vec<Digest> = inputs
            .iter()
            .map(|input| Digest::of(input.embed_text.as_bytes()))
            .collect();

        // Vectors from another model, or of another width, are not this model's.
        let mut width: Option<u32> = None;
        let mut known: HashMap<Digest, &[f32]> = HashMap::new();
        if !lexical {
            for segment in reuse {
                let lends = segment.spec.identity == spec.identity
                    && segment.dimensions > 0
                    && width.is_none_or(|width| width == segment.dimensions);
                if lends {
                    width = Some(segment.dimensions);
                    for (row, passage) in segment.passages.iter().enumerate() {
                        known.insert(passage.embed_hash, segment.vector(row));
                    }
                }
            }
        }
        let mut missing: HashMap<Digest, usize> = HashMap::new();
        let mut texts: Vec<&str> = Vec::new();
        if !lexical {
            for (input, hash) in inputs.iter().zip(&hashes) {
                if !known.contains_key(hash) && !missing.contains_key(hash) {
                    missing.insert(*hash, texts.len());
                    texts.push(&input.embed_text);
                }
            }
        }
        let fresh = if texts.is_empty() {
            Vec::new()
        } else {
            embed(&texts)?
        };
        let learned = fresh.first().map_or(0, Vec::len);
        let sound = |v: &Vec<f32>| v.len() == learned && v.iter().all(|x| x.is_finite());
        let invalid = |reason: String| E::from(StoreError::InvalidIndex { reason });
        if fresh.len() != texts.len() || !fresh.iter().all(sound) {
            return Err(invalid(format!(
                "expected {} finite vectors of one width from `{}`",
                texts.len(),
                spec.model()
            )));
        }
        if !texts.is_empty() {
            // Nothing was lent, so whatever came back is the width.
            if learned == 0 {
                return Err(invalid(format!("`{}` returned no vectors", spec.model())));
            }
            width = Some(learned as u32);
        }
        let width = width.unwrap_or(0) as usize;

        let mut vectors = Vec::with_capacity(inputs.len() * width);
        for hash in &hashes {
            match known.get(hash) {
                Some(vector) => vectors.extend_from_slice(vector),
                None if width > 0 => vectors.extend_from_slice(&fresh[missing[hash]]),
                None => {}
            }
        }
        let passages = inputs
            .into_iter()
            .zip(hashes)
            .map(|(input, embed_hash)| Passage {
                path: input.path,
                ordinal: input.ordinal,
                start: input.start,
                end: input.end,
                start_line: input.start_line,
                end_line: input.end_line,
                heading_path: input.heading_path,
                embed_hash,
            })
            .collect();
        let segment = Self {
            pack: pack.id(),
            spec: spec.clone(),
            dimensions: width as u32,
            passages,
            vectors,
        };
        if !segment.fits(pack) {
            return Err(E::from(StoreError::InvalidIndex {
                reason: "a passage lies outside its file".to_string(),
            }));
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
        let name = file_name(self.pack, &self.spec);
        files::write_atomic(dir, &name, &[&header.0, &body.0], |_| Ok(()))
    }

    /// `None` when there is no usable segment; only I/O trouble is an error.
    /// `width`, when given, is the width the caller needs: a segment of another
    /// width counts as absent.
    pub(super) fn load(
        dir: &Path,
        pack: &Pack,
        spec: &IndexSpec,
        width: Option<u32>,
    ) -> Result<Option<Self>> {
        let path = dir.join(file_name(pack.id(), spec));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_at(&path)(error)),
        };
        Ok(Self::decode(&bytes, pack, spec, width)
            .ok()
            .filter(|segment| segment.fits(pack)))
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
