//! The local (writable) argosy: the one bundle tools may write to.

mod ops;
mod stored;

#[cfg(test)]
mod tests;

use yaml_serde::{Mapping, Value};

use snafu::ensure;
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};

use crate::bundle::{Argosy, Manifest, Namespace, Severity};
use crate::concept::{Concept, ConceptId};
use crate::error::{
    ConceptExistsSnafu, ConceptNotFoundSnafu, EditTextAmbiguousSnafu, EditTextNotFoundSnafu,
    NamespaceContractViolationSnafu, ReservedFilenameSnafu, Result, ValidationSnafu,
};
use crate::store::{Digest, Expect};

pub use stored::{Deleted, Imported, StoredArgosy, Written};

/// The requirement ID under which a missing frontmatter `type` is reported when refusing a write.
fn conformance_requirement(namespace: &Namespace) -> &'static str {
    match namespace {
        Namespace::Document => "DOC-1",
        Namespace::Memory => "MEM-1",
        Namespace::Styleguide => "STG-1",
        _ => "OKF concept conformance",
    }
}

/// The `type` auto-filled onto a memory concept whose frontmatter carries no usable one.
///
/// Memory is the session-scratch namespace, so writes fill it in instead of rejecting.
const MEMORY_TYPE: &str = "Memory";

/// Returns `concept` unchanged when it already carries a `type`, else a copy
/// with `type: Memory` inserted (replacing an empty or non-string value).
fn with_memory_type(concept: &Concept) -> Result<Concept> {
    if concept.concept_type().is_some_and(|t| !t.trim().is_empty()) {
        return Ok(concept.clone());
    }
    let mut frontmatter = concept.frontmatter().clone();
    frontmatter.insert(
        Value::String("type".to_string()),
        Value::String(MEMORY_TYPE.to_string()),
    );
    Concept::new(frontmatter, concept.body().to_string())
}

/// True iff `inner` — a path relative to `skill/` — names a skill entry-point position: file
/// form `foo.md` at the top level, or directory form `foo/foo.md`.
fn is_skill_entry_point(inner: &Path) -> bool {
    let components: Vec<&str> = inner
        .components()
        .map(|c| match c {
            Component::Normal(s) => s.to_str().unwrap_or(""),
            _ => "",
        })
        .collect();
    match components.as_slice() {
        [file] => file.ends_with(".md"),
        [dir, file] if !dir.is_empty() => *file == format!("{dir}.md"),
        _ => false,
    }
}

/// The contract violation that keeps a `concept` out of `namespace` at bundle-relative path
/// `rel`, if any.
fn contract_violation(
    namespace: &Namespace,
    rel: &Path,
    concept: &Concept,
) -> Option<crate::error::Error> {
    if !concept.is_okf_conformant() {
        return Some(
            NamespaceContractViolationSnafu {
                requirement: conformance_requirement(namespace),
                detail: "concept has no frontmatter `type` (OKF concept conformance)".to_string(),
            }
            .build(),
        );
    }

    match namespace {
        Namespace::Styleguide => {
            if concept.concept_type().map(str::trim) != Some(crate::styleguide::TYPE) {
                return Some(
                    NamespaceContractViolationSnafu {
                        requirement: "STG-2",
                        detail: format!(
                            "styleguide rule must have `type: Styleguide Rule`, got `{}`",
                            concept.concept_type().unwrap_or("<none>")
                        ),
                    }
                    .build(),
                );
            }
            if concept.description().is_none_or(|d| d.trim().is_empty()) {
                return Some(
                    NamespaceContractViolationSnafu {
                        requirement: "STG-3",
                        detail: "styleguide rule must set a non-empty `description`; it is the \
                                 text consumers embed and match against"
                            .to_string(),
                    }
                    .build(),
                );
            }
            None
        }
        Namespace::Skill if is_skill_entry_point(rel.strip_prefix("skill").unwrap_or(rel)) => {
            // OKF conformance was checked above, so the checks' skip path can't hide a problem.
            let mut findings = Vec::new();
            crate::skill::entry_point_findings(rel, concept, &mut findings);
            findings
                .into_iter()
                .find(|f| f.severity == Severity::Error)
                .map(|f| {
                    NamespaceContractViolationSnafu {
                        requirement: f.id.unwrap_or("SKL-1"),
                        detail: f.message,
                    }
                    .build()
                })
        }
        _ => None,
    }
}

/// Refuses a name that cannot appear in an `argosy://` URI.
pub(crate) fn check_bundle_name(name: &str) -> Result<()> {
    ensure!(
        crate::bundle::is_safe_bundle_name(name),
        ValidationSnafu {
            reason: format!(
                "invalid bundle name `{name}`: only [A-Za-z0-9._-] are allowed (the name appears \
                 in `argosy://` URIs)"
            )
        }
    );
    Ok(())
}

/// A new bundle's root manifest: type `Argosy Manifest`, version `0.1.0`, the
/// name, and a description when one is given. What `argosy init` writes,
/// to a directory or into the store.
pub(crate) fn initial_manifest(name: &str, description: Option<&str>) -> Result<Concept> {
    let mut frontmatter = Mapping::new();
    let mut field = |key: &str, value: &str| {
        frontmatter.insert(
            Value::String(key.to_string()),
            Value::String(value.to_string()),
        );
    };
    field("type", Manifest::TYPE);
    field("name", name);
    field("argosy_version", "0.1.0");
    if let Some(description) = description {
        field("description", description);
    }
    Concept::new(frontmatter, format!("# {name}\n"))
}

/// The file a concept is stored at, as a pack lists it: the id with its
/// extension, `/`-separated on every platform.
pub(crate) fn file_path(id: &ConceptId) -> String {
    format!("{}.md", id.as_str())
}

/// `id`'s file in `namespace`, bundle-relative: where a directory holds it
/// and what a pack lists it under.
///
/// Refuses custom namespaces, ids outside the namespace, and reserved filenames.
fn resolve_rel(namespace: &Namespace, id: &ConceptId) -> Result<PathBuf> {
    if let Namespace::Custom(name) = namespace {
        return ValidationSnafu {
            reason: format!(
                "custom namespace `{name}` is producer-owned: the library does not know \
                 its concept contract, so it refuses to write into it"
            ),
        }
        .fail();
    }
    let rel = id.to_relative_path();
    let mut first = rel.components();
    let under_namespace = matches!(
        first.next(),
        Some(Component::Normal(c)) if c == std::ffi::OsStr::new(namespace.as_dir_name())
    ) && first.next().is_some();
    ensure!(
        under_namespace,
        ValidationSnafu {
            reason: format!(
                "concept id `{id}` is not under the `{}/` namespace",
                namespace.as_dir_name()
            )
        }
    );
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
    ensure!(
        !Namespace::RESERVED_FILENAMES.contains(&name),
        ReservedFilenameSnafu
    );
    Ok(rel)
}

/// What both writers settle before touching storage: the bundle-relative
/// path, and the concept as it is stored.
fn prepare_write(
    namespace: &Namespace,
    id: &ConceptId,
    concept: &Concept,
) -> Result<(PathBuf, Concept)> {
    let rel = resolve_rel(namespace, id)?;
    // Memory is the only namespace that auto-fills the OKF `type` instead of rejecting.
    let concept = if *namespace == Namespace::Memory {
        with_memory_type(concept)?
    } else {
        concept.clone()
    };
    if let Some(err) = contract_violation(namespace, &rel, &concept) {
        return Err(err);
    }
    Ok((rel, concept))
}

/// The body of the concept at `id` with the one occurrence of `old` replaced
/// by `new`: the rule behind a targeted edit, which every writer that
/// applies one checks before it writes.
///
/// The frontmatter is not searched: it is structured, and a whole-concept
/// write is the way to change it. `old` must occur exactly once, so the edit
/// names one place even after another edit moved the text around it.
fn replace_once(concept: &Concept, id: &ConceptId, old: &str, new: &str) -> Result<String> {
    ensure!(
        !old.is_empty(),
        ValidationSnafu {
            reason: "the text to replace must not be empty".to_string()
        }
    );
    let count = concept.body().matches(old).count();
    ensure!(
        count > 0,
        EditTextNotFoundSnafu {
            path: id.to_string()
        }
    );
    ensure!(
        count == 1,
        EditTextAmbiguousSnafu {
            path: id.to_string(),
            count,
        }
    );
    Ok(concept.body().replacen(old, new, 1))
}

/// Whether the concept at `rel` in `namespace` may go: it must be `present`,
/// and a directory-form skill's entry point alone is refused.
fn check_delete(namespace: &Namespace, id: &ConceptId, rel: &Path, present: bool) -> Result<()> {
    if !present {
        return ConceptNotFoundSnafu { id: id.clone() }.fail();
    }
    if *namespace == Namespace::Skill
        && let Ok(inner) = rel.strip_prefix("skill")
        && inner.components().count() == 2
        && is_skill_entry_point(inner)
    {
        // No argosy write API removes a whole skill directory, so the error must say what
        // to do out-of-band. Named relatively: a pack has no absolute path.
        let skill_dir = inner.parent().unwrap_or(inner);
        return NamespaceContractViolationSnafu {
            requirement: "SKL-2",
            detail: format!(
                "deleting `{rel:?}` alone would orphan the directory-form skill; \
                 remove the whole directory `skill/{}/` instead (out-of-band — no argosy \
                 API deletes skill directories)",
                skill_dir.display()
            ),
        }
        .fail();
    }
    Ok(())
}

/// What a promotion of `source_concept` (the concept at `source_rel`)
/// writes: the namespace, and the drafted concept with its provenance.
fn promotion_draft(
    source: &ConceptId,
    source_rel: &Path,
    source_concept: &Concept,
    target: PromotionTarget,
    description_override: Option<&str>,
) -> Result<(Namespace, Concept)> {
    let (target_ns, description) = match target {
        PromotionTarget::Document => (
            Namespace::Document,
            description_override
                .map(str::to_string)
                .or_else(|| source_concept.description().map(str::to_string)),
        ),
        PromotionTarget::StyleguideRule => {
            let description = description_override
                .map(str::to_string)
                .or_else(|| source_concept.description().map(str::to_string));
            ensure!(
                description.as_deref().is_some_and(|d| !d.trim().is_empty()),
                NamespaceContractViolationSnafu {
                    requirement: "STG-3",
                    detail: "a promoted styleguide rule needs a `description` (STG-3); \
                             the memory note has none and no override was given"
                        .to_string(),
                }
            );
            (Namespace::Styleguide, description)
        }
    };

    let mut frontmatter = source_concept.frontmatter().clone();
    if target == PromotionTarget::StyleguideRule {
        frontmatter.insert(
            Value::String("type".to_string()),
            Value::String(crate::styleguide::TYPE.to_string()),
        );
    }
    if let Some(description) = description {
        frontmatter.insert(
            Value::String("description".to_string()),
            Value::String(description),
        );
    }
    // Provenance: append, never replace — existing entries are preserved.
    let provenance = {
        let mut entry = Mapping::new();
        entry.insert(
            Value::String("resource".to_string()),
            Value::String(source_rel.to_string_lossy().replace('\\', "/")),
        );
        Value::Mapping(entry)
    };
    match frontmatter.get_mut("sources") {
        Some(Value::Sequence(sources)) => sources.push(provenance),
        // A hand-edited `sources` scalar must be surfaced, not silently replaced.
        Some(_) => {
            return ValidationSnafu {
                reason: format!(
                    "cannot promote `{source}`: its `sources` frontmatter is not a \
                     list — fix the memory concept before promoting"
                ),
            }
            .fail();
        }
        None => {
            frontmatter.insert(
                Value::String("sources".to_string()),
                Value::Sequence(vec![provenance]),
            );
        }
    }
    Ok((
        target_ns,
        Concept::new(frontmatter, source_concept.body().to_string())?,
    ))
}

/// The error for an edit of `id` whose `expect` does not hold where `found`
/// is what sits there now.
fn unmet(expect: Expect, id: &ConceptId, found: Option<Digest>) -> Option<crate::error::Error> {
    match expect {
        Expect::Any => None,
        Expect::Absent => found.map(|_| ConceptExistsSnafu { id: id.clone() }.build()),
        Expect::Is(digest) => match found {
            None => Some(
                crate::error::EditConflictGoneSnafu {
                    path: id.to_string(),
                }
                .build(),
            ),
            Some(found) if found != digest => Some(
                crate::error::EditConflictSnafu {
                    path: id.to_string(),
                    found,
                }
                .build(),
            ),
            Some(_) => None,
        },
    }
}

/// The local, writable argosy — the only type with write APIs.
///
/// Derefs to [`Argosy`], so every read API is available unchanged. It is
/// always a directory, since the write surface below writes files.
#[derive(Debug)]
pub struct LocalArgosy {
    argosy: Argosy,
    root: PathBuf,
}

impl Deref for LocalArgosy {
    type Target = Argosy;

    fn deref(&self) -> &Argosy {
        &self.argosy
    }
}

impl LocalArgosy {
    /// The directory this local argosy is written to. Unlike
    /// [`Argosy::root`], it is always known here.
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// What a promotion turns a memory concept into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotionTarget {
    /// A prose concept under `document/` (the default target).
    Document,
    /// A `type: Styleguide Rule` concept under `styleguide/`, held to the rule contract.
    StyleguideRule,
}

/// The outcome of a promotion: the source id (whose file stays byte-identical), the target
/// kind, and the drafted concept exactly as written.
#[derive(Debug, Clone)]
pub struct Promotion {
    /// The promoted memory concept's id, e.g. `memory/gotchas`.
    pub source_id: ConceptId,
    /// Which target namespace the draft was written to.
    pub target: PromotionTarget,
    /// The concept as written — present this for review before distribution.
    pub drafted: Concept,
}
