use super::*;
use crate::store::ladybug::tests::common::{
    PROBE_SOURCE, retired_test_payload, retired_test_store,
};
use serde_json::json;

/// Spec §3.2: an unqualified `GOVERNS` target that resolves to `Missing`
/// auto-materialises a stub `file` node, so the edge forms immediately.
#[tokio::test]
async fn a_missing_unqualified_governs_target_materialises_a_stub_file_node() {
    let store = retired_test_store().await;
    let report = store
        .upsert(
            "probe",
            "rule-governing-unindexed-file",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({ "governs": ["src/not-ingested.rs"] }),
            ),
        )
        .await
        .expect("memory write remains fail-soft");

    assert_eq!(report.id, "rule-governing-unindexed-file");
    assert!(
        report.deferred_edges.is_empty(),
        "a stubbed GOVERNS target materialises, not defers: {:?}",
        report.deferred_edges
    );

    // The stub exists under the legacy qualified id with a zero vector and
    // the structural `file` shape, marked `stub: true`.
    let stub_id = crate::parser::ingest::qualified_id("probe", "src/not-ingested.rs");
    let (vector, payload) = store
        .get("probe", &stub_id)
        .await
        .expect("read the stub back")
        .expect("the stub file node exists");
    assert_eq!(payload.memory_type, "file");
    assert_eq!(payload.user_id, "auto-ingestor");
    assert_eq!(payload.agent_name.as_deref(), Some("neurostrata-stub"));
    assert_eq!(
        payload.metadata.get("stub").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        payload
            .metadata
            .get("absolute_path")
            .and_then(|v| v.as_str()),
        Some("src/not-ingested.rs")
    );
    assert_eq!(vector, vec![0.0; 4]);

    // The rule now finds the file through the graph-read capability.
    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/not-ingested.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    assert!(
        hits.iter().any(|h| h.id == "rule-governing-unindexed-file"),
        "the governing rule surfaces for the stubbed file: {:?}",
        hits.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
}

/// A rule that governs a *directory* (`src/`) surfaces for an unindexed
/// file inside it (`src/foo.rs`) through the `AncestorDirectory` match. The
/// stub materialised for the directory carries `memory_type = "directory"`,
/// not `"file"`, so the ancestor match recognises it.
#[tokio::test]
async fn unindexed_file_returns_parent_directory_rules() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "dir-governing-rule",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "governs": ["src/"] })),
        )
        .await
        .expect("memory write remains fail-soft");

    // The directory stub is a directory, not a file.
    let stub_id = crate::parser::ingest::qualified_id("probe", "src");
    let (_, payload) = store
        .get("probe", &stub_id)
        .await
        .expect("read the stub back")
        .expect("the directory stub exists");
    assert_eq!(payload.memory_type, "directory");

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/foo.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    assert!(
        hits.iter().any(|h| h.id == "dir-governing-rule"),
        "the directory-governing rule surfaces for an unindexed file inside it: {:?}",
        hits.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
    let hit = hits
        .iter()
        .find(|h| h.id == "dir-governing-rule")
        .expect("the rule is among the hits");
    assert_eq!(hit.match_kind, GraphMatchKind::AncestorDirectory);
}

/// A memory linked by a `RELATES_TO` edge (not a `GOVERNS` edge) surfaces
/// for the file it relates to, with the `Related` match kind. The relation
/// is undirected, but the stored row is directed, so both orientations must
/// be queried (finding 1).
#[tokio::test]
async fn a_related_memory_surfaces_for_the_file_it_relates_to() {
    let store = retired_test_store().await;

    // Target first: the write-shape validator refuses edges whose target
    // row does not exist yet.
    let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
    file_payload.location = "src/a.rs".to_string();
    store
        .upsert("probe", "probe::src/a.rs", vec![0.0; 4], file_payload)
        .await
        .unwrap();
    // The out-orientation: the memory declares the file, so the stored edge
    // is `memory -RELATES_TO-> file`.
    store
        .upsert(
            "probe",
            "related-memory",
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "related_to": ["probe::src/a.rs"] }),
            ),
        )
        .await
        .unwrap();

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    let hit = hits
        .iter()
        .find(|h| h.id == "related-memory")
        .expect("the related memory surfaces: {:?}");
    assert_eq!(hit.match_kind, GraphMatchKind::Related);
    assert!(hit.explanation.contains("relates to"));
}

/// The domain registry row is bookkeeping: even when it is linked to a
/// file, it is not served as a memory for that file.
#[tokio::test]
async fn the_domain_registry_row_never_surfaces_for_a_file() {
    let store = retired_test_store().await;
    let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
    file_payload.location = "src/a.rs".to_string();
    store
        .upsert("probe", "probe::src/a.rs", vec![0.0; 4], file_payload)
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "registry-row",
            vec![0.0; 4],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "domain_registry": { "domains": [] }, "related_to": ["probe::src/a.rs"] }),
            ),
        )
        .await
        .unwrap();

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["fact".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    assert!(
        hits.iter().all(|h| h.id != "registry-row"),
        "the registry row is not a file memory: {:?}",
        hits.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
}

/// A memory that governs one file in a folder is about that file. When its
/// text also names the folder, the automatic mention link to the folder
/// must not serve it on every other file there. A memory that names the
/// folder and governs nothing inside it still reaches the folder's files.
#[tokio::test]
async fn a_folder_mention_does_not_spread_a_memory_past_the_file_it_governs() {
    let store = retired_test_store().await;
    let nodes = [
        ("tests/cd", "directory"),
        ("tests/cd/a.py", "file"),
        ("tests/cd/b.py", "file"),
    ];
    for (path, kind) in nodes {
        let mut payload = retired_test_payload(kind, "auto-ingestor", json!({}));
        payload.location = path.to_string();
        store
            .upsert(
                "probe",
                &crate::parser::ingest::generation_scoped_id("probe", 1, path),
                vec![0.0; 4],
                payload,
            )
            .await
            .unwrap();
    }
    store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .unwrap();

    let dir_id = crate::parser::ingest::generation_scoped_id("probe", 1, "tests/cd");
    let mut governing = retired_test_payload(
        "rule",
        "agent",
        json!({ "governs": ["probe::tests/cd/a.py"] }),
    );
    governing.content = "The fixture in a.py is shared by every test in tests/cd".into();
    store
        .upsert("probe", "governs-one-file", vec![0.0; 4], governing)
        .await
        .unwrap();
    let mut folder_only = retired_test_payload("rule", "agent", json!({}));
    folder_only.content = "Every test in tests/cd runs without network".into();
    store
        .upsert("probe", "names-the-folder", vec![0.0; 4], folder_only)
        .await
        .unwrap();
    let mut declared = retired_test_payload(
        "rule",
        "agent",
        json!({ "governs": ["probe::tests/cd/a.py"], "related_to": [dir_id.clone()] }),
    );
    declared.content = "Tests in tests/cd load the fixture from a.py".into();
    store
        .upsert("probe", "declares-the-folder", vec![0.0; 4], declared)
        .await
        .unwrap();
    for id in ["governs-one-file", "names-the-folder"] {
        let (_, payload) = store.get("probe", id).await.unwrap().unwrap();
        assert!(
            payload.metadata["mentions"]
                .as_array()
                .is_some_and(|m| m.iter().any(|v| v.as_str() == Some(dir_id.as_str()))),
            "precondition: {id} mentions the folder: {:?}",
            payload.metadata.get("mentions")
        );
    }

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "tests/cd/b.py",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert!(
        !ids.contains(&"governs-one-file"),
        "a memory governing a.py is not served on b.py through its folder mention: {ids:?}"
    );
    assert!(
        ids.contains(&"names-the-folder"),
        "a memory that only names the folder still reaches its files: {ids:?}"
    );
    assert!(
        ids.contains(&"declares-the-folder"),
        "a declared link to the folder still counts: {ids:?}"
    );

    let on_governed_file = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "tests/cd/a.py",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    assert!(
        on_governed_file.iter().any(|h| h.id == "governs-one-file"),
        "the memory is still served on the file it governs: {:?}",
        on_governed_file.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
}

#[test]
fn governs_a_file_inside_checks_the_folder_path_only() {
    let folder = "probe::3::tests/cd";
    let inside = |metadata: Value| governs_a_file_inside(folder, &metadata);
    // A file inside the folder, in any spelling the store keeps.
    assert!(inside(json!({ "governs": ["probe::3::tests/cd/a.py"] })));
    assert!(inside(json!({ "governs": ["probe::tests/cd/a.py"] })));
    assert!(inside(
        json!({ "governs": ["tests/cd/sub/a.py#functions:f"] })
    ));
    assert!(inside(json!({ "governs": ["./tests/cd/a.py"] })));
    assert!(inside(json!({ "governs": [r"tests\cd\a.py"] })));
    // Files elsewhere, a sibling folder sharing the prefix, the folder
    // itself, or nothing governed.
    assert!(!inside(json!({ "governs": ["probe::src/a.py"] })));
    assert!(!inside(json!({ "governs": ["probe::tests/cdx/a.py"] })));
    assert!(!inside(json!({ "governs": ["probe::tests/cd"] })));
    assert!(!inside(json!({})));
}
