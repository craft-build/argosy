//! Distribution packaging, bundle integrity, and Craft YAML styleguide import.
//!
//! [`package`] excludes `memory/` unconditionally and `.argosy/` only under
//! [`PackageOptions::include_index`].

use std::path::Path;

mod archive;
mod import;
mod payload;

#[cfg(test)]
mod tests;

pub use archive::{bundle_content_hash, package, validate_integrity};
pub use import::{ImportReport, import_styleguide_yaml, import_styleguide_yaml_stored};
pub use payload::pack_files;

/// The integrity sidecar every package emits.
pub const INTEGRITY_FILENAME: &str = "argosy-integrity.txt";

/// Whether the integrity sidecar is present in `argosy_root` as a regular
/// file.
///
/// Symlinks count as absent: a symlinked sidecar is in attacker-reachable
/// space and must never be followed.
pub(crate) fn sidecar_is_regular_file(argosy_root: &Path) -> bool {
    std::fs::symlink_metadata(argosy_root.join(INTEGRITY_FILENAME))
        .is_ok_and(|meta| meta.file_type().is_file())
}

/// How [`package`] materializes the distributable bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PackageFormat {
    /// A plain directory tree, the artifact you would commit to git.
    #[default]
    Directory,
    /// A gzipped tar archive (`.tar.gz`).
    TarGz,
}

/// Knobs for [`package`].
#[derive(Debug, Clone, Default)]
pub struct PackageOptions {
    /// Ship `.argosy/` as a precomputed index cache; off by default because it is rebuildable.
    /// A pack holds no index; the report carries a warning instead.
    pub include_index: bool,
    /// The materialization format.
    pub format: PackageFormat,
}

/// The outcome of a [`package`] run.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PackageReport {
    /// Manifest name of the packaged argosy (printed by the CLI).
    pub name: String,
    /// Manifest `argosy_version` of the packaged argosy.
    pub argosy_version: semver::Version,
    /// Bundle files copied (excluding the integrity sidecar).
    pub files_copied: usize,
    /// True iff a root `memory/` directory existed at the source and was excluded.
    pub memory_excluded: bool,
    /// Non-fatal observations; always carries a warning when
    /// [`PackageReport::memory_excluded`] is true.
    pub warnings: Vec<String>,
}
