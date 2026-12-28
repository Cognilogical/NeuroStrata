use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The nudge a ruling note gets, with `{task_id}` standing for the task.
const EXPECTED_TEXT: &str = "If this note records a decision, save it with neurostrata_add_memory (memory_type rule or fact, in this namespace) so recall can find it; task notes are not searched. Write it so it reads on its own, with its subject and reason. If it waits on work, set metadata.waits_on to that task's id (this task: {task_id}). If the save is refused, or the reply says an existing memory was reused, say so and stop. If the reply has no similar_memories list, or says the lookup of nearest memories failed, say so and keep the saved memory; saving again will not bring the list back. Otherwise read each row of that list once: supersede each rule or fact the ruling changes, or that already says the same, with its whole corrected text, keeping what the ruling does not change, and pass the ruling's reason as reason; if several rows say the same, supersede one and name the others in your reply. Rows that supersede replies list are not part of this ruling. Archive nothing until all of those are done, whatever the replies suggest. Then archive the memory you saved only if at least one supersede succeeded, none failed, and the superseded rows hold the whole ruling, and none of them expires (valid_to) unless the ruling does; otherwise keep it and say why. If the archive fails, say so.";

/// Counts embed calls: the nudge's old search embedded the note before it
/// could search, so no embed call means no search ran.
struct CountingEmbedder(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl Embedder for CountingEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        StubEmbedder.embed(text).await
    }
    fn dimensions(&self) -> usize {
        4
    }
}

async fn update(store: &Arc<dyn VectorStore>, args: Value, calls: &Arc<AtomicUsize>) -> Value {
    let reply = handle_task_update(
        args,
        Arc::new(CountingEmbedder(calls.clone())),
        store.clone(),
    )
    .await;
    serde_json::from_str(&reply).expect("json reply")
}

#[tokio::test]
async fn a_ruling_note_gets_the_save_text_and_the_nudge_embeds_nothing() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let calls = Arc::new(AtomicUsize::new(0));

    let reply = update(
        &store,
        json!({ "namespace": "MyProj", "id": id, "session_id": "ses_a",
            "note": "Owner said: reply only on #465" }),
        &calls,
    )
    .await;

    assert_eq!(
        reply["ruling_nudge"],
        json!(EXPECTED_TEXT.replace("{task_id}", &id))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "the nudge embeds nothing");
}

#[tokio::test]
async fn a_rename_with_a_ruling_note_embeds_only_the_title() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let calls = Arc::new(AtomicUsize::new(0));

    let reply = update(
        &store,
        json!({ "namespace": "MyProj", "id": id, "session_id": "ses_a",
            "title": "the renamed work", "note": "Owner said: reply only on #465" }),
        &calls,
    )
    .await;

    assert!(reply["ruling_nudge"].is_string(), "{reply}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the new title is embedded"
    );
}

#[test]
fn a_plain_note_has_no_nudge() {
    assert!(ruling_nudge("t-1", Some("rebuilt and ran tests")).is_null());
    assert!(ruling_nudge("t-1", None).is_null());
}
