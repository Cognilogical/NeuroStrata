//! Regression tests for the P2 finding: when a memory mutation succeeds but
//! `bus.emit_checked` fails, the handler must still refresh
//! `.NeuroStrata/active_session.json`. The refresh replaces the rules an older
//! daemon left there with the project's current public ones.

use super::*;
use crate::events::ThalamicBus;
use crate::handlers::archive_memory::{archive_memory, ArchiveOutcome};
use crate::traits::{Embedder, VectorStore};
use std::sync::Arc;

/// A deterministic embedder whose vectors differ for different texts.
struct StubEmbedder;

#[async_trait::async_trait]
impl Embedder for StubEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let mut vector = vec![0.0f32; 4];
        for (index, byte) in text.bytes().enumerate() {
            vector[index % 4] += byte as f32;
        }
        for (i, x) in vector.iter_mut().enumerate() {
            *x += (i as f32 + 1.0) * 0.001;
        }
        Ok(vector)
    }
    fn dimensions(&self) -> usize {
        4
    }
}

/// Create a temporary git-initialized directory used as the project root.
fn git_checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::process::Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(dir.path())
        .status()
        .expect("git init failed");
    dir
}

/// Build a LadybugStore in a temporary directory and initialise the given namespace.
async fn make_store(namespace: &str) -> (Arc<dyn VectorStore>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("open temp database"),
    );
    store.init(namespace).await.expect("init namespace");
    (store, dir)
}

/// Seed a row in the given store with the given metadata.
async fn seed_row(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    content: &str,
    metadata: serde_json::Value,
) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let vector = StubEmbedder.embed(content).await.unwrap();
    store
        .upsert(
            namespace,
            &id,
            vector,
            MemoryPayload {
                content: content.to_string(),
                user_id: "kenton".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata,
            },
        )
        .await
        .expect("seed rule");
    id
}

/// Seed a pinned rule (metadata: `{pinned: true}`) in the given store.
async fn seed_pinned_rule(store: &Arc<dyn VectorStore>, namespace: &str, content: &str) -> String {
    seed_row(
        store,
        namespace,
        content,
        serde_json::json!({ "pinned": true }),
    )
    .await
}

/// Return a `ThalamicBus` whose `emit_checked` fails the durable delivery
/// check (mesh durability required, no outbox).
fn make_failing_bus() -> Arc<ThalamicBus> {
    let bus = Arc::new(ThalamicBus::new(4));
    bus.expect_mesh_durability();
    bus
}

fn session_path(root: &std::path::Path) -> std::path::PathBuf {
    root.join(".NeuroStrata").join("active_session.json")
}

/// A session file as an older daemon left it, with a rule in it.
fn put_old_session_file(root: &std::path::Path) {
    std::fs::create_dir_all(root.join(".NeuroStrata")).unwrap();
    let file = serde_json::json!({
        "namespace": "probe", "golden_rules": ["OLD RULE LINE"], "a_later_field": 7
    });
    std::fs::write(session_path(root), file.to_string()).unwrap();
}

/// The file was written anew and its rules hold `present` and not `absent`.
fn assert_refreshed(root: &std::path::Path, present: &str, absent: &str) {
    let text = std::fs::read_to_string(session_path(root)).unwrap();
    let file: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(file["updated_at"].is_string(), "not refreshed: {text}");
    let rules = file["golden_rules"].to_string();
    assert!(rules.contains(present), "{text}");
    assert!(!rules.contains(absent), "{text}");
    assert!(!text.contains("OLD RULE LINE"), "{text}");
    assert_eq!(file["a_later_field"], 7, "{text}");
}

/// add_memory path: store mutation succeeds, emit_checked fails, and
/// the session file is still refreshed.
#[tokio::test]
async fn add_memory_durable_event_failure_still_refreshes_session_file() {
    let root = git_checkout();
    put_old_session_file(root.path());
    let root_path = root.path().to_path_buf();

    let (store, _store_dir) = make_store("probe").await;
    let _id = seed_pinned_rule(&store, "probe", "ALWAYS: test golden").await;
    let bus = make_failing_bus();

    let reply = with_authenticated_principal_for_test(
        "stranger",
        handle_add_memory(
            serde_json::json!({
                "content": "a fresh unique rule",
                "namespace": "probe",
                "memory_type": "rule",
                "project_root": root_path.to_string_lossy(),
            }),
            Arc::new(StubEmbedder),
            store,
            None,
            bus,
        ),
    )
    .await;

    assert!(
        reply.contains("durable event record failed"),
        "expected the durable-event failure message, got: {reply}"
    );
    // The added memory is not pinned, so it is no Golden Rule.
    assert_refreshed(&root_path, "ALWAYS: test golden", "a fresh unique rule");
}

/// supersede_memory path: both rows are stored, emit_checked fails, and
/// the session file is still refreshed.
#[tokio::test]
async fn supersede_memory_durable_event_failure_still_refreshes_session_file() {
    let root = git_checkout();
    put_old_session_file(root.path());

    let (store, _store_dir) = make_store("probe").await;
    seed_pinned_rule(&store, "probe", "ALWAYS: test golden").await;
    let victim_id = seed_pinned_rule(&store, "probe", "a victim rule").await;
    let bus = make_failing_bus();

    let reply = with_authenticated_principal_for_test(
        "stranger",
        handle_supersede_memory(
            serde_json::json!({
                "id": victim_id,
                "content": "updated supersede text",
                "namespace": "probe",
                "project_root": root.path().to_string_lossy(),
            }),
            Arc::new(StubEmbedder),
            store,
            bus,
        ),
    )
    .await;

    assert!(
        reply.contains("durable event record failed"),
        "expected the durable-event failure message, got: {reply}"
    );
    assert_refreshed(root.path(), "ALWAYS: test golden", "a victim rule");
}

/// archive_memory path: the tombstone is stored, emit_checked fails, and
/// the session file is still refreshed.
#[tokio::test]
async fn archive_memory_durable_event_failure_still_refreshes_session_file() {
    let root = git_checkout();
    put_old_session_file(root.path());

    let (store, _store_dir) = make_store("probe").await;
    seed_pinned_rule(&store, "probe", "ALWAYS: test golden").await;
    let victim_id = seed_pinned_rule(&store, "probe", "a victim rule").await;
    let bus = make_failing_bus();

    let outcome = archive_memory(
        serde_json::json!({
            "id": victim_id,
            "namespace": "probe",
            "project_root": root.path().to_string_lossy(),
        }),
        store,
        bus,
    )
    .await;

    match outcome {
        ArchiveOutcome::Failed(msg) => {
            assert!(
                msg.contains("durable event record failed"),
                "expected the durable-event failure message, got: {msg}"
            );
        }
        other => panic!("expected Failed outcome, got {other:?}"),
    }
    assert_refreshed(root.path(), "ALWAYS: test golden", "a victim rule");
}
