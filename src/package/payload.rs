//! Payload assembly: the file walk behind packaging, its filters, and the sidecar text.

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use snafu::ResultExt;

use crate::bundle::{BundleFiles, Source, error_path};
use crate::error::{Error, IoSnafu, Result, SymlinkEscapeSnafu, ValidationSnafu};
use crate::hash::sha256_hex;
use crate::store::PackFile;

use super::INTEGRITY_FILENAME;
/// The root namespace that never leaves the source.
pub(super) const MEMORY_DIR: &str = "memory";
/// The derivative index directory.
pub(super) const INDEX_DIR: &str = ".argosy";
/// Git's own state, never bundle content.
const GIT_DIR: &str = ".git";

/// The bundle-relative file paths [`package`] copies: everything except
/// `memory/` (first component only, so nested lookalikes survive) and
/// `.argosy/` unless `include_index`.
///
/// Unreadable directories are a hard error, never a silent drop.
pub(super) fn copied_files(files: &Source, include_index: bool) -> Result<Vec<PathBuf>> {
    let walk = files.walk(Path::new(""));
    if let Some((rel, source)) = walk.unreadable.into_iter().next() {
        return Err(Error::Io {
            path: error_path(files, &rel),
            source,
        });
    }
    let mut copied: Vec<PathBuf> = walk
        .entries
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.rel.clone())
        .filter(|rel| {
            rel.components().next() != Some(Component::Normal(OsStr::new(MEMORY_DIR)))
                // A root-level sidecar from a previous run is regenerated
                // content: excluding it keeps the hash stable across a copy.
                && rel != Path::new(INTEGRITY_FILENAME)
        })
        .collect();

    if include_index && let Some(root) = files.root() {
        let index_root = root.join(INDEX_DIR);
        if index_root.is_dir() {
            collect_files(&index_root, Path::new(INDEX_DIR), &mut copied)?;
        }
    }
    copied.sort();
    Ok(copied)
}

/// Recursively collects every regular file under `root.join(rel)` (used for `.argosy/`).
pub(super) fn collect_files(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(root)
        .context(IoSnafu {
            path: root.to_path_buf(),
        })?
        .collect::<std::io::Result<Vec<_>>>()
        .context(IoSnafu {
            path: root.to_path_buf(),
        })?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let rel = rel.join(entry.file_name());
        let ty = entry.file_type().context(IoSnafu { path: rel.clone() })?;
        if ty.is_dir() {
            collect_files(&entry.path(), &rel, out)?;
        } else if ty.is_file() || ty.is_symlink() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // SQLite WAL/SHM sidecars never enter the payload: the index is
            // checkpointed first, so the main file alone carries full state.
            if name.ends_with("-wal") || name.ends_with("-shm") {
                continue;
            }
            out.push(rel);
        }
    }
    Ok(())
}

/// Reads `root/rel`, resolving symlinks: a link is materialized as its
/// target's contents iff the canonical target stays within the canonical
/// bundle root, else packaging refuses. A link into one of `excluded`'s
/// namespaces is refused too, since the walk's filter is name-based.
///
/// A residual TOCTOU race is accepted against a caller-controlled workspace.
pub(super) fn read_bundle_file(
    root: &Path,
    canonical_root: &Path,
    rel: &Path,
    excluded: &[&str],
) -> Result<Vec<u8>> {
    let path = root.join(rel);
    // Canonicalize once and read the resolved path: a later symlink swap cannot redirect it.
    let target = fs::canonicalize(&path).context(IoSnafu { path: path.clone() })?;
    if !target.starts_with(canonical_root) {
        return SymlinkEscapeSnafu { path: path.clone() }.fail();
    }
    if target != canonical_root.join(rel)
        && let Some(first) = target
            .strip_prefix(canonical_root)
            .ok()
            .and_then(|inner| inner.components().next())
        && excluded
            .iter()
            .any(|namespace| first == Component::Normal(OsStr::new(namespace)))
    {
        return SymlinkEscapeSnafu { path }.fail();
    }
    fs::read(&target).context(IoSnafu { path: target })
}

/// Bundle-relative path rendered with `/` separators, for sidecar lines and
/// tar entry names that must read identically on any platform.
pub(super) fn posix(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

/// The namespaces a link may not alias into when packaging with `include_index`.
fn excluded_namespaces(include_index: bool) -> &'static [&'static str] {
    if include_index {
        &[MEMORY_DIR]
    } else {
        &[MEMORY_DIR, INDEX_DIR]
    }
}

/// Reads and hashes every file to be packaged in one pass, manifest first,
/// remaining paths sorted.
pub(super) fn collect_payload(
    files: &Source,
    include_index: bool,
) -> Result<Vec<(PathBuf, Vec<u8>, String)>> {
    let canonical_root = files
        .root()
        .map(|root| {
            fs::canonicalize(root).context(IoSnafu {
                path: root.to_path_buf(),
            })
        })
        .transpose()?;
    let mut payload: Vec<(PathBuf, Vec<u8>, String)> = copied_files(files, include_index)?
        .into_iter()
        .map(|rel| {
            let bytes = match (files, &canonical_root) {
                (Source::Directory(root), Some(canonical_root)) => read_bundle_file(
                    root,
                    canonical_root,
                    &rel,
                    excluded_namespaces(include_index),
                ),
                // A pack holds plain files only: nothing to resolve or refuse.
                _ => files.read(&rel)?.ok_or_else(|| Error::Io {
                    path: rel.clone(),
                    source: std::io::ErrorKind::NotFound.into(),
                }),
            }?;
            let hash = sha256_hex(&bytes);
            Ok((rel, bytes, hash))
        })
        .collect::<Result<_>>()?;
    payload.sort_by(|a, b| {
        let manifest_a = a.0 == Path::new("argosy.md");
        let manifest_b = b.0 == Path::new("argosy.md");
        manifest_b.cmp(&manifest_a).then_with(|| a.0.cmp(&b.0))
    });
    Ok(payload)
}

/// Every file of the bundle at `root`, as the store holds it.
///
/// Unlike [`package`](super::package()) this keeps `memory/`: for a local
/// argosy the store is the only copy. It skips the derivative `.argosy/` and
/// `.git/`. Links follow packaging's rule ([`read_bundle_file`]): one to a
/// file inside the bundle is stored as its target's content; one that
/// escapes, or lands in `memory/`, `.argosy/` or `.git/`, is refused, since
/// a package made from the pack could not tell an alias from the real thing.
/// A link the readers never see — to a missing target, or a directory — is
/// skipped. An unreadable directory, or a name a pack cannot carry verbatim
/// ([`pack_path`]), is an error.
pub fn pack_files(root: &Path) -> Result<Vec<PackFile>> {
    let files = Source::directory(root);
    let walk = files.walk(Path::new(""));
    if let Some((rel, source)) = walk.unreadable.into_iter().next() {
        return Err(Error::Io {
            path: root.join(rel),
            source,
        });
    }
    let canonical_root = fs::canonicalize(root).context(IoSnafu {
        path: root.to_path_buf(),
    })?;
    let mut out = Vec::new();
    for entry in walk.entries.iter().filter(|e| !e.is_dir) {
        if entry.is_symlink && stores_nothing(root, &canonical_root, &entry.rel) {
            continue;
        }
        let path = pack_path(&entry.rel)?;
        let bytes = read_bundle_file(
            root,
            &canonical_root,
            &entry.rel,
            &[MEMORY_DIR, INDEX_DIR, GIT_DIR],
        )?;
        out.push(PackFile {
            path,
            bytes,
            executable: is_executable(&root.join(&entry.rel)),
        });
    }
    Ok(out)
}

/// Whether the link at `root/rel` has no content of its own to store: its
/// target is missing, or is not a regular file inside the bundle. Readers
/// never see a link, and a directory it points at inside the bundle was
/// walked under its own name, so skipping it loses nothing, where a raw I/O
/// error would fail the whole conversion over a bundle `Argosy::open`
/// accepts. A link that escapes is not this one: it goes on to be refused.
fn stores_nothing(root: &Path, canonical_root: &Path, rel: &Path) -> bool {
    match fs::canonicalize(root.join(rel)) {
        Ok(target) => target.starts_with(canonical_root) && !target.is_file(),
        Err(_) => true,
    }
}

/// `rel` as a pack lists paths: `/`-separated text. Checked before anything
/// is rewritten, so a name the pack would silently change — one that is not
/// UTF-8, or holds a `\` where that is an ordinary byte rather than the
/// separator — is refused rather than stored under another name, ahead of
/// `Pack::write`, which never sees the original.
pub(super) fn pack_path(rel: &Path) -> Result<String> {
    let Some(text) = rel.to_str() else {
        return ValidationSnafu {
            reason: format!(
                "`{}` is not UTF-8, and a pack stores its paths as text",
                rel.to_string_lossy()
            ),
        }
        .fail();
    };
    if cfg!(windows) {
        return Ok(text.replace('\\', "/"));
    }
    if text.contains('\\') {
        return ValidationSnafu {
            reason: format!(
                "`{text}` contains a backslash, which a pack reads as a directory separator"
            ),
        }
        .fail();
    }
    Ok(text.to_string())
}

/// Whether `path`, or the file a link at it points at, carries any execute bit.
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// The sidecar text: one `sha256  <relative-path>` line per payload file.
pub(super) fn integrity_text(payload: &[(PathBuf, Vec<u8>, String)]) -> String {
    let mut out = String::new();
    for (rel, _, hash) in payload {
        out.push_str(&format!("{hash}  {}\n", posix(rel)));
    }
    out
}

/// A sibling path next to `dest` for failure-atomic staging: the artifact is
/// renamed over `dest` only on success.
pub(super) fn staging_path(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp-{}", std::process::id()));
    dest.with_file_name(name)
}
