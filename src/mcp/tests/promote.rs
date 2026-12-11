//! The promote confirmation hook, on both arms.

use super::*;

#[test]
fn promote_to_document_returns_source_and_draft_untouched_source() {
    with_rig(|rig| {
        let before = rig
            .state
            .read_memory(ReadPathParams {
                cwd: project(),
                path: "memory/gotchas".to_string(),
            })
            .unwrap()
            .content;
        let out = rig
            .state
            .promote(PromoteParams {
                cwd: project(),
                source_path: "memory/gotchas".to_string(),
                target: PromoteTarget::Document,
                new_path: "document/processor-gotchas".to_string(),
                description: None,
            })
            .unwrap();
        assert_eq!(out.target, "document");
        assert_eq!(out.source_uri, "argosy://acme-billing/memory/gotchas");
        assert_eq!(out.source_content, before, "source content reported as-is");
        assert!(
            out.indexed,
            "promotion reconciles the index: {:?}",
            out.index_error
        );
        assert_eq!(
            out.new_uri,
            "argosy://acme-billing/document/processor-gotchas"
        );
        let promoted = rig
            .state
            .read_resource("argosy://acme-billing/document/processor-gotchas")
            .unwrap();
        assert_eq!(promoted.text, out.drafted);
        assert!(
            rig.local_bytes("memory/gotchas.md").is_some(),
            "the source is never moved or deleted"
        );
        assert_eq!(
            rig.local_bytes("document/processor-gotchas.md"),
            Some(out.drafted.into_bytes()),
            "what the report shows is what was written"
        );
    });
}

#[test]
fn promote_to_styleguide_requires_a_description() {
    with_rig(|rig| {
        let err = rig
            .state
            .promote(PromoteParams {
                cwd: project(),
                source_path: "memory/gotchas".to_string(),
                target: PromoteTarget::StyleguideRule,
                new_path: "styleguide/general/processor-gotchas".to_string(),
                description: None,
            })
            .unwrap_err();
        assert!(
            matches!(err, Error::NamespaceContractViolation { .. }),
            "got {err:?}"
        );
        assert!(
            rig.local_bytes("styleguide/general/processor-gotchas.md")
                .is_none()
        );

        let out = rig
            .state
            .promote(PromoteParams {
                cwd: project(),
                source_path: "memory/gotchas".to_string(),
                target: PromoteTarget::StyleguideRule,
                new_path: "styleguide/general/processor-gotchas".to_string(),
                description: Some("Retry accounting uses the original timestamp.".to_string()),
            })
            .unwrap();
        assert_eq!(out.target, "styleguide");
        assert!(out.drafted.contains("type: Styleguide Rule"));
        assert!(out.drafted.contains("original timestamp"));
        assert!(out.indexed, "{:?}", out.index_error);
    });
}
