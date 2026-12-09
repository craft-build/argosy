//! Directory and tar.gz materialization, the content hash, and sidecar validation.

use std::fs;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use snafu::ResultExt;

use crate::bundle::{Argosy, BundleFiles, Source, error_path};
use crate::error::{
    Error, IntegrityMismatchSnafu, IoSnafu, NotAnArgosySnafu, Result, ValidationSnafu,
};
use crate::hash::{hex, sha256_hex};

use super::payload::{
    INDEX_DIR, MEMORY_DIR, collect_payload, copied_files, integrity_text, posix, read_bundle_file,
    staging_path,
};
use super::{INTEGRITY_FILENAME, PackageFormat, PackageOptions, PackageReport};

/// Copies `source` to `dest` for distribution; `dest` must be empty for
/// [`PackageFormat::Directory`] and lie outside the source bundle.
///
/// Both formats stage and rename on success, so a mid-copy failure leaves
/// no partial tree or truncated archive. The source is read the same way
/// from a directory and from a pack.
pub fn package(source: &Argosy, dest: &Path, options: &PackageOptions) -> Result<PackageReport> {
    let files = source.source();

    // Refuse to package a bundle into itself: Directory mode would mutate
    // the source; TarGz would truncate a payload file mid-copy. Only a
    // directory can hold its own destination.
    if let Some(root) = files.root() {
        let canonical_root = fs::canonicalize(root).context(IoSnafu {
            path: root.to_path_buf(),
        })?;
        let canonical_dest = if dest.exists() {
            fs::canonicalize(dest).context(IoSnafu {
                path: dest.to_path_buf(),
            })?
        } else {
            let parent = dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let parent = fs::canonicalize(parent).context(IoSnafu {
                path: parent.to_path_buf(),
            })?;
            match dest.file_name() {
                Some(name) => parent.join(name),
                None => parent,
            }
        };
        if canonical_dest.starts_with(&canonical_root) {
            return ValidationSnafu {
                reason: format!(
                    "packaging destination `{}` lies inside the source bundle `{}`",
                    dest.display(),
                    root.display()
                ),
            }
            .fail();
        }
    }

    // The memory/ exclusion is unconditional; the probe only makes it visible in the report.
    let memory_excluded = files.kind(Path::new(MEMORY_DIR)).is_some();
    #[cfg(feature = "default-index")]
    if options.include_index
        && let Some(root) = files.root()
    {
        crate::index::sqlite::checkpoint_wal(&root.join(INDEX_DIR).join("index.db"))?;
    }

    let payload = collect_payload(files, options.include_index)?;
    let integrity = integrity_text(&payload);

    match options.format {
        PackageFormat::Directory => {
            if dest.exists()
                && (!dest.is_dir()
                    || fs::read_dir(dest)
                        .context(IoSnafu {
                            path: dest.to_path_buf(),
                        })?
                        .next()
                        .is_some())
            {
                return ValidationSnafu {
                    reason: format!(
                        "packaging destination `{}` already exists and is not an empty directory",
                        dest.display()
                    ),
                }
                .fail();
            }
            let staging = staging_path(dest);
            // A crashed run may leave a stale staging tree (PID reuse); never merge into it.
            let _ = fs::remove_dir_all(&staging);
            let result = (|staging: &Path| -> Result<()> {
                fs::create_dir_all(staging).context(IoSnafu {
                    path: staging.to_path_buf(),
                })?;
                for (rel, bytes, _) in &payload {
                    let out = staging.join(rel);
                    if let Some(parent) = out.parent() {
                        fs::create_dir_all(parent).context(IoSnafu {
                            path: parent.to_path_buf(),
                        })?;
                    }
                    fs::write(&out, bytes).context(IoSnafu { path: out })?;
                }
                fs::write(staging.join(INTEGRITY_FILENAME), &integrity).context(IoSnafu {
                    path: staging.join(INTEGRITY_FILENAME),
                })?;
                Ok(())
            })(&staging);
            if let Err(e) = result {
                let _ = fs::remove_dir_all(&staging);
                return Err(e);
            }
            // Commit: swap the staged tree into place. A full copy must not linger on failure.
            let result = (|staging: &Path| -> Result<()> {
                if dest.exists() {
                    // Verified empty above; remove so the rename can take over.
                    fs::remove_dir(dest).context(IoSnafu {
                        path: dest.to_path_buf(),
                    })?;
                }
                fs::rename(staging, dest).context(IoSnafu {
                    path: dest.to_path_buf(),
                })?;
                Ok(())
            })(&staging);
            if let Err(e) = result {
                let _ = fs::remove_dir_all(&staging);
                return Err(e);
            }
        }
        PackageFormat::TarGz => {
            // Never clobber an existing artifact (rename-over-existing also fails on Windows).
            if dest.exists() {
                return ValidationSnafu {
                    reason: format!(
                        "packaging destination `{}` already exists; refusing to overwrite it",
                        dest.display()
                    ),
                }
                .fail();
            }
            let staging = staging_path(dest);
            let result = (|staging: &Path| -> Result<()> {
                let file = fs::File::create(staging).context(IoSnafu {
                    path: staging.to_path_buf(),
                })?;
                let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
                let mut builder = tar::Builder::new(enc);
                for (rel, bytes, _) in &payload {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(bytes.len() as u64);
                    header.set_mode(0o644);
                    // mtime 0 (the GNU default) is a reproducibility choice: identical
                    // bundles produce byte-identical archives; epoch warnings are expected.
                    header.set_cksum();
                    builder
                        .append_data(&mut header, posix(rel), bytes.as_slice())
                        .context(IoSnafu {
                            path: error_path(files, rel),
                        })?;
                }
                let mut header = tar::Header::new_gnu();
                header.set_size(integrity.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, INTEGRITY_FILENAME, integrity.as_bytes())
                    .context(IoSnafu {
                        path: staging.to_path_buf(),
                    })?;
                builder.finish().context(IoSnafu {
                    path: staging.to_path_buf(),
                })?;
                let _file = builder
                    .into_inner()
                    .and_then(|enc| enc.finish())
                    .context(IoSnafu {
                        path: staging.to_path_buf(),
                    })?;
                Ok(())
            })(&staging);
            if let Err(e) = result {
                let _ = fs::remove_file(&staging);
                return Err(e);
            }
            // Commit; a failed rename must not leave the staged archive behind.
            let result = fs::rename(&staging, dest).context(IoSnafu {
                path: dest.to_path_buf(),
            });
            if let Err(e) = result {
                let _ = fs::remove_file(&staging);
                return Err(e);
            }
        }
    }

    let mut warnings = Vec::new();
    if memory_excluded {
        warnings.push(format!("{MEMORY_DIR}/ present and excluded from package"));
    }
    if options.include_index && files.root().is_none() {
        warnings.push(format!(
            "{INDEX_DIR}/ not packaged: the source is a pack, which holds no index, though \
             include_index was requested"
        ));
    }
    let manifest = source.manifest();
    Ok(PackageReport {
        name: manifest.name().to_string(),
        argosy_version: manifest.argosy_version().clone(),
        files_copied: payload.len(),
        memory_excluded,
        warnings,
    })
}

/// One SHA-256 over the ordered `(relative-path, file-hash)` pairs of
/// everything [`package`] would copy.
///
/// A change detector independent of `argosy_version` bumps and stable
/// across a packaged copy.
pub fn bundle_content_hash(argosy_root: &Path) -> Result<String> {
    if !argosy_root.join("argosy.md").is_file() {
        return NotAnArgosySnafu {
            path: argosy_root.to_path_buf(),
            reason: "no `argosy.md` manifest at the root".to_string(),
        }
        .fail();
    }
    let payload = collect_payload(&Source::directory(argosy_root), false)?;
    let mut hasher = Sha256::new();
    for (rel, _, hash) in &payload {
        hasher.update(posix(rel).as_bytes());
        hasher.update(b"\n");
        hasher.update(hash.as_bytes());
        hasher.update(b"\n");
    }
    Ok(hex(&hasher.finalize()))
}

/// Recomputes every hash in the bundle's integrity sidecar.
///
/// A missing sidecar, absent file, disagreeing hash, or unlisted bundle
/// file is an [`Error::IntegrityMismatch`]: the sidecar claims completeness.
pub fn validate_integrity(argosy_root: &Path) -> Result<()> {
    let sidecar_path = argosy_root.join(INTEGRITY_FILENAME);
    let text = match fs::read_to_string(&sidecar_path) {
        Ok(text) => text,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return IntegrityMismatchSnafu {
                path: sidecar_path.clone(),
                reason: "integrity sidecar missing".to_string(),
            }
            .fail();
        }
        Err(source) => {
            return Err(Error::Io {
                path: sidecar_path,
                source,
            });
        }
    };
    let canonical_root = fs::canonicalize(argosy_root).context(IoSnafu {
        path: argosy_root.to_path_buf(),
    })?;
    let files = Source::directory(argosy_root);
    // The sidecar lists `.argosy/**` only when the bundle ships an index.
    let has_index = argosy_root.join(INDEX_DIR).is_dir();
    let excluded: &[&str] = if has_index {
        &[MEMORY_DIR]
    } else {
        &[MEMORY_DIR, INDEX_DIR]
    };
    let mut listed: Vec<PathBuf> = Vec::new();
    for line in text.lines() {
        let Some((expected, rel)) = line.split_once("  ") else {
            return IntegrityMismatchSnafu {
                path: sidecar_path.clone(),
                reason: format!("malformed sidecar line `{line}`"),
            }
            .fail();
        };
        // The sidecar text is attacker-controlled: only plain non-empty relative paths
        // reach the filesystem here; `read_bundle_file`'s canonicalize
        // catches symlinked path components.
        if rel.is_empty()
            || Path::new(rel)
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return IntegrityMismatchSnafu {
                path: sidecar_path.clone(),
                reason: format!("sidecar path `{rel}` escapes the bundle root"),
            }
            .fail();
        }
        let rel = PathBuf::from(rel);
        let actual = sha256_hex(
            &read_bundle_file(argosy_root, &canonical_root, &rel, excluded).map_err(
                |e| match e {
                    Error::Io { path, source } if source.kind() == std::io::ErrorKind::NotFound => {
                        IntegrityMismatchSnafu {
                            path,
                            reason: "file listed in sidecar is missing".to_string(),
                        }
                        .build()
                    }
                    other => other,
                },
            )?,
        );
        if actual != expected {
            return IntegrityMismatchSnafu {
                path: argosy_root.join(&rel),
                reason: "content hash does not match sidecar".to_string(),
            }
            .fail();
        }
        listed.push(rel);
    }
    listed.sort();
    // The sidecar may legitimately omit `.argosy/**`; completeness follows disk contents.
    let actual = copied_files(&files, has_index)?;
    if listed != actual {
        return IntegrityMismatchSnafu {
            path: sidecar_path,
            reason: "sidecar file list does not match bundle contents".to_string(),
        }
        .fail();
    }
    Ok(())
}
