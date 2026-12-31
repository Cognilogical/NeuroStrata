//! task_create lists the unfinished tasks that look like the new one. The
//! task is always created; the agent closes it when it is a duplicate.

use super::*;
use crate::task::similar_tasks;

/// An embedder that reports the built-in model and maps each known title to a
/// fixed unit vector; any other title gets a vector far from all of them.
struct BuiltInModelEmbedder {
    vectors: HashMap<String, Vec<f32>>,
}

#[async_trait::async_trait]
impl Embedder for BuiltInModelEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        Ok(self
            .vectors
            .get(text)
            .cloned()
            .unwrap_or_else(|| vec![0.0, 0.0, 0.0, 1.0]))
    }
    fn dimensions(&self) -> usize {
        4
    }
    fn embedding_descriptor(&self) -> crate::traits::EmbeddingDescriptor {
        crate::traits::EmbeddingDescriptor {
            provider: "fastembed".into(),
            model: crate::embed::FALLBACK_LOCAL_MODEL_NAME.into(),
            revision: "onnx".into(),
            dims: 4,
            normalization: "unknown".into(),
            preprocessing: "unknown".into(),
            distance_metric: "cosine".into(),
        }
    }
}

fn unit(v: [f32; 4]) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter().map(|x| x / n).collect()
}

/// "alpha work" and its near copies point nearly the same way; "beta work" is
/// orthogonal to "alpha work" and far below the cutoff from its copies.
fn built_in() -> Arc<dyn Embedder> {
    let mut vectors = HashMap::new();
    vectors.insert("alpha work".to_string(), unit([1.0, 0.0, 0.0, 0.0]));
    vectors.insert("alpha work again".to_string(), unit([1.0, 0.1, 0.0, 0.0]));
    vectors.insert("alpha work child".to_string(), unit([1.0, 0.05, 0.0, 0.0]));
    vectors.insert("beta work".to_string(), unit([0.0, 1.0, 0.0, 0.0]));
    // Cosine 1/sqrt(1.616225) = 0.78659 to "alpha work": rounds up to 0.79.
    vectors.insert(
        "alpha work variant".to_string(),
        unit([1.0, 0.785, 0.0, 0.0]),
    );
    Arc::new(BuiltInModelEmbedder { vectors })
}

async fn create(store: &Arc<dyn VectorStore>, args: Value) -> Value {
    let reply = handle_task_create(args, built_in(), store.clone()).await;
    serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
}

async fn create_titled(store: &Arc<dyn VectorStore>, title: &str) -> (String, Value) {
    let reply = create(store, json!({"namespace": "MyProj", "title": title})).await;
    let id = reply["id"].as_str().unwrap_or_else(|| panic!("{reply}"));
    (id.to_string(), reply)
}

fn listed(reply: &Value) -> Vec<(&str, &str)> {
    reply["similar_tasks"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|t| (t["id"].as_str().unwrap(), t["status"].as_str().unwrap()))
                .collect()
        })
        .unwrap_or_default()
}

async fn set_task_status(store: &Arc<dyn VectorStore>, id: &str, status: &str) {
    let (vector, mut payload) = store.get("MyProj", id).await.unwrap().unwrap();
    payload.metadata["task"]["status"] = json!(status);
    store.upsert("MyProj", id, vector, payload).await.unwrap();
}

#[tokio::test]
async fn a_near_copy_is_created_and_the_reply_lists_the_first() {
    let store = store_with_namespace("MyProj").await;
    let (first, alone) = create_titled(&store, "alpha work").await;
    assert!(alone.get("similar_tasks").is_none(), "{alone}");
    assert!(alone.get("similar_tasks_error").is_none(), "{alone}");
    let (second, reply) = create_titled(&store, "alpha work again").await;
    assert_ne!(first, second);
    assert_eq!(listed(&reply), vec![(first.as_str(), "open")], "{reply}");
    assert_eq!(
        reply["similar_tasks"][0]["title"],
        json!("alpha work"),
        "{reply}"
    );
    assert_eq!(
        reply["similar_tasks_note"],
        json!(similar_tasks::SIMILAR_TASKS_NOTE)
    );
    assert!(store.get("MyProj", &second).await.unwrap().is_some());
}

#[tokio::test]
async fn an_unrelated_title_lists_nothing() {
    let store = store_with_namespace("MyProj").await;
    create_titled(&store, "alpha work").await;
    let (_, reply) = create_titled(&store, "beta work").await;
    assert!(reply.get("similar_tasks").is_none(), "{reply}");
    assert!(reply.get("similar_tasks_note").is_none(), "{reply}");
    assert!(reply.get("similar_tasks_error").is_none(), "{reply}");
}

#[tokio::test]
async fn done_tasks_are_left_out_and_other_statuses_are_listed() {
    let store = store_with_namespace("MyProj").await;
    let (done, _) = create_titled(&store, "alpha work").await;
    set_task_status(&store, &done, "done").await;
    let (_, reply) = create_titled(&store, "alpha work again").await;
    assert!(reply.get("similar_tasks").is_none(), "{reply}");
    for status in ["in_progress", "blocked"] {
        let store = store_with_namespace("MyProj").await;
        let (id, _) = create_titled(&store, "alpha work").await;
        set_task_status(&store, &id, status).await;
        let (_, reply) = create_titled(&store, "alpha work again").await;
        assert_eq!(listed(&reply), vec![(id.as_str(), status)], "{reply}");
    }
}

#[tokio::test]
async fn at_most_three_are_listed() {
    let store = store_with_namespace("MyProj").await;
    for _ in 0..4 {
        create_titled(&store, "alpha work").await;
    }
    let (_, reply) = create_titled(&store, "alpha work again").await;
    assert_eq!(listed(&reply).len(), 3, "{reply}");
}

#[tokio::test]
async fn a_task_the_caller_cannot_read_is_not_listed() {
    let store = store_with_namespace("MyProj").await;
    let (first, _) = create_titled(&store, "alpha work").await;
    let (vector, mut payload) = store.get("MyProj", &first).await.unwrap().unwrap();
    payload.metadata["visible_to"] = json!(["alice"]);
    store
        .upsert("MyProj", &first, vector, payload)
        .await
        .unwrap();
    let (bob, alice) = crate::server::with_authenticated_principal_for_test("admin", async {
        let bob = create(
            &store,
            json!({"namespace": "MyProj", "title": "alpha work again", "principal": "bob"}),
        )
        .await;
        let alice = create(
            &store,
            json!({"namespace": "MyProj", "title": "alpha work again", "principal": "alice"}),
        )
        .await;
        (bob, alice)
    })
    .await;
    assert!(
        !listed(&bob).iter().any(|(id, _)| *id == first),
        "bob cannot read it: {bob}"
    );
    assert!(
        listed(&alice).iter().any(|(id, _)| *id == first),
        "alice can: {alice}"
    );
}

#[tokio::test]
async fn a_parent_may_be_listed_and_the_child_is_still_created() {
    let store = store_with_namespace("MyProj").await;
    let (parent, _) = create_titled(&store, "alpha work").await;
    let reply = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work child", "parent_id": parent}),
    )
    .await;
    assert!(reply["id"].is_string(), "{reply}");
    assert_eq!(listed(&reply), vec![(parent.as_str(), "open")], "{reply}");
}

#[tokio::test]
async fn the_list_comes_without_the_context_too() {
    let store = store_with_namespace("MyProj").await;
    let (first, _) = create_titled(&store, "alpha work").await;
    let reply = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again", "include_context": false}),
    )
    .await;
    assert!(reply.get("auto_retrieved_context").is_none(), "{reply}");
    assert_eq!(listed(&reply), vec![(first.as_str(), "open")], "{reply}");
}

#[tokio::test]
async fn a_listed_duplicate_closes_as_the_note_says() {
    let store = store_with_namespace("MyProj").await;
    let (first, _) = create_titled(&store, "alpha work").await;
    let (second, reply) = create_titled(&store, "alpha work again").await;
    assert_eq!(listed(&reply), vec![(first.as_str(), "open")]);
    let closed = handle_task_complete(
        json!({
            "namespace": "MyProj",
            "id": second,
            "resolution": "wont_do",
            "reason": format!("duplicate of {first}"),
        }),
        built_in(),
        store.clone(),
        None,
        quiet_bus(),
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(closed.contains("done"), "{closed}");
    let (_, payload) = store.get("MyProj", &second).await.unwrap().unwrap();
    assert_eq!(payload.metadata["task"]["status"], json!("done"));
}

#[tokio::test]
async fn another_model_creates_the_task_with_the_fixed_message() {
    let store = store_with_namespace("MyProj").await;
    let reply = handle_task_create(
        json!({"namespace": "MyProj", "title": "alpha work"}),
        emb(),
        store.clone(),
    )
    .await;
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert!(reply["id"].is_string(), "{reply}");
    assert_eq!(
        reply["similar_tasks_error"],
        json!(similar_tasks::MODEL_UNSUPPORTED)
    );
}

#[tokio::test]
async fn a_store_without_the_lookup_gives_the_fixed_message() {
    let store = crate::guard::testkit::MockStore::new();
    let found = similar_tasks::find(
        &store,
        built_in().as_ref(),
        "MyProj",
        "myproj-new",
        &[1.0, 0.0, 0.0, 0.0],
        "agent",
    )
    .await;
    assert_eq!(
        found,
        similar_tasks::SimilarTasks::Failed(similar_tasks::LOOKUP_UNSUPPORTED)
    );
}

#[tokio::test]
async fn an_empty_title_vector_gives_the_fixed_message() {
    let store = store_with_namespace("MyProj").await;
    for vector in [vec![], vec![0.0_f32; 4], vec![f32::NAN, 0.0, 0.0, 0.0]] {
        let found = similar_tasks::find(
            store.as_ref(),
            built_in().as_ref(),
            "MyProj",
            "myproj-new",
            &vector,
            "agent",
        )
        .await;
        assert_eq!(
            found,
            similar_tasks::SimilarTasks::Failed(similar_tasks::LOOKUP_FAILED),
            "{vector:?}"
        );
    }
}

#[tokio::test]
async fn a_failed_lookup_creates_the_task_with_the_fixed_message() {
    let inner = store_with_namespace("MyProj").await;
    create_titled(&inner, "alpha work").await;
    let failing: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_raw_distance: Some("read timeout sentinel".to_string()),
        ..FaultStore::new(inner.clone())
    });
    for include_context in [true, false] {
        let reply = create(
            &failing,
            json!({"namespace": "MyProj", "title": "alpha work again", "include_context": include_context}),
        )
        .await;
        let id = reply["id"].as_str().unwrap_or_else(|| panic!("{reply}"));
        assert!(inner.get("MyProj", id).await.unwrap().is_some(), "stored");
        assert_eq!(
            reply["similar_tasks_error"],
            json!(similar_tasks::LOOKUP_FAILED),
            "{reply}"
        );
        assert!(reply.get("similar_tasks").is_none(), "{reply}");
        assert!(!reply.to_string().contains("sentinel"), "{reply}");
    }
}

/// Counts the embed calls of the model it wraps.
struct CountingEmbedder {
    inner: Arc<dyn Embedder>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Embedder for CountingEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.embed(text).await
    }
    fn dimensions(&self) -> usize {
        self.inner.dimensions()
    }
    fn embedding_descriptor(&self) -> crate::traits::EmbeddingDescriptor {
        self.inner.embedding_descriptor()
    }
}

#[tokio::test]
async fn another_model_without_context_embeds_the_title_once() {
    let store = store_with_namespace("MyProj").await;
    let counting = Arc::new(CountingEmbedder {
        inner: emb(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let reply = handle_task_create(
        json!({"namespace": "MyProj", "title": "alpha work", "include_context": false}),
        counting.clone(),
        store.clone(),
    )
    .await;
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert!(reply["id"].is_string(), "{reply}");
    assert_eq!(
        reply["similar_tasks_error"],
        json!(similar_tasks::MODEL_UNSUPPORTED)
    );
    assert_eq!(
        counting.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only the write embeds"
    );
}

#[tokio::test]
async fn the_listed_similarity_is_rounded_and_a_long_title_cut_on_a_grapheme() {
    let store = store_with_namespace("MyProj").await;
    create_titled(&store, "alpha work").await;
    let (_, reply) = create_titled(&store, "alpha work variant").await;
    assert_eq!(
        reply["similar_tasks"][0]["similarity"],
        json!(0.79),
        "{reply}"
    );
    // "a" and 40 eight-byte clusters (thumbs up with a skin tone), 321 bytes:
    // byte 240 falls inside the 30th cluster, so the title keeps 29 of them.
    let cluster = "\u{1F44D}\u{1F3FD}";
    let long = format!("a{}", cluster.repeat(40));
    let store = store_with_namespace("MyProj").await;
    create_titled(&store, &long).await;
    let (_, reply) = create_titled(&store, &long).await;
    assert_eq!(
        reply["similar_tasks"][0]["title"],
        json!(format!("a{}", cluster.repeat(29))),
        "{reply}"
    );
}
