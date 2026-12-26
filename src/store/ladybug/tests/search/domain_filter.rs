use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

#[tokio::test]
async fn a_domain_filter_narrows_the_candidates_to_the_matching_domain() {
    let dir = std::env::temp_dir().join(format!("ns-domain-filter-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];

    // Two facts with different domains
    store
        .upsert(
            "probe",
            "auth-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "domain": "auth" })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "database-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "domain": "database" })),
        )
        .await
        .unwrap();

    // Search with domain filter for "database" only
    let outcome = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: query_vec,
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["database".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();

    assert_eq!(outcome.mode, crate::traits::DomainMatchMode::Domain);
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"database-fact"),
        "database-fact should be returned"
    );
    assert!(
        !ids.contains(&"auth-fact"),
        "auth-fact should be filtered out"
    );
}

#[tokio::test]
async fn a_domain_filter_that_would_empty_the_candidates_falls_back_to_the_unfiltered_rows() {
    let dir = std::env::temp_dir().join(format!("ns-domain-fallback-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];

    // One fact with domain "auth"
    store
        .upsert(
            "probe",
            "auth-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "domain": "auth" })),
        )
        .await
        .unwrap();

    // Search with domain filter for "database" (no match)
    let outcome = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: query_vec,
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["database".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();

    assert_eq!(outcome.mode, crate::traits::DomainMatchMode::Vector);
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"auth-fact"),
        "auth-fact should be returned via fallback"
    );
}

#[tokio::test]
async fn a_legacy_free_text_domain_matches_the_slug_at_comparison_time() {
    let dir = std::env::temp_dir().join(format!("ns-domain-legacy-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];

    // One fact with legacy free-text domain "Database Access"
    // Seeded straight into the store (not through the add path)
    store
        .upsert(
            "probe",
            "legacy-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "domain": "Database Access" })),
        )
        .await
        .unwrap();

    // Search with the normalized slug "database-access"
    let outcome = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: query_vec,
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["database-access".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();

    assert_eq!(outcome.mode, crate::traits::DomainMatchMode::Domain);
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"legacy-fact"),
        "legacy-fact should match the normalized slug"
    );

    // Verify the stored metadata still has the original free-text value
    // Use a fresh get() read-back to assert no migration occurred.
    let stored = store.get("probe", "legacy-fact").await.unwrap().unwrap();
    let stored_domain = stored.1.metadata.get("domain").and_then(|v| v.as_str());
    assert_eq!(
        stored_domain,
        Some("Database Access"),
        "stored domain must remain unchanged"
    );
}

#[tokio::test]
async fn a_filtered_search_with_limit_below_unfiltered_count_returns_only_matching_rows() {
    let dir = std::env::temp_dir().join(format!("ns-domain-filter-limit-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];

    // Seed 5 rows with domain "other" (won't match) and 1 row with domain "target" (will match).
    // Limit is 3, so unfiltered all_primaries would exceed limit (6 > 3),
    // but only the one "target" row should pass the filter.
    for i in 0..5 {
        store
            .upsert(
                "probe",
                &format!("other-fact-{}", i),
                query_vec.clone(),
                retired_test_payload("fact", "agent", json!({ "domain": "other" })),
            )
            .await
            .unwrap();
    }
    store
        .upsert(
            "probe",
            "target-fact",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "domain": "target" })),
        )
        .await
        .unwrap();

    // Search with domain filter for "target" only, limit = 3
    let outcome = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: query_vec.clone(),
            limit: 3,
            include_tasks: false,
            include_archived: false,
            domains: &["target".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();

    // Filter applied successfully: only the matching row returned, mode is Domain
    assert_eq!(outcome.mode, crate::traits::DomainMatchMode::Domain);
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids.len(), 1, "only the matching row should be returned");
    assert!(
        ids.contains(&"target-fact"),
        "target-fact should be returned"
    );

    // Verify that unfiltered set really did exceed limit (otherwise test is vacuous)
    let unfiltered = store
        .search("probe", query_vec.clone(), 10, false, false)
        .await
        .unwrap();
    assert!(
        unfiltered.len() > 3,
        "unfiltered set must exceed limit for the stop condition to be meaningful"
    );
}

#[tokio::test]
async fn mock_store_search_with_domain_matches_real_store_behaviour() {
    use crate::guard::testkit::MockStore;
    use crate::traits::VectorStore;

    // Build a REAL store and a MOCK store
    let real = retired_test_store().await;
    let mock = MockStore::new();
    let namespace = "probe";

    // Seed IDENTICAL rows into both stores
    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let payload_auth = retired_test_payload("fact", "agent", json!({ "domain": "auth" }));
    let payload_db = retired_test_payload("fact", "agent", json!({ "domain": "database" }));
    let payload_legacy =
        retired_test_payload("fact", "agent", json!({ "domain": "Database Access" }));

    // Insert into real store
    real.upsert(
        namespace,
        "auth-fact",
        query_vec.clone(),
        payload_auth.clone(),
    )
    .await
    .unwrap();
    real.upsert(
        namespace,
        "database-fact",
        query_vec.clone(),
        payload_db.clone(),
    )
    .await
    .unwrap();
    real.upsert(
        namespace,
        "legacy-fact",
        query_vec.clone(),
        payload_legacy.clone(),
    )
    .await
    .unwrap();

    // Insert into mock store
    mock.upsert(namespace, "auth-fact", query_vec.clone(), payload_auth)
        .await
        .unwrap();
    mock.upsert(namespace, "database-fact", query_vec.clone(), payload_db)
        .await
        .unwrap();
    mock.upsert(namespace, "legacy-fact", query_vec.clone(), payload_legacy)
        .await
        .unwrap();

    // Helper to get sorted IDs from a DomainSearchOutcome
    let sorted_ids = |outcome: &crate::traits::DomainSearchOutcome| -> Vec<String> {
        let mut ids: Vec<String> = outcome.results.iter().map(|r| r.id.clone()).collect();
        ids.sort();
        ids
    };

    // Case A: key set matches exactly one row → mode Domain, only that row returned
    let real_outcome = real
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec.clone(),
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["database".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();
    let mock_outcome = mock
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec.clone(),
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["database".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();

    assert_eq!(real_outcome.mode, crate::traits::DomainMatchMode::Domain);
    assert_eq!(mock_outcome.mode, crate::traits::DomainMatchMode::Domain);
    assert_eq!(
        sorted_ids(&real_outcome),
        sorted_ids(&mock_outcome),
        "real and mock must return the same set of IDs for narrowing case"
    );
    assert_eq!(
        sorted_ids(&real_outcome),
        vec!["database-fact".to_string()],
        "only the matching row should be returned"
    );

    // Case B: key set matches nothing → soft fallback → mode Vector, all rows returned
    let real_outcome = real
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec.clone(),
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["nonexistent".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();
    let mock_outcome = mock
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec.clone(),
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["nonexistent".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();

    assert_eq!(real_outcome.mode, crate::traits::DomainMatchMode::Vector);
    assert_eq!(mock_outcome.mode, crate::traits::DomainMatchMode::Vector);
    assert_eq!(
        sorted_ids(&real_outcome),
        sorted_ids(&mock_outcome),
        "real and mock must return the same set of IDs for fallback case"
    );
    assert_eq!(
        sorted_ids(&real_outcome).len(),
        3,
        "all three rows should be returned via soft fallback"
    );

    // Case C: legacy free-text domain matches normalized slug at comparison time
    let real_outcome = real
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec.clone(),
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["database-access".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();
    let mock_outcome = mock
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec.clone(),
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &["database-access".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();

    assert_eq!(real_outcome.mode, crate::traits::DomainMatchMode::Domain);
    assert_eq!(mock_outcome.mode, crate::traits::DomainMatchMode::Domain);
    assert_eq!(
        sorted_ids(&real_outcome),
        sorted_ids(&mock_outcome),
        "real and mock must return the same set of IDs for legacy case"
    );
    assert!(
        sorted_ids(&real_outcome).contains(&"legacy-fact".to_string()),
        "legacy-fact should match the normalized slug"
    );

    // Case D: no filter (empty key set) → mode Vector, all rows returned
    let real_outcome = real
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec.clone(),
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();
    let mock_outcome = mock
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec,
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();

    assert_eq!(real_outcome.mode, crate::traits::DomainMatchMode::Vector);
    assert_eq!(mock_outcome.mode, crate::traits::DomainMatchMode::Vector);
    assert_eq!(
        sorted_ids(&real_outcome),
        sorted_ids(&mock_outcome),
        "real and mock must return the same set of IDs for empty key set"
    );
    assert_eq!(
        sorted_ids(&real_outcome).len(),
        3,
        "all three facts should be returned when no filter"
    );
}

#[tokio::test]
async fn mock_store_search_with_domain_honours_limit() {
    use crate::guard::testkit::MockStore;
    use crate::traits::{DomainMatchMode, VectorStore};

    let mock = MockStore::new();
    let namespace = "probe";

    // Seed: TWO rows matching "database", ONE row matching "auth", ONE row matching "compute"
    // This ensures the filtered branch has multiple matching rows to test truncation.
    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    for (id, domain) in [
        ("fact-db-1", "database"),
        ("fact-db-2", "database"),
        ("fact-auth", "auth"),
        ("fact-compute", "compute"),
    ] {
        let payload = retired_test_payload("fact", "agent", json!({ "domain": domain }));
        mock.upsert(namespace, id, query_vec.clone(), payload)
            .await
            .unwrap();
    }

    // Empty-key branch (domains = &[]): limit = 1 should return exactly 1 row
    let outcome = mock
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec.clone(),
            limit: 1,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();
    assert_eq!(outcome.mode, DomainMatchMode::Vector);
    assert_eq!(
        outcome.results.len(),
        1,
        "empty-key branch: limit=1 must return exactly 1 row"
    );

    // Filtered branch (domains = &["database"]): limit = 1 should return exactly 1 matching row
    // We seeded TWO "database" rows, so truncation must happen.
    let outcome = mock
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace,
            vector: query_vec,
            limit: 1,
            include_tasks: false,
            include_archived: false,
            domains: &["database".to_string()],
            query_text: None,
            exact: true,
        })
        .await
        .unwrap();
    assert_eq!(outcome.mode, DomainMatchMode::Domain);
    assert_eq!(
        outcome.results.len(),
        1,
        "filtered branch: limit=1 must return exactly 1 row (truncation)"
    );
    // The mock returns in insertion order, so the first matching row is "fact-db-1"
    assert_eq!(
        outcome.results[0].id, "fact-db-1",
        "filtered branch: must return the first matching row in insertion order"
    );
}
