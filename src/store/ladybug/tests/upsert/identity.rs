use super::*;
use crate::store::ladybug::tests::common::{
    retired_test_payload, retired_test_store, seed_foreign_prefixed_row,
};
use serde_json::json;

/// A non-numeric embedding cell is corruption: the reader refuses it
/// instead of returning a silently shorter vector.
#[test]
fn a_non_numeric_embedding_cell_is_an_error_not_a_truncated_vector() {
    let good = lbug::Value::Array(
        lbug::LogicalType::Any,
        vec![lbug::Value::Float(1.0), lbug::Value::Double(2.0)],
    );
    assert_eq!(
        vector_from_value(&good).expect("numeric cells"),
        vec![1.0f32, 2.0]
    );
    let corrupt = lbug::Value::Array(
        lbug::LogicalType::Any,
        vec![lbug::Value::Float(1.0), lbug::Value::Int64(2)],
    );
    assert!(vector_from_value(&corrupt).is_err());
}

/// R14: a memory id is globally unique, so upserting the same id into a
/// second namespace must be rejected instead of silently relocating the row.
#[tokio::test]
async fn upsert_rejects_cross_namespace_id_collision() {
    let store = retired_test_store().await;
    store
        .upsert(
            "ns-a",
            "shared-id",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .expect("first namespace owns the id");
    let err = store
        .upsert(
            "ns-b",
            "shared-id",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .expect_err("upserting the same id into another namespace must be rejected");
    assert!(
        err.to_string().contains("cross-namespace id collision"),
        "unexpected error: {err}"
    );
    // The original row stays intact in ns-a.
    let original = store.get("ns-a", "shared-id").await.expect("read ns-a row");
    assert!(original.is_some(), "original row must remain untouched");
}

#[tokio::test]
async fn upsert_canonicalizes_an_owned_prefix_and_updates_the_old_spelling_in_place() {
    let store = retired_test_store().await;
    let seeded = retired_test_payload("fact", "agent", json!({"marker": "old"}));
    // An earlier binary stored the row under a differently-cased prefix.
    seed_foreign_prefixed_row(&store, "probe", "Probe::row-1", &seeded).await;

    let report = store
        .upsert(
            "probe",
            "Probe::row-1",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({"marker": "new"})),
        )
        .await
        .expect("the owned raw spelling must stay updatable");
    assert_eq!(report.id, "Probe::row-1", "the existing row keeps its id");
    assert!(
        store.get("probe", "probe::row-1").await.unwrap().is_none(),
        "the canonical spelling must not fork a second row"
    );
    let (_, payload) = store.get("probe", "Probe::row-1").await.unwrap().unwrap();
    assert_eq!(payload.metadata["marker"], "new");

    // A new write canonicalizes the prefix before it lands.
    let created = store
        .upsert(
            "probe",
            "Probe::row-2",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .expect("a new write with an owned prefix canonicalizes");
    assert_eq!(created.id, "probe::row-2");
    assert!(store.get("probe", "probe::row-2").await.unwrap().is_some());
    assert!(store.get("probe", "Probe::row-2").await.unwrap().is_none());
}

#[tokio::test]
async fn upsert_updates_an_existing_legacy_path_row_but_never_creates_one() {
    let store = retired_test_store().await;
    let row = retired_test_payload("file", "agent", json!({"marker": "old"}));
    seed_foreign_prefixed_row(&store, "probe", "src/a.rs", &row).await;
    store
        .upsert(
            "probe",
            "src/a.rs",
            vec![0.0; 4],
            retired_test_payload("file", "agent", json!({"marker": "new"})),
        )
        .await
        .expect("an existing legacy path row stays updatable");
    let (_, payload) = store.get("probe", "src/a.rs").await.unwrap().unwrap();
    assert_eq!(payload.metadata["marker"], "new");

    // The historical `file:<path>` spelling is readable and updatable only
    // when the row exists.
    let prefixed = retired_test_payload("file", "agent", json!({"marker": "old"}));
    seed_foreign_prefixed_row(&store, "probe", "file:src/lib.rs", &prefixed).await;
    store
        .upsert(
            "probe",
            "file:src/lib.rs",
            vec![0.0; 4],
            retired_test_payload("file", "agent", json!({"marker": "new"})),
        )
        .await
        .expect("an existing `file:` row stays updatable");

    let err = store
        .upsert(
            "probe",
            "src/new.rs",
            vec![0.0; 4],
            retired_test_payload("file", "agent", json!({})),
        )
        .await
        .expect_err("a new legacy-shaped id must stay refused");
    assert!(err.to_string().starts_with("ERROR [ID]"), "{err}");
    assert!(store.get("probe", "src/new.rs").await.unwrap().is_none());
}

#[tokio::test]
async fn upsert_updates_an_existing_legacy_tilde_taxonomy_row_in_place() {
    let store = retired_test_store().await;
    let row = retired_test_payload(
        "thesis",
        "alice",
        json!({"thesis_version": 1, "valid_from": 0}),
    );
    seed_foreign_prefixed_row(&store, "probe", "thesis-team~2eproj--v1", &row).await;
    store
        .upsert(
            "probe",
            "thesis-team~2eproj--v1",
            vec![0.0; 4],
            retired_test_payload(
                "thesis",
                "alice",
                json!({"thesis_version": 1, "valid_from": 0, "archived": true}),
            ),
        )
        .await
        .expect("an existing tilde taxonomy row stays updatable");
    let (_, payload) = store
        .get("probe", "thesis-team~2eproj--v1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(payload.metadata["archived"], true);

    let err = store
        .upsert(
            "probe",
            "thesis-team~2eproj--v2",
            vec![0.0; 4],
            retired_test_payload("thesis", "alice", json!({"thesis_version": 2})),
        )
        .await
        .expect_err("a new tilde taxonomy id must stay refused");
    assert!(err.to_string().starts_with("ERROR [ID]"), "{err}");
    assert!(
        store
            .get("probe", "thesis-team~2eproj--v2")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn upsert_refuses_an_illegal_namespace_before_any_write() {
    let store = retired_test_store().await;
    let err = store
        .upsert(
            "bad/ns",
            "rule-1",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .expect_err("an illegal namespace must be refused");
    assert!(err.to_string().starts_with("ERROR [NAMESPACE]"), "{err}");
    let namespaces = store.list_namespaces().await.unwrap();
    assert!(
        !namespaces.iter().any(|ns| ns == "bad/ns"),
        "an illegal namespace must never be catalogued: {namespaces:?}"
    );
    assert!(
        store.list("bad/ns", None, None).await.unwrap().is_empty(),
        "an illegal namespace must hold no rows"
    );
    assert!(store.list("probe", None, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn upsert_refuses_an_illegal_id_before_any_write() {
    let store = retired_test_store().await;
    let err = store
        .upsert(
            "probe",
            "bad row id",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .expect_err("an illegal id must be refused");
    assert!(err.to_string().starts_with("ERROR [ID]"), "{err}");
    assert!(store.list("probe", None, None).await.unwrap().is_empty());
}

/// `#523` (thread 3): a metadata-only zero-vector update on an existing
/// row must not erase the row's stored real embedding.
#[tokio::test]
async fn a_metadata_only_upsert_preserves_an_existing_embedding() {
    let store = retired_test_store().await;
    let id = "vector-row";
    store
        .upsert(
            "probe",
            id,
            vec![1.0, 0.0, 0.0, 0.0],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            id,
            vec![0.0; 4],
            retired_test_payload("file", "auto-ingestor", json!({ "note": "metadata only" })),
        )
        .await
        .unwrap();

    let (vector, payload) = store
        .get("probe", id)
        .await
        .unwrap()
        .expect("the row still exists");
    assert!(
        vector.iter().any(|c| *c != 0.0),
        "the real embedding must survive a metadata-only upsert"
    );
    assert_eq!(
        payload.metadata.get("note").and_then(|v| v.as_str()),
        Some("metadata only"),
        "the metadata update still lands"
    );
}

/// `get` reads back the embedding it stored.
///
/// The column is FLOAT[N] -- an ARRAY -- and the reader matched only
/// Value::List, so this came back empty every time. Nothing caught it
/// because search never returns a vector: it computes array_distance in the
/// engine. Only the read-modify-write callers saw it, and they wrote the
/// empty vector straight back.
#[tokio::test]
async fn get_reads_back_the_embedding_it_stored() {
    let dir = std::env::temp_dir().join(format!("ns-embed-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let stored = vec![0.25f32, -1.5, 3.0, 0.0];
    store
        .upsert(
            "probe",
            "rule",
            stored.clone(),
            MemoryPayload {
                content: "c".to_string(),
                user_id: "u".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            },
        )
        .await
        .expect("store the row");

    let (read_back, _) = store
        .get("probe", "rule")
        .await
        .expect("query succeeds")
        .expect("the row is there");
    assert_eq!(read_back, stored, "the embedding survives a round trip");
}
