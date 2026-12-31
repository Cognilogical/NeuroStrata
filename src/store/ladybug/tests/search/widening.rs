//! When a vector scan widens: only to make up for rows the caller may not
//! read, counting only rows of the asked domain when the window holds one.

use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

const QUERY: [f32; 4] = [1.0, 0.0, 0.0, 0.0];

fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime")
        .block_on(future)
}

fn row(user_id: &str, domain: &str, restricted: bool) -> MemoryPayload {
    let mut metadata = json!({ "domain": domain });
    if restricted {
        metadata["visible_to"] = json!(["alice"]);
    }
    retired_test_payload("fact", user_id, metadata)
}

/// Seeds, closest first: one readable `alpha` row, `secret` rows of `alpha`
/// only alice may read, 1100 readable `beta` rows, then five readable `alpha`
/// rows past the first 1000-row window.
async fn domain_store(secret: usize) -> LadybugStore {
    let store = retired_test_store().await;
    // An ordinary write first records the store's embedding identity.
    store
        .upsert(
            "probe",
            "near-alpha",
            QUERY.to_vec(),
            row("agent", "alpha", false),
        )
        .await
        .unwrap();
    let mut layers = vec![
        (
            "beta",
            1100,
            [1.0, 0.2, 0.0, 0.0],
            row("agent", "beta", false),
        ),
        (
            "far-alpha",
            5,
            [1.0, 0.5, 0.0, 0.0],
            row("agent", "alpha", false),
        ),
    ];
    if secret > 0 {
        layers.insert(
            0,
            (
                "secret",
                secret,
                [1.0, 0.1, 0.0, 0.0],
                row("kenton", "alpha", true),
            ),
        );
    }
    for (prefix, count, vector, payload) in layers {
        store
            .create_rows_for_test("probe", prefix, count, &vector, &payload)
            .await
            .unwrap();
    }
    store
}

async fn search(
    store: &LadybugStore,
    principal: &str,
    domain: &str,
) -> crate::traits::DomainSearchOutcome {
    store
        .search_hybrid_with_domain(HybridDomainSearchRequest {
            principal,
            namespace: "probe",
            vector: QUERY.to_vec(),
            limit: 100,
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domains: &[domain.to_string()],
            query_text: None,
            exact: false,
            search_mode: crate::traits::SearchMode::Default,
            shown: Some(5),
            keeps: None,
        })
        .await
        .unwrap()
}

fn ids(outcome: &crate::traits::DomainSearchOutcome) -> Vec<&str> {
    outcome.results.iter().map(|r| r.id.as_str()).collect()
}

/// The first window holds one readable `alpha` row and hundreds bob may not
/// read: rows of `beta` do not count, so the scan widens to the five `alpha`
/// rows past it, and the page holds no `beta` row.
#[test]
fn other_domain_rows_do_not_stop_a_widened_scan() {
    run(async {
        let store = domain_store(500).await;
        let bob = search(&store, "bob", "alpha").await;
        let found = ids(&bob);
        assert_eq!(
            bob.mode,
            crate::traits::DomainMatchMode::Domain,
            "{found:?}"
        );
        assert!(found.contains(&"near-alpha"), "{found:?}");
        assert!(
            found.iter().any(|id| id.starts_with("far-alpha-")),
            "{found:?}"
        );
        assert!(!found.iter().any(|id| id.starts_with("beta-")), "{found:?}");
        assert!(
            !found.iter().any(|id| id.starts_with("secret-")),
            "{found:?}"
        );
        assert!(!bob.incomplete, "{found:?}");
    });
}

/// With no row the caller may not read, the scan does not widen: admin sees
/// the one `alpha` row of the first window, as an unwidened scan finds it,
/// and the search is not incomplete.
#[test]
fn a_window_without_unreadable_rows_does_not_widen() {
    run(async {
        let store = domain_store(0).await;
        let admin = search(&store, "admin", "alpha").await;
        let found = ids(&admin);
        assert_eq!(found, ["near-alpha"], "{found:?}");
        assert!(!admin.incomplete, "{found:?}");
    });
}

/// No row of the asked domain exists: the page falls back to the rows of
/// other domains, which fill it, so the scan neither widens to its 4000-row
/// bound nor says it is incomplete, for admin or for bob with unreadable rows
/// in the first window.
#[test]
fn a_domain_with_no_row_falls_back_without_widening() {
    run(async {
        let store = retired_test_store().await;
        store
            .upsert("probe", "seed", QUERY.to_vec(), row("agent", "beta", false))
            .await
            .unwrap();
        for (prefix, count, vector, payload) in [
            (
                "secret",
                50,
                [1.0, 0.1, 0.0, 0.0],
                row("kenton", "beta", true),
            ),
            (
                "beta",
                4100,
                [1.0, 0.2, 0.0, 0.0],
                row("agent", "beta", false),
            ),
        ] {
            store
                .create_rows_for_test("probe", prefix, count, &vector, &payload)
                .await
                .unwrap();
        }
        for principal in ["admin", "bob"] {
            let outcome = search(&store, principal, "gamma").await;
            assert_eq!(
                outcome.mode,
                crate::traits::DomainMatchMode::Vector,
                "{principal}"
            );
            assert!(outcome.results.len() >= 5, "{principal}");
            assert!(!outcome.incomplete, "{principal}");
        }
    });
}

/// Every row of the asked domain in the first window is one bob may not
/// read: the readable `beta` rows around them never stand in for `alpha`,
/// so the scan widens to the readable `alpha` rows past the window.
#[test]
fn unreadable_rows_of_the_asked_domain_do_not_let_other_domains_fill_it() {
    run(async {
        let store = retired_test_store().await;
        // An ordinary write first records the store's embedding identity.
        store
            .upsert("probe", "seed", QUERY.to_vec(), row("agent", "beta", false))
            .await
            .unwrap();
        for (prefix, count, vector, payload) in [
            (
                "secret",
                995,
                [1.0, 0.1, 0.0, 0.0],
                row("kenton", "alpha", true),
            ),
            (
                "beta",
                1100,
                [1.0, 0.2, 0.0, 0.0],
                row("agent", "beta", false),
            ),
            (
                "far-alpha",
                5,
                [1.0, 0.5, 0.0, 0.0],
                row("agent", "alpha", false),
            ),
        ] {
            store
                .create_rows_for_test("probe", prefix, count, &vector, &payload)
                .await
                .unwrap();
        }
        let bob = search(&store, "bob", "alpha").await;
        let found = ids(&bob);
        assert_eq!(
            bob.mode,
            crate::traits::DomainMatchMode::Domain,
            "{found:?}"
        );
        assert!(
            found.iter().any(|id| id.starts_with("far-alpha-")),
            "{found:?}"
        );
        assert!(
            !found
                .iter()
                .any(|id| id.starts_with("beta-") || *id == "seed"),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|id| id.starts_with("secret-")),
            "{found:?}"
        );
    });
}

/// The reply's filters choose which rows fill the page, never how a kept
/// row ranks: a rule behind 90 closer facts gets the same hybrid score
/// whether or not the reply drops the facts.
#[test]
fn reply_filters_never_change_a_kept_rows_hybrid_score() {
    run(async {
        let store = retired_test_store().await;
        store
            .upsert(
                "probe",
                "seed-fact",
                QUERY.to_vec(),
                retired_test_payload("fact", "agent", json!({})),
            )
            .await
            .unwrap();
        store
            .create_rows_for_test(
                "probe",
                "fact",
                89,
                &[1.0, 0.1, 0.0, 0.0],
                &retired_test_payload("fact", "agent", json!({})),
            )
            .await
            .unwrap();
        store
            .upsert(
                "probe",
                "far-rule",
                vec![1.0, 0.5, 0.0, 0.0],
                retired_test_payload("rule", "agent", json!({})),
            )
            .await
            .unwrap();
        let rules_only = std::sync::Arc::new(crate::domain::ReplyFilters {
            filters: crate::search::SearchFilters {
                memory_types: vec!["rule".to_string()],
                ..crate::search::SearchFilters::default_filters()
            },
            ..Default::default()
        });
        let mut scores = Vec::new();
        for keeps in [None, Some(rules_only)] {
            let outcome = store
                .search_hybrid_with_domain(HybridDomainSearchRequest {
                    principal: "admin",
                    namespace: "probe",
                    vector: QUERY.to_vec(),
                    limit: 100,
                    include_tasks: false,
                    include_archived: false,
                    include_code_ast: true,
                    domains: &[],
                    query_text: None,
                    exact: false,
                    search_mode: crate::traits::SearchMode::Hybrid,
                    shown: None,
                    keeps,
                })
                .await
                .unwrap();
            let rule = outcome
                .results
                .iter()
                .find(|r| r.id == "far-rule")
                .unwrap_or_else(|| panic!("{:?}", ids(&outcome)));
            scores.push(rule.score);
        }
        assert_eq!(scores[0], scores[1], "{scores:?}");
    });
}

/// Past the seed page too: with a page of 5, a rule behind 30 closer facts
/// that the reply drops still ranks 31st on the vector track, as it does
/// when the reply keeps the facts.
#[test]
fn a_kept_row_past_the_seed_page_keeps_its_scan_rank() {
    run(async {
        let store = retired_test_store().await;
        store
            .upsert(
                "probe",
                "seed-fact",
                QUERY.to_vec(),
                retired_test_payload("fact", "agent", json!({})),
            )
            .await
            .unwrap();
        store
            .create_rows_for_test(
                "probe",
                "fact",
                29,
                &[1.0, 0.1, 0.0, 0.0],
                &retired_test_payload("fact", "agent", json!({})),
            )
            .await
            .unwrap();
        store
            .upsert(
                "probe",
                "far-rule",
                vec![1.0, 0.5, 0.0, 0.0],
                retired_test_payload("rule", "agent", json!({})),
            )
            .await
            .unwrap();
        let rules_only = std::sync::Arc::new(crate::domain::ReplyFilters {
            filters: crate::search::SearchFilters {
                memory_types: vec!["rule".to_string()],
                ..crate::search::SearchFilters::default_filters()
            },
            ..Default::default()
        });
        let mut scores = Vec::new();
        for (limit, keeps) in [(100, None), (5, Some(rules_only))] {
            let outcome = store
                .search_hybrid_with_domain(HybridDomainSearchRequest {
                    principal: "admin",
                    namespace: "probe",
                    vector: QUERY.to_vec(),
                    limit,
                    include_tasks: false,
                    include_archived: false,
                    include_code_ast: true,
                    domains: &[],
                    query_text: None,
                    exact: false,
                    search_mode: crate::traits::SearchMode::Hybrid,
                    shown: None,
                    keeps,
                })
                .await
                .unwrap();
            let rule = outcome
                .results
                .iter()
                .find(|r| r.id == "far-rule")
                .unwrap_or_else(|| panic!("{:?}", ids(&outcome)));
            scores.push(rule.score);
        }
        assert_eq!(scores[0], scores[1], "{scores:?}");
    });
}

/// The vector scan widens to at least the lexical path's cap; its copy of
/// that number must not drift.
#[test]
fn the_vector_scan_floor_matches_the_lexical_cap() {
    assert_eq!(
        crate::store::ladybug::search::MIN_WIDENED_SCAN_ROWS,
        crate::store::ladybug::lexical::MAX_LEXICAL_SCAN_ROWS
    );
}

/// A reply that keeps only rules counts rules when it widens, and the page
/// picks rules too: 400 closer facts the reply drops (a full candidate pool
/// at a limit of 100) and hundreds of rows bob may not read do not hide the
/// five rules behind them.
#[test]
fn rules_behind_a_full_pool_of_dropped_facts_still_fill_the_page() {
    run(async {
        let store = retired_test_store().await;
        store
            .upsert(
                "probe",
                "seed-fact",
                QUERY.to_vec(),
                retired_test_payload("fact", "agent", json!({})),
            )
            .await
            .unwrap();
        let unreadable = retired_test_payload("fact", "kenton", json!({ "visible_to": ["alice"] }));
        for (prefix, count, vector, payload) in [
            (
                "fact",
                400,
                [1.0, 0.1, 0.0, 0.0],
                retired_test_payload("fact", "agent", json!({})),
            ),
            ("secret", 700, [1.0, 0.15, 0.0, 0.0], unreadable),
            (
                "rule",
                5,
                [1.0, 0.5, 0.0, 0.0],
                retired_test_payload("rule", "agent", json!({})),
            ),
        ] {
            store
                .create_rows_for_test("probe", prefix, count, &vector, &payload)
                .await
                .unwrap();
        }
        let rules_only = std::sync::Arc::new(crate::domain::ReplyFilters {
            filters: crate::search::SearchFilters {
                memory_types: vec!["rule".to_string()],
                ..crate::search::SearchFilters::default_filters()
            },
            ..Default::default()
        });
        let outcome = store
            .search_hybrid_with_domain(HybridDomainSearchRequest {
                principal: "bob",
                namespace: "probe",
                vector: QUERY.to_vec(),
                limit: 100,
                include_tasks: false,
                include_archived: false,
                include_code_ast: true,
                domains: &[],
                query_text: None,
                exact: false,
                search_mode: crate::traits::SearchMode::Hybrid,
                shown: None,
                keeps: Some(rules_only),
            })
            .await
            .unwrap();
        let rules: Vec<&str> = ids(&outcome)
            .into_iter()
            .filter(|id| id.starts_with("rule-"))
            .collect();
        assert_eq!(rules.len(), 5, "{:?}", ids(&outcome));
        assert_eq!(outcome.results.len(), 5, "{:?}", ids(&outcome));
        assert!(
            outcome
                .results
                .iter()
                .all(|r| r.payload.memory_type == "rule"),
            "{:?}",
            ids(&outcome)
        );
        assert!(
            !ids(&outcome).iter().any(|id| id.starts_with("secret-")),
            "{:?}",
            ids(&outcome)
        );
    });
}

/// With no readable row of the asked domain up to the widening bound, the
/// page treats rows bob may not read as absent: it falls back to other
/// domains, and the reply says the scan was incomplete, so the fallback page
/// carries the scan line even when full.
#[test]
fn a_fallback_at_the_widening_bound_reports_an_incomplete_scan() {
    run(async {
        let store = retired_test_store().await;
        store
            .upsert("probe", "seed", QUERY.to_vec(), row("agent", "beta", false))
            .await
            .unwrap();
        for (prefix, count, vector, payload) in [
            (
                "secret",
                995,
                [1.0, 0.1, 0.0, 0.0],
                row("kenton", "alpha", true),
            ),
            (
                "beta",
                4000,
                [1.0, 0.2, 0.0, 0.0],
                row("agent", "beta", false),
            ),
            (
                "far-alpha",
                5,
                [1.0, 0.5, 0.0, 0.0],
                row("agent", "alpha", false),
            ),
        ] {
            store
                .create_rows_for_test("probe", prefix, count, &vector, &payload)
                .await
                .unwrap();
        }
        let bob = search(&store, "bob", "alpha").await;
        let found = ids(&bob);
        assert!(bob.incomplete, "{found:?}");
        assert!(
            !found.iter().any(|id| id.starts_with("secret-")),
            "{found:?}"
        );
        assert_eq!(
            bob.mode,
            crate::traits::DomainMatchMode::Vector,
            "{found:?}"
        );
        let fallback = found
            .iter()
            .filter(|id| id.starts_with("beta-") || **id == "seed")
            .count();
        assert!(fallback >= 5, "{found:?}");
        let asked = ["alpha".to_string()];
        let fell_back = crate::domain::page_fell_back(&asked, &bob.results);
        assert!(fell_back, "{found:?}");
        // The reply shows a full page of five, as the search tool does.
        let line = crate::search::append_scan_incomplete_line(
            String::new(),
            bob.incomplete,
            5,
            5,
            fell_back,
        );
        assert!(line.contains("search_scan: incomplete"), "{line}");
    });
}
