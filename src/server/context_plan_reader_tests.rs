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

/// A store with one repo file, `src/lib.rs`, and the rules `rows`, upserted
/// into `ns`.
async fn file_rule_fixture(
    ns: &str,
    rows: Vec<(&str, &str, Value)>,
) -> (
    tempfile::TempDir,
    Arc<dyn VectorStore>,
    Arc<dyn Embedder>,
    String,
) {
    let tmp = tempfile::tempdir().expect("temp dir");
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(tmp.path().join("db"), 4)
            .expect("open temp database"),
    );
    store.init(ns).await.expect("create the schema");
    store
        .init("global")
        .await
        .expect("create the global schema");
    let root = tmp.path().join("repo");
    std::fs::create_dir_all(root.join(".git")).expect("repo .git");
    std::fs::create_dir_all(root.join("src")).expect("repo src");
    let file = root.join("src").join("lib.rs");
    std::fs::write(&file, "// lib").expect("write file");
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    crate::registry::cache_project_root(&store, Some(&emb), ns, &root.to_string_lossy()).await;
    for (id, content, metadata) in rows {
        let payload = MemoryPayload {
            memory_type: "rule".to_string(),
            ..fact(content, "kenton", metadata)
        };
        store.upsert(ns, id, vec![0.0; 4], payload).await.unwrap();
    }
    (tmp, store, emb, file.to_string_lossy().into_owned())
}

/// The `file_touch` trigger, which harness plugins send when a file is
/// touched, applies the same read check to the rows it finds.
#[tokio::test]
async fn file_touch_plan_rows_follow_the_callers_read_access() {
    let ns = "PlanTouchReaderNs";
    let (_tmp, store, _emb, file) = file_rule_fixture(
        ns,
        vec![
            (
                "alice-only-touch-rule",
                "ALICE_ONLY_TOUCH_SECRET",
                serde_json::json!({ "governs": ["src/lib.rs"], "visible_to": ["alice"] }),
            ),
            (
                "public-touch-rule",
                "public touch rule",
                serde_json::json!({ "governs": ["src/lib.rs"] }),
            ),
        ],
    )
    .await;
    let args = serde_json::json!({
        "namespace": ns,
        "trigger": "file_touch",
        "files": [file],
    });
    let ledger = crate::context::delivered::DeliveredLedger::default();
    for (principal, sees) in [("bob", false), ("alice", true)] {
        let reply = with_authenticated_principal_for_test(
            principal,
            file_touch_plan(&args, &store, &ledger),
        )
        .await;
        assert!(reply.contains("public-touch-rule"), "{principal}: {reply}");
        for needle in ["alice-only-touch-rule", "ALICE_ONLY_TOUCH_SECRET"] {
            assert_eq!(
                reply.contains(needle),
                sees,
                "{principal}: {needle} in {reply}"
            );
        }
    }
}

/// A public row in `global` with the same id as a restricted file rule does
/// not let the restricted rule through: any row of that id the caller may
/// not read keeps it out. An ordinary write refuses such a collision, so the
/// global copy is written directly, as an import that kept the id might.
#[tokio::test]
async fn a_public_global_row_with_the_same_id_does_not_admit_a_restricted_file_rule() {
    let ns = "PlanFileSameIdNs";
    let (_tmp, store, emb, file) = file_rule_fixture(
        ns,
        vec![(
            "same-id-0",
            "ALICE_ONLY_SAME_ID_SECRET",
            serde_json::json!({ "governs": ["src/lib.rs"], "visible_to": ["alice"] }),
        )],
    )
    .await;
    let lb = crate::traits::VectorStore::as_any(store.as_ref())
        .downcast_ref::<crate::store::ladybug::LadybugStore>()
        .unwrap();
    lb.create_rows_for_test(
        "global",
        "same-id",
        1,
        &[0.0; 4],
        &fact("public global copy", "kenton", serde_json::json!({})),
    )
    .await
    .unwrap();
    let both = store
        .get_many(&[ns, "global"], &["same-id-0".to_string()])
        .await
        .unwrap();
    assert_eq!(both.len(), 2, "{both:?}");
    let plan_args = serde_json::json!({ "namespace": ns, "files": [file], "max_items": 20 });
    let plan = with_authenticated_principal_for_test(
        "bob",
        handle_context_plan(&plan_args, emb.clone(), store.clone()),
    )
    .await;
    assert!(!plan.contains("ALICE_ONLY_SAME_ID_SECRET"), "{plan}");
    let touch_args =
        serde_json::json!({ "namespace": ns, "trigger": "file_touch", "files": [file] });
    let ledger = crate::context::delivered::DeliveredLedger::default();
    let reply =
        with_authenticated_principal_for_test("bob", file_touch_plan(&touch_args, &store, &ledger))
            .await;
    assert!(!reply.contains("ALICE_ONLY_SAME_ID_SECRET"), "{reply}");
    let alice = with_authenticated_principal_for_test(
        "alice",
        handle_context_plan(&plan_args, emb.clone(), store.clone()),
    )
    .await;
    assert!(alice.contains("ALICE_ONLY_SAME_ID_SECRET"), "{alice}");
}
