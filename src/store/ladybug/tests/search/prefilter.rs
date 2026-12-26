use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use crate::store::ladybug::tests::search::search_with_prefilter_override;
use serde_json::json;

#[test]
fn exact_dot_prefilter_matches_array_distance_order_for_unit_vectors() {
    // Unit query and rows: cosine distance is 1 - dot, so array_distance
    // ordering (ascending distance, id tie-break) must equal the
    // prefilter's (-dot, id) ordering.
    let q = [1.0f32, 0.0, 0.0, 0.0];
    let rows = vec![
        ("a".to_string(), vec![1.0, 0.0, 0.0, 0.0]),
        ("b".to_string(), vec![0.0, 1.0, 0.0, 0.0]),
        ("c".to_string(), vec![0.707_106_77, 0.707_106_77, 0.0, 0.0]),
        ("d".to_string(), vec![-1.0, 0.0, 0.0, 0.0]),
    ];
    let scored = exact_dot_scores(&q, &rows);
    let ids: Vec<&str> = scored.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["a", "c", "b", "d"]);
    let distances: Vec<f32> = scored.iter().map(|(_, dot)| 1.0 - dot).collect();
    let mut expected = distances.clone();
    expected.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(distances, expected, "distances must be ascending");
    assert!((scored[0].1 - 1.0).abs() < 1e-6);
    assert!((scored[1].1 - 0.707_106_77).abs() < 1e-6);
    // Top-k order is exactly the array_distance order for unit vectors.
    assert_eq!(
        scored
            .iter()
            .take(2)
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "c"]
    );
    // Width-mismatched rows cannot be scored honestly and are skipped.
    let short = vec![("x".to_string(), vec![1.0, 0.0])];
    assert!(exact_dot_scores(&q, &short).is_empty());
}

/// The 4-lane unroll leaves a remainder at widths that are not multiples
/// of four; cover it against a dot product computed independently.
#[test]
fn exact_dot_scores_remainder_lanes_match_independent_dot() {
    for width in [1usize, 2, 3, 5, 6, 7, 13] {
        let q: Vec<f32> = (0..width).map(|i| (i as f32 + 1.0) * 0.1).collect();
        let rows = vec![
            (
                "a".to_string(),
                (0..width).map(|i| i as f32 - 1.5).collect::<Vec<f32>>(),
            ),
            ("b".to_string(), vec![0.25; width]),
        ];
        let scored = exact_dot_scores(&q, &rows);
        let mut expected: Vec<(String, f32)> = rows
            .iter()
            .map(|(id, emb)| {
                (
                    id.clone(),
                    q.iter().zip(emb).map(|(x, y)| x * y).sum::<f32>(),
                )
            })
            .collect();
        expected.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        assert_eq!(scored.len(), expected.len(), "width {width}");
        for ((id, got), (want_id, want)) in scored.iter().zip(expected.iter()) {
            assert_eq!(id, want_id, "width {width}");
            assert!(
                (got - want).abs() < 1e-5,
                "width {width}: {got} vs independent {want}"
            );
        }
    }
}

/// Bounded pruning must not change the final top-k, and a namespace with
/// nothing scorable must fall back to the unfiltered scan.
#[test]
fn bounded_prefilter_preserves_top_k_and_falls_back_when_empty() {
    let k = 2;
    let mut best = Vec::new();
    for i in 0..100 {
        push_bounded_score(&mut best, (format!("id{i}"), i as f32), k);
        assert!(best.len() <= k * 4, "buffer must stay bounded");
    }
    let mut expected: Vec<(String, f32)> = (0..100).map(|i| (format!("id{i}"), i as f32)).collect();
    expected.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    expected.truncate(k);
    let selected = finalize_prefilter(best, true, k).expect("non-empty selection");
    assert_eq!(selected.len(), k);
    for (id, score) in expected {
        assert_eq!(selected.get(&id), Some(&score));
    }

    // All-zero namespace: nothing scorable must mean "no filter", never
    // an empty IN [] clause.
    assert!(finalize_prefilter(Vec::new(), true, k).is_none());
    // A broken unit contract also falls back.
    assert!(finalize_prefilter(vec![("a".into(), 1.0)], false, k).is_none());
}

/// Zero `k` is never promoted to a top-1 selection: nothing is retained
/// and finalization returns an explicit empty selection.
#[test]
fn zero_prefilter_k_never_promotes_to_top_one() {
    let mut best = Vec::new();
    for i in 0..10 {
        push_bounded_score(&mut best, (format!("id{i}"), i as f32), 0);
    }
    assert!(best.is_empty(), "k=0 must not retain a top-1 row");
    let selected =
        finalize_prefilter(vec![("a".into(), 1.0)], true, 0).expect("explicit empty selection");
    assert!(selected.is_empty(), "k=0 must produce an empty selection");
}

/// Bounded prefilter pruning must preserve the exact full-scan top-k under
/// descending, shuffled and all-equal score orders, including tie-breaks.
#[test]
fn bounded_prefilter_pins_tie_break_across_input_orders() {
    let q = [1.0f32, 0.0, 0.0, 0.0];
    // All-equal score fixture (all rows identical unit vector) in ascending,
    // reversed, and deterministic shuffled orders.
    let all_equal: Vec<(String, Vec<f32>)> = (0..97)
        .map(|i| (format!("id{i:03}"), vec![1.0, 0.0, 0.0, 0.0]))
        .collect();
    let mut orders: Vec<Vec<(String, Vec<f32>)>> =
        vec![all_equal.clone(), all_equal.iter().rev().cloned().collect()];
    let shuffled: Vec<_> = (0..all_equal.len())
        .map(|step| all_equal[(31 + step * 7) % all_equal.len()].clone())
        .collect();
    orders.push(shuffled);
    let k = 7;
    for rows in orders {
        let mut best = Vec::new();
        for (id, emb) in &rows {
            let score = dot_product(&q, emb).expect("unit row scored");
            push_bounded_score(&mut best, (id.clone(), score), k);
        }
        let mut expected: Vec<(String, f32)> = exact_dot_scores(&q, &rows);
        expected.truncate(k);
        let selected = finalize_prefilter(best, true, k).expect("selection");
        let expected_map: HashMap<String, f32> = expected.into_iter().collect();
        assert_eq!(
            selected, expected_map,
            "tied prefilter must match full-scan top-k"
        );
    }
    // Distinct scores with repeated values (ties) fed descending and
    // shuffled; tie-break by id must match the full scan.
    let mut varied: Vec<(String, f32)> = (0..97)
        .map(|i| (format!("tie{:03}", i % 17), (i / 17) as f32))
        .collect();
    varied.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut shuffled = varied.clone();
    shuffled.rotate_left(23);
    shuffled.reverse();
    let mut best = Vec::new();
    for (id, score) in &shuffled {
        push_bounded_score(&mut best, (id.clone(), *score), k);
    }
    let mut expected = varied;
    expected.truncate(k);
    let selected = finalize_prefilter(best, true, k).expect("selection");
    let expected_map: HashMap<String, f32> = expected.into_iter().collect();
    assert_eq!(selected, expected_map);
}

#[test]
fn prefilter_query_is_bounded_by_scan_cap() {
    let q = prefilter_query("probe", "'task'", PREFILTER_SCAN_CAP);
    assert!(
        q.ends_with(&format!("LIMIT {}", PREFILTER_SCAN_CAP + 1)),
        "prefilter query must push a bounded LIMIT: {q}"
    );
}

#[tokio::test]
async fn zero_limit_prefilter_search_returns_empty_without_top_one() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "only-row",
            vec![1.0, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    let outcome = search_with_prefilter_override(&store, vec![1.0, 0.0, 0.0, 0.0], 0, true)
        .await
        .expect("search with limit 0");
    assert!(
        outcome.results.is_empty(),
        "limit 0 must return no rows: {:?}",
        outcome.results.iter().map(|r| &r.id).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn bounded_prefilter_matches_full_scan_and_falls_back_over_cap() {
    let store = retired_test_store().await;
    // Small fixture: prefilter participates and matches the full scan.
    for (id, emb) in [
        ("a", vec![1.0, 0.0, 0.0, 0.0]),
        ("b", vec![0.707_106_77, 0.707_106_77, 0.0, 0.0]),
        ("c", vec![0.0, 1.0, 0.0, 0.0]),
        ("d", vec![-1.0, 0.0, 0.0, 0.0]),
    ] {
        store
            .upsert(
                "probe",
                id,
                emb,
                retired_test_payload("fact", "agent", json!({})),
            )
            .await
            .unwrap();
    }
    let query = vec![1.0, 0.0, 0.0, 0.0];
    let baseline = search_with_prefilter_override(&store, query.clone(), 3, false)
        .await
        .unwrap();
    let filtered = search_with_prefilter_override(&store, query.clone(), 3, true)
        .await
        .unwrap();
    let ids = |outcome: &DomainSearchOutcome| -> Vec<String> {
        outcome.results.iter().map(|r| r.id.clone()).collect()
    };
    assert_eq!(ids(&filtered), ids(&baseline));
    assert!(
        filtered
            .results
            .iter()
            .any(
                |r| r.evidence.as_ref().is_some_and(|evs| evs.iter().any(|e| e
                    .derivation
                    .iter()
                    .any(|d| d.contains("exact_dot_prefilter"))))
            )
    );

    // Large fixture above the cap: the prefilter query is bounded to
    // cap + 1 rows, declines, and the exact scan returns the same top-k.
    store
            .with_conn(|conn| {
                conn.query(&format!(
                    "UNWIND range(1, {}) AS n CREATE (:Memory {{id: 'over-' + string(n), namespace: 'probe', content: 'row', user_id: 'agent', memory_type: 'fact', agent_name: 'agent', location: '', location_lines: '', metadata: '{{}}', embedding: [1.0, 0.0, 0.0, 0.0]}})",
                    PREFILTER_SCAN_CAP + 1
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    let bounded_rows = store
        .with_conn(|conn| {
            let count = conn
                .query(&prefilter_query("probe", "", PREFILTER_SCAN_CAP))?
                .get_num_tuples() as usize;
            Ok(count)
        })
        .await
        .unwrap();
    assert_eq!(
        bounded_rows,
        PREFILTER_SCAN_CAP + 1,
        "prefilter query must read at most cap + 1 rows"
    );
    let baseline = search_with_prefilter_override(&store, query.clone(), 5, false)
        .await
        .unwrap();
    let filtered = search_with_prefilter_override(&store, query, 5, true)
        .await
        .unwrap();
    assert_eq!(ids(&filtered), ids(&baseline));
    assert!(
        filtered
            .results
            .iter()
            .all(
                |r| r.evidence.as_ref().is_some_and(|evs| evs.iter().any(|e| e
                    .derivation
                    .iter()
                    .any(|d| d.contains("ladybug_array_distance_scan"))))
            )
    );
}

#[tokio::test]
async fn prefilter_accepts_exactly_at_scan_cap() {
    let store = retired_test_store().await;
    // One upsert seeds the store's embedding marker; the bulk raw rows
    // bring the namespace to exactly PREFILTER_SCAN_CAP rows.
    store
        .upsert(
            "probe",
            "cap-seed",
            vec![1.0, 0.0, 0.0, 0.0],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    store
            .with_conn(|conn| {
                conn.query(&format!(
                    "UNWIND range(1, {}) AS n CREATE (:Memory {{id: 'cap-' + string(n), namespace: 'probe', content: 'row', user_id: 'agent', memory_type: 'fact', agent_name: 'agent', location: '', location_lines: '', metadata: '{{}}', embedding: [1.0, 0.0, 0.0, 0.0]}})",
                    PREFILTER_SCAN_CAP - 1
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    let at_cap_rows = store
        .with_conn(|conn| {
            let count = conn
                .query(&prefilter_query("probe", "", PREFILTER_SCAN_CAP))?
                .get_num_tuples() as usize;
            Ok(count)
        })
        .await
        .unwrap();
    assert_eq!(
        at_cap_rows, PREFILTER_SCAN_CAP,
        "fixture must sit exactly at the > cap boundary"
    );
    let query = vec![1.0, 0.0, 0.0, 0.0];
    let baseline = search_with_prefilter_override(&store, query.clone(), 5, false)
        .await
        .unwrap();
    let filtered = search_with_prefilter_override(&store, query, 5, true)
        .await
        .unwrap();
    let ids = |outcome: &DomainSearchOutcome| -> Vec<String> {
        outcome.results.iter().map(|r| r.id.clone()).collect()
    };
    assert_eq!(ids(&filtered), ids(&baseline));
    assert!(
        filtered
            .results
            .iter()
            .all(
                |r| r.evidence.as_ref().is_some_and(|evs| evs.iter().any(|e| e
                    .derivation
                    .iter()
                    .any(|d| d.contains("exact_dot_prefilter"))))
            )
    );
}
