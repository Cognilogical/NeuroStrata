use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use crate::traits::memory_vocabulary;
use serde_json::json;

/// P2-3: vault provenance stamps are stripped at the store boundary for
/// ordinary writers, preserved for the trusted vault importer and for
/// updates to a row that is already vault-owned.
#[tokio::test]
async fn upsert_strips_caller_vault_stamps_but_preserves_importer_and_vault_rows() {
    let store = retired_test_store().await;
    let payload = |agent: Option<&str>| MemoryPayload {
        content: "stamped row".to_string(),
        user_id: "agent".to_string(),
        memory_type: "fact".to_string(),
        agent_name: agent.map(str::to_string),
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({ "vault_source": true, "exact_edge_targets": true }),
    };
    // An ordinary writer cannot mint vault provenance.
    store
        .upsert(
            "probe",
            "forged-vault",
            vec![1.0, 0.0, 0.0, 0.0],
            payload(None),
        )
        .await
        .unwrap();
    let (_, p) = store.get("probe", "forged-vault").await.unwrap().unwrap();
    assert!(
        p.metadata.get("vault_source").is_none() && p.metadata.get("exact_edge_targets").is_none(),
        "caller stamps must be stripped at the store boundary: {:?}",
        p.metadata
    );
    // F0547: spoofed importer agent_name alone must NOT keep stamps.
    store
        .upsert(
            "probe",
            "spoofed-agent",
            vec![1.0, 0.0, 0.0, 0.0],
            payload(Some(VAULT_IMPORTER_AGENT)),
        )
        .await
        .unwrap();
    let (_, p) = store.get("probe", "spoofed-agent").await.unwrap().unwrap();
    assert!(
        p.metadata.get("vault_source").is_none() && p.metadata.get("exact_edge_targets").is_none(),
        "agent_name string must not be trusted (F0547): {:?}",
        p.metadata
    );

    // Trusted internal vault import marker keeps stamps.
    let mut trusted = payload(None);
    trusted
        .metadata
        .as_object_mut()
        .unwrap()
        .insert(TRUSTED_VAULT_IMPORT_MARKER.to_string(), json!(true));
    store
        .upsert("probe", "imported-vault", vec![1.0, 0.0, 0.0, 0.0], trusted)
        .await
        .unwrap();
    let (_, p) = store.get("probe", "imported-vault").await.unwrap().unwrap();
    assert_eq!(
        p.metadata.get("vault_source"),
        Some(&json!(true)),
        "{:?}",
        p.metadata
    );
    assert_eq!(
        p.metadata.get("exact_edge_targets"),
        Some(&json!(true)),
        "{:?}",
        p.metadata
    );
    assert!(
        p.metadata.get(TRUSTED_VAULT_IMPORT_MARKER).is_none(),
        "marker must not persist: {:?}",
        p.metadata
    );
    // An ordinary update to an already-vault row preserves provenance.
    // F0548: existing-row vault_source must not launder provenance on a
    // non-trusted write; next write strips.
    store
        .upsert(
            "probe",
            "imported-vault",
            vec![1.0, 0.0, 0.0, 0.0],
            payload(None),
        )
        .await
        .unwrap();
    let (_, p) = store.get("probe", "imported-vault").await.unwrap().unwrap();
    assert!(
        p.metadata.get("vault_source").is_none() && p.metadata.get("exact_edge_targets").is_none(),
        "F0548: non-trusted update must strip laundered vault provenance: {:?}",
        p.metadata
    );
}

/// F0549: legacy exact-only vault row shape is explicit and never treated as
/// trusted provenance; sync/normalize/store boundary strips it on non-trusted write.
#[tokio::test]
async fn f0549_legacy_exact_only_row_is_explicit_and_not_trusted_provenance() {
    let legacy = serde_json::json!({"exact_edge_targets": true, "related_to": ["x"]});
    assert!(is_legacy_exact_only_vault_row(&legacy));
    assert!(!has_exact_edge_targets(&legacy));

    let store = retired_test_store().await;
    let p = retired_test_payload("fact", "agent", legacy.clone());
    store
        .upsert("probe", "legacy-exact", vec![1.0, 0.0, 0.0, 0.0], p)
        .await
        .unwrap();
    let (_, got) = store.get("probe", "legacy-exact").await.unwrap().unwrap();
    assert!(
        got.metadata.get("exact_edge_targets").is_none(),
        "legacy exact-only stamp must be stripped on non-trusted write: {:?}",
        got.metadata
    );
    assert!(got.metadata.get("vault_source").is_none());

    // Trusted internal import marker may carry exact+vault provenance.
    let trusted = retired_test_payload(
        "fact",
        "agent",
        serde_json::json!({"exact_edge_targets": true, "vault_source": true, "_ns_trusted_vault_import": true}),
    );
    store
        .upsert("probe", "trusted-exact", vec![1.0, 0.0, 0.0, 0.0], trusted)
        .await
        .unwrap();
    let (_, got2) = store.get("probe", "trusted-exact").await.unwrap().unwrap();
    assert_eq!(
        got2.metadata.get("exact_edge_targets"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        got2.metadata.get("vault_source"),
        Some(&serde_json::json!(true))
    );
    assert!(got2.metadata.get("_ns_trusted_vault_import").is_none());
}

/// Task 2: TaskStore and OntologyStore round-trip against a temporary
/// LadybugStore, plus vocabulary acceptance for the new `data_pointer`
/// memory type. `data_pointer` is private: it is never in
/// `SHAREABLE_MEMORY_TYPES`, so a row of that type is a local pointer
/// record and never crosses SynapticMesh.
#[tokio::test]
async fn task_store_and_ontology_store_round_trip_and_data_pointer_is_accepted() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("traits.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();

    // --- Vocabulary acceptance: `data_pointer` parses and is private.
    let vocab = memory_vocabulary();
    let types = vocab["memory_types"].as_object().unwrap();
    assert!(
        types.contains_key("data_pointer"),
        "the vocabulary must declare the data_pointer memory type"
    );
    assert!(
        !types["data_pointer"]["structural"].as_bool().unwrap(),
        "data_pointer is non-structural"
    );

    // --- TaskStore: write a task row and an extracted memory.
    let task_payload = retired_test_payload("task", "agent", json!({}));
    store
        .upsert("probe", "task-1", vec![0.0; 4], task_payload.clone())
        .await
        .unwrap();

    let lesson_payload =
        retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] }));
    store
        .upsert("probe", "lesson-1", vec![0.0; 4], lesson_payload)
        .await
        .unwrap();

    // The count is exact, not a substring match over metadata text: a row
    // that only mentions the task id in another field is not an extraction.
    store
        .upsert(
            "probe",
            "mention-only",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({ "related_to": ["task-1"] })),
        )
        .await
        .unwrap();
    // An array naming the task among others still counts.
    store
        .upsert(
            "probe",
            "lesson-multi",
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "extracted_from": ["other-task", "task-1"] }),
            ),
        )
        .await
        .unwrap();
    // Retired rows do not count, whether expired or superseded.
    store
        .upsert(
            "probe",
            "lesson-expired",
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "extracted_from": ["task-1"], "valid_to": 1 }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "lesson-superseded",
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "extracted_from": ["task-1"], "superseded_by": "lesson-1" }),
            ),
        )
        .await
        .unwrap();

    let load = TaskStore::load_task_row(&store, "probe", "task-1")
        .await
        .expect("load_task_row");
    assert!(load.is_some(), "load_task_row finds the task");
    assert_eq!(load.as_ref().unwrap().memory_type, "task");
    assert!(
        TaskStore::load_task_row(&store, "probe", "missing-task")
            .await
            .unwrap()
            .is_none(),
        "load_task_row returns None for a missing task"
    );

    let rows = TaskStore::list_task_rows(&store, "probe")
        .await
        .expect("list_task_rows");
    assert_eq!(rows.len(), 1, "list_task_rows returns only task rows");
    assert_eq!(rows[0].id, "task-1");

    // The task row itself is excluded from the extraction count: only the
    // live rows naming task-1 in an `metadata.extracted_from` array count
    // (lesson-1 and lesson-multi).
    assert_eq!(
        TaskStore::count_extracted_memories_for_task(&store, "probe", "task-1")
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        TaskStore::count_extracted_memories_for_task(&store, "probe", "missing-task")
            .await
            .unwrap(),
        0
    );

    // --- OntologyStore: typed listing and scoped writes.
    let concept_payload = retired_test_payload("concept", "agent", json!({}));
    store
        .upsert("probe", "concept-1", vec![0.0; 4], concept_payload.clone())
        .await
        .unwrap();

    let listed = OntologyStore::list_memories_by_types(&store, "probe", &["concept", "task"])
        .await
        .expect("list_memories_by_types");
    let ids: std::collections::HashSet<String> = listed.iter().map(|(id, _)| id.clone()).collect();
    assert!(ids.contains("concept-1"), "concept-1 is listed");
    assert!(ids.contains("task-1"), "task-1 is listed");
    assert!(
        !ids.contains("lesson-1"),
        "lesson-1 is filtered out by type"
    );
    assert!(
        OntologyStore::list_memories_by_types(&store, "probe", &[])
            .await
            .unwrap()
            .is_empty(),
        "an empty type list returns nothing"
    );

    let got = OntologyStore::get_memory_by_id(&store, "probe", "concept-1")
        .await
        .expect("get_memory_by_id");
    assert!(got.is_some(), "get_memory_by_id finds the concept");
    assert_eq!(got.as_ref().unwrap().memory_type, "concept");
    assert!(
        OntologyStore::get_memory_by_id(&store, "probe", "missing-concept")
            .await
            .unwrap()
            .is_none(),
        "get_memory_by_id returns None for a missing id"
    );

    // put_scoped_memory writes through the same upsert path.
    let mut put_payload = retired_test_payload("fact", "agent", json!({}));
    put_payload.content = "a put-scoped memory".to_string();
    OntologyStore::put_scoped_memory(&store, "probe", "put-1", &put_payload)
        .await
        .expect("put_scoped_memory");
    let put_back = OntologyStore::get_memory_by_id(&store, "probe", "put-1")
        .await
        .expect("read back put_scoped_memory")
        .expect("put_scoped_memory round-trips");
    assert_eq!(put_back.content, "a put-scoped memory");
    assert_eq!(put_back.memory_type, "fact");
}
