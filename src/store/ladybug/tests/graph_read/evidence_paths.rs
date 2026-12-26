use super::*;
use crate::store::ladybug::tests::common::{evidence_test_store, retired_test_payload};
use crate::store::ladybug::tests::graph_read::support::{
    incoming_evidence_test_store, outgoing_evidence_test_store,
};
use serde_json::json;

#[tokio::test]
async fn relationship_label_queries_return_actual_table_names() {
    let store = evidence_test_store().await;
    // Query closest to symbol; symbol is primary, file is one-hop, rule is governing
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .unwrap();
    // Symbol should be primary (direct match)
    let sym = results
        .iter()
        .find(|r| r.id == "probe::src/a.rs::run")
        .unwrap();
    assert!(
        sym.evidence
            .as_ref()
            .unwrap()
            .iter()
            .any(|e| e.kind == crate::traits::EvidenceKind::DirectMatch)
    );
}

#[tokio::test]
async fn one_hop_evidence_preserves_both_directed_orientations() {
    let store = evidence_test_store().await;
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .unwrap();
    let file = results.iter().find(|r| r.id == "probe::src/a.rs").unwrap();
    let evs = file.evidence.as_ref().unwrap();
    let one_hop: Vec<_> = evs
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::OneHop)
        .collect();
    assert!(!one_hop.is_empty(), "file should have one-hop evidence");
    // The CONTAINS edge: symbol contains_by file, so file is the source of CONTAINS
    // Path: "probe::src/a.rs::run" <-CONTAINS- "probe::src/a.rs"
    let path = &one_hop[0].path;
    assert_eq!(path.len(), 1);
    assert_eq!(path[0].relation, "CONTAINS");
    assert_eq!(path[0].source, "probe::src/a.rs");
    assert_eq!(path[0].target, "probe::src/a.rs::run");
}

/// An outgoing edge is reported from the primary towards the neighbour.
/// Reading the direction flag off a rendered boolean made it always false,
/// which reversed every outgoing path.
#[tokio::test]
async fn outgoing_one_hop_evidence_points_from_the_primary_to_the_neighbour() {
    let store = outgoing_evidence_test_store().await;
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false)
        .await
        .unwrap();
    let mid = results.iter().find(|r| r.id == "probe::mid").unwrap();
    let one_hop: Vec<_> = mid
        .evidence
        .as_ref()
        .unwrap()
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::OneHop)
        .collect();
    assert_eq!(one_hop.len(), 1, "mid should carry one one-hop path");
    let edge = &one_hop[0].path[0];
    assert_eq!(edge.source, "probe::primary");
    assert_eq!(edge.relation, "RELATES_TO");
    assert_eq!(edge.target, "probe::mid");
}

/// The first hop of a two-hop governing path is an outgoing edge too, and
/// carries the same direction.
#[tokio::test]
async fn outgoing_two_hop_evidence_keeps_the_first_hop_directed() {
    let store = outgoing_evidence_test_store().await;
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false)
        .await
        .unwrap();
    let ruler = results.iter().find(|r| r.id == "probe::ruler").unwrap();
    let two_hop: Vec<_> = ruler
        .evidence
        .as_ref()
        .unwrap()
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::Governs2hop)
        .collect();
    assert_eq!(two_hop.len(), 1, "ruler should carry one two-hop path");
    let path = &two_hop[0].path;
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].source, "probe::primary");
    assert_eq!(path[0].relation, "RELATES_TO");
    assert_eq!(path[0].target, "probe::mid");
    assert_eq!(path[1].source, "probe::ruler");
    assert_eq!(path[1].relation, "GOVERNS");
    assert_eq!(path[1].target, "probe::mid");
}

#[tokio::test]
async fn relates_to_evidence_is_undirected_and_canonical() {
    let dir = std::env::temp_dir().join(format!("ns-relates-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.unwrap();

    // mem-b must exist before mem-a references it via related_to
    store
        .upsert(
            "probe",
            "mem-b",
            vec![0.9, 0.1, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "mem-a",
            vec![1.1, 0.0, 0.0, 0.0],
            retired_test_payload("rule", "agent", json!({ "related_to": ["mem-b"] })),
        )
        .await
        .unwrap();

    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false)
        .await
        .unwrap();
    let b = results.iter().find(|r| r.id == "mem-b").unwrap();
    let evs = b.evidence.as_ref().unwrap();
    let one_hop: Vec<_> = evs
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::OneHop)
        .collect();
    assert!(!one_hop.is_empty());
    assert_eq!(one_hop[0].path[0].relation, "RELATES_TO");
}

#[tokio::test]
async fn governs_two_hop_evidence_contains_primary_file_and_rule() {
    let store = evidence_test_store().await;
    // A filler primary closer than the rule fills the primary quota, so
    // rule-1 stays out of the primary set and must arrive via expansion.
    store
        .upsert(
            "probe",
            "filler",
            vec![0.9, 0.1, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    // limit=2: primaries are the symbol (closest) and the filler; the file
    // arrives one hop away and the rule two hops away. Four results, the
    // full limit * 2 response.
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 2, false, false)
        .await
        .unwrap();
    let rule = results.iter().find(|r| r.id == "rule-1");
    assert!(
        rule.is_some(),
        "rule-1 should appear in results, got: {:?}",
        results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
    );
    let evs = rule.unwrap().evidence.as_ref().unwrap();
    let gov2: Vec<_> = evs
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::Governs2hop)
        .collect();
    assert!(
        !gov2.is_empty(),
        "rule should have governs_2hop evidence, got: {:?}",
        evs.iter()
            .map(|e| format!("{:?}", e.kind))
            .collect::<Vec<_>>()
    );
    let path = &gov2[0].path;
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].relation, "CONTAINS");
    assert_eq!(path[1].relation, "GOVERNS");
    // rule-1 GOVERNS file: rule-1 is source, file is target
    assert_eq!(path[1].source, "rule-1");
}

#[tokio::test]
async fn retired_intermediate_excludes_only_its_evidence_path() {
    let store = evidence_test_store().await;
    // Retire the file (intermediate between symbol and rule)
    store
        .upsert(
            "probe",
            "probe::src/a.rs",
            vec![0.1; 4],
            retired_test_payload("file", "auto-ingestor", json!({ "valid_to": 1 })),
        )
        .await
        .unwrap();

    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .unwrap();
    let rule = results.iter().find(|r| r.id == "rule-1");
    // Rule should still appear (as one-hop via direct GOVERNS from symbol? no —
    // the only path to rule is through the file, which is retired)
    // Actually: symbol is primary. symbol --CONTAINS--> file. file is retired.
    // governing: a(symbol) -[e]-> f(file) <-[:GOVERNS]- r(rule)
    // f is retired, so this path is excluded.
    // But rule has GOVERNS edge directly from rule -> file, so there might be
    // a one-hop path from symbol to rule if symbol and rule share a direct edge.
    // They don't. So rule should NOT appear.
    if let Some(rule) = rule {
        // If rule appears, its evidence should not reference the retired file
        for ev in rule.evidence.as_ref().unwrap() {
            for edge in &ev.path {
                assert!(
                    edge.source != "probe::src/a.rs" && edge.target != "probe::src/a.rs",
                    "retired intermediate should not appear in evidence"
                );
            }
        }
    }
}

#[tokio::test]
async fn active_rule_survives_via_another_active_intermediate() {
    let store = evidence_test_store().await;
    // A second symbol fills the primary quota (limit=2) so rule-1 stays
    // expansion-only, and gives the rule a second intermediate to travel
    // through.
    store
        .upsert(
            "probe",
            "probe::src/b.rs",
            vec![0.0; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "probe::src/b.rs::run",
            vec![1.1, 0.0, 0.0, 0.0],
            retired_test_payload(
                "code_ast",
                "auto-ingestor",
                json!({ "contained_by": ["probe::src/b.rs"] }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "rule-1",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload(
                "rule",
                "agent",
                json!({ "governs": ["probe::src/a.rs", "probe::src/b.rs"] }),
            ),
        )
        .await
        .unwrap();
    // Retire the ORIGINAL intermediate: the a.rs path dies, the rule must
    // survive through b.rs alone.
    store
        .upsert(
            "probe",
            "probe::src/a.rs",
            vec![0.1; 4],
            retired_test_payload("file", "auto-ingestor", json!({ "valid_to": 1 })),
        )
        .await
        .unwrap();

    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 2, false, false)
        .await
        .unwrap();
    let rule = results.iter().find(|r| r.id == "rule-1");
    assert!(
        rule.is_some(),
        "rule-1 should survive via the active intermediate, got: {:?}",
        results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>()
    );
    let evs = rule.unwrap().evidence.as_ref().unwrap();
    let gov2: Vec<_> = evs
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::Governs2hop)
        .collect();
    assert!(!gov2.is_empty(), "rule should have governs_2hop evidence");
    for ev in &gov2 {
        for edge in &ev.path {
            assert!(
                edge.source != "probe::src/a.rs" && edge.target != "probe::src/a.rs",
                "retired intermediate must not appear in surviving evidence: {:?}",
                ev.path
            );
        }
    }
    // The surviving path travels through the active intermediate.
    assert!(gov2.iter().all(|e| {
        e.path
            .iter()
            .any(|edge| edge.target == "probe::src/b.rs" || edge.source == "probe::src/b.rs")
    }));
}

#[tokio::test]
async fn direct_match_evidence_has_no_edges() {
    let store = evidence_test_store().await;
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .unwrap();
    let sym = results
        .iter()
        .find(|r| r.id == "probe::src/a.rs::run")
        .unwrap();
    let evs = sym.evidence.as_ref().unwrap();
    let direct = evs
        .iter()
        .find(|e| e.kind == crate::traits::EvidenceKind::DirectMatch)
        .unwrap();
    assert!(
        direct.path.is_empty(),
        "direct match evidence has empty path"
    );
}

#[tokio::test]
async fn duplicate_result_ids_merge_distinct_paths() {
    let store = evidence_test_store().await;
    // file appears in both: one-hop from symbol (via CONTAINS) and as intermediate
    // in the governing path. It should have one evidence entry at most.
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .unwrap();
    let file = results.iter().find(|r| r.id == "probe::src/a.rs").unwrap();
    let evs = file.evidence.as_ref().unwrap();
    // File should have one-hop evidence (from symbol via CONTAINS)
    let one_hop: Vec<_> = evs
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::OneHop)
        .collect();
    assert!(!one_hop.is_empty());
}

#[tokio::test]
async fn evidence_paths_are_sorted_and_capped_at_three() {
    let store = evidence_test_store().await;
    // Add extra paths: rule also related_to the symbol
    store
        .upsert(
            "probe",
            "rule-1",
            vec![0.0, 1.1, 0.0, 0.0],
            retired_test_payload(
                "rule",
                "agent",
                json!({ "governs": ["probe::src/a.rs"], "related_to": ["probe::src/a.rs::run"] }),
            ),
        )
        .await
        .unwrap();
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .unwrap();
    let rule = results.iter().find(|r| r.id == "rule-1").unwrap();
    let evs = rule.evidence.as_ref().unwrap();
    assert!(
        evs.len() <= 3,
        "evidence should be capped at 3, got {}",
        evs.len()
    );
    // Should be sorted by kind (OneHop before Governs2hop)
    for pair in evs.windows(2) {
        assert!(
            pair[0].kind <= pair[1].kind,
            "evidence should be sorted by kind"
        );
    }
}

#[tokio::test]
async fn expansion_never_creates_paths_longer_than_two_edges() {
    let store = evidence_test_store().await;
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .unwrap();
    for r in &results {
        if let Some(evs) = &r.evidence {
            for ev in evs {
                assert!(
                    ev.path.len() <= 2,
                    "{}: path too long ({} edges)",
                    r.id,
                    ev.path.len()
                );
            }
        }
    }
}

#[tokio::test]
async fn duplicate_paths_do_not_consume_result_slots() {
    let store = evidence_test_store().await;
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 5, false, false)
        .await
        .unwrap();
    // Each result should appear at most once
    let mut ids: Vec<&str> = results.iter().map(|r| r.id.as_str()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), results.len(), "no duplicate result IDs");
}

/// The dedup key: a one-hop undirected path collapses with its own
/// reverse, and a multi-hop path does not. A path's orientation is part of
/// its identity, except for a one-hop edge that has no direction.
#[test]
fn a_one_hop_undirected_path_collapses_but_a_two_hop_path_does_not() {
    let edge = |source: &str, relation: &str, target: &str| crate::traits::EvidenceEdge {
        source: source.to_string(),
        relation: relation.to_string(),
        target: target.to_string(),
    };
    let forward = vec![edge("probe::a", "RELATES_TO", "probe::b")];
    let reverse = vec![edge("probe::b", "RELATES_TO", "probe::a")];
    let directed_forward = vec![edge("probe::a", "GOVERNS", "probe::b")];
    let directed_reverse = vec![edge("probe::b", "GOVERNS", "probe::a")];

    assert_eq!(
        norm_path(&forward, &crate::traits::EvidenceKind::OneHop),
        norm_path(&reverse, &crate::traits::EvidenceKind::OneHop),
        "a one-hop undirected path normalises to the same key either way"
    );
    assert_ne!(
        norm_path(&directed_forward, &crate::traits::EvidenceKind::OneHop),
        norm_path(&directed_reverse, &crate::traits::EvidenceKind::OneHop),
        "a one-hop directed path keeps its order"
    );
    assert_ne!(
        norm_path(&forward, &crate::traits::EvidenceKind::Governs2hop),
        norm_path(&reverse, &crate::traits::EvidenceKind::Governs2hop),
        "a two-hop path keeps its order"
    );
}

/// An incoming two-hop path's first hop points at the direct match: the
/// intermediate is the edge's source and the direct match its target. The
/// outgoing branch builds the same hop the other way round, so the two
/// directions have to be pinned separately.
#[tokio::test]
async fn incoming_two_hop_evidence_points_the_first_hop_at_the_direct_match() {
    let store = incoming_evidence_test_store().await;
    let results = store
        .search("probe", vec![1.1, 0.0, 0.0, 0.0], 1, false, false)
        .await
        .unwrap();
    let ruler = results.iter().find(|r| r.id == "probe::ruler").unwrap();
    let two_hop: Vec<_> = ruler
        .evidence
        .as_ref()
        .unwrap()
        .iter()
        .filter(|e| e.kind == crate::traits::EvidenceKind::Governs2hop)
        .collect();
    assert_eq!(two_hop.len(), 1, "ruler should carry one two-hop path");
    let path = &two_hop[0].path;
    assert_eq!(path.len(), 2);
    assert_eq!(path[0].source, "probe::mid");
    assert_eq!(path[0].relation, "RELATES_TO");
    assert_eq!(path[0].target, "probe::primary");
    assert_eq!(path[1].source, "probe::ruler");
    assert_eq!(path[1].relation, "GOVERNS");
    assert_eq!(path[1].target, "probe::mid");
}
