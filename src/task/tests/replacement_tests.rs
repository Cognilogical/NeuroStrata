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
            note.contains("names no task id")
                && note.contains("repair the stored row")
                && !note.contains("instead"),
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
        assert!(!note.starts_with("ERROR"), "{marker:?}: {note}");
        let (_, after) = store.get("MyProj", &id).await.unwrap().unwrap();
        let noted = after.metadata["task"]["history"]
            .as_array()
            .is_some_and(|h| h.iter().any(|e| e["note"] == json!("a note")));
        assert!(noted, "{marker:?}: {}", after.metadata["task"]);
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
/// only an active row as its target, and a row with any `superseded_by` the
/// store counts (a list or an object from a hand edit included) is not one,
/// even with no expiry. The same action on a live task applies.
#[tokio::test]
async fn a_transition_action_does_not_reach_a_replaced_task() {
    use crate::rdf::action::{
        apply_action, revert_action, ActionApplyOutcome, ActionError, ActionInvocation,
        ActionSecurityContext, RevertInvocation,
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
    let start = |id: String| async move {
        let invocation = ActionInvocation {
            namespace: "MyProj".to_string(),
            slug: "start-task".to_string(),
            security: ActionSecurityContext {
                session_id: None,
                authenticated_principal: "alice".to_string(),
                requested_principal: None,
            },
            params: std::collections::BTreeMap::from([("task_id".to_string(), json!(id))]),
        };
        apply_action(ladybug, &invocation, &*emb()).await
    };
    // alice owns each task, so only the replacement can stop the action.
    let owned_task = || async {
        let id = create_task(&store, "MyProj", "work", 2).await;
        let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
        row.user_id = "alice".to_string();
        (id, vector, row)
    };

    let (live, vector, row) = owned_task().await;
    store.upsert("MyProj", &live, vector, row).await.unwrap();
    let outcome = start(live.clone()).await;
    assert!(
        matches!(outcome, Ok(ActionApplyOutcome::Applied { .. })),
        "{outcome:?}"
    );

    // Replaced after the apply, by any marker the store reads: the undo is
    // refused too, forced or not, and the old row keeps its status and history.
    for marker in [
        json!("task-new"),
        json!(["task-new"]),
        json!({ "id": "task-new" }),
        json!(7),
    ] {
        let (id, vector, row) = owned_task().await;
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        let outcome = start(id.clone()).await;
        let Ok(ActionApplyOutcome::Applied { receipt_id, .. }) = outcome else {
            panic!("{marker}: {outcome:?}");
        };
        let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
        row.metadata["superseded_by"] = marker.clone();
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        let (_, before) = store.get("MyProj", &id).await.unwrap().unwrap();
        for force in [false, true] {
            let reverted = revert_action(
                ladybug,
                &RevertInvocation {
                    namespace: "MyProj".to_string(),
                    receipt_id: receipt_id.clone(),
                    security: ActionSecurityContext {
                        session_id: None,
                        authenticated_principal: "admin".to_string(),
                        requested_principal: None,
                    },
                    force,
                },
                &*emb(),
            )
            .await;
            assert!(
                matches!(&reverted, Err(ActionError::ConflictWithNewerVersion { superseded_by, .. })
                    if *superseded_by == format!("task:{id}:inactive")),
                "{marker}, force {force}: {reverted:?}"
            );
            let (_, after) = store.get("MyProj", &id).await.unwrap().unwrap();
            assert_eq!(
                after.metadata["task"], before.metadata["task"],
                "{marker}, force {force}"
            );
        }
    }

    for marker in [
        json!("task-new"),
        json!(["task-new"]),
        json!({ "id": "task-new" }),
        json!(7),
    ] {
        let (id, vector, mut row) = owned_task().await;
        row.metadata["superseded_by"] = marker.clone();
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        let outcome = start(id.clone()).await;
        let refused = matches!(&outcome, Ok(ActionApplyOutcome::Rejected { failures })
            if failures.iter().any(|f| f.code == "target_not_found"));
        assert!(refused, "{marker}: {outcome:?}");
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
        .upsert("MyProj", "aaa-replaced", vector.clone(), row.clone())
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

    // An expiry alone is no replacement: an expired row that sorts first
    // still takes the count, as before.
    let mut expired = row;
    expired
        .metadata
        .as_object_mut()
        .unwrap()
        .remove("superseded_by");
    expired.metadata["valid_to"] = json!(chrono::Utc::now().timestamp() - 60);
    store
        .upsert("MyProj", "aab-expired", vector, expired)
        .await
        .unwrap();
    record_graph_query_with_root(
        &store,
        "MyProj",
        "neurostrata_search_memory",
        "a lookup",
        Some(&root_path),
    )
    .await;
    let (_, row) = store.get("MyProj", "aab-expired").await.unwrap().unwrap();
    let count = row.metadata["task"]["graph_queries_count"].as_i64();
    assert_eq!(count, after);
}

/// The daemon-start pass that opens parked follow-ups passes over a
/// replaced one: it stays as it was, and the pass does not list it. An
/// expired one with no replacement is opened, as before.
#[tokio::test]
async fn a_replaced_staged_follow_up_is_not_activated() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let parked = |content: &'static str| {
        let mut task_meta = Map::new();
        task_meta.insert("spawned_from".to_string(), json!(parent));
        task_meta.insert("follow_up_staged".to_string(), json!(true));
        task_meta.insert("status".to_string(), json!("done"));
        let store = store.clone();
        async move {
            let (id, _) = store_new_task(TaskWrite {
                store: &store,
                emb: &emb(),
                namespace: "MyProj",
                content,
                user_id: "unknown",
                agent_name: None,
                task_meta,
                top_level: Map::new(),
                surface: "test_follow_up",
            })
            .await
            .expect("a parked child");
            id
        }
    };
    let child = parked("parked child").await;
    let (vector, mut row) = store.get("MyProj", &child).await.unwrap().unwrap();
    row.metadata["superseded_by"] = json!("task-new");
    store.upsert("MyProj", &child, vector, row).await.unwrap();
    let expired = parked("expired child").await;
    let (vector, mut row) = store.get("MyProj", &expired).await.unwrap().unwrap();
    row.metadata["valid_to"] = json!(chrono::Utc::now().timestamp() - 60);
    store.upsert("MyProj", &expired, vector, row).await.unwrap();
    let (pvector, mut prow) = store.get("MyProj", &parent).await.unwrap().unwrap();
    prow.metadata["task"]["status"] = json!("done");
    store
        .upsert("MyProj", &parent, pvector, prow)
        .await
        .unwrap();

    let pass = activate_legacy_staged_follow_ups(&store).await;
    assert!(!pass.activated.contains(&child), "{:?}", pass.activated);
    assert!(pass.activated.contains(&expired), "{:?}", pass.activated);
    let (_, after) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert!(follow_up_is_staged(&after));
    assert_eq!(after.metadata["task"]["status"], json!("done"));
}

/// A row with an explicit retirement marker and no `superseded_by` is
/// history too: a graph lookup passes over it, so the live task gets the
/// count.
#[tokio::test]
async fn a_graph_lookup_is_not_counted_on_a_retired_task() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let root_path = root.path().to_string_lossy().into_owned();
    let live = create_task(&store, "MyProj", "live work", 2).await;
    claim(&store, &live).await;
    let (vector, row) = store.get("MyProj", &live).await.unwrap().unwrap();
    for (id, key, value) in [
        ("aaa-retired", "retired", json!(true)),
        ("aab-tombstoned", "lifecycle_state", json!("tombstoned")),
        ("aac-retired-text", "retired", json!("true")),
        ("aad-superseded", "lifecycle_state", json!("superseded")),
    ] {
        let mut marked = row.clone();
        marked.metadata[key] = value;
        store
            .upsert("MyProj", id, vector.clone(), marked)
            .await
            .unwrap();
    }
    assert!(live.as_str() > "aad-superseded", "{live}");
    let before = |r: &MemoryPayload| r.metadata["task"]["graph_queries_count"].as_i64();
    let live_before = before(&row);

    record_graph_query_with_root(
        &store,
        "MyProj",
        "neurostrata_search_memory",
        "a lookup",
        Some(&root_path),
    )
    .await;
    let (_, live_row) = store.get("MyProj", &live).await.unwrap().unwrap();
    assert_eq!(before(&live_row), Some(live_before.unwrap_or(0) + 1));
    for id in [
        "aaa-retired",
        "aab-tombstoned",
        "aac-retired-text",
        "aad-superseded",
    ] {
        let (_, marked) = store.get("MyProj", id).await.unwrap().unwrap();
        assert_eq!(before(&marked), live_before, "{id}");
    }
}

/// The daemon-start pass leaves a parked follow-up with an explicit
/// retirement marker staged, as it does a replaced one.
#[tokio::test]
async fn a_retired_staged_follow_up_is_not_activated() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let mut children = Vec::new();
    for (content, key, value) in [
        ("retired child", "retired", json!(true)),
        ("tombstoned child", "lifecycle_state", json!("tombstoned")),
        ("retired-text child", "retired", json!("true")),
        ("superseded child", "lifecycle_state", json!("superseded")),
    ] {
        let mut task_meta = Map::new();
        task_meta.insert("spawned_from".to_string(), json!(parent));
        task_meta.insert("follow_up_staged".to_string(), json!(true));
        task_meta.insert("status".to_string(), json!("done"));
        let (id, _) = store_new_task(TaskWrite {
            store: &store,
            emb: &emb(),
            namespace: "MyProj",
            content,
            user_id: "unknown",
            agent_name: None,
            task_meta,
            top_level: Map::new(),
            surface: "test_follow_up",
        })
        .await
        .expect("a parked child");
        let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
        row.metadata[key] = value;
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        children.push(id);
    }
    let (pvector, mut prow) = store.get("MyProj", &parent).await.unwrap().unwrap();
    prow.metadata["task"]["status"] = json!("done");
    store
        .upsert("MyProj", &parent, pvector, prow)
        .await
        .unwrap();

    let pass = activate_legacy_staged_follow_ups(&store).await;
    for id in &children {
        assert!(!pass.activated.contains(id), "{id}: {:?}", pass.activated);
        let (_, after) = store.get("MyProj", id).await.unwrap().unwrap();
        assert!(follow_up_is_staged(&after), "{id}");
    }
}

/// A write to a task replaced twice names the task that carries the work
/// now: for A -> B -> C, claim, update and complete on A point at C. A loop
/// in the chain falls back to naming the next link.
#[tokio::test]
async fn a_refusal_names_the_final_live_task_in_the_chain() {
    let store = store_with_namespace("MyProj").await;
    let past = chrono::Utc::now().timestamp() - 60;
    let retire = |id: String, next: String| {
        let store = store.clone();
        async move {
            let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
            row.metadata["valid_to"] = json!(past);
            row.metadata["superseded_by"] = json!(next);
            store.upsert("MyProj", &id, vector, row).await.unwrap();
        }
    };
    let a = create_task(&store, "MyProj", "first", 2).await;
    let b = create_task(&store, "MyProj", "second", 2).await;
    let c = create_task(&store, "MyProj", "third", 2).await;
    retire(a.clone(), b.clone()).await;
    retire(b.clone(), c.clone()).await;

    let update = handle_task_update(
        json!({ "namespace": "MyProj", "id": a, "note": "a note" }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(update.contains(&format!("Update {c} instead")), "{update}");
    let claim = handle_task_claim(
        json!({ "namespace": "MyProj", "id": a, "assignee": "x", "session_id": "ses_x" }),
        store.clone(),
    )
    .await;
    assert!(claim.contains(&format!("Claim {c} instead")), "{claim}");
    let complete = handle_task_complete(
        json!({ "namespace": "MyProj", "id": a, "session_id": "ses_x", "memory": { "content": "x" } }),
        emb(),
        store.clone(),
        None,
        quiet_bus(),
    )
    .await;
    let complete = format!("{complete:?}");
    assert!(
        complete.contains(&format!("Complete {c} instead")),
        "{complete}"
    );

    // A loop (C -> B) carries nothing: the next link is named.
    retire(c.clone(), b.clone()).await;
    let looped = handle_task_update(
        json!({ "namespace": "MyProj", "id": a, "note": "a note" }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(looped.contains(&format!("Update {b} instead")), "{looped}");

    // A live row that is not a task ends no chain: the next link is named.
    retire(c.clone(), "rule-live".to_string()).await;
    let (vector, mut rule) = store.get("MyProj", &c).await.unwrap().unwrap();
    rule.memory_type = "rule".to_string();
    rule.metadata = json!({});
    store
        .upsert("MyProj", "rule-live", vector, rule)
        .await
        .unwrap();
    let to_rule = handle_task_update(
        json!({ "namespace": "MyProj", "id": a, "note": "a note" }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(
        to_rule.contains(&format!("Update {b} instead")),
        "{to_rule}"
    );
}

/// A failed read in the replacement chain is said in the refusal: the next
/// link is named, and the reply says the rest of the chain could not be read.
#[tokio::test]
async fn a_failed_read_in_the_chain_is_said_in_the_refusal() {
    let inner = store_with_namespace("MyProj").await;
    let now = chrono::Utc::now().timestamp();
    let a = create_task(&inner, "MyProj", "first", 2).await;
    let b = create_task(&inner, "MyProj", "second", 2).await;
    let c = create_task(&inner, "MyProj", "third", 2).await;
    for (id, next) in [(&a, &b), (&b, &c)] {
        let (vector, mut row) = inner.get("MyProj", id).await.unwrap().unwrap();
        row.metadata["valid_to"] = json!(now - 60);
        row.metadata["superseded_by"] = json!(next);
        inner.upsert("MyProj", id, vector, row).await.unwrap();
    }
    let faulty: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_get_id: Some(c.clone()),
        ..FaultStore::new(inner.clone())
    });
    let (_, row_a) = inner.get("MyProj", &a).await.unwrap().unwrap();
    let refused =
        replacement::refuse_write_to_replaced(&faulty, "MyProj", &a, &row_a, now, "Update")
            .await
            .expect("a replaced row is refused");
    assert!(
        refused.contains(&format!("Update {b} instead")) && refused.contains("could not be read"),
        "{refused}"
    );
}
