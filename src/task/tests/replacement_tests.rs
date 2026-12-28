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

/// Replace `old` with `new` as a supersede leaves the rows: the replacement
/// carries the row and its claim on, and the old row is retired naming it.
async fn replace_in_store(store: &Arc<dyn VectorStore>, old: &str, new: &str) {
    let (vector, mut row) = store.get("MyProj", old).await.unwrap().unwrap();
    store
        .upsert("MyProj", new, vector.clone(), row.clone())
        .await
        .unwrap();
    row.metadata["superseded_by"] = json!(new);
    row.metadata["valid_to"] = json!(chrono::Utc::now().timestamp() - 1);
    store.upsert("MyProj", old, vector, row).await.unwrap();
}

/// `ses_a` claims a task in `root`, the task is replaced along `chain`, and
/// `ses_b` claims another task there, which refreshes the session file.
async fn replaced_then_other_claim(
    store: &Arc<dyn VectorStore>,
    root: &std::path::Path,
    chain: &[&str],
) -> String {
    let folder = root.to_string_lossy().to_string();
    let old = create_task(store, "MyProj", "old", 2).await;
    for (id, session) in [(old.clone(), "ses_a"), (String::new(), "ses_b")] {
        let id = if id.is_empty() {
            let mut prev = old.clone();
            for next in chain {
                replace_in_store(store, &prev, next).await;
                prev = next.to_string();
            }
            create_task(store, "MyProj", "other", 2).await
        } else {
            id
        };
        let claimed = handle_task_claim(
            json!({
                "namespace": "MyProj", "id": id, "assignee": session,
                "session_id": session, "worktree": folder
            }),
            store.clone(),
        )
        .await;
        assert!(!claimed.contains("ERROR"), "{claimed}");
    }
    old
}

/// The refresh writes the replacement's id into the entry of the session
/// that holds it, so completing the replacement clears that entry.
#[tokio::test]
async fn a_session_file_entry_names_the_replacement_and_clears_with_it() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    replaced_then_other_claim(&store, root.path(), &["task-new"]).await;
    let file = stored_session(root.path());
    let entry = &file["sessions"]["ses_a"];
    assert_eq!(entry["task_id"], json!("task-new"), "{file}");
    assert_eq!(entry["task_ids"], json!(["task-new"]), "{file}");

    let done = handle_task_complete(
        json!({
            "namespace": "MyProj", "id": "task-new", "session_id": "ses_a",
            "memory": { "content": "the replacement is finished" }
        }),
        emb(),
        store.clone(),
        None,
        quiet_bus(),
    )
    .await;
    assert!(done.is_ok(), "{done:?}");
    let file = stored_session(root.path());
    assert!(file["sessions"]["ses_a"].is_null(), "{file}");
}

/// Complete `id` as `session` through the public handler.
async fn complete_as(store: &Arc<dyn VectorStore>, id: &str, session: &str) {
    let done = handle_task_complete(
        json!({
            "namespace": "MyProj", "id": id, "session_id": session,
            "memory": { "content": format!("{id} is finished") }
        }),
        emb(),
        store.clone(),
        None,
        quiet_bus(),
    )
    .await;
    assert!(done.is_ok(), "{done:?}");
}

/// A replacement completed before any refresh swapped its id: the file still
/// names the old id, and the completion clears it anyway.
#[tokio::test]
async fn completing_a_replacement_before_a_refresh_clears_the_old_id() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let old = create_task(&store, "MyProj", "old", 2).await;
    let claimed = handle_task_claim(
        json!({
            "namespace": "MyProj", "id": old, "assignee": "ses_a",
            "session_id": "ses_a", "worktree": root.path().to_string_lossy()
        }),
        store.clone(),
    )
    .await;
    assert!(!claimed.contains("ERROR"), "{claimed}");
    replace_in_store(&store, &old, "task-new").await;
    assert_eq!(stored_session(root.path())["task_id"], json!(old));

    complete_as(&store, "task-new", "ses_a").await;
    let file = stored_session(root.path());
    assert_ne!(file["task_id"], json!(old), "{file}");
    assert!(file["sessions"]["ses_a"].is_null(), "{file}");
}

/// `ses_a` claims a subtask and then its parent in `root`, so the parent is
/// its entry's first id, and the subtask is replaced by `task-new`; with
/// `refresh`, `ses_b`'s claim then refreshes the file. Returns the parent.
async fn parent_and_replaced_subtask(
    store: &Arc<dyn VectorStore>,
    root: &std::path::Path,
    refresh: bool,
) -> String {
    let folder = root.to_string_lossy().to_string();
    let claim = |id: String, session: &'static str| {
        let store = store.clone();
        let folder = folder.clone();
        async move {
            let reply = handle_task_claim(
                json!({
                    "namespace": "MyProj", "id": id, "assignee": session,
                    "session_id": session, "worktree": folder
                }),
                store,
            )
            .await;
            assert!(!reply.contains("ERROR"), "{reply}");
        }
    };
    let parent = create_task(store, "MyProj", "parent", 2).await;
    let reply = handle_task_create(
        json!({ "namespace": "MyProj", "title": "sub", "priority": 2, "parent_id": parent }),
        emb(),
        store.clone(),
    )
    .await;
    let sub = serde_json::from_str::<Value>(&reply).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    claim(sub.clone(), "ses_a").await;
    claim(parent.clone(), "ses_a").await;
    let ids = stored_session(root)["sessions"]["ses_a"]["task_ids"].clone();
    assert!(
        ids.as_array().is_some_and(|ids| ids.len() == 2),
        "the entry holds both tasks: {ids}"
    );
    let first = &stored_session(root)["sessions"]["ses_a"]["task_id"];
    assert_eq!(first, &json!(parent), "the parent is the entry's first id");
    replace_in_store(store, &sub, "task-new").await;
    if !refresh {
        return parent;
    }
    let other = create_task(store, "MyProj", "other", 2).await;
    claim(other, "ses_b").await;
    let ids = stored_session(root)["sessions"]["ses_a"]["task_ids"].clone();
    let mut ids: Vec<String> = serde_json::from_value(ids).unwrap();
    ids.sort();
    let mut want = vec![parent.clone(), "task-new".to_string()];
    want.sort();
    assert_eq!(ids, want, "every replaced id in the entry is swapped");
    parent
}

/// With a replaced id that is not the entry's first, a refresh swaps it and
/// completing the other task promotes the replacement.
#[tokio::test]
async fn completing_a_sibling_promotes_the_replacement() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let parent = parent_and_replaced_subtask(&store, root.path(), true).await;
    complete_as(&store, &parent, "ses_a").await;
    let file = stored_session(root.path());
    assert_eq!(
        file["sessions"]["ses_a"]["task_ids"],
        json!(["task-new"]),
        "{file}"
    );
    assert_eq!(
        file["sessions"]["ses_a"]["task_id"],
        json!("task-new"),
        "{file}"
    );
}

/// The other order: completing the replacement leaves only the parent.
#[tokio::test]
async fn completing_the_replacement_leaves_its_sibling() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let parent = parent_and_replaced_subtask(&store, root.path(), true).await;
    complete_as(&store, "task-new", "ses_a").await;
    let file = stored_session(root.path());
    assert_eq!(
        file["sessions"]["ses_a"]["task_ids"],
        json!([parent]),
        "{file}"
    );
}

/// A chain of replacements is followed to its live end: the session's
/// evidence survives another session's refresh, and its anonymous end
/// ends the claim on the last replacement.
#[tokio::test]
async fn a_long_replacement_chain_keeps_the_session_file_evidence() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let chain = ["task-r1", "task-r2", "task-r3", "task-r4", "task-r5"];
    replaced_then_other_claim(&store, root.path(), &chain).await;
    let file = stored_session(root.path());
    assert_eq!(
        file["sessions"]["ses_a"]["task_id"],
        json!("task-r5"),
        "{file}"
    );

    let end = json!({
        "namespace": "MyProj", "session_id": "ses_a",
        "folder": root.path().to_string_lossy(), "kind": "end"
    });
    let reply = crate::task::session_events::handle_session_event_at(
        crate::task::session_events::SessionEvent::from_json(&end),
        store.clone(),
        "anonymous",
        chrono::Utc::now().timestamp(),
    )
    .await;
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    let (_, last) = store.get("MyProj", "task-r5").await.unwrap().unwrap();
    assert!(
        claim::read_claim(&last.metadata["task"]).is_some_and(|c| c.ended.is_some()),
        "{reply} {}",
        last.metadata["task"]
    );
}

/// A supersede that lands between a claim's save and its refresh: the
/// refresh writes the replacement's id beside the replacement's block.
#[tokio::test]
async fn a_claim_refresh_after_a_supersede_names_the_replacement() {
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
    let (_, claimed) = store.get("MyProj", &old).await.unwrap().unwrap();
    replace_in_store(&store, &old, "task-new").await;

    refresh_active_session_file(
        &store,
        root.path(),
        "MyProj",
        &[],
        Some((&old, &claimed)),
        None,
    )
    .await;
    let file = stored_session(root.path());
    assert_eq!(file["task_id"], json!("task-new"), "{file}");
}

/// No refresh ran: the entry still names the retired subtask, and completing
/// the parent promotes its replacement.
#[tokio::test]
async fn completing_a_sibling_before_a_refresh_promotes_the_replacement() {
    let store = store_with_namespace("MyProj").await;
    let root = git_checkout();
    let parent = parent_and_replaced_subtask(&store, root.path(), false).await;
    complete_as(&store, &parent, "ses_a").await;
    let file = stored_session(root.path());
    assert_eq!(
        file["sessions"]["ses_a"]["task_ids"],
        json!(["task-new"]),
        "{file}"
    );
}
