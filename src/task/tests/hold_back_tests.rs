//! task_create's duplicate check: held replies, create_anyway, and the cases
//! that never hold back.

use super::*;
use crate::task::similar_tasks::{self, CheckOutcome};

const SESSION_B: &str = "ses-b";
const ASSIGNEE: &str = "agent";
/// The session the once-per-context fixtures report as started.
const SESSION_S1: &str = "s1";

/// An embedder that reports the model the cutoff was measured on and maps
/// each known title to a fixed unit vector; any other title gets a vector far
/// from all of them.
struct MeasuredModelEmbedder {
    vectors: HashMap<String, Vec<f32>>,
}

#[async_trait::async_trait]
impl Embedder for MeasuredModelEmbedder {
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

/// Titles: "alpha work" and its near copies point the same way; "beta work"
/// is orthogonal.
fn measured() -> Arc<dyn Embedder> {
    let mut vectors = HashMap::new();
    vectors.insert("alpha work".to_string(), unit([1.0, 0.0, 0.0, 0.0]));
    vectors.insert("alpha work again".to_string(), unit([1.0, 0.1, 0.0, 0.0]));
    vectors.insert("alpha work child".to_string(), unit([1.0, 0.05, 0.0, 0.0]));
    vectors.insert("beta work".to_string(), unit([0.0, 1.0, 0.0, 0.0]));
    Arc::new(MeasuredModelEmbedder { vectors })
}

async fn create(store: &Arc<dyn VectorStore>, args: Value) -> Value {
    let reply = handle_task_create(args, measured(), store.clone()).await;
    serde_json::from_str(&reply).unwrap_or_else(|_| json!({ "raw": reply }))
}

async fn task_count(store: &Arc<dyn VectorStore>) -> usize {
    let reply = handle_task_list(
        json!({ "namespace": "MyProj", "include_done": true, "include_retired": true }),
        store.clone(),
    )
    .await;
    let parsed: Value = serde_json::from_str(&reply).expect("list reply");
    parsed["tasks"].as_array().map(Vec::len).unwrap_or(0)
}

async fn set_task_status(store: &Arc<dyn VectorStore>, id: &str, status: &str) {
    let (vector, mut payload) = store.get("MyProj", id).await.unwrap().unwrap();
    payload.metadata["task"]["status"] = json!(status);
    store.upsert("MyProj", id, vector, payload).await.unwrap();
}

#[tokio::test]
async fn near_copy_is_held_and_nothing_written() {
    let store = store_with_namespace("MyProj").await;
    let first = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    assert_eq!(first["created"], json!(true), "{first}");
    let before = task_count(&store).await;

    let held = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again"}),
    )
    .await;
    assert_eq!(
        held["created"],
        json!(false),
        "TASK_CREATE_HOLD_BACK_WITNESS {held}"
    );
    assert!(
        held.get("id").is_none() && held.get("task").is_none(),
        "{held}"
    );
    assert!(
        held.get("auto_retrieved_context").is_none()
            && held.get("subagent_prompt_injection").is_none(),
        "a held reply carries no context: {held}"
    );
    assert_eq!(held["similar_tasks"][0]["id"], first["id"]);
    assert_eq!(held["similar_tasks"][0]["status"], json!("open"));
    assert!(held["similar_tasks"][0]["similarity"].as_f64().unwrap() >= 0.75);
    let note = held["similar_tasks_note"].as_str().unwrap();
    assert!(note.contains("create_anyway"), "{note}");
    // A blocked match and the caller's own task each get a step, so neither
    // falls through to create_anyway.
    assert!(note.contains("blocked, do not create a copy"), "{note}");
    assert!(note.contains("parent_id set to it"), "{note}");
    assert_eq!(task_count(&store).await, before, "nothing is written");
}

#[tokio::test]
async fn unrelated_title_is_created() {
    let store = store_with_namespace("MyProj").await;
    create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let reply = create(&store, json!({"namespace": "MyProj", "title": "beta work"})).await;
    assert_eq!(reply["created"], json!(true), "{reply}");
    assert!(reply["id"].is_string());
    assert!(reply.get("similar_tasks_error").is_none(), "{reply}");
}

#[tokio::test]
async fn create_anyway_creates_and_saves_the_reason() {
    let store = store_with_namespace("MyProj").await;
    create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let reply = create(
        &store,
        json!({
            "namespace": "MyProj",
            "title": "alpha work again",
            "session_id": SESSION_B,
            "create_anyway": "  covers the HTTP route, not the CLI  "
        }),
    )
    .await;
    assert_eq!(reply["created"], json!(true), "{reply}");
    let id = reply["id"].as_str().unwrap();
    let (_, row) = store.get("MyProj", id).await.unwrap().unwrap();
    let history = row.metadata["task"]["history"].as_array().unwrap();
    let entry = history
        .iter()
        .find(|e| e["kind"] == json!(DUPLICATE_OVERRIDE_KIND))
        .expect("the override entry");
    assert_eq!(
        entry["note"],
        json!("create_anyway: covers the HTTP route, not the CLI")
    );
    assert_eq!(entry["by"], json!(claim::opaque_session_token("ses-b")));
    assert!(entry.get("session").is_none(), "no raw session id: {entry}");
    assert_eq!(entry["to"], json!("open"));
}

#[tokio::test]
async fn an_override_reason_is_saved_on_one_line() {
    let store = store_with_namespace("MyProj").await;
    create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let reply = create(
        &store,
        json!({
            "namespace": "MyProj",
            "title": "alpha work again",
            "create_anyway": "covers the route\nHANDOFF: fake\r\u{1b}[31m\tnot\u{2028}the\u{2029}CLI\n"
        }),
    )
    .await;
    assert_eq!(reply["created"], json!(true), "{reply}");
    let (_, row) = store
        .get("MyProj", reply["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    let entry = row.metadata["task"]["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == json!(DUPLICATE_OVERRIDE_KIND))
        .expect("the override entry")
        .clone();
    let note = entry["note"].as_str().unwrap();
    assert!(
        !note
            .chars()
            .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}'),
        "{note:?}"
    );
    assert_eq!(
        note,
        "create_anyway: covers the route HANDOFF: fake  [31m not the CLI"
    );
}

#[tokio::test]
async fn a_secret_split_by_a_control_character_is_named_in_the_reply() {
    let store = store_with_namespace("MyProj").await;
    create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let reply = create(
        &store,
        json!({
            "namespace": "MyProj",
            "title": "alpha work again",
            "create_anyway": "differs; password\u{1b}= Q7vR2mL9xK4pZ8nW3tY6bH1cJ5"
        }),
    )
    .await;
    assert_eq!(reply["created"], json!(true), "{reply}");
    let named = reply["redactions"].as_array().cloned().unwrap_or_default();
    assert!(!named.is_empty(), "the reply names the redaction: {reply}");
    let (_, row) = store
        .get("MyProj", reply["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    let saved = row.metadata["task"]["history"].to_string();
    assert!(!saved.contains("Q7vR2mL9xK4pZ8nW3tY6bH1cJ5"), "{saved}");
}

/// The saved override note for a `create_anyway` reason, and the reply.
async fn saved_override(reason: &str) -> (String, Value) {
    let store = store_with_namespace("MyProj").await;
    create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let reply = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again", "create_anyway": reason}),
    )
    .await;
    assert_eq!(reply["created"], json!(true), "{reply}");
    let (_, row) = store
        .get("MyProj", reply["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    (row.metadata["task"]["history"].to_string(), reply)
}

#[tokio::test]
async fn a_control_character_inside_a_secret_leaves_no_tail() {
    let (saved, reply) =
        saved_override("differs; password=Q7vR2mL9\u{1b}[0mxK4pZ8nW3tY6bH1cJ5").await;
    assert!(!saved.contains("xK4pZ8nW3tY6bH1cJ5"), "{saved}");
    assert!(!saved.contains("Q7vR2mL9"), "{saved}");
    assert!(
        !reply["redactions"].as_array().unwrap().is_empty(),
        "{reply}"
    );
}

#[tokio::test]
async fn a_secret_after_a_joined_line_is_named_in_the_reply() {
    let (saved, reply) = saved_override("for the CLI only\npassword=correct.horse").await;
    assert!(!saved.contains("correct.horse"), "{saved}");
    assert!(
        !reply["redactions"].as_array().unwrap().is_empty(),
        "{reply}"
    );
}

#[tokio::test]
async fn override_attribution_normalizes_the_session() {
    let store = store_with_namespace("MyProj").await;
    for (session, title) in [(" ses-b ", "beta work"), ("   ", "alpha work")] {
        let reply = create(
            &store,
            json!({
                "namespace": "MyProj", "title": title, "session_id": session,
                "agent_name": "agent-x", "create_anyway": "different scope"
            }),
        )
        .await;
        let id = reply["id"].as_str().unwrap();
        let (_, row) = store.get("MyProj", id).await.unwrap().unwrap();
        let by = row.metadata["task"]["history"][0]["by"].clone();
        if session.trim().is_empty() {
            assert_eq!(by, json!("agent-x"), "a blank session is absent");
        } else {
            assert_eq!(by, json!(claim::opaque_session_token("ses-b")));
        }
    }
}

#[tokio::test]
async fn create_anyway_rejects_empty_oversized_and_non_string() {
    let store = store_with_namespace("MyProj").await;
    let before = task_count(&store).await;
    let long = "x".repeat(301);
    for bad in [json!("   "), json!(long), json!(7)] {
        let reply = handle_task_create(
            json!({"namespace": "MyProj", "title": "beta work", "create_anyway": bad}),
            measured(),
            store.clone(),
        )
        .await;
        assert!(reply.starts_with("ERROR"), "{reply}");
    }
    assert_eq!(task_count(&store).await, before);
}

#[tokio::test]
async fn a_secret_in_the_reason_is_redacted_not_refused() {
    let store = store_with_namespace("MyProj").await;
    let reply = create(
        &store,
        json!({
            "namespace": "MyProj", "title": "beta work",
            "create_anyway": "key AKIAIOSFODNN7EXAMPLE differs"
        }),
    )
    .await;
    assert_eq!(reply["created"], json!(true), "{reply}");
    let id = reply["id"].as_str().unwrap();
    let (_, row) = store.get("MyProj", id).await.unwrap().unwrap();
    let note = row.metadata["task"]["history"][0]["note"].as_str().unwrap();
    assert!(!note.contains("AKIAIOSFODNN7EXAMPLE"), "{note}");
}

#[tokio::test]
async fn a_nested_create_anyway_field_is_still_scanned() {
    let store = store_with_namespace("MyProj").await;
    let reply = handle_task_create(
        json!({
            "namespace": "MyProj", "title": "beta work",
            "labels": ["ok"],
            "extra": {"create_anyway": "AKIAIOSFODNN7EXAMPLE"}
        }),
        measured(),
        store.clone(),
    )
    .await;
    assert!(
        reply.starts_with("ERROR [SECURITY]"),
        "a secret in a nested field is still refused: {reply}"
    );
}

#[tokio::test]
async fn in_progress_and_blocked_matches_hold_back() {
    for status in ["in_progress", "blocked"] {
        let store = store_with_namespace("MyProj").await;
        let first = create(
            &store,
            json!({"namespace": "MyProj", "title": "alpha work"}),
        )
        .await;
        let id = first["id"].as_str().unwrap();
        set_task_status(&store, id, status).await;
        let held = create(
            &store,
            json!({"namespace": "MyProj", "title": "alpha work again"}),
        )
        .await;
        assert_eq!(held["created"], json!(false), "{status}: {held}");
        assert_eq!(held["similar_tasks"][0]["status"], json!(status));
    }
}

#[tokio::test]
async fn a_blocked_match_is_held_and_takes_a_note_from_another_session() {
    let store = store_with_namespace("MyProj").await;
    let first = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let id = first["id"].as_str().unwrap();
    let blocked = handle_task_update(
        json!({"namespace": "MyProj", "id": id, "status": "blocked", "note": "waits on the vendor"}),
        measured(),
        store.clone(),
    )
    .await;
    assert!(blocked.contains("\"blocked\""), "{blocked}");
    let held = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again", "session_id": SESSION_B}),
    )
    .await;
    assert_eq!(held["created"], json!(false), "{held}");
    assert_eq!(held["similar_tasks"][0]["id"], json!(id));
    assert_eq!(held["similar_tasks"][0]["status"], json!("blocked"));
    let note = held["similar_tasks_note"].as_str().unwrap();
    assert!(note.contains("blocked, do not create a copy"), "{note}");
    // The step the note gives works: another session may add a note.
    let noted = handle_task_update(
        json!({"namespace": "MyProj", "id": id, "note": "same need seen again", "session_id": SESSION_B}),
        measured(),
        store.clone(),
    )
    .await;
    assert!(!noted.starts_with("ERROR"), "{noted}");
    let (_, row) = store.get("MyProj", id).await.unwrap().unwrap();
    let history = row.metadata["task"]["history"].as_array().unwrap();
    assert!(
        history
            .iter()
            .any(|e| e["note"] == json!("same need seen again")),
        "{history:?}"
    );
}

#[tokio::test]
async fn a_match_on_the_callers_own_task_is_held_and_parent_id_files_the_part() {
    let store = store_with_namespace("MyProj").await;
    let first = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let id = first["id"].as_str().unwrap().to_string();
    let claimed = handle_task_claim(
        json!({"namespace": "MyProj", "id": id, "assignee": ASSIGNEE, "session_id": SESSION_B}),
        store.clone(),
    )
    .await;
    assert!(!claimed.starts_with("ERROR"), "{claimed}");
    let held = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again", "session_id": SESSION_B}),
    )
    .await;
    assert_eq!(held["created"], json!(false), "{held}");
    assert_eq!(held["similar_tasks"][0]["id"], json!(id));
    assert_eq!(held["similar_tasks"][0]["status"], json!("in_progress"));
    let note = held["similar_tasks_note"].as_str().unwrap();
    assert!(note.contains("parent_id set to it"), "{note}");
    // The step the note gives works: filed under the held task, it is created.
    let before = task_count(&store).await;
    let part = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again", "session_id": SESSION_B, "parent_id": id}),
    )
    .await;
    assert_eq!(part["created"], json!(true), "{part}");
    assert!(part.get("similar_tasks_error").is_none(), "{part}");
    assert_eq!(task_count(&store).await, before + 1);
    let (_, row) = store
        .get("MyProj", part["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.metadata["contained_by"],
        json!([id]),
        "{:?}",
        row.metadata
    );
}

#[tokio::test]
async fn done_tasks_never_hold_back() {
    let store = store_with_namespace("MyProj").await;
    let first = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    set_task_status(&store, first["id"].as_str().unwrap(), "done").await;
    let reply = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again"}),
    )
    .await;
    assert_eq!(reply["created"], json!(true), "{reply}");
}

#[tokio::test]
async fn the_parent_and_grandparent_never_hold_back() {
    let store = store_with_namespace("MyProj").await;
    let grand = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let grand_id = grand["id"].as_str().unwrap().to_string();
    let parent = create(
        &store,
        json!({
            "namespace": "MyProj", "title": "alpha work again",
            "parent_id": grand_id, "create_anyway": "the parent epic"
        }),
    )
    .await;
    let parent_id = parent["id"].as_str().unwrap().to_string();
    let child = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work child", "parent_id": parent_id}),
    )
    .await;
    assert_eq!(child["created"], json!(true), "{child}");
    assert!(
        child.get("similar_tasks_error").is_none(),
        "the check ran, it did not fail open: {child}"
    );
    // A matching task outside the chain still holds the next child back.
    let sibling = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work child", "parent_id": parent_id}),
    )
    .await;
    assert_eq!(sibling["created"], json!(false), "{sibling}");
    assert_eq!(sibling["similar_tasks"][0]["id"], child["id"], "{sibling}");
}

#[tokio::test]
async fn a_held_title_is_cut_on_a_grapheme_boundary() {
    let store = store_with_namespace("MyProj").await;
    let first = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let id = first["id"].as_str().unwrap();
    // A joined emoji straddles byte 240.
    let long = format!("{}{}", "a".repeat(236), "\u{1F469}\u{200D}\u{1F4BB}");
    let (vector, mut payload) = store.get("MyProj", id).await.unwrap().unwrap();
    payload.content = long.clone();
    store.upsert("MyProj", id, vector, payload).await.unwrap();
    let held = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again"}),
    )
    .await;
    let title = held["similar_tasks"][0]["title"].as_str().unwrap();
    assert_eq!(title, "a".repeat(236), "the cluster is left out whole");
}

#[tokio::test]
async fn a_model_other_than_the_measured_one_skips_the_check() {
    let store = store_with_namespace("MyProj").await;
    let reply = handle_task_create(
        json!({"namespace": "MyProj", "title": "beta work"}),
        emb(),
        store.clone(),
    )
    .await;
    let parsed: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(parsed["created"], json!(true));
    assert_eq!(
        parsed["similar_tasks_error"],
        json!(similar_tasks::MODEL_UNSUPPORTED)
    );
}

#[test]
fn the_model_gate_reads_provider_and_resolved_name() {
    let mut d = crate::traits::EmbeddingDescriptor::unknown();
    assert!(!similar_tasks::cutoff_applies_to(&d));
    d.provider = "fastembed".into();
    d.model = crate::embed::FALLBACK_LOCAL_MODEL_NAME.into();
    assert!(similar_tasks::cutoff_applies_to(&d));
    d.model = "no-such-model-falls-back".into();
    assert!(similar_tasks::cutoff_applies_to(&d), "the fallback counts");
    d.model = "nomicembedtextv15".into();
    assert!(
        similar_tasks::cutoff_applies_to(&d),
        "the name's case does not matter"
    );
    d.model = "BGESmallENV15".into();
    assert!(!similar_tasks::cutoff_applies_to(&d), "another local model");
    d.provider = "remote".into();
    d.model = crate::embed::FALLBACK_LOCAL_MODEL_NAME.into();
    assert!(!similar_tasks::cutoff_applies_to(&d), "a remote namesake");
}

#[tokio::test]
async fn an_unsupported_store_gives_the_fixed_message() {
    let store: Arc<dyn VectorStore> = Arc::new(crate::guard::testkit::MockStore::new());
    let outcome = similar_tasks::check_similar_tasks(
        &store,
        measured().as_ref(),
        "MyProj",
        &[1.0, 0.0, 0.0, 0.0],
        None,
        "agent",
    )
    .await;
    assert_eq!(
        outcome,
        CheckOutcome::Failed(similar_tasks::LOOKUP_UNSUPPORTED)
    );
}

#[tokio::test]
async fn a_broken_parent_chain_gives_the_fixed_message() {
    let store = store_with_namespace("MyProj").await;
    let parent = create(&store, json!({"namespace": "MyProj", "title": "beta work"})).await;
    let parent_id = parent["id"].as_str().unwrap();
    let (vector, mut payload) = store.get("MyProj", parent_id).await.unwrap().unwrap();
    payload.metadata["contained_by"] = json!(["myproj-gone"]);
    store
        .upsert("MyProj", parent_id, vector, payload)
        .await
        .unwrap();
    let outcome = similar_tasks::check_similar_tasks(
        &store,
        measured().as_ref(),
        "MyProj",
        &[1.0, 0.0, 0.0, 0.0],
        Some(parent_id),
        "agent",
    )
    .await;
    assert_eq!(
        outcome,
        CheckOutcome::Failed(similar_tasks::PARENT_CHAIN_UNREADABLE)
    );
}

#[tokio::test]
async fn a_create_under_a_broken_parent_chain_is_created_with_the_fixed_message() {
    let store = store_with_namespace("MyProj").await;
    create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let parent = create(&store, json!({"namespace": "MyProj", "title": "beta work"})).await;
    let parent_id = parent["id"].as_str().unwrap();
    let (vector, mut payload) = store.get("MyProj", parent_id).await.unwrap().unwrap();
    payload.metadata["contained_by"] = json!(["myproj-gone"]);
    store
        .upsert("MyProj", parent_id, vector, payload)
        .await
        .unwrap();
    let before = task_count(&store).await;
    // "alpha work" would hold this back; the unreadable chain fails open.
    let reply = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work", "parent_id": parent_id}),
    )
    .await;
    assert_eq!(reply["created"], json!(true), "{reply}");
    assert_eq!(
        reply["similar_tasks_error"],
        json!(similar_tasks::PARENT_CHAIN_UNREADABLE),
        "{reply}"
    );
    assert!(reply.get("similar_tasks").is_none(), "{reply}");
    assert_eq!(task_count(&store).await, before + 1, "one new row");
}

#[tokio::test]
async fn a_zero_or_non_finite_title_vector_gives_the_fixed_message() {
    let store = store_with_namespace("MyProj").await;
    create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    for vector in [[0.0_f32; 4], [f32::NAN, 0.0, 0.0, 0.0]] {
        let outcome = similar_tasks::check_similar_tasks(
            &store,
            measured().as_ref(),
            "MyProj",
            &vector,
            None,
            "agent",
        )
        .await;
        assert_eq!(
            outcome,
            CheckOutcome::Failed(similar_tasks::LOOKUP_FAILED),
            "{vector:?}"
        );
    }
}

#[tokio::test]
async fn a_damaged_ancestor_gives_the_fixed_message() {
    let store = store_with_namespace("MyProj").await;
    let grand = create(&store, json!({"namespace": "MyProj", "title": "beta work"})).await;
    let grand_id = grand["id"].as_str().unwrap().to_string();
    let parent = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work", "parent_id": grand_id}),
    )
    .await;
    let parent_id = parent["id"].as_str().unwrap();
    let (vector, mut payload) = store.get("MyProj", &grand_id).await.unwrap().unwrap();
    payload.metadata = crate::rebac::damaged_metadata_sentinel();
    store
        .upsert("MyProj", &grand_id, vector, payload)
        .await
        .unwrap();
    let outcome = similar_tasks::check_similar_tasks(
        &store,
        measured().as_ref(),
        "MyProj",
        &[1.0, 0.0, 0.0, 0.0],
        Some(parent_id),
        "agent",
    )
    .await;
    assert_eq!(
        outcome,
        CheckOutcome::Failed(similar_tasks::PARENT_CHAIN_UNREADABLE)
    );
}

#[test]
fn an_override_is_never_the_handoff_or_a_ruling() {
    let entry = json!({
        "at": "2026-12-29T00:00:00Z", "by": "x", "from": null, "to": "open",
        "kind": DUPLICATE_OVERRIDE_KIND,
        "note": "create_anyway: handoff (decided) the owner decided this"
    });
    assert!(is_automatic_note(&entry, entry["note"].as_str().unwrap()));
    let payload = MemoryPayload {
        content: "t".into(),
        user_id: "u".into(),
        memory_type: "task".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"task": {"status": "open", "history": [entry]}}),
    };
    assert_eq!(latest_task_note(&payload), None);
}

#[tokio::test]
async fn an_override_reason_is_never_a_related_ruling() {
    let store = store_with_namespace("MyProj").await;
    let reader = create(
        &store,
        json!({"namespace": "MyProj", "title": "beta work", "labels": ["y"]}),
    )
    .await;
    let reader = reader["id"].as_str().unwrap().to_string();
    // The reason reads as a ruling on its own; as an override it is not one.
    let other = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work", "labels": ["y"],
            "create_anyway": SLOW_CI_RULING}),
    )
    .await;
    assert_eq!(other["created"], json!(true), "{other}");
    let other = other["id"].as_str().unwrap().to_string();
    add_dated_note(
        &store,
        &other,
        "Owner: decided to keep the release freeze",
        1,
    )
    .await;
    let rows = store.list("MyProj", None, Some("task")).await.unwrap();
    let rulings = assemble_related_rulings(&rows, "MyProj", &reader).unwrap();
    let text = serde_json::to_string(&rulings).unwrap();
    assert!(text.contains("release freeze"), "the plain ruling: {text}");
    assert!(!text.contains("create_anyway"), "{text}");
    assert!(!text.contains("fork CI"), "{text}");
}

/// Wraps a real store and fails the task-scope nearest lookup, as a store
/// fault or an exceeded read budget would.
struct LookupFailingStore {
    inner: Arc<dyn VectorStore>,
}

impl crate::traits::AsAny for LookupFailingStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl VectorStore for LookupFailingStore {
    async fn init(&self, ns: &str) -> anyhow::Result<()> {
        self.inner.init(ns).await
    }
    fn task_store(&self) -> Option<&dyn crate::traits::TaskStore> {
        self.inner.task_store()
    }
    async fn active_generation_snapshot(
        &self,
        ns: &str,
    ) -> anyhow::Result<Vec<(String, u64, u64)>> {
        self.inner.active_generation_snapshot(ns).await
    }
    async fn upsert(
        &self,
        ns: &str,
        id: &str,
        v: Vec<f32>,
        p: MemoryPayload,
    ) -> anyhow::Result<crate::traits::UpsertReport> {
        self.inner.upsert(ns, id, v, p).await
    }
    async fn commit_action_batch(
        &self,
        ns: &str,
        batch: crate::rdf::action::ActionWriteSet,
    ) -> std::result::Result<(), crate::rdf::action::ActionError> {
        self.inner.commit_action_batch(ns, batch).await
    }
    async fn search(
        &self,
        ns: &str,
        v: Vec<f32>,
        l: usize,
        it: bool,
        ia: bool,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.inner.search(ns, v, l, it, ia).await
    }
    async fn nearest_by_raw_distance(
        &self,
        ns: &str,
        v: Vec<f32>,
        q: crate::traits::RawDistanceQuery,
    ) -> anyhow::Result<Vec<crate::traits::RawDistanceCandidate>> {
        if matches!(q.scope, crate::traits::DedupCandidateScope::Task) {
            anyhow::bail!("injected task lookup failure");
        }
        self.inner.nearest_by_raw_distance(ns, v, q).await
    }
    async fn find_active_exact_content(
        &self,
        ns: &str,
        content: &str,
        scope: crate::traits::DedupCandidateScope,
    ) -> anyhow::Result<Vec<crate::traits::ExactContentCandidate>> {
        self.inner
            .find_active_exact_content(ns, content, scope)
            .await
    }
    async fn delete(&self, ns: &str, id: &str) -> anyhow::Result<()> {
        self.inner.delete(ns, id).await
    }
    async fn clear_ingested(&self, ns: &str) -> anyhow::Result<()> {
        self.inner.clear_ingested(ns).await
    }
    async fn relink_edges(&self, ns: &str, sk: &str) -> anyhow::Result<usize> {
        self.inner.relink_edges(ns, sk).await
    }
    async fn list(
        &self,
        ns: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.inner.list(ns, user_id, memory_type).await
    }
    async fn get(&self, ns: &str, id: &str) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        self.inner.get(ns, id).await
    }
    async fn relocate(
        &self,
        id: &str,
        from: &str,
        to: &str,
    ) -> anyhow::Result<crate::traits::RelocateOutcome> {
        self.inner.relocate(id, from, to).await
    }
    async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
        self.inner.list_namespaces().await
    }
    async fn export_graph(
        &self,
        include_retired: bool,
        include_archived: bool,
        project_contexts: &HashMap<String, std::path::PathBuf>,
        anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> anyhow::Result<Value> {
        self.inner
            .export_graph(
                include_retired,
                include_archived,
                project_contexts,
                anchor_override,
            )
            .await
    }
    async fn increment_access_count(&self, ns: &str, id: &str) -> anyhow::Result<()> {
        self.inner.increment_access_count(ns, id).await
    }
    async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
        self.inner.export_database(dir).await
    }
    async fn checkpoint(&self) -> anyhow::Result<()> {
        self.inner.checkpoint().await
    }
    async fn list_marked_registry_rows(
        &self,
        ns: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.inner.list_marked_registry_rows(ns, limit).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_failed_lookup_still_creates_once_with_the_fixed_message() {
    let inner = store_with_namespace("MyProj").await;
    create(
        &inner,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let store: Arc<dyn VectorStore> = Arc::new(LookupFailingStore {
        inner: inner.clone(),
    });
    let reply = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work again"}),
    )
    .await;
    assert_eq!(reply["created"], json!(true), "{reply}");
    assert_eq!(
        reply["similar_tasks_error"],
        json!(similar_tasks::LOOKUP_FAILED),
        "{reply}"
    );
    assert!(reply.get("similar_tasks").is_none(), "{reply}");
    assert_eq!(task_count(&inner).await, 2, "exactly one new row");
}

#[tokio::test]
async fn a_task_the_caller_cannot_read_never_holds_back() {
    let store = store_with_namespace("MyProj").await;
    let first = create(
        &store,
        json!({"namespace": "MyProj", "title": "alpha work"}),
    )
    .await;
    let first_id = first["id"].as_str().unwrap().to_string();
    let (vector, mut payload) = store.get("MyProj", &first_id).await.unwrap().unwrap();
    payload.metadata["visible_to"] = json!(["alice"]);
    store
        .upsert("MyProj", &first_id, vector, payload)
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
    assert_eq!(bob["created"], json!(true), "{bob}");
    assert!(!bob.to_string().contains(&first_id), "{bob}");
    // alice reads the first task; bob's new copy is near it too.
    assert_eq!(alice["created"], json!(false), "{alice}");
    let held: Vec<&str> = alice["similar_tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["id"].as_str())
        .collect();
    assert!(held.contains(&first_id.as_str()), "{alice}");
}

/// A held create records nothing as delivered: the next create in the same
/// session still receives every seeded memory.
#[tokio::test]
async fn a_held_reply_records_nothing_as_delivered() {
    let store = once_store().await;
    let ledger = started_ledger();
    let call = |args: Value| {
        let store = store.clone();
        let ledger = ledger.clone();
        async move {
            let reply = task_create_with_delivery(args, measured(), store, &ledger).await;
            serde_json::from_str::<Value>(&reply).unwrap_or_else(|_| json!({ "raw": reply }))
        }
    };
    let first =
        call(json!({"namespace": "OnceNs", "title": "alpha work", "include_context": false})).await;
    assert_eq!(first["created"], json!(true), "{first}");
    let held =
        call(json!({"namespace": "OnceNs", "title": "alpha work again", "session_id": SESSION_S1}))
            .await;
    assert_eq!(held["created"], json!(false), "{held}");
    let next =
        call(json!({"namespace": "OnceNs", "title": "beta work", "session_id": SESSION_S1})).await;
    assert_eq!(next["created"], json!(true), "{next}");
    assert_eq!(sent_and_held(&next), (BOTH.to_vec(), vec![]), "{next}");
}
