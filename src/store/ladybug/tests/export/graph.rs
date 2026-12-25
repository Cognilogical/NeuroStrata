use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

#[tokio::test]
async fn export_graph_resolves_each_node_by_its_source_identity() {
    let store = retired_test_store().await;
    let root = std::env::temp_dir().join(format!("ns-export-context-{}", uuid::Uuid::new_v4()));
    let root_a = root.join("project-a");
    let root_b = root.join("project-b");
    let marker_a = root_a.join(".NeuroStrata");
    let marker_b = root_b.join(".NeuroStrata");
    std::fs::create_dir_all(&marker_a).unwrap();
    std::fs::create_dir_all(&marker_b).unwrap();
    let contexts = std::collections::HashMap::from([
        ("source-a".to_string(), marker_a),
        ("source-b".to_string(), marker_b),
    ]);

    for (id, source_id) in [("node-a", "source-a"), ("node-b", "source-b")] {
        let mut payload = retired_test_payload(
            "file",
            "agent",
            json!({
                "absolute_path": format!("/stored/{source_id}/src/lib.rs"),
                "refs": [{
                    "file": "src/lib.rs",
                    "source_context": { "source_id": source_id, "provider": "kept" },
                    "provider_data": { "opaque": true }
                }]
            }),
        );
        payload.location = "src/lib.rs".to_string();
        store
            .upsert("probe", id, vec![0.0; 4], payload)
            .await
            .unwrap();
    }

    let graph = store
        .export_graph(false, false, &contexts, None)
        .await
        .unwrap();
    for (id, expected_root) in [("node-a", root_a), ("node-b", root_b)] {
        let node = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == id)
            .unwrap();
        assert_eq!(
            node["absolute_path"],
            expected_root
                .join("src")
                .join("lib.rs")
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(node["metadata"]["refs"][0]["provider_data"]["opaque"], true);
        assert_eq!(
            node["metadata"]["refs"][0]["source_context"]["source_id"],
            if id == "node-a" {
                "source-a"
            } else {
                "source-b"
            }
        );
    }
}

/// Guinea-pig BUG-6 and BUG-7: the export is the portable artifact, so it
/// must carry the declarative anchors, mark superseded rows with their
/// replacement, and include the extraction edges the done-funnel creates.
#[tokio::test]
async fn export_carries_metadata_marks_superseded_and_keeps_extraction_edges() {
    let store = retired_test_store().await;
    let zero = vec![0.0f32; 4];
    // Targets first: the write-shape validator refuses edges whose target
    // row does not exist yet.
    store
        .upsert(
            "probe",
            "task-1",
            zero.clone(),
            retired_test_payload("task", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "new-rule",
            zero.clone(),
            retired_test_payload("rule", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "old-rule",
            zero,
            retired_test_payload(
                "rule",
                "agent",
                json!({ "superseded_by": "new-rule", "valid_to": 1, "related_to": ["new-rule"] }),
            ),
        )
        .await
        .unwrap();

    let all = store
        .export_graph(true, false, &std::collections::HashMap::new(), None)
        .await
        .unwrap();
    let nodes = all["nodes"].as_array().unwrap();
    let old = nodes.iter().find(|n| n["id"] == "old-rule").unwrap();
    assert_eq!(old["superseded"], true);
    assert_eq!(old["superseded_by"], "new-rule");
    assert!(
        old["metadata"]["related_to"].is_array(),
        "metadata travels with the node"
    );
    let new = nodes.iter().find(|n| n["id"] == "new-rule").unwrap();
    assert_eq!(new["superseded"], false);
    assert_eq!(new["superseded_by"], serde_json::Value::Null);

    let links = all["links"].as_array().unwrap();
    assert!(
        links.iter().any(|l| l["type"] == "EXTRACTED_FROM"),
        "the consolidation edge is part of the graph"
    );

    let active = store
        .export_graph(false, false, &std::collections::HashMap::new(), None)
        .await
        .unwrap();
    let ids: Vec<_> = active["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].clone())
        .collect();
    assert!(
        !ids.contains(&json!("old-rule")),
        "--exclude-superseded drops retired rows"
    );
}

#[tokio::test]
async fn export_graph_excludes_retired_by_default() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "live-node",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "retired-node",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "valid_to": 1 })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "another-live",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "related_to": ["live-node"] })),
        )
        .await
        .unwrap();

    let data = store
        .export_graph(false, false, &std::collections::HashMap::new(), None)
        .await
        .unwrap();
    let node_ids: Vec<&str> = data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n.get("id").and_then(|i| i.as_str()))
        .collect();
    assert!(node_ids.contains(&"live-node"), "{:?}", node_ids);
    assert!(node_ids.contains(&"another-live"), "{:?}", node_ids);
    assert!(!node_ids.contains(&"retired-node"), "{:?}", node_ids);

    // No dangling edges to retired nodes.
    let links = data["links"].as_array().unwrap();
    let retired_set: std::collections::HashSet<&str> = ["retired-node"].iter().copied().collect();
    for link in links {
        let src = link.get("source").and_then(|s| s.as_str()).unwrap_or("");
        let tgt = link.get("target").and_then(|s| s.as_str()).unwrap_or("");
        assert!(
            !retired_set.contains(src) && !retired_set.contains(tgt),
            "dangling edge to retired node: {:?}",
            link
        );
    }
}

#[tokio::test]
async fn export_graph_include_retired_true_shows_all() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "live-node",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "retired-node",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "valid_to": 1 })),
        )
        .await
        .unwrap();

    let data = store
        .export_graph(true, false, &std::collections::HashMap::new(), None)
        .await
        .unwrap();
    let node_ids: Vec<&str> = data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n.get("id").and_then(|i| i.as_str()))
        .collect();
    assert!(node_ids.contains(&"live-node"), "{:?}", node_ids);
    assert!(node_ids.contains(&"retired-node"), "{:?}", node_ids);
}

/// A row tombstoned by `archive_memory` (or hand-written with the same
/// shape) is excluded from the default export. The export-graph is a
/// recall surface for "what is live", not "what was ever true".
#[tokio::test]
async fn export_graph_excludes_archived_by_default() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "live-row",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "archived-row",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "archived": true })),
        )
        .await
        .unwrap();

    let data = store
        .export_graph(false, false, &std::collections::HashMap::new(), None)
        .await
        .unwrap();
    let node_ids: Vec<&str> = data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n.get("id").and_then(|i| i.as_str()))
        .collect();
    assert!(node_ids.contains(&"live-row"), "{:?}", node_ids);
    assert!(
        !node_ids.contains(&"archived-row"),
        "archived rows are excluded by default: {node_ids:?}"
    );
}

/// `include_archived: true` is the audit / second-look escape hatch --
/// every row, live and tombstoned, surfaces.
#[tokio::test]
async fn export_graph_include_archived_true_shows_all() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "live-row",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "archived-row",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "archived": true })),
        )
        .await
        .unwrap();

    let data = store
        .export_graph(false, true, &std::collections::HashMap::new(), None)
        .await
        .unwrap();
    let node_ids: Vec<&str> = data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n.get("id").and_then(|i| i.as_str()))
        .collect();
    assert!(node_ids.contains(&"live-row"), "{:?}", node_ids);
    assert!(
        node_ids.contains(&"archived-row"),
        "include_archived surfaces the tombstoned row: {node_ids:?}"
    );
}

/// Sensitivity note: this suppression site (the
/// `is_conflicting_metadata` filter in `export_graph`) shipped before
/// any test pinned it — the integration checker found that removing
/// the filter leaves every suite green (a mutation-green site). This
/// fixture is the pin: one conflicting row + one clean row, exported
/// with `include_archived: true` so the audit hatch is wide open. The
/// conflicting row stays out; the clean row is untouched by it.
#[tokio::test]
async fn export_graph_suppresses_conflicting_rows_even_with_include_archived() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "clean-row",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "conflict-row",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "mesh": { "conflict": true } })),
        )
        .await
        .unwrap();

    let data = store
        .export_graph(false, true, &std::collections::HashMap::new(), None)
        .await
        .unwrap();
    let node_ids: Vec<&str> = data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n.get("id").and_then(|i| i.as_str()))
        .collect();
    assert!(
        !node_ids.contains(&"conflict-row"),
        "unresolved conflict rows leave the effective view even with \
             include_archived: {node_ids:?}"
    );
    assert!(
        node_ids.contains(&"clean-row"),
        "the suppression is per-row, never a blanket export loss: {node_ids:?}"
    );
}
