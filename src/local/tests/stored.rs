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

/// A targeted edit is computed under the lock, against the version that is
/// there: two handles changing different parts of one note both land, while
/// an edit whose text is gone or ambiguous fails and writes nothing.
#[test]
fn edit_memory_replaces_once_under_the_lock_and_keeps_the_old_version() {
    let fixture = fixture_copy("valid-acme-billing");
    let (stored, scratch) = stored_of(fixture.path());
    let other =
        StoredArgosy::open(&Store::open(scratch.path().join("store")).unwrap(), "p").unwrap();

    let note =
        "---\ntype: Session Note\n---\n# Runbook\n\nRestart the cache.\n\nCheck the ledger.\n";
    stored
        .write_memory(
            &id("memory/runbook"),
            &note.parse().unwrap(),
            Expect::Absent,
        )
        .unwrap();
    let v1 = stored.digest("memory/runbook.md").unwrap().unwrap();

    // Both read v1; each replaces a different sentence; both land, the
    // second on top of the first.
    let first = stored
        .edit_memory(
            &id("memory/runbook"),
            "Restart the cache.",
            "Flush the cache.",
            Expect::Any,
        )
        .unwrap();
    assert!(!first.created);
    assert_eq!(first.path, "memory/runbook.md");
    assert_eq!(
        first.digest,
        Digest::of(
            b"---\ntype: Session Note\n---\n# Runbook\n\nFlush the cache.\n\nCheck the ledger.\n"
        )
    );
    let second = other
        .edit_memory(
            &id("memory/runbook"),
            "Check the ledger.",
            "Reconcile the ledger.",
            Expect::Any,
        )
        .unwrap();
    let v2 = stored.digest("memory/runbook.md").unwrap().unwrap();
    assert_eq!(second.digest, v2);
    assert_eq!(
        stored.read("memory/runbook.md").unwrap().unwrap(),
        b"---\ntype: Session Note\n---\n# Runbook\n\nFlush the cache.\n\nReconcile the ledger.\n"
            .to_vec(),
        "frontmatter and the rest of the body untouched"
    );

    // The text is not there any more: nothing is written.
    let err = stored
        .edit_memory(
            &id("memory/runbook"),
            "Restart the cache.",
            "x",
            Expect::Any,
        )
        .unwrap_err();
    assert!(
        matches!(err, Error::EditTextNotFound { ref path } if path == "memory/runbook"),
        "got {err:?}"
    );
    // It is there twice: the edit would not name one place.
    let err = other
        .edit_memory(&id("memory/runbook"), "the", "a", Expect::Any)
        .unwrap_err();
    assert!(
        matches!(err, Error::EditTextAmbiguous { count: 2, .. }),
        "got {err:?}"
    );
    // Empty, or outside memory: refused before the lock.
    let err = stored
        .edit_memory(&id("memory/runbook"), "", "x", Expect::Any)
        .unwrap_err();
    assert!(matches!(err, Error::Validation { .. }), "got {err:?}");
    let err = stored
        .edit_memory(&id("document/runbook"), "the", "a", Expect::Any)
        .unwrap_err();
    assert!(matches!(err, Error::Validation { .. }), "got {err:?}");
    assert_eq!(stored.digest("memory/runbook.md").unwrap(), Some(v2));

    // A missing note, and an explicit expectation that is stale.
    let err = stored
        .edit_memory(&id("memory/never-there"), "the", "a", Expect::Any)
        .unwrap_err();
    assert!(matches!(err, Error::ConceptNotFound { .. }), "got {err:?}");
    let err = other
        .edit_memory(&id("memory/runbook"), "the", "a", Expect::Is(v1))
        .unwrap_err();
    assert!(
        matches!(err, Error::EditConflict { ref found, .. } if *found == v2),
        "got {err:?}"
    );

    // The versions before each edit are in history, newest first.
    let history = stored.store().history("p").unwrap();
    let versions: Vec<Vec<u8>> = history
        .iter()
        .filter_map(|kept| {
            stored
                .store()
                .read_version("p", kept.version.pack, "memory/runbook.md")
                .unwrap()
        })
        .collect();
    assert_eq!(
        versions,
        [
            b"---\ntype: Session Note\n---\n# Runbook\n\nFlush the cache.\n\nCheck the ledger.\n"
                .to_vec(),
            note.as_bytes().to_vec(),
        ],
        "the version before each edit, newest first"
    );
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

#[test]
fn init_creates_the_bundle_in_the_store_and_refuses_a_second() {
    let scratch = TempDir::new().unwrap();
    let store = Store::open(scratch.path().join("store")).unwrap();
    let created = StoredArgosy::init(&store, "p", "notes", Some("Build notes.")).unwrap();
    assert_eq!(created.slug(), "p");
    assert_eq!(created.name().unwrap(), "notes");
    let manifest = String::from_utf8(created.read("argosy.md").unwrap().unwrap()).unwrap();
    assert!(
        manifest.contains("name: notes")
            && manifest.contains("description: Build notes.")
            && manifest.contains("argosy_version: 0.1.0"),
        "{manifest}"
    );
    assert_eq!(created.read("document/anything.md").unwrap(), None);
    // What it wrote validates clean, as `argosy init <path>`'s directory does.
    let bundle = created.argosy().unwrap();
    let pack = store.open_local("p").unwrap().unwrap();
    let report = crate::bundle::Argosy::validate_pack(&pack);
    assert!(report.is_conformant(), "{report}");
    assert_eq!(bundle.manifest().name(), "notes");

    // A second bundle for the project is refused, naming the one it has;
    // the first is untouched.
    let error = StoredArgosy::init(&store, "p", "other", None).unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("`notes` is already this project's local bundle"),
        "{text}"
    );
    assert_eq!(
        String::from_utf8(created.read("argosy.md").unwrap().unwrap()).unwrap(),
        manifest
    );

    // A name outside the URI charset is refused before anything is written.
    let error = StoredArgosy::init(&store, "q", "not a name", None).unwrap_err();
    assert!(error.to_string().contains("invalid bundle name"), "{error}");
    assert!(StoredArgosy::open(&store, "q").is_err());
}

/// The fixture as a directory to import from, with `path` rewritten to
/// `content` and `extra` added beside it.
fn incoming(path: &str, content: &str, extra: (&str, &str)) -> TempDir {
    let dir = fixture_copy("valid-acme-billing");
    fs::write(dir.path().join(path), content).unwrap();
    let new = dir.path().join(extra.0);
    fs::create_dir_all(new.parent().unwrap()).unwrap();
    fs::write(new, extra.1).unwrap();
    dir
}

#[test]
fn import_adds_skips_refuses_and_replaces() {
    let fixture = fixture_copy("valid-acme-billing");
    let (stored, _scratch) = stored_of(fixture.path());
    let files = crate::package::pack_files(fixture.path()).unwrap().len();
    let changed = "---\ntype: Note\ndescription: Changed on disk.\n---\nOther words.\n";
    let dir = incoming(
        "document/architecture.md",
        changed,
        (
            "document/new.md",
            "---\ntype: Note\ndescription: New.\n---\nNew.\n",
        ),
    );
    let before = stored.read("document/architecture.md").unwrap().unwrap();

    // A differing file is refused, and nothing else is taken either.
    let error = stored.import(dir.path(), false).unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("1 file(s)") && text.contains("document/architecture.md"),
        "{text}"
    );
    assert!(
        text.contains("--overwrite") && text.contains("nothing was imported"),
        "{text}"
    );
    assert_eq!(
        stored.read("document/architecture.md").unwrap(),
        Some(before.clone())
    );
    assert_eq!(stored.read("document/new.md").unwrap(), None);

    // Told to replace: the new file is added, the changed one replaced, and
    // the rest was already there.
    let report = stored.import(dir.path(), true).unwrap();
    assert_eq!(report.added, ["document/new.md"]);
    assert_eq!(report.replaced, ["document/architecture.md"]);
    assert_eq!(report.unchanged, files - 1);
    assert_eq!(
        stored.read("document/architecture.md").unwrap(),
        Some(changed.as_bytes().to_vec())
    );

    // The same directory again: everything is already there.
    let report = stored.import(dir.path(), true).unwrap();
    assert_eq!(report.added, Vec::<String>::new());
    assert_eq!(report.replaced, Vec::<String>::new());
    assert_eq!(report.unchanged, files + 1);

    // A file the bundle has and the directory lacks stays.
    assert!(stored.read("memory/gotchas.md").unwrap().is_some());
    assert!(
        fs::read_to_string(dir.path().join("document/new.md")).is_ok(),
        "the directory is left as it was"
    );
}

#[test]
fn import_refuses_a_bundle_that_would_be_invalid_and_writes_nothing() {
    let fixture = fixture_copy("valid-acme-billing");
    let (stored, _scratch) = stored_of(fixture.path());
    // One concept no write API would have accepted, beside a sound one.
    let dir = incoming(
        "document/rate-limit-behavior.md",
        "---\ntype: Note\ndescription: Rate limits.\n---\nRetries.\n",
        ("document/broken.md", "# No frontmatter at all\n"),
    );
    let before = stored
        .read("document/rate-limit-behavior.md")
        .unwrap()
        .unwrap();

    let error = stored.import(dir.path(), true).unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("finding(s) would make the local bundle invalid"),
        "{text}"
    );
    assert!(
        text.contains("DOC-1") && text.contains("document/broken.md"),
        "{text}"
    );
    assert!(text.contains("nothing was imported"), "{text}");
    assert_eq!(stored.read("document/broken.md").unwrap(), None);
    assert_eq!(
        stored.read("document/rate-limit-behavior.md").unwrap(),
        Some(before),
        "a sound file beside the broken one is not imported either"
    );
}
