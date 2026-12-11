//! Content packs: a bundle's files, byte for byte, in one immutable file.
//!
//! ```text
//! "ARGPACK\0"  version u32  table length u64  table  file bytes...
//! ```
//!
//! The table lists each file's path, digest, size, and executable bit, sorted
//! by path, and its digest is the pack's id and file name. Opening a pack
//! checks the table against the id, and reading a file checks it against the
//! table, so altered content is refused without hashing the whole bundle on
//! every open.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use super::codec::{Decoder, Encoder, Malformed};
use super::error::{Result, StoreError, io_at};
use super::{Digest, files};

const MAGIC: &[u8; 8] = b"ARGPACK\0";
const VERSION: u32 = 1;
const HEADER_LEN: u64 = 20;

/// One bundle file on its way into or out of a pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackFile {
    /// Bundle-relative path with `/` separators.
    pub path: String,
    /// The exact file content.
    pub bytes: Vec<u8>,
    /// Whether the file is executable (skill scripts).
    pub executable: bool,
}

/// One file as a pack's table lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackEntry {
    /// Bundle-relative path with `/` separators.
    pub path: String,
    /// SHA-256 of the content: the value an integrity sidecar lists.
    pub digest: Digest,
    /// Content length in bytes.
    pub len: u64,
    /// Whether the file is executable.
    pub executable: bool,
    offset: u64,
}

/// What separates a pack from another version of its bundle, by path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackDiff {
    /// Paths the other version has and this pack lacks, in the listing's order.
    pub added: Vec<String>,
    /// Paths both have with different content, in this pack's order.
    pub changed: Vec<String>,
    /// Paths only this pack has, in its order.
    pub removed: Vec<String>,
}

/// An open pack. It stays readable after a newer version replaces it.
#[derive(Debug)]
pub struct Pack {
    id: Digest,
    path: PathBuf,
    entries: Vec<PackEntry>,
    file: Mutex<File>,
}

fn file_name(id: Digest) -> String {
    format!("{id}.pack")
}

impl Pack {
    /// Writes `files` as a pack in `dir` and returns its id. The finished file
    /// is read back and checked before it takes its name, and its name is
    /// durable before this returns. A sound pack already there is left alone;
    /// a damaged one is replaced. One that cannot be read for any other reason,
    /// such as a newer format, is reported and left alone too.
    pub(super) fn write(dir: &Path, mut files: Vec<PackFile>) -> Result<Digest> {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        check_paths(files.iter().map(|file| file.path.as_str()))?;
        let mut table = Encoder::default();
        table.u64(files.len() as u64);
        for file in &files {
            table.str(&file.path);
            table.raw(&Digest::of(&file.bytes).0);
            table.u64(file.bytes.len() as u64);
            table.u32(u32::from(file.executable));
        }
        let id = Digest::of(&table.0);
        match Self::open(dir, id).and_then(|pack| pack.verify()) {
            Ok(()) => return Ok(id),
            // Only damage is repaired. An I/O error says nothing about the
            // file, and a newer format is a newer argosy's to read.
            Err(StoreError::MissingPack { .. } | StoreError::Corrupt { .. }) => {}
            Err(error) => return Err(error),
        }
        let mut header = Encoder::default();
        header.raw(MAGIC);
        header.u32(VERSION);
        header.u64(table.0.len() as u64);
        let mut parts: Vec<&[u8]> = vec![&header.0, &table.0];
        parts.extend(files.iter().map(|file| file.bytes.as_slice()));
        files::write_atomic(dir, &file_name(id), &parts, |temp| {
            Self::open_at(temp, id)?.verify()
        })?;
        // A manifest must not list a pack whose name could be missing again
        // after a crash, so this flush is reported where the rename's was not.
        files::sync_dir(dir)?;
        Ok(id)
    }

    pub(super) fn open(dir: &Path, id: Digest) -> Result<Self> {
        match Self::open_at(&dir.join(file_name(id)), id) {
            Err(StoreError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                Err(StoreError::MissingPack { id })
            }
            result => result,
        }
    }

    fn open_at(path: &Path, id: Digest) -> Result<Self> {
        let corrupt = |reason: &str| StoreError::Corrupt {
            path: path.to_path_buf(),
            reason: reason.to_string(),
        };
        let mut file = File::open(path).map_err(io_at(path))?;
        let size = file.metadata().map_err(io_at(path))?.len();
        if size < HEADER_LEN {
            return Err(corrupt("truncated header"));
        }
        let mut header = [0u8; HEADER_LEN as usize];
        file.read_exact(&mut header).map_err(io_at(path))?;
        let mut header = Decoder(&header);
        let short = |_: Malformed| corrupt("truncated header");
        if header.raw(MAGIC.len()).map_err(short)? != MAGIC {
            return Err(corrupt("not a pack"));
        }
        let version = header.u32().map_err(short)?;
        if version != VERSION {
            return Err(StoreError::UnsupportedVersion {
                path: path.to_path_buf(),
                version,
            });
        }
        let table_len = header.u64().map_err(short)?;
        if table_len > size - HEADER_LEN {
            return Err(corrupt("truncated table"));
        }
        let mut table = vec![0u8; table_len as usize];
        file.read_exact(&mut table).map_err(io_at(path))?;
        if Digest::of(&table) != id {
            return Err(corrupt("file table does not match the pack id"));
        }
        let (entries, end) = decode_table(&table, HEADER_LEN + table_len)
            .map_err(|_| corrupt("unreadable file table"))?;
        if end != size {
            return Err(corrupt("wrong file size"));
        }
        // The digest proves nobody altered the table, not that it was safe.
        check_paths(entries.iter().map(|entry| entry.path.as_str()))?;
        Ok(Self {
            id,
            path: path.to_path_buf(),
            entries,
            file: Mutex::new(file),
        })
    }

    /// The pack's id: equal ids mean equal files.
    pub fn id(&self) -> Digest {
        self.id
    }

    /// The pack file on disk, to name in errors; the files themselves are
    /// read through the pack.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The files in the pack, sorted by path.
    pub fn entries(&self) -> &[PackEntry] {
        &self.entries
    }

    /// The table entry at `path`.
    pub fn entry(&self, path: &str) -> Option<&PackEntry> {
        self.entries
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
            .ok()
            .map(|index| &self.entries[index])
    }

    /// The content at `path`, checked against its digest.
    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        let entry = self.entry(path).ok_or_else(|| StoreError::NotFound {
            path: path.to_string(),
        })?;
        self.read_entry(entry)
    }

    fn read_entry(&self, entry: &PackEntry) -> Result<Vec<u8>> {
        // Opening checked that every entry lies within the file.
        let mut bytes = vec![0u8; entry.len as usize];
        {
            let mut file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
            file.seek(SeekFrom::Start(entry.offset))
                .and_then(|_| file.read_exact(&mut bytes))
                .map_err(io_at(&self.path))?;
        }
        if Digest::of(&bytes) != entry.digest {
            return Err(StoreError::Corrupt {
                path: self.path.clone(),
                reason: format!("`{}` does not match its digest", entry.path),
            });
        }
        Ok(bytes)
    }

    /// Every file, checked.
    pub fn read_all(&self) -> Result<Vec<PackFile>> {
        self.entries
            .iter()
            .map(|entry| {
                Ok(PackFile {
                    path: entry.path.clone(),
                    bytes: self.read_entry(entry)?,
                    executable: entry.executable,
                })
            })
            .collect()
    }

    /// Checks every file against its digest.
    pub fn verify(&self) -> Result<()> {
        self.entries
            .iter()
            .try_for_each(|entry| self.read_entry(entry).map(drop))
    }

    /// Compares this pack with another version of the bundle, given as each
    /// path's digest: exactly what an integrity sidecar lists. Reads no content.
    ///
    /// A sidecar does not list itself, so leave it out of both sides.
    pub fn diff(&self, other: &BTreeMap<String, Digest>) -> PackDiff {
        let mut diff = PackDiff::default();
        for entry in &self.entries {
            match other.get(&entry.path) {
                None => diff.removed.push(entry.path.clone()),
                Some(digest) if *digest != entry.digest => diff.changed.push(entry.path.clone()),
                Some(_) => {}
            }
        }
        diff.added = other
            .keys()
            .filter(|path| self.entry(path).is_none())
            .cloned()
            .collect();
        diff
    }

    /// Writes the bundle out as ordinary files in `dest`, which must not exist.
    /// This is how a person, git, or a skill script gets real files back.
    pub fn export(&self, dest: &Path) -> Result<()> {
        fs::create_dir(dest).map_err(io_at(dest))?;
        for file in self.read_all()? {
            write_file(&dest.join(&file.path), &file.bytes, file.executable)?;
        }
        Ok(())
    }
}

/// Writes one exported file, with its execute bit. The parent directories are
/// created; the file itself must not exist.
///
/// `create_new` is the backstop for two names that fold together on a
/// case-insensitive disk, which `check_paths` refuses: they must fail, not
/// merge.
pub(super) fn write_file(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_at(parent))?;
    }
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if executable {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o777);
    }
    #[cfg(not(unix))]
    let _ = executable;
    options
        .open(path)
        .and_then(|mut out| io::Write::write_all(&mut out, bytes))
        .map_err(io_at(path))
}

/// The entries, and where the last one's content must end.
fn decode_table(
    table: &[u8],
    mut offset: u64,
) -> std::result::Result<(Vec<PackEntry>, u64), Malformed> {
    let mut table = Decoder(table);
    let mut entries = Vec::new();
    for _ in 0..table.u64()? {
        let path = table.str()?;
        let digest = Digest(table.array()?);
        let len = table.u64()?;
        let executable = match table.u32()? {
            0 => false,
            1 => true,
            _ => return Err(Malformed),
        };
        entries.push(PackEntry {
            path,
            digest,
            len,
            executable,
            offset,
        });
        offset = offset.checked_add(len).ok_or(Malformed)?;
    }
    table.finish()?;
    Ok((entries, offset))
}

/// Requires sorted, unique, plain relative paths that can coexist on disk: no
/// path may also be another's directory, and no file may differ from another
/// name only by case, which macOS and Windows read as the same file.
fn check_paths<'a>(paths: impl Iterator<Item = &'a str>) -> Result<()> {
    // Every name as a case-insensitive disk sees it, files apart from
    // directories: `A/x` beside `a/y` is one directory there, not a lost file.
    let (mut files, mut dirs): (HashSet<Cow<'a, str>>, HashSet<Cow<'a, str>>) =
        (HashSet::new(), HashSet::new());
    let mut last: Option<&str> = None;
    for path in paths {
        let plain = path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\\', ':', '\0']));
        if !plain || last.is_some_and(|last| last >= path) {
            return Err(StoreError::InvalidPath {
                path: path.to_string(),
            });
        }
        let clash = || StoreError::InvalidPath {
            path: path.to_string(),
        };
        let name = fold(path);
        if files.contains(&name) || dirs.contains(&name) {
            return Err(clash());
        }
        files.insert(name);
        for (at, _) in path.match_indices('/') {
            let dir = fold(&path[..at]);
            if files.contains(&dir) {
                return Err(clash());
            }
            dirs.insert(dir);
        }
        last = Some(path);
    }
    Ok(())
}

/// `path` in lowercase, the usual case needing no second string.
fn fold(path: &str) -> Cow<'_, str> {
    if path.is_ascii() && !path.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(path.to_lowercase())
    }
}
