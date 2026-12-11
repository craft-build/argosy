//! Tool parameters: `Deserialize` for dispatch, `JsonSchema` for listings.

use std::path::PathBuf;

// The `JsonSchema` derive references the `schemars` crate by name; the rmcp
// re-export keeps our version pinned to the SDK's.
use rmcp::schemars;
use serde::Deserialize;

use crate::concept::{Concept, ConceptId};
use crate::error::Result;

/// `search` parameters.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct SearchParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Natural-language query: semantic match against every indexed concept.
    pub query: String,
    /// Maximum hits to return (default 8).
    pub k: Option<usize>,
    /// Restrict to these namespaces (`document`, `skill`, `memory`,
    /// `styleguide`); unknown spellings error rather than matching nothing.
    pub namespaces: Option<Vec<String>>,
    /// Restrict to one argosy by manifest name; unknown names error.
    pub argosy: Option<String>,
    /// Restrict to concepts carrying any of these tags.
    pub tags: Option<Vec<String>>,
    /// Restrict to concepts with this frontmatter `type`.
    pub r#type: Option<String>,
    /// Restrict to concepts with this exact `language` facet.
    pub language: Option<String>,
    /// Restrict to concepts with this exact `category` facet.
    pub category: Option<String>,
}

/// `search_rules` parameters.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct RulesParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Natural-language description of the code or review concern.
    pub query: String,
    /// Restrict to rules with this `language` facet (e.g. `rust`).
    pub language: Option<String>,
    /// Restrict to rules with this `category` facet (e.g. `naming`).
    pub category: Option<String>,
    /// Maximum hits to return (default 8).
    pub k: Option<usize>,
}

/// `ask` parameters: semantic retrieval augmented, when a decision endpoint
/// is enabled, by a decision over the retrieved candidates.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct AskParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// The natural-language question.
    pub query: String,
    /// Candidates to retrieve before asking (default 8; capped at 10 once a
    /// decision endpoint is used, since option quality degrades past ~20).
    pub k: Option<usize>,
}

/// `list_skills` parameters.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct ListSkillsParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
}

/// `get_skill` parameters.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct GetSkillParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// The skill's name (entry-point file stem), resolved by precedence
    /// across all active argosies.
    pub name: String,
}

/// `read_memory` parameters.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct ReadPathParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Bundle-relative concept path including the namespace prefix, e.g.
    /// `memory/gotchas`.
    pub path: String,
}

/// Delete parameters (`delete_memory`, `delete_rule`, `delete_document`).
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct DeleteParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Bundle-relative concept path including the namespace prefix, e.g.
    /// `memory/gotchas`.
    pub path: String,
    /// The concept's `digest` as last read, to refuse deleting a version
    /// nobody saw. Omit to use the digest this session last read or wrote
    /// for the path — or, when the session never touched it, to delete
    /// whatever is there.
    pub expected_digest: Option<String>,
}

/// `read` parameters: one concept from any active argosy, whole or in part.
///
/// What comes back is the whole body, or exactly one of: a line range
/// (`start_line`/`end_line`), a search hit's passage (`passage`), or a
/// section (`section`). Passing more than one is an argument error.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct ReadParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Bundle-relative concept path including a reserved-namespace prefix,
    /// e.g. `memory/gotchas`. Required unless `passage` names the concept.
    pub path: Option<String>,
    /// Argosy manifest name to read from; defaults to the local argosy.
    /// Unknown names error.
    pub argosy: Option<String>,
    /// First body line to return (1-based, frontmatter excluded); use a
    /// search hit's `start_line`.
    pub start_line: Option<u32>,
    /// Last body line to return (1-based, inclusive; clamped to the body
    /// length); use a search hit's `end_line`.
    pub end_line: Option<u32>,
    /// One search hit's `handle` (`argosy://…#<passage>@<digest>`): that
    /// passage alone, as written. The handle names its concept, so `path`
    /// may be left out. If the document changed since the search, the read
    /// fails instead of returning a different passage: search again.
    pub passage: Option<String>,
    /// Passages before and after `passage` to include with it; the `lines`
    /// range reports what came back.
    pub neighbours: Option<u32>,
    /// A heading path from `get_outline` or a hit's `heading_path`
    /// (`Setup › Database`), or a heading text that is unique in the
    /// document: everything under it, subsections included.
    pub section: Option<String>,
}

/// `get_outline` parameters: a concept's headings, with no body.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct OutlineParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Bundle-relative concept path including a reserved-namespace prefix,
    /// e.g. `memory/gotchas`.
    pub path: String,
    /// Argosy manifest name to read from; defaults to the local argosy.
    /// Unknown names error.
    pub argosy: Option<String>,
}

/// `edit_memory` parameters: replace one exact piece of text in a memory
/// document.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct EditParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Bundle-relative memory path, e.g. `memory/gotchas`.
    pub path: String,
    /// The text to replace, exactly as the document holds it, frontmatter
    /// excluded. It must occur exactly once in the body; include more of
    /// the surrounding text when it does not.
    pub old_text: String,
    /// What replaces it. May be empty, to delete the text.
    pub new_text: String,
    /// The concept's `digest` as last read. When given, the edit is refused
    /// with a conflict if the document changed since. When omitted, the
    /// edit applies to the document as it stands: two agents changing
    /// different parts of one note both succeed.
    pub expected_digest: Option<String>,
}

/// Write parameters (`write_memory`, `write_rule`, `write_document`).
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct WriteParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Bundle-relative concept path including the namespace prefix;
    /// namespace-contract violations are rejected.
    pub path: String,
    /// Full concept content: YAML frontmatter followed by the markdown body.
    pub content: String,
    /// The concept's `digest` as last read, to refuse overwriting a version
    /// nobody saw. Omit to use the digest this session last read or wrote
    /// for the path — or, when the session never touched it, to overwrite
    /// whatever is there (the old version stays in history).
    pub expected_digest: Option<String>,
}

/// Styleguide promotion targets accepted by the `promote` tool.
#[derive(Debug, Clone, Copy, Deserialize, rmcp::schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PromoteTarget {
    /// Promote to a prose concept under `document/`.
    Document,
    /// Promote to a `Styleguide Rule` under `styleguide/`; requires a
    /// description.
    #[serde(rename = "styleguide")]
    StyleguideRule,
}

/// `promote` parameters.
#[derive(Debug, Deserialize, rmcp::schemars::JsonSchema)]
pub struct PromoteParams {
    /// The project root to operate on.
    pub cwd: PathBuf,
    /// Bundle-relative memory path to promote; the source is never moved
    /// or deleted.
    pub source_path: String,
    /// `"document"` or `"styleguide"`.
    pub target: PromoteTarget,
    /// Bundle-relative path of the new concept; must not already exist.
    pub new_path: String,
    /// Description override; required when `target` is `styleguide` and the
    /// source has no description of its own.
    pub description: Option<String>,
}

/// Parses a bundle-relative concept path into a [`ConceptId`], surfacing the
/// library's spelling rules as a tool argument error.
pub(super) fn concept_id(path: &str) -> Result<ConceptId> {
    path.parse()
}

/// Parses full markdown-with-frontmatter into a [`Concept`].
pub(super) fn parse_concept(content: &str) -> Result<Concept> {
    content.parse()
}
