//! The local argosy as the store holds it: [`LocalArgosy`]'s write surface,
//! committed through [`Store::commit_local`], so an expectation is checked
//! under the project lock and two sessions in two processes cannot overwrite
//! each other.
//!
//! Both writers refuse the same edits: the rules live in [`super`], and this
//! module only decides where the content comes from and where it goes.

use snafu::ensure;

use crate::bundle::{Argosy, Namespace};
use crate::concept::{Concept, ConceptId};
use crate::error::{
    ConceptExistsSnafu, ConceptNotFoundSnafu, EditConflictGoneSnafu, EditConflictSnafu, Error,
    NotAnArgosySnafu, Result, ValidationSnafu,
};
use crate::store::{Digest, Edit, Expect, Pack, PackFile, Store, StoreError};

use super::{
    Promotion, PromotionTarget, check_delete, file_path, prepare_write, promotion_draft,
    resolve_rel, unmet,
};

/// What a write left behind: the file as a pack names it, its digest, and
/// whether the write created it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    /// The concept's bundle-relative file path.
    pub path: String,
    /// SHA-256 of the stored file: what [`Expect::Is`] checks.
    pub digest: Digest,
    /// The stored file's size.
    pub bytes: u64,
    /// True iff no file was there before.
    pub created: bool,
}

/// What a delete removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    /// The removed file's bundle-relative path.
    pub path: String,
    /// The removed file's digest.
    pub digest: Digest,
}

/// The local argosy as the store holds it: `LocalArgosy`'s write surface,
/// committed through `Store::commit_local`.
///
/// Reads take a fresh snapshot each call, so nothing cached goes stale; the
/// manifest name is the one read at [`StoredArgosy::open`].
#[derive(Debug, Clone)]
pub struct StoredArgosy {
    store: Store,
    slug: String,
    name: String,
}

impl StoredArgosy {
    /// Refuses, as `ProjectContext::open_project` does, when the project has
    /// no local bundle that opens as an argosy.
    pub fn open(store: &Store, slug: &str) -> Result<Self> {
        let Some(pack) = store.open_local(slug)? else {
            return NotAnArgosySnafu {
                path: store.project_dir(slug)?,
                reason: "no local bundle for this project in the store — run `argosy init` \
                         in the project root"
                    .to_string(),
            }
            .fail();
        };
        let name = match Argosy::read_manifest(&pack, pack.path()) {
            Ok(manifest) => manifest.name().to_string(),
            Err(error) => {
                return NotAnArgosySnafu {
                    path: pack.path().to_path_buf(),
                    reason: format!(
                        "{error:#} — run `argosy init` in the project root to replace it"
                    ),
                }
                .fail();
            }
        };
        Ok(Self {
            store: store.clone(),
            slug: slug.to_string(),
            name,
        })
    }

    /// The store the local bundle is in.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The project's slug.
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// The bundle's manifest name.
    pub fn name(&self) -> Result<String> {
        Ok(self.name.clone())
    }

    /// The content at `path`; `None` when the bundle has no such file.
    pub fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(pack) = self.pack()? else {
            return Ok(None);
        };
        match pack.read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(StoreError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// The digest of the content at `path`: what [`Expect::Is`] checks.
    pub fn digest(&self, path: &str) -> Result<Option<Digest>> {
        Ok(self
            .pack()?
            .and_then(|pack| pack.entry(path).map(|entry| entry.digest)))
    }

    /// Writes `concept` at `id` in `namespace`; see
    /// [`LocalArgosy::write_concept_expecting`], whose checks this shares and
    /// whose race it has not: the expectation is checked under the lock.
    pub fn write_concept(
        &self,
        namespace: Namespace,
        id: &ConceptId,
        concept: &Concept,
        expect: Expect,
    ) -> Result<Written> {
        // Pure rule failures come before any lock.
        let (_, concept) = prepare_write(&namespace, id, concept)?;
        let path = file_path(id);
        let bytes = concept.to_string().into_bytes();
        let written = Written {
            digest: Digest::of(&bytes),
            bytes: bytes.len() as u64,
            path: path.clone(),
            created: false,
        };
        let commit = self
            .store
            .commit_local::<_, Error>(&self.slug, |content| {
                if let Some(err) = unmet(expect, id, content.digest(&path)) {
                    return Err(err);
                }
                let created = content.get(&path).is_none();
                Ok((
                    created,
                    vec![Edit::Put {
                        file: PackFile {
                            path: path.clone(),
                            bytes,
                            executable: false,
                        },
                        expect,
                    }],
                ))
            })
            .map_err(conflict)?;
        Ok(Written {
            created: commit.value,
            ..written
        })
    }

    /// Deletes the concept at `id` in `namespace`; see
    /// [`LocalArgosy::delete_concept_expecting`].
    pub fn delete_concept(
        &self,
        namespace: Namespace,
        id: &ConceptId,
        expect: Expect,
    ) -> Result<Deleted> {
        let rel = resolve_rel(&namespace, id)?;
        self.store
            .commit_local::<_, Error>(&self.slug, |content| {
                let path = file_path(id);
                let found = content.digest(&path);
                if let Some(err) = unmet(expect, id, found) {
                    return Err(err);
                }
                check_delete(&namespace, id, &rel, found.is_some())?;
                let digest = found.expect("check_delete refused a missing file");
                Ok((
                    Deleted {
                        path: path.clone(),
                        digest,
                    },
                    vec![Edit::Delete { path, expect }],
                ))
            })
            .map(|commit| commit.value)
            .map_err(conflict)
    }

    /// [`LocalArgosy::promote_memory_expecting`]: the source must still match
    /// `expect`, the target must be absent, and both are checked under the
    /// lock, from the one version the draft is computed of.
    pub fn promote_memory(
        &self,
        source: &ConceptId,
        target: PromotionTarget,
        new_id: &ConceptId,
        description: Option<&str>,
        expect: Expect,
    ) -> Result<Promotion> {
        let source_rel = source.to_relative_path();
        let under_memory = matches!(
            source_rel.components().next(),
            Some(std::path::Component::Normal(c)) if c == std::ffi::OsStr::new("memory")
        );
        ensure!(
            under_memory,
            ValidationSnafu {
                reason: format!("promotion source `{source}` must name a concept under `memory/`")
            }
        );
        let source_path = file_path(source);
        self.store
            .commit_local::<_, Error>(&self.slug, |content| {
                let Some(source_bytes) = content.get(&source_path) else {
                    return ConceptNotFoundSnafu { id: source.clone() }.fail();
                };
                if let Some(err) = unmet(expect, source, Some(Digest::of(source_bytes))) {
                    return Err(err);
                }
                let source_concept = Concept::from_bytes(source_bytes, &source_rel)?;
                let (target_ns, drafted) =
                    promotion_draft(source, &source_rel, &source_concept, target, description)?;

                // No silent overwrites: a collision is an error.
                let _ = resolve_rel(&target_ns, new_id)?;
                let new_path = file_path(new_id);
                ensure!(
                    content.get(&new_path).is_none(),
                    ConceptExistsSnafu { id: new_id.clone() }
                );
                // Namespace-contract checks apply to the draft too.
                let _ = prepare_write(&target_ns, new_id, &drafted)?;
                Ok((
                    drafted.clone(),
                    vec![Edit::Put {
                        file: PackFile {
                            path: new_path,
                            bytes: drafted.to_string().into_bytes(),
                            executable: false,
                        },
                        expect: Expect::Absent,
                    }],
                ))
            })
            .map(|commit| Promotion {
                source_id: source.clone(),
                target,
                drafted: commit.value,
            })
            .map_err(|error| match error {
                // The target was taken between the check above and the edit's.
                Error::Store {
                    source: StoreError::Conflict { .. },
                } => ConceptExistsSnafu { id: new_id.clone() }.build(),
                other => other,
            })
    }

    /// Writes a memory concept; see [`StoredArgosy::write_concept`].
    pub fn write_memory(
        &self,
        id: &ConceptId,
        concept: &Concept,
        expect: Expect,
    ) -> Result<Written> {
        self.write_concept(Namespace::Memory, id, concept, expect)
    }

    /// Deletes a memory concept; see [`StoredArgosy::delete_concept`].
    pub fn delete_memory(&self, id: &ConceptId, expect: Expect) -> Result<Deleted> {
        self.delete_concept(Namespace::Memory, id, expect)
    }

    /// Writes a styleguide rule; see [`StoredArgosy::write_concept`].
    pub fn write_rule(&self, id: &ConceptId, concept: &Concept, expect: Expect) -> Result<Written> {
        self.write_concept(Namespace::Styleguide, id, concept, expect)
    }

    /// Deletes a styleguide rule; see [`StoredArgosy::delete_concept`].
    pub fn delete_rule(&self, id: &ConceptId, expect: Expect) -> Result<Deleted> {
        self.delete_concept(Namespace::Styleguide, id, expect)
    }

    /// Writes a document; see [`StoredArgosy::write_concept`].
    pub fn write_document(
        &self,
        id: &ConceptId,
        concept: &Concept,
        expect: Expect,
    ) -> Result<Written> {
        self.write_concept(Namespace::Document, id, concept, expect)
    }

    /// Deletes a document; see [`StoredArgosy::delete_concept`].
    pub fn delete_document(&self, id: &ConceptId, expect: Expect) -> Result<Deleted> {
        self.delete_concept(Namespace::Document, id, expect)
    }

    /// The project's local pack, freshly read; `None` before the first write.
    fn pack(&self) -> Result<Option<Pack>> {
        Ok(self.store.open_local(&self.slug)?)
    }
}

/// The store's own refusal of an edit's expectation, as the library's.
///
/// Each writer checks the expectation in its closure, under the same lock, so
/// this is the backstop for an edit that reaches the store's check.
fn conflict(error: Error) -> Error {
    match error {
        Error::Store {
            source: StoreError::Conflict { path, found },
        } => match found {
            Some(found) => EditConflictSnafu { path, found }.build(),
            None => EditConflictGoneSnafu { path }.build(),
        },
        other => other,
    }
}
