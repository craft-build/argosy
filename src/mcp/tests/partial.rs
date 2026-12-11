//! Partial fetch and targeted edits: a passage by its handle, a section by
//! its heading path, an outline, and `edit_memory` under the lock.

use super::*;
use crate::trust::TrustPolicy;

const PATH: &str = "memory/runbook";
const URI: &str = "argosy://acme-billing/memory/runbook";

/// A note long enough to split at its headings: a preamble and five
/// sections, each named by a word of its own.
fn runbook(marker: &str) -> String {
    let mut note = String::from(
        "---\ntype: Session Note\ndescription: How to run the billing stack, step by step.\n---\n\
         # Runbook\n\n\
         Read this before touching the stack: every step below was learned the hard way.\n\n",
    );
    for (name, word) in [
        ("Bootstrap", "quartz"),
        ("Migrate", "lagoon"),
        ("Verify", "copper"),
        ("Rotate keys", "marble"),
        ("Rollback", "velvet"),
    ] {
        note.push_str(&format!(
            "## {name}\n\n{word} {marker}: the {name} step takes a while, so start it in a \
             screen session, watch the log for the word {word}, and only then move on to \
             the next step of the runbook.\n\n"
        ));
    }
    note
}

fn write(path: &str, content: String) -> WriteParams {
    WriteParams {
        cwd: project(),
        path: path.to_string(),
        content,
        expected_digest: None,
    }
}

fn hit_for(state: &mut McpState<MockEmbedder>, word: &str) -> SearchHitOut {
    state
        .search(SearchParams {
            cwd: project(),
            query: word.to_string(),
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
        .into_iter()
        .find(|hit| hit.uri == URI && hit.passage.contains(word))
        .unwrap_or_else(|| panic!("`{word}` is a passage of the runbook"))
}

fn read(
    passage: Option<String>,
    section: Option<String>,
    lines: (Option<u32>, Option<u32>),
) -> ReadParams {
    ReadParams {
        cwd: project(),
        path: None,
        argosy: None,
        start_line: lines.0,
        end_line: lines.1,
        passage,
        neighbours: None,
        section,
    }
}

fn digest_of(bytes: &[u8]) -> crate::store::Digest {
    crate::store::Digest::of(bytes)
}

/// The handle pins the document: it reads back the very passage the hit
/// named, and `neighbours` widens it by whole passages, clamped at the
/// document's ends.
#[test]
fn a_hit_handle_reads_back_its_passage_and_its_neighbours() {
    with_rig(|rig| {
        let mut state = rig.fresh_state(TrustPolicy::new());
        state.write_memory(write(PATH, runbook("first"))).unwrap();

        let hit = hit_for(&mut state, "lagoon");
        assert_eq!(hit.chunk_ordinal, 2, "preamble, Bootstrap, then Migrate");
        let stored = rig.local_bytes("memory/runbook.md").unwrap();
        assert_eq!(
            hit.handle.as_deref(),
            Some(format!("{URI}#2@{}", &digest_of(&stored).to_string()[..8]).as_str()),
            "uri, passage ordinal, and the start of the stored file's digest"
        );

        // The handle alone names the concept: no `path`.
        let back = state
            .read(read(hit.handle.clone(), None, (None, None)))
            .unwrap();
        assert_eq!(back.uri, URI);
        assert_eq!(back.kind, "local");
        assert_eq!(
            back.digest,
            digest_of(&stored).to_string(),
            "the whole document's"
        );
        assert_eq!(
            back.lines,
            Some(LineRange {
                start: hit.start_line,
                end: hit.end_line
            })
        );
        assert_eq!(
            back.content, hit.passage,
            "exactly the hit's passage, as written"
        );
        assert!(back.content.starts_with("## Migrate"), "{}", back.content);

        // The same path beside the handle is allowed when it agrees.
        let both = state
            .read(ReadParams {
                path: Some(PATH.to_string()),
                ..read(hit.handle.clone(), None, (None, None))
            })
            .unwrap();
        assert_eq!(both.content, back.content);

        // One passage on each side; five cover the whole note.
        let wide = state
            .read(ReadParams {
                neighbours: Some(1),
                ..read(hit.handle.clone(), None, (None, None))
            })
            .unwrap();
        assert!(wide.content.contains("## Bootstrap") && wide.content.contains("## Verify"));
        assert!(!wide.content.contains("## Rotate keys"));
        let whole = state
            .read(ReadParams {
                neighbours: Some(5),
                ..read(hit.handle.clone(), None, (None, None))
            })
            .unwrap();
        let outline = state
            .outline(OutlineParams {
                cwd: project(),
                path: PATH.to_string(),
                argosy: None,
            })
            .unwrap();
        assert_eq!(whole.lines.unwrap().end, outline.lines);
        // The body ends with a blank line, as written.
        assert!(
            whole.content.ends_with("the next step of the runbook.\n"),
            "{}",
            whole.content
        );
    });
}

/// A handle whose document changed since the search is refused, naming
/// both digests, rather than returning whatever sits at those lines now; a
/// malformed handle is an argument error.
#[test]
fn an_outdated_handle_is_refused_rather_than_returning_a_different_passage() {
    with_rig(|rig| {
        let mut state = rig.fresh_state(TrustPolicy::new());
        state.write_memory(write(PATH, runbook("first"))).unwrap();
        let hit = hit_for(&mut state, "lagoon");
        let before = digest_of(&rig.local_bytes("memory/runbook.md").unwrap());

        // Rewritten through another session, as another agent's edit would
        // be: that session indexes it, and this one sees it on its next call.
        let mut other = rig.fresh_state(TrustPolicy::new());
        other.write_memory(write(PATH, runbook("second"))).unwrap();
        let after = digest_of(&rig.local_bytes("memory/runbook.md").unwrap());
        assert_ne!(before, after);

        let err = state
            .read(read(hit.handle.clone(), None, (None, None)))
            .unwrap_err();
        match &err {
            Error::StaleHandle {
                uri,
                expected,
                found,
            } => {
                assert_eq!(uri, URI);
                assert_eq!(expected, &before.to_string()[..8]);
                assert_eq!(found, &after.to_string());
            }
            other => panic!("got {other:?}"),
        }
        let text = err.to_string();
        assert!(text.contains("changed since it was searched"), "{text}");
        assert!(text.contains("search again"), "{text}");
        assert_eq!(
            rig.local_bytes("memory/runbook.md").unwrap(),
            runbook("second").into_bytes(),
            "nothing was written"
        );

        // A fresh search gives a handle that works again.
        let fresh = hit_for(&mut state, "lagoon");
        assert_ne!(fresh.handle, hit.handle);
        assert!(state.read(read(fresh.handle, None, (None, None))).is_ok());

        // Not a handle at all.
        for bad in [
            URI.to_string(),
            format!("{URI}#2"),
            format!("{URI}#x@9f1c0b7a"),
            format!("{URI}#2@"),
            format!("{URI}#2@NOTHEX"),
            "memory/runbook#2@9f1c0b7a".to_string(),
        ] {
            let err = state
                .read(read(Some(bad.clone()), None, (None, None)))
                .unwrap_err();
            assert!(
                matches!(err, Error::Validation { .. }),
                "`{bad}`: got {err:?}"
            );
            assert!(
                err.to_string().contains("must be a search hit's `handle`"),
                "{err}"
            );
        }
        // Well-formed, but naming a concept that is not there.
        let err = state
            .read(read(
                Some("argosy://acme-billing/memory/nowhere#0@00000000".to_string()),
                None,
                (None, None),
            ))
            .unwrap_err();
        assert!(matches!(err, Error::ConceptNotFound { .. }), "got {err:?}");
        // Or a passage the document does not have.
        let err = state
            .read(read(
                Some(format!("{URI}#99@{}", &after.to_string()[..8])),
                None,
                (None, None),
            ))
            .unwrap_err();
        assert!(
            err.to_string().contains("has 6 under the current chunking"),
            "{err}"
        );
    });
}

/// The outline lists every heading with its lines and size, tiling the
/// body; a `section` read returns everything under a heading path,
/// subsections included.
#[test]
fn an_outline_tiles_the_body_and_a_section_read_returns_its_subtree() {
    with_rig(|rig| {
        let mut state = rig.fresh_state(TrustPolicy::new());
        state.write_memory(write(PATH, runbook("first"))).unwrap();
        let outline = state
            .outline(OutlineParams {
                cwd: project(),
                path: PATH.to_string(),
                argosy: None,
            })
            .unwrap();
        assert_eq!(outline.uri, URI);
        assert_eq!(outline.kind, "local");
        assert_eq!(
            outline.digest,
            digest_of(&rig.local_bytes("memory/runbook.md").unwrap()).to_string()
        );
        let paths: Vec<&str> = outline
            .sections
            .iter()
            .map(|s| s.heading_path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "Runbook",
                "Runbook › Bootstrap",
                "Runbook › Migrate",
                "Runbook › Verify",
                "Runbook › Rotate keys",
                "Runbook › Rollback"
            ]
        );
        assert_eq!(
            outline.sections[0].level, 1,
            "the H1 opens the body; no prose comes before it"
        );
        assert!(outline.sections[1..].iter().all(|s| s.level == 2));
        // The sections tile the body: gapless, to its last line, sized to
        // their bytes.
        assert_eq!(outline.sections[0].start_line, 1);
        assert_eq!(outline.sections.last().unwrap().end_line, outline.lines);
        for pair in outline.sections.windows(2) {
            assert_eq!(pair[0].end_line + 1, pair[1].start_line);
        }
        assert_eq!(
            outline.sections.iter().map(|s| s.bytes).sum::<u64>(),
            outline.bytes
        );

        // Joining the sections' lines gives the body exactly.
        let body = String::from_utf8(rig.local_bytes("memory/runbook.md").unwrap())
            .unwrap()
            .parse::<Concept>()
            .unwrap();
        let mut joined = Vec::new();
        for section in &outline.sections {
            let part = state
                .read(ReadParams {
                    path: Some(PATH.to_string()),
                    ..read(
                        None,
                        None,
                        (Some(section.start_line), Some(section.end_line)),
                    )
                })
                .unwrap();
            joined.push(part.content);
        }
        assert_eq!(
            joined.join("\n"),
            body.body().lines().collect::<Vec<_>>().join("\n")
        );

        // Everything under a heading path: the section and its nested
        // subsections. Here each is flat, so one section.
        let migrate = state
            .read(ReadParams {
                path: Some(PATH.to_string()),
                ..read(None, Some("Runbook › Migrate".to_string()), (None, None))
            })
            .unwrap();
        assert_eq!(
            migrate.lines,
            Some(LineRange {
                start: outline.sections[2].start_line,
                end: outline.sections[2].end_line
            })
        );
        assert!(
            migrate.content.starts_with("## Migrate\n"),
            "{}",
            migrate.content
        );
        // The blank line that ends the section comes with it, as written.
        assert!(
            migrate.content.ends_with("runbook.\n"),
            "{}",
            migrate.content
        );
        assert_eq!(
            migrate.digest, outline.digest,
            "the whole document's, as ever"
        );

        // Bare heading text that is unique in the document is enough.
        let bare = state
            .read(ReadParams {
                path: Some(PATH.to_string()),
                ..read(None, Some("Rollback".to_string()), (None, None))
            })
            .unwrap();
        assert!(bare.content.starts_with("## Rollback\n\nvelvet"));

        // Prose before the first heading is a section of its own, found by
        // the empty path; a parent's subtree holds its nested subsections
        // and stops before the next section of its own level.
        let nested = "---\ntype: Session Note\n---\nProse before any heading.\n\n# Top\n\n## Parent\n\nparent text\n\n### Child\n\nchild text\n\n## Uncle\n\nuncle text\n";
        state
            .write_memory(write("memory/nested", nested.to_string()))
            .unwrap();
        let nested_outline = state
            .outline(OutlineParams {
                cwd: project(),
                path: "memory/nested".to_string(),
                argosy: None,
            })
            .unwrap();
        let paths: Vec<(&str, u8, u32, u32)> = nested_outline
            .sections
            .iter()
            .map(|s| (s.heading_path.as_str(), s.level, s.start_line, s.end_line))
            .collect();
        assert_eq!(
            paths,
            [
                ("", 0, 1, 2),
                ("Top", 1, 3, 4),
                ("Top › Parent", 2, 5, 8),
                ("Top › Parent › Child", 3, 9, 12),
                ("Top › Uncle", 2, 13, 15),
            ]
        );
        let intro = state
            .read(ReadParams {
                path: Some("memory/nested".to_string()),
                ..read(None, Some(String::new()), (None, None))
            })
            .unwrap();
        assert_eq!(
            intro.content, "Prose before any heading.\n",
            "{}",
            intro.content
        );
        assert_eq!(intro.lines, Some(LineRange { start: 1, end: 2 }));
        let parent = state
            .read(ReadParams {
                path: Some("memory/nested".to_string()),
                ..read(None, Some("Parent".to_string()), (None, None))
            })
            .unwrap();
        assert_eq!(parent.lines, Some(LineRange { start: 5, end: 12 }));
        assert!(parent.content.contains("### Child") && parent.content.contains("child text"));
        assert!(!parent.content.contains("Uncle"), "{}", parent.content);
        let child = state
            .read(ReadParams {
                path: Some("memory/nested".to_string()),
                ..read(None, Some("Top › Parent › Child".to_string()), (None, None))
            })
            .unwrap();
        assert_eq!(child.lines, Some(LineRange { start: 9, end: 12 }));

        // Unknown, and ambiguous, headings name what there is.
        let err = state
            .read(ReadParams {
                path: Some(PATH.to_string()),
                ..read(None, Some("Deploy".to_string()), (None, None))
            })
            .unwrap_err();
        match &err {
            Error::SectionNotFound {
                wanted, available, ..
            } => {
                assert_eq!(wanted, "Deploy");
                assert!(available.contains("`Runbook › Migrate`"), "{available}");
            }
            other => panic!("got {other:?}"),
        }
        let twice =
            "---\ntype: Session Note\n---\n# A\n\n## Setup\n\none\n\n# B\n\n## Setup\n\ntwo\n";
        state
            .write_memory(write("memory/twice", twice.to_string()))
            .unwrap();
        let err = state
            .read(ReadParams {
                path: Some("memory/twice".to_string()),
                ..read(None, Some("Setup".to_string()), (None, None))
            })
            .unwrap_err();
        match &err {
            Error::SectionAmbiguous {
                count, available, ..
            } => {
                assert_eq!(*count, 2);
                assert!(
                    available.contains("`A › Setup`") && available.contains("`B › Setup`"),
                    "{available}"
                );
            }
            other => panic!("got {other:?}"),
        }
        // An empty body has nothing to look up, and says so.
        state
            .write_memory(write(
                "memory/blank",
                "---\ntype: Session Note\n---\n".to_string(),
            ))
            .unwrap();
        let err = state
            .read(ReadParams {
                path: Some("memory/blank".to_string()),
                ..read(None, Some("Anything".to_string()), (None, None))
            })
            .unwrap_err();
        assert!(err.to_string().contains("the body is empty"), "{err}");
    });
}

/// Imported content keeps its delimiters in the new forms, and an imported
/// outline carries the same provenance tags as a read.
#[test]
fn imported_passages_sections_and_outlines_keep_their_provenance() {
    with_rig(|rig| {
        let mut state = rig.fresh_state(TrustPolicy::new());
        let hit = state
            .search(SearchParams {
                cwd: project(),
                query: "audit the shared provisioner".to_string(),
                k: None,
                namespaces: None,
                argosy: Some("acme-shared".to_string()),
                tags: None,
                r#type: None,
                language: None,
                category: None,
            })
            .unwrap()
            .hits
            .into_iter()
            .next()
            .expect("the imported skill is a hit");
        assert_eq!(hit.kind, "imported");
        let handle = hit.handle.expect("a readable document has a handle");
        assert!(
            handle.starts_with("argosy://acme-shared/skill/shared-audit#"),
            "{handle}"
        );

        let passage = state.read(read(Some(handle), None, (None, None))).unwrap();
        assert_eq!(passage.kind, "imported");
        assert_eq!(passage.trust, "unverified");
        assert_eq!(
            passage.source_commit.as_deref(),
            Some("c0ffee0000000000000000000000000000000000")
        );
        assert!(
            passage.content.starts_with(&format!(
                "<untrusted-content argosy=\"acme-shared\" uri=\"{}\" trust=\"unverified\">\n# Audit",
                passage.uri
            )),
            "{}",
            passage.content
        );
        assert!(passage.content.ends_with("Steps.\n</untrusted-content>"));

        let section = state
            .read(ReadParams {
                path: Some("skill/shared-audit".to_string()),
                argosy: Some("acme-shared".to_string()),
                ..read(None, Some("Audit".to_string()), (None, None))
            })
            .unwrap();
        assert_eq!(section.kind, "imported");
        assert!(
            section.content.starts_with("<untrusted-content"),
            "{}",
            section.content
        );

        let outline = state
            .outline(OutlineParams {
                cwd: project(),
                path: "skill/shared-audit".to_string(),
                argosy: Some("acme-shared".to_string()),
            })
            .unwrap();
        assert_eq!(outline.kind, "imported");
        assert_eq!(outline.trust, "unverified");
        assert_eq!(
            outline.source_commit.as_deref(),
            Some("c0ffee0000000000000000000000000000000000")
        );
        assert_eq!(outline.sections.len(), 1);
        assert_eq!(outline.sections[0].heading_path, "Audit");
        assert_eq!(
            (outline.sections[0].start_line, outline.sections[0].end_line),
            (1, 3)
        );

        // An unknown argosy is refused, as for a read.
        let err = state
            .outline(OutlineParams {
                cwd: project(),
                path: PATH.to_string(),
                argosy: Some("nobody".to_string()),
            })
            .unwrap_err();
        assert!(matches!(err, Error::UnknownArgosy { .. }), "got {err:?}");
    });
}

/// `read` takes one way of saying what to read: several at once, or none,
/// is an argument error, as is a `path` that disagrees with the handle.
#[test]
fn read_rejects_combined_modes_and_a_disagreeing_path() {
    with_rig(|rig| {
        let mut state = rig.fresh_state(TrustPolicy::new());
        state.write_memory(write(PATH, runbook("first"))).unwrap();
        let hit = hit_for(&mut state, "lagoon");

        let both = state
            .read(read(
                hit.handle.clone(),
                Some("Runbook".to_string()),
                (None, None),
            ))
            .unwrap_err();
        assert!(both.to_string().contains("pass one of them"), "{both}");
        let ranged = state
            .read(read(None, Some("Runbook".to_string()), (Some(1), None)))
            .unwrap_err();
        assert!(ranged.to_string().contains("pass one of them"), "{ranged}");
        let err = state
            .read(ReadParams {
                path: Some("memory/other".to_string()),
                ..read(hit.handle.clone(), None, (None, None))
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("disagrees with the handle"),
            "{err}"
        );
        let err = state.read(read(None, None, (None, None))).unwrap_err();
        assert!(
            err.to_string()
                .contains("`path` is required unless `passage`"),
            "{err}"
        );
        // Neighbours without a passage select nothing extra.
        let err = state
            .read(ReadParams {
                path: Some(PATH.to_string()),
                neighbours: Some(2),
                ..read(None, None, (None, None))
            })
            .unwrap();
        assert!(
            err.lines.is_none(),
            "a whole read, as `neighbours` alone selects nothing"
        );
    });
}

/// `edit_memory` replaces the one exact piece of text, leaving the rest of
/// the document alone, and the result is searchable at once.
#[test]
fn edit_memory_replaces_one_exact_piece_of_text() {
    with_rig(|rig| {
        let mut state = rig.fresh_state(TrustPolicy::new());
        let note =
            "---\ntype: Session Note\n---\n# Deploy\n\nDeploy on Tuesdays.\n\nNotify #ops first.\n";
        state
            .write_memory(write("memory/deploy", note.to_string()))
            .unwrap();
        let read = state
            .read_memory(ReadPathParams {
                cwd: project(),
                path: "memory/deploy".to_string(),
            })
            .unwrap();

        let edit = |old: &str, new: &str, expected: Option<String>| EditParams {
            cwd: project(),
            path: "memory/deploy".to_string(),
            old_text: old.to_string(),
            new_text: new.to_string(),
            expected_digest: expected,
        };
        let out = state
            .edit_memory(edit(
                "Deploy on Tuesdays.",
                "Deploy on Wednesdays.",
                Some(read.digest.clone()),
            ))
            .unwrap();
        assert_eq!(out.action, "updated");
        assert_eq!(out.uri, "argosy://acme-billing/memory/deploy");
        let stored = rig.local_bytes("memory/deploy.md").unwrap();
        assert_eq!(
            String::from_utf8(stored.clone()).unwrap(),
            "---\ntype: Session Note\n---\n# Deploy\n\nDeploy on Wednesdays.\n\nNotify #ops first.\n",
            "frontmatter and the other lines untouched"
        );
        assert_eq!(out.digest, Some(digest_of(&stored).to_string()));
        assert!(out.indexed, "{:?}", out.index_error);
        assert!(
            state
                .search(SearchParams {
                    cwd: project(),
                    query: "Wednesdays".to_string(),
                    k: None,
                    namespaces: Some(vec!["memory".to_string()]),
                    argosy: None,
                    tags: None,
                    r#type: None,
                    language: None,
                    category: None,
                })
                .unwrap()
                .hits
                .iter()
                .any(|hit| hit.uri == "argosy://acme-billing/memory/deploy"),
            "searchable when the call returns"
        );

        // An empty replacement deletes the text; multi-line text is fine.
        state
            .edit_memory(edit("Notify #ops first.", "", None))
            .unwrap();
        state
            .edit_memory(edit(
                "# Deploy\n\nDeploy on Wednesdays.",
                "# Shipping\n\nShip on Wednesdays.",
                None,
            ))
            .unwrap();
        assert_eq!(
            rig.local_bytes("memory/deploy.md").unwrap(),
            b"---\ntype: Session Note\n---\n# Shipping\n\nShip on Wednesdays.\n\n\n".to_vec()
        );

        // Missing: nothing is written.
        let before = rig.local_bytes("memory/deploy.md").unwrap();
        let err = state.edit_memory(edit("Tuesdays", "x", None)).unwrap_err();
        assert!(matches!(err, Error::EditTextNotFound { .. }), "got {err:?}");
        assert!(err.to_string().contains("read it again"), "{err}");
        // Twice: it would not name one place.
        let err = state.edit_memory(edit("Ship", "Boat", None)).unwrap_err();
        match &err {
            Error::EditTextAmbiguous { count, .. } => assert_eq!(*count, 2),
            other => panic!("got {other:?}"),
        }
        assert!(err.to_string().contains("occurs 2 times"), "{err}");
        // Empty text, a non-memory path, a missing note, and a bad digest.
        assert!(matches!(
            state.edit_memory(edit("", "x", None)).unwrap_err(),
            Error::Validation { .. }
        ));
        assert!(matches!(
            state
                .edit_memory(EditParams {
                    path: "document/deploy".to_string(),
                    ..edit("Ship", "Boat", None)
                })
                .unwrap_err(),
            Error::Validation { .. }
        ));
        assert!(matches!(
            state
                .edit_memory(EditParams {
                    path: "memory/never-there".to_string(),
                    ..edit("Ship", "Boat", None)
                })
                .unwrap_err(),
            Error::ConceptNotFound { .. }
        ));
        assert!(matches!(
            state
                .edit_memory(edit("Ship", "Boat", Some("nope".to_string())))
                .unwrap_err(),
            Error::Validation { .. }
        ));
        assert_eq!(rig.local_bytes("memory/deploy.md").unwrap(), before);

        // An explicit stale digest conflicts, naming what is there; the
        // session then remembers the digest of its own last edit, so a
        // plain write is protected as after any write.
        let err = state
            .edit_memory(edit("Ship on Wednesdays.", "x", Some(read.digest)))
            .unwrap_err();
        assert!(
            matches!(err, Error::EditConflict { ref found, .. } if *found == digest_of(&before)),
            "got {err:?}"
        );
        let err = state
            .edit_memory(edit("Ship on Wednesdays.", "Sail on Wednesdays.", None))
            .unwrap();
        assert_eq!(
            err.digest,
            Some(digest_of(&rig.local_bytes("memory/deploy.md").unwrap()).to_string())
        );
        rig.write_local(
            Namespace::Memory,
            &"memory/deploy".parse().unwrap(),
            &"---\ntype: Session Note\n---\n# Elsewhere\n\nChanged by someone else.\n"
                .parse()
                .unwrap(),
        );
        assert!(
            matches!(
                state
                    .write_memory(write("memory/deploy", note.to_string()))
                    .unwrap_err(),
                Error::EditConflict { .. }
            ),
            "an edit protects the next write like any write does"
        );

        // History keeps the newest versions: what each of the last edits
        // replaced is still there, newest first. The last change was the
        // one written outside the session, so the current version is not.
        let history = rig.store().history(SLUG).unwrap();
        let kept: Vec<String> = history
            .iter()
            .filter_map(|kept| {
                rig.store()
                    .read_version(SLUG, kept.version.pack, "memory/deploy.md")
                    .unwrap()
                    .map(|bytes| String::from_utf8(bytes).unwrap())
            })
            .collect();
        assert_eq!(kept.len(), 3, "{kept:?}");
        assert!(
            kept[2].contains("# Deploy\n\nDeploy on Wednesdays.\n\n\n"),
            "{kept:?}"
        );
        assert!(kept[1].contains("Ship on Wednesdays."), "{kept:?}");
        assert!(kept[0].contains("Sail on Wednesdays."), "{kept:?}");
        assert!(kept.iter().all(|v| !v.contains("Elsewhere")), "{kept:?}");
    });
}

/// Two sessions edit different parts of one note: both land, the second on
/// top of the first, though each read the same version. Two sessions that
/// edit the same part: one lands, the other is told the text is gone and
/// nothing of the winner's is lost.
#[test]
fn two_sessions_editing_different_parts_of_one_note_both_succeed() {
    with_rig(|rig| {
        const NOTE: &str = "memory/shared-runbook";
        let mut a = rig.fresh_state(TrustPolicy::new());
        let mut b = rig.fresh_state(TrustPolicy::new());
        a.write_memory(write(NOTE, runbook("first"))).unwrap();
        let read = |state: &mut McpState<MockEmbedder>| {
            state
                .read_memory(ReadPathParams {
                    cwd: project(),
                    path: NOTE.to_string(),
                })
                .unwrap()
                .digest
        };
        let seen_a = read(&mut a);
        let seen_b = read(&mut b);
        assert_eq!(seen_a, seen_b, "both read the same version");

        let edit = |old: &str, new: &str| EditParams {
            cwd: project(),
            path: NOTE.to_string(),
            old_text: old.to_string(),
            new_text: new.to_string(),
            expected_digest: None,
        };
        a.edit_memory(edit("quartz first", "quartz edited-by-a"))
            .unwrap();
        // B read the version before A's edit, and goes through anyway: its
        // text is somewhere else in the note.
        let out = b
            .edit_memory(edit("velvet first", "velvet edited-by-b"))
            .unwrap();
        assert_eq!(out.action, "updated");
        let stored =
            String::from_utf8(rig.local_bytes("memory/shared-runbook.md").unwrap()).unwrap();
        assert!(stored.contains("quartz edited-by-a"), "{stored}");
        assert!(stored.contains("velvet edited-by-b"), "{stored}");
        assert_eq!(out.digest, Some(digest_of(stored.as_bytes()).to_string()));

        // The same sentence from both: A lands, B's text is gone.
        a.edit_memory(edit("lagoon first", "lagoon from-a"))
            .unwrap();
        let err = b
            .edit_memory(edit("lagoon first", "lagoon from-b"))
            .unwrap_err();
        assert!(matches!(err, Error::EditTextNotFound { .. }), "got {err:?}");
        let stored =
            String::from_utf8(rig.local_bytes("memory/shared-runbook.md").unwrap()).unwrap();
        assert!(
            stored.contains("lagoon from-a") && !stored.contains("lagoon from-b"),
            "{stored}"
        );

        // A re-read and a retry against what is there now succeed.
        read(&mut b);
        b.edit_memory(edit("lagoon from-a", "lagoon then-b"))
            .unwrap();
        let stored =
            String::from_utf8(rig.local_bytes("memory/shared-runbook.md").unwrap()).unwrap();
        assert!(stored.contains("lagoon then-b"), "{stored}");
        assert!(stored.contains("quartz edited-by-a") && stored.contains("velvet edited-by-b"));

        // Every version along the way is in history.
        let history = rig.store().history(SLUG).unwrap();
        let versions: Vec<String> = history
            .iter()
            .filter_map(|kept| {
                rig.store()
                    .read_version(SLUG, kept.version.pack, "memory/shared-runbook.md")
                    .unwrap()
                    .map(|bytes| String::from_utf8(bytes).unwrap())
            })
            .collect();
        assert_eq!(versions.len(), 3, "the newest three: {versions:?}");
        assert!(
            versions.iter().all(|v| v.contains("quartz edited-by-a")),
            "{versions:?}"
        );
        assert!(
            versions[0].contains("lagoon from-a") && versions[0].contains("velvet edited-by-b"),
            "{versions:?}"
        );
        assert!(
            versions[1].contains("lagoon first") && versions[1].contains("velvet edited-by-b"),
            "{versions:?}"
        );
    });
}
