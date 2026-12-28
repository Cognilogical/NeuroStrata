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

/// A session file entry naming a replaced task stays the session's evidence:
/// the replacement carries its claim on. Another session's claim in the same
/// folder refreshes the file, and the first session's anonymous end still
/// proves itself there and ends the claim on the replacement.
#[tokio::test]
async fn a_session_holding_a_replacement_keeps_its_session_file_evidence() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let folder = root.path().to_string_lossy().to_string();
    let claim = |id: String, session: &'static str| {
        let store = store.clone();
        let folder = folder.clone();
        async move {
            handle_task_claim(
                json!({
                    "namespace": "MyProj", "id": id, "assignee": session,
                    "session_id": session, "worktree": folder
                }),
                store,
            )
            .await
        }
    };
    let old = create_task(&store, "MyProj", "old", 2).await;
    claim(old.clone(), "ses_a").await;
    assert!(stored_session(root.path())["sessions"]["ses_a"].is_object());
    // A supersede leaves the claim on the replacement and retires the old row.
    let (vector, mut row) = store.get("MyProj", &old).await.unwrap().unwrap();
    store
        .upsert("MyProj", "task-new", vector.clone(), row.clone())
        .await
        .unwrap();
    row.metadata["superseded_by"] = json!("task-new");
    row.metadata["valid_to"] = json!(chrono::Utc::now().timestamp() - 1);
    store.upsert("MyProj", &old, vector, row).await.unwrap();

    let other = create_task(&store, "MyProj", "other", 2).await;
    let claimed = claim(other, "ses_b").await;
    assert!(!claimed.contains("ERROR"), "{claimed}");
    let file = stored_session(root.path());
    assert!(file["sessions"]["ses_a"].is_object(), "{file}");

    let end =
        json!({ "namespace": "MyProj", "session_id": "ses_a", "folder": folder, "kind": "end" });
    let reply = crate::task::session_events::handle_session_event_at(
        crate::task::session_events::SessionEvent::from_json(&end),
        store.clone(),
        "anonymous",
        chrono::Utc::now().timestamp(),
    )
    .await;
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    let (_, new) = store.get("MyProj", "task-new").await.unwrap().unwrap();
    assert!(
        claim::read_claim(&new.metadata["task"]).is_some_and(|c| c.ended.is_some()),
        "the replacement's claim is ended: {reply} {}",
        new.metadata["task"]
    );
}
