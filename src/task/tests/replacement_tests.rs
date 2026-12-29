//! Tests of writes to a replaced task: claims, updates and completions are refused.

use super::*;

/// A retired row whose `superseded_by` is set but is no task id is still
/// replaced, as the store reads it: claims, updates and completions are
/// refused. An expired row with no marker, a null or a blank one is not
/// replaced and keeps its usual handling.
#[tokio::test]
async fn writes_to_a_row_with_an_unreadable_replacement_are_refused() {
    let store = store_with_namespace("MyProj").await;
    let past = chrono::Utc::now().timestamp() - 60;
    for marker in [json!(["task-new"]), json!({ "id": "task-new" }), json!(7)] {
        let id = create_task(&store, "MyProj", "old", 2).await;
        let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
        row.metadata["valid_to"] = json!(past);
        row.metadata["superseded_by"] = marker.clone();
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        let note = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "a note" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            note.contains("names no task id") && !note.contains("instead"),
            "{marker}: {note}"
        );
        let claim = handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "a", "session_id": "ses_a" }),
            store.clone(),
        )
        .await;
        assert!(
            claim.contains("names no task id") && !claim.contains("instead"),
            "{marker}: {claim}"
        );
        let complete = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "session_id": "ses_a", "memory": { "content": "x" } }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await;
        let complete = format!("{complete:?}");
        assert!(
            complete.contains("names no task id") && !complete.contains("instead"),
            "{marker}: {complete}"
        );
    }
    for marker in [None, Some(Value::Null), Some(json!("  "))] {
        let id = create_task(&store, "MyProj", "expired", 2).await;
        let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
        row.metadata["valid_to"] = json!(past);
        if let Some(marker) = &marker {
            row.metadata["superseded_by"] = marker.clone();
        }
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        let note = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "a note" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!note.contains("replaced"), "{marker:?}: {note}");
    }
}

/// A session file naming a task replaced by its marker alone (no expiry)
/// does not keep it: the refresh writes the replacement its session holds.
#[tokio::test]
async fn a_session_file_refresh_drops_a_task_replaced_by_marker_alone() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let old = create_task(&store, "MyProj", "old", 2).await;
    handle_task_claim(
        json!({
            "namespace": "MyProj", "id": old, "assignee": "ses_a",
            "session_id": "ses_a", "worktree": root.path().to_string_lossy()
        }),
        store.clone(),
    )
    .await;
    assert_eq!(stored_session(root.path())["task_id"], json!(old));
    // The replacement carries the claim, as a supersede leaves it.
    let (vector, mut row) = store.get("MyProj", &old).await.unwrap().unwrap();
    store
        .upsert("MyProj", "task-new", vector.clone(), row.clone())
        .await
        .unwrap();
    row.metadata["superseded_by"] = json!("task-new");
    store.upsert("MyProj", &old, vector, row).await.unwrap();

    refresh_active_session_file(&store, root.path(), "MyProj", &[], None, Some("task-new")).await;
    let file = stored_session(root.path());
    assert_eq!(file["task_id"], json!("task-new"), "{file}");
}

/// Completing a superseded rule is refused as main refuses any non-task
/// row, not sent on to the rule that replaced it.
#[tokio::test]
async fn completing_a_superseded_rule_is_not_sent_to_its_replacement() {
    let store = store_with_namespace("MyProj").await;
    let payload = |content: &str, metadata: Value| MemoryPayload {
        content: content.to_string(),
        user_id: "kenton".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    let vector = StubEmbedder.embed("a rule").await.unwrap();
    store
        .upsert(
            "MyProj",
            "myproj-r2",
            vector.clone(),
            payload("new rule", json!({})),
        )
        .await
        .unwrap();
    let past = chrono::Utc::now().timestamp() - 60;
    store
        .upsert(
            "MyProj",
            "myproj-r1",
            vector,
            payload(
                "old rule",
                json!({ "superseded_by": "myproj-r2", "valid_to": past }),
            ),
        )
        .await
        .unwrap();
    let err = handle_task_complete(
        json!({
            "namespace": "MyProj", "id": "myproj-r1", "session_id": "ses_a",
            "resolution": "wont_do", "reason": "not needed"
        }),
        emb(),
        store.clone(),
        None,
        quiet_bus(),
    )
    .await
    .expect_err("a rule is not completed");
    // Main's refusal for a row that carries no task object.
    assert!(err.contains("has no readable task row"), "{err}");
    assert!(
        !err.contains("myproj-r2") && !err.contains("replaced"),
        "{err}"
    );
}

/// A task replaced after the completion's early read is refused by the
/// check under the claim lock: the refusal names the replacement, the old
/// row is unchanged and nothing is extracted.
#[test]
fn a_task_replaced_after_the_early_read_is_not_completed() {
    // The serial guard is taken outside the runtime, so no lock is held
    // across an await.
    let _serial = complete_precheck_hook_lock();
    let _clear = CompletePrecheckTestHookGuard;
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(replaced_after_the_early_read());
}

async fn replaced_after_the_early_read() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    claim(&store, &id).await;

    let (hit_tx, hit_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let target = id.clone();
    set_complete_precheck_test_hook(Some(Box::new(move |ns, task_id| {
        // Another test's completion passes through untouched.
        if ns != "MyProj" || task_id != target {
            return;
        }
        let _ = hit_tx.send(());
        let rx = release_rx.lock().expect("release rx lock");
        let _ = rx.recv_timeout(std::time::Duration::from_secs(30));
    })));

    let store_c = store.clone();
    let id_c = id.clone();
    let complete = tokio::spawn(async move {
        handle_task_complete(
            json!({
                "namespace": "MyProj", "id": id_c, "reason": "done", "session_id": "ses_a",
                "memory": { "content": "a fact the completion would extract", "memory_type": "fact" }
            }),
            emb(),
            store_c,
            None,
            quiet_bus(),
        )
        .await
    });
    hit_rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("precheck hook fired");
    // A supersede lands between the early read and the lock.
    let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
    store
        .upsert("MyProj", "task-new", vector.clone(), row.clone())
        .await
        .unwrap();
    row.metadata["superseded_by"] = json!("task-new");
    row.metadata["valid_to"] = json!(chrono::Utc::now().timestamp());
    store.upsert("MyProj", &id, vector, row).await.unwrap();
    let (_, before) = store.get("MyProj", &id).await.unwrap().unwrap();
    let _ = release_tx.send(());

    let err = complete
        .await
        .expect("complete join")
        .expect_err("a replaced task is not completed");
    assert!(err.contains("task-new"), "{err}");
    let (_, after) = store.get("MyProj", &id).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
    let extracted = store
        .list("MyProj", None, None)
        .await
        .unwrap()
        .into_iter()
        .any(|r| {
            r.payload
                .content
                .contains("a fact the completion would extract")
        });
    assert!(!extracted, "nothing is extracted");
}

/// A `TransitionTask` action cannot reach a replaced task: the action reads
/// only an active row as its target, so the step is refused before the
/// transition is staged, and the old row keeps its status.
#[tokio::test]
async fn a_transition_action_does_not_reach_a_replaced_task() {
    use crate::rdf::action::{
        apply_action, ActionApplyOutcome, ActionInvocation, ActionSecurityContext,
    };
    let store = store_with_namespace("MyProj").await;
    let ladybug = VectorStore::as_any(&*store)
        .downcast_ref::<LadybugStore>()
        .expect("a ladybug store");
    store
        .upsert(
            "MyProj",
            "act-start",
            vec![0.1; 4],
            MemoryPayload {
                content: "Action: start-task".to_string(),
                user_id: "alice".to_string(),
                memory_type: "action_type".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "action_type": {
                    "slug": "start-task",
                    "title": "Start task",
                    "description": "Moves a task to in_progress",
                    "required_role": "editor",
                    "parameters": { "task_id": {
                        "param_type": "memory_id", "required": true, "target_memory_type": "task"
                    } },
                    "submission_criteria": [],
                    "effects": [{
                        "op": "transition_task", "target_param": "task_id",
                        "new_status": "in_progress", "note_template": "Started"
                    }]
                } }),
            },
        )
        .await
        .unwrap();
    let past = chrono::Utc::now().timestamp() - 60;
    for (marker, expires) in [(json!("task-new"), false), (json!(["task-new"]), true)] {
        let id = create_task(&store, "MyProj", "old", 2).await;
        let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
        row.metadata["superseded_by"] = marker.clone();
        if expires {
            row.metadata["valid_to"] = json!(past);
        }
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        let outcome = apply_action(
            ladybug,
            &ActionInvocation {
                namespace: "MyProj".to_string(),
                slug: "start-task".to_string(),
                security: ActionSecurityContext {
                    session_id: None,
                    authenticated_principal: "alice".to_string(),
                    requested_principal: None,
                },
                params: std::collections::BTreeMap::from([("task_id".to_string(), json!(id))]),
            },
            &*emb(),
        )
        .await;
        assert!(
            !matches!(outcome, Ok(ActionApplyOutcome::Applied { .. })),
            "{marker}: {outcome:?}"
        );
        let (_, after) = store.get("MyProj", &id).await.unwrap().unwrap();
        assert_eq!(after.metadata["task"]["status"], json!("open"), "{marker}");
    }
}

/// A graph lookup with no task named counts on the lowest-id task in
/// progress. A replaced row can still read `in_progress`; it is history and
/// is passed over, so the live task gets the count and the old row none.
#[tokio::test]
async fn a_graph_lookup_is_not_counted_on_a_replaced_task() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let live = create_task(&store, "MyProj", "live work", 2).await;
    claim(&store, &live).await;
    // The replaced row sorts first and still reads in_progress.
    let (vector, mut row) = store.get("MyProj", &live).await.unwrap().unwrap();
    let before = row.metadata["task"]["graph_queries_count"].as_i64();
    row.metadata["superseded_by"] = json!(live);
    store
        .upsert("MyProj", "aaa-replaced", vector, row)
        .await
        .unwrap();
    assert!(live.as_str() > "aaa-replaced", "{live}");

    let root_path = root.path().to_string_lossy().into_owned();
    record_graph_query_with_root(
        &store,
        "MyProj",
        "neurostrata_search_memory",
        "a lookup",
        Some(&root_path),
    )
    .await;
    let after = Some(before.unwrap_or(0) + 1);
    for (id, counted) in [(live.as_str(), after), ("aaa-replaced", before)] {
        let (_, row) = store.get("MyProj", id).await.unwrap().unwrap();
        let count = row.metadata["task"]["graph_queries_count"].as_i64();
        assert_eq!(count, counted, "{id}");
    }
}

/// The daemon-start pass that opens parked follow-ups passes over a
/// replaced one: it stays as it was, and the pass does not list it.
#[tokio::test]
async fn a_replaced_staged_follow_up_is_not_activated() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let mut task_meta = Map::new();
    task_meta.insert("spawned_from".to_string(), json!(parent));
    task_meta.insert("follow_up_staged".to_string(), json!(true));
    task_meta.insert("status".to_string(), json!("done"));
    let (child, _) = store_new_task(TaskWrite {
        store: &store,
        emb: &emb(),
        namespace: "MyProj",
        content: "parked child",
        user_id: "unknown",
        agent_name: None,
        task_meta,
        top_level: Map::new(),
        surface: "test_follow_up",
    })
    .await
    .expect("a parked child");
    let (vector, mut row) = store.get("MyProj", &child).await.unwrap().unwrap();
    row.metadata["superseded_by"] = json!("task-new");
    store.upsert("MyProj", &child, vector, row).await.unwrap();
    let (pvector, mut prow) = store.get("MyProj", &parent).await.unwrap().unwrap();
    prow.metadata["task"]["status"] = json!("done");
    store
        .upsert("MyProj", &parent, pvector, prow)
        .await
        .unwrap();

    let pass = activate_legacy_staged_follow_ups(&store).await;
    assert!(!pass.activated.contains(&child), "{:?}", pass.activated);
    let (_, after) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert!(follow_up_is_staged(&after));
    assert_eq!(after.metadata["task"]["status"], json!("done"));
}
