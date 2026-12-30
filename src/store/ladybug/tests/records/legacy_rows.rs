use super::*;
use crate::store::ladybug::tests::common::{
    create_form_scan_edge, delete_row_raw, retired_test_payload, retired_test_store,
};
use crate::store::ladybug::tests::records::seed_legacy_row_with_payload;
use serde_json::json;

#[tokio::test]
async fn legacy_row_presence_is_rechecked_inside_the_write_turn() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "mem-1",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .expect("seed row");
    let present = store
        .with_conn(|conn| legacy_row_still_present(conn, "probe", "mem-1"))
        .await
        .expect("presence check");
    assert!(present, "seeded row must pass the atomic recheck");
    store.delete("probe", "mem-1").await.expect("delete row");
    let present = store
        .with_conn(|conn| legacy_row_still_present(conn, "probe", "mem-1"))
        .await
        .expect("presence check");
    assert!(
        !present,
        "a deleted row must not be recreated by the legacy path"
    );
    // A same-id row in another namespace is not this namespace's row.
    store
        .upsert(
            "other",
            "mem-2",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .expect("seed foreign row");
    let present = store
        .with_conn(|conn| legacy_row_still_present(conn, "probe", "mem-2"))
        .await
        .expect("presence check");
    assert!(!present, "the recheck must be namespace-scoped");
    assert!(
        store
            .with_conn(|conn| legacy_row_still_present(conn, "other", "mem-2"))
            .await
            .expect("presence check")
    );
}

/// The legacy in-place update reports whether it actually wrote: a row an
/// operator or a migration removed must never look like a committed
/// write-back to the caller.
#[tokio::test]
async fn put_legacy_row_in_place_reports_a_vanished_row() {
    let store = retired_test_store().await;
    let legacy_id = "__data_pool__:probe:memory_pool:alpha/one";
    assert!(crate::domain::validate_id(legacy_id).is_err());
    let payload = retired_test_payload("rule", "owner", json!({}));
    seed_legacy_row_with_payload(&store, "probe", legacy_id, &payload).await;

    assert!(
        store
            .put_legacy_row_in_place("probe", legacy_id, &payload)
            .await
            .expect("update an existing legacy row"),
        "an existing row must be updated in place"
    );

    delete_row_raw(&store, "probe", legacy_id).await;
    assert!(
        !store
            .put_legacy_row_in_place("probe", legacy_id, &payload)
            .await
            .expect("a missing row is a result, not an error"),
        "a vanished legacy row must be reported, not silently re-minted"
    );
    assert!(
        store
            .get_row("probe", legacy_id, false)
            .await
            .expect("read the legacy id")
            .is_none(),
        "a refused in-place update must not create the row"
    );
}

/// A valid DR-2 id is never updated through the legacy escape hatch: the
/// strict write path owns it, and bypassing it would skip every guard that
/// path applies.
#[tokio::test]
async fn put_legacy_row_in_place_refuses_a_valid_dr2_id() {
    let store = retired_test_store().await;
    let payload = retired_test_payload("rule", "owner", json!({}));
    store
        .upsert("probe", "valid-row", vec![0.0; 4], payload.clone())
        .await
        .unwrap();

    let error = store
        .put_legacy_row_in_place("probe", "valid-row", &payload)
        .await
        .expect_err("a valid id must go through the strict write path");
    assert!(
        format!("{error}").contains("DR-2"),
        "the refusal must name DR-2: {error}"
    );
}

/// `_quarantine` is reserved for rows the store moved out of tenant scope;
/// the legacy in-place path cannot be used to write into it.
#[tokio::test]
async fn put_legacy_row_in_place_refuses_the_quarantine_namespace() {
    let store = retired_test_store().await;
    let payload = retired_test_payload("rule", "owner", json!({}));
    let error = store
        .put_legacy_row_in_place(
            QUARANTINE_NAMESPACE,
            "__data_pool__:probe:memory_pool:alpha/one",
            &payload,
        )
        .await
        .expect_err("the quarantine namespace is reserved");
    assert!(
        format!("{error}").contains("reserved for store migration"),
        "the refusal must match the standard quarantine guard: {error}"
    );
}

/// An in-place legacy update changes only the payload columns: the lexical
/// document is refreshed from the new content and the edges already
/// attached to the row survive.
#[tokio::test]
async fn legacy_in_place_update_refreshes_lexical_doc_and_keeps_edges() {
    let store = retired_test_store().await;
    let legacy_id = "__data_pool__:probe:memory_pool:alpha/one";
    assert!(crate::domain::validate_id(legacy_id).is_err());
    let mut payload = retired_test_payload("rule", "owner", json!({"symbol": "legacyPool"}));
    payload.content = "alpha term".to_string();
    seed_legacy_row_with_payload(&store, "probe", legacy_id, &payload).await;

    let mut target = retired_test_payload("rule", "owner", json!({}));
    target.content = "edge target row".to_string();
    store
        .upsert("probe", "edge-target", vec![0.0; 4], target)
        .await
        .unwrap();
    let (from, to) = (legacy_id.to_string(), "edge-target".to_string());
    store
        .with_conn(move |conn| create_form_scan_edge(conn, &from, &to, "RELATES_TO"))
        .await
        .expect("attach an edge to the legacy row");

    // Load the lexical partition, then mutate the row behind its back.
    assert_eq!(
        store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: "alpha",
                limit: 10,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 2
            })
            .await
            .expect("lexical search before the update")
            .results
            .len(),
        1
    );

    let mut updated = payload.clone();
    updated.content = "beta term".to_string();
    assert!(
        store
            .put_legacy_row_in_place("probe", legacy_id, &updated)
            .await
            .expect("update the legacy row in place")
    );

    assert!(
        store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: "alpha",
                limit: 10,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 2
            })
            .await
            .expect("lexical search after the update")
            .results
            .is_empty(),
        "the stale content must leave the lexical index"
    );
    let refreshed = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "beta",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search for the new content");
    assert_eq!(refreshed.results.len(), 1);
    assert_eq!(refreshed.results[0].id, legacy_id);

    let (_, stored) = store
        .get_row("probe", legacy_id, false)
        .await
        .expect("read the updated row")
        .expect("the legacy row still exists");
    assert_eq!(stored.content, "beta term");

    let edges = store.list_edges("probe").await.expect("list edges");
    assert!(
        edges.iter().any(|(from, relation, to, _)| from == legacy_id
            && relation == "RELATES_TO"
            && to == "edge-target"),
        "the update must not drop the row's edges: {edges:?}"
    );
}
