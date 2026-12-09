//! A build's finished batches, kept beside the segment they will become so a
//! killed build resumes where it stopped.
//!
//! ```text
//! "ARGPART\0"  version u32  width u32  record...
//! record: embed hash (32)  f32 × width, little-endian  checksum (8)
//! ```
//!
//! Records are fixed-size and appended under the build lock, so a kill can
//! only leave a short last record. This is the one write in the store that
//! is not atomic, so each record ends with the start of its digest: a record
//! a power loss tore or a bad disk altered fails it, finite f32s or not. The
//! next run drops everything from the first record that does not check out
//! and appends after the rest. Nothing else reads a journal, and it goes
//! once the segment is written.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::Digest;
use super::codec::{Decoder, Encoder};
use super::error::{Result, io_at};
use super::index::Record;

const MAGIC: &[u8; 8] = b"ARGPART\0";
const VERSION: u32 = 2;
const HEADER_LEN: usize = 16;
const HASH_LEN: usize = 32;
/// The length of the digest prefix that ends each record.
const CHECKSUM_LEN: usize = 8;

/// An open journal, positioned to append.
pub(super) struct Journal {
    path: PathBuf,
    file: File,
    /// The width every record holds, fixed when the first batch came back.
    pub width: u32,
}

/// The length of a record of `width` f32s.
fn record_len(width: u32) -> usize {
    HASH_LEN + 4 * width as usize + CHECKSUM_LEN
}

impl Journal {
    /// The journal at `path` and the complete records it holds, or `None`
    /// when there is none or its header is unreadable.
    pub fn resume(path: &Path) -> Result<Option<(Self, Vec<Record>)>> {
        let mut file = match OpenOptions::new().read(true).write(true).open(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other.map_err(io_at(path))?,
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io_at(path))?;
        let Some(width) = header_width(&bytes) else {
            return Ok(None);
        };
        let record_len = record_len(width);
        let mut records = Vec::new();
        let mut rest = &bytes[HEADER_LEN..];
        while rest.len() >= record_len {
            let (record, tail) = rest.split_at(record_len);
            let Some(record) = decode_record(record, width) else {
                break;
            };
            records.push(record);
            rest = tail;
        }
        let complete = bytes.len() - rest.len();
        if complete != bytes.len() {
            // A kill mid-append or damage: cut the tail off before appending.
            file.set_len(complete as u64).map_err(io_at(path))?;
            file.sync_all().map_err(io_at(path))?;
        }
        // In use again from now: a sweep must not take it for abandoned.
        file.set_modified(SystemTime::now()).map_err(io_at(path))?;
        file.seek(SeekFrom::End(0)).map_err(io_at(path))?;
        Ok(Some((
            Self {
                path: path.to_path_buf(),
                file,
                width,
            },
            records,
        )))
    }

    /// A journal of `width`-wide records at `path`, replacing any there.
    pub fn start(path: &Path, width: u32) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(io_at(path))?;
        let mut header = Encoder::default();
        header.raw(MAGIC);
        header.u32(VERSION);
        header.u32(width);
        file.write_all(&header.0).map_err(io_at(path))?;
        file.sync_all().map_err(io_at(path))?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            width,
        })
    }

    /// Adds `records`, on disk before this returns.
    pub fn append(&mut self, records: &[Record]) -> Result<()> {
        let mut bytes = Encoder::default();
        for (hash, vector) in records {
            let at = bytes.0.len();
            bytes.raw(&hash.0);
            for value in vector {
                bytes.raw(&value.to_le_bytes());
            }
            let checksum = Digest::of(&bytes.0[at..]);
            bytes.raw(&checksum.0[..CHECKSUM_LEN]);
        }
        let path = &self.path;
        self.file.write_all(&bytes.0).map_err(io_at(path))?;
        self.file.sync_data().map_err(io_at(path))?;
        Ok(())
    }
}

/// The width in a journal header; `None` unless the header is whole and ours.
fn header_width(bytes: &[u8]) -> Option<u32> {
    let mut header = Decoder(bytes.get(..HEADER_LEN)?);
    if header.raw(MAGIC.len()).ok()? != MAGIC || header.u32().ok()? != VERSION {
        return None;
    }
    let width = header.u32().ok()?;
    (width > 0).then_some(width)
}

/// The embed hash and vector in one whole record, or `None` if its checksum
/// does not match or a value is not finite.
fn decode_record(record: &[u8], width: u32) -> Option<Record> {
    let (body, checksum) = record.split_at(HASH_LEN + 4 * width as usize);
    if *checksum != Digest::of(body).0[..CHECKSUM_LEN] {
        return None;
    }
    let hash = Digest(
        body[..HASH_LEN]
            .try_into()
            .expect("a record starts with the 32 bytes of its hash"),
    );
    Some((hash, decode_vector(&body[HASH_LEN..])?))
}

/// The little-endian `f32`s of `bytes`, or `None` if one is not finite.
fn decode_vector(bytes: &[u8]) -> Option<Vec<f32>> {
    let (words, _) = bytes.as_chunks::<4>();
    words
        .iter()
        .map(|word| f32::from_le_bytes(*word))
        .map(|value| (value.is_finite()).then_some(value))
        .collect()
}
