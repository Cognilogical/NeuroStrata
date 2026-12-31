use super::*;
use crate::store::ladybug::tests::common::retired_test_store;
use crate::store::ladybug::tests::lexical::support::tantivy_exclusion_payload;
use serde_json::json;

#[tokio::test]
async fn par02_tantivy_upsert_path_excludes_registry_and_conflicting_rows() {
    // lexical_apply_doc rebuilds a payload from the LexicalDoc before
    // calling upsert_memory; the registry/conflicting flags decided in
    // lexical_doc must survive that reconstruction, or excluded rows are
    // indexed and surface in Tantivy search until the next rebuild.
    let store = retired_test_store().await;
    *store.tantivy_lexical.write().unwrap() =
        Some(crate::lexical::TantivyLexicalIndex::open_in_ram().unwrap());

    let registry_payload = tantivy_exclusion_payload(
        "zebratoken registry row",
        crate::registry::registry_metadata(&["auth".to_string()]),
    );
    let conflicting_payload = tantivy_exclusion_payload(
        "zebratoken conflicting row",
        json!({"mesh": {"conflict": true}}),
    );
    let clean_payload = tantivy_exclusion_payload("zebratoken clean row", json!({}));

    store.lexical_apply_doc(LadybugStore::lexical_doc(
        "probe",
        "registry-row",
        &registry_payload,
    ));
    store.lexical_apply_doc(LadybugStore::lexical_doc(
        "probe",
        "conflicting-row",
        &conflicting_payload,
    ));
    store.lexical_apply_doc(LadybugStore::lexical_doc(
        "probe",
        "clean-row",
        &clean_payload,
    ));

    let guard = store.tantivy_lexical.read().unwrap();
    let idx = guard.as_ref().expect("tantivy open");
    let hits = idx
        .search("probe", "zebratoken", 10, true, true, None)
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert!(
        ids.contains(&"clean-row"),
        "clean row must be indexed, got: {ids:?}"
    );
    assert!(
        !ids.contains(&"registry-row"),
        "registry row must not be indexed via the upsert path, got: {ids:?}"
    );
    assert!(
        !ids.contains(&"conflicting-row"),
        "mesh-conflicting row must not be indexed via the upsert path, got: {ids:?}"
    );
}

#[tokio::test]
async fn par02_tantivy_hydration_excludes_registry_and_conflicting_rows() {
    // Defense in depth at hydration: a stale index entry whose stored
    // row is a registry or mesh-conflicting row must not surface from
    // search_tantivy_lexical even when the entry carries no exclusion
    // metadata.
    let store = retired_test_store().await;
    let registry_payload = tantivy_exclusion_payload(
        "zebratoken registry row",
        crate::registry::registry_metadata(&["auth".to_string()]),
    );
    let conflicting_payload = tantivy_exclusion_payload(
        "zebratoken conflicting row",
        json!({"mesh": {"conflict": true}}),
    );
    let clean_payload = tantivy_exclusion_payload("zebratoken clean row", json!({}));
    // Store rows first (Tantivy not yet open, so nothing indexes live).
    store
        .upsert(
            "probe",
            "registry-row",
            vec![0.0; 4],
            registry_payload.clone(),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "conflicting-row",
            vec![0.0; 4],
            conflicting_payload.clone(),
        )
        .await
        .unwrap();
    store
        .upsert("probe", "clean-row", vec![0.0; 4], clean_payload.clone())
        .await
        .unwrap();

    // Seed a stale index: same ids/content, exclusion metadata stripped.
    let idx = crate::lexical::TantivyLexicalIndex::open_in_ram().unwrap();
    for (id, payload) in [
        ("registry-row", &registry_payload),
        ("conflicting-row", &conflicting_payload),
        ("clean-row", &clean_payload),
    ] {
        let mut stale = payload.clone();
        stale.metadata = json!({});
        idx.upsert_memory("probe", id, &stale).unwrap();
    }
    *store.tantivy_lexical.write().unwrap() = Some(idx);

    let outcome = store
        .search_tantivy_lexical(
            "probe",
            "zebratoken",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "tester",
            },
        )
        .await
        .unwrap();
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"clean-row"),
        "clean row must surface, got: {ids:?}"
    );
    assert!(
        !ids.contains(&"registry-row"),
        "registry row must not surface from tantivy search, got: {ids:?}"
    );
    assert!(
        !ids.contains(&"conflicting-row"),
        "mesh-conflicting row must not surface from tantivy search, got: {ids:?}"
    );
}

#[tokio::test]
async fn par02_tantivy_hydration_excludes_retired_rows() {
    // A stale Tantivy entry (exclusion metadata stripped) must not
    // surface rows retired under is_retired_at semantics: valid_to 0 and
    // unparseable non-null valid_to both read as retired.
    let store = retired_test_store().await;
    let zero_payload = tantivy_exclusion_payload("retiretoken zero row", json!({"valid_to": 0}));
    let soon_payload =
        tantivy_exclusion_payload("retiretoken soon row", json!({"valid_to": "soon"}));
    let clean_payload = tantivy_exclusion_payload("retiretoken clean row", json!({}));
    for (id, payload) in [
        ("retired-zero", &zero_payload),
        ("retired-soon", &soon_payload),
        ("clean-row", &clean_payload),
    ] {
        store
            .upsert("probe", id, vec![1.0, 0.0, 0.0, 0.0], payload.clone())
            .await
            .unwrap();
    }
    // Control: the vector/domain path already excludes both retired rows.
    let control = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: vec![1.0, 0.0, 0.0, 0.0],
            limit: 10,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: None,
            exact: false,
        })
        .await
        .unwrap();
    let control_ids: Vec<&str> = control.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        control_ids.contains(&"clean-row"),
        "control must surface the clean row, got: {control_ids:?}"
    );
    assert!(
        !control_ids.contains(&"retired-zero") && !control_ids.contains(&"retired-soon"),
        "control must exclude both retired rows, got: {control_ids:?}"
    );
    // Seed a stale Tantivy index: same ids/content, metadata stripped.
    let idx = crate::lexical::TantivyLexicalIndex::open_in_ram().unwrap();
    for (id, payload) in [
        ("retired-zero", &zero_payload),
        ("retired-soon", &soon_payload),
        ("clean-row", &clean_payload),
    ] {
        let mut stale = payload.clone();
        stale.metadata = json!({});
        idx.upsert_memory("probe", id, &stale).unwrap();
    }
    *store.tantivy_lexical.write().unwrap() = Some(idx);
    let outcome = store
        .search_tantivy_lexical(
            "probe",
            "retiretoken",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "tester",
            },
        )
        .await
        .unwrap();
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"clean-row"),
        "clean row must surface, got: {ids:?}"
    );
    assert!(
        !ids.contains(&"retired-zero"),
        "valid_to:0 row must not surface, got: {ids:?}"
    );
    assert!(
        !ids.contains(&"retired-soon"),
        "valid_to:\"soon\" row must not surface, got: {ids:?}"
    );
}

/// PR #736 Codex P2: a future float or RFC 3339 `valid_to` is live under
/// the unified retirement parser, so a Tantivy rebuild must index the
/// normalized epoch. The raw-integer read dropped both shapes to epoch
/// 0 (present, past) and filtered live rows as expired after rebuild.
#[tokio::test]
async fn tantivy_rebuild_normalizes_future_float_and_rfc3339_valid_to() {
    let store = retired_test_store().await;
    let now = chrono::Utc::now().timestamp();
    let future = now + 86_400;
    for (id, meta) in [
        ("float-live", json!({ "valid_to": future as f64 })),
        ("rfc-live", json!({ "valid_to": "2999-01-01T00:00:00Z" })),
        ("float-dead", json!({ "valid_to": (now - 10) as f64 })),
        ("rfc-dead", json!({ "valid_to": "2000-01-01T00:00:00Z" })),
    ] {
        store
            .upsert(
                "probe",
                id,
                vec![0.0; 4],
                tantivy_exclusion_payload("rebuildtoken row", meta),
            )
            .await
            .unwrap();
    }
    // The store predicate itself reads both future shapes as live.
    assert!(!is_retired_at(&json!({ "valid_to": future as f64 }), now));
    assert!(!is_retired_at(
        &json!({ "valid_to": "2999-01-01T00:00:00Z" }),
        now
    ));
    store.rebuild_tantivy_lexical(Some("probe")).await.unwrap();
    let outcome = store
        .search_tantivy_lexical(
            "probe",
            "rebuildtoken",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "tester",
            },
        )
        .await
        .unwrap();
    let ids: Vec<&str> = outcome.results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"float-live"),
        "future float valid_to must survive rebuild as live, got: {ids:?}"
    );
    assert!(
        ids.contains(&"rfc-live"),
        "future RFC3339 valid_to must survive rebuild as live, got: {ids:?}"
    );
    assert!(
        !ids.contains(&"float-dead"),
        "past float valid_to must stay expired, got: {ids:?}"
    );
    assert!(
        !ids.contains(&"rfc-dead"),
        "past RFC3339 valid_to must stay expired, got: {ids:?}"
    );
}
