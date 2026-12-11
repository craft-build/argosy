//! The opened bundle: structural validation and concept access.
//!
//! An argosy is read the same way from a directory and from a pack in the
//! store ([`Source`]); everything here asks the source and never joins a
//! path onto a root.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use semver::Version;

use crate::concept::{Concept, ConceptId};
use crate::error::{Error, IoSnafu, NotAnArgosySnafu, Result};
use crate::store::{Pack, PackFile};
use snafu::ResultExt;

use super::manifest::{Manifest, is_safe_bundle_name, is_safe_component, scalar_str};
use super::namespace::Namespace;
use super::source::{BundleFiles, EntryKind, Source, error_path};
use super::validation::{Finding, Severity, ValidationReport};
use super::walk::WalkEntry;

/// The requirement ID used to report an unparseable or untyped concept under
/// a reserved namespace; `skill/` has no such requirement, so its findings
/// carry no ID.
fn ns_conformance_id(ns: &str) -> Option<&'static str> {
    match ns {
        "document" => Some("DOC-1"),
        "memory" => Some("MEM-1"),
        "styleguide" => Some("STG-1"),
        _ => None,
    }
}

/// The root manifest's path, relative to the bundle root.
const MANIFEST: &str = "argosy.md";

/// A successfully opened argosy bundle. Opening implies the hard
/// requirements hold; soft findings still require [`Argosy::validate`].
#[derive(Debug)]
pub struct Argosy {
    source: Source,
    manifest: Manifest,
}

impl Argosy {
    /// Opens the bundle rooted at `path`.
    ///
    /// Errors only on hard failures; everything else surfaces via
    /// [`Argosy::validate`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let root = path.as_ref();
        let location = root.to_path_buf();

        let meta = fs::metadata(root).context(IoSnafu {
            path: root.to_path_buf(),
        })?;
        if !meta.is_dir() {
            return NotAnArgosySnafu {
                path: location,
                reason: "not a directory".to_string(),
            }
            .fail();
        }

        let source = Source::directory(root);
        let not_a_manifest = |reason: &str| {
            NotAnArgosySnafu {
                path: location.clone(),
                reason: reason.to_string(),
            }
            .fail()
        };
        // Reads never follow symlinks: a symlinked root manifest could
        // live outside the bundle, so it is refused like a missing one.
        let kind = source.kind(Path::new(MANIFEST));
        match kind {
            Some(EntryKind::File) => {}
            Some(EntryKind::Symlink) => {
                return not_a_manifest(
                    "root `argosy.md` is a symlink; bundle content must live inside the \
                     bundle (STR-2)",
                );
            }
            _ => return not_a_manifest("no `argosy.md` manifest at the bundle root (STR-2)"),
        }
        Self::from_source(source, location)
    }

    /// Opens the bundle whose files `pack` holds.
    ///
    /// Same hard failures as [`Argosy::open`]; the path in a `NotAnArgosy`
    /// error is the pack file.
    pub fn from_pack(pack: Pack) -> Result<Self> {
        let location = pack.path().to_path_buf();
        Self::from_source(Source::Pack(pack), location)
    }

    fn from_source(source: Source, location: PathBuf) -> Result<Self> {
        let manifest = Self::read_manifest(&source, &location)?;
        Ok(Self { source, manifest })
    }

    /// The root manifest of the bundle `files` holds, under the checks that
    /// make a directory or a pack an argosy at all (the hard failures of
    /// [`Argosy::open`]). `location` names the bundle in errors. Lets a reader
    /// that holds a pack learn what it is without opening the bundle twice.
    pub(crate) fn read_manifest(files: &impl BundleFiles, location: &Path) -> Result<Manifest> {
        let not_a_manifest = |reason: String| {
            NotAnArgosySnafu {
                path: location.to_path_buf(),
                reason,
            }
            .fail()
        };
        let Some(bytes) = files.read(Path::new(MANIFEST))? else {
            return not_a_manifest("no `argosy.md` manifest at the bundle root (STR-2)".into());
        };
        let concept = Concept::from_bytes(&bytes, MANIFEST)?;
        if concept.frontmatter().is_empty() {
            return not_a_manifest("root `argosy.md` has no frontmatter (STR-4)".into());
        }
        if !concept
            .concept_type()
            .is_some_and(|t| t.trim() == Manifest::TYPE)
        {
            return not_a_manifest(format!(
                "root `argosy.md` has type {:?}, expected {:?} (STR-5)",
                concept.concept_type().unwrap_or("<none>"),
                Manifest::TYPE,
            ));
        }

        // Manifest-field errors hard-fail as `NotAnArgosy` so callers classify
        // "not an argosy" by one variant; they still surface via `validate()`.
        Manifest::parse(&concept).map_err(|e| {
            NotAnArgosySnafu {
                path: location.to_path_buf(),
                reason: e.to_string(),
            }
            .build()
        })
    }

    /// Validates the bundle rooted at `path`.
    ///
    /// Works on any directory — even one [`Argosy::open`] would refuse — and
    /// never rejects an argosy over a declared version.
    pub fn validate(path: impl AsRef<Path>) -> ValidationReport {
        Self::validate_files(&Source::directory(path.as_ref()))
    }

    /// Validates the bundle held in `pack`, as [`Argosy::validate`] does a
    /// directory: it works on a pack [`Argosy::from_pack`] would refuse.
    pub fn validate_pack(pack: &Pack) -> ValidationReport {
        Self::validate_files(pack)
    }

    /// Validates this opened bundle, as [`Argosy::validate`] does a
    /// directory: whichever form it was opened from.
    pub fn validate_opened(&self) -> ValidationReport {
        Self::validate_files(self.source())
    }

    /// Validates the bundle a set of files would make, before they are
    /// stored: what an import runs on the bundle as it would be left.
    pub(crate) fn validate_staged(files: &[PackFile]) -> ValidationReport {
        Self::validate_files(&crate::bundle::Staged(files))
    }

    fn validate_files(files: &impl BundleFiles) -> ValidationReport {
        let mut report = ValidationReport::default();

        let walk = files.walk(Path::new(""));
        let (unreadable, entries) = (walk.unreadable, walk.entries);
        // An unreadable root ends validation outright; deeper unreadable
        // directories become targeted errors and the other checks still run.
        if let Some((_, e)) = unreadable.iter().find(|(p, _)| p.as_os_str().is_empty()) {
            // Only a directory can be unreadable; a pack has no directories to fail.
            let root = files.root().map_or_else(
                || "<pack>".to_string(),
                |root| format!("`{}`", root.display()),
            );
            report.push(Finding::new(
                Severity::Error,
                Some("STR-1"),
                None,
                format!("bundle root {root} is not a readable directory: {e}"),
            ));
            return report;
        }
        for (path, e) in &unreadable {
            report.push(Finding::new(
                Severity::Error,
                Some("STR-1"),
                Some(path.clone()),
                format!("directory could not be read: {e}"),
            ));
        }

        Self::validate_manifest(files, &entries, &mut report);
        Self::validate_namespaces(&entries, &mut report);
        Self::validate_concepts(files, &entries, &mut report);
        // Namespace contracts; unreadable directories are already reported above.
        for finding in crate::skill::validate(files) {
            report.push(finding);
        }
        for finding in crate::styleguide::validate(files) {
            report.push(finding);
        }
        report
    }

    /// Root manifest checks plus `SHOULD` fields as warnings.
    fn validate_manifest(
        files: &impl BundleFiles,
        entries: &[WalkEntry],
        report: &mut ValidationReport,
    ) {
        // `argosy.md` below the root is forbidden, whatever it contains.
        for entry in entries
            .iter()
            .filter(|e| !e.is_dir && e.rel.file_name() == Some(std::ffi::OsStr::new(MANIFEST)))
        {
            if entry.rel != Path::new(MANIFEST) {
                report.push(Finding::new(
                    Severity::Error,
                    Some("STR-3"),
                    Some(entry.rel.clone()),
                    "`argosy.md` is reserved for the root manifest and must not \
                     appear anywhere below it (also `STR-4`/`STR-11`)",
                ));
            }
        }

        let manifest_rel = PathBuf::from(MANIFEST);
        let present = entries.iter().any(|e| !e.is_dir && e.rel == manifest_rel);
        if !present {
            report.push(Finding::new(
                Severity::Error,
                Some("STR-2"),
                None,
                "no `argosy.md` manifest at the bundle root",
            ));
            return;
        }
        // Refused as in `open`: reading through the symlink could pull in outside content.
        if entries
            .iter()
            .any(|e| !e.is_dir && e.is_symlink && e.rel == manifest_rel)
        {
            report.push(Finding::new(
                Severity::Error,
                Some("STR-2"),
                Some(manifest_rel),
                "root `argosy.md` is a symlink; bundle content must live inside the bundle",
            ));
            return;
        }

        let concept = match files.read(&manifest_rel) {
            Err(e) => {
                report.push(Finding::new(
                    Severity::Error,
                    Some("STR-4"),
                    Some(manifest_rel),
                    format!("root `argosy.md` could not be read: {e}"),
                ));
                return;
            }
            Ok(None) => {
                report.push(Finding::new(
                    Severity::Error,
                    Some("STR-4"),
                    Some(manifest_rel),
                    "root `argosy.md` could not be read",
                ));
                return;
            }
            Ok(Some(bytes)) => match Concept::from_bytes(&bytes, &manifest_rel) {
                Ok(concept) => concept,
                Err(e) => {
                    report.push(Finding::new(
                        Severity::Error,
                        Some("STR-4"),
                        Some(manifest_rel),
                        format!("root `argosy.md` failed to parse as a concept: {e}"),
                    ));
                    return;
                }
            },
        };

        if concept.frontmatter().is_empty() {
            report.push(Finding::new(
                Severity::Error,
                Some("STR-4"),
                Some(manifest_rel),
                "root `argosy.md` has no frontmatter, so it is not an OKF concept",
            ));
            return;
        }

        if !concept
            .concept_type()
            .is_some_and(|t| t.trim() == Manifest::TYPE)
        {
            report.push(Finding::new(
                Severity::Error,
                Some("STR-5"),
                Some(manifest_rel.clone()),
                format!(
                    "root `argosy.md` has type {:?}, expected {:?}",
                    concept.concept_type().unwrap_or("<none>"),
                    Manifest::TYPE,
                ),
            ));
        }

        // `name` and `argosy_version` are required; the other two are recommended.
        if concept
            .frontmatter_str("name")
            .is_none_or(|n| n.trim().is_empty())
        {
            report.push(Finding::new(
                Severity::Error,
                Some("STR-5"),
                Some(manifest_rel.clone()),
                "manifest must declare a non-empty `name` field (§4.2)",
            ));
        } else if let Some(name) = concept.frontmatter_str("name").map(str::trim)
            && !is_safe_bundle_name(name)
        {
            // `Manifest::parse` refuses the same names, so `validate` must
            // report them — a conformant bundle always opens.
            report.push(Finding::new(
                Severity::Error,
                Some("STR-5"),
                Some(manifest_rel.clone()),
                format!(
                    "manifest `name` `{name}` is outside the URI charset [A-Za-z0-9._-]; \
                     the name appears in argosy:// URIs, so the argosy cannot be opened \
                     as named (§4.2)"
                ),
            ));
        }
        match concept.get("argosy_version").and_then(scalar_str) {
            None => report.push(Finding::new(
                Severity::Error,
                Some("STR-5"),
                Some(manifest_rel.clone()),
                "manifest must declare an `argosy_version` field (§4.2)",
            )),
            Some(v) if Version::parse(v.trim()).is_err() => {
                report.push(Finding::new(
                    Severity::Error,
                    Some("STR-5"),
                    Some(manifest_rel.clone()),
                    format!("manifest `argosy_version` `{v}` is not valid semver"),
                ));
            }
            Some(_) => {}
        }
        // SHOULD-level fields carry no requirement ID; the finding labels the section.
        if concept.get("okf_version").is_none() {
            report.push(Finding::new(
                Severity::Warning,
                Some("§4.2"),
                Some(manifest_rel.clone()),
                "manifest SHOULD declare the `okf_version` it targets (§4.2)",
            ));
        }
        if concept
            .frontmatter_str("description")
            .is_none_or(str::is_empty)
        {
            report.push(Finding::new(
                Severity::Warning,
                Some("§4.2"),
                Some(manifest_rel),
                "manifest SHOULD declare a `description` (§4.2)",
            ));
        }
    }

    /// Top-level layout checks: reserved names must be directories (not
    /// files), `memory/` presence is noted, and reserved filenames must not
    /// be used as directory names.
    fn validate_namespaces(entries: &[WalkEntry], report: &mut ValidationReport) {
        for entry in entries {
            let mut components = entry.rel.components();
            let first = components.next();
            let depth_one = components.next().is_none();

            if entry.is_dir {
                let name = entry.rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if Namespace::RESERVED_FILENAMES.contains(&name) {
                    report.push(Finding::new(
                        Severity::Error,
                        Some("STR-11"),
                        Some(entry.rel.clone()),
                        format!(
                            "directory `{name}/` collides with the reserved filename `{name}` (§4.4)"
                        ),
                    ));
                }
            } else if depth_one && let Some(std::path::Component::Normal(name)) = first {
                let name = name.to_string_lossy();
                if Namespace::RESERVED.contains(&name.as_ref()) {
                    report.push(Finding::new(
                        Severity::Error,
                        Some("STR-7"),
                        Some(entry.rel.clone()),
                        format!(
                            "`{name}` is a reserved namespace name and must appear as a \
                             top-level directory, not a file"
                        ),
                    ));
                }
            }
        }

        let memory_present = entries
            .iter()
            .any(|e| e.is_dir && e.rel == Path::new("memory"));
        if memory_present {
            report.push(Finding::new(
                Severity::Info,
                Some("STR-9"),
                Some(PathBuf::from("memory")),
                "`memory/` present: fine for a local argosy; on imported argosys \
                 its content is read-only (MUL-3, enforced by the import layer)",
            ));
        }
    }

    /// Generic OKF concept conformance (`type` present) for `.md` files under
    /// the reserved namespaces, skipping listing/history files and nested
    /// `argosy.md`.
    fn validate_concepts(
        files: &impl BundleFiles,
        entries: &[WalkEntry],
        report: &mut ValidationReport,
    ) {
        for entry in entries {
            if entry.is_dir || entry.rel.extension() != Some(std::ffi::OsStr::new("md")) {
                continue;
            }
            let Some(std::path::Component::Normal(ns)) = entry.rel.components().next() else {
                continue;
            };
            let ns = ns.to_string_lossy();
            if !Namespace::RESERVED.contains(&ns.as_ref()) {
                continue;
            }
            let name = entry.rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if Namespace::is_listing_file(name) || name == MANIFEST {
                continue;
            }
            let id = ns_conformance_id(&ns);
            // Symlinked concepts are invisible to listing and the index;
            // validation makes that visible instead of silently dropping it.
            if entry.is_symlink {
                report.push(Finding::new(
                    Severity::Error,
                    id,
                    Some(entry.rel.clone()),
                    "concept is a symlink; bundle content must live inside the bundle, \
                     so listing and the index skip it",
                ));
                continue;
            }
            match files
                .read(&entry.rel)
                .and_then(|bytes| read_required(files, &entry.rel, bytes))
                .and_then(|bytes| Concept::from_bytes(&bytes, &entry.rel))
            {
                Err(e) => report.push(Finding::new(
                    Severity::Error,
                    id,
                    Some(entry.rel.clone()),
                    format!("concept failed to parse: {e}"),
                )),

                Ok(concept) if !concept.is_okf_conformant() => report.push(Finding::new(
                    Severity::Error,
                    id,
                    Some(entry.rel.clone()),
                    "concept has no frontmatter `type` (OKF concept conformance)",
                )),
                Ok(_) => {}
            }
        }
    }

    /// The bundle root this handle was opened from, when it reads a
    /// directory; `None` for a bundle held in a pack. Reading goes through
    /// [`Argosy::read`], never through this.
    pub fn root(&self) -> Option<&Path> {
        self.source.root()
    }

    /// The parsed root manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The bundle's files, for the crate's other readers.
    pub(crate) fn source(&self) -> &Source {
        &self.source
    }

    /// The content of the regular file at `rel`, a bundle-relative path:
    /// `None` unless a plain file sits there, reached through no symlink.
    pub fn read(&self, rel: impl AsRef<Path>) -> Result<Option<Vec<u8>>> {
        self.source.read(rel.as_ref())
    }

    /// True iff a plain file sits at `rel`, reached through no symlink.
    pub fn is_file(&self, rel: impl AsRef<Path>) -> bool {
        self.source.kind(rel.as_ref()) == Some(EntryKind::File)
    }

    /// True iff `namespace` is present as a real directory: for a pack,
    /// iff any file lives under it. Unsafe custom names are refused, not joined.
    pub fn has_namespace(&self, namespace: &Namespace) -> bool {
        if let Namespace::Custom(name) = namespace
            && !is_safe_component(name)
        {
            return false;
        }
        self.source.kind(Path::new(namespace.as_dir_name())) == Some(EntryKind::Dir)
    }

    /// All namespaces actually present: reserved first (in [`Namespace::RESERVED`]
    /// order), then custom directories sorted by name.
    pub fn namespaces_present(&self) -> Vec<Namespace> {
        let mut present: Vec<Namespace> = Namespace::RESERVED
            .iter()
            .filter(|name| self.source.kind(Path::new(name)) == Some(EntryKind::Dir))
            .map(|name| Namespace::from_dir_name(name))
            .collect();

        // A read error only loses the custom list; the reserved ones still stand.
        let mut custom: Vec<String> = self
            .source
            .read_dir(Path::new(""))
            .map(|entries| {
                entries
                    .into_iter()
                    .filter(|(_, kind)| *kind == EntryKind::Dir)
                    .filter_map(|(name, _)| name.into_string().ok())
                    .filter(|name| !Namespace::RESERVED.contains(&name.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        custom.sort();
        present.extend(custom.into_iter().map(|n| Namespace::from_dir_name(&n)));
        present
    }

    /// Every concept under `namespace` as `(id, concept)` pairs sorted by
    /// [`ConceptId`], excluding OKF listing/history files and `.argosy/`;
    /// an absent namespace yields an empty vec.
    pub fn concepts(&self, namespace: &Namespace) -> Result<Vec<(ConceptId, Concept)>> {
        if !self.has_namespace(namespace) {
            return Ok(Vec::new());
        }
        let rel = Path::new(namespace.as_dir_name());
        let walk = self.source.walk(rel);
        // Any read failure under this namespace is a hard error for listing.
        if let Some((path, source)) = walk.unreadable.into_iter().next() {
            return Err(Error::Io {
                path: error_path(&self.source, &path),
                source,
            });
        }

        let mut out = Vec::new();
        for entry in walk.entries.iter().filter(|e| {
            !e.is_dir && !e.is_symlink && e.rel.extension() == Some(std::ffi::OsStr::new("md"))
        }) {
            let name = entry.rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if Namespace::is_listing_file(name) {
                continue;
            }
            let id = ConceptId::try_from(entry.rel.as_path())?;
            let bytes = self.source.read(&entry.rel)?;
            let concept =
                Concept::from_bytes(&read_required(&self.source, &entry.rel, bytes)?, &entry.rel)?;
            out.push((id, concept));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
}

/// The bytes of a file the walk listed, which therefore exists; a pack that
/// cannot produce them is damaged.
fn read_required(files: &impl BundleFiles, rel: &Path, bytes: Option<Vec<u8>>) -> Result<Vec<u8>> {
    bytes.ok_or_else(|| Error::Io {
        path: error_path(files, rel),
        source: io::ErrorKind::NotFound.into(),
    })
}
