use super::*;
use crate::store::ladybug::tests::common::{
    delete_row_raw, retired_test_payload, retired_test_store, seed_foreign_prefixed_row,
};
use serde_json::json;

#[tokio::test]
async fn registry_row_conn_selectors_active_vs_stored_and_ambiguity() {
    let store = retired_test_store().await;
    let ns = "probe";
    let cid = crate::registry::registry_row_id(ns);
    let now = crate::rdf::action::current_action_timestamp();

    // Canonical strict/active.
    let canonical = MemoryPayload {
        content: crate::registry::registry_content(ns),
        user_id: "system".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: crate::registry::registry_metadata(&["auth".to_string()]),
    };
    store
        .upsert(ns, &cid, vec![0.0; 4], canonical.clone())
        .await
        .unwrap();
    let (id, payload) = store
        .with_conn({
            let ns = ns.to_string();
            move |conn| active_registry_row_in_conn(conn, &ns, now).map(|o| o.unwrap())
        })
        .await
        .unwrap();
    assert_eq!(id, cid);
    assert!(crate::registry::is_registry_row_payload(&id, ns, &payload));
    // The async locator must land on the same row as the SQL selector.
    let located = crate::registry::find_active_registry_row(&store, ns, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(located.0, id);
    let located = crate::registry::find_stored_registry_row(&store, ns)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(located.0, id);

    // Stored canonical unmarked/inactive is found by stored selector but not active.
    let mut unmarked = canonical.clone();
    unmarked.content = "arbitrary".to_string();
    unmarked.metadata = json!({"note":"x", "archived": true});
    store
        .upsert(ns, &cid, vec![0.0; 4], unmarked)
        .await
        .unwrap();
    let active = store
        .with_conn({
            let ns = ns.to_string();
            move |conn| active_registry_row_in_conn(conn, &ns, now)
        })
        .await
        .unwrap();
    assert!(active.is_none());
    let (id, payload) = store
        .with_conn({
            let ns = ns.to_string();
            move |conn| stored_registry_row_in_conn(conn, &ns).map(|o| o.unwrap())
        })
        .await
        .unwrap();
    assert_eq!(id, cid);
    assert_eq!(payload.content, "arbitrary");
    assert_eq!(payload.metadata.get("archived"), Some(&json!(true)));
    assert!(
        crate::registry::find_active_registry_row(&store, ns, now)
            .await
            .unwrap()
            .is_none(),
        "the locator must agree that an inactive canonical is not active authority"
    );
    assert_eq!(
        crate::registry::find_stored_registry_row(&store, ns)
            .await
            .unwrap()
            .unwrap()
            .0,
        cid,
        "the locator must agree that stored lookup still reads the canonical row"
    );

    // Marked relocated row (inactive) found by stored selector.
    delete_row_raw(&store, ns, &cid).await;
    let mut relocated = canonical.clone();
    relocated.metadata["archived"] = json!(true);
    store
        .upsert(ns, "relocated-reg", vec![0.0; 4], relocated)
        .await
        .unwrap();
    let stored = store
        .with_conn({
            let ns = ns.to_string();
            move |conn| stored_registry_row_in_conn(conn, &ns).map(|o| o.unwrap())
        })
        .await
        .unwrap();
    assert_eq!(stored.0, "relocated-reg");
    assert_eq!(
        crate::registry::find_stored_registry_row(&store, ns)
            .await
            .unwrap()
            .unwrap()
            .0,
        "relocated-reg"
    );
    assert!(
        crate::registry::find_active_registry_row(&store, ns, now)
            .await
            .unwrap()
            .is_none(),
        "the locator must agree that an inactive relocated row is not active authority"
    );

    // Ambiguity error sorted ids (remove the relocated row so exactly two
    // marked candidates remain).
    delete_row_raw(&store, ns, "relocated-reg").await;
    let marked = canonical.clone();
    store
        .upsert(ns, "z-row", vec![0.0; 4], marked.clone())
        .await
        .unwrap();
    store
        .upsert(ns, "a-row", vec![0.0; 4], marked)
        .await
        .unwrap();
    let err = store
        .with_conn({
            let ns = ns.to_string();
            move |conn| stored_registry_row_in_conn(conn, &ns)
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains(
        "ambiguous registry rows for namespace 'probe': multiple candidates (a-row, z-row)"
    ));
    let async_err = crate::registry::find_stored_registry_row(&store, ns)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        async_err.contains(
            "ambiguous registry rows for namespace 'probe': multiple candidates (a-row, z-row)"
        ),
        "{async_err}"
    );
}

#[tokio::test]
async fn action_batch_row_fingerprint_inactive_stored_row_accepts_only_stored() {
    use crate::rdf::action::{ActionError, ActionWriteSet, ExpectedHead, StagedMemoryWrite};

    let store = retired_test_store().await;
    let mut inactive = retired_test_payload("fact", "agent", json!({"marker": "inactive"}));
    inactive.metadata["archived"] = json!(true);
    seed_foreign_prefixed_row(&store, "probe", "probe::inactive", &inactive).await;
    let (_, stored) = store
        .get("probe", "probe::inactive")
        .await
        .unwrap()
        .unwrap();
    let now_ts = crate::rdf::action::current_action_timestamp();
    let stored_fp = crate::rdf::scenario::fingerprint_stored_row(&stored);
    let live_fp = crate::rdf::scenario::fingerprint_live_row(Some(&stored), now_ts);
    assert_ne!(
        stored_fp, live_fp,
        "inactive row should not collapse to sentinel when fingerprinted as stored content"
    );

    // Unchanged inactive row passes with stored fingerprint.
    let mut updated = stored.clone();
    updated.content = "updated inactive".to_string();
    store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![ExpectedHead::RowFingerprint {
                    row_id: "probe::inactive".to_string(),
                    expected_fingerprint: stored_fp,
                }],
                writes: vec![StagedMemoryWrite {
                    id: "probe::inactive".to_string(),
                    vector: vec![0.2; 4],
                    payload: updated.clone(),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .expect("stored fingerprint should guard inactive row");

    // Changed inactive row conflicts when expected stored fingerprint no longer matches.
    let (_, changed) = store
        .get("probe", "probe::inactive")
        .await
        .unwrap()
        .unwrap();
    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![ExpectedHead::RowFingerprint {
                    row_id: "probe::inactive".to_string(),
                    expected_fingerprint: stored_fp,
                }],
                writes: vec![StagedMemoryWrite {
                    id: "probe::inactive".to_string(),
                    vector: vec![0.3; 4],
                    payload: changed.clone(),
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    match err {
        ActionError::ConflictWithNewerVersion { superseded_by, .. } => {
            let actual = crate::rdf::scenario::fingerprint_stored_row(&changed);
            assert_eq!(superseded_by, format!("fingerprint:{actual:016x}"));
        }
        other => panic!("expected conflict, got {other:?}"),
    }

    // Legacy absent sentinel is NOT accepted for an inactive stored row.
    let mut inactive2 = retired_test_payload("fact", "agent", json!({"marker": "inactive2"}));
    inactive2.metadata["archived"] = json!(true);
    seed_foreign_prefixed_row(&store, "probe", "probe::inactive2", &inactive2).await;
    let (_, stored2) = store
        .get("probe", "probe::inactive2")
        .await
        .unwrap()
        .unwrap();
    let sentinel = crate::rdf::scenario::fingerprint_live_row(Some(&stored2), now_ts);
    let mut updated2 = stored2.clone();
    updated2.content = "sentinel should not win".to_string();
    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![ExpectedHead::RowFingerprint {
                    row_id: "probe::inactive2".to_string(),
                    expected_fingerprint: sentinel,
                }],
                writes: vec![StagedMemoryWrite {
                    id: "probe::inactive2".to_string(),
                    vector: vec![0.4; 4],
                    payload: updated2,
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    match err {
        ActionError::ConflictWithNewerVersion { .. } => {}
        other => panic!("expected sentinel-headed inactive row to conflict, got {other:?}"),
    }
}

#[tokio::test]
async fn action_batch_sentinel_head_read_mutate_commit_conflicts() {
    use crate::rdf::action::{ActionError, ActionWriteSet, ExpectedHead, StagedMemoryWrite};

    let store = retired_test_store().await;
    let mut inactive = retired_test_payload("fact", "agent", json!({"marker": "sentinel-rmw"}));
    inactive.metadata["archived"] = json!(true);
    seed_foreign_prefixed_row(&store, "probe", "probe::sentinel-rmw", &inactive).await;
    let (_, read) = store
        .get("probe", "probe::sentinel-rmw")
        .await
        .unwrap()
        .unwrap();
    let now_ts = crate::rdf::action::current_action_timestamp();
    let sentinel_head = crate::rdf::scenario::fingerprint_live_row(Some(&read), now_ts);

    // Concurrent in-place mutation after the read.
    let mut mutated = read.clone();
    mutated.content = "concurrent mutation".to_string();
    store
        .upsert(
            "probe",
            "probe::sentinel-rmw",
            vec![0.9; 4],
            mutated.clone(),
        )
        .await
        .unwrap();

    let err = store
        .commit_action_batch(
            "probe",
            ActionWriteSet {
                expected_heads: vec![ExpectedHead::RowFingerprint {
                    row_id: "probe::sentinel-rmw".to_string(),
                    expected_fingerprint: sentinel_head,
                }],
                writes: vec![StagedMemoryWrite {
                    id: "probe::sentinel-rmw".to_string(),
                    vector: vec![0.8; 4],
                    payload: {
                        let mut p = mutated.clone();
                        p.content = "should not commit".to_string();
                        p
                    },
                }],
                edge_deltas: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    match err {
        ActionError::ConflictWithNewerVersion { .. } => {}
        other => panic!("expected sentinel-head read->mutate->commit conflict, got {other:?}"),
    }

    let (_, after) = store
        .get("probe", "probe::sentinel-rmw")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.content, "concurrent mutation");
}
