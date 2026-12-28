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
