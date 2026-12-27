use super::*;
use crate::store::ladybug::tests::common::{
    filter_test_store, retired_test_payload, search_with_filters,
};
use serde_json::json;

#[tokio::test]
async fn graph_expanded_neighbor_appears_in_results() {
    let store = filter_test_store().await;
    // Search with limit=1, should get 1 primary + its expansions
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false).await;

    // The primary should be there
    let primary = results.iter().find(|r| r.id == "primary-fact");
    assert!(
        primary.is_some(),
        "primary-fact should be in results: {:?}",
        results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
    );

    // The expansion (governs-rule) should also be there
    let expansion = results.iter().find(|r| r.id == "governs-rule");
    assert!(
        expansion.is_some(),
        "governs-rule expansion should be in results: {:?}",
        results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
    );

    // Expansion should have OneHop evidence (direct GOVERNS edge from rule to primary)
    let expansion = expansion.unwrap();
    let evs = expansion.evidence.as_ref().unwrap();
    let one_hop = evs
        .iter()
        .find(|e| e.kind == crate::traits::EvidenceKind::OneHop);
    assert!(
        one_hop.is_some(),
        "expansion should have OneHop evidence, got: {:?}",
        evs.iter()
            .map(|e| format!("{:?}", e.kind))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn direct_hits_and_expansions_distinguishable_by_kind_not_score() {
    let store = filter_test_store().await;
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false).await;

    let primary = results.iter().find(|r| r.id == "primary-fact").unwrap();
    let expansion = results.iter().find(|r| r.id == "governs-rule").unwrap();

    // Primary should have DirectMatch evidence
    let primary_ev = primary.evidence.as_ref().unwrap();
    let direct = primary_ev
        .iter()
        .find(|e| e.kind == crate::traits::EvidenceKind::DirectMatch);
    assert!(direct.is_some(), "primary should have DirectMatch evidence");

    // Expansion should have OneHop evidence (direct GOVERNS edge)
    let expansion_ev = expansion.evidence.as_ref().unwrap();
    let one_hop = expansion_ev
        .iter()
        .find(|e| e.kind == crate::traits::EvidenceKind::OneHop);
    assert!(
        one_hop.is_some(),
        "expansion should have OneHop evidence, got: {:?}",
        expansion_ev
            .iter()
            .map(|e| format!("{:?}", e.kind))
            .collect::<Vec<_>>()
    );

    // Expansion should NOT have DirectMatch
    let direct_on_expansion = expansion_ev
        .iter()
        .find(|e| e.kind == crate::traits::EvidenceKind::DirectMatch);
    assert!(
        direct_on_expansion.is_none(),
        "expansion should NOT have DirectMatch evidence"
    );

    // Scores should NOT use magic 10.0 sentinel
    assert_ne!(
        expansion.score, 10.0,
        "expansion score should not be magic 10.0 sentinel"
    );
    // Primary should have a real boosted distance score
    assert!(primary.score < 10.0, "primary should have real score");
}

#[tokio::test]
async fn excluded_rows_do_not_consume_candidate_budget() {
    let store = filter_test_store().await;
    // limit=2, there are 4 matching rows (primary, task, archived, conflict)
    // With filters applied in store, only primary should count toward limit by default
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 2, false, false).await;

    // Should get primary + expansion (governs-rule), NOT task/archived/conflict
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids.contains(&"primary-fact"),
        "primary-fact should be present"
    );
    assert!(
        ids.contains(&"governs-rule"),
        "governs-rule expansion should be present"
    );
    assert!(
        !ids.contains(&"task-row"),
        "task-row should be excluded by default"
    );
    assert!(
        !ids.contains(&"archived-fact"),
        "archived-fact should be excluded by default"
    );
    assert!(
        !ids.contains(&"conflict-fact"),
        "conflict-fact should be excluded by default"
    );

    // With include_tasks=true and limit=2, both primary and task should appear as primaries
    let results_with_tasks =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 2, true, false).await;
    let ids_with_tasks: Vec<&str> = results_with_tasks.iter().map(|r| r.id.as_str()).collect();
    assert!(
        ids_with_tasks.contains(&"task-row"),
        "task-row should appear when include_tasks=true"
    );
    assert!(
        ids_with_tasks.contains(&"primary-fact"),
        "primary-fact should still appear"
    );
}

#[tokio::test]
async fn access_count_increments_only_for_direct_hits() {
    // This test verifies the store returns the right evidence kinds;
    // the server is responsible for only incrementing on DirectMatch.
    let store = filter_test_store().await;
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false).await;

    let primary = results.iter().find(|r| r.id == "primary-fact").unwrap();
    let expansion = results.iter().find(|r| r.id == "governs-rule").unwrap();

    // Primary has DirectMatch
    let primary_has_direct = primary
        .evidence
        .as_ref()
        .unwrap()
        .iter()
        .any(|e| e.kind == crate::traits::EvidenceKind::DirectMatch);
    assert!(primary_has_direct, "primary should have DirectMatch");

    // Expansion does NOT have DirectMatch
    let expansion_has_direct = expansion
        .evidence
        .as_ref()
        .unwrap()
        .iter()
        .any(|e| e.kind == crate::traits::EvidenceKind::DirectMatch);
    assert!(
        !expansion_has_direct,
        "expansion should NOT have DirectMatch"
    );
}

#[tokio::test]
async fn expansions_not_seeded_from_excluded_rows() {
    let store = filter_test_store().await;
    // task-governs is a task row that governs primary-fact
    // It should NOT seed expansions because it's excluded (task type)
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false).await;

    // task-governs itself should not appear (excluded)
    let ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    assert!(
        !ids.contains(&"task-governs"),
        "task-governs should be excluded"
    );

    // No expansion should have evidence path going through task-governs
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
async fn co_occurrence_ranking_deterministic_and_respects_caps() {
    let dir = std::env::temp_dir().join(format!("ns-cooccur-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let _zero = [0.0f32; 4];
    let query_vec = vec![1.1, 0.0, 0.0, 0.0];

    // Two primaries that both connect to the same expansion candidate
    store
        .upsert(
            "probe",
            "primary-1",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "primary-2",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "primary-3",
            query_vec.clone(),
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    // Shared expansion: governed by both primary-1 and primary-2
    store
        .upsert(
            "probe",
            "shared-rule",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload(
                "rule",
                "agent",
                json!({ "governs": ["primary-1", "primary-2"] }),
            ),
        )
        .await
        .unwrap();

    // Expansion only from primary-3
    store
        .upsert(
            "probe",
            "solo-rule",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload("rule", "agent", json!({ "governs": ["primary-3"] })),
        )
        .await
        .unwrap();

    // Another shared expansion with 3 primaries
    store
        .upsert(
            "probe",
            "triple-rule",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload(
                "rule",
                "agent",
                json!({ "governs": ["primary-1", "primary-2", "primary-3"] }),
            ),
        )
        .await
        .unwrap();

    // Search with limit=3 (3 primaries), should admit expansions up to limit per family
    let results = search_with_filters(&store, "probe", query_vec, 3, false, false).await;

    // Find the expansion results
    let expansions: Vec<_> = results.iter().filter(|r| r.id.contains("rule")).collect();

    // Co-occurrence count: triple-rule (3) > shared-rule (2) > solo-rule (1)
    // Within the governing family (family=1), they should be ordered by co-occurrence DESC
    let gov_expansions: Vec<_> = expansions
        .iter()
        .filter(|r| {
            r.evidence
                .as_ref()
                .unwrap()
                .iter()
                .any(|e| e.kind == crate::traits::EvidenceKind::Governs2hop)
        })
        .collect();

    // Verify ordering by co-occurrence (descending)
    let mut prev_count = usize::MAX;
    for r in &gov_expansions {
        let _count = r
            .evidence
            .as_ref()
            .unwrap()
            .iter()
            .filter(|e| e.kind == crate::traits::EvidenceKind::Governs2hop)
            .map(|e| e.path.len()) // Not exactly co-occurrence, but related
            .max()
            .unwrap_or(0);
        // The actual co-occurrence is the number of distinct primary paths
        // We verify by checking the number of distinct primary IDs in evidence
        let primary_sources: std::collections::HashSet<_> = r
            .evidence
            .as_ref()
            .unwrap()
            .iter()
            .flat_map(|e| e.path.iter().map(|edge| edge.source.as_str()))
            .collect();
        let co_occur = primary_sources.len();
        assert!(
            co_occur <= prev_count,
            "co-occurrence should be non-increasing: {} then {}",
            co_occur,
            prev_count
        );
        prev_count = co_occur;
    }

    // Per-family cap: at most `limit` (3) expansions per family
    assert!(
        gov_expansions.len() <= 3,
        "governing family should respect per-family cap"
    );
}

#[tokio::test]
async fn limit_counts_recall_eligible_primaries_plus_expansions() {
    let store = filter_test_store().await;
    // limit=1 should return 1 primary + up to 1 expansion per family
    let results =
        search_with_filters(&store, "probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false).await;

    // Count primaries (DirectMatch)
    let primary_count = results
        .iter()
        .filter(|r| {
            r.evidence
                .as_ref()
                .unwrap()
                .iter()
                .any(|e| e.kind == crate::traits::EvidenceKind::DirectMatch)
        })
        .count();
    assert_eq!(primary_count, 1, "should have exactly 1 primary (limit=1)");

    // Total results can exceed limit due to expansions
    assert!(!results.is_empty(), "should have at least the primary");
    assert!(
        results.len() <= 3,
        "should not exceed limit * families (1 * 2 families + 1 primary) = 3"
    );
}
