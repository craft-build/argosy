//! Concurrent edits: what the digest protocol refuses, what it lets through,
//! and what the store's indexing does when an edit lands under a build.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::index::EmbeddingProvider;
use crate::trust::TrustPolicy;

fn note(body: &str) -> String {
    format!("---\ntype: Session Note\ndescription: {body}.\n---\n# Note\n\n{body}.\n")
}

fn write(path: &str, content: String, expected: Option<String>) -> WriteParams {
    WriteParams {
        cwd: project(),
        path: path.to_string(),
        content,
        expected_digest: expected,
    }
}

fn read(path: &str) -> ReadPathParams {
    ReadPathParams {
        cwd: project(),
        path: path.to_string(),
    }
}

fn digest_of(bytes: &[u8]) -> crate::store::Digest {
    crate::store::Digest::of(bytes)
}

/// Gate 1: two sessions read one note and both write it. One wins; the other
/// is told what is there now; nothing of the winner's is lost.
#[test]
fn two_sessions_that_read_one_note_and_both_write_it_one_wins() {
    each_rig(|rig| {
        const PATH: &str = "memory/shared-note";
        let mut a = rig.fresh_state(TrustPolicy::new());
        let mut b = rig.fresh_state(TrustPolicy::new());
        a.write_memory(write(PATH, note("first"), None)).unwrap();

        let read_a = a.read_memory(read(PATH)).unwrap();
        let read_b = b.read_memory(read(PATH)).unwrap();
        assert_eq!(read_a.digest, read_b.digest, "both read the same version");
        assert_eq!(
            read_a.digest,
            digest_of(&rig.local_bytes("memory/shared-note.md").unwrap()).to_string(),
            "the digest is of the stored file"
        );

        // A writes with the digest it read: met.
        let out = a
            .write_memory(write(PATH, note("second"), Some(read_a.digest.clone())))
            .unwrap();
        assert_eq!(out.action, "updated");
        let second = rig.local_bytes("memory/shared-note.md").unwrap();
        assert_eq!(out.digest, Some(digest_of(&second).to_string()));

        // B writes with the digest it read: refused, naming what is there now.
        let err = b
            .write_memory(write(PATH, note("third"), Some(read_b.digest)))
            .unwrap_err();
        match &err {
            Error::EditConflict { path, found } => {
                assert_eq!(path, PATH);
                assert_eq!(found.to_string(), digest_of(&second).to_string());
            }
            other => panic!("got {other:?}"),
        }
        assert!(
            err.to_string().contains("expected_digest"),
            "the error says what to do: {err}"
        );
        assert_eq!(rig.local_bytes("memory/shared-note.md").unwrap(), second);

        // A conflict changes nothing in B's memory: a blind retry conflicts again.
        let err = b
            .write_memory(write(PATH, note("third"), None))
            .unwrap_err();
        assert!(matches!(err, Error::EditConflict { .. }), "got {err:?}");
        assert_eq!(rig.local_bytes("memory/shared-note.md").unwrap(), second);

        // A re-read unblocks: B now remembers the current digest.
        let reread = b.read_memory(read(PATH)).unwrap();
        assert_eq!(reread.content, note("second"));
        let out = b.write_memory(write(PATH, note("third"), None)).unwrap();
        assert_eq!(out.action, "updated");
        assert!(out.indexed, "{:?}", out.index_error);
        assert_eq!(
            rig.local_bytes("memory/shared-note.md").unwrap(),
            note("third").into_bytes()
        );

        // And a search through either session sees the final version only.
        let hits = |state: &mut McpState<MockEmbedder, MemStore>| {
            state
                .search(SearchParams {
                    cwd: project(),
                    query: "third".to_string(),
                    k: Some(20),
                    namespaces: Some(vec!["memory".to_string()]),
                    argosy: None,
                    tags: None,
                    r#type: None,
                    language: None,
                    category: None,
                })
                .unwrap()
                .hits
        };
        assert!(hits(&mut a).iter().any(|h| h.uri.ends_with(PATH)));
        assert!(hits(&mut b).iter().any(|h| h.uri.ends_with(PATH)));
    });
}

/// An explicit stale digest conflicts; a session that never read the note
/// overwrites it, and the old version stays in history.
#[test]
fn an_explicit_stale_digest_conflicts_and_an_unread_note_is_overwritten() {
    each_rig(|rig| {
        const PATH: &str = "memory/overwritten";
        let mut a = rig.fresh_state(TrustPolicy::new());
        let mut b = rig.fresh_state(TrustPolicy::new());
        a.write_memory(write(PATH, note("v1"), None)).unwrap();
        let v1 = a.read_memory(read(PATH)).unwrap().digest;

        // Not 64 hex digits: an argument error, before anything is written.
        let err = a
            .write_memory(write(PATH, note("bad"), Some("not-a-digest".to_string())))
            .unwrap_err();
        assert!(matches!(err, Error::Validation { .. }), "got {err:?}");

        // The session's own update is protected by what it last wrote.
        a.write_memory(write(PATH, note("v2"), None)).unwrap();
        let v2 = rig.local_bytes("memory/overwritten.md").unwrap();

        // An explicit digest from before that update is stale.
        let err = a
            .write_memory(write(PATH, note("v3"), Some(v1.clone())))
            .unwrap_err();
        assert!(
            matches!(err, Error::EditConflict { ref found, .. } if *found == digest_of(&v2)),
            "got {err:?}"
        );
        assert_eq!(rig.local_bytes("memory/overwritten.md").unwrap(), v2);

        // A session that never read the note overwrites it, as before.
        let out = b.write_memory(write(PATH, note("v4"), None)).unwrap();
        assert_eq!(out.action, "updated");
        assert_eq!(
            rig.local_bytes("memory/overwritten.md").unwrap(),
            note("v4").into_bytes()
        );

        // The store keeps what was overwritten: v2 is the version before the
        // last write, v1 the one before that.
        if rig.arm() == Arm::Store {
            let (store, _) = rig.store.as_ref().unwrap();
            let history = store.history(SLUG).unwrap();
            let mut versions = Vec::new();
            for kept in &history {
                assert!(
                    kept.changed.iter().any(|p| p == "memory/overwritten.md"),
                    "only this note was edited: {:?}",
                    kept.changed
                );
                // The version before the note first existed did not have it.
                if let Some(bytes) = store
                    .read_version(SLUG, kept.version.pack, "memory/overwritten.md")
                    .unwrap()
                {
                    versions.push(bytes);
                }
            }
            assert_eq!(versions, [note("v2").into_bytes(), note("v1").into_bytes()]);
        }
    });
}

/// A note deleted since it was read cannot be written with its digest; the
/// refusal forgets it, so a retry recreates the note instead of conflicting
/// forever with a version that no longer exists.
#[test]
fn a_write_to_a_note_deleted_since_it_was_read_conflicts_once_then_recreates() {
    each_rig(|rig| {
        let mut a = rig.fresh_state(TrustPolicy::new());
        let mut b = rig.fresh_state(TrustPolicy::new());

        // Explicitly: the digest names a version that no longer exists.
        const EXPLICIT: &str = "memory/deleted-explicitly";
        a.write_memory(write(EXPLICIT, note("gone soon"), None))
            .unwrap();
        let seen = a.read_memory(read(EXPLICIT)).unwrap().digest;
        b.delete_memory(DeleteParams {
            cwd: project(),
            path: EXPLICIT.to_string(),
            expected_digest: None,
        })
        .unwrap();
        let err = a
            .write_memory(write(EXPLICIT, note("back"), Some(seen)))
            .unwrap_err();
        assert!(
            matches!(err, Error::EditConflictGone { ref path } if path == EXPLICIT),
            "got {err:?}"
        );
        // The refusal forgot the note: the blind retry goes through as a fresh write.
        let out = a.write_memory(write(EXPLICIT, note("back"), None)).unwrap();
        assert_eq!(out.action, "created");

        // Implicitly: what the session remembered is gone too.
        const IMPLICIT: &str = "memory/deleted-implicitly";
        a.write_memory(write(IMPLICIT, note("also gone"), None))
            .unwrap();
        a.read_memory(read(IMPLICIT)).unwrap();
        b.delete_memory(DeleteParams {
            cwd: project(),
            path: IMPLICIT.to_string(),
            expected_digest: None,
        })
        .unwrap();
        let err = a
            .write_memory(write(IMPLICIT, note("back"), None))
            .unwrap_err();
        assert!(matches!(err, Error::EditConflictGone { .. }), "got {err:?}");
        let out = a.write_memory(write(IMPLICIT, note("back"), None)).unwrap();
        assert_eq!(out.action, "created");
        for path in [EXPLICIT, IMPLICIT] {
            assert_eq!(
                rig.local_bytes(&format!("{path}.md")).unwrap(),
                note("back").into_bytes()
            );
        }

        // A delete of a note that changed since it was read is refused the same way.
        a.write_memory(write(IMPLICIT, note("changed again"), None))
            .unwrap();
        a.read_memory(read(IMPLICIT)).unwrap();
        b.write_memory(write(IMPLICIT, note("changed elsewhere"), None))
            .unwrap();
        let err = a
            .delete_memory(DeleteParams {
                cwd: project(),
                path: IMPLICIT.to_string(),
                expected_digest: None,
            })
            .unwrap_err();
        assert!(matches!(err, Error::EditConflict { .. }), "got {err:?}");
        assert_eq!(
            rig.local_bytes(&format!("{IMPLICIT}.md")).unwrap(),
            note("changed elsewhere").into_bytes()
        );
    });
}

/// Gate 2: two sessions writing different notes at the same time both
/// succeed, and both notes are searchable.
#[test]
fn sessions_writing_different_notes_at_the_same_time_both_succeed() {
    /// A `Send` embedder that takes its time, so two builds overlap.
    struct Pausing {
        inner: MockEmbedder,
    }

    impl EmbeddingProvider for Pausing {
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }
        fn dimensions(&self) -> usize {
            self.inner.dimensions()
        }
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, crate::error::Error> {
            thread::sleep(Duration::from_millis(150));
            self.inner.embed(texts)
        }
        fn embed_query(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, crate::error::Error> {
            self.inner.embed_query(texts)
        }
    }

    each_rig(|rig| {
        let states: Vec<McpState<Pausing, MemStore>> = (0..2)
            .map(|_| {
                rig.fresh_state_with(|| Pausing {
                    inner: MockEmbedder::new(),
                })
            })
            .collect();
        let started = Instant::now();
        let writes: Vec<thread::JoinHandle<WriteReport>> = states
            .into_iter()
            .enumerate()
            .map(|(n, mut state)| {
                thread::spawn(move || {
                    state
                        .write_memory(write(
                            &format!("memory/parallel-{n}"),
                            note(&format!("parallel note number {n}")),
                            None,
                        ))
                        .unwrap()
                })
            })
            .collect();
        let reports: Vec<WriteReport> = writes.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(
            reports.iter().all(|r| r.indexed),
            "both indexed: {reports:?}"
        );
        assert!(reports.iter().all(|r| r.digest.is_some()));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the two writes overlapped rather than queueing behind one another"
        );

        // A third session, opened after both, finds both notes.
        let mut third = rig.fresh_state(TrustPolicy::new());
        for n in 0..2 {
            let report = third
                .search(SearchParams {
                    cwd: project(),
                    query: format!("parallel note number {n}"),
                    k: Some(10),
                    namespaces: Some(vec!["memory".to_string()]),
                    argosy: None,
                    tags: None,
                    r#type: None,
                    language: None,
                    category: None,
                })
                .unwrap();
            assert!(
                report
                    .hits
                    .iter()
                    .any(|h| h.uri.ends_with(&format!("memory/parallel-{n}"))),
                "note {n} is searchable: {:?}",
                report.hits
            );
        }
    });
}

/// A newer edit landing while an older one is being embedded: the call that
/// was indexing picks the newer version up in the same call, so both report
/// `indexed` and each changed passage is embedded once in all.
///
/// The store's build takes only the build lock, which is what lets the second
/// edit commit under the first one's build; the directory arm indexes each
/// session on its own, so this is the store arm's to show.
#[test]
fn a_newer_edit_landing_during_indexing_is_indexed_by_the_same_call() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A model that parks inside its first batch until released.
    struct Parked {
        inner: MockEmbedder,
        release: Arc<Mutex<Option<mpsc::Receiver<()>>>>,
        parked: mpsc::Sender<()>,
        embeds: Arc<AtomicUsize>,
    }

    impl EmbeddingProvider for Parked {
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }
        fn dimensions(&self) -> usize {
            self.inner.dimensions()
        }
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, crate::error::Error> {
            self.embeds.fetch_add(texts.len(), Ordering::SeqCst);
            let _ = self.parked.send(());
            let release = self.release.lock().unwrap().take();
            if let Some(release) = release {
                release.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            self.inner.embed(texts)
        }
        fn embed_query(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, crate::error::Error> {
            self.inner.embed_query(texts)
        }
    }

    /// A model that counts what it embeds.
    struct Counting {
        inner: MockEmbedder,
        embeds: Arc<AtomicUsize>,
    }

    impl EmbeddingProvider for Counting {
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }
        fn dimensions(&self) -> usize {
            self.inner.dimensions()
        }
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, crate::error::Error> {
            self.embeds.fetch_add(texts.len(), Ordering::SeqCst);
            self.inner.embed(texts)
        }
        fn embed_query(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, crate::error::Error> {
            self.inner.embed_query(texts)
        }
    }

    let mut rig = store_rig(TrustPolicy::new());
    // A warm store: the fixture's vectors exist, so the only embedding A's
    // write triggers is its own passage's.
    rig.state.session(project()).unwrap();
    let (parked, parked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let held = Arc::new(Mutex::new(Some(release_rx)));
    let a_embeds = Arc::new(AtomicUsize::new(0));
    let mut a: McpState<Parked, MemStore> = rig.fresh_state_with({
        let parked = parked.clone();
        let held = Arc::clone(&held);
        let embeds = Arc::clone(&a_embeds);
        move || Parked {
            inner: MockEmbedder::new(),
            release: Arc::clone(&held),
            parked: parked.clone(),
            embeds: Arc::clone(&embeds),
        }
    });
    let b_embeds = Arc::new(AtomicUsize::new(0));
    let mut b: McpState<Counting, MemStore> = rig.fresh_state_with({
        let embeds = Arc::clone(&b_embeds);
        move || Counting {
            inner: MockEmbedder::new(),
            embeds: Arc::clone(&embeds),
        }
    });

    // Both sessions are open and warm before anything is written: A's write
    // then embeds only its own passage, and B's call does not wait on A's
    // build before committing.
    a.session(project()).unwrap();
    b.session(project()).unwrap();
    assert_eq!(a_embeds.load(Ordering::SeqCst), 0);
    assert_eq!(b_embeds.load(Ordering::SeqCst), 0);

    thread::scope(|scope| {
        let a_write = scope.spawn(|| {
            a.write_memory(write("memory/a-first", note("a first"), None))
                .unwrap()
        });
        // A commits, then parks inside its first embedding batch.
        parked_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            rig.local_bytes("memory/a-first.md").is_some(),
            "the edit is committed before it is indexed"
        );

        // B's edit commits under A's build; B's own indexing waits for the
        // build lock A holds.
        let b_write = scope.spawn(|| {
            b.write_memory(write("memory/b-second", note("b second"), None))
                .unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while rig.local_bytes("memory/b-second.md").is_none() {
            assert!(Instant::now() < deadline, "B's edit never committed");
            thread::sleep(Duration::from_millis(10));
        }

        // Release A: its round ends, it sees the manifest move, and it
        // indexes the newer version in the same call.
        release_tx.send(()).unwrap();
        let a_report = a_write.join().unwrap();
        let b_report = b_write.join().unwrap();
        assert!(a_report.indexed, "{:?}", a_report.index_error);
        assert!(b_report.indexed, "{:?}", b_report.index_error);
    });

    // One embed per changed passage, in all.
    let embedded = a_embeds.load(Ordering::SeqCst) + b_embeds.load(Ordering::SeqCst);
    assert_eq!(
        embedded,
        2,
        "A embedded {}, B {}",
        a_embeds.load(Ordering::SeqCst),
        b_embeds.load(Ordering::SeqCst)
    );

    // A's next search, through the session that was indexing, finds B's note.
    let report = a
        .search(SearchParams {
            cwd: project(),
            query: "b second".to_string(),
            k: Some(10),
            namespaces: Some(vec!["memory".to_string()]),
            argosy: None,
            tags: None,
            r#type: None,
            language: None,
            category: None,
        })
        .unwrap();
    assert!(
        report
            .hits
            .iter()
            .any(|h| h.uri.ends_with("memory/b-second")),
        "A's session finds B's note: {:?}",
        report.hits
    );
}

/// A read through the resource protocol counts as a read: the next write of
/// that path is protected by its digest.
#[test]
fn a_read_through_the_resource_protocol_protects_the_next_write() {
    each_rig(|rig| {
        const URI: &str = "argosy://acme-billing/memory/gotchas";
        const PATH: &str = "memory/gotchas";
        let mut other = rig.fresh_state(TrustPolicy::new());
        // As the server routes it: the resource protocol reads through the
        // same session the tools with this `cwd` use.
        let body = rig
            .state
            .session(project())
            .unwrap()
            .read_resource(URI)
            .unwrap();
        let digest = body.meta.expect("identity meta")["digest"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            digest,
            digest_of(&rig.local_bytes("memory/gotchas.md").unwrap()).to_string(),
            "the protocol reports the stored file's digest"
        );

        // Someone else rewrites the note.
        other
            .write_memory(write(PATH, note("rewritten elsewhere"), None))
            .unwrap();

        // This session's blind write is refused with what is there now.
        let err = rig
            .state
            .write_memory(write(PATH, note("late"), None))
            .unwrap_err();
        assert!(matches!(err, Error::EditConflict { .. }), "got {err:?}");
        assert_eq!(
            rig.local_bytes("memory/gotchas.md").unwrap(),
            note("rewritten elsewhere").into_bytes()
        );

        // The digest the error names lets the write through, as an explicit one.
        let current = digest_of(&rig.local_bytes("memory/gotchas.md").unwrap()).to_string();
        let out = rig
            .state
            .write_memory(write(PATH, note("late"), Some(current)))
            .unwrap();
        assert_eq!(out.action, "updated");
        assert_eq!(
            rig.local_bytes("memory/gotchas.md").unwrap(),
            note("late").into_bytes()
        );
    });
}
