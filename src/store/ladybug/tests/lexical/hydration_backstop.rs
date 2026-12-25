use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use crate::store::ladybug::tests::lexical::support::corrupted_index_search_ids;
use serde_json::json;

#[tokio::test]
async fn lexical_backstop_archived_index_corruption() {
    let ids = corrupted_index_search_ids("archived").await;
    assert!(
        ids.is_empty(),
        "archived-corrupted row must not surface via search_lexical, got: {ids:?}"
    );
}

#[tokio::test]
async fn lexical_backstop_conflicting_index_corruption() {
    let ids = corrupted_index_search_ids("conflicting").await;
    assert!(
        ids.is_empty(),
        "conflicting-corrupted row must not surface via search_lexical, got: {ids:?}"
    );
}

#[tokio::test]
async fn lexical_backstop_registry_index_corruption() {
    let ids = corrupted_index_search_ids("registry").await;
    assert!(
        ids.is_empty(),
        "registry-corrupted row must not surface via search_lexical, got: {ids:?}"
    );
}

#[tokio::test]
async fn lexical_backstop_structural_index_corruption() {
    let ids = corrupted_index_search_ids("structural").await;
    assert!(
        ids.is_empty(),
        "structural-corrupted row must not surface via search_lexical, got: {ids:?}"
    );
}

#[tokio::test]
async fn lexical_backstop_valid_to_index_corruption() {
    let ids = corrupted_index_search_ids("valid_to").await;
    assert!(
        ids.is_empty(),
        "valid_to-corrupted row must not surface via search_lexical, got: {ids:?}"
    );
}

#[tokio::test]
async fn lexical_backstop_visible_to_index_corruption() {
    let ids = corrupted_index_search_ids("visible_to").await;
    assert!(
        ids.is_empty(),
        "visible_to-corrupted row must not surface via search_lexical, got: {ids:?}"
    );
}

#[tokio::test]
async fn lexical_backstop_integer_archived_index_corruption() {
    let ids = corrupted_index_search_ids("archived-int").await;
    assert!(
            ids.is_empty(),
            "integer-archived row must be an archived tombstone even when its index doc says otherwise, got: {ids:?}"
        );
}

#[tokio::test]
async fn lexical_backstop_domain_index_corruption() {
    let store = retired_test_store().await;
    let id = "corrupt-domain";
    let mut payload = retired_test_payload("fact", "owner", json!({"domain": "alpha"}));
    payload.content = "domaincorrupttoken row".to_string();
    store
        .upsert("probe", id, vec![0.0; 4], payload.clone())
        .await
        .unwrap();
    store.ensure_lexical_loaded("probe").await.unwrap();
    let mut doctored = LadybugStore::lexical_doc("probe", id, &payload);
    doctored.domains = vec!["beta".to_string()];
    store
        .lexical
        .write()
        .expect("lexical index lock")
        .upsert(doctored);
    let raw_options = crate::fts::SearchOptions {
        domains: vec!["beta".to_string()],
        limit: 10,
        ..crate::fts::SearchOptions::default()
    };
    let raw_ids = store
        .lexical
        .read()
        .expect("lexical index lock")
        .search("probe", "domaincorrupttoken", &raw_options)
        .hits
        .into_iter()
        .map(|hit| hit.id)
        .collect::<Vec<_>>();
    assert!(
        raw_ids.iter().any(|raw_id| raw_id == id),
        "doctored domain index doc must be matched by the raw query, got: {raw_ids:?}"
    );
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "domaincorrupttoken",
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["beta".to_string()],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search as admin");
    assert!(
        outcome.results.is_empty(),
        "row stored in domain alpha must not surface for a beta domain query, got: {:?}",
        outcome
            .results
            .iter()
            .map(|r| r.id.clone())
            .collect::<Vec<_>>()
    );
}
