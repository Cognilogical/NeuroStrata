//! Folder authorization and refresh during the handover sweep.

use super::*;

/// A claim stored with an empty worktree string recorded no folder: the
/// handover moves it into the starting folder's session file, exactly as
/// a claim that stored none. `seed("")` now seeds `None`, so the
/// stored-empty shape needs its own fixture.
#[tokio::test]
async fn a_stored_empty_worktree_is_classified_as_no_folder() {
    let f = fixture().await;
    seed_stored_worktree(&f.store, "t-empty", ("ses-a", None), Some(""), NOW).await;
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let moved = claim_of(&f.store, "t-empty").await;
    assert_eq!(moved.holder.session_id, "ses-c", "{reply}");
    // The stored empty string is preserved as stored, not normalized by
    // the handover: the classification, not the stored shape (#746 F0537).
    assert_eq!(
        moved.worktree.as_deref(),
        Some(""),
        "a stored empty worktree stays as stored"
    );
    let ids = sorted_unique(session_file_ids(f.repo.path(), "ses-c"));
    assert_eq!(ids, vec!["t-empty".to_string()], "exact handover cell");
}

/// The handover sweep is claim-wide: claims recorded in several folders
/// outside the configured set all move. Each folder's session file is
/// refreshed only when the folder is authorized for the namespace (#680):
/// the authorized one is updated, the unconfigured ones are left untouched
/// (#746 Hawk F2, positive control included).
#[tokio::test]
async fn a_handover_moves_claims_from_recorded_folders_but_refreshes_only_authorized_files() {
    let f = fixture().await;
    let mut dirs = Vec::new();
    // Three recorded folders; only the first is authorized.
    for i in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        if i == 0 {
            crate::root_marker::write_new_marker(
                dir.path(),
                &crate::root_marker::RootConfig::new(NS),
            )
            .expect("write the root marker");
        }
        let folder = dir.path().to_string_lossy().into_owned();
        let ns_dir = dir.path().join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        std::fs::write(
            ns_dir.join("active_session.json"),
            json!({
                "namespace": NS,
                "sessions": { "ses-a": { "task_id": format!("t-out-{i}"), "task_ids": [format!("t-out-{i}")], "updated_at": 1 } }
            })
            .to_string(),
        )
        .unwrap();
        seed(
            &f.store,
            &format!("t-out-{i}"),
            ("ses-a", None),
            &folder,
            NOW,
        )
        .await;
        dirs.push(dir);
    }
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    for i in 0..3 {
        assert_eq!(
            claim_of(&f.store, &format!("t-out-{i}"))
                .await
                .holder
                .session_id,
            "ses-c",
            "claim {i} moves whatever folder it recorded: {reply}"
        );
    }
    assert!(
        session_entry(dirs[0].path(), "ses-a").is_none(),
        "an authorized folder's session file is refreshed"
    );
    for (i, dir) in dirs.iter().enumerate().skip(1) {
        assert!(
            session_entry(dir.path(), "ses-a").is_some(),
            "unconfigured folder {i}'s session file is not refreshed"
        );
    }
}

/// A folder recorded by a claim but proven by neither a root marker nor
/// the namespace's registry is not refreshed: the sweep folder is not the
/// caller's explicit root, so it gets no explicit-root allowance (#746
/// P3-5 / F0086).
#[cfg(test)]
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_sweep_folder_without_marker_or_registry_is_not_refreshed() {
    let guard = crate::daemon::project_root_env_test_lock();
    let dir = std::env::temp_dir().join(format!(
        "ns-lifecycle-unregistered-{}",
        uuid::Uuid::new_v4()
    ));
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
    );
    const NS2: &str = "UnregisteredNs";
    store.init("global").await.unwrap();
    store.init(NS2).await.unwrap();
    let caller_repo = git_repo();
    let recorded = tempfile::tempdir().unwrap();
    let recorded_folder = recorded.path().to_string_lossy().into_owned();
    let ns_dir = recorded.path().join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({
            "namespace": NS2,
            "sessions": { "ses-a": { "task_id": "t-1", "task_ids": ["t-1"], "updated_at": 1 } }
        })
        .to_string(),
    )
    .unwrap();
    let at = utc(NOW);
    let mut task = Map::new();
    task.insert("status".into(), json!("in_progress"));
    task.insert("updated_at".into(), json!(at));
    let c = claim::Claim {
        holder: Holder {
            session_id: "ses-a".into(),
            agent_id: None,
        },
        worktree: Some(recorded_folder),
        branch: None,
        claimed_at: Some(at.clone()),
        last_claimed_at: None,
        earlier_claims: vec![],
        seen_at: Some(at),
        ended: None,
        revived_at: None,
        end_event_ids: vec![],
        history: vec![],
        legacy: false,
        corrupt_downgraded: false,
    };
    claim::write_claim(&mut task, &c, Some("agent"));
    let vector = StubEmbedder.embed("t-1").await.unwrap();
    store
        .upsert(
            NS2,
            "t-1",
            vector,
            MemoryPayload {
                content: "title of t-1".into(),
                user_id: "tester".into(),
                memory_type: "task".into(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "task": Value::Object(task) }),
            },
        )
        .await
        .unwrap();
    let caller = caller_repo.path().to_string_lossy().into_owned();
    let send2 = |body: Value, now: i64| {
        handle_session_event_at(SessionEvent::from_json(&body), store.clone(), "admin", now)
    };
    let end = send2(
        json!({"namespace": NS2, "session_id": "ses-a", "folder": caller, "kind": "end"}),
        NOW,
    )
    .await;
    assert_eq!(end["ok"], json!(true), "{end}");
    let start = json!({
        "namespace": NS2, "session_id": "ses-c", "folder": caller,
        "kind": "start", "replaces": "ses-a", "reason": "clear"
    });
    let reply = send2(start, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    // The claim moves (the move follows the claim's own folder) ...
    let (_, payload) = store.get(NS2, "t-1").await.unwrap().expect("task row");
    let moved = claim::read_claim(&payload.metadata["task"]).expect("claim");
    assert_eq!(moved.holder.session_id, "ses-c");
    // ... but the folder with no marker and no registry root is not
    // refreshed, so its file still names the predecessor.
    assert!(
        session_entry(recorded.path(), "ses-a").is_some(),
        "no marker and no registry root: the session file must not be refreshed"
    );
    drop(guard);
}

#[tokio::test]
async fn a_clear_drops_the_old_sessions_entry_from_another_worktrees_file() {
    let f = fixture().await;
    let other = authorized_folder_with_session("ses-a", &["t-sub"]);
    let elsewhere = other.path().to_string_lossy().into_owned();
    seed(
        &f.store,
        "t-sub",
        ("ses-a", Some("agent-1")),
        &elsewhere,
        NOW,
    )
    .await;
    assert_eq!(
        session_file_ids(other.path(), "ses-a"),
        vec!["t-sub", "t-sub"]
    );
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-c", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(claim_of(&f.store, "t-sub").await.holder.session_id, "ses-c");
    // The other worktree's file no longer maps the old session to the
    // moved claim, and gains no entry for the new session.
    assert!(session_file_ids(other.path(), "ses-a").is_empty());
    assert!(session_file_ids(other.path(), "ses-c").is_empty());
}

/// #680: handover sweep must not write session files in foreign-namespace
/// folders, while legitimate same-namespace cross-worktree refresh still works.
#[cfg(test)]
#[tokio::test]
async fn handover_sweep_skips_foreign_namespace_session_file_but_refreshes_legit() {
    let f = fixture().await;
    let foreign = git_repo();
    let legit = git_repo();
    let foreign_root = foreign.path().to_string_lossy().into_owned();
    let legit_root = legit.path().to_string_lossy().into_owned();

    // Foreign folder: active session/config names a different namespace.
    let foreign_ns_dir = foreign.path().join(".NeuroStrata");
    std::fs::create_dir_all(&foreign_ns_dir).unwrap();
    let foreign_session = foreign_ns_dir.join("active_session.json");
    let foreign_bytes =
        br#"{"namespace":"OtherNS","session_id":"ses-a","task_id":"t-foreign"}"#.to_vec();
    std::fs::write(&foreign_session, &foreign_bytes).unwrap();
    std::fs::write(
        foreign_ns_dir.join("config.json"),
        br#"{"version":1,"namespace":"OtherNS"}"#,
    )
    .unwrap();

    // Legit folder: same namespace marker/session file so sweep is authorized.
    let legit_ns_dir = legit.path().join(".NeuroStrata");
    std::fs::create_dir_all(&legit_ns_dir).unwrap();
    let legit_session = legit_ns_dir.join("active_session.json");
    let legit_bytes =
        br#"{"namespace":"LifecycleNs","session_id":"ses-a","task_id":"t-legit"}"#.to_vec();
    std::fs::write(&legit_session, &legit_bytes).unwrap();
    std::fs::write(
        legit_ns_dir.join("config.json"),
        br#"{"version":1,"namespace":"LifecycleNs"}"#,
    )
    .unwrap();

    // Both tasks are in-progress claims held by ses-a in different worktrees.
    // The end closes them and the replacing start moves both; the sweep must
    // skip the foreign folder's file and refresh the legit one.
    seed(&f.store, "t-foreign", ("ses-a", None), &foreign_root, NOW).await;
    seed(&f.store, "t-legit", ("ses-a", None), &legit_root, NOW).await;

    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-b", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");

    // The production sweep moved both claims, whatever folder each
    // recorded.
    for id in ["t-foreign", "t-legit"] {
        assert_eq!(
            claim_of(&f.store, id).await.holder.session_id,
            "ses-b",
            "{id} must move"
        );
    }
    // It wrote neither folder's file blindly: the foreign-namespace one is
    // byte-unchanged, the legit same-namespace one is refreshed.
    assert_eq!(
        std::fs::read(&foreign_session).unwrap(),
        foreign_bytes,
        "foreign namespace session file must be byte-unchanged"
    );
    assert_ne!(
        std::fs::read(&legit_session).unwrap(),
        legit_bytes,
        "legit cross-worktree session file should be refreshed"
    );
}

/// F0479: handover sweep refuses/confines a stored folder outside the namespace.
#[cfg(test)]
#[tokio::test]
async fn handover_sweep_refuses_stored_folder_outside_namespace() {
    let f = fixture().await;
    let outside = std::env::temp_dir().join(format!("ns-outside-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(outside.join(".NeuroStrata")).unwrap();
    let outside_session = outside.join(".NeuroStrata").join("active_session.json");
    let outside_bytes =
        br#"{"namespace":"LifecycleNs","session_id":"ses-a","task_id":"t-out"}"#.to_vec();
    std::fs::write(&outside_session, &outside_bytes).unwrap();
    // No namespace marker/root proof - outside namespace.

    let outside_root = outside.to_string_lossy().into_owned();
    seed(&f.store, "t-out", ("ses-a", None), &outside_root, NOW).await;
    send(&f, "admin", event("end", "ses-a", &f.root()), NOW).await;
    let mut ev = event("start", "ses-b", &f.root());
    ev["replaces"] = json!("ses-a");
    ev["reason"] = json!("clear");
    let reply = send(&f, "admin", ev, NOW + 5).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(claim_of(&f.store, "t-out").await.holder.session_id, "ses-b");
    // Stored folder outside namespace: session file must not be refreshed.
    assert_eq!(std::fs::read(&outside_session).unwrap(), outside_bytes);
    let _ = std::fs::remove_dir_all(&outside);
}
