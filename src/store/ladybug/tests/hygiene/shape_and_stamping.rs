use super::*;
use crate::store::ladybug::tests::common::retired_test_payload;
use serde_json::json;

#[tokio::test]
async fn test_f13_dangling_edges_and_f18_shape_warnings() {
    let dir = std::env::temp_dir().join(format!("ns-f13-f18-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];

    let valid_target = retired_test_payload("fact", "agent", json!({}));
    store
        .upsert("probe", "valid-target", v.clone(), valid_target)
        .await
        .unwrap();

    // Row with one resolved target, one dangling target, missing rule source, and invalid endpoint role (fact contained_by fact)
    let declarer = retired_test_payload(
        "rule",
        "agent",
        json!({
            "governs": ["valid-target", "missing-target-xyz"],
            "contained_by": ["valid-target"]
        }),
    );
    store
        .upsert("probe", "declarer-1", v.clone(), declarer)
        .await
        .unwrap();

    let dangling = store.dangling_edges("probe").await.unwrap();
    assert!(
        dangling
            .iter()
            .any(|d| d.get("declared_target").and_then(|t| t.as_str())
                == Some("missing-target-xyz")
                && d.get("reason").and_then(|r| r.as_str()) == Some("missing")),
        "expected missing-target-xyz in dangling_edges: {:?}",
        dangling
    );
    assert!(
        !dangling
            .iter()
            .any(|d| d.get("declared_target").and_then(|t| t.as_str()) == Some("valid-target")),
        "resolved valid-target must not be in dangling_edges"
    );

    let warnings = store.shape_warnings("probe").await.unwrap();
    assert!(
        warnings.iter().any(|w| w
            .get("why")
            .and_then(|r| r.as_str())
            .map(|s| s.contains("endpoint role mismatch"))
            .unwrap_or(false)),
        "expected endpoint role mismatch in shape_warnings: {:?}",
        warnings
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.get("field").and_then(|f| f.as_str()) == Some("metadata.source")),
        "expected metadata.source SHACL warning in shape_warnings: {:?}",
        warnings
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_f20_concept_iri_stamping_on_write() {
    let dir = std::env::temp_dir().join(format!("ns-f20-concept-iri-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];

    let entries = vec![serde_json::json!({
        "slug": "auth",
        "parent": null,
        "aliases": ["authentication"],
        "concept_iri": "https://neurostrata.io/concepts/authentication"
    })];
    let registry_id = crate::registry::registry_row_id("probe");
    let reg_payload = MemoryPayload {
        content: crate::registry::registry_content("probe"),
        user_id: "system".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: crate::registry::registry_metadata_v2(&entries),
    };
    store
        .upsert("probe", &registry_id, v.clone(), reg_payload)
        .await
        .unwrap();

    let p = retired_test_payload("rule", "agent", json!({"domain": "auth"}));
    store
        .upsert("probe", "auth-rule-1", v.clone(), p)
        .await
        .unwrap();

    let fetched = store
        .get("probe", "auth-rule-1")
        .await
        .unwrap()
        .expect("exists");
    assert_eq!(
        fetched
            .1
            .metadata
            .get("concept_iri")
            .and_then(|v| v.as_str()),
        Some("https://neurostrata.io/concepts/authentication")
    );
    let _ = std::fs::remove_dir_all(&dir);
}
