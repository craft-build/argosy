//! The multi-project session cache, and a session opened through the real
//! discovery path.

use super::*;
use crate::store::Project;

/// A state whose factory opens one store-held project per call and counts
/// the opens.
fn counting(store: &Store) -> (McpState<MockEmbedder>, Arc<AtomicUsize>) {
    let opens = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&opens);
    let store = store.clone();
    let state = McpState::new(Arc::new(move |_root| {
        seen.fetch_add(1, Ordering::SeqCst);
        let mut engine =
            ProjectEngine::open(&store, SLUG, MockEmbedder::new(), EngineSettings::default())?;
        engine.ensure_indexed(|_| {})?;
        ProjectSession::new(engine)
    }));
    (state, opens)
}

/// A store holding the fixture as a project's local bundle, and the
/// directory it must outlive.
fn fixture_store() -> (Store, TempDir) {
    let local = fixture_copy("valid-acme-billing");
    store_of(local.path())
}

/// The cache contract: one open per project root, reused across calls,
/// a new open per distinct root.
#[test]
fn sessions_open_once_per_root_and_are_reused_across_calls() {
    let (store, _scratch) = fixture_store();
    let (mut state, opens) = counting(&store);

    state
        .search(SearchParams {
            cwd: project(),
            query: "anything".to_string(),
            k: None,
            namespaces: None,
            argosy: None,
            tags: None,
            r#type: None,
            language: None,
            category: None,
        })
        .unwrap();
    state
        .list_skills(ListSkillsParams { cwd: project() })
        .unwrap();
    assert_eq!(
        opens.load(Ordering::SeqCst),
        1,
        "two calls on the same cwd share one open"
    );

    state
        .list_skills(ListSkillsParams {
            cwd: PathBuf::from("/elsewhere"),
        })
        .unwrap();
    assert_eq!(
        opens.load(Ordering::SeqCst),
        2,
        "a different cwd opens a new session"
    );
}

/// A cwd with no argosy is a tool-level error pointing at `argosy init` —
/// and it is never cached, so a later init is picked up by the very next
/// call: through the real discovery path, which also brings over a bundle an
/// older argosy left in the old layout.
#[test]
fn a_cwd_without_an_argosy_errors_and_is_not_cached() {
    let empty = tempfile::tempdir().unwrap();
    let state_tmp = tempfile::tempdir().unwrap();
    let empty_root = empty.path().to_path_buf();
    let state_root = state_tmp.path().join("argosy");
    let factory_root = state_root.clone();
    let opens = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&opens);
    let mut state = McpState::new(Arc::new(move |root| {
        seen.fetch_add(1, Ordering::SeqCst);
        let project = Project::open_at(&factory_root, root)?;
        let mut engine = ProjectEngine::open(
            project.store(),
            project.slug(),
            MockEmbedder::new(),
            EngineSettings::default(),
        )?;
        engine.ensure_indexed(|_| {})?;
        ProjectSession::new(engine)
    }));

    let err = state
        .list_skills(ListSkillsParams {
            cwd: empty_root.clone(),
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("argosy init"),
        "unexpected error: {err}"
    );

    // An older argosy initializes the bundle where it always did: the
    // project's slot under the state dir, never the project tree.
    let slot = crate::pull::project_argosy_dir_at(&state_root, &empty_root);
    drop(
        LocalArgosy::init(
            slot.join(crate::pull::LOCAL_ARGOSY_NAME),
            Some("fresh"),
            None,
        )
        .unwrap(),
    );
    assert!(
        !empty_root.join(".argosy").exists(),
        "the project tree stays argosy-free"
    );
    // The next call brings it over and serves it.
    let skills = state
        .list_skills(ListSkillsParams {
            cwd: empty_root.clone(),
        })
        .unwrap();
    assert!(skills.skills.is_empty());
    assert_eq!(opens.load(Ordering::SeqCst), 2, "the failed open retried");
    assert!(
        slot.join("default.pre-store/argosy.md").is_file(),
        "the old directory was renamed aside, not deleted"
    );
    assert!(!slot.join("default").exists());
    assert!(
        crate::StoredArgosy::open(
            &Store::at(&state_root).unwrap(),
            &crate::pull::project_slug(&empty_root)
        )
        .unwrap()
        .name()
        .unwrap()
            == "fresh"
    );
}

/// A session idle past the TTL is dropped and reopened on next use.
#[test]
fn an_idle_project_session_expires_and_reopens() {
    let (store, _scratch) = fixture_store();
    let (mut state, opens) = counting(&store);
    // A zero TTL makes every cached session immediately stale.
    state = state.with_session_limits(std::time::Duration::ZERO, 8);

    state
        .list_skills(ListSkillsParams { cwd: project() })
        .unwrap();
    state
        .search(SearchParams {
            cwd: project(),
            query: "anything".to_string(),
            k: None,
            namespaces: None,
            argosy: None,
            tags: None,
            r#type: None,
            language: None,
            category: None,
        })
        .unwrap();
    assert_eq!(
        opens.load(Ordering::SeqCst),
        2,
        "an expired session is reopened through the factory"
    );
}

/// The LRU cap drops the coldest root.
#[test]
fn the_project_session_cap_evicts_the_least_recently_used_root() {
    let (store, _scratch) = fixture_store();
    let (mut state, opens) = counting(&store);
    state = state.with_session_limits(std::time::Duration::from_secs(3600), 2);

    let first = PathBuf::from("/first");
    let second = PathBuf::from("/second");
    let third = PathBuf::from("/third");
    for cwd in [&first, &second, &first] {
        state
            .list_skills(ListSkillsParams { cwd: cwd.clone() })
            .unwrap();
    }
    // `second` is the coldest entry; opening `third` evicts it.
    state
        .list_skills(ListSkillsParams { cwd: third.clone() })
        .unwrap();
    assert_eq!(opens.load(Ordering::SeqCst), 3, "three opens, no reopens");

    state
        .list_skills(ListSkillsParams { cwd: first.clone() })
        .unwrap();
    assert_eq!(opens.load(Ordering::SeqCst), 3, "`first` stayed cached");
    state
        .list_skills(ListSkillsParams {
            cwd: second.clone(),
        })
        .unwrap();
    assert_eq!(opens.load(Ordering::SeqCst), 4, "`second` reopened");
}
