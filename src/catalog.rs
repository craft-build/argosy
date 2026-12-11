//! The global catalog: a read-only index of every project the user's store
//! holds, built on demand by [`build`] from the store's manifests and
//! regenerated, never hand-edited.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use snafu::ResultExt;

use crate::bundle::{Argosy, Namespace};
use crate::concept::ConceptId;
use crate::error::{IoSnafu, Result};
use crate::index::{ChunkConfig, LEXICAL_ONLY_MODEL_ID};
use crate::pull;
use crate::skill::Skill;
use crate::store::imports::Scope;
use crate::store::{Digest, Origin, Store, specs};
use crate::styleguide::StyleguideRule;

/// The catalog file name under the state root: `<state>/README.md`.
pub const CATALOG_FILE: &str = "README.md";

/// Tunables for [`build`].
#[derive(Debug, Clone, Default)]
pub struct CatalogOptions {
    /// The model identity the current configuration builds vectors for, as
    /// `index status` reports it; the lexical-only one when it searches
    /// lexically. `None` reports which bundles have a segment without judging
    /// which model built it.
    pub expected_model_id: Option<String>,
    /// The chunking budget, so the segments judged are the ones a build would
    /// use.
    pub chunk_config: ChunkConfig,
}

impl CatalogOptions {
    /// Derives options from loaded user configuration.
    pub fn from_config(config: &crate::config::Config) -> Self {
        let lexical = config.index.search_mode == crate::config::SearchModeConfig::Lexical;
        // Resolved from configuration alone: `status` and the catalog must
        // never load a model or read credentials to learn the id.
        #[cfg(feature = "default-index")]
        let embedding = crate::index::animist::ProviderSpec::from_config(config, None)
            .ok()
            .map(|spec| spec.model_id());
        #[cfg(not(feature = "default-index"))]
        let embedding: Option<String> = None;
        Self {
            expected_model_id: if lexical {
                Some(LEXICAL_ONLY_MODEL_ID.to_string())
            } else {
                embedding
            },
            chunk_config: config.chunk_config(),
        }
    }

    /// The spec the current mode wants a segment built for, when the
    /// configuration says.
    fn wanted(&self) -> Option<Digest> {
        self.expected_model_id.as_ref().map(|model| {
            let (vectors, lexical) = specs(model, &self.chunk_config);
            if model == LEXICAL_ONLY_MODEL_ID {
                lexical.id()
            } else {
                vectors.id()
            }
        })
    }

    /// The lexical-only spec, which every mode can read.
    fn lexical(&self) -> Digest {
        specs("", &self.chunk_config).1.id()
    }
}

/// The generated global catalog.
#[derive(Debug, Clone, Serialize)]
pub struct Catalog {
    /// The state root the catalog describes.
    pub state_root: PathBuf,
    /// One entry per project the store holds, sorted by slug.
    pub projects: Vec<ProjectEntry>,
    /// Slots from before the store that still hold a local bundle and have no
    /// manifest in the store: each is brought over the first time its project
    /// is opened.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unmigrated: Vec<String>,
}

/// One project the store holds.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectEntry {
    /// The project's slug in the store, e.g. `craft-1a2b3c4d`.
    pub slug: String,
    /// The path-hash suffix of the slug (`1a2b3c4d`), or empty when the slug
    /// does not end in one.
    pub hash: String,
    /// The canonical project root recorded when the slot was created, if any.
    pub root: Option<PathBuf>,
    /// Whether [`ProjectEntry::root`] still exists on disk; `None` when no
    /// root was recorded.
    pub root_exists: Option<bool>,
    /// True iff a root was recorded and its directory is gone — the slot is
    /// a cleanup candidate.
    pub stale: bool,
    /// The writable local bundle, when one is present.
    pub local: Option<BundleInfo>,
    /// The project's read-only imports, sorted by checkout name.
    pub imports: Vec<BundleInfo>,
    /// The global (read-only) bundles, shared by every project.
    pub globals: Vec<BundleInfo>,
    /// Content counts across the local bundle, imports, and globals.
    pub contents: NamespaceCounts,
    /// The semantic index status for this project.
    pub index: IndexStatus,
    /// Concept ids defined by more than one active bundle in this project.
    pub duplicate_concepts: Vec<DuplicateConcept>,
    /// Why the project's manifest could not be read; the rest is left empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A single argosy bundle appearing in the catalog.
#[derive(Debug, Clone, Serialize)]
pub struct BundleInfo {
    /// The manifest name (the `argosy://` identity); the checkout name when
    /// the bundle does not open.
    pub name: String,
    /// The manifest description, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The pack file holding the bundle.
    pub pack: PathBuf,
    /// True for the writable local bundle; false for a read-only import.
    pub writable: bool,
    /// The bundle's own content version.
    pub argosy_version: String,
    /// Per-namespace content counts for this bundle.
    pub contents: NamespaceCounts,
    /// Present iff the pack fails its digest check or will not open as an
    /// argosy; it is excluded from every session but still listed, so the gap
    /// is visible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrity: Option<String>,
    /// Which index segment the bundle has, against the current configuration.
    pub index: Segment,
}

/// Which index segment a bundle has, against the current configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Segment {
    /// The one the mode wants: vectors for the configured model, or the
    /// lexical-only one when searching lexically.
    Current,
    /// Only the lexical-only segment: searchable by BM25, not by vectors.
    LexicalOnly,
    /// A segment built for another model or chunker: not served.
    Other,
    /// None.
    #[default]
    Missing,
}

/// Per-namespace concept counts; skills and styleguides count only
/// contract-satisfying entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct NamespaceCounts {
    /// Concepts under `document/`.
    pub documents: usize,
    /// Concepts under `memory/`.
    pub memories: usize,
    /// Contract-satisfying entries under `skill/`.
    pub skills: usize,
    /// Contract-satisfying rules under `styleguide/`.
    pub styleguides: usize,
}

impl NamespaceCounts {
    /// Merges `other` into `self`.
    fn add(&mut self, other: &NamespaceCounts) {
        self.documents += other.documents;
        self.memories += other.memories;
        self.skills += other.skills;
        self.styleguides += other.styleguides;
    }
}

/// A concept id defined by more than one active bundle in a project.
#[derive(Debug, Clone, Serialize)]
pub struct DuplicateConcept {
    /// The shared bundle-relative concept id (namespace prefix included).
    pub id: String,
    /// The manifest names of the bundles defining it, in precedence order.
    pub argosies: Vec<String>,
}

/// Semantic-index status for a project.
#[derive(Debug, Clone, Default, Serialize)]
pub struct IndexStatus {
    /// Whether any of the project's bundles has an index segment.
    pub present: bool,
    /// Bundles the project lists.
    pub bundles: usize,
    /// Bundles with the segment the current mode wants.
    pub indexed: usize,
    /// Bundles with only the lexical-only segment.
    pub lexical_only: usize,
    /// Bundles whose segments were built for another model or chunker.
    pub other: usize,
    /// The model identity the current configuration expects, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_model_id: Option<String>,
    /// When the newest segment was written, as seconds since the Unix epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_indexed_secs: Option<u64>,
}

impl IndexStatus {
    /// A short human label for the index state.
    fn label(&self) -> String {
        if !self.present {
            return "absent".to_string();
        }
        if self.expected_model_id.is_none() {
            return format!(
                "present ({} of {} bundle(s) indexed)",
                self.indexed, self.bundles
            );
        }
        if self.indexed == self.bundles {
            return format!("current ({} bundle(s))", self.bundles);
        }
        let missing = self.bundles - self.indexed - self.lexical_only - self.other;
        let mut why = Vec::new();
        for (count, what) in [
            (self.lexical_only, "lexical-only"),
            (self.other, "built for another model or chunker"),
            (missing, "unindexed"),
        ] {
            if count > 0 {
                why.push(format!("{count} {what}"));
            }
        }
        format!(
            "stale ({} of {} bundle(s) current: {}; `index build` brings them up)",
            self.indexed,
            self.bundles,
            why.join(", ")
        )
    }
}

/// A listed bundle plus the concept ids it defines, for duplicate detection.
struct Scanned {
    info: BundleInfo,
    ids: Vec<ConceptId>,
}

/// Builds the catalog of the store under `state_root`: every project its
/// manifests list, with each bundle read from its pack. Read-only, and a
/// damaged pack or unreadable manifest is reported in its entry rather than
/// failing the whole catalog.
pub fn build(state_root: &Path, options: &CatalogOptions) -> Result<Catalog> {
    let store = Store::existing(state_root)?;
    let global = store.manifest(&Scope::Global)?;
    let mut newest: Option<SystemTime> = None;
    let globals = scan(&store, "", &global.imports, options, &mut newest)?;
    let mut projects = Vec::new();
    for dir in list_projects(&store)? {
        projects.push(entry(state_root, &store, &dir, &globals, newest, options)?);
    }
    Ok(Catalog {
        state_root: state_root.to_path_buf(),
        projects,
        unmigrated: unmigrated(state_root, &store),
    })
}

/// The project directories in the store, sorted by slug: a directory is a
/// project when it holds a manifest. A missing `projects/` is none.
fn list_projects(store: &Store) -> Result<Vec<PathBuf>> {
    let dir = store.root().join("projects");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.context(IoSnafu { path: dir.clone() })?;
        if entry
            .file_type()
            .context(IoSnafu { path: dir.clone() })?
            .is_dir()
            && entry.path().join("MANIFEST").is_file()
        {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// Slots from before the store that still hold a local bundle and have no
/// manifest in the store, by slug.
fn unmigrated(state_root: &Path, store: &Store) -> Vec<String> {
    let Ok(entries) = fs::read_dir(state_root.join("projects")) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let Some(slug) = name.to_str() else {
                return false;
            };
            entry
                .path()
                .join(pull::LOCAL_ARGOSY_NAME)
                .join("argosy.md")
                .is_file()
                && !store
                    .root()
                    .join("projects")
                    .join(slug)
                    .join("MANIFEST")
                    .is_file()
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// One project's entry, from its directory in the store. `newest` is the
/// newest segment time among the globals, which this project also sees.
fn entry(
    state_root: &Path,
    store: &Store,
    dir: &Path,
    globals: &[Scanned],
    mut newest: Option<SystemTime>,
    options: &CatalogOptions,
) -> Result<ProjectEntry> {
    let slug = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The slot from before the store still records the project's root.
    let root = pull::recorded_project_root(&state_root.join("projects").join(&slug));
    let root_exists = root.as_ref().map(|p| p.is_dir());
    let stale = root_exists == Some(false);

    // With a recorded root the slug's suffix is checked against the root's
    // actual path hash (a slug merely *named* `…-deadbeef` is not misread
    // as carrying a hash); without a sidecar the textual shape is the best
    // available guess.
    let hash = match &root {
        Some(root) => {
            let expected = &crate::hash::sha256_hex(root.as_os_str().as_encoded_bytes())[..8];
            if slug.ends_with(&format!("-{expected}")) {
                expected.to_string()
            } else {
                String::new()
            }
        }
        None => split_slug(&slug).1.to_string(),
    };

    let mut out = ProjectEntry {
        slug,
        hash,
        root,
        root_exists,
        stale,
        local: None,
        imports: Vec::new(),
        globals: globals.iter().map(|global| global.info.clone()).collect(),
        contents: NamespaceCounts::default(),
        index: IndexStatus::default(),
        duplicate_concepts: Vec::new(),
        error: None,
    };
    let manifest = match store.manifest(&Scope::Project(out.slug.clone())) {
        Ok(manifest) => manifest,
        Err(error) => {
            out.error = Some(format!("{error:#}"));
            return Ok(out);
        }
    };
    let local = manifest
        .local
        .map(|local| {
            scan_one(
                store,
                &out.slug,
                Origin::Local,
                local.pack,
                None,
                options,
                &mut newest,
            )
        })
        .transpose()?;
    let imports = manifest
        .imports
        .iter()
        .map(|(name, import)| {
            scan_one(
                store,
                &out.slug,
                Origin::Project,
                import.pack,
                Some(name),
                options,
                &mut newest,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    // A bundle may be installed both as a project import and globally: count
    // it once (imports take precedence) and never report its own concepts
    // as duplicates, but still list it under `globals`.
    let local_keyed: Vec<(String, String)> = local
        .iter()
        .chain(imports.iter())
        .map(|scanned| {
            (
                scanned.info.name.clone(),
                scanned.info.argosy_version.clone(),
            )
        })
        .collect();
    let active_globals: Vec<&Scanned> = globals
        .iter()
        .filter(|global| {
            let key = (global.info.name.clone(), global.info.argosy_version.clone());
            !local_keyed.contains(&key)
        })
        .collect();

    let listed: Vec<&Scanned> = local
        .iter()
        .chain(imports.iter())
        .chain(active_globals.iter().copied())
        .collect();
    for scanned in &listed {
        out.contents.add(&scanned.info.contents);
    }
    out.duplicate_concepts = duplicates(listed.iter().copied());

    let mut index = IndexStatus {
        bundles: listed.len(),
        expected_model_id: options.expected_model_id.clone(),
        ..IndexStatus::default()
    };
    for scanned in &listed {
        match scanned.info.index {
            Segment::Current => index.indexed += 1,
            Segment::LexicalOnly => index.lexical_only += 1,
            Segment::Other => index.other += 1,
            Segment::Missing => {}
        }
    }
    index.present = index.indexed + index.lexical_only + index.other > 0;
    index.last_indexed_secs = newest.map(|time| {
        time.duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    });
    out.index = index;
    out.local = local.map(|scanned| scanned.info);
    out.imports = imports.into_iter().map(|scanned| scanned.info).collect();
    Ok(out)
}

/// Where a scope keeps the pack `pack`, for a bundle that cannot be opened
/// and named another way.
fn pack_path(store: &Store, slug: &str, origin: Origin, pack: Digest) -> PathBuf {
    store
        .area(slug, origin)
        .map(|area| area.join("packs"))
        .unwrap_or_default()
        .join(format!("{pack}.pack"))
}

/// The global bundles, from the global manifest's imports.
fn scan(
    store: &Store,
    slug: &str,
    imports: &std::collections::BTreeMap<String, crate::store::Import>,
    options: &CatalogOptions,
    newest: &mut Option<SystemTime>,
) -> Result<Vec<Scanned>> {
    imports
        .iter()
        .map(|(name, import)| {
            scan_one(
                store,
                slug,
                Origin::Global,
                import.pack,
                Some(name),
                options,
                newest,
            )
        })
        .collect()
}

/// One bundle as its manifest lists it: read from its pack, verified, and
/// matched against the segments on disk. A pack that fails either way is
/// still listed, with why.
fn scan_one(
    store: &Store,
    slug: &str,
    origin: Origin,
    pack: Digest,
    checkout: Option<&str>,
    options: &CatalogOptions,
    newest: &mut Option<SystemTime>,
) -> Result<Scanned> {
    let mut info = BundleInfo {
        name: checkout.unwrap_or(pull::LOCAL_ARGOSY_NAME).to_string(),
        description: None,
        pack: store
            .open_pack(slug, origin, pack)
            .map(|opened| opened.path().to_path_buf())
            .unwrap_or_else(|_| pack_path(store, slug, origin, pack)),
        writable: origin == Origin::Local,
        argosy_version: String::new(),
        contents: NamespaceCounts::default(),
        integrity: None,
        index: Segment::Missing,
    };
    let mut ids = Vec::new();
    match store
        .open_pack(slug, origin, pack)
        .and_then(|pack| pack.verify().map(|()| pack))
    {
        Ok(pack) => match Argosy::from_pack(pack) {
            Ok(argosy) => {
                let manifest = argosy.manifest();
                info.name = manifest.name().to_string();
                info.description = manifest.description().map(str::to_string);
                info.argosy_version = manifest.argosy_version().to_string();
                info.contents = counts(&argosy);
                for namespace in argosy.namespaces_present() {
                    if let Ok(concepts) = argosy.concepts(&namespace) {
                        ids.extend(concepts.into_iter().map(|(id, _)| id));
                    }
                }
            }
            // Listed under its checkout name, with why it is not served.
            Err(error) => {
                info.integrity = Some(format!("it does not open as an argosy: {error:#}"))
            }
        },
        Err(error) => info.integrity = Some(error.to_string()),
    }
    let segments = store.segments(slug, origin, pack)?;
    for segment in &segments {
        *newest = (*newest).max(Some(segment.modified));
    }
    info.index = match options.wanted() {
        // Judged by nothing: a segment is a segment.
        None if !segments.is_empty() => Segment::Current,
        None => Segment::Missing,
        Some(wanted) if segments.iter().any(|segment| segment.spec == wanted) => Segment::Current,
        Some(_)
            if segments
                .iter()
                .any(|segment| segment.spec == options.lexical()) =>
        {
            Segment::LexicalOnly
        }
        Some(_) if segments.is_empty() => Segment::Missing,
        Some(_) => Segment::Other,
    };
    Ok(Scanned { info, ids })
}

/// Concept ids shared by more than one bundle, sorted by id; bundles are
/// told apart by their pack, since distinct checkouts can share a manifest
/// name.
fn duplicates<'a>(bundles: impl Iterator<Item = &'a Scanned>) -> Vec<DuplicateConcept> {
    let mut seen: Vec<(ConceptId, Vec<(PathBuf, String)>)> = Vec::new();
    for scanned in bundles {
        for id in &scanned.ids {
            let name = scanned.info.name.clone();
            match seen.iter_mut().find(|(seen_id, _)| seen_id == id) {
                Some((_, entries)) => {
                    if !entries.iter().any(|(pack, _)| *pack == scanned.info.pack) {
                        entries.push((scanned.info.pack.clone(), name));
                    }
                }
                None => seen.push((id.clone(), vec![(scanned.info.pack.clone(), name)])),
            }
        }
    }
    seen.retain(|(_, entries)| entries.len() > 1);
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    seen.into_iter()
        .map(|(id, entries)| DuplicateConcept {
            id: id.to_string(),
            argosies: entries.into_iter().map(|(_, name)| name).collect(),
        })
        .collect()
}

/// Per-namespace counts for one bundle; a listing failure counts as zero.
fn counts(argosy: &Argosy) -> NamespaceCounts {
    NamespaceCounts {
        documents: argosy
            .concepts(&Namespace::Document)
            .map(|v| v.len())
            .unwrap_or(0),
        memories: argosy
            .concepts(&Namespace::Memory)
            .map(|v| v.len())
            .unwrap_or(0),
        skills: Skill::list(argosy).map(|v| v.len()).unwrap_or(0),
        styleguides: StyleguideRule::list(argosy).map(|v| v.len()).unwrap_or(0),
    }
}

/// Splits a slug into name and hash parts: the hash is the final
/// `-`-delimited component when it is exactly eight hex digits, else empty.
fn split_slug(slug: &str) -> (&str, &str) {
    match slug.rsplit_once('-') {
        Some((name, hash)) if hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit()) => {
            (name, hash)
        }
        _ => (slug, ""),
    }
}

/// Rewrites every home-prefixed path in the catalog to `~/…`, so a shared or
/// pasted catalog does not leak the user's home directory.
pub fn redact_home(catalog: &mut Catalog, home: &Path) {
    // Try both spellings: recorded roots are canonicalized (macOS `/var` ->
    // `/private/var`), while other catalog paths may not be.
    let mut homes = vec![home.to_path_buf()];
    if let Ok(canonical) = home.canonicalize()
        && canonical != home
    {
        homes.push(canonical);
    }
    let redact = |path: &mut PathBuf| {
        for home in &homes {
            if let Some(rest) = strip_home_prefix(path, home) {
                *path = if rest.as_os_str().is_empty() {
                    PathBuf::from("~")
                } else {
                    Path::new("~").join(rest)
                };
                return;
            }
        }
    };

    redact(&mut catalog.state_root);
    for project in &mut catalog.projects {
        if let Some(root) = &mut project.root {
            redact(root);
        }
        for bundle in project
            .local
            .iter_mut()
            .chain(project.imports.iter_mut())
            .chain(project.globals.iter_mut())
        {
            redact(&mut bundle.pack);
        }
    }
}

/// The part of `path` after the `home` prefix, or `None` outside it;
/// compared case-insensitively on Windows, exactly elsewhere.
fn strip_home_prefix(path: &Path, home: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let mut path_components = path.components();
        let mut home_components = home.components();
        loop {
            match (path_components.next(), home_components.next()) {
                (Some(p), Some(h)) => {
                    let same = p
                        .as_os_str()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&h.as_os_str().to_string_lossy());
                    if !same {
                        return None;
                    }
                }
                (None, Some(_)) => return None,
                _ => return Some(path_components.as_path().to_path_buf()),
            }
        }
    }
    #[cfg(not(windows))]
    path.strip_prefix(home).ok().map(Path::to_path_buf)
}

/// Writes [`render_markdown`] to `<state_root>/README.md`, returning the
/// path; the file lives outside every bundle, so packaging never includes it.
pub fn write(state_root: &Path, catalog: &Catalog) -> Result<PathBuf> {
    let path = state_root.join(CATALOG_FILE);
    fs::create_dir_all(state_root).context(IoSnafu {
        path: state_root.to_path_buf(),
    })?;
    fs::write(&path, render_markdown(catalog)).context(IoSnafu { path: path.clone() })?;
    Ok(path)
}

/// Renders the catalog as the human-readable markdown stored at
/// `<state>/README.md` (and served over MCP as `argosy://catalog`).
pub fn render_markdown(catalog: &Catalog) -> String {
    let mut out = String::from("# Argosy catalog\n\n");
    out.push_str("<!-- Generated by `argosy catalog --write`; edits are overwritten. -->\n\n");
    out.push_str(&format!(
        "- State root: `{}`\n",
        catalog.state_root.display()
    ));
    out.push_str(&format!("- Projects: {}\n", catalog.projects.len()));
    if catalog.projects.is_empty() && catalog.unmigrated.is_empty() {
        out.push_str("\nNo projects registered under this state root.\n");
        return out;
    }

    for project in &catalog.projects {
        out.push('\n');
        out.push_str(&format!("## {}\n\n", project.slug));
        if let Some(error) = &project.error {
            out.push_str(&format!(
                "- ERROR — the project's manifest could not be read: {error}\n"
            ));
            continue;
        }
        out.push_str(&format!(
            "- Project root: {}\n",
            match &project.root {
                Some(root) => format!("`{}`", root.display()),
                None => "<not recorded>".to_string(),
            }
        ));
        if project.root.is_some() {
            out.push_str(&format!(
                "- Project directory exists: {}\n",
                match project.root_exists {
                    Some(true) => "yes",
                    Some(false) => "no (stale slot)",
                    None => "unknown",
                }
            ));
        }
        out.push_str(&format!(
            "- Local bundle: {}\n",
            match &project.local {
                Some(local) => match &local.description {
                    Some(description) => {
                        format!("{} (writable) — {}", local.name, description)
                    }
                    None => format!("{} (writable)", local.name),
                },
                None => "<missing>".to_string(),
            }
        ));
        render_bundle_list(&mut out, "Imports", &project.imports);
        render_bundle_list(&mut out, "Global imports", &project.globals);

        out.push_str("- Contents:\n");
        out.push_str(&format!("  - documents: {}\n", project.contents.documents));
        out.push_str(&format!("  - memories: {}\n", project.contents.memories));
        out.push_str(&format!("  - skills: {}\n", project.contents.skills));
        out.push_str(&format!(
            "  - styleguides: {}\n",
            project.contents.styleguides
        ));

        out.push_str(&format!("- Index: {}\n", project.index.label()));
        if let Some(model) = &project.index.expected_model_id {
            out.push_str(&format!("  - model: {model}\n"));
        }
        if let Some(secs) = project.index.last_indexed_secs {
            out.push_str(&format!("  - last indexed (epoch seconds): {secs}\n"));
        }

        if !project.duplicate_concepts.is_empty() {
            out.push_str("- Duplicate concept ids (defined by more than one bundle):\n");
            for duplicate in &project.duplicate_concepts {
                out.push_str(&format!(
                    "  - {} ({})\n",
                    duplicate.id,
                    duplicate.argosies.join(", ")
                ));
            }
        }
        if project.stale {
            out.push_str(
                "- Stale: the recorded project directory no longer exists; the slot can be \
                 deleted to reclaim space.\n",
            );
        }
    }
    if !catalog.unmigrated.is_empty() {
        out.push_str("\n## Not migrated yet\n\n");
        out.push_str(
            "Slots from before the store that still hold a local bundle. Each is brought over \
             the first time its project is opened (`argosy index status` in it, for example):\n",
        );
        for slug in &catalog.unmigrated {
            out.push_str(&format!("- {slug}\n"));
        }
    }
    out
}

/// Renders one bundle list (`Imports` / `Global imports`).
fn render_bundle_list(out: &mut String, label: &str, bundles: &[BundleInfo]) {
    if bundles.is_empty() {
        out.push_str(&format!("- {label}: <none>\n"));
        return;
    }
    out.push_str(&format!("- {label}:\n"));
    for bundle in bundles {
        let role = if bundle.writable {
            "writable"
        } else {
            "read-only"
        };
        let counts = &bundle.contents;
        let index = match bundle.index {
            Segment::Current => ", indexed",
            Segment::LexicalOnly => ", lexical-only index",
            Segment::Other => ", index built for another model or chunker",
            Segment::Missing => "",
        };
        out.push_str(&format!(
            "  - {} ({role}{}; {} document(s), {} memor(ies), {} skill(s), {} styleguide(s))\n",
            bundle.name,
            index,
            counts.documents,
            counts.memories,
            counts.skills,
            counts.styleguides
        ));
        if let Some(reason) = &bundle.integrity {
            out.push_str(&format!(
                "    - INTEGRITY FAILED — excluded from every session, not served; {reason}\n"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Namespace;
    use crate::index::EmbeddingProvider as _;
    use crate::index::tests::MockEmbedder;
    use crate::local::LocalArgosy;
    use crate::package::pack_files;
    use crate::store::{Edit, EngineSettings, Expect, Integrity, Pin, ProjectEngine};
    use tempfile::TempDir;

    /// A bundle authored in a directory: the given manifest name, so many
    /// documents and skills.
    struct Authored {
        local: LocalArgosy,
        /// The directory, kept alive for as long as the bundle is read.
        _dir: TempDir,
    }

    fn bundle(name: &str, documents: usize, skills: usize) -> Authored {
        let dir = tempfile::tempdir().unwrap();
        let argosy = LocalArgosy::init(dir.path(), Some(name), Some("test bundle")).unwrap();
        for i in 0..documents {
            let concept: crate::Concept =
                format!("---\ntype: Reference\ndescription: doc {i}\n---\n# Doc {i}\n")
                    .parse()
                    .unwrap();
            argosy
                .write_concept(
                    Namespace::Document,
                    &format!("document/doc-{i}").parse().unwrap(),
                    &concept,
                )
                .unwrap();
        }
        for i in 0..skills {
            let concept: crate::Concept =
                format!("---\ntype: Skill\ndescription: skill {i}\n---\n# Skill {i}\n")
                    .parse()
                    .unwrap();
            argosy
                .write_concept(
                    Namespace::Skill,
                    &format!("skill/skill-{i}").parse().unwrap(),
                    &concept,
                )
                .unwrap();
        }
        Authored {
            local: argosy,
            _dir: dir,
        }
    }

    fn pin() -> Pin {
        Pin {
            url: "https://example.com/shared".to_string(),
            reference: "main".to_string(),
            commit: format!("{:0>40}", "c0ffee"),
            integrity: Integrity::NoSidecar,
        }
    }

    /// A state root and its store.
    struct State {
        _scratch: TempDir,
        state: PathBuf,
        store: Store,
    }

    fn state() -> State {
        let scratch = tempfile::tempdir().unwrap();
        let state = scratch.path().join("argosy");
        let store = Store::at(&state).unwrap();
        State {
            _scratch: scratch,
            state,
            store,
        }
    }

    impl State {
        /// Records `root` as a project's root and returns its slug.
        fn record(&self, root: &Path) -> String {
            pull::record_project_root_at(&self.state, root).unwrap();
            pull::project_slug(root)
        }

        /// Makes `bundle` the local bundle of the project `slug`.
        fn local(&self, slug: &str, bundle: &Authored) {
            let edits: Vec<Edit> = pack_files(bundle.local.root())
                .unwrap()
                .into_iter()
                .map(|file| Edit::Put {
                    file,
                    expect: Expect::Any,
                })
                .collect();
            self.store.commit_local_edits(slug, edits).unwrap();
        }

        fn import(&self, slug: &str, name: &str, bundle: &Authored) {
            self.store
                .install_project(slug, name, pin(), pack_files(bundle.local.root()).unwrap())
                .unwrap();
        }

        fn global(&self, name: &str, bundle: &Authored) {
            self.store
                .install_global(name, pin(), pack_files(bundle.local.root()).unwrap())
                .unwrap();
        }
    }

    fn options() -> CatalogOptions {
        CatalogOptions::default()
    }

    fn project_dir(name: &str) -> (TempDir, PathBuf) {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join(name);
        fs::create_dir_all(&root).unwrap();
        (scratch, root)
    }

    #[test]
    fn build_reports_local_imports_globals_and_counts() {
        let state = state();
        let (_scratch, root) = project_dir("myproj");
        let slug = state.record(&root);
        state.local(&slug, &bundle("myproj", 2, 1));
        state.import(&slug, "shared", &bundle("shared-knowledge", 1, 0));
        state.global("stylish", &bundle("stylish", 0, 0));

        let catalog = build(&state.state, &options()).unwrap();
        assert!(catalog.unmigrated.is_empty());
        assert_eq!(catalog.projects.len(), 1);
        let entry = &catalog.projects[0];
        let local = entry.local.as_ref().unwrap();
        assert_eq!(local.name, "myproj");
        assert!(local.writable);
        assert!(
            local.pack.is_file(),
            "names the pack: {}",
            local.pack.display()
        );
        assert_eq!(entry.imports.len(), 1);
        assert_eq!(entry.imports[0].name, "shared-knowledge");
        assert!(!entry.imports[0].writable);
        assert_eq!(entry.globals.len(), 1);
        assert_eq!(entry.globals[0].name, "stylish");
        // 2 local + 1 imported + 0 global documents; 1 local skill.
        assert_eq!(entry.contents.documents, 3);
        assert_eq!(entry.contents.skills, 1);
        assert!(entry.root.as_ref().unwrap().ends_with("myproj"));
        assert_eq!(entry.root_exists, Some(true));
        assert!(!entry.stale);
        assert_eq!(entry.hash.len(), 8);
        assert!(
            state
                .state
                .join("store/projects")
                .join(&slug)
                .join("MANIFEST")
                .is_file()
        );
    }

    #[test]
    fn a_tampered_import_is_listed_but_flagged_as_not_served() {
        let state = state();
        let (_scratch, root) = project_dir("myproj");
        let slug = state.record(&root);
        state.local(&slug, &bundle("myproj", 1, 0));
        state.import(&slug, "shared", &bundle("shared-knowledge", 1, 0));
        // A flipped bit in the stored pack.
        let pack = state
            .store
            .manifest(&Scope::Project(slug.clone()))
            .unwrap()
            .imports["shared"]
            .pack;
        let path = state
            .store
            .open_pack(&slug, Origin::Project, pack)
            .unwrap()
            .path()
            .to_path_buf();
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&path, bytes).unwrap();

        let catalog = build(&state.state, &options()).unwrap();
        let entry = &catalog.projects[0];
        assert_eq!(entry.imports.len(), 1, "still listed, never hidden");
        let reason = entry.imports[0].integrity.as_ref().unwrap();
        assert!(reason.contains("damaged"), "got {reason}");
        let rendered = render_markdown(&catalog);
        assert!(
            rendered.contains("INTEGRITY FAILED") && rendered.contains("not served"),
            "flagged in the rendered catalog: {rendered}"
        );
    }

    #[test]
    fn a_broken_local_bundle_is_listed_with_why() {
        let state = state();
        let (_scratch, root) = project_dir("brokenproj");
        let slug = state.record(&root);
        state
            .store
            .commit_local_edits(
                &slug,
                vec![Edit::Put {
                    file: crate::store::PackFile {
                        path: "argosy.md".to_string(),
                        bytes: b"not a mapping: [".to_vec(),
                        executable: false,
                    },
                    expect: Expect::Absent,
                }],
            )
            .unwrap();
        let catalog = build(&state.state, &options()).unwrap();
        let local = catalog.projects[0].local.as_ref().expect("listed");
        assert!(local.writable);
        assert!(
            local
                .integrity
                .as_deref()
                .is_some_and(|reason| reason.contains("does not open")),
            "{local:?}"
        );
    }

    #[test]
    fn stale_slot_is_flagged_when_project_directory_is_gone() {
        let state = state();
        let (scratch, root) = project_dir("gone-project");
        let slug = state.record(&root);
        state.local(&slug, &bundle("gone-project", 1, 0));
        drop(scratch);

        let catalog = build(&state.state, &options()).unwrap();
        let entry = &catalog.projects[0];
        assert_eq!(entry.root_exists, Some(false));
        assert!(entry.stale);
    }

    #[test]
    fn a_project_without_a_recorded_root_reports_unknown_and_guesses_its_hash() {
        let state = state();
        // A store project nobody recorded a root for: its slug's shape is the
        // best guess at its hash.
        state.local("legacy-1234abcd", &bundle("legacy", 0, 0));

        let catalog = build(&state.state, &options()).unwrap();
        let entry = &catalog.projects[0];
        assert!(entry.root.is_none());
        assert_eq!(entry.root_exists, None);
        assert!(!entry.stale);
        assert_eq!(entry.hash, "1234abcd");
    }

    #[test]
    fn duplicate_concept_ids_across_bundles_are_reported() {
        let state = state();
        let (_scratch, root) = project_dir("dupes");
        let slug = state.record(&root);
        let mut local = bundle("dupes", 0, 0);
        let mut shared = bundle("shared", 0, 0);
        let concept: crate::Concept =
            "---\ntype: Reference\ndescription: shared rule\n---\n# Shared\n"
                .parse()
                .unwrap();
        for authored in [&mut local, &mut shared] {
            authored
                .local
                .write_concept(
                    Namespace::Document,
                    &"document/shared".parse().unwrap(),
                    &concept,
                )
                .unwrap();
        }
        state.local(&slug, &local);
        state.import(&slug, "shared", &shared);

        let catalog = build(&state.state, &options()).unwrap();
        let dupes = &catalog.projects[0].duplicate_concepts;
        assert_eq!(dupes.len(), 1);
        assert_eq!(dupes[0].id, "document/shared");
        assert_eq!(dupes[0].argosies, vec!["dupes", "shared"]);
    }

    #[test]
    fn duplicate_ids_are_keyed_by_checkout_not_manifest_name() {
        // Two distinct checkouts can share a manifest name; a duplicate they
        // both define must not be silently dropped by name-based dedupe.
        let state = state();
        let (_scratch, root) = project_dir("namedupe");
        let slug = state.record(&root);
        let mut a = bundle("shared", 1, 0);
        let mut b = bundle("shared", 0, 0);
        let concept: crate::Concept = "---\ntype: Reference\ndescription: x\n---\n# X\n"
            .parse()
            .unwrap();
        for authored in [&mut a, &mut b] {
            authored
                .local
                .write_concept(
                    Namespace::Document,
                    &"document/x".parse().unwrap(),
                    &concept,
                )
                .unwrap();
        }
        state.local(&slug, &bundle("namedupe", 0, 0));
        state.import(&slug, "shared-a", &a);
        state.import(&slug, "shared-b", &b);

        let catalog = build(&state.state, &options()).unwrap();
        let dupes = &catalog.projects[0].duplicate_concepts;
        assert_eq!(dupes.len(), 1, "{dupes:?}");
        assert_eq!(dupes[0].id, "document/x");
        assert_eq!(dupes[0].argosies, vec!["shared", "shared"]);
    }

    #[test]
    fn a_bundle_installed_as_both_import_and_global_is_counted_once() {
        let state = state();
        let (_scratch, root) = project_dir("pinproj");
        let slug = state.record(&root);
        state.local(&slug, &bundle("pinproj", 0, 0));
        state.import(&slug, "shared", &bundle("shared", 2, 0));
        state.global("team", &bundle("shared", 2, 0));

        let catalog = build(&state.state, &options()).unwrap();
        let entry = &catalog.projects[0];
        assert_eq!(entry.imports.len(), 1);
        assert_eq!(entry.globals.len(), 1);
        assert_eq!(entry.contents.documents, 2);
        assert!(
            entry.duplicate_concepts.is_empty(),
            "{:?}",
            entry.duplicate_concepts
        );
    }

    #[test]
    fn hash_is_checked_against_the_recorded_root_not_the_slug_text() {
        let state = state();
        let (_scratch, root) = project_dir("deadbeef-cafe1234");
        let slug = state.record(&root);
        state.local(&slug, &bundle("deadbeef-cafe1234", 0, 0));

        let catalog = build(&state.state, &options()).unwrap();
        let entry = &catalog.projects[0];
        assert_ne!(entry.hash, "cafe1234");
        assert_eq!(entry.hash.len(), 8);

        // Two more store projects, with root records written by hand.
        let other = state.state.parent().unwrap().join("real-project");
        fs::create_dir_all(&other).unwrap();
        let other_slug = pull::project_slug(&other);
        let canonical_other = other.canonicalize().unwrap();
        for slug in [other_slug.clone(), "hexy-deadbeef".to_string()] {
            let store_dir = state.state.join("store/projects").join(&slug);
            fs::create_dir_all(&store_dir).unwrap();
            let manual = state.state.join("projects").join(&slug);
            fs::create_dir_all(&manual).unwrap();
            // The sidecar must carry the canonical spelling record_project_root_at would write.
            fs::write(
                manual.join(pull::SLOT_ROOT_FILE),
                canonical_other.to_string_lossy().as_bytes(),
            )
            .unwrap();
            let imported = bundle("shared", 0, 0);
            state
                .store
                .install_project(
                    &slug,
                    "shared",
                    pin(),
                    pack_files(imported.local.root()).unwrap(),
                )
                .unwrap();
        }
        let expected =
            &crate::hash::sha256_hex(canonical_other.as_os_str().as_encoded_bytes())[..8];
        let catalog = build(&state.state, &options()).unwrap();
        // Sorted: `deadbeef-…`, `hexy-deadbeef`, `real-project-…`.
        assert_eq!(
            catalog.projects.len(),
            3,
            "{:?}",
            catalog
                .projects
                .iter()
                .map(|p| p.slug.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(catalog.projects[1].slug, "hexy-deadbeef");
        assert_eq!(catalog.projects[1].hash, "");
        assert_eq!(catalog.projects[2].slug, other_slug);
        assert_eq!(catalog.projects[2].hash, expected);
    }

    #[test]
    fn an_unreadable_manifest_is_reported_in_its_entry() {
        let state = state();
        let (_scratch, root) = project_dir("broken");
        let slug = state.record(&root);
        state.local(&slug, &bundle("broken", 0, 0));
        fs::write(
            state
                .state
                .join("store/projects")
                .join(&slug)
                .join("MANIFEST"),
            "argosy-manifest 2\ngarbage\n",
        )
        .unwrap();
        let catalog = build(&state.state, &options()).unwrap();
        assert_eq!(catalog.projects.len(), 1);
        let entry = &catalog.projects[0];
        assert!(entry.error.is_some(), "{entry:?}");
        assert!(entry.local.is_none());
        assert!(render_markdown(&catalog).contains("ERROR"));
    }

    #[test]
    fn a_slot_from_before_the_store_is_listed_as_not_migrated() {
        let state = state();
        let (_scratch, root) = project_dir("old");
        let old = state.record(&root);
        let default = state.state.join("projects").join(&old).join("default");
        fs::create_dir_all(&default).unwrap();
        fs::write(
            default.join("argosy.md"),
            "---\ntype: Argosy Manifest\nname: old\nargosy_version: \"0.1.0\"\n---\n# old\n",
        )
        .unwrap();
        let (_scratch, root) = project_dir("new");
        let fresh = state.record(&root);
        state.local(&fresh, &bundle("new", 0, 0));

        let catalog = build(&state.state, &options()).unwrap();
        assert_eq!(catalog.projects.len(), 1);
        assert_eq!(catalog.projects[0].slug, fresh);
        assert_eq!(catalog.unmigrated, [old.as_str()]);
        let markdown = render_markdown(&catalog);
        assert!(
            markdown.contains("## Not migrated yet") && markdown.contains(&format!("- {old}")),
            "{markdown}"
        );
    }

    #[test]
    fn the_index_is_judged_by_segment_file_names() {
        let state = state();
        let (_scratch, root) = project_dir("myproj");
        let slug = state.record(&root);
        state.local(&slug, &bundle("myproj", 1, 0));
        state.import(&slug, "shared", &bundle("shared", 1, 0));

        // Nothing judged: absent until a segment exists, then "present".
        let catalog = build(&state.state, &options()).unwrap();
        assert!(!catalog.projects[0].index.present);
        assert_eq!(catalog.projects[0].index.bundles, 2);
        let mut engine = ProjectEngine::open(
            &state.store,
            &slug,
            MockEmbedder::new(),
            EngineSettings::default(),
        )
        .unwrap();
        engine.ensure_indexed(|_| {}).unwrap();
        let catalog = build(&state.state, &options()).unwrap();
        let index = &catalog.projects[0].index;
        assert!(index.present);
        assert_eq!((index.indexed, index.bundles), (2, 2));
        assert!(index.last_indexed_secs.is_some());

        // Judged by the model that built them: current. By another: stale.
        let model = MockEmbedder::new().model_id().to_string();
        let judged = |model: &str| {
            build(
                &state.state,
                &CatalogOptions {
                    expected_model_id: Some(model.to_string()),
                    ..CatalogOptions::default()
                },
            )
            .unwrap()
        };
        let catalog = judged(&model);
        let index = &catalog.projects[0].index;
        assert_eq!((index.indexed, index.indexed, index.bundles), (2, 2, 2));
        assert_eq!(
            catalog.projects[0].local.as_ref().unwrap().index,
            Segment::Current
        );
        let catalog = judged("another-model@1");
        let index = &catalog.projects[0].index;
        // BM25 still serves them: the lexical-only segment is every model's.
        assert_eq!((index.indexed, index.lexical_only, index.other), (0, 2, 0));
        assert_eq!(catalog.projects[0].imports[0].index, Segment::LexicalOnly);
        assert_eq!(index.expected_model_id.as_deref(), Some("another-model@1"));
        let markdown = render_markdown(&catalog);
        assert!(
            markdown.contains("stale (0 of 2 bundle(s) current: 2 lexical-only"),
            "{markdown}"
        );

        // Another chunker: nothing on disk fits, not even the lexical one.
        let catalog = build(
            &state.state,
            &CatalogOptions {
                expected_model_id: Some(model),
                chunk_config: ChunkConfig { max_tokens: 1 },
            },
        )
        .unwrap();
        let index = &catalog.projects[0].index;
        assert_eq!((index.indexed, index.lexical_only, index.other), (0, 0, 2));
        assert_eq!(
            catalog.projects[0].local.as_ref().unwrap().index,
            Segment::Other
        );
    }

    #[test]
    #[cfg(unix)]
    fn redaction_handles_a_canonicalized_spelling_of_home() {
        use std::os::unix::fs::symlink;

        let scratch = TempDir::new().unwrap();
        let real_home = scratch.path().join("home-real");
        fs::create_dir_all(real_home.join("repo")).unwrap();
        let alias = scratch.path().join("home-alias");
        symlink(&real_home, &alias).unwrap();
        let project_root = real_home.join("repo/myproj");
        fs::create_dir_all(&project_root).unwrap();
        let state = alias.join("state/argosy");
        let store = Store::at(&state).unwrap();
        pull::record_project_root_at(&state, &project_root).unwrap();
        let slug = pull::project_slug(&project_root);
        let edits: Vec<Edit> = pack_files(bundle("myproj", 1, 0).local.root())
            .unwrap()
            .into_iter()
            .map(|file| Edit::Put {
                file,
                expect: Expect::Any,
            })
            .collect();
        store.commit_local_edits(&slug, edits).unwrap();

        let mut catalog = build(&state, &options()).unwrap();
        redact_home(&mut catalog, &alias);
        let markdown = render_markdown(&catalog);
        assert!(
            markdown.contains("Project root: `~/repo/myproj`"),
            "{markdown}"
        );
        assert!(
            !markdown.contains(&real_home.display().to_string()),
            "{markdown}"
        );
    }

    #[test]
    fn markdown_renders_the_documented_shape_and_redacts_home() {
        let scratch = TempDir::new().unwrap();
        let state = scratch.path().join("home/state/argosy");
        let project_root = scratch.path().join("home/repo/myproj");
        fs::create_dir_all(&project_root).unwrap();
        let store = Store::at(&state).unwrap();
        pull::record_project_root_at(&state, &project_root).unwrap();
        let slug = pull::project_slug(&project_root);
        let edits: Vec<Edit> = pack_files(bundle("myproj", 3, 1).local.root())
            .unwrap()
            .into_iter()
            .map(|file| Edit::Put {
                file,
                expect: Expect::Any,
            })
            .collect();
        store.commit_local_edits(&slug, edits).unwrap();

        let mut catalog = build(&state, &options()).unwrap();
        redact_home(&mut catalog, &scratch.path().join("home"));
        let markdown = render_markdown(&catalog);
        assert!(markdown.contains("# Argosy catalog"));
        assert!(
            markdown.contains("Project root: `~/repo/myproj`"),
            "{markdown}"
        );
        assert!(
            markdown.contains("- Local bundle: myproj (writable)"),
            "{markdown}"
        );
        assert!(markdown.contains("documents: 3"), "{markdown}");
        assert!(markdown.contains("skills: 1"), "{markdown}");
        assert!(markdown.contains("- Index: absent"), "{markdown}");
        // The state root and the pack paths are redacted too.
        assert!(
            !markdown.contains(&scratch.path().display().to_string()),
            "{markdown}"
        );
    }

    #[test]
    fn write_materializes_readme_at_the_state_root() {
        let scratch = TempDir::new().unwrap();
        let state = scratch.path().join("argosy");
        fs::create_dir_all(&state).unwrap();
        let catalog = build(&state, &options()).unwrap();
        let path = write(&state, &catalog).unwrap();
        assert_eq!(path, state.join(CATALOG_FILE));
        assert!(path.is_file());
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("# Argosy catalog")
        );
        // Reading created nothing beside the catalog.
        assert!(!state.join("store").exists());
    }

    #[test]
    fn split_slug_only_strips_a_trailing_hex_hash() {
        assert_eq!(split_slug("craft-1a2b3c4d"), ("craft", "1a2b3c4d"));
        assert_eq!(
            split_slug("my-project-1a2b3c4d"),
            ("my-project", "1a2b3c4d")
        );
        assert_eq!(split_slug("plain"), ("plain", ""));
        assert_eq!(
            split_slug("not-a-hash-zzzzzzzz"),
            ("not-a-hash-zzzzzzzz", "")
        );
    }
}
