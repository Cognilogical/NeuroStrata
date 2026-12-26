use super::*;
use crate::store::ladybug::tests::common::{
    retired_test_payload, retired_test_store, seed_foreign_prefixed_row,
};
use serde_json::json;

#[tokio::test]
async fn action_batch_reads_a_legacy_bare_path_row_without_creating_one() {
    use crate::rdf::action::{
        ActionWriteSet, EdgeDelta, EdgeMutationOp, ExpectedHead, StagedMemoryWrite,
    };

    let store = retired_test_store().await;
    // A row an earlier release stored under a bare file path. It is a legal
    // *read* address only: the batch may reference it, never mint it.
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "src/lib.rs",
        &retired_test_payload("fact", "agent", json!({"marker": "legacy"})),
    )
    .await;

    let (_, live) = store.get("probe", "src/lib.rs").await.unwrap().unwrap();
    let now_ts = crate::rdf::action::current_action_timestamp();
    let fingerprint = crate::rdf::scenario::fingerprint_live_row(Some(&live), now_ts);

    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![
                    ExpectedHead::ActiveRow {
                        row_id: "src/lib.rs".to_string(),
                        twin_id: None,
                        expected_twin_version: None,
                        expected_task_status: None,
                        expected_updated_at: None,
                    },
                    ExpectedHead::RowFingerprint {
                        row_id: "src/lib.rs".to_string(),
                        expected_fingerprint: fingerprint,
                    },
                    ExpectedHead::EdgeState {
                        source: "probe::row-1".to_string(),
                        relation: "RELATES_TO".to_string(),
                        target: "src/lib.rs".to_string(),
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
                    target: "src/lib.rs".to_string(),
                    existed_before: false,
                    op: EdgeMutationOp::EnsurePresent,
                }],
            },
        )
        .await
        .expect("existing-row query keys use the read gate");

    assert!(
        store
            .has_edge("probe", "probe::row-1", "RELATES_TO", "src/lib.rs")
            .await
            .unwrap(),
        "the edge lands on the legacy row"
    );
    let (legacy_rows, qualified_rows) = store
        .with_conn(|conn| {
            let count = |query: &str| -> Result<usize> {
                let res = conn.query(query)?;
                let mut count = 0usize;
                for row in res {
                    row.row_result()?;
                    count += 1;
                }
                Ok(count)
            };
            Ok((
                count("MATCH (m:Memory {id: 'src/lib.rs'}) RETURN m.id")?,
                count("MATCH (m:Memory {id: 'probe::src/lib.rs'}) RETURN m.id")?,
            ))
        })
        .await
        .expect("count legacy spellings");
    assert_eq!(legacy_rows, 1, "the legacy row was reused, not duplicated");
    assert_eq!(qualified_rows, 0, "no qualified twin may be minted");

    // The asymmetry that remains is deliberate: a *write* under a legacy
    // spelling for a row that does not exist is still refused (existence
    // is proved inside the transaction), and so is an AbsentOrInactive
    // head that would assert the row is gone and later recreate it.
    let write_err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "src/new.rs".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload("fact", "agent", json!({})),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a legacy write to a nonexistent row stays refused");
    assert!(
            write_err.to_string().contains(
                "legacy-shaped memory 'src/new.rs' is not present in namespace 'probe'; refusing to create it"
            ),
            "existence is the refusal reason: {write_err}"
        );

    let absent_err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![ExpectedHead::AbsentOrInactive {
                    row_id: "src/lib.rs".to_string(),
                }],
                writes: Vec::new(),
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("AbsentOrInactive keeps the strict write id gate");
    assert!(
        absent_err.to_string().contains("ERROR [ID]"),
        "unexpected error: {absent_err}"
    );
}

#[test]
fn legacy_bridge_shapes_are_bare_and_canonicalize_to_themselves() {
    // Eligibility for the batch legacy path is specified on the canonical
    // spelling; for every bridge shape that spelling is the id itself, so
    // a future canonicalization change cannot silently change eligibility.
    for id in ["src/lib.rs", "file:src/lib.rs", "thesis-team~2eproj--v1"] {
        assert!(
            crate::domain::validate_id(id).is_err(),
            "{id} must fail the strict gate"
        );
        assert!(
            crate::domain::validate_id_for_read(id).is_ok(),
            "{id} must pass the read bridge"
        );
        assert_eq!(
            crate::domain::canonicalize_id_for_namespace(id, "probe").unwrap(),
            id,
            "{id} must canonicalize to itself"
        );
    }
}

#[tokio::test]
async fn action_batch_updates_an_existing_legacy_file_path_row_in_place() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "src/lib.rs",
        &retired_test_payload("fact", "agent", json!({"marker": "legacy"})),
    )
    .await;

    let mut updated = retired_test_payload("fact", "agent", json!({"marker": "updated"}));
    updated.content = "updated legacy row".to_string();
    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "src/lib.rs".to_string(),
                    vector: vec![0.1; 4],
                    payload: updated,
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect("an existence-verified legacy write must land in place");

    let (_, payload) = store.get("probe", "src/lib.rs").await.unwrap().unwrap();
    assert_eq!(payload.content, "updated legacy row");
    assert_eq!(payload.metadata["marker"], "updated");
    let (legacy_rows, qualified_rows) = store
        .with_conn(|conn| {
            let count = |query: &str| -> Result<usize> {
                let res = conn.query(query)?;
                let mut count = 0usize;
                for row in res {
                    row.row_result()?;
                    count += 1;
                }
                Ok(count)
            };
            Ok((
                count("MATCH (m:Memory {id: 'src/lib.rs'}) RETURN m.id")?,
                count("MATCH (m:Memory {id: 'probe::src/lib.rs'}) RETURN m.id")?,
            ))
        })
        .await
        .expect("count legacy spellings");
    assert_eq!(legacy_rows, 1, "the legacy row was updated, not duplicated");
    assert_eq!(qualified_rows, 0, "no qualified twin may be minted");
}

#[tokio::test]
async fn action_batch_updates_an_existing_historical_file_prefixed_row() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "file:src/lib.rs",
        &retired_test_payload("fact", "agent", json!({"marker": "legacy"})),
    )
    .await;

    let mut updated = retired_test_payload("fact", "agent", json!({"marker": "updated"}));
    updated.content = "updated historical row".to_string();
    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "file:src/lib.rs".to_string(),
                    vector: vec![0.1; 4],
                    payload: updated,
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect("an existence-verified historical write must land in place");

    let (_, payload) = store
        .get("probe", "file:src/lib.rs")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(payload.content, "updated historical row");
    assert_eq!(payload.metadata["marker"], "updated");
}

#[tokio::test]
async fn action_batch_refuses_a_legacy_write_to_a_nonexistent_row() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![
                    StagedMemoryWrite {
                        id: "src/new.rs".to_string(),
                        vector: vec![0.1; 4],
                        payload: retired_test_payload("fact", "agent", json!({})),
                    },
                    StagedMemoryWrite {
                        id: "probe::row-1".to_string(),
                        vector: vec![0.1; 4],
                        payload: retired_test_payload("fact", "agent", json!({})),
                    },
                ],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a legacy write to a nonexistent row must be refused");
    assert!(
            err.to_string().contains(
                "legacy-shaped memory 'src/new.rs' is not present in namespace 'probe'; refusing to create it"
            ),
            "unexpected error: {err}"
        );
    assert!(
        store.get("probe", "src/new.rs").await.unwrap().is_none(),
        "no legacy row may be minted"
    );
    assert!(
        store.get("probe", "probe::row-1").await.unwrap().is_none(),
        "the companion strict write must not land either (whole-batch refusal)"
    );
}

#[tokio::test]
async fn action_batch_legacy_write_cannot_satisfy_its_own_existence_check() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    // (a) A strict create in the same batch lands only in step 3, after
    // step 1b has already judged the legacy write against pre-batch state.
    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![
                    StagedMemoryWrite {
                        id: "probe::row-1".to_string(),
                        vector: vec![0.1; 4],
                        payload: retired_test_payload("fact", "agent", json!({})),
                    },
                    StagedMemoryWrite {
                        id: "src/lib.rs".to_string(),
                        vector: vec![0.1; 4],
                        payload: retired_test_payload("fact", "agent", json!({})),
                    },
                ],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a batch-mate create must not satisfy the existence check");
    assert!(
            err.to_string().contains(
                "legacy-shaped memory 'src/lib.rs' is not present in namespace 'probe'; refusing to create it"
            ),
            "unexpected error: {err}"
        );
    assert!(store.get("probe", "probe::row-1").await.unwrap().is_none());

    // (b) The same legacy id staged twice: the first write may not create
    // the row the second write's existence check would then find.
    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![
                    StagedMemoryWrite {
                        id: "src/lib.rs".to_string(),
                        vector: vec![0.1; 4],
                        payload: retired_test_payload("fact", "agent", json!({})),
                    },
                    StagedMemoryWrite {
                        id: "src/lib.rs".to_string(),
                        vector: vec![0.1; 4],
                        payload: retired_test_payload("fact", "agent", json!({})),
                    },
                ],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a duplicated legacy write must not satisfy its own check");
    assert!(
            err.to_string().contains(
                "legacy-shaped memory 'src/lib.rs' is not present in namespace 'probe'; refusing to create it"
            ),
            "unexpected error: {err}"
        );
    assert!(store.get("probe", "src/lib.rs").await.unwrap().is_none());
}

#[tokio::test]
async fn action_batch_refuses_a_legacy_write_owned_by_another_namespace() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "hidden-owner-ns",
        "src/lib.rs",
        &retired_test_payload("fact", "agent", json!({"marker": "foreign"})),
    )
    .await;

    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "src/lib.rs".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload("fact", "agent", json!({})),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("a legacy write into another namespace's row must be refused");
    let message = err.to_string();
    assert!(
        message.contains("cross-namespace id collision"),
        "unexpected error: {message}"
    );
    assert!(
        !message.contains("hidden-owner-ns"),
        "the refusal must not reveal the owner namespace: {message}"
    );
    let (_, foreign) = store
        .get("hidden-owner-ns", "src/lib.rs")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        foreign.metadata["marker"], "foreign",
        "the foreign row is untouched"
    );
    assert!(store.get("probe", "src/lib.rs").await.unwrap().is_none());
}

#[tokio::test]
async fn action_batch_taxonomy_legacy_rows_keep_existence_verified_writes() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "thesis-team~2eproj--v1",
        &retired_test_payload(
            "thesis",
            "alice",
            json!({"thesis_version": 1, "valid_from": 0}),
        ),
    )
    .await;

    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "thesis-team~2eproj--v1".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload(
                        "thesis",
                        "alice",
                        json!({"thesis_version": 1, "valid_from": 0, "archived": true}),
                    ),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect("a seeded taxonomy row stays writable in place");
    let (_, payload) = store
        .get("probe", "thesis-team~2eproj--v1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(payload.metadata["archived"], true);

    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "thesis-team~2eproj--v2".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload("thesis", "alice", json!({"thesis_version": 2})),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect_err("an unseeded taxonomy id must be refused");
    assert!(
            err.to_string().contains(
                "legacy taxonomy row 'thesis-team~2eproj--v2' is not present in namespace 'probe'; refusing to create it"
            ),
            "the taxonomy refusal wording is byte-preserved: {err}"
        );
}

#[tokio::test]
async fn action_batch_does_not_abort_on_a_foreign_owned_raw_reference() {
    use crate::rdf::action::{ActionWriteSet, EdgeDelta, EdgeMutationOp, StagedMemoryWrite};

    let store = retired_test_store().await;
    // An older release stored this raw spelling in another namespace even
    // though its prefix names `probe`. A reference to it must neither abort
    // the batch nor disclose which namespace owns it.
    seed_foreign_prefixed_row(
        &store,
        "other",
        "Probe::row-9",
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
                    target: "Probe::row-9".to_string(),
                    existed_before: false,
                    op: EdgeMutationOp::EnsurePresent,
                }],
            },
        )
        .await
        .expect("a non-write reference to a foreign-owned raw spelling must not abort");
    assert!(
        store.get("other", "Probe::row-9").await.unwrap().is_some(),
        "the foreign row is untouched"
    );
    assert!(store.get("probe", "probe::row-9").await.unwrap().is_none());
}

#[tokio::test]
async fn action_batch_prefers_the_canonical_twin_when_both_exist() {
    use crate::rdf::action::{ActionWriteSet, StagedMemoryWrite};

    let store = retired_test_store().await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "Probe::row-1",
        &retired_test_payload("fact", "agent", json!({"marker": "raw"})),
    )
    .await;
    seed_foreign_prefixed_row(
        &store,
        "probe",
        "probe::row-1",
        &retired_test_payload("fact", "agent", json!({"marker": "canonical"})),
    )
    .await;

    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: Vec::new(),
                writes: vec![StagedMemoryWrite {
                    id: "Probe::row-1".to_string(),
                    vector: vec![0.1; 4],
                    payload: retired_test_payload("fact", "agent", json!({"marker": "updated"})),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect("both spellings exist; the canonical one is the live row");

    let (_, raw) = store.get("probe", "Probe::row-1").await.unwrap().unwrap();
    assert_eq!(raw.metadata["marker"], "raw", "the raw twin is untouched");
    let (_, canonical) = store.get("probe", "probe::row-1").await.unwrap().unwrap();
    assert_eq!(canonical.metadata["marker"], "updated");
}
