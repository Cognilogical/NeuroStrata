use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

#[tokio::test]
async fn lexical_search_domain_fallback_keeps_out_of_domain_hits() {
    let store = retired_test_store().await;
    for i in 0..3 {
        let mut payload = retired_test_payload("fact", "owner", json!({"domain": "gamma"}));
        payload.content = "domainmissfallbacktoken candidate row".to_string();
        store
            .upsert("probe", &format!("miss-{i}"), vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    store.ensure_lexical_loaded("probe").await.unwrap();
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "domainmissfallbacktoken",
            limit: 3,
            include_tasks: false,
            include_archived: false,
            domains: &["beta".to_string()],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search as admin");
    assert_eq!(
        outcome.results.len(),
        3,
        "the documented no-domain-hits fallback must return unfiltered matches, got: {:?}",
        outcome
            .results
            .iter()
            .map(|r| r.id.clone())
            .collect::<Vec<_>>()
    );
    assert!(
        !outcome.domain_filter_applied,
        "fallback must report the domain filter as not applied"
    );
}

#[tokio::test]
async fn lexical_domain_fallback_honors_continuation_offset() {
    let store = retired_test_store().await;
    for i in 0..3 {
        let mut payload = retired_test_payload("fact", "owner", json!({"domain": "gamma"}));
        payload.content = "fallbackoffsettoken candidate row".to_string();
        store
            .upsert("probe", &format!("fb-{i}"), vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    store.ensure_lexical_loaded("probe").await.unwrap();
    let outcome = search_lexical_paged(
        &store,
        "probe",
        "fallbackoffsettoken",
        2,
        2,
        false,
        false,
        &["beta".to_string()],
        "admin",
        2,
    )
    .await
    .expect("paged fallback search");
    let ids = outcome
        .results
        .iter()
        .map(|r| r.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["fb-2".to_string()],
        "the unfiltered fallback must apply the caller's offset too"
    );
}

#[tokio::test]
async fn lexical_search_reports_incomplete_when_request_exceeds_cap() {
    let store = retired_test_store().await;
    for i in 0..(MAX_LEXICAL_SCAN_ROWS + 2) {
        let mut payload = retired_test_payload("fact", "owner", json!({}));
        payload.content = "captrunctoken candidate row".to_string();
        store
            .upsert("probe", &format!("cap-{i:04}"), vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    store.ensure_lexical_loaded("probe").await.unwrap();
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "captrunctoken",
            limit: MAX_LEXICAL_SCAN_ROWS + 4,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search as admin");
    assert_eq!(
        outcome.results.len(),
        MAX_LEXICAL_SCAN_ROWS,
        "the scan cap bounds the page"
    );
    assert!(
        outcome.incomplete,
        "a request larger than the scan cap must be reported as truncated"
    );
}

#[tokio::test]
async fn lexical_search_paged_offset_continues_below_consumed_prefix() {
    let store = retired_test_store().await;
    for i in 0..6 {
        let mut payload = retired_test_payload("fact", "owner", json!({}));
        payload.content = format!("pagetoken candidate row {i}");
        store
            .upsert("probe", &format!("page-{i}"), vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    store.ensure_lexical_loaded("probe").await.unwrap();
    let outcome = search_lexical_paged(
        &store,
        "probe",
        "pagetoken",
        3,
        2,
        false,
        false,
        &[],
        "admin",
        2,
    )
    .await
    .expect("paged lexical search");
    let ids = outcome
        .results
        .iter()
        .map(|r| r.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["page-3".to_string(), "page-4".to_string()],
        "offset must skip candidates consumed by an earlier page"
    );
    assert_eq!(
        outcome.next_offset, 5,
        "the cursor must resume after the last candidate this page examined"
    );
}

#[tokio::test]
async fn lexical_search_next_offset_counts_vetoed_candidates() {
    let store = retired_test_store().await;
    let token = "veto-offset-token";
    for i in 0..3 {
        let id = format!("archived-{i}");
        let mut payload = retired_test_payload("fact", "owner", json!({"archived": true}));
        payload.content = format!("{token} candidate row {i}");
        store
            .upsert("probe", &id, vec![0.0; 4], payload.clone())
            .await
            .unwrap();
        store.ensure_lexical_loaded("probe").await.unwrap();
        let mut doctored = LadybugStore::lexical_doc("probe", &id, &payload);
        doctored.archived = false;
        store
            .lexical
            .write()
            .expect("lexical index lock")
            .upsert(doctored);
    }
    for i in 3..5 {
        let id = format!("visible-{i}");
        let mut payload = retired_test_payload("fact", "owner", json!({}));
        payload.content = format!("{token} candidate row {i}");
        store
            .upsert("probe", &id, vec![0.0; 4], payload)
            .await
            .unwrap();
        store.ensure_lexical_loaded("probe").await.unwrap();
    }
    let outcome = search_lexical_paged(&store, "probe", token, 0, 2, false, false, &[], "admin", 2)
        .await
        .expect("lexical paged search");
    let ids = outcome
        .results
        .iter()
        .map(|r| r.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["visible-3".to_string(), "visible-4".to_string()],
        "both visible rows must be returned, got: {ids:?}"
    );
    assert_eq!(
        outcome.next_offset, 5,
        "three examined vetoes plus two delivered candidates must advance the diagnostic cursor"
    );
}

#[tokio::test]
async fn lexical_paged_offset_can_reach_past_scan_cap() {
    let store = retired_test_store().await;
    for i in 0..(MAX_LEXICAL_SCAN_ROWS + 4) {
        let mut payload = retired_test_payload("fact", "owner", json!({}));
        payload.content = "pastcaptoken candidate row".to_string();
        store
            .upsert("probe", &format!("pastcap-{i:04}"), vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    store.ensure_lexical_loaded("probe").await.unwrap();
    let outcome = search_lexical_paged(
        &store,
        "probe",
        "pastcaptoken",
        MAX_LEXICAL_SCAN_ROWS,
        2,
        false,
        false,
        &[],
        "admin",
        2,
    )
    .await
    .expect("paged lexical search past the cap");
    assert_eq!(
        outcome.results.len(),
        2,
        "a continuation at the scan cap must still examine later candidates"
    );
}

#[tokio::test]
async fn lexical_exhausted_short_page_is_not_incomplete() {
    let store = retired_test_store().await;
    for i in 0..2 {
        let mut payload = retired_test_payload("fact", "owner", json!({}));
        payload.content = "exhausttoken candidate row".to_string();
        store
            .upsert("probe", &format!("exhaust-{i}"), vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    store.ensure_lexical_loaded("probe").await.unwrap();
    let outcome = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "exhausttoken",
            limit: 300,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "admin",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search");
    assert_eq!(outcome.results.len(), 2);
    assert!(
        !outcome.incomplete,
        "a fetch that returned fewer candidates than the window is exhausted"
    );
}

#[tokio::test]
async fn lexical_search_limit_fills_with_visible_results_past_restricted_top_hits() {
    let store = retired_test_store().await;
    for id in ["a-restricted-1", "a-restricted-2"] {
        let mut payload = retired_test_payload(
            "fact",
            "owner",
            json!({"visible_to": [{"principal": "alice", "role": "viewer"}]}),
        );
        payload.content = "quixotic fillterm row".to_string();
        store
            .upsert("probe", id, vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    for id in ["b-visible-1", "b-visible-2", "b-visible-3"] {
        let mut payload = retired_test_payload("fact", "owner", json!({}));
        payload.content = "quixotic fillterm row".to_string();
        store
            .upsert("probe", id, vec![0.0; 4], payload)
            .await
            .unwrap();
    }
    let bob = store
        .search_lexical(crate::traits::LexicalSearchRequest {
            namespace: "probe",
            query: "quixotic",
            limit: 3,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            principal: "bob",
            fuzzy_max_distance: 2,
        })
        .await
        .expect("lexical search as bob");
    let bob_ids: Vec<String> = bob.results.iter().map(|r| r.id.clone()).collect();
    assert_eq!(
            bob_ids,
            vec![
                "b-visible-1".to_string(),
                "b-visible-2".to_string(),
                "b-visible-3".to_string()
            ],
            "bob must get a full limit of visible results past the restricted top hits, got: {bob_ids:?}"
        );
}
