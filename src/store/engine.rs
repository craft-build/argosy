//! The project engine: one project's snapshot with its loaded segments, and
//! the refresh, build, search and status paths over them.
//!
//! It replaces what `Index<P, S>` did for a project, on the store. The
//! differences that shape everything here:
//!
//! - **Two specs, derived once at `open`.** A vectors segment for the
//!   provider's model, and a lexical-only segment that serves both
//!   `search_mode = "lexical"` and a hybrid session whose model failed. Only
//!   segments under the current specs are loaded, so a bundle indexed under
//!   another model takes part in BM25 alone and two models never mix in a
//!   query (IDX-13).
//! - **BM25 first.** A build gives every bundle its lexical-only segment
//!   before any embedding, so content stays searchable whatever the model
//!   does. Embedding failures are data in [`EnsureReport`], not `Err`.
//! - **Refresh before every call.** The manifests are compared with the
//!   snapshot the engine holds; what moved is reopened, the rest keeps its
//!   loaded segment without touching disk.
//!
//! `Err` is reserved for what `Index` also failed on: an unreadable store,
//! and a name in `filter.argosies` that is not in the project.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::bundle::{Argosy, Namespace};
use crate::concept::ConceptId;
use crate::context::QualifiedConceptId;
use crate::error::{DuplicateArgosyNameSnafu, Error, IndexSnafu, Result, UnknownArgosySnafu};
use crate::index::chunk::ChunkConfig;
use crate::index::eval::{EvalDataset, EvalReport, run_eval_over};
use crate::index::{
    EmbeddingProvider, LEXICAL_ONLY_MODEL_ID, Query, SearchHit, UnitMeta, hybrid_fetch_k, rrf_fuse,
};

use super::error::StoreError;
use super::index::{IndexMode, IndexSegment, IndexSpec, ModelIdentity, PassageInput};
use super::search::{Hit, Visible, lexical_leg, vector_leg};
use super::{BuildProgress, Bundle, Digest, Manifest, Origin, Pack, Snapshot, Store, passages};

/// How many distinct texts one embedding call takes, as `Index::reconcile`
/// batches them.
const EMBED_BATCH: usize = 32;

/// The default walk of every bundle but the local one.
const SHARED: [Namespace; 3] = [Namespace::Document, Namespace::Skill, Namespace::Styleguide];

/// The default walk of the local bundle: [`SHARED`] plus its memory.
const LOCAL: [Namespace; 4] = [
    Namespace::Document,
    Namespace::Skill,
    Namespace::Styleguide,
    Namespace::Memory,
];

/// What an engine indexes.
#[derive(Debug, Clone, Default)]
pub struct EngineSettings {
    /// The chunking budget every segment is built with.
    pub chunk: ChunkConfig,
    /// `None`: `document`, `skill` and `styleguide` of every bundle, plus
    /// `memory` of the local one.
    /// `Some`: honored for every bundle, imported `memory` included.
    pub namespaces: Option<Vec<Namespace>>,
}

impl EngineSettings {
    /// The namespaces to index in a bundle of `origin`: the explicit
    /// selection, or the default walk.
    pub fn namespaces(&self, origin: Origin) -> &[Namespace] {
        match (&self.namespaces, origin) {
            (Some(namespaces), _) => namespaces,
            (None, Origin::Local) => &LOCAL,
            (None, _) => &SHARED,
        }
    }
}

/// What one [`ProjectEngine::ensure_indexed`] did.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EnsureReport {
    /// The model identity every vectors segment was built for.
    pub model_id: String,
    /// Bundles that got the segment the mode wants: vectors, or the
    /// lexical-only one when that is the mode.
    pub built: Vec<String>,
    /// Bundles that already had what the mode wants.
    pub unchanged: usize,
    /// Passages in the segments built now.
    pub passages: usize,
    /// Distinct texts sent to the model.
    pub embedded: usize,
    /// Bundles left with a lexical-only segment.
    pub lexical_only: Vec<String>,
    /// Bundles that could not be indexed, and why.
    pub errors: Vec<BuildError>,
    /// Invisible format characters stripped, as `IndexReport::warnings`
    /// words them.
    pub warnings: Vec<String>,
}

/// Why one bundle was not indexed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BuildError {
    /// The bundle's manifest name.
    pub bundle: String,
    /// What went wrong: the error's whole chain.
    pub reason: String,
}

/// How much of a bundle the engine holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    /// Its vectors segment.
    Vectors,
    /// Its lexical-only segment: searchable by BM25, not by vectors.
    LexicalOnly,
    /// No segment for the current chunker.
    Missing,
}

/// One bundle as [`ProjectEngine::status`] reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BundleStatus {
    /// The bundle's manifest name.
    pub name: String,
    /// Which scope lists the bundle.
    pub origin: Origin,
    /// The pack the numbers are for.
    pub pack: Digest,
    /// Files with at least one passage in the loaded segment.
    pub concepts: usize,
    /// Passages in the loaded segment.
    pub passages: usize,
    /// Which segment is loaded.
    pub state: IndexState,
}

/// A bundle the engine does not serve, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Excluded {
    /// Best-effort identity: the checkout name, or the local bundle's.
    pub name: String,
    /// Why it was excluded.
    pub reason: String,
    #[serde(skip)]
    key: Key,
    #[serde(skip)]
    pack: Digest,
}

/// One bundle a project can see, opened for reading.
#[derive(Debug)]
pub struct OpenBundle {
    /// The bundle's manifest name.
    pub name: String,
    /// Which scope lists the bundle.
    pub origin: Origin,
    /// The commit that was pulled for a pulled bundle; `None` for the local one.
    pub commit: Option<String>,
    /// The bundle, from a second handle on its pack.
    pub argosy: Argosy,
}

/// What [`ProjectEngine::status`] found.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct EngineStatus {
    /// The model identity the mode's segments are built for.
    pub model_id: String,
    /// Every bundle has what the mode wants.
    pub complete: bool,
    /// The loaded bundles, in snapshot order.
    pub bundles: Vec<BundleStatus>,
    /// Bundles that would not open as an argosy, or whose passages could not
    /// be built.
    pub excluded: Vec<Excluded>,
}

/// The two specs an engine for `model_id`, chunking with `chunk`, is built
/// on: the vectors segment for that model, and the lexical-only segment every
/// mode reads. Whoever asks for a segment by name, as a cleanup or a catalog
/// does, derives the same two.
pub fn specs(model_id: &str, chunk: &ChunkConfig) -> (IndexSpec, IndexSpec) {
    let chunker = chunk.identity();
    (
        IndexSpec {
            identity: ModelIdentity::simple(model_id),
            mode: IndexMode::Vectors,
            chunker: chunker.clone(),
        },
        IndexSpec {
            identity: ModelIdentity::simple(LEXICAL_ONLY_MODEL_ID),
            mode: IndexMode::LexicalOnly,
            chunker,
        },
    )
}

impl EngineStatus {
    /// Whether any bundle has an index segment to answer from.
    pub fn any_indexed(&self) -> bool {
        self.bundles
            .iter()
            .any(|bundle| bundle.state != IndexState::Missing)
    }
}

/// Which bundle a loaded one is: its scope and checkout name.
type Key = (Origin, Option<String>);

/// One bundle the engine has open.
struct Loaded {
    key: Key,
    /// Where the bundle sits in [`Snapshot::bundles`].
    at: usize,
    /// The manifest name, as hits and statuses qualify it.
    name: String,
    /// The bundle as an argosy, from a second `Pack::open` of its pack (the
    /// snapshot's own `Bundle` stays what the store's calls take). Opened the
    /// first time the bundle is chunked: a segment needs only `name`.
    argosy: Option<Argosy>,
    /// The segment the mode wants, else the lexical-only one; `None` until
    /// there is either.
    segment: Option<IndexSegment>,
    /// Why passages could not be built, when they could not.
    broken: Option<String>,
}

impl Loaded {
    fn state(&self) -> IndexState {
        match &self.segment {
            Some(segment) if segment.spec().mode == IndexMode::Vectors => IndexState::Vectors,
            Some(_) => IndexState::LexicalOnly,
            None => IndexState::Missing,
        }
    }

    fn has(&self, spec: &IndexSpec) -> bool {
        self.segment
            .as_ref()
            .is_some_and(|segment| segment.spec() == spec)
    }
}

/// One project's bundles, with the provider its vectors are built for.
pub struct ProjectEngine<P: EmbeddingProvider> {
    store: Store,
    slug: String,
    provider: P,
    settings: EngineSettings,
    /// The segment a hybrid session wants.
    vectors: IndexSpec,
    /// The segment every session can read.
    lexical: IndexSpec,
    snapshot: Snapshot,
    loaded: Vec<Loaded>,
    excluded: Vec<Excluded>,
    /// The last segment of each bundle whose pack was replaced or that
    /// vanished: a lender to whatever has that key next.
    superseded: HashMap<Key, IndexSegment>,
}

impl<P: EmbeddingProvider> ProjectEngine<P> {
    /// Opens `slug`'s project: its snapshot, each bundle's manifest, and
    /// the segment each has.
    ///
    /// A bundle that will not open as an argosy is excluded and reported
    /// ([`ProjectEngine::status`]); duplicate manifest names are an error, as
    /// they are for a `ProjectContext`.
    pub fn open(store: &Store, slug: &str, provider: P, settings: EngineSettings) -> Result<Self> {
        let (vectors, lexical) = specs(provider.model_id(), &settings.chunk);
        let snapshot = store.snapshot(slug)?;
        let mut engine = Self {
            store: store.clone(),
            slug: slug.to_string(),
            provider,
            settings,
            vectors,
            lexical,
            snapshot: Snapshot {
                project: Manifest::default(),
                global: Manifest::default(),
                bundles: Vec::new(),
                damaged: Vec::new(),
            },
            loaded: Vec::new(),
            excluded: Vec::new(),
            superseded: HashMap::new(),
        };
        engine.load_snapshot(snapshot)?;
        Ok(engine)
    }

    /// Reloads what changed since the last call: `true` when a manifest
    /// moved. A bundle whose pack did not change keeps its argosy and
    /// segment; one whose pack did is reopened. Whether or not the manifests
    /// moved, a bundle lacking the segment the mode wants gets it loaded,
    /// should another process have finished a build. A reload that fails
    /// leaves the engine on what it had.
    pub fn refresh(&mut self) -> Result<bool> {
        if self.store.is_current(&self.slug, &self.snapshot)? {
            self.reload_missing()?;
            return Ok(false);
        }
        let snapshot = self.store.snapshot(&self.slug)?;
        self.load_snapshot(snapshot)?;
        self.reload_missing()?;
        Ok(true)
    }

    /// Brings every bundle up to what the mode wants, in two phases.
    ///
    /// First every bundle with no segment gets its lexical-only segment, so
    /// BM25 works whatever happens next. Then, in hybrid mode, every bundle
    /// without a vectors segment gets one, lending vectors from the bundle's
    /// previous segment, the local bundle's previous versions on disk, and
    /// every other segment of the project.
    ///
    /// What goes wrong with one bundle is in the report: one whose passages
    /// cannot be built is in `errors` and skipped, and the first embedding
    /// failure ends the second phase, leaving the rest lexical-only. The
    /// journal keeps the batches that finished, so the next call resumes.
    /// `progress` hears after each batch of each build.
    pub fn ensure_indexed(
        &mut self,
        mut progress: impl FnMut(BuildProgress),
    ) -> Result<EnsureReport> {
        self.refresh()?;
        let wants_vectors = !self.lexical_mode();
        let mut report = EnsureReport {
            model_id: self.vectors.model().to_string(),
            built: Vec::new(),
            unchanged: self
                .loaded
                .iter()
                .filter(|loaded| loaded.has(self.wanted()))
                .count(),
            passages: 0,
            embedded: 0,
            lexical_only: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
        };
        let mut chunked: HashSet<usize> = HashSet::new();

        let without: Vec<usize> = (0..self.loaded.len())
            .filter(|&at| self.loaded[at].segment.is_none())
            .collect();
        for at in without {
            if let Err(reason) = self.open_argosy(at) {
                self.unbuildable(at, reason, &mut report);
                continue;
            }
            match self.build(
                at,
                &self.lexical,
                Vec::new(),
                &mut chunked,
                &mut report,
                &mut progress,
            )? {
                Built::Segment(segment, _) => {
                    if !wants_vectors {
                        report.built.push(self.loaded[at].name.clone());
                        report.passages += segment.passages().len();
                    }
                    self.adopt(at, *segment);
                }
                Built::Unbuildable(reason) => self.unbuildable(at, reason, &mut report),
                // A lexical-only build never calls the model, so a failure
                // after one is still the bundle's.
                Built::Model(reason) => self.unbuildable(at, reason, &mut report),
            }
        }

        if wants_vectors {
            for at in 0..self.loaded.len() {
                if self.loaded[at].broken.is_some() || self.loaded[at].has(&self.vectors) {
                    continue;
                }
                if let Err(reason) = self.open_argosy(at) {
                    self.unbuildable(at, reason, &mut report);
                    continue;
                }
                let previous = self.previous_segment(at)?;
                let lenders = self.lenders(at, previous.as_ref());
                match self.build(
                    at,
                    &self.vectors,
                    lenders,
                    &mut chunked,
                    &mut report,
                    &mut progress,
                )? {
                    Built::Segment(segment, embedded) => {
                        report.built.push(self.loaded[at].name.clone());
                        report.passages += segment.passages().len();
                        report.embedded += embedded;
                        self.adopt(at, *segment);
                    }
                    Built::Unbuildable(reason) => self.unbuildable(at, reason, &mut report),
                    // A model that is down would fail once per bundle, each
                    // time reloading it.
                    Built::Model(reason) => {
                        report.errors.push(BuildError {
                            bundle: self.loaded[at].name.clone(),
                            reason,
                        });
                        break;
                    }
                }
            }
            report.lexical_only = self
                .loaded
                .iter()
                .filter(|loaded| loaded.state() == IndexState::LexicalOnly)
                .map(|loaded| loaded.name.clone())
                .collect();
        }
        Ok(report)
    }

    /// Ranked hybrid search over the loaded segments, as `Index::search`
    /// ranks: both legs over [`ProjectEngine::visible`] at an over-fetch
    /// depth, fused by reciprocal rank fusion.
    ///
    /// Names in `filter.argosies` are checked before anything embeds. The
    /// query is embedded only when some loaded segment has vectors, so a
    /// lexical-only project loads no model.
    pub fn search(&mut self, query: &Query) -> Result<Vec<SearchHit>> {
        self.refresh()?;
        if let Some(argosies) = &query.filter.argosies {
            for name in argosies {
                if !self.loaded.iter().any(|loaded| loaded.name == *name) {
                    return UnknownArgosySnafu { name: name.clone() }.fail();
                }
            }
        }
        let with_vectors = self.loaded.iter().any(|loaded| {
            loaded
                .segment
                .as_ref()
                .is_some_and(|segment| segment.dimensions() > 0)
        });
        let vector = if with_vectors {
            let mut vectors = self
                .provider
                .embed_query(std::slice::from_ref(&query.text))?;
            if vectors.is_empty() {
                return IndexSnafu {
                    reason: format!(
                        "provider `{}` returned no vector for a one-text batch",
                        self.provider.model_id()
                    ),
                }
                .fail();
            }
            if vectors.len() > 1 {
                return IndexSnafu {
                    reason: format!(
                        "provider `{}` returned {} vectors for a one-text batch",
                        self.provider.model_id(),
                        vectors.len()
                    ),
                }
                .fail();
            }
            vectors.remove(0)
        } else {
            Vec::new()
        };
        // After embedding: a custom model's width is only known once it ran.
        if let Some(reason) = self.dimension_guard_reason(&vector) {
            return IndexSnafu { reason }.fail();
        }
        let visible = self.visible();
        let fetch = hybrid_fetch_k(query.k);
        let vectors = if vector.is_empty() {
            Vec::new()
        } else {
            self.hits_of(vector_leg(&vector, &visible, fetch, &query.filter)?)?
        };
        let words = self.hits_of(lexical_leg(&query.text, &visible, fetch, &query.filter))?;
        Ok(rrf_fuse(&[vectors, words], query.k))
    }

    /// What the engine holds, without embedding anything.
    pub fn status(&mut self) -> Result<EngineStatus> {
        self.refresh()?;
        let mut complete = self.excluded.is_empty();
        let mut bundles = Vec::with_capacity(self.loaded.len());
        let mut excluded = self.excluded.clone();
        for loaded in &self.loaded {
            let pack = self.snapshot.bundles[loaded.at].pack.id();
            if let Some(reason) = &loaded.broken {
                excluded.push(Excluded {
                    name: loaded.name.clone(),
                    reason: reason.clone(),
                    key: loaded.key.clone(),
                    pack,
                });
                complete = false;
                continue;
            }
            let (concepts, passages) = match &loaded.segment {
                Some(segment) => (
                    segment
                        .passages()
                        .iter()
                        .map(|passage| &passage.path)
                        .collect::<HashSet<_>>()
                        .len(),
                    segment.passages().len(),
                ),
                None => (0, 0),
            };
            let state = loaded.state();
            complete &= state == self.wanted_state();
            bundles.push(BundleStatus {
                name: loaded.name.clone(),
                origin: loaded.key.0,
                pack,
                concepts,
                passages,
                state,
            });
        }
        Ok(EngineStatus {
            model_id: self.vectors.model().to_string(),
            complete,
            bundles,
            excluded,
        })
    }

    /// Scores `dataset` over [`ProjectEngine::search`], as `run_eval` scores
    /// an `Index`. A label naming a concept no loaded segment holds fails.
    pub fn eval(&mut self, dataset: &EvalDataset) -> Result<EvalReport> {
        self.refresh()?;
        let indexed: HashSet<String> = self
            .loaded
            .iter()
            .filter_map(|loaded| Some((loaded.name.as_str(), loaded.segment.as_ref()?)))
            .flat_map(|(name, segment)| {
                segment.passages().iter().map(move |passage| {
                    concept_of(name, &passage.path).map(|concept| concept.to_uri())
                })
            })
            .collect::<Result<_>>()?;
        run_eval_over(dataset, &indexed, |text, k| {
            self.search(&Query::unscoped(text, k))
        })
    }

    /// The provider the vectors are built for.
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// The store the project is in.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The project's slug, as the store knows it.
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// The chunking every segment is built with: what a passage's ordinal
    /// means, for a caller locating one in its document.
    pub fn chunk_config(&self) -> ChunkConfig {
        self.settings.chunk
    }

    /// The bundles that did not open as argosys, and why, as the last
    /// refresh found them.
    pub fn excluded(&self) -> &[Excluded] {
        &self.excluded
    }

    /// Refreshes, then every loaded bundle opened for reading: the local
    /// bundle first, then project imports, then globals.
    ///
    /// Each is a second `Pack::open` of its pack, as a build takes, so the
    /// snapshot's own handle stays what the store's calls take.
    pub fn open_bundles(&mut self) -> Result<Vec<OpenBundle>> {
        self.refresh()?;
        let mut opened = Vec::with_capacity(self.loaded.len());
        for loaded in &self.loaded {
            let bundle = &self.snapshot.bundles[loaded.at];
            let area = self.store.area(&self.slug, bundle.origin)?;
            let pack = Pack::open(&area.join("packs"), bundle.pack.id())?;
            opened.push(OpenBundle {
                name: loaded.name.clone(),
                origin: loaded.key.0,
                commit: bundle.pin.as_ref().map(|pin| pin.commit.clone()),
                argosy: Argosy::from_pack(pack)?,
            });
        }
        Ok(opened)
    }

    /// The loaded segments, as the two legs take them.
    pub fn visible(&self) -> Vec<Visible<'_>> {
        self.shown()
            .map(|loaded| Visible {
                argosy: &loaded.name,
                segment: loaded
                    .segment
                    .as_ref()
                    .expect("a shown bundle has a segment"),
            })
            .collect()
    }

    /// The snapshot the engine is working from.
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// One leg's hits, found over [`ProjectEngine::visible`], as search
    /// hits: concept, facets and the passage as written in its pack.
    pub(crate) fn hits_of(&self, leg: Vec<Hit>) -> Result<Vec<SearchHit>> {
        let shown: Vec<&Loaded> = self.shown().collect();
        let mut files: HashMap<(usize, &str), Vec<u8>> = HashMap::new();
        leg.into_iter()
            .map(|hit| {
                let loaded = shown[hit.bundle];
                let segment = loaded
                    .segment
                    .as_ref()
                    .expect("a shown bundle has a segment");
                let passage = &segment.passages()[hit.passage];
                let file = match files.entry((loaded.at, passage.path.as_str())) {
                    std::collections::hash_map::Entry::Occupied(file) => file.into_mut(),
                    std::collections::hash_map::Entry::Vacant(file) => {
                        file.insert(self.snapshot.bundles[loaded.at].pack.read(&passage.path)?)
                    }
                };
                let text = std::str::from_utf8(&file[passage.start as usize..passage.end as usize])
                    .map_err(|_| {
                        IndexSnafu {
                            reason: format!("`{}` is not UTF-8 at its passage", passage.path),
                        }
                        .build()
                    })?;
                let fields = segment.fields(&passage.path).cloned().unwrap_or_default();
                Ok(SearchHit {
                    concept: concept_of(&loaded.name, &passage.path)?,
                    score: hit.score,
                    meta: UnitMeta {
                        concept_type: fields.concept_type,
                        description: fields.description,
                        tags: fields.tags,
                        language: fields.language,
                        category: fields.category,
                    },
                    chunk_ordinal: passage.ordinal,
                    heading_path: passage.heading_path.clone(),
                    start_line: passage.start_line,
                    end_line: passage.end_line,
                    passage: text.to_string(),
                })
            })
            .collect()
    }

    /// Whether the provider is the zero-model one, so the engine never embeds.
    fn lexical_mode(&self) -> bool {
        self.vectors.model() == LEXICAL_ONLY_MODEL_ID
    }

    /// The segment the mode wants.
    fn wanted(&self) -> &IndexSpec {
        if self.lexical_mode() {
            &self.lexical
        } else {
            &self.vectors
        }
    }

    /// The state of a bundle that has what the mode wants.
    fn wanted_state(&self) -> IndexState {
        if self.lexical_mode() {
            IndexState::LexicalOnly
        } else {
            IndexState::Vectors
        }
    }

    /// The loaded bundles that have a segment, in snapshot order.
    fn shown(&self) -> impl Iterator<Item = &Loaded> {
        self.loaded.iter().filter(|loaded| loaded.segment.is_some())
    }

    /// The same message `Index::search` gives when the vectors on hand were
    /// built for a model of another width.
    fn dimension_guard_reason(&self, embedded: &[f32]) -> Option<String> {
        if embedded.is_empty() {
            return None;
        }
        let emitted = match self.provider.dimensions() {
            0 => embedded.len(),
            known => known,
        };
        self.shown()
            .find(|loaded| {
                loaded.segment.as_ref().is_some_and(|segment| {
                    segment.dimensions() > 0 && segment.dimensions() as usize != emitted
                })
            })
            .map(|loaded| {
                format!(
                    "index was built with a different embedding model: store holds {}-dim vectors, \
                 provider `{}` emits {emitted}; run `argosy index build` to rebuild",
                    loaded.segment.as_ref().map_or(0, IndexSegment::dimensions),
                    self.provider.model_id()
                )
            })
    }

    /// Adopts `snapshot`: each bundle keeps what it had if its pack did not
    /// change, and is reopened otherwise or if it is new. A bundle that
    /// vanished or was replaced leaves its vectors segment in `superseded`;
    /// one that will not open is excluded, until a reload opens it. Nothing
    /// changes unless all of it can.
    fn load_snapshot(&mut self, snapshot: Snapshot) -> Result<()> {
        let before = &self.snapshot;
        let same = |key: &Key, pack: Digest, loaded: &Loaded| {
            loaded.key == *key && before.bundles[loaded.at].pack.id() == pack
        };
        let count = snapshot.bundles.len();
        // What the engine will hold for the bundle at each place of the
        // snapshot: where it is kept, or what reopening it produced.
        let mut kept: Vec<Option<usize>> = (0..count).map(|_| None).collect();
        let mut fresh: Vec<Option<Loaded>> = (0..count).map(|_| None).collect();
        let mut excluded: Vec<Option<Excluded>> = (0..count).map(|_| None).collect();
        let mut names: Vec<Option<String>> = (0..count).map(|_| None).collect();
        for (at, bundle) in snapshot.bundles.iter().enumerate() {
            let key = (bundle.origin, bundle.name.clone());
            if let Some(index) = self
                .loaded
                .iter()
                .position(|loaded| same(&key, bundle.pack.id(), loaded))
            {
                kept[at] = Some(index);
                names[at] = Some(self.loaded[index].name.clone());
                continue;
            }
            // An import is checked against its file table as it is loaded,
            // once per process: a tampered one is excluded here, before a
            // segment built for it is served. The local bundle cannot be
            // excluded, and each of its writes already reads back the whole
            // pack; its reads are checked as they happen.
            if bundle.origin != Origin::Local
                && let Err(error) = bundle.pack.verify()
            {
                excluded[at] = Some(Excluded {
                    name: bundle.name.clone().unwrap_or_default(),
                    reason: error.to_string(),
                    key,
                    pack: bundle.pack.id(),
                });
                continue;
            }
            // The manifest is read through the snapshot's own pack: the bundle
            // is opened as an argosy only if it is ever chunked.
            match Argosy::read_manifest(&bundle.pack, bundle.pack.path()) {
                Ok(manifest) => {
                    let name = manifest.name().to_string();
                    names[at] = Some(name.clone());
                    fresh[at] = Some(Loaded {
                        key,
                        at,
                        name,
                        argosy: None,
                        segment: self.load_segment(bundle)?,
                        broken: None,
                    });
                }
                Err(error) => {
                    excluded[at] = Some(Excluded {
                        name: bundle
                            .name
                            .clone()
                            .unwrap_or_else(|| crate::pull::LOCAL_ARGOSY_NAME.to_string()),
                        reason: format!("{error:#}"),
                        key,
                        pack: bundle.pack.id(),
                    });
                }
            }
        }
        for (at, name) in names.iter().enumerate() {
            if let Some(name) = name
                && names[..at].iter().flatten().any(|other| other == name)
            {
                return DuplicateArgosyNameSnafu { name: name.clone() }.fail();
            }
        }
        // Infallible from here.
        let mut old: Vec<Option<Loaded>> = std::mem::take(&mut self.loaded)
            .into_iter()
            .map(Some)
            .collect();
        let mut superseded = std::mem::take(&mut self.superseded);
        let mut current = Vec::with_capacity(count);
        for at in 0..count {
            match kept[at] {
                Some(index) => {
                    let kept = old[index].take().expect("each bundle is kept once");
                    current.push(Loaded { at, ..kept });
                }
                None => current.extend(fresh[at].take()),
            }
        }
        for before in old.into_iter().flatten() {
            if let Some(segment) = before
                .segment
                .filter(|segment| segment.spec().mode == IndexMode::Vectors)
            {
                superseded.insert(before.key, segment);
            }
        }
        self.snapshot = snapshot;
        self.loaded = current;
        // Imports the store could not open at all are excluded with the ones
        // that would not open as argosys.
        let unopenable = self.snapshot.damaged.iter().map(|damaged| Excluded {
            name: damaged.name.clone(),
            reason: damaged_reason(&damaged.error),
            key: (damaged.origin, Some(damaged.name.clone())),
            pack: damaged.pack,
        });
        self.excluded = excluded.into_iter().flatten().chain(unopenable).collect();
        self.superseded = superseded;
        Ok(())
    }

    /// The segment `bundle` has for the mode, else its lexical-only one.
    fn load_segment(&self, bundle: &Bundle) -> Result<Option<IndexSegment>> {
        match self.store.load_index(&self.slug, bundle, self.wanted())? {
            Some(segment) => Ok(Some(segment)),
            // Only read the lexical-only segment when there is no other.
            None => Ok(self.store.load_index(&self.slug, bundle, &self.lexical)?),
        }
    }

    /// Opens the bundle's argosy for chunking, once. `Err` carries why, as a
    /// build error words it: its manifest read at `open`, so this is rare.
    fn open_argosy(&mut self, at: usize) -> std::result::Result<(), String> {
        if self.loaded[at].argosy.is_some() {
            return Ok(());
        }
        let bundle = &self.snapshot.bundles[self.loaded[at].at];
        let opened: Result<Argosy> = (|| {
            let area = self.store.area(&self.slug, bundle.origin)?;
            let pack = Pack::open(&area.join("packs"), bundle.pack.id())?;
            Argosy::from_pack(pack)
        })();
        match opened {
            Ok(argosy) => {
                self.loaded[at].argosy = Some(argosy);
                Ok(())
            }
            Err(error) => Err(format!("{error:#}")),
        }
    }

    /// Loads the wanted segment again for each bundle that lacks it: another
    /// process may have finished a build since.
    fn reload_missing(&mut self) -> Result<()> {
        for at in 0..self.loaded.len() {
            if self.loaded[at].has(self.wanted()) {
                continue;
            }
            let segment = self.store.load_index(
                &self.slug,
                &self.snapshot.bundles[self.loaded[at].at],
                self.wanted(),
            )?;
            if let Some(segment) = segment {
                self.adopt(at, segment);
            }
        }
        Ok(())
    }

    /// Takes `segment` as what the bundle at `at` holds.
    fn adopt(&mut self, at: usize, segment: IndexSegment) {
        if segment.spec() == self.wanted() {
            self.superseded.remove(&self.loaded[at].key);
        }
        self.loaded[at].broken = None;
        self.loaded[at].segment = Some(segment);
    }

    fn unbuildable(&mut self, at: usize, reason: String, report: &mut EnsureReport) {
        self.loaded[at].broken = Some(reason.clone());
        report.errors.push(BuildError {
            bundle: self.loaded[at].name.clone(),
            reason,
        });
    }

    /// What may lend vectors to a build of the bundle at `at`, in order: its
    /// superseded segment, the newest previous version on disk (the local
    /// bundle only), then every other loaded segment. `IndexSegment::lend`
    /// decides what actually lends.
    fn lenders<'a>(
        &'a self,
        at: usize,
        previous: Option<&'a IndexSegment>,
    ) -> Vec<&'a IndexSegment> {
        let mut lenders = Vec::new();
        if let Some(segment) = self.superseded.get(&self.loaded[at].key) {
            lenders.push(segment);
        }
        lenders.extend(previous);
        for (other, loaded) in self.loaded.iter().enumerate() {
            if let Some(segment) = &loaded.segment
                && other != at
                && segment.dimensions() > 0
            {
                lenders.push(segment);
            }
        }
        lenders
    }

    /// The newest previous version of the local bundle that has a vectors
    /// segment on disk: what a fresh engine lends an edit. An engine that saw
    /// the edit holds that version's segment as the superseded lender, so it
    /// reads none.
    fn previous_segment(&self, at: usize) -> Result<Option<IndexSegment>> {
        if self.loaded[at].key.0 != Origin::Local {
            return Ok(None);
        }
        let held = self
            .superseded
            .get(&self.loaded[at].key)
            .map(IndexSegment::pack);
        let area = self.store.area(&self.slug, Origin::Local)?;
        for version in &self.snapshot.project.previous {
            if Some(version.pack) == held {
                return Ok(None);
            }
            let Ok(pack) = Pack::open(&area.join("packs"), version.pack) else {
                continue;
            };
            if let Some(segment) =
                IndexSegment::load(&area.join("index"), &pack, &self.vectors, None)?
            {
                return Ok(Some(segment));
            }
        }
        Ok(None)
    }

    /// Builds the bundle at `at` under `spec` through the store, chunking it
    /// only if there is something to build. Its stripped invisible format
    /// characters go into `warnings` the first time it is chunked in a call.
    fn build(
        &self,
        at: usize,
        spec: &IndexSpec,
        lenders: Vec<&IndexSegment>,
        chunked: &mut HashSet<usize>,
        report: &mut EnsureReport,
        progress: &mut impl FnMut(BuildProgress),
    ) -> Result<Built> {
        let loaded = &self.loaded[at];
        let bundle = &self.snapshot.bundles[loaded.at];
        let argosy = loaded
            .argosy
            .as_ref()
            .expect("the bundle is opened as an argosy before a build");
        let (namespaces, chunk) = (self.settings.namespaces(bundle.origin), self.settings.chunk);
        let taken = RefCell::new(None);
        // Set when the bundle's own passages could not be produced. Whatever
        // the error looks like — a concept that fails its digest comes back as
        // corruption — it is this bundle's, not the store's.
        let unchunkable = Cell::new(false);
        let inputs = |_: &Pack| -> Result<Vec<PassageInput>> {
            let found = passages::passages(argosy, namespaces, chunk)
                .inspect_err(|_| unchunkable.set(true))?;
            *taken.borrow_mut() = Some(found.stripped);
            Ok(found.inputs)
        };
        let (mut embedded, mut failed) = (0, false);
        let embed = |texts: &[&str]| -> Result<Vec<Vec<f32>>> {
            embedded += texts.len();
            let texts: Vec<String> = texts.iter().map(|text| text.to_string()).collect();
            self.provider.embed(&texts).inspect_err(|_| failed = true)
        };
        let built = self.store.ensure_index(
            &self.slug,
            bundle,
            spec,
            EMBED_BATCH,
            inputs,
            &lenders,
            embed,
            &mut *progress,
        );
        if let Some(stripped) = taken.into_inner()
            && chunked.insert(at)
        {
            report
                .warnings
                .extend(stripped.into_iter().map(|(concept, count)| {
                    format!(
                        "{}: stripped {count} invisible format character(s) (zero-width/bidi/tag \
                     Unicode) from the indexed text; the on-disk file is unchanged",
                        concept.to_uri()
                    )
                }));
        }
        let reason = |error: Error| format!("{error:#}");
        Ok(match built {
            Ok(segment) => Built::Segment(Box::new(segment), embedded),
            Err(error) if unchunkable.get() => Built::Unbuildable(reason(error)),
            Err(error) if failed => Built::Model(reason(error)),
            Err(error) if store_trouble(&error) => return Err(error),
            Err(error) if embedded > 0 => Built::Model(reason(error)),
            Err(error) => Built::Unbuildable(reason(error)),
        })
    }
}

/// Why an import's pack could not be opened, with what to do about it.
fn damaged_reason(error: &StoreError) -> String {
    match error {
        error @ (StoreError::MissingPack { .. } | StoreError::Corrupt { .. }) => {
            format!("{error}; `argosy sync` fetches it again")
        }
        error => error.to_string(),
    }
}

/// How one build ended.
enum Built {
    /// The segment, and how many distinct texts it took from the model.
    Segment(Box<IndexSegment>, usize),
    /// The bundle's passages could not be made into a segment: nothing the
    /// model did.
    Unbuildable(String),
    /// The model failed on this bundle.
    Model(String),
}

/// Whether a failed build says the store is in trouble, rather than that
/// this bundle or this model is the problem.
fn store_trouble(error: &Error) -> bool {
    matches!(
        error,
        Error::Store {
            source: StoreError::Io { .. }
                | StoreError::Corrupt { .. }
                | StoreError::UnsupportedVersion { .. }
                | StoreError::MissingPack { .. }
        }
    )
}

/// A passage's concept, from its path and the name its bundle goes by.
fn concept_of(argosy: &str, path: &str) -> Result<QualifiedConceptId> {
    Ok(QualifiedConceptId {
        argosy: argosy.to_string(),
        namespace: Namespace::from_dir_name(path.split('/').next().unwrap_or_default()),
        id: ConceptId::try_from(Path::new(path)).map_err(|_| {
            IndexSnafu {
                reason: format!("`{path}` is not a concept path"),
            }
            .build()
        })?,
    })
}
