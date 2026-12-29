//! `neurostrata_context_plan` through the handler: the plan's shape, and
//! search hits that hold only rows the caller may read.

use super::*;

struct StubEmbedder;

#[async_trait::async_trait]
impl Embedder for StubEmbedder {
    async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
        Ok(vec![0.5, 0.25, 0.125, 0.0625])
    }
    fn dimensions(&self) -> usize {
        4
    }
}

fn fact(content: &str, user_id: &str, metadata: Value) -> MemoryPayload {
    MemoryPayload {
        content: content.to_string(),
        user_id: user_id.to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

/// An alice-only fact owned by kenton is in alice's plan and not in bob's;
/// the public control fact is in both, so bob's plan is not empty by accident.
#[tokio::test]
async fn context_plan_search_hits_follow_the_callers_read_access() {
    let ns = "PlanReaderNs";
    let dir = std::env::temp_dir().join(format!("ns-plan-reader-{}", uuid::Uuid::new_v4()));
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
    );
    store.init(ns).await.expect("create the schema");
    let vector = StubEmbedder.embed("").await.unwrap();
    let rows = [
        (
            "alice-only-fact",
            fact(
                "ALICE_ONLY_SECRET deploy window",
                "kenton",
                serde_json::json!({ "visible_to": ["alice"] }),
            ),
        ),
        (
            "public-plan-fact",
            fact("public deploy window", "tester", serde_json::json!({})),
        ),
    ];
    for (id, payload) in rows {
        store.upsert(ns, id, vector.clone(), payload).await.unwrap();
    }
    let args = serde_json::json!({
        "namespace": ns,
        "query": "deploy window",
        "max_items": 10,
    });
    for (principal, sees) in [("bob", false), ("alice", true)] {
        let plan = with_authenticated_principal_for_test(
            principal,
            handle_context_plan(&args, Arc::new(StubEmbedder), store.clone()),
        )
        .await;
        assert!(plan.contains("public-plan-fact"), "{principal}: {plan}");
        for needle in ["alice-only-fact", "ALICE_ONLY_SECRET"] {
            assert_eq!(
                plan.contains(needle),
                sees,
                "{principal}: {needle} in {plan}"
            );
        }
    }
}

/// On a store other than LadybugDB the read check runs before the page is
/// cut: with one slot, an alice-only fact ranked first leaves bob the public
/// fact ranked second instead of an empty plan.
#[tokio::test]
async fn context_plan_on_another_store_fills_its_page_with_rows_the_caller_may_read() {
    let ns = "PlanReaderMockNs";
    let store: Arc<dyn VectorStore> = Arc::new(crate::guard::testkit::MockStore::new());
    let vector = StubEmbedder.embed("").await.unwrap();
    // The mock store ranks rows in the order they were written.
    let rows = [
        (
            "alice-only-fact",
            fact(
                "ALICE_ONLY_SECRET deploy window",
                "kenton",
                serde_json::json!({ "visible_to": ["alice"] }),
            ),
        ),
        (
            "public-plan-fact",
            fact("public deploy window", "tester", serde_json::json!({})),
        ),
    ];
    for (id, payload) in rows {
        store.upsert(ns, id, vector.clone(), payload).await.unwrap();
    }
    let args = serde_json::json!({
        "namespace": ns,
        "query": "deploy window",
        "max_items": 1,
    });
    let plan = with_authenticated_principal_for_test(
        "bob",
        handle_context_plan(&args, Arc::new(StubEmbedder), store.clone()),
    )
    .await;
    assert!(plan.contains("public-plan-fact"), "{plan}");
    assert!(!plan.contains("ALICE_ONLY_SECRET"), "{plan}");
}

/// A store that hands back rows the caller may not read: the plan checks
/// each hit itself, so bob's plan leaves the alice-only fact out and
/// alice's keeps it.
#[tokio::test]
async fn context_plan_checks_reads_on_rows_a_store_hands_back_unchecked() {
    let ns = "PlanReaderUncheckedNs";
    let mock = Arc::new(crate::guard::testkit::MockStore::new());
    mock.set_search_ignores_reader(true);
    let store: Arc<dyn VectorStore> = mock;
    let vector = StubEmbedder.embed("").await.unwrap();
    for (id, payload) in [
        (
            "alice-only-fact",
            fact(
                "ALICE_ONLY_SECRET deploy window",
                "kenton",
                serde_json::json!({ "visible_to": ["alice"] }),
            ),
        ),
        (
            "public-plan-fact",
            fact("public deploy window", "tester", serde_json::json!({})),
        ),
    ] {
        store.upsert(ns, id, vector.clone(), payload).await.unwrap();
    }
    let args = serde_json::json!({ "namespace": ns, "query": "deploy window", "max_items": 10 });
    for (principal, sees) in [("bob", false), ("alice", true)] {
        let plan = with_authenticated_principal_for_test(
            principal,
            handle_context_plan(&args, Arc::new(StubEmbedder), store.clone()),
        )
        .await;
        assert!(plan.contains("public-plan-fact"), "{principal}: {plan}");
        assert_eq!(
            plan.contains("ALICE_ONLY_SECRET"),
            sees,
            "{principal}: {plan}"
        );
    }
}

#[tokio::test]
async fn test_handle_context_plan_returns_budgeted_plan() {
    use crate::context::model::{ContextPlan, Degradation, CONTEXT_PLAN_SCHEMA_VERSION};
    let args_json =
        serde_json::json!({"namespace":"test","max_items":2,"format":"json","query":"test"});
    let embedder = Arc::new(StubEmbedder);
    let dir = tempfile::tempdir().expect("temp dir");
    let store: Arc<dyn crate::traits::VectorStore> =
        Arc::new(crate::store::LadybugStore::for_testing(dir.path().join("db"), 4).expect("open"));
    store.init("test").await.unwrap();
    let seed = vec![0.1f32; 4];
    store
        .upsert(
            "test",
            "plan-seed",
            seed,
            crate::traits::MemoryPayload {
                content: "SHACL validation".to_string(),
                user_id: "test".to_string(),
                memory_type: "fact".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: serde_json::json!({}),
            },
        )
        .await
        .expect("insert seed");
    let result_json = handle_context_plan(&args_json, embedder.clone(), store.clone()).await;
    let plan: ContextPlan = serde_json::from_str(&result_json).expect("json parses");
    assert_eq!(plan.schema_version, CONTEXT_PLAN_SCHEMA_VERSION);
    assert!(plan.event_id.contains("context-plan") || plan.event_id == "context-plan");
    assert_eq!(plan.degradation, Degradation::Supported);
    let val: serde_json::Value = serde_json::from_str(&result_json).unwrap();
    assert!(!val["items"].as_array().unwrap().is_empty());
    // Text format
    let args_text = serde_json::json!({"namespace":"test","format":"text"});
    let text_result = handle_context_plan(&args_text, embedder.clone(), store.clone()).await;
    assert!(text_result.contains("context-plan") || text_result.contains("(no items)"));
}

/// The rows found through `files` follow the caller's read access too: an
/// alice-only rule that governs the file is in alice's plan and neither sent
/// nor listed in bob's; a public rule that governs it is in both.
#[tokio::test]
async fn context_plan_file_rows_follow_the_callers_read_access() {
    let ns = "PlanFileReaderNs";
    let tmp = tempfile::tempdir().expect("temp dir");
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(tmp.path().join("db"), 4)
            .expect("open temp database"),
    );
    store.init(ns).await.expect("create the schema");
    let root = tmp.path().join("repo");
    std::fs::create_dir_all(root.join(".git")).expect("repo .git");
    std::fs::create_dir_all(root.join("src")).expect("repo src");
    let file = root.join("src").join("lib.rs");
    std::fs::write(&file, "// lib").expect("write file");
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    crate::registry::cache_project_root(&store, Some(&emb), ns, &root.to_string_lossy()).await;
    let rule = |content: &str, metadata: Value| MemoryPayload {
        memory_type: "rule".to_string(),
        ..fact(content, "kenton", metadata)
    };
    let rows = [
        (
            "alice-only-file-rule",
            rule(
                "ALICE_ONLY_FILE_SECRET",
                serde_json::json!({ "governs": ["src/lib.rs"], "visible_to": ["alice"] }),
            ),
        ),
        (
            "public-file-rule",
            rule(
                "public file rule",
                serde_json::json!({ "governs": ["src/lib.rs"] }),
            ),
        ),
    ];
    for (id, payload) in rows {
        store.upsert(ns, id, vec![0.0; 4], payload).await.unwrap();
    }
    let args = serde_json::json!({
        "namespace": ns,
        "files": [file.to_string_lossy()],
        "max_items": 20,
    });
    for (principal, sees) in [("bob", false), ("alice", true)] {
        let plan = with_authenticated_principal_for_test(
            principal,
            handle_context_plan(&args, emb.clone(), store.clone()),
        )
        .await;
        assert!(plan.contains("public-file-rule"), "{principal}: {plan}");
        for needle in ["alice-only-file-rule", "ALICE_ONLY_FILE_SECRET"] {
            assert_eq!(
                plan.contains(needle),
                sees,
                "{principal}: {needle} in {plan}"
            );
        }
    }
}

/// A public row in `global` with the same id as a restricted file rule does
/// not let the restricted rule through: any row of that id the caller may
/// not read keeps it out. The default store keys rows by id alone, so such a
/// pair exists only in a custom store, as the test store allows.
#[tokio::test]
async fn a_public_global_row_with_the_same_id_does_not_admit_a_restricted_file_rule() {
    let ns = "PlanFileSameIdNs";
    let store: Arc<dyn VectorStore> = Arc::new(crate::guard::testkit::MockStore::new());
    let restricted = fact(
        "ALICE_ONLY_SAME_ID_SECRET",
        "kenton",
        serde_json::json!({ "visible_to": ["alice"] }),
    );
    let public = fact("public global copy", "kenton", serde_json::json!({}));
    store
        .upsert(ns, "same-id", vec![0.0; 4], restricted)
        .await
        .unwrap();
    store
        .upsert("global", "same-id", vec![0.0; 4], public.clone())
        .await
        .unwrap();
    store
        .upsert("global", "public-only", vec![0.0; 4], public)
        .await
        .unwrap();
    let ids = vec!["same-id".to_string(), "public-only".to_string()];
    let bob = readable_file_hit_rows(&store, ns, &ids, "bob")
        .await
        .unwrap();
    assert_eq!(
        bob.keys().collect::<Vec<_>>(),
        vec!["public-only"],
        "{bob:?}"
    );
    let alice = readable_file_hit_rows(&store, ns, &ids, "alice")
        .await
        .unwrap();
    assert_eq!(alice.len(), 2, "{alice:?}");
}

/// A file hit is shown as the read check read it: when a restricted rule is
/// made public with new text between the lookup and the check, the caller
/// gets the new public text, never the restricted text the lookup copied.
#[test]
fn a_file_hit_is_shown_as_the_read_check_read_it() {
    let hit = crate::graph_read::memories_for_file::MemoryHit {
        id: "r".to_string(),
        memory_type: "rule".to_string(),
        content: "RESTRICTED_OLD_TEXT".to_string(),
        match_kind: crate::graph_read::memories_for_file::GraphMatchKind::Related,
        access_count: 0,
        explanation: String::new(),
        metadata: serde_json::json!({ "visible_to": ["alice"] }),
        conceptual_bridges: Vec::new(),
        linked_files: 0,
    };
    let checked = fact("public new text", "kenton", serde_json::json!({}));
    let shown = hit_as_checked(hit, &checked);
    assert_eq!(shown.content, "public new text");
    assert_eq!(shown.memory_type, "fact");
    assert_eq!(shown.metadata, serde_json::json!({}));
}
