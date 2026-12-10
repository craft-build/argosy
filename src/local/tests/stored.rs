//! The store-held local argosy: the same refusals as the directory, the
//! expectation checked under the lock, and history as the way back from a
//! bad edit.

use std::fs;

use tempfile::TempDir;

use super::{id, note_concept};
use crate::Namespace;
use crate::concept::Concept;
use crate::error::Error;
use crate::local::{LocalArgosy, PromotionTarget, StoredArgosy};
use crate::store::{Digest, Edit, Expect, PackFile, Store};
use crate::testutil::{fixture_copy, stored_of};

fn untyped() -> Concept {
    Concept::from_str("# Just prose\n").unwrap()
}

fn skill_without_description() -> Concept {
    Concept::from_str("---\ntype: Skill\n---\n# Deploy\n\nSteps.\n").unwrap()
}

/// Both writers, over the same fixture, through one surface.
trait Writer {
    fn write(
        &self,
        namespace: Namespace,
        id: &crate::concept::ConceptId,
        concept: &Concept,
    ) -> crate::Result<()>;
    fn delete(&self, namespace: Namespace, id: &crate::concept::ConceptId) -> crate::Result<()>;
    fn promote(
        &self,
        source: &crate::concept::ConceptId,
        target: PromotionTarget,
        new_id: &crate::concept::ConceptId,
        description: Option<&str>,
    ) -> crate::Result<()>;
}

impl Writer for LocalArgosy {
    fn write(
        &self,
        namespace: Namespace,
        id: &crate::concept::ConceptId,
        concept: &Concept,
    ) -> crate::Result<()> {
        self.write_concept(namespace, id, concept).map(drop)
    }

    fn delete(&self, namespace: Namespace, id: &crate::concept::ConceptId) -> crate::Result<()> {
        LocalArgosy::delete_concept(self, namespace, id)
    }

    fn promote(
        &self,
        source: &crate::concept::ConceptId,
        target: PromotionTarget,
        new_id: &crate::concept::ConceptId,
        description: Option<&str>,
    ) -> crate::Result<()> {
        LocalArgosy::promote_memory(self, source, target, new_id, description).map(drop)
    }
}

impl Writer for StoredArgosy {
    fn write(
        &self,
        namespace: Namespace,
        id: &crate::concept::ConceptId,
        concept: &Concept,
    ) -> crate::Result<()> {
        StoredArgosy::write_concept(self, namespace, id, concept, Expect::Any).map(drop)
    }

    fn delete(&self, namespace: Namespace, id: &crate::concept::ConceptId) -> crate::Result<()> {
        StoredArgosy::delete_concept(self, namespace, id, Expect::Any).map(drop)
    }

    fn promote(
        &self,
        source: &crate::concept::ConceptId,
        target: PromotionTarget,
        new_id: &crate::concept::ConceptId,
        description: Option<&str>,
    ) -> crate::Result<()> {
        StoredArgosy::promote_memory(self, source, target, new_id, description, Expect::Any)
            .map(drop)
    }
}

#[test]
fn both_writers_refuse_the_same_edits() {
    let directory = fixture_copy("valid-acme-billing");
    let local = LocalArgosy::open(directory.path()).unwrap();
    let fixture = fixture_copy("valid-acme-billing");
    let (stored, _scratch) = stored_of(fixture.path());

    // A memory note whose `sources` is a scalar, written the way both writers accept.
    let bad_sources = Concept::from_str(
        "---\ntype: Session Note\ndescription: d\nsources: jira-123\n---\nBody.\n",
    )
    .unwrap();
    local
        .write_memory(&id("memory/bad-sources"), &bad_sources)
        .unwrap();
    stored
        .write_memory(&id("memory/bad-sources"), &bad_sources, Expect::Any)
        .unwrap();

    type Step = Box<dyn Fn(&dyn Writer) -> crate::Result<()>>;
    type Check = fn(&Error) -> bool;
    let cases: Vec<(&str, Step, Check)> = vec![
        (
            "custom namespace",
            Box::new(|w| {
                w.write(
                    Namespace::custom("roadmap")?,
                    &id("roadmap/plans-2"),
                    &note_concept(),
                )
            }),
            |e| matches!(e, Error::Validation { reason } if reason.contains("producer-owned")),
        ),
        (
            "id outside the namespace",
            Box::new(|w| w.write(Namespace::Memory, &id("document/escaped"), &note_concept())),
            |e| matches!(e, Error::Validation { .. }),
        ),
        (
            "reserved filename",
            Box::new(|w| w.write(Namespace::Memory, &id("memory/index"), &note_concept())),
            |e| matches!(e, Error::ReservedFilename),
        ),
        (
            "DOC-1",
            Box::new(|w| w.write(Namespace::Document, &id("document/x"), &untyped())),
            |e| matches!(e, Error::NamespaceContractViolation { requirement, .. } if *requirement == "DOC-1"),
        ),
        (
            "STG-2",
            Box::new(|w| {
                w.write(
                    Namespace::Styleguide,
                    &id("styleguide/rust/naming/no-rule-type"),
                    &note_concept(),
                )
            }),
            |e| matches!(e, Error::NamespaceContractViolation { requirement, .. } if *requirement == "STG-2"),
        ),
        (
            "STG-3",
            Box::new(|w| {
                w.write(
                    Namespace::Styleguide,
                    &id("styleguide/rust/naming/no-desc"),
                    &Concept::from_str("---\ntype: Styleguide Rule\n---\n# Rule\n\nBody.\n")?,
                )
            }),
            |e| matches!(e, Error::NamespaceContractViolation { requirement, .. } if *requirement == "STG-3"),
        ),
        (
            "SKL-4",
            Box::new(|w| {
                w.write(
                    Namespace::Skill,
                    &id("skill/deploy-new"),
                    &skill_without_description(),
                )
            }),
            |e| matches!(e, Error::NamespaceContractViolation { requirement, .. } if *requirement == "SKL-4"),
        ),
        (
            "the SKL-2 delete",
            Box::new(|w| {
                w.delete(
                    Namespace::Skill,
                    &id("skill/rotate-api-keys/rotate-api-keys"),
                )
            }),
            |e| match e {
                Error::NamespaceContractViolation {
                    requirement,
                    detail,
                } => *requirement == "SKL-2" && detail.contains("`skill/rotate-api-keys/`"),
                _ => false,
            },
        ),
        (
            "a missing concept",
            Box::new(|w| w.delete(Namespace::Memory, &id("memory/nope"))),
            |e| matches!(e, Error::ConceptNotFound { .. }),
        ),
        (
            "a non-memory promote source",
            Box::new(|w| {
                w.promote(
                    &id("document/architecture"),
                    PromotionTarget::Document,
                    &id("document/x"),
                    None,
                )
            }),
            |e| matches!(e, Error::Validation { .. }),
        ),
        (
            "an unknown promote source",
            Box::new(|w| {
                w.promote(
                    &id("memory/nope"),
                    PromotionTarget::Document,
                    &id("document/x"),
                    None,
                )
            }),
            |e| matches!(e, Error::ConceptNotFound { .. }),
        ),
        (
            "a non-list `sources`",
            Box::new(|w| {
                w.promote(
                    &id("memory/bad-sources"),
                    PromotionTarget::Document,
                    &id("document/promoted-bad-sources"),
                    None,
                )
            }),
            |e| matches!(e, Error::Validation { reason } if reason.contains("is not a list")),
        ),
        (
            "a promote to styleguide without a description",
            Box::new(|w| {
                w.promote(
                    &id("memory/gotchas"),
                    PromotionTarget::StyleguideRule,
                    &id("styleguide/general/rate-limit-retry"),
                    None,
                )
            }),
            |e| matches!(e, Error::NamespaceContractViolation { requirement, .. } if *requirement == "STG-3"),
        ),
        (
            "a promote onto an existing concept",
            Box::new(|w| {
                w.promote(
                    &id("memory/gotchas"),
                    PromotionTarget::Document,
                    &id("document/architecture"),
                    None,
                )
            }),
            |e| matches!(e, Error::ConceptExists { .. }),
        ),
    ];

    for (name, step, is_expected) in &cases {
        let from_directory = step(&local).expect_err("the directory writer refused");
        let from_store = step(&stored).expect_err("the store writer refused");
        assert!(
            is_expected(&from_directory),
            "{name}: the case no longer fails as it should: {from_directory:?}"
        );
        assert_eq!(
            std::mem::discriminant(&from_directory),
            std::mem::discriminant(&from_store),
            "{name}: the directory says {from_directory:?}, the store {from_store:?}"
        );
        if let (
            Error::NamespaceContractViolation { requirement: a, .. },
            Error::NamespaceContractViolation { requirement: b, .. },
        ) = (&from_directory, &from_store)
        {
            assert_eq!(a, b, "{name}");
        }
    }

    // Nothing a refusal named was written, by either writer.
    assert!(directory.path().join("memory/gotchas.md").is_file());
    assert!(stored.read("memory/gotchas.md").unwrap().is_some());
    assert!(
        stored
            .read("document/promoted-bad-sources.md")
            .unwrap()
            .is_none()
    );
    assert!(stored.read("skill/deploy-new.md").unwrap().is_none());
    assert!(
        stored
            .read("styleguide/general/rate-limit-retry.md")
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_expectation_is_checked_under_the_lock() {
    let fixture = fixture_copy("valid-acme-billing");
    let (stored, scratch) = stored_of(fixture.path());
    // Another session: its own handle on the same store.
    let other =
        StoredArgosy::open(&Store::open(scratch.path().join("store")).unwrap(), "p").unwrap();

    let note = note_concept();
    let written = stored
        .write_memory(&id("memory/race"), &note, Expect::Absent)
        .unwrap();
    assert!(written.created);
    assert_eq!(
        stored.digest("memory/race.md").unwrap(),
        Some(written.digest)
    );

    // `Absent` on an existing path.
    let err = other
        .write_memory(&id("memory/race"), &note, Expect::Absent)
        .unwrap_err();
    assert!(matches!(err, Error::ConceptExists { .. }), "got {err:?}");

    // `Is(old)` after another handle's write: a conflict naming what is there now.
    let revised = Concept::from_str("---\ntype: Session Note\n---\n# Revised\n\nBody.\n").unwrap();
    let second = other
        .write_memory(&id("memory/race"), &revised, Expect::Any)
        .unwrap();
    assert_eq!(second.digest, Digest::of(revised.to_string().as_bytes()));
    let err = stored
        .write_memory(&id("memory/race"), &note, Expect::Is(written.digest))
        .unwrap_err();
    assert!(
        matches!(err, Error::EditConflict { ref path, found } if path == "memory/race" && found == second.digest),
        "got {err:?}"
    );
    assert_eq!(
        stored.read("memory/race.md").unwrap(),
        Some(revised.to_string().into_bytes())
    );

    // A delete of a missing file, and one of a file changed since it was read.
    let err = stored
        .delete_memory(&id("memory/never-there"), Expect::Is(written.digest))
        .unwrap_err();
    assert!(matches!(err, Error::EditConflictGone { .. }), "got {err:?}");
    let err = other
        .delete_memory(&id("memory/race"), Expect::Is(written.digest))
        .unwrap_err();
    assert!(matches!(err, Error::EditConflict { .. }), "got {err:?}");
    assert!(stored.read("memory/race.md").unwrap().is_some());

    // The digest as it stands is met, and reports what it removed.
    let deleted = stored
        .delete_memory(&id("memory/race"), Expect::Is(second.digest))
        .unwrap();
    assert_eq!(deleted.digest, second.digest);
    assert_eq!(stored.read("memory/race.md").unwrap(), None);
    assert_eq!(stored.digest("memory/race.md").unwrap(), None);

    // `Absent` on a path that is gone is met by a write: it creates the file again.
    let again = other
        .write_memory(&id("memory/race"), &note, Expect::Absent)
        .unwrap();
    assert!(again.created);
}

#[test]
fn promote_refuses_a_target_another_session_created_first() {
    let fixture = fixture_copy("valid-acme-billing");
    let (stored, scratch) = stored_of(fixture.path());
    let other =
        StoredArgosy::open(&Store::open(scratch.path().join("store")).unwrap(), "p").unwrap();
    let target = "document/rate-limit-retry-gotcha";
    let source_before = stored.read("memory/gotchas.md").unwrap().unwrap();

    // The target is absent when the session looks.
    assert_eq!(stored.read(&format!("{target}.md")).unwrap(), None);
    // ...and taken before the commit.
    let taken = Concept::from_str("---\ntype: Decision\n---\nSomeone else's note.\n").unwrap();
    other
        .write_document(&id(target), &taken, Expect::Absent)
        .unwrap();

    let err = stored
        .promote_memory(
            &id("memory/gotchas"),
            PromotionTarget::Document,
            &id(target),
            None,
            Expect::Any,
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::ConceptExists { ref id } if id.as_str() == target),
        "got {err:?}"
    );
    assert_eq!(
        stored.read("memory/gotchas.md").unwrap(),
        Some(source_before)
    );
    assert_eq!(
        stored.read(&format!("{target}.md")).unwrap(),
        Some(taken.to_string().into_bytes()),
        "the other session's write is intact"
    );

    // The same through a second handle's stale `Absent` put: the store's own check.
    let error = other
        .store()
        .commit_local_edits(
            "p",
            vec![Edit::Put {
                file: PackFile {
                    path: format!("{target}.md"),
                    bytes: b"late".to_vec(),
                    executable: false,
                },
                expect: Expect::Absent,
            }],
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            crate::store::StoreError::Conflict {
                path: _,
                found: Some(_)
            }
        ),
        "{error}"
    );
}

#[test]
fn a_bad_edit_is_undone_from_history() {
    let fixture = fixture_copy("valid-acme-billing");
    let (stored, _scratch) = stored_of(fixture.path());
    let v1 = stored.digest("memory/gotchas.md").unwrap().unwrap();
    let original = stored.read("memory/gotchas.md").unwrap().unwrap();

    let bad = "---\ntype: Session Note\n---\n# Gotchas\n\nWrong, all of it.\n";
    stored
        .write_memory(&id("memory/gotchas"), &bad.parse().unwrap(), Expect::Is(v1))
        .unwrap();
    let v2 = stored.digest("memory/gotchas.md").unwrap().unwrap();
    assert_ne!(v1, v2);

    // Undo: the version before the bad edit, read from history, written back
    // only if the bad edit is still what is there.
    let history = stored.store().history("p").unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0].version.pack,
        stored.store().snapshot("p").unwrap().project.previous[0].pack
    );
    assert_eq!(history[0].changed, ["memory/gotchas.md"]);
    let before = stored
        .store()
        .read_version("p", history[0].version.pack, "memory/gotchas.md")
        .unwrap()
        .unwrap();
    assert_eq!(before, original);
    let restored: Concept = String::from_utf8(before).unwrap().parse().unwrap();
    let written = stored
        .write_memory(&id("memory/gotchas"), &restored, Expect::Is(v2))
        .unwrap();
    assert!(!written.created);
    assert_eq!(
        stored.read("memory/gotchas.md").unwrap(),
        Some(original.clone())
    );

    // Packs are named by their content, so the restore lands back on the
    // version it restored: the bad edit is now the one history keeps.
    assert_eq!(stored.digest("memory/gotchas.md").unwrap(), Some(v1));
    let history = stored.store().history("p").unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].changed, ["memory/gotchas.md"]);
    let bad_version = String::from_utf8(
        stored
            .store()
            .read_version("p", history[0].version.pack, "memory/gotchas.md")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(bad_version, bad);
}

#[test]
fn open_refuses_a_project_without_a_local_bundle() {
    let scratch = TempDir::new().unwrap();
    let store = Store::open(scratch.path().join("store")).unwrap();
    let err = StoredArgosy::open(&store, "p").unwrap_err();
    assert!(matches!(err, Error::NotAnArgosy { .. }), "got {err:?}");
    assert!(err.to_string().contains("argosy init"), "{err}");

    // A local pack whose manifest does not read is refused the same way, naming the pack.
    store
        .commit_local_edits(
            "p",
            vec![Edit::Put {
                file: PackFile {
                    path: "memory/a.md".to_string(),
                    bytes: b"---\ntype: Note\n---\nNo manifest above me.\n".to_vec(),
                    executable: false,
                },
                expect: Expect::Absent,
            }],
        )
        .unwrap();
    let err = StoredArgosy::open(&store, "p").unwrap_err();
    assert!(matches!(err, Error::NotAnArgosy { .. }), "got {err:?}");
    let text = err.to_string();
    assert!(text.contains(".pack"), "names the pack file: {text}");
    assert!(text.contains("argosy init"), "{text}");

    // And a project that has never been opened at all.
    let err = StoredArgosy::open(&store, "never").unwrap_err();
    assert!(matches!(err, Error::NotAnArgosy { .. }), "got {err:?}");
}

#[test]
fn reads_take_a_fresh_snapshot_each_call() {
    let fixture = fixture_copy("valid-acme-billing");
    let (stored, scratch) = stored_of(fixture.path());
    assert_eq!(stored.name().unwrap(), "acme-billing");
    assert_eq!(stored.slug(), "p");
    assert_eq!(stored.read("memory/nope.md").unwrap(), None);
    assert_eq!(stored.digest("memory/nope.md").unwrap(), None);

    let other =
        StoredArgosy::open(&Store::open(scratch.path().join("store")).unwrap(), "p").unwrap();
    let note = note_concept();
    let written = other
        .write_memory(&id("memory/fresh"), &note, Expect::Absent)
        .unwrap();
    assert_eq!(
        stored.read("memory/fresh.md").unwrap(),
        Some(note.to_string().into_bytes())
    );
    assert_eq!(
        stored.digest("memory/fresh.md").unwrap(),
        Some(written.digest)
    );
    assert_eq!(written.bytes, note.to_string().len() as u64);
    assert_eq!(written.path, "memory/fresh.md");
    assert!(
        fs::read_to_string(fixture.path().join("memory/gotchas.md")).is_ok(),
        "the directory the pack was read from is untouched"
    );
}
