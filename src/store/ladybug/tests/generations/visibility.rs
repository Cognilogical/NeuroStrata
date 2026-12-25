use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

/// List, generation summary, and the linked-files census must all report
/// a generation-pointer read error instead of filtering with an empty
/// snapshot that admits superseded or staged rows.
#[tokio::test]
async fn generation_readers_fail_closed_when_pointers_cannot_be_read() {
    let root = tempfile::tempdir().unwrap();
    let store =
        LadybugStore::for_testing(root.path().join("no-gen.lbug"), 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");
    store
        .write_with_deadline("dropping the pointers", |conn| {
            conn.query("DROP TABLE IngestGeneration")?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        store.list("probe", None, None).await.is_err(),
        "list must not skip generation filtering on read error"
    );
    assert!(
        store.generation_summary("probe", 1).await.is_err(),
        "generation summary must report a read error"
    );
    let census_err = store
        .with_conn(|conn| {
            let metadata = serde_json::json!({});
            let mut active_by_ns = std::collections::HashMap::new();
            census_target_key(
                CensusTarget {
                    target: "probe:1:foo",
                    target_ns: "probe",
                    location: "foo.rs",
                    target_type: "file",
                    metadata: &metadata,
                    active_by_ns: &mut active_by_ns,
                },
                conn,
                0,
            )
            .map(|_| ())
        })
        .await;
    assert!(
        census_err.is_err(),
        "linked-files census must not skip generation filtering on read error"
    );
    let sparql_err =
        crate::rdf::sparql::project_sparql_dataset_with_meta_async("probe", false, false, &store)
            .await;
    assert!(
        sparql_err.is_err(),
        "SPARQL projection must not skip generation filtering on read error"
    );
}

/// A superseded generation's rows are hidden from the read surfaces once a
/// later publish flips the source's active pointer, while the live rows
/// remain reachable. Exercises the source-scoped pointer and the
/// `list`/`export_graph` superseded filters directly (finding 6).
#[tokio::test]
async fn superseded_generations_are_hidden_from_list_and_export() {
    let store = retired_test_store().await;
    let zero = vec![0.0f32; 4];

    // Stage and publish generation 1 for source A.
    assert_eq!(
        store.begin_generation("probe", "source-a").await.unwrap(),
        1
    );
    let gen1_id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs");
    store
        .upsert(
            "probe",
            &gen1_id,
            zero.clone(),
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", "source-a", 1)
        .await
        .unwrap();
    assert_eq!(
        store.active_generation("probe", "source-a").await.unwrap(),
        1
    );

    // A second publish of the same source supersedes generation 1.
    assert_eq!(
        store.begin_generation("probe", "source-a").await.unwrap(),
        2
    );
    let gen2_id = crate::parser::ingest::generation_scoped_id("probe", 2, "src/a.rs");
    store
        .upsert(
            "probe",
            &gen2_id,
            zero.clone(),
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", "source-a", 2)
        .await
        .unwrap();
    assert_eq!(
        store.active_generation("probe", "source-a").await.unwrap(),
        2
    );

    // list: only the active generation's row is reachable.
    let listed = store.list("probe", None, None).await.unwrap();
    let listed_ids: Vec<String> = listed.into_iter().map(|r| r.id).collect();
    assert!(
        listed_ids.contains(&gen2_id),
        "the active generation is listed"
    );
    assert!(
        !listed_ids.contains(&gen1_id),
        "the superseded generation is not listed"
    );

    // export_graph: the same filter drops the superseded row.
    let graph = store
        .export_graph(false, false, &std::collections::HashMap::new(), None)
        .await
        .unwrap();
    let exported_ids: Vec<String> = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    assert!(
        exported_ids.iter().any(|id| id == &gen2_id),
        "the active generation is exported"
    );
    assert!(
        !exported_ids.iter().any(|id| id == &gen1_id),
        "the superseded generation is not exported"
    );
}

/// Wave 2.1 TDD: search excludes rows from superseded ingest generations
/// while preserving unscoped normative memories (rule/fact/decision/procedure)
/// and deduping by bare_id across generations (keep highest gen).
#[tokio::test]
async fn search_excludes_inactive_ingest_generations_and_preserves_normative_memories() {
    let store = retired_test_store().await;
    let zero = vec![0.0f32; 4];
    let query_vec = vec![1.1, 0.0, 0.0, 0.0];

    // Generation 1 for source-a: a code_ast row that will be superseded.
    assert_eq!(
        store.begin_generation("probe", "source-a").await.unwrap(),
        1
    );
    let gen1_id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs");
    store
        .upsert(
            "probe",
            &gen1_id,
            zero.clone(),
            retired_test_payload(
                "code_ast",
                "auto-ingestor",
                json!({ "source_key": "source-a" }),
            ),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", "source-a", 1)
        .await
        .unwrap();

    // Generation 2 for source-a: same bare_id, supersedes generation 1.
    assert_eq!(
        store.begin_generation("probe", "source-a").await.unwrap(),
        2
    );
    let gen2_id = crate::parser::ingest::generation_scoped_id("probe", 2, "src/a.rs");
    store
        .upsert(
            "probe",
            &gen2_id,
            zero.clone(),
            retired_test_payload(
                "code_ast",
                "auto-ingestor",
                json!({ "source_key": "source-a" }),
            ),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", "source-a", 2)
        .await
        .unwrap();

    // Unscoped normative memories (always reachable, no generation scope).
    store
        .upsert(
            "probe",
            "normative-rule",
            query_vec.clone(),
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "normative-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    // Search with limit >= 3 to trigger normative slot reservation.
    let results = store
        .search("probe", query_vec.clone(), 5, false, false)
        .await
        .unwrap();
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();

    // Active generation (gen 2) scoped row is present.
    assert!(
        ids.contains(&gen2_id.as_str()),
        "active generation row {gen2_id} should be in search results"
    );
    // Superseded generation (gen 1) scoped row is excluded.
    assert!(
        !ids.contains(&gen1_id.as_str()),
        "superseded generation row {gen1_id} should NOT be in search results"
    );
    // Unscoped normative memories are preserved.
    assert!(
        ids.contains(&"normative-rule"),
        "normative rule should be in search results"
    );
    assert!(
        ids.contains(&"normative-fact"),
        "normative fact should be in search results"
    );
    // Dedup by bare_id: only one version of src/a.rs appears.
    let a_rs_count = ids.iter().filter(|id| id.ends_with("src/a.rs")).count();
    assert_eq!(
        a_rs_count, 1,
        "exactly one generation of src/a.rs should appear (dedup by bare_id)"
    );

    // Normative slot reservation: the top 2 results are normative memories even if
    // extra active code_ast/doc_section rows match closer in raw vector distance.
    assert!(
        matches!(results[0].payload.memory_type.as_str(), "rule" | "fact"),
        "slot 0 reserved for normative memory, got {}",
        results[0].payload.memory_type
    );
    assert!(
        matches!(results[1].payload.memory_type.as_str(), "rule" | "fact"),
        "slot 1 reserved for normative memory, got {}",
        results[1].payload.memory_type
    );

    // Multi-source isolation in list() and search(): publish docs at gen 3 while
    // code_ast (source-a) stays at gen 2. A stale code_ast without source_key at
    // gen 3 must NOT pass simply because docs is at gen 3.
    let _ = store.begin_generation("probe", "docs").await.unwrap();
    store.publish_generation("probe", "docs", 3).await.unwrap();
    let stale_code_gen3 = crate::parser::ingest::generation_scoped_id("probe", 3, "src/stale.rs");
    store
        .upsert(
            "probe",
            &stale_code_gen3,
            query_vec.clone(),
            retired_test_payload("code_ast", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    let listed = store.list("probe", None, None).await.unwrap();
    let listed_ids: Vec<&str> = listed.iter().map(|r| r.id.as_str()).collect();
    assert!(
        listed_ids.contains(&gen2_id.as_str()),
        "list() keeps active code_ast generation 2"
    );
    assert!(
        !listed_ids.contains(&gen1_id.as_str()),
        "list() drops superseded generation 1"
    );
    assert!(
            !listed_ids.contains(&stale_code_gen3.as_str()),
            "list() drops code_ast without source_key whose gen (3) only matches docs, not max_code_gen (2)"
        );

    // Multi-source: source-b publishes generation 4. A code_ast row at gen 2
    // without source_key must NOT be dropped (it matches source-a's active gen
    // 2), and a code_ast row at gen 4 without source_key must be retained
    // (it matches source-b's active gen 4). Both must survive list().
    assert_eq!(
        store.begin_generation("probe", "source-b").await.unwrap(),
        4
    );
    let gen2_no_source_id =
        crate::parser::ingest::generation_scoped_id("probe", 2, "src/no-source-a.rs");
    store
        .upsert(
            "probe",
            &gen2_no_source_id,
            query_vec.clone(),
            retired_test_payload("code_ast", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    let gen4_no_source_id =
        crate::parser::ingest::generation_scoped_id("probe", 4, "src/no-source-b.rs");
    store
        .upsert(
            "probe",
            &gen4_no_source_id,
            query_vec.clone(),
            retired_test_payload("code_ast", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", "source-b", 4)
        .await
        .unwrap();
    let listed2 = store.list("probe", None, None).await.unwrap();
    let listed2_ids: Vec<&str> = listed2.iter().map(|r| r.id.as_str()).collect();
    assert!(
        listed2_ids.contains(&gen2_no_source_id.as_str()),
        "list() retains code_ast without source_key at gen 2 (matches source-a active gen 2)"
    );
    assert!(
        listed2_ids.contains(&gen4_no_source_id.as_str()),
        "list() retains code_ast without source_key at gen 4 (matches source-b active gen 4)"
    );
}
