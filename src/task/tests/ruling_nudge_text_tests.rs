use super::*;
use std::sync::Mutex;

/// The nudge a ruling note gets, with `{task_id}` standing for the task.
const EXPECTED_TEXT: &str = "If this note records a decision, save it with neurostrata_add_memory (memory_type rule or fact, in this namespace) so recall can find it; task notes are not searched. Write it so it reads on its own, with its subject and reason. If it waits on work, set metadata.waits_on to that task's id (this task: {task_id}). If the save is refused, or the reply says an existing memory was reused, an exact copy was found or a duplicate was detected, say so and stop. Keep the memory you saved: while you correct the rules the ruling changes, do not archive or supersede it, even where the add_memory or supersede_memory reply or tool description says to. If the reply has no similar_memories list, or says the lookup of nearest memories failed, say so and do not save the ruling again. Otherwise read each row of that list once and supersede every rule or fact the ruling changes, including stored duplicates of one it changes, with its whole corrected text, keeping what the ruling does not change, and pass the ruling's reason as reason. If a supersede fails, say which row and why.";

/// Records each text it embeds: the nudge's old search embedded the note
/// first, so a nudge that embeds nothing has dropped that search.
struct RecordingEmbedder(Arc<Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl Embedder for RecordingEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        self.0.lock().unwrap().push(text.to_string());
        StubEmbedder.embed(text).await
    }
    fn dimensions(&self) -> usize {
        4
    }
}

async fn update(
    store: &Arc<dyn VectorStore>,
    args: Value,
    embedded: &Arc<Mutex<Vec<String>>>,
) -> Value {
    let reply = handle_task_update(
        args,
        Arc::new(RecordingEmbedder(embedded.clone())),
        store.clone(),
    )
    .await;
    serde_json::from_str(&reply).expect("json reply")
}

#[tokio::test]
async fn a_ruling_note_gets_the_save_text_and_the_nudge_embeds_nothing() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let embedded = Arc::new(Mutex::new(Vec::new()));

    let reply = update(
        &store,
        json!({ "namespace": "MyProj", "id": id,
            "note": "Owner said: reply only on #465" }),
        &embedded,
    )
    .await;

    assert_eq!(
        reply["ruling_nudge"],
        json!(EXPECTED_TEXT.replace("{task_id}", &id))
    );
    assert!(
        embedded.lock().unwrap().is_empty(),
        "the nudge embeds nothing"
    );
}

#[tokio::test]
async fn a_rename_with_a_ruling_note_embeds_only_the_title() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let embedded = Arc::new(Mutex::new(Vec::new()));

    let reply = update(
        &store,
        json!({ "namespace": "MyProj", "id": id,
            "title": "the renamed work", "note": "Owner said: reply only on #465" }),
        &embedded,
    )
    .await;

    assert!(reply["ruling_nudge"].is_string(), "{reply}");
    let embedded = embedded.lock().unwrap();
    assert_eq!(embedded.len(), 1, "one embed, for the title: {embedded:?}");
    assert!(
        embedded[0].contains("the renamed work") && !embedded[0].contains("reply only"),
        "only the new title is embedded: {embedded:?}"
    );
}

#[test]
fn a_plain_note_has_no_nudge() {
    assert!(ruling_nudge("t-1", Some("rebuilt and ran tests")).is_null());
    assert!(ruling_nudge("t-1", None).is_null());
}
