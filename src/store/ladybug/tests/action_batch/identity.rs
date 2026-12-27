use super::*;
use crate::store::ladybug::tests::common::{
    retired_test_payload, retired_test_store, seed_foreign_prefixed_row,
};
use serde_json::json;

#[tokio::test]
async fn action_batch_refuses_an_illegal_row() {
    let store = retired_test_store().await;
    let err = store
        .commit_action_batch(
            "probe",
            crate::rdf::action::ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![crate::rdf::action::StagedMemoryWrite {
                    id: "bad row id".to_string(),
                    vector: vec![0.0; 4],
                    payload: retired_test_payload("rule", "agent", json!({})),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("an illegal row id must be refused");
    assert!(
        matches!(err, crate::rdf::action::ActionError::Storage(ref m) if m.starts_with("ERROR [ID]")),
        "{err}"
    );
    assert!(store.list("probe", None, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn action_batch_canonicalizes_owned_prefixes() {
    let store = retired_test_store().await;
    store
        .commit_action_batch(
            "probe",
            crate::rdf::action::ActionWriteSet {
                expected_heads: vec![crate::rdf::action::ExpectedHead::AbsentOrInactive {
                    row_id: "Probe::row-1".to_string(),
                }],
                writes: vec![crate::rdf::action::StagedMemoryWrite {
                    id: "Probe::row-1".to_string(),
                    vector: vec![0.0; 4],
                    payload: retired_test_payload("rule", "agent", json!({})),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect("an owned prefix canonicalizes before the transaction");
    assert!(store.get("probe", "probe::row-1").await.unwrap().is_some());
    assert!(store.get("probe", "Probe::row-1").await.unwrap().is_none());
}

#[tokio::test]
async fn action_batch_updates_a_seeded_noncanonical_row_in_place() {
    use crate::rdf::action::{
        ActionWriteSet, EdgeDelta, EdgeMutationOp, ExpectedHead, StagedMemoryWrite,
    };

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "Probe::row-1",
        &retired_test_payload("fact", "agent", json!({"marker": "seeded"})),
    )
    .await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "probe::row-2",
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;

    let (_, live) = store.get("probe", "Probe::row-1").await.unwrap().unwrap();
    let now_ts = crate::rdf::action::current_action_timestamp();
    let fingerprint = crate::rdf::scenario::fingerprint_live_row(Some(&live), now_ts);
    let mut updated = retired_test_payload("fact", "agent", json!({"marker": "updated"}));
    updated.content = "canonicalised in place".to_string();

    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![
                    ExpectedHead::RowFingerprint {
                        row_id: "Probe::row-1".to_string(),
                        expected_fingerprint: fingerprint,
                    },
                    // The canonical twin does not exist, so it must not be
                    // created by the same transaction.
                    ExpectedHead::AbsentOrInactive {
                        row_id: "probe::row-1".to_string(),
                    },
                ],
                writes: vec![StagedMemoryWrite {
                    id: "Probe::row-1".to_string(),
                    vector: vec![0.1; 4],
                    payload: updated,
                }],
                edge_deltas: vec![EdgeDelta {
                    source: "Probe::row-1".to_string(),
                    relation: "RELATES_TO".to_string(),
                    target: "probe::row-2".to_string(),
                    existed_before: false,
                    op: EdgeMutationOp::EnsurePresent,
                }],
            },
        )
        .await
        .expect("the seeded raw row is resolved and updated in place");

    assert!(
        store.get("probe", "probe::row-1").await.unwrap().is_none(),
        "the canonical spelling must not fork a second row"
    );
    let (_, payload) = store.get("probe", "Probe::row-1").await.unwrap().unwrap();
    assert_eq!(payload.metadata["marker"], "updated");

    let edge_present = store
            .with_conn(|conn| {
                Ok(conn
                    .query("MATCH (a:Memory {id: 'Probe::row-1', namespace: 'probe'})-[r:RELATES_TO]->(b:Memory {id: 'probe::row-2', namespace: 'probe'}) RETURN a.id LIMIT 1")?
                    .next()
                    .is_some())
            })
            .await
            .expect("edge lookup");
    assert!(edge_present, "the edge resolves to the updated raw row");

    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "canonicalised",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search");
    assert!(
        outcome.results.iter().any(|r| r.id == "Probe::row-1"),
        "the lexical doc is keyed by the resolved raw id: {:?}",
        outcome.results.iter().map(|r| &r.id).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn action_batch_refuses_a_raw_spelling_owned_by_another_namespace() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "other",
        "Probe::row-1",
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;

    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "Probe::row-1".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload("fact", "agent", json!({})),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a raw address owned elsewhere must be refused");
    assert!(
        err.to_string().contains("cross-namespace id collision"),
        "unexpected error: {err}"
    );
    assert!(
        store.get("other", "Probe::row-1").await.unwrap().is_some(),
        "the foreign owner's row stays intact"
    );
    assert!(store.get("probe", "probe::row-1").await.unwrap().is_none());
}

#[tokio::test]
async fn action_batch_allows_bare_foreign_owned_edge_references() {
    use crate::rdf::action::{
        ActionWriteSet, EdgeDelta, EdgeMutationOp, ExpectedHead, StagedMemoryWrite,
    };

    let store = retired_test_store().await;
    // A bare id carries no namespace prefix, so a row under that spelling
    // is legitimately owned by another namespace. Referencing it as an edge
    // endpoint (or expected edge state) must not be mistaken for a write
    // collision.
    seed_foreign_prefixed_row(
        &store,
        "other",
        "foreign-row",
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;

    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![
                    ExpectedHead::AbsentOrInactive {
                        row_id: "probe::row-1".to_string(),
                    },
                    ExpectedHead::EdgeState {
                        source: "probe::row-1".to_string(),
                        relation: "RELATES_TO".to_string(),
                        target: "foreign-row".to_string(),
                        expected_exists: false,
                    },
                ],
                writes: vec![StagedMemoryWrite {
                    id: "probe::row-1".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload("fact", "agent", json!({})),
                }],
                edge_deltas: vec![EdgeDelta {
                    source: "probe::row-1".to_string(),
                    relation: "RELATES_TO".to_string(),
                    target: "foreign-row".to_string(),
                    existed_before: false,
                    op: EdgeMutationOp::EnsurePresent,
                }],
            },
        )
        .await
        .expect("a bare reference owned elsewhere is a query key, not a collision");

    assert!(
        store.get("probe", "probe::row-1").await.unwrap().is_some(),
        "the namespace's own write still lands"
    );
    assert!(
        store.get("other", "foreign-row").await.unwrap().is_some(),
        "the foreign row is untouched"
    );
}

#[tokio::test]
async fn action_batch_accepts_a_qualified_foreign_edge_endpoint() {
    use crate::rdf::action::{ActionWriteSet, EdgeDelta, EdgeMutationOp, StagedMemoryWrite};

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "other",
        "other::row-1",
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;

    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "probe::row-1".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload("fact", "agent", json!({})),
                }],
                edge_deltas: vec![EdgeDelta {
                    source: "probe::row-1".to_string(),
                    relation: "RELATES_TO".to_string(),
                    target: "other::row-1".to_string(),
                    existed_before: false,
                    op: EdgeMutationOp::EnsurePresent,
                }],
            },
        )
        .await
        .expect("a qualified foreign endpoint is declared, not resolved against this namespace");
    assert!(
        store.get("other", "other::row-1").await.unwrap().is_some(),
        "the foreign row is untouched"
    );
}

#[tokio::test]
async fn action_batch_write_collision_error_hides_the_owner_namespace() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "hidden-owner-ns",
        "Probe::row-1",
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;

    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "Probe::row-1".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload("fact", "agent", json!({})),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a write into another namespace's row is still refused");
    let message = err.to_string();
    assert!(
        message.contains("cross-namespace id collision"),
        "unexpected error: {message}"
    );
    assert!(
        !message.contains("hidden-owner-ns"),
        "the refusal must not reveal the owner namespace: {message}"
    );
    assert!(
        store
            .get("hidden-owner-ns", "Probe::row-1")
            .await
            .unwrap()
            .is_some(),
        "the foreign owner's row stays intact"
    );
    assert!(store.get("probe", "probe::row-1").await.unwrap().is_none());
}
