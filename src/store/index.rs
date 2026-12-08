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

/// What, besides content, decides an index. Segments with different specs live
/// side by side, so changing a setting never damages the old index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSpec {
    /// Everything that affects a document vector: model, weights revision,
    /// endpoint, pooling, and document prefix.
    pub model: String,
    /// The vector width; 0 for a lexical-only index.
    pub dimensions: u32,
    /// The chunker's version and settings.
    pub chunker: String,
}

impl IndexSpec {
    /// The spec's identity.
    pub fn id(&self) -> Digest {
        let mut out = Encoder::default();
        out.str(&self.model);
        out.u32(self.dimensions);
        out.str(&self.chunker);
        Digest::of(&out.0)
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
    passages: Vec<Passage>,
    vectors: Vec<f32>,
}

fn file_name(pack: Digest, spec: &IndexSpec) -> String {
    format!("{pack}.{}.idx", spec.id())
}

impl IndexSegment {
    /// Indexes `pack`, taking vectors from `reuse` where the model and embedded
    /// text match, and calling `embed` once for the distinct rest.
    pub(super) fn build<E: From<StoreError>>(
        pack: &Pack,
        spec: &IndexSpec,
        inputs: Vec<PassageInput>,
        reuse: &[&IndexSegment],
        embed: impl FnOnce(&[&str]) -> std::result::Result<Vec<Vec<f32>>, E>,
    ) -> std::result::Result<Self, E> {
        let width = spec.dimensions as usize;
        let hashes: Vec<Digest> = inputs
            .iter()
            .map(|input| Digest::of(input.embed_text.as_bytes()))
            .collect();

        let mut known: HashMap<Digest, &[f32]> = HashMap::new();
        for segment in reuse {
            // The chunker may differ: the hash already covers the text.
            if segment.spec.model == spec.model && segment.spec.dimensions == spec.dimensions {
                for (row, passage) in segment.passages.iter().enumerate() {
                    known.insert(passage.embed_hash, segment.vector(row));
                }
            }
        }
        let mut missing: HashMap<Digest, usize> = HashMap::new();
        let mut texts: Vec<&str> = Vec::new();
        for (input, hash) in inputs.iter().zip(&hashes) {
            if width > 0 && !known.contains_key(hash) && !missing.contains_key(hash) {
                missing.insert(*hash, texts.len());
                texts.push(&input.embed_text);
            }
        }
        let fresh = if texts.is_empty() {
            Vec::new()
        } else {
            embed(&texts)?
        };
        let sound = |v: &Vec<f32>| v.len() == width && v.iter().all(|x| x.is_finite());
        if fresh.len() != texts.len() || !fresh.iter().all(sound) {
            return Err(E::from(StoreError::InvalidIndex {
                reason: format!(
                    "expected {} finite vectors of width {width} from `{}`",
                    texts.len(),
                    spec.model
                ),
            }));
        }

        let mut vectors = Vec::with_capacity(inputs.len() * width);
        if width > 0 {
            for hash in &hashes {
                match known.get(hash) {
                    Some(vector) => vectors.extend_from_slice(vector),
                    None => vectors.extend_from_slice(&fresh[missing[hash]]),
                }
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
        body.u32(self.spec.dimensions);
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
    pub(super) fn load(dir: &Path, pack: &Pack, spec: &IndexSpec) -> Result<Option<Self>> {
        let path = dir.join(file_name(pack.id(), spec));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_at(&path)(error)),
        };
        Ok(Self::decode(&bytes, pack, spec)
            .ok()
            .filter(|segment| segment.fits(pack)))
    }

    fn decode(bytes: &[u8], pack: &Pack, spec: &IndexSpec) -> std::result::Result<Self, Malformed> {
        let mut input = Decoder(bytes);
        let header_ok = input.raw(MAGIC.len())? == MAGIC
            && input.u32()? == VERSION
            && Digest(input.array()?) == Digest::of(input.0)
            && Digest(input.array()?) == pack.id()
            && Digest(input.array()?) == spec.id()
            && input.u32()? == spec.dimensions;
        if !header_ok {
            return Err(Malformed);
        }
        let count = usize::try_from(input.u64()?).map_err(|_| Malformed)?;
        let vector_bytes = count
            .checked_mul(spec.dimensions as usize)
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
            passages,
            vectors,
        })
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
        let width = self.spec.dimensions as usize;
        &self.vectors[row * width..(row + 1) * width]
    }
}
