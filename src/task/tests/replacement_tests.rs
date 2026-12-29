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
