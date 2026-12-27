use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

#[tokio::test]
async fn lexical_snapshot_continuation_expands_parent_domain() {
    let store = retired_test_store().await;
    let entries = vec![
        json!({"slug":"auth","parent":null,"aliases":[],"concept_iri":null}),
        json!({"slug":"tls","parent":"auth","aliases":[],"concept_iri":null}),
    ];
    let registry = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "system".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: crate::registry::registry_metadata_v2(&entries),
    };
    store
        .upsert(
            "probe",
            &crate::registry::registry_row_id("probe"),
            vec![0.0; 4],
            registry,
        )
        .await
        .unwrap();
    let child_payload = retired_test_payload("fact", "owner", json!({"domain": "tls"}));
    store
        .upsert(
            "probe",
            "child-domain-row",
            vec![0.0; 4],
            child_payload.clone(),
        )
        .await
        .unwrap();
    let child_result = crate::traits::SearchResult {
        id: "child-domain-row".to_string(),
        score: 1.0,
        payload: child_payload,
        evidence: None,
    };

    let kept = revalidate_lexical_snapshot_page(
        &store,
        "probe",
        vec![child_result],
        "admin",
        false,
        false,
        true,
        &["auth".to_string()],
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        kept.len(),
        1,
        "parent continuation must retain its child-domain row"
    );
}

#[tokio::test]
async fn lexical_snapshot_continuation_preserves_domain_fallback() {
    let store = retired_test_store().await;
    let outside_payload = retired_test_payload("fact", "owner", json!({"domain": "gamma"}));
    store
        .upsert(
            "probe",
            "outside-domain-row",
            vec![0.0; 4],
            outside_payload.clone(),
        )
        .await
        .unwrap();
    let outside_result = crate::traits::SearchResult {
        id: "outside-domain-row".to_string(),
        score: 1.0,
        payload: outside_payload,
        evidence: None,
    };

    let kept = revalidate_lexical_snapshot_page(
        &store,
        "probe",
        vec![outside_result],
        "admin",
        false,
        false,
        true,
        &["auth".to_string()],
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        kept.len(),
        1,
        "fallback continuation must not regain a domain veto"
    );
}

#[tokio::test]
async fn lexical_revalidation_drops_rows_archived_after_hydration() {
    let store = retired_test_store().await;
    let payload = retired_test_payload("fact", "owner", json!({}));
    store
        .upsert("probe", "revoked", vec![0.0; 4], payload.clone())
        .await
        .unwrap();
    let (_, hydrated) = store.get("probe", "revoked").await.unwrap().unwrap();
    let result = crate::traits::SearchResult {
        id: "revoked".to_string(),
        score: 0.0,
        payload: hydrated,
        evidence: None,
    };
    // A writer archives the row between hydration and the return.
    let mut archived = payload.clone();
    archived.metadata = json!({"archived": true});
    store
        .upsert("probe", "revoked", vec![0.0; 4], archived)
        .await
        .unwrap();
    let active = store
        .with_conn(|conn| Ok(ActiveGenerations::read(conn, "probe")))
        .await
        .unwrap();
    let kept = revalidate_lexical_results(
        &store,
        RevalidateRequest {
            namespace: "probe",
            results: vec![result],
            active: &active,
            principal: "owner",
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &[],
            check_domain: false,
        },
    )
    .await
    .unwrap();
    assert!(
        kept.is_empty(),
        "a row archived after hydration must be dropped just before return"
    );
}

#[tokio::test]
async fn lexical_revalidation_rechecks_domain_on_refreshed_payload() {
    let store = retired_test_store().await;
    let payload = retired_test_payload("fact", "owner", json!({"domain": "alpha"}));
    store
        .upsert("probe", "drift", vec![0.0; 4], payload.clone())
        .await
        .unwrap();
    let (_, hydrated) = store.get("probe", "drift").await.unwrap().unwrap();
    let result = crate::traits::SearchResult {
        id: "drift".to_string(),
        score: 0.0,
        payload: hydrated,
        evidence: None,
    };
    // A writer moves the row out of the requested domain between hydration
    // and final revalidation.
    let mut moved = payload.clone();
    moved.metadata = json!({"domain": "beta"});
    store
        .upsert("probe", "drift", vec![0.0; 4], moved)
        .await
        .unwrap();
    let active = store
        .with_conn(|conn| Ok(ActiveGenerations::read(conn, "probe")))
        .await
        .unwrap();
    let kept = revalidate_lexical_results(
        &store,
        RevalidateRequest {
            namespace: "probe",
            results: vec![result],
            active: &active,
            principal: "owner",
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &["alpha".to_string()],
            check_domain: true,
        },
    )
    .await
    .unwrap();
    assert!(
        kept.is_empty(),
        "a row whose refreshed payload left the requested domain must not surface"
    );
}

#[tokio::test]
async fn lexical_revalidation_uses_fresh_retirement_timestamp() {
    let store = retired_test_store().await;
    let expired_at = chrono::Utc::now().timestamp() - 1;
    let payload = retired_test_payload("fact", "owner", json!({"valid_to": expired_at}));
    store
        .upsert("probe", "expiring", vec![0.0; 4], payload)
        .await
        .unwrap();
    let (_, hydrated) = store.get("probe", "expiring").await.unwrap().unwrap();
    let result = crate::traits::SearchResult {
        id: "expiring".to_string(),
        score: 0.0,
        payload: hydrated,
        evidence: None,
    };
    let active = store
        .with_conn(|conn| Ok(ActiveGenerations::read(conn, "probe")))
        .await
        .unwrap();
    let kept = revalidate_lexical_results(
        &store,
        RevalidateRequest {
            namespace: "probe",
            results: vec![result],
            active: &active,
            principal: "owner",
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &[],
            check_domain: false,
        },
    )
    .await
    .unwrap();
    assert!(
        kept.is_empty(),
        "final revalidation must use the current time, not the hydration timestamp"
    );
}
