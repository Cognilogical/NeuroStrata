use super::golden_rules_tests::{context_hit_ids, context_with_hit};
use super::*;

/// 140 retired and archived rows lie closer to the task than five eligible
/// ones, so the first round's scan window (ten times its twelve rows) holds
/// no row the block can show. A full window is not the end of the
/// namespace: the fetch widens and the block still gets its five rows.
#[test]
fn task_context_widens_past_a_window_of_retired_and_archived_rows() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime")
        .block_on(async {
            let ns = "FilteredNs";
            let store = temp_store().await;
            store.init(ns).await.expect("init probe");
            let lb = VectorStore::as_any(&*store)
                .downcast_ref::<LadybugStore>()
                .expect("a Ladybug store");
            let q = [0.9f32, 0.3, 0.2, 0.1];
            let row = |content: &str, metadata: Value| MemoryPayload {
                content: content.to_string(),
                user_id: "owner".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata,
            };
            // An ordinary write first records the store's embedding identity.
            for i in 0..5 {
                store
                    .upsert(
                        ns,
                        &format!("readable-{i}"),
                        vec![0.1f32, 0.9, 0.2, 0.1 + 0.01 * i as f32],
                        row(&format!("public background note number {i}"), json!({})),
                    )
                    .await
                    .expect("seed readable fact");
            }
            for (prefix, metadata) in [
                ("retired", json!({ "retired": true })),
                ("archived", json!({ "archived": true })),
            ] {
                lb.create_rows_for_test(ns, prefix, 70, &q, &row("old snippet", metadata))
                    .await
                    .expect("seed filtered rows");
            }
            let mut payload = row("plan the quarterly migration", json!({}));
            payload.memory_type = "task".to_string();

            let (ctx, _) = context_with_hit("readable-0", || {
                build_task_graph_context_public(&store, ns, "task-1", &q, &payload)
            })
            .await;
            let ids = context_hit_ids(&ctx);
            assert_eq!(ids.len(), 5, "the wider rounds fill the page: {ctx}");
            assert!(
                ids.iter().all(|id| id.starts_with("readable-")),
                "no retired or archived row reaches the block: {ids:?}"
            );
        });
}
