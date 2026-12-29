//! Tests of a task block whose memory search failed: the block says so.

use super::*;

const SEARCH_FAILED: &str =
    "  - (Related memories could not be loaded: call neurostrata_search_memory)";

/// A store whose one fact matches a task titled "always use podman".
async fn store_with_fact() -> Arc<dyn VectorStore> {
    let store = store_with_namespace("MyProj").await;
    let vector = StubEmbedder.embed("always use podman").await.unwrap();
    store
        .upsert(
            "MyProj",
            "fact-podman",
            vector,
            MemoryPayload {
                content: "always use podman".to_string(),
                user_id: "kenton".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            },
        )
        .await
        .unwrap();
    store
}

/// A failed search is not an empty answer: the block names the tool that
/// finds the memories, and never says nothing matched. A search that worked
/// and found nothing still says so.
#[tokio::test]
async fn a_failed_memory_search_is_named_in_the_task_block() {
    let store = store_with_fact().await;
    let id = create_task(&store, "MyProj", "always use podman", 2).await;
    let (vector, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
    let (_, found) = build_task_graph_context(&store, "MyProj", &id, &vector, &payload).await;
    assert!(found.contains("`fact-podman`"), "{found}");
    assert!(!found.contains(SEARCH_FAILED), "{found}");

    let failing: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_search: true,
        ..FaultStore::new(store.clone())
    });
    let (_, failed) = build_task_graph_context(&failing, "MyProj", &id, &vector, &payload).await;
    assert!(!failed.contains("`fact-podman`"), "{failed}");
    assert!(failed.lines().any(|line| line == SEARCH_FAILED), "{failed}");
    assert!(
        !failed.contains("no pre-existing memories matched"),
        "{failed}"
    );

    store.init("Empty").await.unwrap();
    let (_, empty) = build_task_graph_context(&store, "Empty", "t", &vector, &payload).await;
    assert!(
        empty.contains("no pre-existing memories matched"),
        "{empty}"
    );
    assert!(!empty.contains(SEARCH_FAILED), "{empty}");
}

/// A claim keeps the block on the task, so it keeps the line too. A listing
/// builds the block again and follows its own search.
#[test]
fn a_failed_memory_search_is_named_by_a_claim_and_a_listing() {
    // The process-wide guard is taken outside the runtime, so no lock is
    // held across an await.
    let _env_guard = crate::daemon::project_root_env_test_lock();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(claim_and_listing_name_a_failed_search());
}

async fn claim_and_listing_name_a_failed_search() {
    let store = store_with_fact().await;
    let root = git_checkout();
    let id = create_task(&store, "MyProj", "always use podman", 2).await;
    let failing: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_search: true,
        ..FaultStore::new(store.clone())
    });
    claim_from(&failing, &id, "s1", root.path()).await;
    let (_, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
    let stored = payload.metadata["task"]["subagent_prompt_injection"]
        .as_str()
        .expect("a stored block");
    assert!(stored.lines().any(|line| line == SEARCH_FAILED), "{stored}");

    for (listed_from, fails) in [(&failing, true), (&store, false)] {
        let args = json!({ "namespace": "MyProj", "include_prompt_injection": true });
        let reply: Value =
            serde_json::from_str(&handle_task_list(args, listed_from.clone()).await).unwrap();
        let block = reply["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["id"] == json!(id))
            .and_then(|task| task["subagent_prompt_injection"].as_str())
            .expect("a listed block");
        assert_eq!(block.contains(SEARCH_FAILED), fails, "{block}");
        assert_eq!(block.contains("`fact-podman`"), !fails, "{block}");
    }
}
