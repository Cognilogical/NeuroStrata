use super::*;
use crate::store::ladybug::tests::common::{delete_row_raw, rule_payload};
use crate::store::ladybug::tests::ontology::support::{
    ontology_payload, ontology_row_metadata, rule_shape, seed_registry_row, seed_row,
    set_row_metadata, test_store, OWL,
};
use serde_json::json;

#[tokio::test]
async fn refresh_ontology_loads_active_ontology_rows_deterministically() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let row_ttl = |target: &str, child: &str| {
        format!(
            "@prefix owl: <{OWL}> .\n\
                 @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
                 <{thing}> owl:equivalentClass <{target}> .\n\
                 <https://example.org/{child}> rdfs:subClassOf <https://example.org/Parent> .\n"
        )
    };

    let mut early = ontology_row_metadata(10, None);
    early["ontology"]["ontology_iri"] = json!("https://example.org/onto/early");
    seed_row(
        &store,
        "probe",
        "onto-early",
        &ontology_payload(&row_ttl("https://example.org/Early", "EarlyChild"), early),
    )
    .await;

    // Same valid_from: the id breaks the tie, so onto-late-b is last.
    for (id, target, child) in [
        ("onto-late-a", "https://example.org/LateA", "LateAChild"),
        ("onto-late-b", "https://example.org/LateB", "LateBChild"),
    ] {
        seed_row(
            &store,
            "probe",
            id,
            &ontology_payload(&row_ttl(target, child), ontology_row_metadata(20, None)),
        )
        .await;
    }

    let mut archived = ontology_row_metadata(30, None);
    archived["archived"] = json!(true);
    seed_row(
        &store,
        "probe",
        "onto-archived",
        &ontology_payload(
            &row_ttl("https://example.org/Archived", "ArchivedChild"),
            archived,
        ),
    )
    .await;

    let mut expired = ontology_row_metadata(40, None);
    expired["valid_to"] = json!(1);
    seed_row(
        &store,
        "probe",
        "onto-expired",
        &ontology_payload(
            &row_ttl("https://example.org/Expired", "ExpiredChild"),
            expired,
        ),
    )
    .await;

    let mut conflicting = ontology_row_metadata(50, None);
    conflicting["mesh"] = json!({"conflict": true});
    seed_row(
        &store,
        "probe",
        "onto-conflicting",
        &ontology_payload(
            &row_ttl("https://example.org/Conflicting", "ConflictingChild"),
            conflicting,
        ),
    )
    .await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.equivalent_of(thing),
        Some("https://example.org/LateB".to_string()),
        "rows apply in (valid_from, id) order: the last active row wins"
    );
    for child in ["EarlyChild", "LateAChild", "LateBChild"] {
        assert!(
            idx.super_classes(&format!("https://example.org/{child}"))
                .contains("https://example.org/Parent"),
            "active ontology row '{child}' must contribute its subClassOf assertion"
        );
    }
    for child in ["ArchivedChild", "ExpiredChild", "ConflictingChild"] {
        assert!(
            idx.super_classes(&format!("https://example.org/{child}"))
                .is_empty(),
            "archived, expired, and conflicting row '{child}' must not load"
        );
    }
}

#[tokio::test]
async fn refresh_ontology_registry_metadata_wins_over_ontology_rows() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let row_only = "https://example.org/RowOnly";
    let registry_target = "https://example.org/RegistryTarget";
    let row_target = "https://example.org/RowTarget";
    let row_only_target = "https://example.org/RowOnlyTarget";
    let shape_iri = "https://example.org/PrecedenceShape";
    let rule_class = "https://neurostrata.org/vocab#Rule";
    let domain_path = "https://neurostrata.org/vocab#domain";

    let registry_shape = format!(
            "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             <{shape_iri}> a sh:NodeShape ;\n\
                 sh:targetClass <{rule_class}> ;\n\
                 sh:property [ sh:path <{domain_path}> ; sh:minCount 1 ; sh:message \"registry shape wins\" ] .\n"
        );
    let mut registry_metadata = crate::registry::registry_metadata(&[]);
    registry_metadata["vocabulary"] = json!({
        "equivalents": [[thing, registry_target]]
    });
    registry_metadata["shacl_shapes"] = json!(registry_shape);
    let registry_id = crate::registry::registry_row_id("probe");
    let registry_payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "owner".to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: registry_metadata,
    };
    seed_row(&store, "probe", &registry_id, &registry_payload).await;

    let row_shape = format!(
            "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             <{shape_iri}> a sh:NodeShape ;\n\
                 sh:targetClass <{rule_class}> ;\n\
                 sh:property [ sh:path <{domain_path}> ; sh:minCount 2 ; sh:message \"row shape loses\" ] .\n"
        );
    let row_vocabulary_ttl = format!(
        "@prefix owl: <{OWL}> .\n\
             <{thing}> owl:equivalentClass <{row_target}> .\n\
             <{row_only}> owl:equivalentClass <{row_only_target}> .\n"
    );
    seed_row(
        &store,
        "probe",
        "onto-precedence-vocabulary",
        &ontology_payload(
            &row_vocabulary_ttl,
            ontology_row_metadata(1, Some("ontology")),
        ),
    )
    .await;
    seed_row(
        &store,
        "probe",
        "onto-precedence-shape",
        &ontology_payload(&row_shape, ontology_row_metadata(2, Some("shacl"))),
    )
    .await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.equivalent_of(thing),
        Some(registry_target.to_string()),
        "registry vocabulary outranks an ontology row for the same term"
    );
    assert_eq!(
        idx.equivalent_of(row_only),
        Some(row_only_target.to_string()),
        "the ontology row still extends terms the registry does not define"
    );

    let payload = MemoryPayload {
        content: "rule body".to_string(),
        user_id: "u1".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"source": "owner", "enforcement": "ENFORCED"}),
    };
    let violations = idx.validate_strict_post_image(&payload);
    assert!(
        violations
            .iter()
            .any(|v| v.why.contains("registry shape wins")),
        "the registry shape must be the active definition: {violations:?}"
    );
    assert!(
        !violations.iter().any(|v| v.why.contains("row shape loses")),
        "a lower-priority ontology row shape must not survive the registry shape: {violations:?}"
    );
}

#[tokio::test]
async fn refresh_ontology_ignores_inactive_registry_metadata() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let target = "https://example.org/RegistryTarget";
    let mut metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    metadata["vocabulary"] = json!({"equivalents": [[thing, target]]});
    let payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "registry-owner".to_string(),
        memory_type: "context".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: metadata.clone(),
    };
    let registry_id = crate::registry::registry_row_id("probe");
    seed_row(&store, "probe", &registry_id, &payload).await;

    store.refresh_ontology("probe").await;
    assert_eq!(
        store.get_ontology("probe").equivalent_of(thing),
        Some(target.to_string()),
        "an active registry row contributes its vocabulary"
    );

    for (label, mark) in [
        ("archived", json!({"archived": true})),
        ("expired", json!({"valid_to": 1})),
        ("conflicting", json!({"mesh": {"conflict": true}})),
    ] {
        let mut inactive = metadata.clone();
        for (key, value) in mark.as_object().expect("inactive mark object") {
            inactive[key.as_str()] = value.clone();
        }
        set_row_metadata(&store, "probe", &registry_id, &inactive).await;
        store.refresh_ontology("probe").await;
        assert_eq!(
            store.get_ontology("probe").equivalent_of(thing),
            None,
            "inactive ({label}) registry metadata must not load"
        );
    }

    set_row_metadata(&store, "probe", &registry_id, &metadata).await;
    store.refresh_ontology("probe").await;
    assert_eq!(
        store.get_ontology("probe").equivalent_of(thing),
        Some(target.to_string()),
        "reactivating the registry row loads its metadata again"
    );
}

#[tokio::test]
async fn ontology_row_shapes_affect_strict_post_image_validation() {
    let (_dir, store) = test_store().await;
    let rule_class = "https://neurostrata.org/vocab#Rule";
    let payload = MemoryPayload {
        content: "rule body".to_string(),
        user_id: "u1".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"source": "owner", "enforcement": "ENFORCED"}),
    };
    let before = store
        .get_ontology("probe")
        .validate_strict_post_image(&payload);
    assert!(
        !before.iter().any(|v| v.why.contains("row domain required")),
        "without a refresh no ontology-row shape is loaded: {before:?}"
    );
    assert!(
        !before
            .iter()
            .any(|v| v.why.contains("row mentions required")),
        "without a refresh no ontology-row shape is loaded: {before:?}"
    );

    for (id, vf, path, message) in [
        (
            "onto-shape-domain",
            10,
            "https://neurostrata.org/vocab#domain",
            "row domain required",
        ),
        (
            "onto-shape-mentions",
            20,
            "https://neurostrata.org/vocab#mentions",
            "row mentions required",
        ),
    ] {
        let ttl = format!(
                "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
                 <https://example.org/{id}> a sh:NodeShape ;\n\
                     sh:targetClass <{rule_class}> ;\n\
                     sh:property [ sh:path <{path}> ; sh:minCount 1 ; sh:message \"{message}\" ] .\n"
            );
        seed_row(
            &store,
            "probe",
            id,
            &ontology_payload(&ttl, ontology_row_metadata(vf, Some("shacl"))),
        )
        .await;
    }

    store.refresh_ontology("probe").await;
    let after = store
        .get_ontology("probe")
        .validate_strict_post_image(&payload);
    assert!(
        after.iter().any(|v| v.why.contains("row domain required")),
        "the refreshed SHACL row must gate strict post-image validation: {after:?}"
    );
    assert!(
        after
            .iter()
            .any(|v| v.why.contains("row mentions required")),
        "SHACL rows are additive in deterministic order: {after:?}"
    );
}

#[tokio::test]
async fn refresh_ontology_skips_oversize_registry_shacl_without_partial_mutation() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let registry_target = "https://example.org/RegistryTarget";
    let oversize = format!(
        "{}\n# {}\n",
        rule_shape(
            "https://example.org/OversizeRegistryShape",
            "https://neurostrata.org/vocab#domain",
            "oversize registry shape must not load",
        ),
        "x".repeat(crate::store::ontology_catalog::MAX_ONTOLOGY_BYTES),
    );
    seed_registry_row(
        &store,
        &oversize,
        json!({"equivalents": [[thing, registry_target]]}),
    )
    .await;
    seed_row(
        &store,
        "probe",
        "onto-oversize-registry",
        &ontology_payload(
            &rule_shape(
                "https://example.org/RowShape",
                "https://neurostrata.org/vocab#mentions",
                "row shape still loads",
            ),
            ontology_row_metadata(1, Some("shacl")),
        ),
    )
    .await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.equivalent_of(thing),
        Some(registry_target.to_string()),
        "registry vocabulary still applies when its SHACL document is skipped"
    );
    let violations = idx.validate_strict_post_image(&rule_payload());
    assert!(
        !violations
            .iter()
            .any(|v| v.why.contains("oversize registry shape must not load")),
        "an oversize registry SHACL document must be skipped, not loaded: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.why.contains("row shape still loads")),
        "skipping registry SHACL must not poison ontology row shapes: {violations:?}"
    );
}

#[tokio::test]
async fn refresh_ontology_skips_malformed_registry_shacl_without_partial_mutation() {
    let (_dir, store) = test_store().await;
    let thing = "https://example.org/Thing";
    let registry_target = "https://example.org/RegistryTarget";
    seed_registry_row(
        &store,
        "<https://example.org/BrokenShape> a sh:NodeShape ;",
        json!({"equivalents": [[thing, registry_target]]}),
    )
    .await;
    seed_row(
        &store,
        "probe",
        "onto-malformed-registry",
        &ontology_payload(
            &rule_shape(
                "https://example.org/RowShape",
                "https://neurostrata.org/vocab#mentions",
                "row shape still loads",
            ),
            ontology_row_metadata(1, Some("shacl")),
        ),
    )
    .await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.equivalent_of(thing),
        Some(registry_target.to_string()),
        "registry vocabulary still applies when its SHACL document is malformed"
    );
    let violations = idx.validate_strict_post_image(&rule_payload());
    assert!(
            violations
                .iter()
                .any(|v| v.why.contains("row shape still loads")),
            "a malformed registry SHACL document must be skipped without partial mutation: {violations:?}"
        );
}

#[tokio::test]
async fn refresh_ontology_loads_v2_entries() {
    let dir = std::env::temp_dir().join(format!("ns-ontology-refresh-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let entries = vec![
        serde_json::json!({"slug":"auth","parent":null,"aliases":["authentication"],"concept_iri":null}),
        serde_json::json!({"slug":"tls","parent":"auth","aliases":["ssl"],"concept_iri":null}),
    ];
    let registry_id = crate::registry::registry_row_id("probe");
    let payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "system".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: crate::registry::registry_metadata_v2(&entries),
    };
    store
        .upsert("probe", &registry_id, query_vec, payload)
        .await
        .unwrap();

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.canonical_slug("authentication"),
        Some("auth".to_string())
    );
    assert!(idx.expand_domain("auth").contains(&"tls".to_string()));
}

#[tokio::test]
async fn refresh_ontology_keeps_the_cached_index_when_the_store_is_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let dir = std::env::temp_dir().join(format!("ns-ontology-busy-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let entries = vec![
        serde_json::json!({"slug":"auth","parent":null,"aliases":["authentication"],"concept_iri":null}),
        serde_json::json!({"slug":"tls","parent":"auth","aliases":["ssl"],"concept_iri":null}),
    ];
    let registry_id = crate::registry::registry_row_id("probe");
    let payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "system".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: crate::registry::registry_metadata_v2(&entries),
    };
    store
        .upsert("probe", &registry_id, vec![1.1, 0.0, 0.0, 0.0], payload)
        .await
        .unwrap();
    store.refresh_ontology("probe").await;
    assert_eq!(
        store.get_ontology("probe").canonical_slug("authentication"),
        Some("auth".to_string()),
        "the successful refresh seeds the cache"
    );

    let held = Arc::clone(&store.write_lock).lock_owned().await;
    store.refresh_ontology("probe").await;
    drop(held);

    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.canonical_slug("authentication"),
        Some("auth".to_string()),
        "a busy refresh must keep the last good index, not replace it with a default"
    );
    assert!(
        idx.expand_domain("auth").contains(&"tls".to_string()),
        "a busy refresh must keep the seeded domain tree"
    );
}

#[tokio::test]
async fn refresh_ontology_keeps_cached_index_on_ambiguous_registry_rows() {
    let dir = std::env::temp_dir().join(format!("ns-ontology-ambig-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let entries = vec![
        serde_json::json!({"slug":"auth","parent":null,"aliases":["authentication"],"concept_iri":null}),
        serde_json::json!({"slug":"tls","parent":"auth","aliases":["ssl"],"concept_iri":null}),
    ];
    let registry_id = crate::registry::registry_row_id("probe");
    let payload = MemoryPayload {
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
            &registry_id,
            vec![1.1, 0.0, 0.0, 0.0],
            payload.clone(),
        )
        .await
        .unwrap();
    store.refresh_ontology("probe").await;
    assert_eq!(
        store.get_ontology("probe").canonical_slug("authentication"),
        Some("auth".to_string()),
        "the successful refresh seeds the cache"
    );

    // Introduce ambiguity: two marked noncanonical registry rows and no qualifying canonical.
    let mut bad = payload.clone();
    bad.metadata = crate::registry::registry_metadata(&["auth".to_string()]);
    store
        .upsert("probe", "z-reg-row", vec![1.1, 0.0, 0.0, 0.0], bad.clone())
        .await
        .unwrap();
    store
        .upsert("probe", "a-reg-row", vec![1.1, 0.0, 0.0, 0.0], bad)
        .await
        .unwrap();
    // Remove canonical so selector sees ambiguous marked rows.
    delete_row_raw(&store, "probe", &registry_id).await;

    store.refresh_ontology("probe").await;
    let idx = store.get_ontology("probe");
    assert_eq!(
        idx.canonical_slug("authentication"),
        Some("auth".to_string()),
        "ambiguous registry rows must keep the last good index"
    );
    assert!(
        idx.expand_domain("auth").contains(&"tls".to_string()),
        "ambiguous registry rows must keep the seeded domain tree"
    );
}

/// The ontology index serves every caller, so a row only some callers may
/// read never loads into it; a public row does.
#[test]
fn the_index_filter_drops_rows_only_some_callers_may_read() {
    let row = |metadata: serde_json::Value| MemoryPayload {
        content: "ontology".to_string(),
        user_id: "alice".to_string(),
        memory_type: "ontology".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    let now = 1_730_000_000;
    let restricted = row(serde_json::json!({ "visible_to": ["alice"], "valid_from": 0 }));
    let public = row(serde_json::json!({ "valid_from": 0 }));
    assert!(crate::store::ladybug::active_index_row("r".into(), restricted, now).is_none());
    assert!(crate::store::ladybug::active_index_row("p".into(), public, now).is_some());
}
