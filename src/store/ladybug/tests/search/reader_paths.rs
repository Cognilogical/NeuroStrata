//! The graph expansion and the vector scan, for a caller who may not read
//! some rows: no path names such a row, and such rows do not use up the scan.

use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use crate::store::ladybug::tests::search::search_with_prefilter_as;
use serde_json::json;

/// A row only alice may read, owned by kenton.
fn restricted(memory_type: &str) -> MemoryPayload {
    retired_test_payload(memory_type, "kenton", json!({ "visible_to": ["alice"] }))
}

async fn search_as(
    store: &LadybugStore,
    principal: &str,
    vector: Vec<f32>,
    limit: usize,
) -> crate::traits::DomainSearchOutcome {
    store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal,
            namespace: "probe",
            vector,
            limit,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: None,
            exact: false,
        })
        .await
        .unwrap()
}

/// Whether any result, or any evidence path, names `id`.
fn names(outcome: &crate::traits::DomainSearchOutcome, id: &str) -> bool {
    outcome.results.iter().any(|r| {
        r.id == id
            || r.evidence.iter().flatten().any(|e| {
                e.path
                    .iter()
                    .any(|edge| edge.source == id || edge.target == id)
            })
    })
}

/// primary -RELATES_TO-> mid <-GOVERNS- ruler, with mid only alice may read.
/// With limit 1 the primary is the only direct match, so the ruler comes back
/// only through mid.
#[tokio::test]
async fn a_governs_path_through_an_unreadable_row_is_not_shown() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "hidden-mid",
            vec![0.5, 0.0, 0.0, 0.0],
            restricted("fact"),
        )
        .await
        .unwrap();
    let ruler = retired_test_payload("fact", "agent", json!({ "governs": ["hidden-mid"] }));
    store
        .upsert("probe", "ruler", vec![0.2, 0.0, 0.0, 0.0], ruler)
        .await
        .unwrap();
    let primary = retired_test_payload("fact", "agent", json!({ "related_to": ["hidden-mid"] }));
    store
        .upsert("probe", "primary", vec![1.1, 0.0, 0.0, 0.0], primary)
        .await
        .unwrap();
    let query = vec![1.1, 0.0, 0.0, 0.0];

    let alice = search_as(&store, "alice", query.clone(), 1).await;
    let ruler_paths = |outcome: &crate::traits::DomainSearchOutcome| {
        outcome.results.iter().any(|r| {
            r.id == "ruler"
                && r.evidence.iter().flatten().any(|e| {
                    e.kind == crate::traits::EvidenceKind::Governs2hop
                        && e.path.iter().any(|edge| edge.target == "hidden-mid")
                })
        })
    };
    assert!(ruler_paths(&alice), "{:?}", alice.results);
    let bob = search_as(&store, "bob", query, 1).await;
    assert!(
        bob.results.iter().any(|r| r.id == "primary"),
        "{:?}",
        bob.results
    );
    assert!(!names(&bob, "hidden-mid"), "{:?}", bob.results);
}

/// fact -EXTRACTED_FROM-> task <-EXTRACTED_FROM- sibling, with the task only
/// alice may read.
#[tokio::test]
async fn a_sibling_path_through_an_unreadable_task_is_not_shown() {
    let store = retired_test_store().await;
    store
        .upsert("probe", "hidden-task", vec![0.0; 4], restricted("task"))
        .await
        .unwrap();
    // The sibling is a markdown row: the vector scan never reads that type,
    // so it can come back only through the task.
    for (id, memory_type, vector) in [
        ("seed", "fact", vec![1.1, 0.0, 0.0, 0.0]),
        ("sibling", "markdown", vec![0.0; 4]),
    ] {
        let p = retired_test_payload(
            memory_type,
            "agent",
            json!({ "extracted_from": ["hidden-task"] }),
        );
        store.upsert("probe", id, vector, p).await.unwrap();
    }
    let query = vec![0.9, 0.1, 0.1, 0.1];

    let alice = search_as(&store, "alice", query.clone(), 5).await;
    assert!(names(&alice, "hidden-task"), "{:?}", alice.results);
    let bob = search_as(&store, "bob", query, 5).await;
    assert!(
        bob.results.iter().any(|r| r.id == "seed"),
        "{:?}",
        bob.results
    );
    assert!(!names(&bob, "hidden-task"), "{:?}", bob.results);
}

/// A readable seed's neighbor that only alice may read is not shown to bob.
#[tokio::test]
async fn an_unreadable_graph_neighbor_is_not_shown() {
    let store = retired_test_store().await;
    store
        .upsert(
            "probe",
            "hidden-neighbor",
            vec![0.0, 0.0, 0.0, 1.0],
            restricted("fact"),
        )
        .await
        .unwrap();
    let seed = retired_test_payload(
        "fact",
        "agent",
        json!({ "related_to": ["hidden-neighbor"] }),
    );
    store
        .upsert("probe", "seed", vec![1.1, 0.0, 0.0, 0.0], seed)
        .await
        .unwrap();
    let query = vec![0.9, 0.1, 0.1, 0.1];

    // With limit 1 the seed is the only direct match: alice reaches the
    // neighbor through the seed's link, so bob's miss below is the
    // expansion's read check at work.
    let alice = search_as(&store, "alice", query.clone(), 1).await;
    let reached = alice.results.iter().any(|r| {
        r.id == "hidden-neighbor"
            && r.evidence.iter().flatten().any(|e| {
                e.kind == crate::traits::EvidenceKind::OneHop
                    && e.path
                        .iter()
                        .any(|edge| edge.source == "seed" || edge.target == "seed")
            })
    });
    assert!(reached, "{:?}", alice.results);
    let bob = search_as(&store, "bob", query, 1).await;
    assert!(
        bob.results.iter().any(|r| r.id == "seed"),
        "{:?}",
        bob.results
    );
    assert!(!names(&bob, "hidden-neighbor"), "{:?}", bob.results);
}

/// More closer unreadable rows than the first scan window holds still leave
/// bob the readable row further away.
#[tokio::test]
async fn unreadable_rows_do_not_use_up_the_vector_scan() {
    let store = retired_test_store().await;
    // limit 1 scans 10 rows first; 15 closer rows fill that window.
    for i in 0..15 {
        let v = vec![1.0, 0.01 * (i + 1) as f32, 0.0, 0.0];
        store
            .upsert("probe", &format!("secret-{i:02}"), v, restricted("fact"))
            .await
            .unwrap();
    }
    let open = retired_test_payload("fact", "agent", json!({}));
    store
        .upsert("probe", "open-fact", vec![1.0, 0.5, 0.3, 0.0], open)
        .await
        .unwrap();
    let query = vec![1.0, 0.001, 0.0, 0.0];

    let bob = search_as(&store, "bob", query.clone(), 1).await;
    let ids: Vec<&str> = bob.results.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["open-fact"], "{:?}", bob.results);
    assert!(!bob.incomplete, "the widened scan reached every row");
    let alice = search_as(&store, "alice", query, 1).await;
    assert!(
        alice.results[0].id.starts_with("secret-"),
        "{:?}",
        alice.results
    );
}

/// Readable rows of another domain that fill the first scan window are not
/// missing rows: the page falls back to them, the scan does not widen to the
/// row of the asked domain further away, and nothing is reported incomplete.
#[tokio::test]
async fn rows_of_another_domain_fill_the_fallback_page_without_widening() {
    let store = retired_test_store().await;
    // limit 1 scans 10 rows first; 15 closer rows of another domain fill it.
    for i in 0..15 {
        let v = vec![1.0, 0.01 * (i + 1) as f32, 0.0, 0.0];
        let p = retired_test_payload("fact", "agent", json!({ "domain": "beta" }));
        store
            .upsert("probe", &format!("beta-{i:02}"), v, p)
            .await
            .unwrap();
    }
    let alpha = retired_test_payload("fact", "agent", json!({ "domain": "alpha" }));
    store
        .upsert("probe", "alpha-fact", vec![1.0, 0.5, 0.3, 0.0], alpha)
        .await
        .unwrap();

    let found = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: vec![1.0, 0.001, 0.0, 0.0],
            limit: 1,
            include_tasks: false,
            include_archived: false,
            domains: &["alpha".to_string()],
            query_text: None,
            exact: false,
        })
        .await
        .unwrap();
    let ids: Vec<&str> = found.results.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        found.mode,
        crate::traits::DomainMatchMode::Vector,
        "{ids:?}"
    );
    assert_eq!(ids, ["beta-00"]);
    assert!(!found.incomplete, "the fallback page is full");
}

/// With the opt-in exact prefilter on, unreadable rows that fill its id set
/// do not hide the readable row further away: the search drops the
/// prefilter for the exact scan.
#[tokio::test]
async fn unreadable_rows_do_not_use_up_the_exact_prefilter() {
    let store = retired_test_store().await;
    let unit = |v: [f32; 4]| {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect::<Vec<f32>>()
    };
    // limit 1 keeps the 10 best ids; 15 closer unreadable rows fill them.
    for i in 0..15 {
        let v = unit([1.0, 0.01 * (i + 1) as f32, 0.0, 0.0]);
        store
            .upsert("probe", &format!("secret-{i:02}"), v, restricted("fact"))
            .await
            .unwrap();
    }
    let open = retired_test_payload("fact", "agent", json!({}));
    store
        .upsert("probe", "open-fact", unit([1.0, 0.5, 0.3, 0.0]), open)
        .await
        .unwrap();
    let query = unit([1.0, 0.001, 0.0, 0.0]);
    let path = |outcome: &crate::traits::DomainSearchOutcome| {
        outcome.results[0]
            .evidence
            .iter()
            .flatten()
            .flat_map(|e| e.derivation.clone())
            .collect::<Vec<_>>()
    };

    let alice = search_with_prefilter_as(&store, "alice", query.clone(), 1, true)
        .await
        .unwrap();
    assert!(
        alice.results[0].id.starts_with("secret-"),
        "{:?}",
        alice.results
    );
    assert!(
        path(&alice)
            .iter()
            .any(|d| d.contains("exact_dot_prefilter")),
        "{:?}",
        path(&alice)
    );
    let bob = search_with_prefilter_as(&store, "bob", query, 1, true)
        .await
        .unwrap();
    let ids: Vec<&str> = bob.results.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["open-fact"], "{:?}", bob.results);
    assert!(!bob.incomplete, "the exact scan reached every row");
}

/// More unreadable keyword matches than the hybrid keyword list holds still
/// leave bob the readable keyword match far by meaning, which the meaning
/// list, filled by closer readable rows, never reaches.
#[tokio::test]
async fn unreadable_keyword_matches_do_not_use_up_the_hybrid_keyword_list() {
    let store = retired_test_store().await;
    // limit 5 keeps 20 keyword matches; 25 unreadable ones outrank the open one.
    for i in 0..25 {
        let mut p = restricted("fact");
        p.content = format!("deploy pipeline checklist {i}");
        store
            .upsert(
                "probe",
                &format!("secret-{i:02}"),
                vec![0.0, 0.0, 1.0, 0.1],
                p,
            )
            .await
            .unwrap();
    }
    // 25 readable rows closer by meaning fill the 20 places of the meaning list.
    for i in 0..25 {
        let mut p = retired_test_payload("fact", "agent", json!({}));
        p.content = "Ship releases only after the owner signs off.".to_string();
        let v = vec![1.0, 0.01 * (i + 1) as f32, 0.0, 0.0];
        store
            .upsert("probe", &format!("near-{i:02}"), v, p)
            .await
            .unwrap();
    }
    let mut open = retired_test_payload("fact", "agent", json!({}));
    open.content = "deploy pipeline checklist for the open release train schedule".to_string();
    store
        .upsert("probe", "open-keyword", vec![0.0, 1.0, 0.0, 0.1], open)
        .await
        .unwrap();

    let page = store
        .search_hybrid_with_domain(HybridDomainSearchRequest {
            principal: "bob",
            namespace: "probe",
            vector: vec![1.0, 0.001, 0.0, 0.0],
            limit: 5,
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &[],
            query_text: Some("deploy pipeline checklist"),
            exact: false,
            search_mode: crate::traits::SearchMode::Hybrid,
            shown: None,
            keeps: None,
        })
        .await
        .unwrap()
        .results;
    let ids: Vec<&str> = page.iter().map(|r| r.id.as_str()).collect();
    assert!(ids.contains(&"open-keyword"), "{ids:?}");
    assert!(!ids.iter().any(|id| id.starts_with("secret-")), "{ids:?}");
}
