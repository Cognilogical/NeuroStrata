//! A scan widened past rows the caller may not read stops once it holds the
//! page the caller shows, not every candidate it asked for.

use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

/// Ten readable rows closest to the query, then 4100 rows only alice may
/// read: past the 4000-row bound of a 100-row request.
async fn crowded_store() -> LadybugStore {
    let store = retired_test_store().await;
    let open = retired_test_payload("fact", "agent", json!({}));
    // An ordinary write first records the store's embedding identity.
    store
        .upsert("probe", "seed", vec![1.0, 0.5, 0.0, 0.0], open.clone())
        .await
        .unwrap();
    store
        .create_rows_for_test("probe", "open", 10, &[1.0, 0.0, 0.0, 0.0], &open)
        .await
        .unwrap();
    let secret = retired_test_payload("fact", "kenton", json!({ "visible_to": ["alice"] }));
    store
        .create_rows_for_test("probe", "secret", 4100, &[1.0, 0.5, 0.0, 0.0], &secret)
        .await
        .unwrap();
    store
}

async fn search_for_bob(
    store: &LadybugStore,
    shown: Option<usize>,
) -> crate::traits::DomainSearchOutcome {
    store
        .search_hybrid_with_domain(HybridDomainSearchRequest {
            principal: "bob",
            namespace: "probe",
            vector: vec![1.0, 0.0, 0.0, 0.0],
            limit: 100,
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &[],
            query_text: None,
            exact: false,
            search_mode: crate::traits::SearchMode::Default,
            shown,
            keeps: None,
        })
        .await
        .unwrap()
}

/// Bob reads eleven rows: enough for a five-row page, so the scan neither
/// widens to its bound nor says it is incomplete; asked for all 100, it does.
#[tokio::test]
async fn a_scan_holding_the_shown_page_is_complete() {
    let store = crowded_store().await;
    let page = search_for_bob(&store, Some(5)).await;
    assert!(!page.incomplete, "the shown page is full");
    assert!(page.results.iter().all(|r| !r.id.starts_with("secret-")));
    assert!(page.results.len() >= 5, "{:?}", page.results.len());
    let all = search_for_bob(&store, None).await;
    assert!(all.incomplete, "eleven readable rows are fewer than 100");
}
