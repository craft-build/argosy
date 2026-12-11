//! The local argosy as the store holds it: [`LocalArgosy`]'s write surface,
//! committed through [`Store::commit_local`], so an expectation is checked
//! under the project lock and two sessions in two processes cannot overwrite
//! each other.
//!
//! Both writers refuse the same edits: the rules live in [`super`], and this
//! module only decides where the content comes from and where it goes.

use std::path::Path;

use snafu::ensure;

use crate::bundle::{Argosy, Namespace};
use crate::concept::{Concept, ConceptId};
use crate::error::{
    ConceptExistsSnafu, ConceptNotFoundSnafu, EditConflictGoneSnafu, EditConflictSnafu, Error,
    NotAnArgosySnafu, Result, ValidationSnafu,
};
use crate::store::{Digest, Edit, Expect, Pack, PackFile, Store, StoreError};

use super::{
    Promotion, PromotionTarget, check_bundle_name, check_delete, file_path, initial_manifest,
    prepare_write, promotion_draft, replace_once, resolve_rel, unmet,
};

/// What an import left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imported {
    /// Files the bundle did not have, now stored.
    pub added: Vec<String>,
    /// Files already there, byte for byte.
    pub unchanged: usize,
    /// Files that were there with other content, replaced because the import
    /// was allowed to.
    pub replaced: Vec<String>,
}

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

    /// Creates the project's local bundle in the store: the root
    /// `argosy.md` (version `0.1.0`) and nothing else, since a pack holds
    /// files, not directories. Refuses when the project already has one. See
    /// [`LocalArgosy::init`], which writes the same manifest into a
    /// directory.
    pub fn init(store: &Store, slug: &str, name: &str, description: Option<&str>) -> Result<Self> {
        check_bundle_name(name)?;
        let bytes = initial_manifest(name, description)?
            .to_string()
            .into_bytes();
        store.commit_local::<_, Error>(slug, |content| {
            ensure!(
                content.is_empty(),
                ValidationSnafu {
                    reason: match content
                        .get("argosy.md")
                        .and_then(|bytes| Concept::from_bytes(bytes, "argosy.md").ok())
                        .and_then(|manifest| {
                            manifest.frontmatter_str("name").map(str::to_string)
                        })
                    {
                        Some(name) => format!(
                            "`{name}` is already this project's local bundle; `argosy import <dir>` \
                             adds files to it"
                        ),
                        None => "this project already has files in the store; `argosy import \
                                <dir>` adds to them"
                            .to_string(),
                    },
                }
            );
            Ok((
                (),
                vec![Edit::Put {
                    file: PackFile {
                        path: "argosy.md".to_string(),
                        bytes,
                        executable: false,
                    },
                    expect: Expect::Absent,
                }],
            ))
        })?;
        Self::open(store, slug)
    }

    /// The local bundle opened for reading, from a fresh snapshot: what
    /// `validate` and `package` run on. It must open as an argosy, as
    /// [`Self::open`] required one to.
    pub fn argosy(&self) -> Result<Argosy> {
        match self.pack()? {
            Some(pack) => Ok(Argosy::from_pack(pack)?),
            None => NotAnArgosySnafu {
                path: self.store.project_dir(&self.slug)?,
                reason: "no local bundle for this project in the store — run `argosy init` \
                         in the project root"
                    .to_string(),
            }
            .fail(),
        }
    }

    /// Loads the files of the bundle at `dir` into the local bundle, under
    /// the project lock: a file the bundle lacks is added, one already there
    /// byte for byte is left alone, and one there with other content is
    /// refused unless `overwrite` is set, when it is replaced. Nothing is
    /// deleted.
    ///
    /// The bundle as it would be left is validated first, to the standard of
    /// `argosy validate`: an error finding refuses the whole import, and
    /// nothing is written. Neither is a differing file, unless `overwrite`.
    pub fn import(&self, dir: impl AsRef<Path>, overwrite: bool) -> Result<Imported> {
        let dir = dir.as_ref();
        let incoming = crate::package::pack_files(dir)?;
        self.store
            .commit_local::<_, Error>(&self.slug, |content| {
                let mut report = Imported::default();
                let mut edits = Vec::new();
                let mut merged: Vec<PackFile> = content.files().cloned().collect();
                let mut conflicts = Vec::new();
                for file in incoming {
                    match content.digest(&file.path) {
                        Some(digest) if digest == Digest::of(&file.bytes) => {
                            report.unchanged += 1;
                        }
                        Some(_) if !overwrite => conflicts.push(file.path.clone()),
                        Some(_) => {
                            merged.retain(|have| have.path != file.path);
                            report.replaced.push(file.path.clone());
                            edits.push(Edit::Put {
                                file: file.clone(),
                                expect: Expect::Any,
                            });
                            merged.push(file);
                        }
                        None => {
                            report.added.push(file.path.clone());
                            edits.push(Edit::Put {
                                file: file.clone(),
                                expect: Expect::Absent,
                            });
                            merged.push(file);
                        }
                    }
                }
                if !conflicts.is_empty() {
                    return ValidationSnafu {
                        reason: format!(
                            "{} file(s) in `{}` differ from the stored bundle ({}); nothing was \
                             imported — pass `--overwrite` to replace them",
                            conflicts.len(),
                            dir.display(),
                            conflicts.join(", ")
                        ),
                    }
                    .fail();
                }
                let validation = Argosy::validate_staged(&merged);
                let errors = validation
                    .findings()
                    .iter()
                    .filter(|finding| finding.severity == crate::bundle::Severity::Error)
                    .count();
                ensure!(
                    errors == 0,
                    ValidationSnafu {
                        reason: format!(
                            "{errors} finding(s) would make the local bundle invalid; nothing was \
                             imported:\n{validation}"
                        )
                    }
                );
                Ok((report, edits))
            })
            .map(|commit| commit.value)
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

    /// Replaces the one occurrence of `old_text` in the body of the memory
    /// concept at `id` with `new_text`, reading and writing under the
    /// project lock: the text is looked for in the version that is there
    /// when the edit lands, so two sessions changing different parts of one
    /// note both succeed, and the previous version stays in history.
    ///
    /// Fails when `old_text` is missing from the body or occurs there more
    /// than once; `expect` is checked as for any write. There is no
    /// directory counterpart: the edit is only safe under the lock.
    pub fn edit_memory(
        &self,
        id: &ConceptId,
        old_text: &str,
        new_text: &str,
        expect: Expect,
    ) -> Result<Written> {
        let rel = resolve_rel(&Namespace::Memory, id)?;
        let path = file_path(id);
        self.store
            .commit_local::<_, Error>(&self.slug, |content| {
                let found = content.digest(&path);
                if let Some(err) = unmet(expect, id, found) {
                    return Err(err);
                }
                let Some(bytes) = content.get(&path) else {
                    return ConceptNotFoundSnafu { id: id.clone() }.fail();
                };
                let current = Concept::from_bytes(bytes, &rel)?;
                let body = replace_once(&current, id, old_text, new_text)?;
                let (_, edited) = prepare_write(
                    &Namespace::Memory,
                    id,
                    &Concept::new(current.frontmatter().clone(), body)?,
                )?;
                let bytes = edited.to_string().into_bytes();
                Ok((
                    Written {
                        digest: Digest::of(&bytes),
                        bytes: bytes.len() as u64,
                        path: path.clone(),
                        created: false,
                    },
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
            .map_err(conflict)
            .map(|commit| commit.value)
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
