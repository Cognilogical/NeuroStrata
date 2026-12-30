use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use crate::store::ladybug::tests::edges::assert_f6_evidence_id_hash;
use serde_json::json;

#[tokio::test]
async fn upsert_writes_edge_provenance() {
    let store = retired_test_store().await;
    // Auto-stub materialises the target file node, so the edge forms.
    store
        .upsert(
            "probe",
            "rule-with-edge",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "governs": ["src/x.rs"] })),
        )
        .await
        .expect("upsert");
    let rows = store
        .with_conn(|conn| {
            let r = conn
                .query("MATCH (a:Memory)-[e:GOVERNS]->(b:Memory) RETURN e.source, e.extractor")
                .unwrap();
            let mut out = Vec::new();
            for row in r {
                let row = row.row_result()?;
                out.push((format!("{}", row[0]), format!("{}", row[1])));
            }
            Ok(out)
        })
        .await
        .expect("query");
    assert!(!rows.is_empty(), "edge should exist");
    for (source, extractor) in &rows {
        assert_eq!(source, "probe");
        assert_eq!(extractor, "upsert");
    }
}

#[tokio::test]
async fn project_namespace_rdf_includes_nodes_and_edges() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "rule-with-edge",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "governs": ["src/x.rs"] })),
        )
        .await
        .expect("upsert");
    let quads = store
        .project_namespace_rdf("probe", crate::rdf::Tier::Domain, 1)
        .await
        .expect("project");
    assert!(quads.iter().any(|q| q.predicate.ends_with("#content")));
    assert!(quads.iter().any(|q| q.predicate.ends_with("#governs")));
    assert!(
        quads
            .iter()
            .all(|q| q.graph.as_deref() == Some("urn:neurostrata:graph:probe:domain:gen:1"))
    );
}

#[tokio::test]
async fn test_f6_edge_sources_provenance_round_trip() {
    let dir = std::env::temp_dir().join(format!("ns-f6-edge-prov-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];

    let target = retired_test_payload("fact", "agent", json!({}));
    store
        .upsert("probe", "target-node", v.clone(), target)
        .await
        .unwrap();

    let mut declarer = retired_test_payload(
        "rule",
        "agent",
        json!({
            "governs": ["target-node"],
            "absolute_path": "src/domain.rs",
            "file_sha256": "deadbeefcafe"
        }),
    );
    declarer.location = "src/domain.rs".to_string();
    declarer.location_lines = "10-25".to_string();
    store
        .upsert("probe", "declaring-rule", v.clone(), declarer)
        .await
        .unwrap();

    let fetched = store
        .get("probe", "declaring-rule")
        .await
        .unwrap()
        .expect("declaring-rule exists");
    let edge_sources = fetched
        .1
        .metadata
        .get("edge_sources")
        .and_then(|v| v.as_array())
        .expect("edge_sources array");
    assert_eq!(edge_sources.len(), 1);
    let es = &edge_sources[0];
    assert_eq!(
        es.get("declaring_id").and_then(|v| v.as_str()),
        Some("declaring-rule")
    );
    assert_eq!(es.get("rel_type").and_then(|v| v.as_str()), Some("GOVERNS"));
    assert_eq!(
        es.get("resolved_target").and_then(|v| v.as_str()),
        Some("target-node")
    );
    assert_eq!(
        es.get("logical_target").and_then(|v| v.as_str()),
        Some("target-node")
    );
    assert_eq!(
        es.get("file").and_then(|v| v.as_str()),
        Some("src/domain.rs")
    );
    assert_eq!(
        es.get("content_hash").and_then(|v| v.as_str()),
        Some("deadbeefcafe")
    );
    assert_eq!(es.get("line_start").and_then(|v| v.as_i64()), Some(10));
    assert_eq!(es.get("line_end").and_then(|v| v.as_i64()), Some(25));
    assert_eq!(es.get("extractor").and_then(|v| v.as_str()), Some("upsert"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// #363: the reconciler owns both the declared edge and the provenance
/// citation for it. An empty replacement set retires the relation without
/// touching another relation's entry or an ordinary row.
#[tokio::test]
async fn reconcile_retires_edge_sources_with_the_edge() {
    let dir = std::env::temp_dir().join(format!("ns-reconcile-prov-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let v = vec![0.1, 0.2, 0.3, 0.4];
    for id in ["target-b", "target-c"] {
        store
            .upsert(
                "probe",
                id,
                v.clone(),
                retired_test_payload("fact", "agent", json!({})),
            )
            .await
            .unwrap();
    }
    store
        .upsert(
            "probe",
            "declarer",
            v.clone(),
            retired_test_payload(
                "rule",
                "agent",
                json!({"related_to": ["target-b"], "governs": ["target-c"]}),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "ordinary",
            v,
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    let removed = store
        .reconcile_declared_edges("probe", "declarer", "RELATES_TO", &[])
        .await
        .unwrap();
    assert_eq!(removed, 1);

    let (_, head) = store
        .get("probe", "declarer")
        .await
        .unwrap()
        .expect("declarer exists");
    let sources = head.metadata["edge_sources"]
        .as_array()
        .expect("edge_sources array");
    assert!(
        !sources.iter().any(|s| s["rel_type"] == "RELATES_TO"),
        "the retired relation's provenance must go: {sources:?}"
    );
    assert!(
        sources
            .iter()
            .any(|s| s["rel_type"] == "GOVERNS" && s["resolved_target"] == "target-c"),
        "another relation's provenance must survive: {sources:?}"
    );
    let edges = store.list_edges("probe").await.unwrap();
    assert!(
        !edges
            .iter()
            .any(|(from, rel, _, _)| from == "declarer" && rel == "RELATES_TO"),
        "the declared RELATES_TO edge must be retired: {edges:?}"
    );
    assert!(
        edges
            .iter()
            .any(|(from, rel, to, _)| from == "declarer" && rel == "GOVERNS" && to == "target-c"),
        "the unrelated edge must survive: {edges:?}"
    );
    let (_, ordinary) = store
        .get("probe", "ordinary")
        .await
        .unwrap()
        .expect("ordinary row exists");
    assert!(
        ordinary.metadata.get("edge_sources").is_none(),
        "an ordinary row must not gain provenance: {:?}",
        ordinary.metadata
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_f6_evidence_id_hash_multibyte_byte_cap() {
    let hash = "abcdefghijkérest";
    assert!(!hash.is_char_boundary(12));
    assert_f6_evidence_id_hash("file_sha256", hash, "src/a.rs:3-4:abcdefghijk").await;
}

#[tokio::test]
async fn test_f6_evidence_id_hash_long_ascii_unchanged() {
    assert_f6_evidence_id_hash(
        "span_sha256",
        "0123456789abcdef0123456789abcdef",
        "src/a.rs:3-4:0123456789ab",
    )
    .await;
}
