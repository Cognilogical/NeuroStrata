use super::*;
use crate::store::ladybug::tests::common::{
    PROBE_SOURCE, governs_edges_from, retired_test_payload, retired_test_store,
};
use serde_json::json;

/// A stub materialised for an unindexed file is retired once the real node
/// is ingested and published, so the placeholder never shadows the real
/// tree (finding 3).
#[tokio::test]
async fn ingesting_the_real_node_retires_its_stub() {
    let store = retired_test_store().await;

    // The rule names a file that is not yet ingested: a stub materialises.
    store
        .upsert(
            "probe",
            "rule",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({ "governs": ["src/not-ingested.rs"] }),
            ),
        )
        .await
        .unwrap();
    let stub_id = crate::parser::ingest::qualified_id("probe", "src/not-ingested.rs");
    assert!(
        store.get("probe", &stub_id).await.unwrap().is_some(),
        "the stub exists before ingestion"
    );

    // The real node arrives, staged and published as generation 1.
    let real_id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/not-ingested.rs");
    store
        .upsert(
            "probe",
            &real_id,
            vec![0.0; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .unwrap();

    store
        .relink_edges("probe", PROBE_SOURCE)
        .await
        .expect("relink");

    assert!(
        store.get("probe", &stub_id).await.unwrap().is_none(),
        "the stub is retired once the real node is ingested"
    );
    assert!(
        store.get("probe", &real_id).await.unwrap().is_some(),
        "the real node remains"
    );
}

/// Ingestion qualifies node ids, and a rule names the file the way a human
/// writes it. The edge has to form when the rule is written, not only after
/// the next ingest happens to relink it.
#[tokio::test]
async fn a_rule_added_after_ingest_governs_the_file_it_names() {
    let store = retired_test_store().await;
    // Ingestion stages the file as a generation-scoped node and publishes
    // generation 1; the rule written afterwards names the bare path and must
    // attach to the published tree, not to a superseded one.
    let file_id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs");
    store
        .upsert(
            "probe",
            &file_id,
            vec![0.0; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "rule",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "governs": ["src/a.rs"] })),
        )
        .await
        .unwrap();

    assert_eq!(governs_edges_from(&store, "rule").await, 1);
}

#[tokio::test]
async fn an_ingested_node_is_not_moved() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "probe::src/a.rs",
            vec![0.0; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();

    assert_eq!(
        store
            .relocate("probe::src/a.rs", "probe", "other")
            .await
            .unwrap(),
        RelocateOutcome::Ingested
    );
    assert!(
        store
            .get("probe", "probe::src/a.rs")
            .await
            .unwrap()
            .is_some(),
        "and it stays where it was"
    );
    assert_eq!(
        store.relocate("missing", "probe", "other").await.unwrap(),
        RelocateOutcome::NotFound
    );
    assert_eq!(
        store.relocate("rule", "probe", "probe").await.unwrap(),
        RelocateOutcome::SameNamespace
    );
}
