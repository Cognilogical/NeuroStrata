//! Tests of a task block whose memory search failed: the block says so.

use super::*;

const SEARCH_FAILED: &str =
    "  - (Related memories could not be loaded: call neurostrata_search_memory)";
const NOTHING_MATCHED: &str = "no pre-existing memories matched";

/// A memory in `MyProj` written as `text`, so its vector is the stub
/// embedding of that text.
async fn seed(store: &Arc<dyn VectorStore>, id: &str, memory_type: &str, text: &str) {
    seed_with(store, id, memory_type, text, json!({})).await;
}

async fn seed_with(
    store: &Arc<dyn VectorStore>,
    id: &str,
    memory_type: &str,
    text: &str,
    metadata: Value,
) {
    let vector = StubEmbedder.embed(text).await.unwrap();
    store
        .upsert(
            "MyProj",
            id,
            vector,
            MemoryPayload {
                content: text.to_string(),
                user_id: "kenton".to_string(),
                memory_type: memory_type.to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata,
            },
        )
        .await
        .unwrap();
}

/// A store whose one fact matches a task titled "always use podman".
async fn store_with_fact() -> Arc<dyn VectorStore> {
    let store = store_with_namespace("MyProj").await;
    seed(&store, "fact-podman", "fact", "always use podman").await;
    store
}

/// A store over `inner` whose searches for at least `from` rows fail, as a
/// busy store refuses one (`0` fails them all).
fn failing_from(inner: &Arc<dyn VectorStore>, from: usize) -> Arc<dyn VectorStore> {
    Arc::new(FaultStore {
        fail_search: from == 0,
        fail_search_over_limit: from.checked_sub(1),
        ..FaultStore::new(inner.clone())
    })
}

/// How many searches a store from [`failing_from`] refused.
fn refused(store: &Arc<dyn VectorStore>) -> usize {
    VectorStore::as_any(&**store)
        .downcast_ref::<FaultStore>()
        .expect("a fault store")
        .search_failures
        .load(std::sync::atomic::Ordering::SeqCst)
}

/// The block a task reply carries.
fn reply_block(reply: &str) -> String {
    let reply: Value = serde_json::from_str(reply).expect("a json reply");
    reply["subagent_prompt_injection"]
        .as_str()
        .expect("a block in the reply")
        .to_string()
}

/// The block stored on a task.
async fn stored_block(store: &Arc<dyn VectorStore>, id: &str) -> String {
    let (_, payload) = store.get("MyProj", id).await.unwrap().unwrap();
    payload.metadata["task"]["subagent_prompt_injection"]
        .as_str()
        .expect("a stored block")
        .to_string()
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

    let failing = failing_from(&store, 0);
    let (_, failed) = build_task_graph_context(&failing, "MyProj", &id, &vector, &payload).await;
    assert!(!failed.contains("`fact-podman`"), "{failed}");
    assert!(failed.lines().any(|line| line == SEARCH_FAILED), "{failed}");
    assert!(!failed.contains(NOTHING_MATCHED), "{failed}");

    store.init("Empty").await.unwrap();
    let (_, empty) = build_task_graph_context(&store, "Empty", "t", &vector, &payload).await;
    assert!(empty.contains(NOTHING_MATCHED), "{empty}");
    assert!(!empty.contains(SEARCH_FAILED), "{empty}");
}

/// The search widens while it holds fewer than five rows the block can show.
/// A wider round that fails keeps what the earlier rounds found. With
/// nothing found (here pinned facts, which show only as Golden Rules, fill
/// the first page of twelve), the block says the search failed.
#[tokio::test]
async fn a_failed_wider_round_says_so_only_when_nothing_was_found() {
    let pinned = || json!({ "pinned": true });
    let store = temp_store().await;
    store.init("MyProj").await.unwrap();
    for n in 0..12 {
        seed_with(
            &store,
            &format!("pin-{n:02}"),
            "fact",
            "always use podman",
            pinned(),
        )
        .await;
    }
    seed(&store, "fact-far", "fact", "something else entirely").await;
    let id = create_task(&store, "MyProj", "always use podman", 2).await;
    let (vector, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
    let wider_fails = failing_from(&store, 13);
    let (_, none) = build_task_graph_context(&wider_fails, "MyProj", &id, &vector, &payload).await;
    assert_eq!(refused(&wider_fails), 1, "the wider round ran and failed");
    assert!(none.lines().any(|line| line == SEARCH_FAILED), "{none}");

    // A fact on the first page is kept, and the block says nothing more.
    let store = temp_store().await;
    store.init("MyProj").await.unwrap();
    for n in 0..11 {
        seed_with(
            &store,
            &format!("pin-{n:02}"),
            "fact",
            "always use podman",
            pinned(),
        )
        .await;
    }
    seed(&store, "fact-near", "fact", "always use podman").await;
    let id = create_task(&store, "MyProj", "always use podman", 2).await;
    let (vector, payload) = store.get("MyProj", &id).await.unwrap().unwrap();
    let wider_fails = failing_from(&store, 13);
    let (_, kept) = build_task_graph_context(&wider_fails, "MyProj", &id, &vector, &payload).await;
    assert_eq!(refused(&wider_fails), 1, "the wider round ran and failed");
    assert!(kept.contains("`fact-near`"), "{kept}");
    assert!(!kept.contains(SEARCH_FAILED), "{kept}");
}

/// Create and claim each answer with the block and store it, and a rename
/// stores it again, so each keeps the line. A listing builds the block again
/// and follows its own search.
#[test]
fn a_failed_memory_search_is_named_by_create_claim_and_listing() {
    // The guard serializes tests that read the project root. It is taken
    // here, outside the runtime, and held until the test ends.
    let _env_guard = crate::daemon::project_root_env_test_lock();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(create_claim_and_listing_name_a_failed_search());
}

async fn create_claim_and_listing_name_a_failed_search() {
    let store = store_with_fact().await;
    let root = git_checkout();
    let failing = failing_from(&store, 0);

    let created = handle_task_create(
        json!({ "namespace": "MyProj", "title": "always use podman", "priority": 2 }),
        emb(),
        failing.clone(),
    )
    .await;
    let created_id = serde_json::from_str::<Value>(&created).unwrap()["id"]
        .as_str()
        .expect("id")
        .to_string();
    for block in [
        reply_block(&created),
        stored_block(&store, &created_id).await,
    ] {
        assert!(block.lines().any(|line| line == SEARCH_FAILED), "{block}");
        assert!(!block.contains(NOTHING_MATCHED), "{block}");
    }

    let id = create_task(&store, "MyProj", "always use podman", 2).await;
    let claimed = claim_from(&failing, &id, "s1", root.path()).await;
    for block in [reply_block(&claimed), stored_block(&store, &id).await] {
        assert!(block.lines().any(|line| line == SEARCH_FAILED), "{block}");
        assert!(!block.contains(NOTHING_MATCHED), "{block}");
    }

    // A rename builds and stores the block again, through the same search.
    let holder = "s1";
    let renamed = handle_task_update(
        json!({ "namespace": "MyProj", "id": id, "title": "always use podman, renamed", "session_id": holder }),
        emb(),
        failing.clone(),
    )
    .await;
    assert!(!renamed.starts_with("ERROR"), "{renamed}");
    let block = stored_block(&store, &id).await;
    assert!(block.contains("renamed"), "{block}");
    assert!(block.lines().any(|line| line == SEARCH_FAILED), "{block}");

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

/// A stored block whose memory rows cannot be checked drops them for one
/// "could not be checked" line. The failed-search line names no memory, so
/// it stays.
#[tokio::test]
async fn a_failed_check_of_a_stored_block_keeps_the_failed_search_line() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "always use podman", 2).await;
    let (_, mut payload) = store.get("MyProj", &id).await.unwrap().unwrap();
    let block = format!(
        "### NeuroStrata Task & Graph Context (PASTE INTO ALL SUBAGENT PROMPTS)\n\
         - Namespace: `MyProj` | Task ID: `{id}` | Goal: always use podman\n\
         - Auto-Retrieved Governing Rules & Graph Nodes:\n  \
         - [rule] `rule-1` (memory): always use podman\n\
         {SEARCH_FAILED}\n\
         - Mandatory Graph-First Lookup Rule: check the block."
    );
    payload.metadata["task"]["subagent_prompt_injection"] = json!(block);
    let unreadable: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_get_id: Some("rule-1".to_string()),
        ..FaultStore::new(store.clone())
    });
    let checked = task_payload_without_retired_entries(&unreadable, "MyProj", &payload).await;
    let checked = checked.metadata["task"]["subagent_prompt_injection"]
        .as_str()
        .unwrap();
    assert!(
        checked.lines().any(|line| line == SEARCH_FAILED),
        "{checked}"
    );
    assert!(!checked.contains("`rule-1`"), "{checked}");
}
