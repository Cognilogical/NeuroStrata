use super::*;
use crate::store::ladybug::tests::common::{
    episode_sibling_test_store, retired_test_payload, search_with_filters,
};
use serde_json::json;

#[tokio::test]
async fn episode_sibling_appears_in_results() {
    let store = episode_sibling_test_store().await;
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false).await;

    // Primary should be there
    let primary = results.iter().find(|r| r.id == "primary-lesson");
    assert!(primary.is_some(), "primary-lesson should be in results");

    // Sibling should appear as expansion
    let sibling = results.iter().find(|r| r.id == "sibling-lesson-1");
    assert!(
        sibling.is_some(),
        "sibling-lesson-1 should be in results: {:?}",
        results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
    );

    // Sibling should have EpisodeSibling evidence
    let sibling = sibling.unwrap();
    let evs = sibling.evidence.as_ref().unwrap();
    let ep_sib = evs
        .iter()
        .find(|e| e.kind == crate::traits::EvidenceKind::EpisodeSibling);
    assert!(
        ep_sib.is_some(),
        "sibling should have EpisodeSibling evidence, got: {:?}",
        evs.iter()
            .map(|e| format!("{:?}", e.kind))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn episode_sibling_evidence_has_correct_path_and_explanation() {
    let store = episode_sibling_test_store().await;
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false).await;

    let sibling = results.iter().find(|r| r.id == "sibling-lesson-1").unwrap();
    let evs = sibling.evidence.as_ref().unwrap();
    let ep_sib = evs
        .iter()
        .find(|e| e.kind == crate::traits::EvidenceKind::EpisodeSibling)
        .unwrap();

    // Path should have exactly 2 edges
    assert_eq!(
        ep_sib.path.len(),
        2,
        "EpisodeSibling path should have 2 edges"
    );

    // First edge: primary -(EXTRACTED_FROM)-> task
    assert_eq!(ep_sib.path[0].source, "primary-lesson");
    assert_eq!(ep_sib.path[0].relation, "EXTRACTED_FROM");
    assert_eq!(ep_sib.path[0].target, "task-1");

    // Second edge: sibling -(EXTRACTED_FROM)-> task
    assert_eq!(ep_sib.path[1].source, "sibling-lesson-1");
    assert_eq!(ep_sib.path[1].relation, "EXTRACTED_FROM");
    assert_eq!(ep_sib.path[1].target, "task-1");

    // Explanation should match spec
    assert_eq!(
        ep_sib.explanation,
        "This memory and a direct match were both extracted from the same task."
    );
}

#[tokio::test]
async fn task_row_never_appears_as_result() {
    let store = episode_sibling_test_store().await;
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false).await;

    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&"task-1"),
        "task row should never appear as a result"
    );
    assert!(
        !ids.contains(&"task-many"),
        "task-many row should never appear as a result"
    );
}

#[tokio::test]
async fn family_independence_many_lessons_do_not_crowd_out_one_hop() {
    let store = episode_sibling_test_store().await;
    // limit=1: one primary, up to 1 one-hop, up to 1 episode-sibling, up to 1 governing
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false).await;

    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();

    // Primary should be there
    assert!(ids.contains(&"primary-lesson"));

    // One-hop neighbor should be admitted (family 0)
    assert!(
        ids.contains(&"one-hop-neighbor"),
        "one-hop neighbor should be admitted despite many siblings"
    );

    // At least one episode sibling should be admitted (family 1)
    let has_sibling = ids
        .iter()
        .any(|id| id.starts_with("sibling-lesson") || id.starts_with("many-lesson"));
    assert!(
        has_sibling,
        "at least one episode sibling should be admitted"
    );
}

#[tokio::test]
async fn family_independence_one_hop_does_not_crowd_out_siblings() {
    let store = episode_sibling_test_store().await;
    // Add many one-hop neighbors
    let _zero = [0.0f32; 4];
    for i in 0..5 {
        store
            .upsert(
                "probe",
                &format!("extra-neighbor-{}", i),
                vec![0.9, 0.1, 0.1, 0.1],
                retired_test_payload("fact", "agent", json!({ "related_to": ["primary-lesson"] })),
            )
            .await
            .unwrap();
    }

    // limit=1: should still admit one episode sibling
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false).await;

    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();

    // Primary should be there
    assert!(ids.contains(&"primary-lesson"));

    // At least one episode sibling should be admitted (family 1)
    let has_sibling = ids
        .iter()
        .any(|id| id.starts_with("sibling-lesson") || id.starts_with("many-lesson"));
    assert!(
        has_sibling,
        "episode sibling should be admitted despite many one-hop neighbors: {:?}",
        ids
    );
}

#[tokio::test]
async fn archived_sibling_is_excluded() {
    let dir = std::env::temp_dir().join(format!("ns-episode-archived-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let zero = vec![0.0f32; 4];

    // Task MUST be created first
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
            "primary",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "archived-sibling",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "extracted_from": ["task-1"], "archived": true }),
            ),
        )
        .await
        .unwrap();

    let results = search_with_filters(&store, "probe", query_vec.clone(), 5, false, false).await;
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&"archived-sibling"),
        "archived sibling should be excluded by default"
    );

    // With include_archived=true, it should appear
    let results_archived = search_with_filters(&store, "probe", query_vec, 5, false, true).await;
    let ids_archived: Vec<&str> = results_archived.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids_archived.contains(&"archived-sibling"),
        "archived sibling should appear when include_archived=true"
    );
}

#[tokio::test]
async fn mesh_conflicting_sibling_is_excluded() {
    let dir = std::env::temp_dir().join(format!("ns-episode-conflict-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let zero = vec![0.0f32; 4];

    // Task MUST be created first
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
            "primary",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "conflict-sibling",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload(
                "fact",
                "agent",
                json!({ "extracted_from": ["task-1"], "mesh": { "conflict": true } }),
            ),
        )
        .await
        .unwrap();

    let results = search_with_filters(&store, "probe", query_vec, 5, false, false).await;
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&"conflict-sibling"),
        "mesh-conflicting sibling should be excluded"
    );
}

#[tokio::test]
async fn task_typed_sibling_is_excluded() {
    let dir = std::env::temp_dir().join(format!("ns-episode-task-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let zero = vec![0.0f32; 4];

    // Task MUST be created first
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
            "primary",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "task-sibling",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload("task", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();

    let results = search_with_filters(&store, "probe", query_vec.clone(), 5, false, false).await;
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&"task-sibling"),
        "task-typed sibling should be excluded by default"
    );

    // With include_tasks=true, it should appear
    let results_tasks = search_with_filters(&store, "probe", query_vec, 5, true, false).await;
    let ids_tasks: Vec<&str> = results_tasks.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids_tasks.contains(&"task-sibling"),
        "task-typed sibling should appear when include_tasks=true"
    );
}

#[tokio::test]
async fn retired_intermediate_task_invalidates_path() {
    let dir = std::env::temp_dir().join(format!("ns-episode-retired-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let zero = vec![0.0f32; 4];

    // Task MUST be created first (with valid_to=1 to be retired)
    store
        .upsert(
            "probe",
            "task-1",
            zero.clone(),
            retired_test_payload("task", "agent", json!({ "valid_to": 1 })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "primary",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "sibling",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();

    // Use limit=1 so only 'primary' is a primary; 'sibling' becomes an expansion candidate
    let results = search_with_filters(&store, "probe", query_vec, 1, false, false).await;
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&"sibling"),
        "sibling should not appear when intermediate task is retired"
    );
}

#[tokio::test]
async fn co_occurrence_sibling_from_two_primaries_counts_two() {
    let dir = std::env::temp_dir().join(format!("ns-episode-cooccur-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let zero = vec![0.0f32; 4];

    // Task MUST be created first
    store
        .upsert(
            "probe",
            "task-1",
            zero.clone(),
            retired_test_payload("task", "agent", json!({})),
        )
        .await
        .unwrap();
    // Two primaries extracted from the same task
    store
        .upsert(
            "probe",
            "primary-1",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "primary-2",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();
    // Sibling extracted from same task - vector far from query so it doesn't become a primary
    store
        .upsert(
            "probe",
            "sibling",
            vec![0.0, 0.0, 0.0, 1.1],
            retired_test_payload("fact", "agent", json!({ "extracted_from": ["task-1"] })),
        )
        .await
        .unwrap();

    // Search with limit=2 so only the two primaries are in primary_ids
    let results = search_with_filters(&store, "probe", query_vec, 2, false, false).await;
    let sibling = results.iter().find(|r| r.id == "sibling").unwrap();
    let evs = sibling.evidence.as_ref().unwrap();
    let ep_sib: Vec<_> = evs
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::EpisodeSibling)
        .collect();

    // Should have two distinct EpisodeSibling paths (one from each primary)
    assert_eq!(
        ep_sib.len(),
        2,
        "should have two EpisodeSibling paths, one per primary"
    );

    // Co-occurrence: primary_sources should contain both primaries
    // We verify by checking the evidence paths have both primary sources (first edge of each path)
    let primary_sources: std::collections::HashSet<_> = ep_sib
        .iter()
        .filter_map(|e| e.path.first().map(|edge| edge.source.as_str()))
        .collect();
    assert!(primary_sources.contains("primary-1"));
    assert!(primary_sources.contains("primary-2"));
    assert_eq!(primary_sources.len(), 2);
}

#[tokio::test]
async fn episode_sibling_serializes_as_episode_sibling() {
    let ev = crate::traits::SearchEvidence {
        kind: crate::traits::EvidenceKind::EpisodeSibling,
        path: vec![
            crate::traits::EvidenceEdge {
                source: "primary".into(),
                relation: "EXTRACTED_FROM".into(),
                target: "task".into(),
            },
            crate::traits::EvidenceEdge {
                source: "sibling".into(),
                relation: "EXTRACTED_FROM".into(),
                target: "task".into(),
            },
        ],
        explanation: "test".into(),
        derivation: vec![],
    };
    let json = serde_json::to_value(&ev).unwrap();
    assert_eq!(json["kind"], "episode_sibling");
}

#[tokio::test]
async fn existing_invariants_hold_expansions_not_seeded_from_excluded_rows() {
    let dir = std::env::temp_dir().join(format!("ns-episode-invariant-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let query_vec = vec![1.1, 0.0, 0.0, 0.0];
    let zero = vec![0.0f32; 4];

    // Primary
    store
        .upsert(
            "probe",
            "primary",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    // Task that governs primary (should NOT seed expansions because it's a task)
    store
        .upsert(
            "probe",
            "task-governs",
            zero.clone(),
            retired_test_payload("task", "agent", json!({ "governs": ["primary"] })),
        )
        .await
        .unwrap();
    // A rule that the task governs (should NOT be reached via task)
    store
        .upsert(
            "probe",
            "ruled-by-task",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload("rule", "agent", json!({})),
        )
        .await
        .unwrap();
    // Re-upsert task-governs with the new governs edge
    store
        .upsert(
            "probe",
            "task-governs",
            zero.clone(),
            retired_test_payload(
                "task",
                "agent",
                json!({ "governs": ["primary", "ruled-by-task"] }),
            ),
        )
        .await
        .unwrap();

    let results = search_with_filters(&store, "probe", query_vec, 5, false, false).await;
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&"task-governs"),
        "task-governs should be excluded"
    );

    // ruled-by-task should NOT appear via the task (task is excluded from seeding)
    // It might appear via other paths, but not via task-governs
    for r in &results {
        if let Some(evs) = &r.evidence {
            for ev in evs {
                for edge in &ev.path {
                    assert_ne!(
                        edge.source, "task-governs",
                        "expansion should not be seeded from task-governs (source)"
                    );
                    assert_ne!(
                        edge.target, "task-governs",
                        "expansion should not be seeded from task-governs (target)"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn graph_expansion_still_reaches_server_caller() {
    // This is an integration-style test verifying the store returns evidence
    // that the server can render. The server's exhaustive match on EvidenceKind
    // will fail to compile if EpisodeSibling is not handled.
    let store = episode_sibling_test_store().await;
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false).await;

    let sibling = results.iter().find(|r| r.id == "sibling-lesson-1").unwrap();
    assert!(sibling.evidence.is_some());
    let evs = sibling.evidence.as_ref().unwrap();
    let ep_sib = evs
        .iter()
        .find(|e| e.kind == crate::traits::EvidenceKind::EpisodeSibling);
    assert!(
        ep_sib.is_some(),
        "EpisodeSibling evidence should be present for server rendering"
    );
}
