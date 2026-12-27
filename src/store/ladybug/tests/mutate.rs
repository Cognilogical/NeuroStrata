use super::*;
use crate::store::ladybug::tests::common::{
    evidence_test_store, governs_edges_from, result_ids, retired_test_payload, retired_test_store,
    seed_foreign_prefixed_row,
};
use serde_json::json;

#[tokio::test]
async fn delete_deletes_the_requested_raw_spelling_when_both_coexist() {
    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "Probe::row-1",
        &retired_test_payload("fact", "agent", json!({"spelling": "raw"})),
    )
    .await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "probe::row-1",
        &retired_test_payload("fact", "agent", json!({"spelling": "canonical"})),
    )
    .await;

    store
        .delete("probe", "Probe::row-1")
        .await
        .expect("the exact requested spelling is deleted first");
    assert!(
        store.get("probe", "Probe::row-1").await.unwrap().is_none(),
        "the raw row the caller named must be gone"
    );
    assert!(
        store.get("probe", "probe::row-1").await.unwrap().is_some(),
        "the canonical twin is a different row and must survive"
    );

    // Only the canonical spelling exists: the raw lookup misses and the
    // canonical fallback is exercised.
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "probe::row-2",
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;
    store
        .delete("probe", "Probe::row-2")
        .await
        .expect("the canonical fallback deletes the stored row");
    assert!(store.get("probe", "Probe::row-2").await.unwrap().is_none());
    assert!(store.get("probe", "probe::row-2").await.unwrap().is_none());
}

#[tokio::test]
async fn delete_leaves_a_case_variant_survivor_in_the_lexical_index() {
    let store = retired_test_store().await;
    let mut raw = retired_test_payload("fact", "agent", json!({"spelling": "raw"}));
    raw.content = "derawonlyneedle raw row".to_string();
    seed_foreign_prefixed_row(&store, "probe", "Probe::row-1", &raw).await;
    let mut canonical = retired_test_payload("fact", "agent", json!({"spelling": "canonical"}));
    canonical.content = "decanonicalonlyneedle canonical row".to_string();
    store
        .upsert("probe", "probe::row-1", vec![0.0; 4], canonical)
        .await
        .expect("the canonical row is written through the normal path");

    // Loading the namespace materializes both spellings as documents
    // keyed by the id each row is actually stored under.
    let warm = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "decanonicalonlyneedle",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .expect("lexical search");
    assert_eq!(result_ids(&warm.results), vec!["probe::row-1".to_string()]);
    let warm_raw = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "derawonlyneedle",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .expect("lexical search");
    assert_eq!(
        result_ids(&warm_raw.results),
        vec!["Probe::row-1".to_string()]
    );

    store
        .delete("probe", "Probe::row-1")
        .await
        .expect("the requested spelling is deleted");
    assert!(store.get("probe", "Probe::row-1").await.unwrap().is_none());
    assert!(
        store.get("probe", "probe::row-1").await.unwrap().is_some(),
        "the case-variant row is a different row and must survive"
    );

    let deleted = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "derawonlyneedle",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .expect("lexical search");
    assert!(
        deleted.results.is_empty(),
        "the deleted row's document must be gone, got: {:?}",
        result_ids(&deleted.results)
    );
    let survivor = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "decanonicalonlyneedle",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 0,
        })
        .await
        .expect("lexical search");
    assert_eq!(
        result_ids(&survivor.results),
        vec!["probe::row-1".to_string()],
        "deleting one spelling must not remove the survivor's lexical document"
    );
}

#[tokio::test]
async fn delete_cleans_up_an_in_namespace_foreign_prefixed_row() {
    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "Other::row-1",
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;
    store
        .delete("probe", "Other::row-1")
        .await
        .expect("a pre-DR-1 row stored in this namespace stays deletable");
    assert!(store.get("probe", "Other::row-1").await.unwrap().is_none());
}

#[tokio::test]
async fn delete_refuses_an_absent_foreign_prefixed_id_with_the_typed_rule() {
    let store = retired_test_store().await;
    let err = store
        .delete("probe", "Other::row-9")
        .await
        .expect_err("an absent foreign-prefixed id must state the ownership rule");
    assert!(err.to_string().starts_with("ERROR [ID]"), "{err}");
    assert!(err.to_string().contains("names namespace"), "{err}");
}

#[tokio::test]
async fn delete_refuses_a_malformed_namespace_with_the_typed_rule() {
    let store = retired_test_store().await;
    let err = store
        .delete("bad/ns", "row-1")
        .await
        .expect_err("a malformed namespace must be refused before the write turn");
    assert!(err.to_string().starts_with("ERROR [NAMESPACE]"), "{err}");
}

#[tokio::test]
async fn delete_refuses_a_malformed_id_with_the_typed_rule() {
    let store = retired_test_store().await;
    let err = store
        .delete("probe", "bad id")
        .await
        .expect_err("a malformed id must be refused");
    assert!(err.to_string().starts_with("ERROR [ID]"), "{err}");
}

#[tokio::test]
async fn relocate_refuses_an_illegal_destination() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "rule",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    let err = store
        .relocate("rule", "probe", "bad/ns")
        .await
        .expect_err("an illegal destination namespace must be refused");
    assert!(err.to_string().starts_with("ERROR [NAMESPACE]"), "{err}");
    assert!(
        store.get("probe", "rule").await.unwrap().is_some(),
        "the row stays where it was"
    );
}

#[tokio::test]
async fn relocate_moves_an_existing_legacy_path_row() {
    let store = retired_test_store().await;
    let row = retired_test_payload("file", "agent", json!({}));
    // Seed the pre-DR-2 spelling straight into the engine: the strict
    // upsert gate would refuse this id today, but older databases hold it.
    seed_foreign_prefixed_row(&store, "probe", "src/a.rs", &row).await;

    assert_eq!(
        store.relocate("src/a.rs", "probe", "other").await.unwrap(),
        RelocateOutcome::Moved
    );
    assert!(
        store.get("other", "src/a.rs").await.unwrap().is_some(),
        "the legacy row moved to the destination"
    );
    assert!(
        store.get("probe", "src/a.rs").await.unwrap().is_none(),
        "and left the source"
    );
}

#[tokio::test]
async fn relocate_refuses_a_nonexistent_legacy_path_id() {
    let store = retired_test_store().await;
    let err = store
        .relocate("src/missing.rs", "probe", "other")
        .await
        .expect_err("a legacy-shaped id that names no row must be refused");
    assert!(
        err.to_string().starts_with("ERROR [ID]"),
        "the DR-2 rule is the refusal reason: {err}"
    );
    assert!(
        store
            .get("probe", "src/missing.rs")
            .await
            .unwrap()
            .is_none(),
        "nothing was written to the source"
    );
    assert!(
        store
            .get("other", "src/missing.rs")
            .await
            .unwrap()
            .is_none(),
        "nothing was written to the destination"
    );
}

#[tokio::test]
async fn relocate_refuses_a_nonexistent_legacy_id_even_within_one_namespace() {
    let store = retired_test_store().await;
    let err = store
        .relocate("src/missing.rs", "probe", "probe")
        .await
        .expect_err("same-namespace must still prove the legacy row exists");
    assert!(err.to_string().starts_with("ERROR [ID]"), "{err}");
}

#[tokio::test]
async fn relocate_is_a_no_op_for_an_existing_legacy_id_in_one_namespace() {
    let store = retired_test_store().await;
    let row = retired_test_payload("file", "agent", json!({}));
    seed_foreign_prefixed_row(&store, "probe", "src/a.rs", &row).await;

    assert_eq!(
        store.relocate("src/a.rs", "probe", "probe").await.unwrap(),
        RelocateOutcome::SameNamespace
    );
    assert!(
        store.get("probe", "src/a.rs").await.unwrap().is_some(),
        "the legacy row stayed put"
    );
}

#[tokio::test]
async fn relocate_refuses_a_truly_malformed_id_with_the_typed_rule() {
    let store = retired_test_store().await;
    let err = store
        .relocate("bad id", "probe", "other")
        .await
        .expect_err("a malformed id must be refused");
    assert!(err.to_string().starts_with("ERROR [ID]"), "{err}");
    assert!(err.to_string().contains("disallowed character"), "{err}");
}

#[tokio::test]
async fn relocate_refuses_a_foreign_prefix() {
    let store = retired_test_store().await;
    let row = retired_test_payload("file", "agent", json!({}));
    // The store can hold a row whose id claims another namespace; the
    // relocation address must not treat it as owned here.
    seed_foreign_prefixed_row(&store, "probe", "other::src/a.rs", &row).await;

    let err = store
        .relocate("other::src/a.rs", "probe", "other")
        .await
        .expect_err("a foreign-prefixed id must not move out of probe");
    assert!(err.to_string().starts_with("ERROR [ID]"), "{err}");
    assert!(err.to_string().contains("names namespace"), "{err}");
    assert!(
        store
            .get("probe", "other::src/a.rs")
            .await
            .unwrap()
            .is_some(),
        "the row stayed where it was"
    );
}

/// Moving used to be "write to the target, delete from the source". upsert
/// never rewrites a namespace, so the write updated the source row in place
/// and the delete then removed the only copy.
#[tokio::test]
async fn moving_a_memory_keeps_the_row_and_its_edges() {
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
    store
        .upsert(
            "probe",
            "rule",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "governs": ["probe::src/a.rs"] })),
        )
        .await
        .unwrap();

    assert_eq!(
        store.relocate("rule", "probe", "global").await.unwrap(),
        RelocateOutcome::Moved
    );

    assert!(
        store.get("global", "rule").await.unwrap().is_some(),
        "the memory is in its new namespace"
    );
    assert!(
        store.get("probe", "rule").await.unwrap().is_none(),
        "and no longer in the old one"
    );
    assert_eq!(
        governs_edges_from(&store, "rule").await,
        1,
        "its edges came with it"
    );
}

#[tokio::test]
async fn delete_missing_memory_fails_loudly() {
    let store = evidence_test_store().await;
    // A zero-row delete must not read as success: the caller would report
    // a deletion that never happened.
    let missing = store.delete("probe", "no-such-id").await;
    assert!(missing.is_err(), "deleting an absent id must error");
    assert!(missing.unwrap_err().to_string().contains("no-such-id"));

    // The real id still deletes cleanly.
    store.delete("probe", "rule-1").await.unwrap();
    let gone = store.get("probe", "rule-1").await.unwrap();
    assert!(gone.is_none(), "rule-1 should be deleted");
}
