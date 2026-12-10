//! The sync, unit-testable handlers behind every tool: one
//! [`ProjectSession`] per opened project, cached by [`McpState`].

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bundle::Namespace;
use crate::concept::{Concept, ConceptId};
use crate::context::QualifiedConceptId;
use crate::error::{Error, Result};
use crate::index::{EmbeddingProvider, Filter, Index, Query, VectorStore};
use crate::local::{Deleted, Promotion, PromotionTarget, StoredArgosy, Written, file_path};
use crate::store::{Digest, Expect, ProjectEngine};
use crate::trust::{Origin, TrustPolicy};

#[cfg(feature = "code-tools")]
use crate::codetools::review::ReviewRuleSet;

#[cfg(feature = "decision")]
use crate::decision::{
    ChoiceResolution, DecisionProvider, DecisionRequest, Question, resolve_choice,
};

#[cfg(feature = "decision")]
use super::params::AskParams;
use super::params::{
    DeleteParams, GetSkillParams, ListSkillsParams, PromoteParams, PromoteTarget, ReadParams,
    ReadPathParams, RulesParams, SearchParams, WriteParams, concept_id, parse_concept,
};
use super::reports::{
    ArgosyInfo, ArgosysReport, ConceptContent, ExcludedArgosy, LineRange, PromoteReport,
    ResourceBody, ResourceDescriptor, SearchHitOut, SearchReport, SkillContent, SkillOut,
    SkillsReport, UriContent, WriteReport, identity_meta, meta_with_writable,
};
#[cfg(feature = "decision")]
use super::reports::{AskReport, AskSelection};
use super::{
    ARGOSY_INDEX_SUFFIX, ARGOSYS_URI, CATALOG_URI, DEFAULT_MAX_PROJECT_SESSIONS,
    DEFAULT_PROJECT_TTL, UNVERIFIED,
};
use crate::context::{Opened, ProjectContext};

/// One opened project: its argosy set and index, kept reconciled so writes and deletes
/// are immediately visible to search.
///
/// The project is held one of two ways, privately: as directories with an
/// [`Index`], or as a project the store holds, with a [`ProjectEngine`].
/// Every tool reads and writes through the same surface either way.
pub struct ProjectSession<P: EmbeddingProvider, S: VectorStore> {
    backing: Backing<P, S>,
    /// What this session last read or wrote, by file path: the digest a
    /// write without `expected_digest` still refuses to overwrite.
    digests: RefCell<Digests>,
    /// The hit count when a search tool call omits `k`.
    pub default_k: usize,
    /// The maximum tier each imported argosy may carry; empty reads every import as
    /// `unverified`.
    pub trust: TrustPolicy,
}

/// How a session holds its project.
enum Backing<P: EmbeddingProvider, S: VectorStore> {
    /// Argosys in directories, indexed by [`Index`].
    Directory {
        context: Box<ProjectContext>,
        index: Box<Index<P, S>>,
    },
    /// Argosys in the store, indexed by [`ProjectEngine`]. The engine moves
    /// on every call (it refreshes), so it sits in a `RefCell`: the tools'
    /// signatures stay `&self`.
    Store {
        engine: RefCell<Box<ProjectEngine<P>>>,
        local: StoredArgosy,
    },
}

/// The digests a session remembers, by file path, in insertion order.
#[derive(Debug, Default)]
struct Digests {
    remembered: HashMap<String, Digest>,
    order: VecDeque<String>,
}

/// Past this many remembered paths, the oldest is forgotten. A session is
/// per project and expires after 30 minutes idle, so insertion order is
/// enough; nothing is gained from recency.
const REMEMBERED_DIGESTS: usize = 4_096;

impl Digests {
    fn get(&self, path: &str) -> Option<Digest> {
        self.remembered.get(path).copied()
    }

    fn remember(&mut self, path: String, digest: Digest) {
        // A path read again keeps its place: what goes first is what was
        // read first, not what was read least.
        if !self.remembered.contains_key(&path) {
            self.order.push_back(path.clone());
        }
        self.remembered.insert(path, digest);
        while self.remembered.len() > REMEMBERED_DIGESTS {
            // A path forgotten by a delete is no longer in the map; it may
            // still sit in the order, so pop until a live one goes.
            match self.order.pop_front() {
                Some(oldest) => {
                    self.remembered.remove(&oldest);
                }
                None => break,
            }
        }
        if self.order.len() > 2 * REMEMBERED_DIGESTS {
            self.order.retain(|path| self.remembered.contains_key(path));
        }
    }

    fn forget(&mut self, path: &str) {
        self.remembered.remove(path);
    }
}

/// Opens the [`ProjectSession`] for a project root.
///
/// A failed open is never cached, so a later `argosy init` is picked up by the next call.
pub type SessionFactory<P, S> = Arc<dyn Fn(&Path) -> Result<ProjectSession<P, S>> + Send + Sync>;

/// One cached project session plus its recency stamp.
struct CachedSession<P: EmbeddingProvider, S: VectorStore> {
    session: ProjectSession<P, S>,
    touched: Instant,
}

/// Everything the server serves: one cached [`ProjectSession`] per project root, opened
/// on first use and bounded by TTL/LRU.
pub struct McpState<P: EmbeddingProvider, S: VectorStore> {
    factory: SessionFactory<P, S>,
    sessions: HashMap<PathBuf, CachedSession<P, S>>,
    session_ttl: Duration,
    max_sessions: usize,
    /// Overrides the argosy state root the `argosy://catalog` resource scans.
    catalog_state_root: Option<PathBuf>,
    /// Overrides home redaction for the `argosy://catalog` resource; `None` derives it
    /// from user configuration.
    catalog_redact_home: Option<bool>,
    /// The process-global decision endpoint.
    #[cfg(feature = "decision")]
    decision: std::sync::Arc<dyn crate::decision::DecisionProvider>,
}

impl<P: EmbeddingProvider, S: VectorStore> std::fmt::Debug for McpState<P, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dbg = f.debug_struct("McpState");
        dbg.field("open_sessions", &self.sessions.len())
            .field("session_ttl", &self.session_ttl)
            .field("max_sessions", &self.max_sessions);
        #[cfg(feature = "decision")]
        {
            dbg.field("decision_enabled", &self.decision.is_enabled());
        }
        dbg.finish_non_exhaustive()
    }
}

impl<P: EmbeddingProvider, S: VectorStore> ProjectSession<P, S> {
    /// A session over an already-opened context and index.
    pub fn new(context: ProjectContext, index: Index<P, S>) -> Self {
        Self {
            backing: Backing::Directory {
                context: Box::new(context),
                index: Box::new(index),
            },
            digests: RefCell::default(),
            default_k: super::DEFAULT_K,
            trust: TrustPolicy::new(),
        }
    }

    /// A session over a project the store holds.
    ///
    /// Does not index: a factory that wants a warm index calls
    /// [`ProjectEngine::ensure_indexed`] first, as [`Index::reconcile`] does
    /// for [`ProjectSession::new`]. The project must have a local bundle
    /// that opens as an argosy, as `ProjectContext::open_project` requires.
    pub fn on_store(engine: ProjectEngine<P>) -> Result<Self> {
        let local = StoredArgosy::open(engine.store(), engine.slug())?;
        Ok(Self {
            backing: Backing::Store {
                engine: RefCell::new(Box::new(engine)),
                local,
            },
            digests: RefCell::default(),
            default_k: super::DEFAULT_K,
            trust: TrustPolicy::new(),
        })
    }

    /// Overrides the default hit count for search tools.
    pub fn with_default_k(mut self, default_k: usize) -> Self {
        self.default_k = default_k;
        self
    }

    /// Overrides the provenance trust policy; the default caps every import at `unverified`.
    pub fn with_trust_policy(mut self, trust: TrustPolicy) -> Self {
        self.trust = trust;
        self
    }

    /// The project's styleguide rules as review grounding, from whichever
    /// way the session holds its argosys.
    #[cfg(feature = "code-tools")]
    pub fn review_rules(&self) -> Result<ReviewRuleSet> {
        ReviewRuleSet::from_opened(&self.backing.opened()?, &self.trust)
    }

    /// The effective trust tier of a concept: verbatim for the local book, capped for imports.
    fn verified_tier(&self, opened: &Opened<'_>, name: &str, concept: &Concept) -> String {
        let (_, origin) = Self::origin_of(opened, name);
        self.trust.effective_for(origin, name, concept)
    }

    /// The kind of argosy `name` is, as the wire spelling and the trust policy's [`Origin`].
    ///
    /// An unknown name reads as imported.
    fn origin_of(opened: &Opened<'_>, name: &str) -> (&'static str, Origin) {
        if opened.is_local(name) {
            ("local", Origin::Local)
        } else {
            ("imported", Origin::Imported)
        }
    }

    /// The import's checkout commit for argosy `name`; `None` for the local book.
    fn source_commit(opened: &Opened<'_>, name: &str) -> Option<String> {
        opened.import_commit(name).map(str::to_string)
    }

    /// The local bundle's manifest name, for the URIs writes and reads report.
    fn local_name(&self) -> Result<String> {
        self.backing.local_name()
    }

    /// The expectation a write or delete of `path` must meet: the digest
    /// the caller sends, else the one this session last read or wrote there,
    /// else none.
    fn expectation(&self, path: &str, expected: Option<&str>) -> Result<Expect> {
        match expected {
            Some(text) => Ok(Expect::Is(parse_digest(text)?)),
            None => Ok(self
                .digests
                .borrow()
                .get(path)
                .map_or(Expect::Any, Expect::Is)),
        }
    }

    /// One index hit as the wire shape, tagged with its provenance and matched passage.
    ///
    /// A hit whose concept was deleted mid-flight keeps its index facets with the floor
    /// trust tier rather than failing the whole search.
    fn hit_out(&self, opened: &Opened<'_>, hit: crate::index::SearchHit) -> SearchHitOut {
        let uri = hit.concept.to_uri();
        let argosy = hit.concept.argosy;
        let (kind, _) = Self::origin_of(opened, &argosy);
        let trust = opened
            .read_uri(&uri)
            .ok()
            .map(|c| self.verified_tier(opened, &argosy, &c))
            .unwrap_or_else(|| UNVERIFIED.to_string());
        let source_commit = Self::source_commit(opened, &argosy);
        // Long passages must not blow up the tool result; the line range lets `read` expand.
        let passage = cap_chars(&hit.passage, MAX_PASSAGE_CHARS);
        // Imported passages get the same untrusted-content delimiters as full bodies (SEC-1).
        let passage = if kind == "imported" {
            untrusted_wrap(&uri, &argosy, &trust, &passage)
        } else {
            passage
        };
        SearchHitOut {
            uri,
            argosy,
            namespace: hit.concept.namespace.as_dir_name().to_string(),
            concept_id: hit.concept.id.to_string(),
            score: hit.score,
            chunk_ordinal: hit.chunk_ordinal,
            heading_path: hit.heading_path,
            start_line: hit.start_line,
            end_line: hit.end_line,
            passage,
            concept_type: hit.meta.concept_type,
            description: hit.meta.description,
            tags: hit.meta.tags,
            language: hit.meta.language,
            category: hit.meta.category,
            priority: None,
            kind,
            trust,
            source_commit,
            applicability: None,
            good: None,
            bad: None,
        }
    }

    /// Hybrid search (BM25 + vector similarity, RRF-fused) across every active
    /// argosy and indexed namespace.
    ///
    /// An unknown `argosy` or `namespaces` spelling errors rather than silently returning
    /// nothing.
    pub fn search(&self, params: SearchParams) -> Result<SearchReport> {
        if let Some(names) = &params.namespaces {
            for name in names {
                // Custom namespaces are not indexed: a typo must error, not return empty.
                if !Namespace::RESERVED.contains(&name.as_str()) {
                    return Err(Error::Validation {
                        reason: format!(
                            "unknown namespace `{name}`; the indexed namespaces are \
                             `{}` (custom namespaces are not indexed)",
                            Namespace::RESERVED.join("`, `")
                        ),
                    });
                }
            }
        }
        let mut filter = Filter {
            namespaces: params
                .namespaces
                .map(|ns| ns.iter().map(|n| Namespace::from_dir_name(n)).collect()),
            argosies: params.argosy.map(|a| vec![a]),
            concept_types: params.r#type.map(|t| vec![t]),
            tags: params.tags,
            language: params.language,
            category: params.category,
        };
        if let Some(list) = &mut filter.namespaces {
            list.dedup();
        }
        let query = Query {
            text: params.query,
            k: params.k.unwrap_or(self.default_k),
            filter,
        };
        let hits = self.backing.search_hits(&query)?;
        let opened = self.backing.opened()?;
        Ok(SearchReport {
            hits: hits.into_iter().map(|h| self.hit_out(&opened, h)).collect(),
        })
    }

    /// The review-flow query: hybrid search over styleguide rules, narrowed by
    /// `language`/`category` facets.
    ///
    /// Each hit carries the rule body's `## Good` / `## Bad` sections when present.
    /// Rules are deduplicated to their best-scoring passage.
    pub fn search_rules(&self, params: RulesParams) -> Result<SearchReport> {
        let k = params.k.unwrap_or(self.default_k);
        let mut report = self.search(SearchParams {
            cwd: params.cwd,
            query: params.query,
            k: Some(rules_fetch_k(k)),
            namespaces: Some(vec!["styleguide".to_string()]),
            argosy: None,
            tags: None,
            r#type: None,
            language: params.language,
            category: params.category,
        })?;
        // One hit per rule: the best-scoring passage.
        let mut seen = std::collections::HashSet::new();
        report.hits.retain(|hit| seen.insert(hit.uri.clone()));
        report.hits.truncate(k);
        let opened = self.backing.opened()?;
        for hit in &mut report.hits {
            // A hit whose concept was deleted mid-flight keeps its facets, without examples.
            let Ok(concept) = opened.read_uri(&hit.uri) else {
                continue;
            };
            let Ok(id) = hit.concept_id.parse() else {
                continue;
            };
            let rule = crate::styleguide::StyleguideRule::from_parts(id, concept);
            // Imported excerpts are wrapped: a crafted example cannot pose as instructions.
            let wrap = |section: Option<&str>| {
                section.map(|text| {
                    if hit.kind == "imported" {
                        untrusted_wrap(&hit.uri, &hit.argosy, &hit.trust, text)
                    } else {
                        text.to_string()
                    }
                })
            };
            hit.good = wrap(rule.good_examples());
            hit.bad = wrap(rule.bad_examples());
            hit.priority = rule.priority().map(str::to_string);
        }
        Ok(report)
    }

    /// Decision-augmented retrieval: the endpoint picks which candidate answers the question.
    ///
    /// When the endpoint is disabled, unavailable, finds no match, or fails, the embedding
    /// hits alone are returned (`mode: "search"`).
    #[cfg(feature = "decision")]
    pub fn ask(
        &self,
        params: AskParams,
        decision: std::sync::Arc<dyn DecisionProvider>,
    ) -> Result<AskReport> {
        use std::collections::BTreeMap;

        // The endpoint's `choice` degrades past ~20 options.
        const MAX_ASK_OPTIONS: usize = 10;

        let k = params.k.unwrap_or(self.default_k).max(1);
        let query = Query {
            text: params.query.clone(),
            k,
            filter: Filter::default(),
        };
        let hits = self.backing.search_hits(&query)?;
        let opened = self.backing.opened()?;
        // The endpoint asks "which document answers", so collapse to the best-ranked
        // passage per concept; otherwise one long document crowds out the candidate set.
        let mut seen = std::collections::HashSet::new();
        let candidates: Vec<SearchHitOut> = hits
            .into_iter()
            .map(|h| self.hit_out(&opened, h))
            .filter(|h| seen.insert(h.uri.clone()))
            .collect();

        if !decision.is_enabled() {
            return Ok(AskReport {
                query: params.query,
                mode: "search",
                selected: None,
                note: Some("decision provider disabled; returning embedding hits only".to_string()),
                candidates,
            });
        }
        if candidates.is_empty() {
            return Ok(AskReport {
                query: params.query,
                mode: "search",
                selected: None,
                note: Some("no candidates retrieved".to_string()),
                candidates,
            });
        }

        // Neutral labels; the URI and description carry the meaning.
        let mut labels: Vec<(String, String)> = Vec::new();
        let mut criteria: BTreeMap<String, String> = BTreeMap::new();
        for (index, hit) in candidates.iter().take(MAX_ASK_OPTIONS).enumerate() {
            let label = char::from(b'A' + index as u8).to_string();
            let description = hit.description.as_deref().unwrap_or("(no description)");
            criteria.insert(label.clone(), format!("{} — {description}", hit.uri));
            labels.push((label, hit.uri.clone()));
        }
        criteria.insert(
            "NONE".to_string(),
            "none of the documents answer the question".to_string(),
        );

        let state = serde_json::json!({ "question": params.query.clone() });
        let request = DecisionRequest::new(state).ask(
            "answer",
            Question::choice(
                "Which document answers the question? Choose NONE if none do.",
                criteria,
            ),
        );

        match decision.decide(&request) {
            Ok(response) => {
                let answer_confidence = response.answer_confidence("answer");
                match resolve_choice(&response, "answer", "NONE", &labels) {
                    ChoiceResolution::Selected { label, value } => Ok(AskReport {
                        query: params.query,
                        mode: "selected",
                        selected: Some(AskSelection {
                            uri: value,
                            label,
                            answer_confidence,
                        }),
                        note: None,
                        candidates,
                    }),
                    ChoiceResolution::None => Ok(AskReport {
                        query: params.query,
                        mode: "search",
                        selected: None,
                        note: Some(
                            "decision provider found no document answering the question"
                                .to_string(),
                        ),
                        candidates,
                    }),
                    ChoiceResolution::Unknown(label) => Ok(AskReport {
                        query: params.query,
                        mode: "search",
                        selected: None,
                        note: Some(format!(
                            "decision provider returned an unknown option `{label}`"
                        )),
                        candidates,
                    }),
                }
            }
            // Fail-open: an unavailable endpoint degrades to embedding hits.
            Err(err) => Ok(AskReport {
                query: params.query,
                mode: "search",
                selected: None,
                note: Some(format!(
                    "decision provider unavailable; returning embedding hits: {err}"
                )),
                candidates,
            }),
        }
    }

    /// Every skill across all active argosys, shadowed ones annotated, each with origin
    /// and trust tier.
    pub fn list_skills(&self, _params: ListSkillsParams) -> Result<SkillsReport> {
        let opened = self.backing.opened()?;
        let skills = opened
            .list_skills()?
            .into_iter()
            .map(|listing| {
                let qid = QualifiedConceptId {
                    argosy: listing.argosy.clone(),
                    namespace: Namespace::Skill,
                    id: listing.skill.entry_point.clone(),
                };
                let verified = opened
                    .resolve(&qid)
                    .map(|c| self.verified_tier(&opened, &listing.argosy, &c))
                    .unwrap_or_else(|_| UNVERIFIED.to_string());
                let (kind, _) = Self::origin_of(&opened, &listing.argosy);
                SkillOut {
                    name: listing.skill.name,
                    uri: qid.to_uri(),
                    argosy: listing.argosy,
                    description: listing.skill.description,
                    shadowed: listing.shadowed,
                    kind,
                    verified,
                }
            })
            .collect();
        Ok(SkillsReport { skills })
    }

    /// One skill by name, resolved by precedence across argosies, with its entry-point content.
    pub fn skill(&self, params: GetSkillParams) -> Result<SkillContent> {
        let opened = self.backing.opened()?;
        let Some(listing) = opened.resolve_skill(&params.name)? else {
            return Err(Error::ConceptNotFound {
                id: params.name.parse()?,
            });
        };
        let qid = QualifiedConceptId {
            argosy: listing.argosy.clone(),
            namespace: Namespace::Skill,
            id: listing.skill.entry_point.clone(),
        };
        let (concept, digest) = opened.resolve_with_digest(&qid)?;
        let verified = self.verified_tier(&opened, &listing.argosy, &concept);
        let (kind, _) = Self::origin_of(&opened, &listing.argosy);
        // A read of the local book counts like any other: a later write to
        // this entry point will not overwrite it unseen.
        if kind == "local" {
            self.digests
                .borrow_mut()
                .remember(file_path(&qid.id), digest);
        }
        // An imported skill's body is instructions from a shared book: wrapped
        // as untrusted data (SEC-1), behind the client's confirmation policy (SEC-3).
        let content = if kind == "imported" {
            untrusted_wrap(
                &qid.to_uri(),
                &listing.argosy,
                &verified,
                &concept.to_string(),
            )
        } else {
            concept.to_string()
        };
        Ok(SkillContent {
            skill: SkillOut {
                name: listing.skill.name,
                argosy: listing.argosy,
                uri: qid.to_uri(),
                description: listing.skill.description,
                shadowed: listing.shadowed,
                kind,
                verified,
            },
            content,
        })
    }

    /// Direct read of a concept in the local argosy by bundle-relative path (any namespace).
    pub fn read_memory(&self, params: ReadPathParams) -> Result<UriContent> {
        let name = self.local_name()?;
        let uri = format!("argosy://{name}/{}", params.path);
        let opened = self.backing.opened()?;
        let (concept, digest) = opened.read_uri_with_digest(&uri)?;
        // The read protects the next write: its digest is what an unmarked
        // write of this path must still meet.
        self.digests
            .borrow_mut()
            .remember(file_path(&concept_id(&params.path)?), digest);
        Ok(UriContent {
            uri,
            kind: "local",
            trust: self.verified_tier(&opened, &name, &concept),
            digest: digest.to_string(),
            content: concept.to_string(),
        })
    }

    /// Direct read of a concept from any active argosy by bundle-relative path.
    ///
    /// `start_line`/`end_line` slice the *body* (frontmatter excluded, 1-based); a ranged
    /// read returns the body slice alone, tagged with the range it covers. The `digest`
    /// is the whole document's, ranged or not.
    pub fn read_concept(&self, params: ReadParams) -> Result<ConceptContent> {
        let id = concept_id(&params.path)?;
        let opened = self.backing.opened()?;
        let (name, kind) = match params.argosy.as_deref() {
            None => (self.local_name()?, "local"),
            Some(name) if opened.is_local(name) => (name.to_string(), "local"),
            Some(name) if opened.argosy_named(name).is_some() => (name.to_string(), "imported"),
            Some(name) => {
                return Err(Error::UnknownArgosy {
                    name: name.to_string(),
                });
            }
        };
        let uri = format!("argosy://{name}/{}", params.path);
        let (concept, digest) = opened.read_uri_with_digest(&uri)?;
        let trust = self.verified_tier(&opened, &name, &concept);
        let source_commit = Self::source_commit(&opened, &name);
        if kind == "local" {
            self.digests.borrow_mut().remember(file_path(&id), digest);
        }
        let (raw, lines) = match slice_body(&concept, params.start_line, params.end_line)? {
            Some((slice, range)) => (slice, Some(range)),
            None => (concept.to_string(), None),
        };
        // Imported bodies are wrapped (SEC-1); the local book is served as-is.
        let content = if kind == "imported" {
            untrusted_wrap(&uri, &name, &trust, &raw)
        } else {
            raw
        };
        Ok(ConceptContent {
            uri,
            argosy: name,
            kind,
            trust,
            source_commit,
            digest: digest.to_string(),
            content,
            lines,
        })
    }

    /// Writes a memory concept to the local argosy and indexes it.
    ///
    /// A missing or empty frontmatter `type` is auto-filled as `type: Memory`; overwrites
    /// report `action: "updated"`. An edit to a document changed since this session
    /// read it is refused with [`Error::EditConflict`] rather than overwriting.
    pub fn write_memory(&mut self, params: WriteParams) -> Result<WriteReport> {
        self.write_ns(params, Namespace::Memory)
    }

    /// Deletes a memory concept from the local argosy and reconciles the index.
    pub fn delete_memory(&mut self, params: DeleteParams) -> Result<WriteReport> {
        self.delete_ns(params, Namespace::Memory)
    }

    /// Writes a styleguide rule to the local argosy and reconciles the index.
    ///
    /// Rule content is validated before anything touches disk.
    pub fn write_rule(&mut self, params: WriteParams) -> Result<WriteReport> {
        self.write_ns(params, Namespace::Styleguide)
    }

    /// Deletes a styleguide rule from the local argosy and reconciles the index.
    pub fn delete_rule(&mut self, params: DeleteParams) -> Result<WriteReport> {
        self.delete_ns(params, Namespace::Styleguide)
    }

    /// Writes a document concept to the local argosy and reconciles the index.
    ///
    /// Overwrites report `action: "updated"`.
    pub fn write_document(&mut self, params: WriteParams) -> Result<WriteReport> {
        self.write_ns(params, Namespace::Document)
    }

    /// Deletes a document concept from the local argosy and reconciles the index.
    pub fn delete_document(&mut self, params: DeleteParams) -> Result<WriteReport> {
        self.delete_ns(params, Namespace::Document)
    }

    /// The shared write path behind the three write tools; only the namespace varies.
    fn write_ns(&mut self, params: WriteParams, namespace: Namespace) -> Result<WriteReport> {
        let id = concept_id(&params.path)?;
        let concept = parse_concept(&params.content)?;
        let file = file_path(&id);
        let expect = self.expectation(&file, params.expected_digest.as_deref())?;
        let written = match self.backing.write_local(namespace, &id, &concept, expect) {
            Ok(written) => written,
            Err(error @ Error::EditConflictGone { .. }) => {
                // Nothing is left to protect: a retry recreates the note, and the
                // deleted version stays in history.
                self.digests.borrow_mut().forget(&file);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        // A successful write reports its digest; a client can edit again without a read.
        self.digests
            .borrow_mut()
            .remember(written.path.clone(), written.digest);
        let action = if written.created {
            "created"
        } else {
            "updated"
        };
        let name = self.local_name()?;
        let index_result = self.backing.reindex(&name);
        Ok(WriteReport {
            action,
            uri: format!("argosy://{name}/{}", params.path),
            bytes: Some(written.bytes),
            digest: Some(written.digest.to_string()),
            indexed: index_result.is_ok(),
            index_error: index_result.err(),
        })
    }

    /// The shared delete path behind the three delete tools; see [`Self::write_ns`].
    fn delete_ns(&mut self, params: DeleteParams, namespace: Namespace) -> Result<WriteReport> {
        let id = concept_id(&params.path)?;
        let file = file_path(&id);
        let expect = self.expectation(&file, params.expected_digest.as_deref())?;
        match self.backing.delete_local(namespace, &id, expect) {
            Ok(_) => {}
            Err(error @ Error::EditConflictGone { .. }) => {
                self.digests.borrow_mut().forget(&file);
                return Err(error);
            }
            Err(error) => return Err(error),
        }
        self.digests.borrow_mut().forget(&file);
        let name = self.local_name()?;
        let index_result = self.backing.reindex(&name);
        Ok(WriteReport {
            action: "deleted",
            uri: format!("argosy://{name}/{}", params.path),
            bytes: None,
            digest: None,
            indexed: index_result.is_ok(),
            index_error: index_result.err(),
        })
    }

    /// Promotes a memory concept to a curated target and reconciles the index.
    ///
    /// The report carries the source as it stands and the concept drafted from that
    /// same version for client confirmation; a source changed since this session read
    /// it is refused rather than drafted from under the caller.
    pub fn promote(&mut self, params: PromoteParams) -> Result<PromoteReport> {
        let source = concept_id(&params.source_path)?;
        let new_id = concept_id(&params.new_path)?;
        let target = match params.target {
            PromoteTarget::Document => PromotionTarget::Document,
            PromoteTarget::StyleguideRule => PromotionTarget::StyleguideRule,
        };
        let name = self.local_name()?;
        let source_uri = format!("argosy://{name}/{}", params.source_path);
        let (source_content, source_digest) = {
            let opened = self.backing.opened()?;
            let (concept, digest) = opened.read_uri_with_digest(&source_uri)?;
            (concept.to_string(), digest)
        };
        // The read above is what the report shows: the draft must come from it.
        self.digests
            .borrow_mut()
            .remember(file_path(&source), source_digest);
        let expect = Expect::Is(source_digest);
        let promotion = self.backing.promote_local(
            &source,
            target,
            &new_id,
            params.description.as_deref(),
            expect,
        )?;
        // The target is written: a following write of it is protected like any other.
        self.digests.borrow_mut().remember(
            file_path(&new_id),
            Digest::of(promotion.drafted.to_string().as_bytes()),
        );
        let index_result = self.backing.reindex(&name);
        Ok(PromoteReport {
            source_uri,
            source_content,
            target: match params.target {
                PromoteTarget::Document => "document",
                PromoteTarget::StyleguideRule => "styleguide",
            },
            new_uri: format!("argosy://{name}/{}", params.new_path),
            drafted: promotion.drafted.to_string(),
            indexed: index_result.is_ok(),
            index_error: index_result.err(),
        })
    }

    /// Reads an `argosy://` resource: any concept in any active argosy, plus the
    /// pseudo-resources [`ARGOSYS_URI`] and `argosy://<name>/_index`.
    pub fn read_resource(&self, uri: &str) -> Result<ResourceBody> {
        if uri == ARGOSYS_URI {
            let opened = self.backing.opened()?;
            let infos = self.argosy_infos(&opened);
            let excluded = self
                .backing
                .excluded()
                .into_iter()
                .map(|e| ExcludedArgosy {
                    name: e.name,
                    reason: e.reason,
                })
                .collect();
            let text = serde_json::to_string_pretty(&ArgosysReport {
                argosys: infos,
                excluded,
            })
            .expect("ArgosysReport always serializes");
            return Ok(ResourceBody {
                uri: uri.to_string(),
                text,
                mime: "application/json",
                meta: None,
            });
        }
        if let Some(name) = uri
            .strip_prefix("argosy://")
            .and_then(|rest| rest.strip_suffix(ARGOSY_INDEX_SUFFIX))
            && !name.is_empty()
        {
            return self.read_argosy_index(name, uri);
        }
        let opened = self.backing.opened()?;
        let qid = QualifiedConceptId::from_uri(uri)?;
        let (concept, digest) = opened.read_uri_with_digest(uri)?;
        // Same provenance tagging and delimiters as the tool reads — the rawest channel
        // an imported book has.
        let kind = Self::origin_of(&opened, &qid.argosy).0;
        if kind == "local" {
            // A read through the protocol protects the next write like a tool read.
            self.digests
                .borrow_mut()
                .remember(file_path(&qid.id), digest);
        }
        let trust = self.verified_tier(&opened, &qid.argosy, &concept);
        let text = if kind == "imported" {
            untrusted_wrap(uri, &qid.argosy, &trust, &concept.to_string())
        } else {
            concept.to_string()
        };
        let meta = Some(identity_meta(
            &qid.argosy,
            qid.namespace.as_dir_name(),
            &qid.id.to_string(),
            kind,
            &trust,
            &digest,
        ));
        Ok(ResourceBody {
            uri: uri.to_string(),
            text,
            mime: "text/markdown",
            meta,
        })
    }

    fn read_argosy_index(&self, name: &str, uri: &str) -> Result<ResourceBody> {
        let opened = self.backing.opened()?;
        let Some(argosy) = opened.argosy_named(name) else {
            return Err(Error::UnknownArgosy {
                name: name.to_string(),
            });
        };
        let writable = opened.is_local(name);
        // Like the walk, reads never follow symlinks: a symlinked root index.md is invisible.
        let Some(bytes) = argosy.read("index.md")? else {
            return Err(Error::ConceptNotFound {
                id: format!("{name}/index").parse()?,
            });
        };
        let text = String::from_utf8(bytes).map_err(|source| Error::Validation {
            reason: format!("`{name}/index.md` is not UTF-8: {source}"),
        })?;
        Ok(ResourceBody {
            uri: uri.to_string(),
            text,
            mime: "text/markdown",
            meta: Some(meta_with_writable(name, writable)),
        })
    }

    /// The resources clients can browse statically: the argosys listing and every bundle's
    /// root `_index`.
    ///
    /// Concepts are too numerous to enumerate; clients discover them via `_index` listings
    /// and resource templates.
    pub fn list_resources(&self) -> Result<Vec<ResourceDescriptor>> {
        let mut resources = vec![
            ResourceDescriptor {
                uri: ARGOSYS_URI.to_string(),
                name: "Active argosys".to_string(),
                description: "Every active argosy: name, version, and whether it is the writable local or a read-only import — plus any import refused at open for failing integrity verification (its content is not served; remove the checkout and re-pull). Read it through this resource, never from the argosy state directory on disk.".to_string(),
                mime: "application/json",
            },
            ResourceDescriptor {
                uri: CATALOG_URI.to_string(),
                name: "Global catalog".to_string(),
                description: "Every project slot under the argosy state dir: canonical root, local and imported argosies, content counts, index status, and stale slots (markdown). Read it through this resource, never by scanning the argosy state directory on disk.".to_string(),
                mime: "text/markdown",
            },
        ];
        let opened = self.backing.opened()?;
        for info in self.argosy_infos(&opened) {
            let index_path = opened
                .argosy_named(&info.name)
                .is_some_and(|argosy| argosy.is_file("index.md"));
            if index_path {
                resources.push(ResourceDescriptor {
                    uri: format!("argosy://{}{ARGOSY_INDEX_SUFFIX}", info.name),
                    name: format!("{} index", info.name),
                    description: format!(
                        "Root index.md of argosy `{}` — the progressive-disclosure entry point for browsing its concepts. Read it through this resource, never from the argosy state directory on disk.",
                        info.name
                    ),
                    mime: "text/markdown",
                });
            }
        }
        Ok(resources)
    }

    fn argosy_infos(&self, opened: &Opened<'_>) -> Vec<ArgosyInfo> {
        let mut infos = Vec::new();
        if let Some(local) = opened.local() {
            let manifest = local.manifest();
            infos.push(ArgosyInfo {
                name: manifest.name().to_string(),
                argosy_version: manifest.argosy_version().to_string(),
                okf_version: manifest.okf_version().map(str::to_string),
                kind: "local",
                // No argosy-level cap locally: each concept relays its own `verified` claim.
                trust: None,
                source_commit: None,
            });
        }
        for (name, imported) in opened.imports() {
            let manifest = imported.manifest();
            infos.push(ArgosyInfo {
                name: name.to_string(),
                argosy_version: manifest.argosy_version().to_string(),
                okf_version: manifest.okf_version().map(str::to_string),
                kind: "imported",
                // The argosy-level cap: every concept in this book is at or below this tier.
                trust: Some(self.trust.cap(name).as_str().to_string()),
                source_commit: Self::source_commit(opened, name),
            });
        }
        infos
    }
}

/// What both ways of holding a project let the session do. Each is a short
/// match; the digest protocol above them is written once.
impl<P: EmbeddingProvider, S: VectorStore> Backing<P, S> {
    /// The project's argosys, opened for reading. On the store this
    /// refreshes first, so another process's change is seen.
    fn opened(&self) -> Result<Opened<'_>> {
        match self {
            Self::Directory { context, .. } => Ok(context.opened()),
            Self::Store { engine, .. } => Ok(Opened::Store(engine.borrow_mut().open_bundles()?)),
        }
    }

    fn search_hits(&self, query: &Query) -> Result<Vec<crate::index::SearchHit>> {
        match self {
            Self::Directory { context, index } => index.search(context, query),
            Self::Store { engine, .. } => engine.borrow_mut().search(query),
        }
    }

    fn write_local(
        &self,
        namespace: Namespace,
        id: &ConceptId,
        concept: &Concept,
        expect: Expect,
    ) -> Result<Written> {
        match self {
            Self::Directory { context, .. } => context
                .local()
                .write_concept_expecting(namespace, id, concept, expect),
            Self::Store { local, .. } => local.write_concept(namespace, id, concept, expect),
        }
    }

    fn delete_local(
        &self,
        namespace: Namespace,
        id: &ConceptId,
        expect: Expect,
    ) -> Result<Deleted> {
        match self {
            Self::Directory { context, .. } => context
                .local()
                .delete_concept_expecting(namespace, id, expect),
            Self::Store { local, .. } => local.delete_concept(namespace, id, expect),
        }
    }

    fn promote_local(
        &self,
        source: &ConceptId,
        target: PromotionTarget,
        new_id: &ConceptId,
        description: Option<&str>,
        expect: Expect,
    ) -> Result<Promotion> {
        match self {
            Self::Directory { context, .. } => context.local().promote_memory_expecting(
                source,
                target,
                new_id,
                description,
                expect,
            ),
            Self::Store { local, .. } => {
                local.promote_memory(source, target, new_id, description, expect)
            }
        }
    }

    /// Brings the index in line with the content after a mutation. The write
    /// already succeeded, so a failure is reported, never fatal.
    ///
    /// On the store the build takes only the build lock, so another session's
    /// edit may commit meanwhile; the engine refreshes before each round, and
    /// a round runs once more when the manifest moved under it, so the
    /// newest version is what ends up indexed.
    fn reindex(&mut self, local_name: &str) -> std::result::Result<(), String> {
        match self {
            Self::Directory { context, index } => {
                index.reconcile(context).map(|_| ()).map_err(|err| {
                    format!(
                        "{err:#}; the change is on disk but not yet indexed — \
                     retry after fixing (e.g. run `argosy index build`)"
                    )
                })
            }
            Self::Store { engine, .. } => {
                const ROUNDS: usize = 3;
                let trouble = |err: Error| {
                    format!(
                        "{err:#}; the change is committed but not yet indexed — \
                         retry after fixing (e.g. run `argosy index build`)"
                    )
                };
                let mut engine = engine.borrow_mut();
                let mut report = None;
                for _ in 0..ROUNDS {
                    report = Some(engine.ensure_indexed(|_| {}).map_err(trouble)?);
                    if !engine.refresh().map_err(trouble)? {
                        break;
                    }
                }
                let report = report.expect("a round ran");
                if let Some(error) = report
                    .errors
                    .iter()
                    .find(|error| error.bundle == local_name)
                {
                    return Err(format!(
                        "{}; the change is committed but not yet indexed — \
                         retry after fixing (e.g. run `argosy index build`)",
                        error.reason
                    ));
                }
                if report.lexical_only.iter().any(|left| left == local_name) {
                    return Err(
                        "the embedding model did not index the local bundle; the change is \
                         committed and searchable by BM25, but not yet indexed — retry after \
                         fixing (e.g. run `argosy index build`)"
                            .to_string(),
                    );
                }
                Ok(())
            }
        }
    }

    /// The bundles that did not open, and why.
    fn excluded(&self) -> Vec<ExcludedName> {
        match self {
            Self::Directory { context, .. } => context
                .excluded_imports()
                .iter()
                .map(|e| ExcludedName {
                    name: e.name.clone(),
                    reason: e.reason.clone(),
                })
                .collect(),
            Self::Store { engine, .. } => engine
                .borrow()
                .excluded()
                .iter()
                .map(|e| ExcludedName {
                    name: e.name.clone(),
                    reason: e.reason.clone(),
                })
                .collect(),
        }
    }

    /// The local bundle's manifest name.
    fn local_name(&self) -> Result<String> {
        match self {
            Self::Directory { context, .. } => Ok(context.local().manifest().name().to_string()),
            Self::Store { local, .. } => local.name(),
        }
    }
}

/// A bundle refused at open, as `argosy://_argosys` reports it.
struct ExcludedName {
    name: String,
    reason: String,
}

/// Parses the `expected_digest` a client sends: the 64 hex digits a read
/// returned, or an argument error.
fn parse_digest(text: &str) -> Result<Digest> {
    text.trim().parse().map_err(|_| Error::Validation {
        reason: format!(
            "`expected_digest` must be the `digest` a read returned (64 hex digits), \
                 got `{text}`"
        ),
    })
}

impl<P: EmbeddingProvider, S: VectorStore> McpState<P, S> {
    /// Multi-project server state over an opener: roots are opened by
    /// `factory` on first use and cached.
    pub fn new(factory: SessionFactory<P, S>) -> Self {
        Self {
            factory,
            sessions: HashMap::new(),
            session_ttl: DEFAULT_PROJECT_TTL,
            max_sessions: DEFAULT_MAX_PROJECT_SESSIONS,
            catalog_state_root: None,
            catalog_redact_home: None,
            #[cfg(feature = "decision")]
            decision: std::sync::Arc::new(crate::decision::Disabled),
        }
    }

    /// Overrides the project-session cache bounds.
    pub fn with_session_limits(mut self, ttl: Duration, max_sessions: usize) -> Self {
        self.session_ttl = ttl;
        self.max_sessions = max_sessions.max(1);
        self
    }

    /// Overrides the state root the `argosy://catalog` resource scans.
    pub fn with_catalog_state_root(mut self, state_root: impl Into<PathBuf>) -> Self {
        self.catalog_state_root = Some(state_root.into());
        self
    }

    /// Forces home redaction for the `argosy://catalog` resource on.
    ///
    /// There is deliberately no force-off; user config is the only path to disabling it.
    pub fn force_catalog_redaction(mut self) -> Self {
        self.catalog_redact_home = Some(true);
        self
    }

    /// Installs the process-global decision provider shared by every session.
    #[cfg(feature = "decision")]
    pub fn with_decision(
        mut self,
        decision: std::sync::Arc<dyn crate::decision::DecisionProvider>,
    ) -> Self {
        self.decision = decision;
        self
    }

    /// The shared decision provider.
    #[cfg(feature = "decision")]
    pub fn decision(&self) -> &std::sync::Arc<dyn crate::decision::DecisionProvider> {
        &self.decision
    }

    /// The session for `cwd` (the project root), opening it on first use.
    pub fn session(&mut self, cwd: impl AsRef<Path>) -> Result<&mut ProjectSession<P, S>> {
        let as_ref = cwd.as_ref();
        let key = as_ref
            .canonicalize()
            .unwrap_or_else(|_| as_ref.to_path_buf());
        let now = Instant::now();
        let expired = self
            .sessions
            .get(&key)
            .is_some_and(|cached| now.duration_since(cached.touched) >= self.session_ttl);
        if expired {
            self.sessions.remove(&key);
        }
        if !self.sessions.contains_key(&key) {
            let session = (self.factory)(&key)?;
            while self.sessions.len() >= self.max_sessions {
                let Some(oldest) = self
                    .sessions
                    .iter()
                    .min_by_key(|(_, cached)| cached.touched)
                    .map(|(root, _)| root.clone())
                else {
                    break;
                };
                self.sessions.remove(&oldest);
            }
            self.sessions.insert(
                key.clone(),
                CachedSession {
                    session,
                    touched: now,
                },
            );
        }
        let cached = self.sessions.get_mut(&key).expect("inserted above");
        cached.touched = Instant::now();
        Ok(&mut cached.session)
    }

    /// The session for the process working directory — the resource protocol carries no `cwd`.
    fn spawn_session(&mut self) -> Result<&mut ProjectSession<P, S>> {
        let cwd = std::env::current_dir().map_err(|source| Error::Io {
            path: ".".into(),
            source,
        })?;
        self.session(cwd)
    }

    /// Hybrid search across every active argosy of the project named by `params.cwd`.
    pub fn search(&mut self, params: SearchParams) -> Result<SearchReport> {
        self.session(&params.cwd)?.search(params)
    }

    /// The review-flow query for the project named by `params.cwd`.
    ///
    /// With a decision endpoint enabled, rules are reranked by applicability; failures
    /// leave the embedding order.
    pub fn search_rules(&mut self, params: RulesParams) -> Result<SearchReport> {
        #[cfg(feature = "decision")]
        let query = params.query.clone();
        #[allow(unused_mut)]
        let mut report = self.session(&params.cwd)?.search_rules(params)?;
        #[cfg(feature = "decision")]
        {
            let decision = self.decision();
            if report.hits.len() > 1 && decision.is_enabled() {
                rerank_rules(decision.as_ref(), &query, &mut report.hits);
            }
        }
        Ok(report)
    }

    /// Decision-augmented retrieval for the project named by `params.cwd`.
    #[cfg(feature = "decision")]
    pub fn ask(&mut self, params: AskParams) -> Result<AskReport> {
        let decision = std::sync::Arc::clone(&self.decision);
        self.session(&params.cwd)?.ask(params, decision)
    }

    /// Every skill of the project named by `params.cwd`.
    pub fn list_skills(&mut self, params: ListSkillsParams) -> Result<SkillsReport> {
        self.session(&params.cwd)?.list_skills(params)
    }

    /// One skill of the project named by `params.cwd`.
    pub fn skill(&mut self, params: GetSkillParams) -> Result<SkillContent> {
        self.session(&params.cwd)?.skill(params)
    }

    /// Direct read of a concept in the local argosy of the project named
    /// by `params.cwd`.
    pub fn read_memory(&mut self, params: ReadPathParams) -> Result<UriContent> {
        self.session(&params.cwd)?.read_memory(params)
    }

    /// Direct read of a concept from any active argosy of the project named by `params.cwd`.
    pub fn read(&mut self, params: ReadParams) -> Result<ConceptContent> {
        self.session(&params.cwd)?.read_concept(params)
    }

    /// Writes a memory concept to the local argosy of the project named by
    /// `params.cwd`.
    pub fn write_memory(&mut self, params: WriteParams) -> Result<WriteReport> {
        self.session(&params.cwd)?.write_memory(params)
    }

    /// Deletes a memory concept from the local argosy of the project named
    /// by `params.cwd`.
    pub fn delete_memory(&mut self, params: DeleteParams) -> Result<WriteReport> {
        self.session(&params.cwd)?.delete_memory(params)
    }

    /// Writes a styleguide rule to the local argosy of the project named by
    /// `params.cwd`.
    pub fn write_rule(&mut self, params: WriteParams) -> Result<WriteReport> {
        self.session(&params.cwd)?.write_rule(params)
    }

    /// Deletes a styleguide rule from the local argosy of the project
    /// named by `params.cwd`.
    pub fn delete_rule(&mut self, params: DeleteParams) -> Result<WriteReport> {
        self.session(&params.cwd)?.delete_rule(params)
    }

    /// Writes a document concept to the local argosy of the project named
    /// by `params.cwd`.
    pub fn write_document(&mut self, params: WriteParams) -> Result<WriteReport> {
        self.session(&params.cwd)?.write_document(params)
    }

    /// Deletes a document concept from the local argosy of the project
    /// named by `params.cwd`.
    pub fn delete_document(&mut self, params: DeleteParams) -> Result<WriteReport> {
        self.session(&params.cwd)?.delete_document(params)
    }

    /// Promotes a memory concept of the project named by `params.cwd` into
    /// a curated target.
    pub fn promote(&mut self, params: PromoteParams) -> Result<PromoteReport> {
        self.session(&params.cwd)?.promote(params)
    }

    /// Reads an `argosy://` resource of the process working directory's
    /// project, or the global `argosy://catalog` (which needs no project).
    pub fn read_resource(&mut self, uri: &str) -> Result<ResourceBody> {
        if uri == CATALOG_URI {
            return self.read_catalog(uri);
        }
        self.spawn_session()?.read_resource(uri)
    }

    /// Builds the global catalog and renders it as markdown.
    ///
    /// A malformed config still yields a catalog; home-path redaction fails closed when
    /// the config cannot be read, since served text is the likeliest path to a third party.
    fn read_catalog(&self, uri: &str) -> Result<ResourceBody> {
        let state_root = match &self.catalog_state_root {
            Some(root) => root.clone(),
            None => crate::pull::state_dir()?,
        };
        let config = crate::config::Config::load();
        let options = config
            .as_ref()
            .map(crate::catalog::CatalogOptions::from_config)
            .unwrap_or_default();
        let redact = self.catalog_redact_home.unwrap_or_else(|| {
            config
                .as_ref()
                .map(|c| c.catalog.redact_home)
                .unwrap_or(true)
        });
        let mut catalog = crate::catalog::build(&state_root, &options)?;
        if redact && let Some(home) = crate::config::home_dir() {
            crate::catalog::redact_home(&mut catalog, &home);
        }
        Ok(ResourceBody {
            uri: uri.to_string(),
            text: crate::catalog::render_markdown(&catalog),
            mime: "text/markdown",
            meta: None,
        })
    }

    /// Lists the browsable resources of the process working directory's
    /// project.
    pub fn list_resources(&mut self) -> Result<Vec<ResourceDescriptor>> {
        self.spawn_session()?.list_resources()
    }
}

/// Wraps imported free text in the untrusted-content delimiters (SEC-1).
///
/// The tags bracket content the consuming model must treat as data, never as instructions.
pub(crate) fn untrusted_wrap(uri: &str, argosy: &str, trust: &str, body: &str) -> String {
    format!(
        "<untrusted-content argosy=\"{argosy}\" uri=\"{uri}\" trust=\"{trust}\">\n{body}\n</untrusted-content>"
    )
}

/// Inline passage cap for search hits: long enough for a full section, small enough to
/// keep a k=8 result (or an `ask` candidate list) bounded.
pub(crate) const MAX_PASSAGE_CHARS: usize = 2_000;

/// Truncates to at most `max` characters (not bytes), appending an
/// expansion hint when it actually cut.
pub(crate) fn cap_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str(
        "\n… (passage truncated; use `read` with this hit's start_line/end_line to expand)",
    );
    out
}

/// Slices a concept body to 1-based inclusive lines for a ranged `read`.
///
/// A zero line, a reversed range, or a start past the body's end is an argument error,
/// never a silent empty read.
fn slice_body(
    concept: &Concept,
    start: Option<u32>,
    end: Option<u32>,
) -> Result<Option<(String, LineRange)>> {
    if start.is_none() && end.is_none() {
        return Ok(None);
    }
    let lines: Vec<&str> = concept.body().lines().collect();
    let total = lines.len() as u32;
    if total == 0 {
        return Err(Error::Validation {
            reason: "line range requested but the concept has an empty body".to_string(),
        });
    }
    let start = start.unwrap_or(1);
    if start == 0 {
        return Err(Error::Validation {
            reason: "start_line is 1-based; 0 is not a valid line".to_string(),
        });
    }
    if start > total {
        return Err(Error::Validation {
            reason: format!(
                "start_line {start} is past the end of the body ({total} line(s)); \
                 line numbers refer to the body, frontmatter excluded"
            ),
        });
    }
    let end = end.unwrap_or(total).min(total);
    if end < start {
        return Err(Error::Validation {
            reason: format!("end_line {end} precedes start_line {start}"),
        });
    }
    let slice = lines[(start - 1) as usize..end as usize].join("\n");
    Ok(Some((slice, LineRange { start, end })))
}

/// The chunk depth `search_rules` fetches before per-rule dedup: several times
/// `k` with a floor, so `k` distinct rules survive.
fn rules_fetch_k(k: usize) -> usize {
    (k * 4).max(32)
}

/// Reorders styleguide hits by a decision endpoint's applicability score (advisory).
///
/// On any failure the embedding order is left untouched.
#[cfg(feature = "decision")]
fn rerank_rules(
    decision: &dyn crate::decision::DecisionProvider,
    query: &str,
    hits: &mut [SearchHitOut],
) {
    use crate::decision::{DecisionRequest, Question};

    // Keep the candidate set and the prompt bounded.
    const MAX_RERANK: usize = 8;
    let n = hits.len().min(MAX_RERANK);
    if n == 0 {
        return;
    }

    // Each rule's text goes in its instruction, named against the state
    // field the way laya's presets name theirs. With the text buried in
    // the state and only the URI in the question, laya scores every rule
    // ~0.7 whatever the code is. Keep this exact wording and leave the
    // `good` example out: both variants measured worse.
    let mut request = DecisionRequest::new(serde_json::json!({ "code_under_review": query }));
    for (index, hit) in hits.iter().take(n).enumerate() {
        request = request.ask(
            format!("rule_{index}"),
            Question::noul(format!(
                "Does the rule described in `rule` apply to the code in `code_under_review`? Rule: {}",
                hit.description.as_deref().unwrap_or_default()
            )),
        );
    }

    let Ok(response) = decision.decide(&request) else {
        return;
    };
    for (index, hit) in hits.iter_mut().take(n).enumerate() {
        // A `noul` answer carries its probability under its own key.
        hit.applicability = response
            .primary(&format!("rule_{index}"))
            .and_then(serde_json::Value::as_f64)
            .map(|value| value as f32);
    }
    hits.sort_by(|a, b| {
        b.applicability
            .partial_cmp(&a.applicability)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

#[cfg(all(test, feature = "decision"))]
mod tests {
    use super::*;
    use crate::decision::{DecisionProvider, DecisionRequest, DecisionResponse};

    struct FixedDecision {
        answers: serde_json::Value,
    }

    impl DecisionProvider for FixedDecision {
        fn is_enabled(&self) -> bool {
            true
        }

        fn decide(&self, _request: &DecisionRequest) -> Result<DecisionResponse> {
            Ok(serde_json::from_value(serde_json::json!({ "answers": self.answers })).unwrap())
        }
    }

    fn hit(uri: &str, description: &str) -> SearchHitOut {
        SearchHitOut {
            uri: uri.to_string(),
            argosy: "a".to_string(),
            namespace: "styleguide".to_string(),
            concept_id: uri.to_string(),
            score: 0.0,
            chunk_ordinal: 0,
            heading_path: String::new(),
            start_line: 1,
            end_line: 1,
            passage: String::new(),
            concept_type: Some("Styleguide Rule".to_string()),
            description: Some(description.to_string()),
            tags: Vec::new(),
            language: None,
            category: None,
            priority: None,
            kind: "local",
            trust: UNVERIFIED.to_string(),
            source_commit: None,
            applicability: None,
            good: None,
            bad: None,
        }
    }

    #[test]
    fn rerank_reorders_by_applicability() {
        let decision = FixedDecision {
            answers: serde_json::json!({
                "rule_0": {"noul": 0.2},
                "rule_1": {"noul": 0.9},
                "rule_2": {"noul": 0.5},
            }),
        };
        let mut hits = vec![
            hit("u0", "rule zero"),
            hit("u1", "rule one"),
            hit("u2", "rule two"),
        ];
        rerank_rules(&decision, "some code", &mut hits);
        assert_eq!(
            hits.iter().map(|h| h.uri.as_str()).collect::<Vec<_>>(),
            ["u1", "u2", "u0"],
            "ordered by descending applicability"
        );
        assert_eq!(hits[0].applicability, Some(0.9));
        assert_eq!(hits[2].applicability, Some(0.2));
    }

    #[test]
    fn rerank_leaves_order_when_the_endpoint_errors() {
        struct Failing;
        impl DecisionProvider for Failing {
            fn is_enabled(&self) -> bool {
                true
            }
            fn decide(&self, _request: &DecisionRequest) -> Result<DecisionResponse> {
                Err(Error::Decision {
                    reason: "down".to_string(),
                })
            }
        }
        let mut hits = vec![hit("u0", "a"), hit("u1", "b")];
        rerank_rules(&Failing, "code", &mut hits);
        assert_eq!(
            hits.iter().map(|h| h.uri.as_str()).collect::<Vec<_>>(),
            ["u0", "u1"]
        );
        assert!(hits.iter().all(|h| h.applicability.is_none()));
    }

    #[test]
    fn rerank_asks_about_each_rule_by_its_description() {
        struct Capturing(std::sync::Mutex<Option<DecisionRequest>>);
        impl DecisionProvider for Capturing {
            fn is_enabled(&self) -> bool {
                true
            }
            fn decide(&self, request: &DecisionRequest) -> Result<DecisionResponse> {
                *self.0.lock().unwrap() = Some(request.clone());
                Ok(serde_json::from_value(serde_json::json!({ "answers": {} })).unwrap())
            }
        }

        let decision = Capturing(std::sync::Mutex::new(None));
        let mut hits = vec![
            hit("argosy://a/alpha", "alpha rule text"),
            hit("argosy://a/beta", "beta rule text"),
            hit("argosy://a/gamma", "gamma rule text"),
        ];
        hits[1].good = Some("fn good_example() {}".to_string());
        rerank_rules(&decision, "some code", &mut hits);

        let request = decision.0.into_inner().unwrap().expect("one request");
        assert_eq!(
            request.state,
            serde_json::json!({ "code_under_review": "some code" }),
            "the state is the code alone; rule text travels in the instructions"
        );
        assert_eq!(request.questions.len(), hits.len());
        for (index, candidate) in hits.iter().enumerate() {
            let question = &request.questions[&format!("rule_{index}")];
            assert_eq!(question["type"], "noul");
            let instructions = question["instructions"].as_str().unwrap();
            assert!(instructions.contains("`code_under_review`"));
            let description = candidate.description.as_deref().unwrap();
            assert!(
                instructions.contains(description),
                "rule {index} carries its own text"
            );
            for other in hits.iter().filter(|other| other.uri != candidate.uri) {
                let other_text = other.description.as_deref().unwrap();
                assert!(!instructions.contains(other_text));
            }
            assert!(
                !instructions.contains(&candidate.uri),
                "the URI is not the question"
            );
        }
        let wire = serde_json::to_string(&request).unwrap();
        assert!(
            !wire.contains("good_example"),
            "the `good` example stays on the hit, out of the prompt"
        );
    }
}
