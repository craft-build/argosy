//! The write surface of [`LocalArgosy`]: namespace contracts, writes,
//! deletes, and promotion.

use std::fs;
use std::path::{Component, Path, PathBuf};

use snafu::{OptionExt, ResultExt, ensure};

use crate::bundle::{Argosy, Manifest, Namespace};
use crate::concept::{Concept, ConceptId};
use crate::error::{ConceptExistsSnafu, ConceptNotFoundSnafu, IoSnafu, Result, ValidationSnafu};
use crate::store::{Digest, Expect};
use yaml_serde::{Mapping, Value};

use super::LocalArgosy;
use super::{
    Deleted, Promotion, PromotionTarget, Written, check_delete, file_path, prepare_write,
    promotion_draft, resolve_rel, unmet,
};

impl LocalArgosy {
    /// Opens the bundle rooted at `path` as the local (writable) argosy.
    ///
    /// Same hard-failure semantics as [`Argosy::open`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let root = path.as_ref();
        Ok(Self {
            argosy: Argosy::open(root)?,
            root: root.to_path_buf(),
        })
    }

    /// Creates a new, empty argosy at `path` — the root `argosy.md` manifest (version
    /// `0.1.0`) plus the four reserved namespace directories — and opens it.
    ///
    /// Fails when a manifest already exists, when no name is given and none can be derived,
    /// or when the name falls outside the URI charset `[A-Za-z0-9._-]`.
    pub fn init(
        path: impl AsRef<Path>,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<Self> {
        let root = path.as_ref();
        let owned_name;
        let name = match name {
            Some(name) => name,
            None => {
                let resolved = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                owned_name = resolved
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                    .with_context(|| ValidationSnafu {
                        reason: format!(
                            "cannot derive a bundle name from `{}` (no final directory component); pass an explicit name",
                            root.display()
                        ),
                    })?;
                &owned_name
            }
        };
        ensure!(
            crate::bundle::is_safe_bundle_name(name),
            ValidationSnafu {
                reason: format!(
                    "invalid bundle name `{name}`: only [A-Za-z0-9._-] are allowed (the name appears in `argosy://` URIs)"
                )
            }
        );
        ensure!(
            !root.join("argosy.md").exists(),
            ValidationSnafu {
                reason: format!(
                    "`{}` already contains an argosy (an `argosy.md` manifest exists)",
                    root.display()
                )
            }
        );
        for namespace in Namespace::RESERVED {
            fs::create_dir_all(root.join(namespace)).context(IoSnafu {
                path: root.join(namespace),
            })?;
        }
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
        let concept = Concept::new(frontmatter, format!("# {name}\n"))?;
        concept.to_file(root.join("argosy.md"))?;
        Self::open(root)
    }

    /// Resolves `id` against `namespace`, returning the bundle-relative and
    /// absolute target paths.
    ///
    /// Refuses custom namespaces, ids outside the namespace, and reserved filenames.
    fn resolve_path(&self, namespace: &Namespace, id: &ConceptId) -> Result<(PathBuf, PathBuf)> {
        let rel = resolve_rel(namespace, id)?;
        let path = self.absolute(namespace, id, &rel)?;
        Ok((rel, path))
    }

    /// `rel` under this bundle's root.
    fn absolute(&self, namespace: &Namespace, id: &ConceptId, rel: &Path) -> Result<PathBuf> {
        let path = self.root.join(rel);
        // Defensive: never trust a joined path, even one the ConceptId parser vouches for.
        ensure!(
            path.starts_with(self.root.join(namespace.as_dir_name())),
            ValidationSnafu {
                reason: format!(
                    "concept id `{id}` resolved outside the `{}/` namespace directory",
                    namespace.as_dir_name()
                )
            }
        );
        Ok(path)
    }

    /// Writes `concept` at `id` in `namespace`, creating parent directories
    /// as needed, and returns the absolute path written.
    ///
    /// Overwriting is the deliberate edit path; the concept is validated *before* anything
    /// touches disk.
    pub fn write_concept(
        &self,
        namespace: Namespace,
        id: &ConceptId,
        concept: &Concept,
    ) -> Result<PathBuf> {
        self.write_concept_expecting(namespace, id, concept, Expect::Any)
            .map(|written| self.root.join(&written.path))
    }

    /// [`LocalArgosy::write_concept`] refusing to overwrite what does not
    /// match `expect`.
    ///
    /// Check-then-write: the file is read and compared before anything is
    /// written, so two *processes* can still race here. One process's
    /// sessions are serialised by the MCP server's own lock; across
    /// processes only the store checks an expectation atomically.
    pub fn write_concept_expecting(
        &self,
        namespace: Namespace,
        id: &ConceptId,
        concept: &Concept,
        expect: Expect,
    ) -> Result<Written> {
        let (rel, concept) = prepare_write(&namespace, id, concept)?;
        let path = self.absolute(&namespace, id, &rel)?;
        let found = file_digest(&path)?;
        if let Some(err) = unmet(expect, id, found) {
            return Err(err);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context(IoSnafu {
                path: parent.to_path_buf(),
            })?;
        }
        concept.to_file(&path)?;
        let stored = concept.to_string();
        Ok(Written {
            path: file_path(id),
            digest: Digest::of(stored.as_bytes()),
            bytes: stored.len() as u64,
            created: found.is_none(),
        })
    }

    /// Deletes the concept at `id` in `namespace`, pruning now-empty parent
    /// directories up to the namespace root.
    ///
    /// A directory-form skill's entry point alone is refused (remove the whole skill
    /// directory instead); file-form entry points delete normally.
    pub fn delete_concept(&self, namespace: Namespace, id: &ConceptId) -> Result<()> {
        self.delete_concept_expecting(namespace, id, Expect::Any)
            .map(drop)
    }

    /// [`LocalArgosy::delete_concept`] refusing to remove what does not match
    /// `expect`; as check-then-write as [`LocalArgosy::write_concept_expecting`].
    pub fn delete_concept_expecting(
        &self,
        namespace: Namespace,
        id: &ConceptId,
        expect: Expect,
    ) -> Result<Deleted> {
        let (rel, path) = self.resolve_path(&namespace, id)?;
        let found = file_digest(&path)?;
        if let Some(err) = unmet(expect, id, found) {
            return Err(err);
        }
        check_delete(&namespace, id, &rel, found.is_some())?;
        fs::remove_file(&path).context(IoSnafu { path: path.clone() })?;
        let digest = found.expect("check_delete refused a missing file");

        let ns_root = self.root.join(namespace.as_dir_name());
        let mut dir = path.parent();
        while let Some(d) = dir {
            if d == ns_root || !d.starts_with(&ns_root) {
                break;
            }
            if fs::remove_dir(d).is_err() {
                break; // non-empty or unreadable: leave the rest alone
            }
            dir = d.parent();
        }
        Ok(Deleted {
            path: file_path(id),
            digest,
        })
    }

    /// Writes a concept under `memory/`; see [`LocalArgosy::write_concept`].
    ///
    /// A missing or empty frontmatter `type` is auto-filled as `type: Memory` — MEM-1 still
    /// holds on disk.
    pub fn write_memory(&self, id: &ConceptId, concept: &Concept) -> Result<PathBuf> {
        self.write_concept(Namespace::Memory, id, concept)
    }

    /// Deletes a concept under `memory/`; see [`LocalArgosy::delete_concept`].
    pub fn delete_memory(&self, id: &ConceptId) -> Result<()> {
        self.delete_concept(Namespace::Memory, id)
    }

    /// Writes a rule concept under `styleguide/`, enforcing the rule
    /// contract; see [`LocalArgosy::write_concept`].
    pub fn write_rule(&self, id: &ConceptId, concept: &Concept) -> Result<PathBuf> {
        self.write_concept(Namespace::Styleguide, id, concept)
    }

    /// Deletes a rule concept under `styleguide/`.
    pub fn delete_rule(&self, id: &ConceptId) -> Result<()> {
        self.delete_concept(Namespace::Styleguide, id)
    }

    /// Writes a concept under `document/`; see [`LocalArgosy::write_concept`].
    pub fn write_document(&self, id: &ConceptId, concept: &Concept) -> Result<PathBuf> {
        self.write_concept(Namespace::Document, id, concept)
    }

    /// Deletes a concept under `document/`; see
    /// [`LocalArgosy::delete_concept`].
    pub fn delete_document(&self, id: &ConceptId) -> Result<()> {
        self.delete_concept(Namespace::Document, id)
    }

    /// Promotes the `memory/` concept at `source` into a new concept at
    /// `new_id` under the target namespace.
    ///
    /// The body is copied verbatim; frontmatter carries over with a `sources` entry appended,
    /// and styleguide targets also set `type: Styleguide Rule` plus a non-empty
    /// `description`.
    pub fn promote_memory(
        &self,
        source: &ConceptId,
        target: PromotionTarget,
        new_id: &ConceptId,
        description_override: Option<&str>,
    ) -> Result<Promotion> {
        self.promote_memory_expecting(source, target, new_id, description_override, Expect::Any)
    }

    /// [`LocalArgosy::promote_memory`] refusing a `source` that no longer
    /// matches `expect`: the draft is computed from the version the caller
    /// saw. The target must be absent either way.
    pub fn promote_memory_expecting(
        &self,
        source: &ConceptId,
        target: PromotionTarget,
        new_id: &ConceptId,
        description_override: Option<&str>,
        expect: Expect,
    ) -> Result<Promotion> {
        let source_rel = source.to_relative_path();
        let under_memory = matches!(
            source_rel.components().next(),
            Some(Component::Normal(c)) if c == std::ffi::OsStr::new("memory")
        );
        ensure!(
            under_memory,
            ValidationSnafu {
                reason: format!("promotion source `{source}` must name a concept under `memory/`")
            }
        );
        let source_path = self.root.join(&source_rel);
        let Some(source_bytes) = self.read(&source_rel)? else {
            return ConceptNotFoundSnafu { id: source.clone() }.fail();
        };
        if let Some(err) = unmet(expect, source, Some(Digest::of(&source_bytes))) {
            return Err(err);
        }
        let source_concept = Concept::from_bytes(&source_bytes, &source_path)?;
        let (target_ns, drafted) = promotion_draft(
            source,
            &source_rel,
            &source_concept,
            target,
            description_override,
        )?;

        // No silent overwrites: a collision is an error.
        let (_, new_path) = self.resolve_path(&target_ns, new_id)?;
        ensure!(
            !new_path.exists(),
            ConceptExistsSnafu { id: new_id.clone() }
        );
        // Reserved-filename, prefix, and namespace-contract checks apply to the draft too.
        self.write_concept_expecting(target_ns, new_id, &drafted, Expect::Absent)?;

        Ok(Promotion {
            source_id: source.clone(),
            target,
            drafted,
        })
    }
}

/// The digest of the file at `path`; `None` when no plain file sits there.
fn file_digest(path: &Path) -> Result<Option<Digest>> {
    if !path.is_file() {
        return Ok(None);
    }
    fs::read(path)
        .map(|bytes| Some(Digest::of(&bytes)))
        .context(IoSnafu {
            path: path.to_path_buf(),
        })
}
