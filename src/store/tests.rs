//! Store tests, including one that kills writer processes at random.

use std::collections::{BTreeSet, HashSet};
use std::io::Write as _;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};
use std::{env, thread};

use super::retention::{KEPT_DAYS, KEPT_PREVIOUS, keep};
use super::*;

#[cfg(feature = "default-index")]
mod search;

mod cleanup;
mod edits;
mod engine;
mod engine_search;
mod imports;
mod migrate;

/// A scratch directory removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("argosy-store-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn store(&self) -> Store {
        Store::open(self.0.join("store")).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn file(path: &str, text: &str) -> PackFile {
    PackFile {
        path: path.to_string(),
        bytes: text.as_bytes().to_vec(),
        executable: false,
    }
}

/// A pin on `commit`, padded to a full object id, from a made-up URL.
fn pinned(commit: &str) -> Pin {
    Pin {
        url: format!("https://github.com/acme/{commit}"),
        reference: "main".to_string(),
        commit: format!("{commit:0<40}"),
        integrity: Integrity::Verified,
    }
}

fn put(path: &str, text: &str, expect: Expect) -> Edit {
    Edit::Put {
        file: file(path, text),
        expect,
    }
}

fn spec(model: &str) -> IndexSpec {
    IndexSpec {
        identity: ModelIdentity::simple(model),
        mode: IndexMode::Vectors,
        chunker: "whole-file@1".to_string(),
    }
}

/// One passage per file.
fn whole_files(pack: &Pack) -> Result<Vec<PassageInput>> {
    pack.read_all()?
        .into_iter()
        .map(|file| {
            Ok(PassageInput {
                ordinal: 0,
                start: 0,
                end: file.bytes.len() as u64,
                start_line: 1,
                end_line: 1,
                heading_path: String::new(),
                embed_text: String::from_utf8(file.bytes).unwrap(),
                path: file.path,
                fields: ConceptFields::default(),
            })
        })
        .collect()
}

fn fake_embed(texts: &[&str]) -> Result<Vec<Vec<f32>>> {
    Ok(texts.iter().map(|t| vec![t.len() as f32, 1.0]).collect())
}

fn no_embed(texts: &[&str]) -> Result<Vec<Vec<f32>>> {
    panic!("embedded {texts:?}, which the store already held")
}

fn find(snapshot: &Snapshot, origin: Origin) -> &Bundle {
    snapshot
        .bundles
        .iter()
        .find(|bundle| bundle.origin == origin)
        .unwrap()
}

fn files_in(dir: &Path, extension: &str) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == extension))
        .collect()
}

/// Moves a file's modification time `days` into the past.
fn age(path: &Path, days: u64) {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
        .unwrap();
}

#[test]
fn a_second_project_embeds_nothing() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let rules = || vec![file("argosy.md", "rules"), file("document/a.md", "alpha")];
    store
        .install_global("rules", pinned("abc123"), rules())
        .unwrap();

    let one = store.snapshot("one").unwrap();
    let global = find(&one, Origin::Global);
    let first = store
        .ensure_index(
            "one",
            global,
            &spec("m"),
            8,
            whole_files,
            &[],
            fake_embed,
            |_| {},
        )
        .unwrap();

    let two = store.snapshot("two").unwrap();
    let global = find(&two, Origin::Global);
    let second = store
        .ensure_index(
            "two",
            global,
            &spec("m"),
            8,
            whole_files,
            &[],
            no_embed,
            |_| {},
        )
        .unwrap();
    assert_eq!(first, second);

    // The same content imported by one project only shares storage too.
    store
        .install_project("three", "mine", pinned(""), rules())
        .unwrap();
    let three = store.snapshot("three").unwrap();
    let import = find(&three, Origin::Project);
    store
        .ensure_index(
            "three",
            import,
            &spec("m"),
            8,
            whole_files,
            &[],
            no_embed,
            |_| {},
        )
        .unwrap();
    assert_eq!(files_in(&store.shared().join("packs"), "pack").len(), 1);
}

#[test]
fn an_update_embeds_only_changed_text() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let old = vec![file("a.md", "same"), file("b.md", "before")];
    store.install_global("rules", pinned(""), old).unwrap();
    let before = store.snapshot("p").unwrap();
    let old = store
        .ensure_index(
            "p",
            find(&before, Origin::Global),
            &spec("m"),
            8,
            whole_files,
            &[],
            fake_embed,
            |_| {},
        )
        .unwrap();

    let new = vec![
        file("a.md", "same"),
        file("b.md", "after"),
        file("c.md", "after"),
    ];
    store.install_global("rules", pinned(""), new).unwrap();
    assert!(!store.is_current("p", &before).unwrap());
    let after = store.snapshot("p").unwrap();
    let segment = store
        .ensure_index(
            "p",
            find(&after, Origin::Global),
            &spec("m"),
            8,
            whole_files,
            &[&old],
            |texts| {
                assert_eq!(texts, ["after"], "unchanged or repeated text was embedded");
                fake_embed(texts)
            },
            |_| {},
        )
        .unwrap();
    assert_eq!(segment.vector(0), [4.0, 1.0]);
    assert_eq!(segment.vector(1), segment.vector(2));

    // Vectors from another model are never reused.
    let mut embedded = 0;
    store
        .ensure_index(
            "p",
            find(&after, Origin::Global),
            &spec("n"),
            8,
            whole_files,
            &[&old],
            |texts| {
                embedded = texts.len();
                fake_embed(texts)
            },
            |_| {},
        )
        .unwrap();
    assert_eq!(embedded, 2);
}

#[test]
fn every_index_setting_changes_the_spec_id() {
    let base = spec("m");
    fn with(identity: ModelIdentity, mode: IndexMode, chunker: &str) -> IndexSpec {
        IndexSpec {
            identity,
            mode,
            chunker: chunker.to_string(),
        }
    }
    let others = [
        with(
            ModelIdentity::simple("n"),
            IndexMode::Vectors,
            "whole-file@1",
        ),
        with(
            ModelIdentity {
                revision: "r1".to_string(),
                ..base.identity.clone()
            },
            IndexMode::Vectors,
            "whole-file@1",
        ),
        with(
            ModelIdentity {
                endpoint_hash: "e1".to_string(),
                ..base.identity.clone()
            },
            IndexMode::Vectors,
            "whole-file@1",
        ),
        with(
            ModelIdentity {
                document_prefix: "p1".to_string(),
                ..base.identity.clone()
            },
            IndexMode::Vectors,
            "whole-file@1",
        ),
        with(
            base.identity.clone(),
            IndexMode::LexicalOnly,
            "whole-file@1",
        ),
        with(base.identity.clone(), IndexMode::Vectors, "whole-file@2"),
    ];
    let mut ids: Vec<Digest> = others.iter().map(IndexSpec::id).collect();
    ids.push(base.id());
    for (index, id) in ids.iter().enumerate() {
        assert!(!ids[..index].contains(id), "{index} collides");
    }
    assert_eq!(base.model(), "m");
    assert_eq!(spec("m"), base);
}

#[test]
fn model_identity_renders_one_string_that_covers_every_field() {
    let plain = ModelIdentity::simple("m");
    assert_eq!(
        plain.model_id(),
        "m",
        "nothing to tell apart: the model id alone"
    );
    assert_eq!(
        ModelIdentity {
            document_prefix: String::new(),
            ..plain.clone()
        }
        .model_id(),
        "m",
        "an empty field is no field"
    );

    let full = ModelIdentity {
        revision: "revision-1".into(),
        endpoint_hash: "endpoint-9".into(),
        document_prefix: "prefix-7".into(),
        ..plain.clone()
    };
    let id = full.model_id();
    let (model, digest) = id.split_once('+').expect("the extras render as a digest");
    assert_eq!(model, "m");
    assert_eq!(digest.len(), 16);
    assert!(digest.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
    for input in ["revision-1", "endpoint-9", "prefix-7"] {
        assert!(!id.contains(input), "{input} leaked into {id}");
    }
    assert_eq!(full.clone().model_id(), id, "stable");

    let others = [
        ModelIdentity {
            revision: "revision-2".into(),
            ..full.clone()
        },
        ModelIdentity {
            endpoint_hash: "endpoint-8".into(),
            ..full.clone()
        },
        ModelIdentity {
            document_prefix: "prefix-6".into(),
            ..full.clone()
        },
        plain.clone(),
    ];
    for other in &others {
        assert_ne!(other.model_id(), id, "{other:?}");
    }
    let mut ids: Vec<String> = others.iter().map(ModelIdentity::model_id).collect();
    ids.push(id);
    for (index, id) in ids.iter().enumerate() {
        assert!(!ids[..index].contains(id), "{id} collides");
    }
}

#[test]
fn a_lexical_only_segment_holds_passages_and_no_vectors() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let bundle = || vec![file("a.md", "alpha"), file("b.md", "beta")];
    store.install_global("g", pinned(""), bundle()).unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let global = find(&snapshot, Origin::Global);
    let lexical = IndexSpec {
        mode: IndexMode::LexicalOnly,
        ..spec("m")
    };
    let segment = store
        .ensure_index("p", global, &lexical, 8, whole_files, &[], no_embed, |_| {})
        .unwrap();
    assert_eq!(segment.dimensions(), 0);
    assert!(segment.vector(0).is_empty());
    assert!(segment.vector(1).is_empty());
    assert_eq!(segment.passages().len(), 2);
    assert_eq!(segment.spec(), &lexical);
    let stored = store.load_index("p", global, &lexical).unwrap().unwrap();
    assert_eq!(stored, segment);
    assert!(stored.vector(1).is_empty());

    // A vectors segment for the same model is a different file, built apart.
    assert!(store.load_index("p", global, &spec("m")).unwrap().is_none());
    let vectors = store
        .ensure_index(
            "p",
            global,
            &spec("m"),
            8,
            whole_files,
            &[&stored],
            fake_embed,
            |_| {},
        )
        .unwrap();
    assert_eq!(vectors.dimensions(), 2);
    assert!(store.load_index("p", global, &lexical).unwrap().is_some());
}

#[test]
fn an_interrupted_build_resumes_without_embedding_twice() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let files: Vec<PackFile> = (0..10)
        .map(|i| file(&format!("doc/{i}.md"), &format!("passage {i}")))
        .collect();
    store.install_global("g", pinned(""), files).unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let global = find(&snapshot, Origin::Global);
    let spec = spec("m");
    let journal = store
        .shared()
        .join("index")
        .join(IndexSegment::partial_name(global.pack.id(), &spec));

    // The first build gets through two batches and dies on the third.
    let mut embedded: Vec<String> = Vec::new();
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        store.ensure_index(
            "p",
            global,
            &spec,
            2,
            whole_files,
            &[],
            |texts| {
                if embedded.len() == 4 {
                    panic!("killed mid-build");
                }
                embedded.extend(texts.iter().map(|text| text.to_string()));
                fake_embed(texts)
            },
            |_| {},
        )
    }));
    assert!(died.is_err());
    assert_eq!(embedded.len(), 4);
    assert!(journal.exists(), "finished batches are kept");
    let kept: Vec<Digest> = Journal::resume(&journal)
        .unwrap()
        .unwrap()
        .1
        .into_iter()
        .map(|(hash, _)| hash)
        .collect();
    assert_eq!(
        kept,
        (0..4)
            .map(|i| Digest::of(format!("passage {i}").as_bytes()))
            .collect::<Vec<_>>(),
        "two batches of two, in passage order"
    );
    // A kill mid-append leaves a short record, which the next run drops.
    fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap()
        .write_all(&[0xFF; 7])
        .unwrap();
    // Two days later, the resumed journal must read as fresh, or a sweep
    // while the build embeds its first batch takes it for abandoned.
    age(&journal, 2);

    let mut seen: Vec<String> = Vec::new();
    let mut progress = Vec::new();
    let index = store.shared().join("index");
    let live = HashSet::from([global.pack.id()]);
    let segment = store
        .ensure_index(
            "p",
            global,
            &spec,
            2,
            whole_files,
            &[],
            |texts| {
                assert_eq!(
                    files::sweep(&index, &live).unwrap(),
                    0,
                    "a journal in use was swept"
                );
                assert!(journal.exists());
                seen.extend(texts.iter().map(|text| text.to_string()));
                fake_embed(texts)
            },
            |at| progress.push(at),
        )
        .unwrap();
    let unseen: Vec<String> = (0..10)
        .map(|i| format!("passage {i}"))
        .filter(|text| !embedded.contains(text))
        .collect();
    assert_eq!(seen, unseen, "only the unfinished batches were embedded");
    assert_eq!(
        progress,
        [(2, 6), (4, 6), (6, 6)].map(|(done, total)| BuildProgress { done, total })
    );
    assert_eq!(segment.passages().len(), 10);
    assert!(
        !journal.exists(),
        "the journal goes once the segment is in place"
    );

    // It is the segment a build in one go produces.
    let one_go = IndexSpec {
        chunker: "whole-file@2".to_string(),
        ..spec.clone()
    };
    let whole = store
        .ensure_index(
            "p",
            global,
            &one_go,
            100,
            whole_files,
            &[],
            fake_embed,
            |_| {},
        )
        .unwrap();
    assert_eq!(segment.passages(), whole.passages());
    for row in 0..10 {
        assert_eq!(segment.vector(row), whole.vector(row));
    }
}

#[test]
fn a_journal_drops_what_does_not_check_out() {
    let scratch = Scratch::new();
    let path = scratch.0.join("journal.partial");
    let kept = [
        (Digest::of(b"alpha"), vec![1.0, 2.0]),
        (Digest::of(b"beta"), vec![3.0, 4.0]),
    ];
    Journal::start(&path, 2).unwrap().append(&kept).unwrap();
    let (header, record) = (16, 32 + 2 * 4 + 8);
    let whole = fs::read(&path).unwrap();
    assert_eq!(whole.len(), header + 2 * record);

    // A torn record, a page of zeros and a flipped bit in a vector each end
    // the journal there, finite f32s or not; what precedes is kept.
    let mut torn = whole.clone();
    torn.truncate(header + record + record / 2);
    let mut zeros = whole.clone();
    zeros[header + record..].fill(0);
    let mut flipped = whole.clone();
    flipped[header + record + 33] ^= 1;
    for damaged in [torn, zeros, flipped] {
        fs::write(&path, &damaged).unwrap();
        let (journal, records) = Journal::resume(&path).unwrap().unwrap();
        assert_eq!(records.as_slice(), &kept[..1]);
        drop(journal);
        assert_eq!(fs::read(&path).unwrap(), whole[..header + record]);
    }

    // A journal another version wrote is not resumed at all.
    let mut older = whole.clone();
    older[8..12].fill(1);
    fs::write(&path, &older).unwrap();
    assert!(Journal::resume(&path).unwrap().is_none());
}

#[test]
fn a_project_never_sees_another_projects_bundles() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let secret = put("memory/secret.md", "private", Expect::Absent);
    store.commit_local_edits("one", vec![secret]).unwrap();
    store
        .install_project("one", "team", pinned(""), vec![file("a.md", "team")])
        .unwrap();
    assert_eq!(store.snapshot("one").unwrap().bundles.len(), 2);
    assert!(store.snapshot("two").unwrap().bundles.is_empty());
}

#[test]
fn local_edits_are_atomic_and_detect_conflicts() {
    let scratch = Scratch::new();
    let store = scratch.store();
    store
        .commit_local_edits("p", vec![put("memory/a.md", "one", Expect::Absent)])
        .unwrap();
    let seen = Expect::Is(Digest::of(b"one"));
    store
        .commit_local_edits("p", vec![put("memory/a.md", "two", seen)])
        .unwrap();

    // A second session still holding "one" must not overwrite "two", and the
    // valid edit beside its stale one must not land either.
    let stale = vec![
        put("memory/b.md", "new", Expect::Absent),
        put("memory/a.md", "three", seen),
    ];
    let error = store.commit_local_edits("p", stale).unwrap_err();
    assert!(matches!(error, StoreError::Conflict { .. }), "{error}");
    let snapshot = store.snapshot("p").unwrap();
    let pack = &find(&snapshot, Origin::Local).pack;
    assert_eq!(pack.read("memory/a.md").unwrap(), b"two");
    assert!(pack.entry("memory/b.md").is_none());

    let delete = |path: &str| Edit::Delete {
        path: path.to_string(),
        expect: Expect::Any,
    };
    assert!(
        store
            .commit_local_edits("p", vec![delete("nope.md")])
            .is_err()
    );
    store
        .commit_local_edits("p", vec![delete("memory/a.md")])
        .unwrap();
    let after = store.snapshot("p").unwrap();
    assert!(find(&after, Origin::Local).pack.entries().is_empty());
    // The earlier snapshot is still whole.
    #[cfg(unix)]
    assert_eq!(pack.read("memory/a.md").unwrap(), b"two");
}

#[test]
fn an_edit_computed_under_the_lock_sees_the_latest_version() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let (holding, held) = std::sync::mpsc::channel();
    let first = {
        let writer = store.clone();
        thread::spawn(move || {
            writer
                .commit_local::<_, StoreError>("p", |content| {
                    assert!(content.get("memory/a.md").is_none(), "no lock was held");
                    let _ = holding.send(());
                    thread::sleep(Duration::from_millis(300));
                    Ok((
                        (),
                        vec![put("memory/a.md", "from the first session", Expect::Absent)],
                    ))
                })
                .unwrap()
        })
    };
    // The first session is inside its closure, so it holds the project lock.
    held.recv_timeout(Duration::from_secs(20)).unwrap();
    let second = thread::spawn(move || {
        store
            .commit_local::<_, StoreError>("p", |content| {
                Ok((content.get("memory/a.md").unwrap().to_vec(), vec![]))
            })
            .unwrap()
    });
    let (first, second) = (first.join().unwrap(), second.join().unwrap());
    assert_eq!(second.value, b"from the first session");
    assert_eq!(second.pack, first.pack);
    assert_eq!(second.applied, Vec::<String>::new());
    assert_eq!(first.applied, ["memory/a.md"]);
}

#[test]
fn vectors_of_another_width_are_not_reused() {
    let scratch = Scratch::new();
    let store = scratch.store();
    store
        .install_global(
            "g",
            pinned(""),
            vec![file("a.md", "alpha"), file("b.md", "beta")],
        )
        .unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let global = find(&snapshot, Origin::Global);
    let spec = spec("m");
    let journal = store
        .shared()
        .join("index")
        .join(IndexSegment::partial_name(global.pack.id(), &spec));
    let mut stale = Journal::start(&journal, 5).unwrap();
    stale
        .append(&[(Digest::of(b"alpha"), vec![1.0; 5])])
        .unwrap();
    drop(stale);
    // The same model as far as the spec can tell, from when it gave other vectors.
    let other = IndexSpec {
        chunker: "whole-file@2".to_string(),
        ..spec.clone()
    };
    store
        .install_global("h", pinned(""), vec![file("a.md", "alpha")])
        .unwrap();
    let only_alpha = store
        .snapshot("p")
        .unwrap()
        .bundles
        .into_iter()
        .find(|bundle| bundle.name.as_deref() == Some("h"))
        .unwrap();
    let wide = store
        .ensure_index(
            "p",
            &only_alpha,
            &other,
            8,
            whole_files,
            &[],
            |texts| Ok(texts.iter().map(|_| vec![1.0; 5]).collect()),
            |_| {},
        )
        .unwrap();

    let mut embedded = 0;
    let segment = store
        .ensure_index(
            "p",
            global,
            &spec,
            1,
            whole_files,
            &[&wide],
            |texts| {
                embedded += texts.len();
                fake_embed(texts)
            },
            |_| {},
        )
        .unwrap();
    assert_eq!(embedded, 2, "a vector of another width is not reused");
    assert_eq!(segment.dimensions(), 2);
    assert!(!journal.exists());
}

#[test]
fn recent_local_versions_are_kept_and_older_ones_go() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let dir = store.project_dir("p").unwrap();
    let edit = |text: &str| vec![put("memory/a.md", text, Expect::Any)];
    for i in 0..10 {
        store
            .commit_local_edits("p", edit(&format!("v{i}")))
            .unwrap();
    }
    let manifest = store.snapshot("p").unwrap().project;
    assert_eq!(manifest.generation, 10);
    let packs = dir.join("packs");
    let versions = |manifest: &Manifest| -> Vec<Vec<u8>> {
        manifest
            .previous
            .iter()
            .map(|version| {
                Pack::open(&packs, version.pack)
                    .unwrap()
                    .read("memory/a.md")
                    .unwrap()
            })
            .collect()
    };
    assert_eq!(versions(&manifest), [b"v8", b"v7", b"v6"]);
    assert_eq!(files_in(&packs, "pack").len(), 1 + KEPT_PREVIOUS);
    let age = |time: SystemTime| {
        time.elapsed()
            .is_ok_and(|since| since < Duration::from_secs(60))
    };
    assert!(
        manifest
            .previous
            .iter()
            .all(|version| age(version.since) && age(version.saved)),
        "versions are dated"
    );

    // An edit that changes nothing is not a new version.
    store.commit_local_edits("p", edit("v9")).unwrap();
    assert_eq!(store.snapshot("p").unwrap().project.generation, 10);

    // The last version of a day outlives the count cut for a fortnight.
    let backdate = |digest: &Digest, days: u64| {
        let mut manifest = Manifest::load(&dir).unwrap();
        let version = manifest
            .previous
            .iter_mut()
            .find(|version| &version.pack == digest)
            .unwrap();
        version.since = SystemTime::now() - Duration::from_secs(days * 86_400);
        manifest.commit(&dir).unwrap();
    };
    let v8 = manifest.previous[0].pack;
    backdate(&v8, 2);
    for i in 10..30 {
        store
            .commit_local_edits("p", edit(&format!("v{i}")))
            .unwrap();
    }
    let kept = versions(&store.snapshot("p").unwrap().project);
    assert_eq!(kept.len(), KEPT_PREVIOUS + 1);
    assert_eq!(kept.last(), Some(&b"v8".to_vec()));

    backdate(&v8, KEPT_DAYS as u64 + 1);
    store.commit_local_edits("p", edit("v30")).unwrap();
    assert!(!versions(&store.snapshot("p").unwrap().project).contains(&b"v8".to_vec()));
}

#[test]
fn history_lists_kept_versions_with_what_changed() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let manifest = "---\ntype: Argosy Manifest\nname: one\nargosy_version: \"0.3.1\"\n---\n# one\n";
    store
        .commit_local_edits(
            "p",
            vec![
                put("argosy.md", manifest, Expect::Absent),
                put("memory/a.md", "a1", Expect::Absent),
                put("memory/b.md", "b1", Expect::Absent),
            ],
        )
        .unwrap();
    let local = || store.snapshot("p").unwrap().project;
    let v1 = local().local.unwrap().pack;

    // v2 changes a; v3 adds c and removes b.
    store
        .commit_local_edits("p", vec![put("memory/a.md", "a2", Expect::Any)])
        .unwrap();
    let v2 = local().local.unwrap().pack;
    store
        .commit_local_edits(
            "p",
            vec![
                put("memory/c.md", "c1", Expect::Absent),
                Edit::Delete {
                    path: "memory/b.md".to_string(),
                    expect: Expect::Any,
                },
            ],
        )
        .unwrap();
    let v3 = local().local.unwrap().pack;
    let history = store.history("p").unwrap();
    assert_eq!(
        history.iter().map(|h| h.version.pack).collect::<Vec<_>>(),
        [v2, v1],
        "newest first, the current version apart"
    );
    let paths = |at: usize| {
        let mut changed = history[at].changed.clone();
        changed.sort();
        changed
    };
    assert_eq!(paths(0), ["memory/b.md", "memory/c.md"], "v2 against v3");
    assert_eq!(paths(1), ["memory/a.md"], "v1 against v2");
    let kept = local().previous;
    assert_eq!(
        history[0].version, kept[0],
        "the version as the manifest lists it"
    );

    // Enough edits that the count cut drops all three.
    for n in 0..10 {
        store
            .commit_local_edits("p", vec![put("memory/a.md", &format!("a{n}"), Expect::Any)])
            .unwrap();
    }
    let history = store.history("p").unwrap();
    assert_eq!(history.len(), KEPT_PREVIOUS, "a pruned version is absent");
    assert!(
        history
            .iter()
            .all(|h| ![v1, v2, v3].contains(&h.version.pack)),
        "{history:?}"
    );
    assert!(
        history.iter().all(|h| h.changed == ["memory/a.md"]),
        "{history:?}"
    );

    // A project never written to has no history.
    assert!(store.history("q").unwrap().is_empty());
}

#[test]
fn read_version_reads_a_kept_version_and_names_a_pruned_one() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let manifest = "---\ntype: Argosy Manifest\nname: one\nargosy_version: \"0.3.1\"\n---\n# one\n";
    store
        .commit_local_edits(
            "p",
            vec![
                put("argosy.md", manifest, Expect::Absent),
                put("memory/a.md", "a1", Expect::Absent),
            ],
        )
        .unwrap();
    let v1 = store.snapshot("p").unwrap().project.local.unwrap().pack;
    assert_eq!(
        store.read_version("p", v1, "memory/a.md").unwrap(),
        Some(b"a1".to_vec()),
        "the current version reads through too"
    );
    assert_eq!(store.read_version("p", v1, "memory/b.md").unwrap(), None);

    store
        .commit_local_edits("p", vec![put("memory/a.md", "a2", Expect::Any)])
        .unwrap();
    assert_eq!(
        store.read_version("p", v1, "memory/a.md").unwrap(),
        Some(b"a1".to_vec())
    );
    assert_eq!(
        store.read_version("p", v1, "memory/never.md").unwrap(),
        None,
        "a path that version lacked"
    );
    let gone = store.read_version("p", Digest::of(b"never a version"), "memory/a.md");
    assert!(
        matches!(gone, Err(StoreError::VersionGone { .. })),
        "a version that was never kept"
    );

    // Distinct content each time, so no edit lands back on an earlier pack.
    for n in 0..(KEPT_PREVIOUS + 1) {
        store
            .commit_local_edits(
                "p",
                vec![put("memory/a.md", &format!("later {n}"), Expect::Any)],
            )
            .unwrap();
    }
    let error = store.read_version("p", v1, "memory/a.md").unwrap_err();
    assert!(
        matches!(error, StoreError::VersionGone { pack } if pack == v1),
        "retention dropped it: {error}"
    );
    assert!(
        error.to_string().contains("no longer kept"),
        "says what history keeps: {error}"
    );
}

#[test]
fn a_version_dated_past_any_clock_is_corrupt() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let pack = store
        .commit_local_edits("p", vec![put("a.md", "x", Expect::Absent)])
        .unwrap()
        .pack;
    let path = store.project_dir("p").unwrap().join("MANIFEST");
    for line in [
        format!("local {pack} 18446744073709551615"),
        format!("previous {pack} 18446744073709551615 1"),
        format!("previous {pack} 1 18446744073709551615"),
    ] {
        let body = format!("argosy-manifest 2\ngeneration 1\n{line}");
        fs::write(
            &path,
            format!("{body}\nchecksum {}\n", Digest::of(body.as_bytes())),
        )
        .unwrap();
        let error = store.snapshot("p").unwrap_err();
        assert!(
            matches!(error, StoreError::Corrupt { .. }),
            "{line}: {error}"
        );
    }
}

mod retention {
    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);

    /// Noon UTC on a day long after the epoch, so "yesterday" is too.
    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + 1000 * DAY + Duration::from_secs(12 * 3600)
    }

    fn version(tag: u8, since: SystemTime) -> Version {
        Version {
            pack: Digest::of(&[tag]),
            since,
            // `keep` goes by `since` alone.
            saved: since,
        }
    }

    /// What `commit_local` leaves in `previous` after a version is written at
    /// each of `times`, in order: each replaced version goes in newest first,
    /// then the list is kept.
    fn committed(times: &[SystemTime]) -> Vec<Version> {
        let (mut current, mut previous) = (None, Vec::new());
        for (tag, &written) in times.iter().enumerate() {
            if let Some((pack, since)) = current {
                previous.insert(
                    0,
                    Version {
                        pack: Digest::of(&[pack]),
                        since,
                        saved: written,
                    },
                );
                previous = keep(&previous, written);
            }
            current = Some((tag as u8, written));
        }
        previous
    }

    /// Versions 0..`count`, newest first, each a minute apart, ending at `end`.
    fn burst(count: u8, end: SystemTime) -> Vec<Version> {
        (0..count)
            .map(|i| version(i, end - Duration::from_secs(60 * u64::from(i))))
            .collect()
    }

    fn digests(tags: &[u8]) -> Vec<Digest> {
        tags.iter().map(|tag| Digest::of(&[*tag])).collect()
    }

    fn ids(previous: &[Version]) -> Vec<Digest> {
        previous.iter().map(|version| version.pack).collect()
    }

    #[test]
    fn the_newest_three_stay_whatever_their_age() {
        let mut previous = burst(20, now());
        previous.extend(burst(20, now() - 365 * DAY));
        assert_eq!(ids(&keep(&previous, now())), digests(&[0, 1, 2]));
        assert_eq!(keep(&[], now()), []);
    }

    #[test]
    fn the_last_version_of_each_day_stays_for_a_fortnight() {
        let mut previous = burst(20, now());
        previous.extend(burst(3, now() - DAY + Duration::from_secs(3600)));
        previous.extend(burst(1, now() - 13 * DAY));
        assert_eq!(
            ids(&keep(&previous, now())),
            digests(&[0, 1, 2, 0, 0]),
            "today's first three, yesterday's newest, and the one from 13 days ago"
        );
    }

    #[test]
    fn the_last_version_of_a_day_is_the_one_it_ended_on() {
        let at = |day: u32, hour: u64| {
            SystemTime::UNIX_EPOCH + DAY * day + Duration::from_secs(hour * 3600)
        };
        // Two versions on one day, then four on the next.
        let times = [
            at(1000, 10),
            at(1000, 11),
            at(1001, 9),
            at(1001, 10),
            at(1001, 11),
            at(1001, 12),
        ];
        assert_eq!(
            ids(&committed(&times)),
            digests(&[4, 3, 2, 1]),
            "the newest three, then the state the first day ended on"
        );
    }

    #[test]
    fn versions_older_than_a_fortnight_go() {
        let mut previous = burst(20, now());
        previous.push(version(7, now() - 14 * DAY + Duration::from_secs(1)));
        assert_eq!(ids(&keep(&previous, now())), digests(&[0, 1, 2, 7]));
        previous[20].since = now() - 14 * DAY;
        assert_eq!(ids(&keep(&previous, now())), digests(&[0, 1, 2]));
    }

    #[test]
    fn a_clock_that_moved_back_changes_nothing() {
        let mut previous = burst(20, now());
        previous.push(version(9, now() + DAY));
        assert_eq!(ids(&keep(&previous, now())), digests(&[0, 1, 2, 9]));
    }
}

#[test]
fn damaged_content_is_refused_and_a_damaged_index_is_rebuilt() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let content = || vec![file("a.md", "some content")];
    store
        .install_global("rules", pinned(""), content())
        .unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let global = find(&snapshot, Origin::Global);
    let built = store
        .ensure_index(
            "p",
            global,
            &spec("m"),
            8,
            whole_files,
            &[],
            fake_embed,
            |_| {},
        )
        .unwrap();

    let index = &files_in(&store.shared().join("index"), "idx")[0];
    let good = fs::read(index).unwrap();
    for at in 0..good.len() {
        let mut bad = good.clone();
        bad[at] ^= 1;
        fs::write(index, &bad).unwrap();
        assert!(store.load_index("p", global, &spec("m")).unwrap().is_none());
    }
    fs::write(index, &good[..good.len() / 2]).unwrap();
    let rebuilt = store
        .ensure_index(
            "p",
            global,
            &spec("m"),
            8,
            whole_files,
            &[],
            fake_embed,
            |_| {},
        )
        .unwrap();
    assert_eq!(rebuilt, built);

    let pack = &files_in(&store.shared().join("packs"), "pack")[0];
    let good = fs::read(pack).unwrap();
    for at in 0..good.len() {
        let mut bad = good.clone();
        bad[at] ^= 1;
        fs::write(pack, &bad).unwrap();
        // Damage in the file table is seen as the pack is opened, and the
        // import is left out of the snapshot and reported; damage in a file
        // is seen as the file is read.
        let snapshot = store.snapshot("p").unwrap();
        let read = match snapshot.bundles.first() {
            Some(bundle) => bundle.pack.read("a.md").map(|_| ()),
            None => {
                assert_eq!(snapshot.damaged.len(), 1, "byte {at}");
                assert_eq!(snapshot.damaged[0].name, "rules");
                continue;
            }
        };
        assert!(read.is_err(), "a flipped bit at byte {at} went unnoticed");
    }
    // Pulling the same bundle again repairs it.
    store
        .install_global("rules", pinned(""), content())
        .unwrap();
    assert_eq!(fs::read(pack).unwrap(), good);

    // A pack another format version wrote is not repaired but reported, and
    // left for the argosy that can read it.
    let mut newer = good.clone();
    newer[8..12].copy_from_slice(&2u32.to_le_bytes());
    fs::write(pack, &newer).unwrap();
    let error = store
        .install_global("rules", pinned(""), content())
        .unwrap_err();
    assert!(
        matches!(error, StoreError::UnsupportedVersion { version: 2, .. }),
        "{error}"
    );
    assert_eq!(fs::read(pack).unwrap(), newer);
    let snapshot = store.snapshot("p").unwrap();
    assert!(snapshot.bundles.is_empty());
    assert_eq!(snapshot.damaged.len(), 1);
    assert!(
        matches!(
            snapshot.damaged[0].error,
            StoreError::UnsupportedVersion { version: 2, .. }
        ),
        "{:?}",
        snapshot.damaged[0].error
    );
}

#[test]
fn a_newer_or_older_format_is_reported_and_left_alone() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let edit = || vec![put("a.md", "x", Expect::Any)];
    store.commit_local_edits("p", edit()).unwrap();
    let path = store.project_dir("p").unwrap().join("MANIFEST");
    for (version, body) in [(3, "something else\n"), (1, "generation 4\n")] {
        let other = format!("argosy-manifest {version}\n{body}");
        fs::write(&path, &other).unwrap();
        let error = store.commit_local_edits("p", edit()).unwrap_err();
        assert!(matches!(
            error,
            StoreError::UnsupportedVersion { version: found, .. } if found == version
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), other);
    }
}

#[test]
fn a_manifest_holds_the_whole_pin_and_refuses_a_damaged_one() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let mut pin = pinned("9f1c0b7a");
    pin.url = "git@github.com:acme/rules.git".to_string();
    pin.integrity = Integrity::NoSidecar;
    let pack = store
        .install_global("rules", pin.clone(), vec![file("a.md", "a")])
        .unwrap();
    let manifest = store.snapshot("p").unwrap().global;
    assert_eq!(manifest.imports["rules"].pin, pin);
    assert_eq!(pin.integrity.to_string(), "no sidecar");

    // A pin that cannot be written back as a manifest line stores nothing.
    let unwritable = [
        Pin {
            commit: "9F1C0B7A".to_string(),
            ..pin.clone()
        },
        Pin {
            commit: "9f1c0b7a".to_string(),
            ..pin.clone()
        },
        Pin {
            url: "has a space".to_string(),
            ..pin.clone()
        },
        Pin {
            reference: String::new(),
            ..pin.clone()
        },
    ];
    for bad in unwritable {
        let error = store
            .install_global("rules", bad, vec![file("b.md", "b")])
            .unwrap_err();
        assert!(matches!(error, StoreError::InvalidName { .. }), "{error}");
    }
    assert_eq!(store.snapshot("p").unwrap().global, manifest);

    // A manifest whose import line has the wrong words is damaged.
    let path = store.root.join("global/MANIFEST");
    let good = fs::read_to_string(&path).unwrap();
    let base = format!("import rules {pack} https://github.com/acme/rules main");
    let commit = pin.commit;
    for line in [
        base.clone(),
        format!("{base} {commit}"),
        format!("{base} {commit} verified extra"),
        format!("{base} {commit} no"),
        format!("{base} {commit} sidecar"),
        format!("{base} {commit} no sidecar more"),
    ] {
        let body = format!("argosy-manifest 2\ngeneration 7\n{line}");
        let line = format!("{body}\nchecksum {}\n", Digest::of(body.as_bytes()));
        fs::write(&path, &line).unwrap();
        let error = store.snapshot("p").unwrap_err();
        assert!(
            matches!(error, StoreError::Corrupt { .. }),
            "{line:?}: {error}"
        );
    }
    fs::write(&path, good).unwrap();
    assert_eq!(store.snapshot("p").unwrap().global, manifest);
}

#[test]
fn garbage_collection_keeps_everything_still_listed() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let bundle = |text: &str| vec![file("a.md", text)];
    store
        .install_global("g", pinned(""), bundle("old"))
        .unwrap();
    store
        .install_global("g", pinned(""), bundle("new"))
        .unwrap();
    store
        .install_project("p", "i", pinned(""), bundle("import"))
        .unwrap();
    store
        .install_project("q", "i", pinned(""), bundle("import"))
        .unwrap();
    fs::write(store.root.join("projects/.DS_Store"), "").unwrap();

    assert_eq!(
        store.collect_garbage(&HashSet::new()).unwrap(),
        1,
        "only `old` is unused"
    );
    assert!(store.remove_project_import("p", "i").unwrap());
    assert!(!store.remove_project_import("p", "i").unwrap());
    assert_eq!(
        store.collect_garbage(&HashSet::new()).unwrap(),
        0,
        "`q` still uses it"
    );

    // With one project unreadable, nothing is provably unused.
    let manifest = store.project_dir("q").unwrap().join("MANIFEST");
    let good = fs::read(&manifest).unwrap();
    fs::write(&manifest, "scribble").unwrap();
    assert!(store.remove_global("g").unwrap());
    assert!(store.collect_garbage(&HashSet::new()).is_err());
    fs::write(&manifest, good).unwrap();
    assert_eq!(store.collect_garbage(&HashSet::new()).unwrap(), 1);
    assert_eq!(store.snapshot("q").unwrap().bundles.len(), 1);
}

#[test]
fn garbage_collection_sweeps_a_project_under_its_lock() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let first = store
        .commit_local_edits("p", vec![put("a.md", "one", Expect::Absent)])
        .unwrap()
        .pack;
    let (lock, dir) = store.lock_project("p").unwrap();

    // With the lock held, collection must not reach the project at all.
    let (done, finished) = std::sync::mpsc::channel();
    let worker = store.clone();
    thread::spawn(move || {
        let _ = done.send(worker.collect_garbage(&HashSet::new()));
    });
    assert!(
        finished.recv_timeout(Duration::from_millis(300)).is_err(),
        "collection did not wait for the project lock"
    );

    // A commit lands meanwhile, and a build, which takes no scope lock,
    // writes its segment: neither is in the listing collection took first.
    let (now, spec) = (SystemTime::now(), spec("m"));
    let second = Pack::write(&dir.join("packs"), vec![file("a.md", "two")]).unwrap();
    let mut manifest = Manifest::load(&dir).unwrap();
    manifest.local = Some(Local {
        pack: second,
        since: now,
    });
    manifest.previous = vec![Version {
        pack: first,
        since: now,
        saved: now,
    }];
    manifest.commit(&dir).unwrap();
    let bundle = Bundle {
        name: None,
        origin: Origin::Local,
        pin: None,
        pack: Pack::open(&dir.join("packs"), second).unwrap(),
    };
    let segment = store
        .ensure_index("p", &bundle, &spec, 8, whole_files, &[], fake_embed, |_| {})
        .unwrap();
    drop(lock);

    assert_eq!(
        finished
            .recv_timeout(Duration::from_secs(20))
            .unwrap()
            .unwrap(),
        0
    );
    let built = dir
        .join("index")
        .join(format!("{}.{}.idx", second, spec.id()));
    assert!(
        built.exists(),
        "the new version's segment was swept as unlisted"
    );
    assert_eq!(
        store.load_index("p", &bundle, &spec).unwrap(),
        Some(segment)
    );
}

#[cfg(unix)]
#[test]
fn a_committed_write_is_not_reported_as_failed() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = Scratch::new();
    let dir = scratch.0.join("scope");
    files::create_private_dir(&dir).unwrap();
    // Writable and searchable, but not readable: the directory cannot be
    // opened to flush it.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o300)).unwrap();
    if fs::File::open(&dir).is_ok() {
        // Root reads whatever the mode says: nothing to test.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let written = files::write_atomic(&dir, "file", &[b"content"], |_| Ok(()));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    written.expect("the name was taken; only the directory flush failed");
    assert_eq!(fs::read_to_string(dir.join("file")).unwrap(), "content");
}

#[test]
fn stale_spec_segments_of_live_packs_go_after_a_month() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let bundle = || vec![file("a.md", "alpha"), file("b.md", "beta")];
    store.install_global("g", pinned(""), bundle()).unwrap();
    for path in ["a.md", "b.md"] {
        let text = path.trim_end_matches(".md");
        store
            .commit_local_edits("p", vec![put(path, text, Expect::Absent)])
            .unwrap();
    }
    let snapshot = store.snapshot("p").unwrap();
    let wanted = HashSet::from([spec("m").id()]);

    // Segments of pulled bundles live in the shared index; the local
    // bundle's live in the project's.
    for origin in [Origin::Global, Origin::Local] {
        let imported = find(&snapshot, origin);
        let dir = match origin {
            Origin::Local => store.project_dir("p").unwrap().join("index"),
            _ => store.shared().join("index"),
        };
        for spec in [spec("m"), spec("n")] {
            store
                .ensure_index(
                    "p",
                    imported,
                    &spec,
                    8,
                    whole_files,
                    &[],
                    fake_embed,
                    |_| {},
                )
                .unwrap();
        }
        let segment =
            |spec: &IndexSpec| dir.join(format!("{}.{}.idx", imported.pack.id(), spec.id()));
        let (kept, stale) = (segment(&spec("m")), segment(&spec("n")));

        age(&stale, 29);
        assert_eq!(store.collect_garbage(&wanted).unwrap(), 0);
        assert!(stale.exists() && kept.exists());
        age(&stale, 31);
        assert_eq!(store.collect_garbage(&wanted).unwrap(), 1, "{origin:?}");
        assert!(!stale.exists() && kept.exists());

        // A journal outlives its build by at most a day.
        let journal = dir.join(IndexSegment::partial_name(imported.pack.id(), &spec("m")));
        fs::write(&journal, "unfinished").unwrap();
        assert_eq!(store.collect_garbage(&wanted).unwrap(), 0);
        age(&journal, 2);
        assert_eq!(store.collect_garbage(&wanted).unwrap(), 1);
        assert!(!journal.exists());

        // A wanted spec's segment stays, however old.
        age(&kept, 400);
        assert_eq!(store.collect_garbage(&wanted).unwrap(), 0);
        assert!(kept.exists());

        // A spec nobody wants, but a segment somebody loads, is in use: the
        // load touches it, and only a month without a load lets it go.
        store
            .ensure_index(
                "p",
                imported,
                &spec("n"),
                8,
                whole_files,
                &[],
                fake_embed,
                |_| {},
            )
            .unwrap();
        let in_use = segment(&spec("n"));
        age(&in_use, 40);
        assert!(
            store
                .load_index("p", imported, &spec("n"))
                .unwrap()
                .is_some()
        );
        assert_eq!(store.collect_garbage(&wanted).unwrap(), 0, "{origin:?}");
        assert!(in_use.exists());
        age(&in_use, 31);
        assert_eq!(store.collect_garbage(&wanted).unwrap(), 1, "{origin:?}");
        assert!(!in_use.exists());
    }
}

#[test]
fn unsafe_names_and_paths_are_refused() {
    let scratch = Scratch::new();
    let store = scratch.store();
    for path in [
        "", "/a", "../a", "a/../b", "a//b", "a/", "./a", "a\\b", "C:a",
    ] {
        let error = store.install_global("g", pinned(""), vec![file(path, "")]);
        assert!(
            matches!(error, Err(StoreError::InvalidPath { .. })),
            "{path}"
        );
    }
    let twice = vec![file("a", "1"), file("a", "2")];
    assert!(store.install_global("g", pinned(""), twice).is_err());
    // `a.b` sorts between `a` and `a/c`.
    let nested = vec![file("a", ""), file("a.b", ""), file("a/c", "")];
    assert!(store.install_global("g", pinned(""), nested).is_err());
    // Two names that differ only by case are one name on macOS and Windows:
    // a bundle that could not be exported there is refused everywhere.
    for paths in [
        ["memory/Notes.md", "memory/notes.md"],
        ["skill/Run.sh", "skill/run.sh"],
        ["memory", "Memory/a.md"],
        ["Memory", "memory/a.md"],
    ] {
        let files = paths.iter().map(|path| file(path, "")).collect();
        let error = store.install_global("g", pinned(""), files).unwrap_err();
        assert!(matches!(error, StoreError::InvalidPath { .. }), "{paths:?}");
        let edits = paths
            .iter()
            .map(|path| put(path, "", Expect::Absent))
            .collect();
        assert!(
            matches!(
                store.commit_local_edits("p", edits),
                Err(StoreError::InvalidPath { .. })
            ),
            "{paths:?}"
        );
    }
    assert_eq!(store.snapshot("p").unwrap().project, Manifest::default());
    for name in ["", "a b", "a\nlocal", "a/b"] {
        assert!(
            store.install_global(name, pinned(""), vec![]).is_err(),
            "{name}"
        );
    }
    for slug in ["", ".", "..", "a/b", "a\\b"] {
        assert!(store.snapshot(slug).is_err(), "{slug}");
    }
    assert_eq!(store.snapshot("p").unwrap().global, Manifest::default());
}

#[test]
fn export_restores_the_exact_files() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let mut script = file("skill/deploy/run.sh", "#!/bin/sh\n");
    script.executable = true;
    let mut binary = file("skill/deploy/logo.png", "");
    binary.bytes = vec![0, 159, 146, 150, 13, 10];
    let text = file(
        "document/a.md",
        "---\ntype: Note\n---\r\n\u{200b}body\n\n\n",
    );
    let all = vec![text, binary, script];
    store.install_global("g", pinned(""), all.clone()).unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let pack = &find(&snapshot, Origin::Global).pack;
    let dest = scratch.0.join("out");
    pack.export(&dest).unwrap();
    for file in &all {
        assert_eq!(fs::read(dest.join(&file.path)).unwrap(), file.bytes);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &str| fs::metadata(dest.join(path)).unwrap().permissions().mode();
        assert_ne!(mode("skill/deploy/run.sh") & 0o100, 0);
        assert_eq!(mode("document/a.md") & 0o111, 0);
        let root = fs::metadata(&store.root).unwrap().permissions().mode();
        assert_eq!(root & 0o077, 0, "the store must be private");
    }
    assert!(
        pack.export(&dest).is_err(),
        "never writes into existing files"
    );
}

#[test]
fn export_names_a_bundle_by_name_or_a_kept_local_version() {
    use crate::index::tests::make_argosy;
    use crate::package::pack_files;
    use engine::put_all;

    let scratch = Scratch::new();
    let store = scratch.store();
    put_all(
        &store,
        "p",
        make_argosy("local", &[("document/a.md", "first")]).path(),
    );
    let first = find(&store.snapshot("p").unwrap(), Origin::Local).pack.id();
    put_all(
        &store,
        "p",
        make_argosy("local", &[("document/a.md", "second")]).path(),
    );
    let current = find(&store.snapshot("p").unwrap(), Origin::Local).pack.id();
    assert_ne!(first, current);

    let out = |name: &str| scratch.0.join(name);
    let now = store.export("p", "local", None, &out("now")).unwrap();
    assert_eq!(now.version, current);
    assert_eq!(now.origin, Origin::Local);
    assert_eq!(now.files, 2);
    assert_eq!(
        now.argosy_version.as_ref().map(|v| v.to_string()),
        Some("0.3.1".into())
    );
    assert_eq!(
        fs::read(out("now").join("document/a.md")).unwrap(),
        b"second"
    );

    let then = store
        .export("p", "local", Some(first), &out("then"))
        .unwrap();
    assert_eq!(then.version, first);
    assert_eq!(
        fs::read(out("then").join("document/a.md")).unwrap(),
        b"first"
    );

    // A version retention has dropped, a bundle nobody lists, a directory
    // that is already there, and a version of an import.
    let error = store
        .export("p", "local", Some(Digest::of(b"never")), &out("gone"))
        .unwrap_err();
    assert!(
        matches!(
            error,
            crate::Error::Store {
                source: StoreError::VersionGone { .. }
            }
        ),
        "{error:?}"
    );
    let error = store
        .export("p", "no-such", None, &out("none"))
        .unwrap_err();
    assert!(
        matches!(error, crate::Error::UnknownArgosy { .. }),
        "{error:?}"
    );
    let error = store.export("p", "local", None, &out("now")).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    assert!(!out("gone").exists() && !out("none").exists());

    store
        .install_project(
            "p",
            "rules",
            pinned("c0ffee"),
            pack_files(make_argosy("rules", &[("skill/one.md", "Skill.")]).path()).unwrap(),
        )
        .unwrap();
    let import = store.export("p", "rules", None, &out("import")).unwrap();
    assert_eq!(import.name, "rules");
    assert_eq!(import.origin, Origin::Project);
    assert!(
        fs::read_to_string(out("import").join("skill/one.md"))
            .unwrap()
            .contains("Skill.")
    );
    let error = store
        .export("p", "rules", Some(first), &out("import-version"))
        .unwrap_err();
    assert!(error.to_string().contains("`--version`"), "{error}");
}

#[test]
fn segments_are_listed_by_spec_and_time_without_being_opened() {
    use crate::index::EmbeddingProvider as _;
    use crate::index::tests::make_argosy;
    use engine::{ensure, put_all};

    let scratch = Scratch::new();
    let store = scratch.store();
    put_all(
        &store,
        "p",
        make_argosy("local", &[("document/a.md", "A document.")]).path(),
    );
    let snapshot = store.snapshot("p").unwrap();
    let local = find(&snapshot, Origin::Local).pack.id();
    assert!(
        store
            .segments("p", Origin::Local, local)
            .unwrap()
            .is_empty()
    );

    let mut engine = engine::with_mock(&store);
    ensure(&mut engine);
    let (vectors, lexical) = specs(
        crate::index::tests::MockEmbedder::new().model_id(),
        &crate::index::ChunkConfig::default(),
    );
    let mut listed: Vec<(Digest, SystemTime)> = store
        .segments("p", Origin::Local, local)
        .unwrap()
        .into_iter()
        .map(|segment| (segment.spec, segment.modified))
        .collect();
    listed.sort();
    let mut wanted = vec![vectors.id(), lexical.id()];
    wanted.sort();
    assert_eq!(
        listed.iter().map(|(spec, _)| *spec).collect::<Vec<_>>(),
        wanted
    );
    assert!(
        listed
            .iter()
            .all(|(_, modified)| *modified > SystemTime::UNIX_EPOCH)
    );
}

#[test]
fn a_sidecar_listing_is_enough_to_plan_an_update() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let old = vec![file("a.md", "a"), file("b.md", "b"), file("c.md", "c")];
    store.install_global("g", pinned(""), old).unwrap();
    let listing = [("a.md", "a"), ("b.md", "B"), ("d.md", "d")]
        .map(|(path, text)| (path.to_string(), Digest::of(text.as_bytes())));
    let snapshot = store.snapshot("p").unwrap();
    let diff = find(&snapshot, Origin::Global).pack.diff(&listing.into());
    assert_eq!(diff.added, ["d.md"]);
    assert_eq!(diff.changed, ["b.md"]);
    assert_eq!(diff.removed, ["c.md"]);
}

#[test]
fn a_project_writes_while_shared_content_is_locked() {
    let scratch = Scratch::new();
    let store = scratch.store();
    store
        .install_global("g", pinned(""), vec![file("a.md", "g")])
        .unwrap();
    let held = store.lock_shared().unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    let worker = store.clone();
    thread::spawn(move || {
        let edit = put("memory/a.md", "x", Expect::Absent);
        let result = worker.commit_local_edits("p", vec![edit]);
        let seen = worker.snapshot("p").map(|s| s.bundles.len());
        let _ = done.send((result.is_ok(), seen.unwrap_or(0)));
    });
    let outcome = finished.recv_timeout(Duration::from_secs(20));
    drop(held);
    assert_eq!(
        outcome,
        Ok((true, 2)),
        "a local write waited for the pull lock"
    );
}

fn fields(concept_type: &str, tags: &[&str]) -> ConceptFields {
    ConceptFields {
        concept_type: Some(concept_type.to_string()),
        description: Some("d".to_string()),
        tags: tags.iter().map(|tag| tag.to_string()).collect(),
        language: Some("rust".to_string()),
        category: None,
        verified: Some("true".to_string()),
    }
}

/// Two passages of `document/a.md`, one of `document/b.md`, each carrying its
/// file's fields.
fn rich_passages(pack: &Pack) -> Result<Vec<PassageInput>> {
    let text = |path: &str| String::from_utf8(pack.read(path).unwrap()).unwrap();
    let passage = |path: &str, ordinal: u32, body: String, fields: &ConceptFields| PassageInput {
        end: text(path).len() as u64,
        path: path.to_string(),
        ordinal,
        start: 0,
        start_line: 1,
        end_line: 1,
        heading_path: String::new(),
        embed_text: body,
        fields: fields.clone(),
    };
    let a = fields("Note", &["x", "y"]);
    Ok(vec![
        passage("document/a.md", 0, text("document/a.md"), &a),
        passage(
            "document/a.md",
            1,
            "Hello again hello world".to_string(),
            &a,
        ),
        passage(
            "document/b.md",
            0,
            text("document/b.md"),
            &fields("Skill", &[]),
        ),
    ])
}

#[test]
fn segments_carry_fields_and_postings() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let bundle = vec![
        file("document/a.md", "Hello hello world"),
        file("document/b.md", "Café world"),
    ];
    store.install_global("g", pinned(""), bundle).unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let global = find(&snapshot, Origin::Global);
    let spec = spec("m");
    let segment = store
        .ensure_index(
            "p",
            global,
            &spec,
            8,
            rich_passages,
            &[],
            fake_embed,
            |_| {},
        )
        .unwrap();

    let a = segment.fields("document/a.md").unwrap();
    assert_eq!(a, &fields("Note", &["x", "y"]));
    assert_eq!(
        segment.fields("document/b.md").unwrap().tags,
        Vec::<String>::new()
    );
    assert!(segment.fields("document/c.md").is_none());

    let lexical = segment.lexical();
    assert_eq!(lexical.tf("hello"), Some([[0, 2], [1, 2]].as_slice()));
    assert_eq!(
        lexical.tf("world"),
        Some([[0, 1], [1, 1], [2, 1]].as_slice())
    );
    assert_eq!(lexical.tf("cafe"), Some([[2, 1]].as_slice()));
    // The concept id is indexed beside the passage: `document/a` in both rows.
    assert_eq!(lexical.tf("a"), Some([[0, 1], [1, 1]].as_slice()));
    assert_eq!(
        lexical.tf("document"),
        Some([[0, 1], [1, 1], [2, 1]].as_slice())
    );
    assert_eq!(lexical.tf("hello world"), None);
    assert_eq!(lexical.total_tokens(), 5 + 6 + 4);
    assert_eq!(
        (lexical.doc_len(0), lexical.doc_len(1), lexical.doc_len(2)),
        (5, 6, 4)
    );
    assert_eq!(
        segment.lexical().phrase_postings(&["hello".to_string()]),
        [[0, 2], [1, 2]]
    );
    assert_eq!(
        segment
            .lexical()
            .phrase_postings(&["hello".into(), "hello".into()]),
        [[0, 1]]
    );
    assert_eq!(
        segment
            .lexical()
            .phrase_postings(&["world".into(), "hello".into()]),
        Vec::<[u32; 2]>::new()
    );
    // Never across the two columns: `world` ends the passage, `document` starts the id.
    assert_eq!(
        segment
            .lexical()
            .phrase_postings(&["world".into(), "document".into()]),
        Vec::<[u32; 2]>::new()
    );

    // The file on disk reads back the same, and writes the same bytes again.
    let stored = store.load_index("p", global, &spec).unwrap().unwrap();
    assert_eq!(stored, segment);
    let dir = store.shared().join("index");
    let bytes = fs::read(&files_in(&dir, "idx")[0]).unwrap();
    assert_eq!(&bytes[8..12], &2u32.to_le_bytes(), "format 2");
    stored.write(&dir).unwrap();
    assert_eq!(fs::read(&files_in(&dir, "idx")[0]).unwrap(), bytes);
}

#[test]
fn passages_that_disagree_or_are_not_concepts_are_refused() {
    let scratch = Scratch::new();
    let store = scratch.store();
    store
        .install_global("g", pinned(""), vec![file("document/a.md", "one")])
        .unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let global = find(&snapshot, Origin::Global);
    let spec = spec("m");
    let escaping = |pack: &Pack| {
        let mut inputs = whole_files(pack)?;
        inputs.push(PassageInput {
            path: "../escape.md".to_string(),
            ..inputs[0].clone()
        });
        Ok(inputs)
    };
    let error = store
        .ensure_index("p", global, &spec, 8, escaping, &[], fake_embed, |_| {})
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::InvalidIndex { reason } if reason.contains("../escape.md")),
        "{error}"
    );

    store
        .install_global("h", pinned(""), vec![file("document/a.md", "one")])
        .unwrap();
    let import = store
        .snapshot("p")
        .unwrap()
        .bundles
        .into_iter()
        .find(|bundle| bundle.name.as_deref() == Some("h"))
        .unwrap();
    let disagreeing = |pack: &Pack| {
        let mut inputs = whole_files(pack)?;
        inputs.push(PassageInput {
            fields: fields("Note", &["other"]),
            ..inputs[0].clone()
        });
        Ok(inputs)
    };
    let error = store
        .ensure_index("p", &import, &spec, 8, disagreeing, &[], fake_embed, |_| {})
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::InvalidIndex { reason } if reason.contains("document/a.md") && reason.contains("fields")),
        "{error}"
    );
    assert_eq!(files_in(&store.shared().join("index"), "idx").len(), 0);
}

#[test]
fn a_segment_of_the_previous_format_is_rebuilt() {
    let scratch = Scratch::new();
    let store = scratch.store();
    store
        .install_global(
            "g",
            pinned(""),
            vec![file("a.md", "alpha"), file("b.md", "beta")],
        )
        .unwrap();
    let snapshot = store.snapshot("p").unwrap();
    let global = find(&snapshot, Origin::Global);
    let spec = spec("m");
    let built = store
        .ensure_index("p", global, &spec, 8, whole_files, &[], fake_embed, |_| {})
        .unwrap();
    let path = files_in(&store.shared().join("index"), "idx")[0].clone();
    let good = fs::read(&path).unwrap();
    let mut older = good.clone();
    older[8..12].copy_from_slice(&1u32.to_le_bytes());
    fs::write(&path, &older).unwrap();
    assert!(store.load_index("p", global, &spec).unwrap().is_none());

    let mut embedded = 0;
    let rebuilt = store
        .ensure_index(
            "p",
            global,
            &spec,
            8,
            whole_files,
            &[],
            |texts| {
                embedded += texts.len();
                fake_embed(texts)
            },
            |_| {},
        )
        .unwrap();
    assert_eq!(embedded, 2);
    assert_eq!(rebuilt, built);
    assert_eq!(fs::read(&path).unwrap(), good, "rebuilt byte for byte");
}

/// The process [`commits_survive_killed_processes`] starts and kills; does
/// nothing on its own.
#[test]
#[ignore = "helper process for commits_survive_killed_processes"]
fn kill_child() {
    let (Ok(root), Ok(role)) = (env::var("ARGOSY_KILL_ROOT"), env::var("ARGOSY_KILL_ROLE")) else {
        return;
    };
    let store = Store::open(Path::new(&root).join("store")).unwrap();
    // Windows hands a killed process's id to its replacement readily, so the
    // start time tells the children apart.
    let started = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let me = format!("{:x}{started:x}", std::process::id());
    let mut i = 0u64;
    loop {
        match role.as_str() {
            "pull" => {
                let bundle = vec![file("a.md", &format!("{me} {i}").repeat(500))];
                store
                    .install_global("g", pinned(""), bundle.clone())
                    .unwrap();
                store.install_project("b", "i", pinned(""), bundle).unwrap();
                store.collect_garbage(&HashSet::new()).unwrap();
            }
            "index" => {
                // One passage per call, slowly, so a kill lands mid-build
                // and the next indexer picks up the journal.
                let slow = |texts: &[&str]| {
                    thread::sleep(Duration::from_millis(20));
                    fake_embed(texts)
                };
                let snapshot = store.snapshot("b").unwrap();
                for bundle in &snapshot.bundles {
                    store
                        .ensure_index("b", bundle, &spec("m"), 1, whole_files, &[], slow, |_| {})
                        .unwrap();
                }
            }
            slug => {
                let path = format!("memory/{me}-{i}.md");
                let edit = put(&path, &path.repeat(20), Expect::Absent);
                store.commit_local_edits(slug, vec![edit]).unwrap();
                // Acknowledged only once the store said yes.
                let mut acks = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(Path::new(&root).join(format!("acks-{slug}-{me}")))
                    .unwrap();
                writeln!(acks, "{path}").unwrap();
            }
        }
        i += 1;
    }
}

/// Four local writers, a puller, and an indexer are killed at random while this
/// process reads. Every acknowledged write must survive, none may be applied
/// twice or dropped, and no read may see damage or go back in time.
///
/// `ARGOSY_KILL_SECONDS` lengthens the run.
#[test]
fn commits_survive_killed_processes() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let seconds = env::var("ARGOSY_KILL_SECONDS").map_or(4, |s| s.parse().unwrap());
    let start = |role: &str| -> Child {
        Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "store::tests::kill_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ARGOSY_KILL_ROOT", &scratch.0)
            .env("ARGOSY_KILL_ROLE", role)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let roles = ["a", "a", "a", "b", "pull", "index"];
    let mut children: Vec<Child> = roles.iter().map(|role| start(role)).collect();

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let reads = thread::scope(|scope| {
        let readers: Vec<_> = ["a", "b"]
            .map(|slug| {
                let store = &store;
                scope.spawn(move || {
                    let (mut last, mut reads) = ((0, 0), 0u64);
                    while Instant::now() < deadline {
                        let snapshot = store.snapshot(slug).unwrap();
                        let now = (snapshot.project.generation, snapshot.global.generation);
                        assert!(now.0 >= last.0 && now.1 >= last.1, "{last:?} -> {now:?}");
                        for bundle in &snapshot.bundles {
                            bundle.pack.verify().unwrap();
                            // An index is whole or absent, never torn, and a
                            // killed build's journal never passes for one.
                            if let Some(segment) =
                                store.load_index(slug, bundle, &spec("m")).unwrap()
                            {
                                assert_eq!(segment.passages().len(), bundle.pack.entries().len());
                                if !segment.passages().is_empty() {
                                    assert_eq!(
                                        segment.vector(0).len(),
                                        segment.dimensions() as usize
                                    );
                                }
                            }
                        }
                        (last, reads) = (now, reads + 1);
                    }
                    reads
                })
            })
            .into();

        let mut died_alone = None;
        let (mut random, mut kills) = (0x2545_F491_4F6C_DD1D_u64, 0);
        while Instant::now() < deadline {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            thread::sleep(Duration::from_millis(15 + random % 100));
            let victim = (random >> 32) as usize % children.len();
            if let Some(status) = children[victim].try_wait().unwrap() {
                died_alone = Some((roles[victim], status));
                break;
            }
            children[victim].kill().unwrap();
            children[victim].wait().unwrap();
            children[victim] = start(roles[victim]);
            kills += 1;
        }
        for child in &mut children {
            let _ = child.kill();
            child.wait().unwrap();
        }
        assert_eq!(died_alone, None, "a process failed without being killed");
        let reads: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
        eprintln!("{kills} kills, {reads} reads");
        reads
    });
    assert!(reads > 0);

    let mut acknowledged = 0;
    for slug in ["a", "b"] {
        let snapshot = store.snapshot(slug).unwrap();
        let pack = &find(&snapshot, Origin::Local).pack;
        pack.verify().unwrap();
        let stored: BTreeSet<&str> = pack.entries().iter().map(|e| e.path.as_str()).collect();
        for entry in fs::read_dir(&scratch.0).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name.starts_with(&format!("acks-{slug}-")) {
                for line in fs::read_to_string(&path).unwrap().split_inclusive('\n') {
                    if let Some(written) = line.strip_suffix('\n') {
                        assert!(stored.contains(written), "lost {written}");
                        acknowledged += 1;
                    }
                }
            }
        }
        if slug == "a" {
            // Only local writes touch this project, each adding one file.
            assert_eq!(snapshot.project.generation, stored.len() as u64);
        }
    }
    eprintln!("{acknowledged} acknowledged writes, none lost");
    assert!(acknowledged > 0);
}
