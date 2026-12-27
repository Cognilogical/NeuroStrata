use super::super::*;
use crate::store::ladybug::tests::common::{result_ids, retired_test_payload};
use serde_json::json;

fn slot_row(
    id: &str,
    memory_type: &str,
    score: f32,
    kind: crate::traits::EvidenceKind,
) -> SearchResult {
    SearchResult {
        id: id.to_string(),
        score,
        payload: retired_test_payload(memory_type, "u", json!({})),
        evidence: Some(vec![crate::traits::SearchEvidence {
            kind,
            path: vec![],
            explanation: String::new(),
            derivation: vec![],
        }]),
    }
}

fn ranked(rows: &mut [SearchResult], ranks: &[(&str, usize)]) {
    let ranks: std::collections::HashMap<String, (usize, f32)> = ranks
        .iter()
        .map(|(id, rank)| (id.to_string(), (*rank, 0.0)))
        .collect();
    crate::store::ladybug::meaning_ranks::annotate_meaning_ranks(rows, &ranks);
}

fn sorted_ids(results: &[SearchResult]) -> Vec<String> {
    let mut ids = result_ids(results);
    ids.sort();
    ids
}

fn kept_ids(results: &[SearchResult]) -> Vec<String> {
    let mut ids: Vec<String> = results
        .iter()
        .filter(|r| crate::store::ladybug::meaning_ranks::is_meaning_top(r))
        .map(|r| r.id.clone())
        .collect();
    ids.sort();
    ids
}

/// The two direct matches closest by meaning keep their places even when rank
/// fusion scored them below the rules that fill the normative quota; the
/// linked-row slot stays, and the rules lose only the places the kept rows
/// took. Without ranks the page is exactly what the quotas gave before.
#[test]
fn reserve_keeps_the_closest_rows_by_meaning_ahead_of_the_quotas() {
    use crate::traits::EvidenceKind::{DirectMatch, OneHop};
    let rows = || {
        vec![
            slot_row("r1", "rule", 0.10, DirectMatch),
            slot_row("r2", "rule", 0.20, DirectMatch),
            slot_row("r3", "rule", 0.30, DirectMatch),
            slot_row("r4", "rule", 0.40, DirectMatch),
            slot_row("e1", "rule", 0.50, OneHop),
            slot_row("c1", "code_ast", 0.60, DirectMatch),
            slot_row("c2", "code_ast", 0.70, DirectMatch),
        ]
    };
    let page = super::super::reserve_normative_and_expansion_slots(rows(), 5);
    assert_eq!(sorted_ids(&page), ["e1", "r1", "r2", "r3", "r4"]);
    assert!(kept_ids(&page).is_empty());

    let mut tagged = rows();
    ranked(
        &mut tagged,
        &[("c2", 1), ("c1", 2), ("r4", 3), ("r1", 4), ("e1", 1)],
    );
    let page = super::super::reserve_normative_and_expansion_slots(tagged, 5);
    assert_eq!(sorted_ids(&page), ["c1", "c2", "e1", "r1", "r2"]);
    assert_eq!(
        kept_ids(&page),
        ["c1", "c2"],
        "a graph-only row is never kept"
    );
    assert_eq!(result_ids(&page)[0], "r1", "the page stays in score order");

    // The handler reserves again at the page size: the kept rows survive it.
    let again = super::super::reserve_normative_and_expansion_slots(page, 3);
    assert_eq!(sorted_ids(&again), ["c1", "c2", "r1"]);
}

/// When the search handler's filters remove the closest rows, the next call
/// keeps the closest rows that are left (a search filtered to rules keeps the
/// best rules by meaning), and the old tags do not linger.
#[test]
fn a_filtered_page_keeps_the_closest_rows_that_are_left() {
    use crate::traits::EvidenceKind::DirectMatch;
    let mut rows = vec![
        slot_row("d1", "rule", 0.10, DirectMatch),
        slot_row("d2", "rule", 0.20, DirectMatch),
        slot_row("d3", "rule", 0.30, DirectMatch),
        slot_row("d4", "rule", 0.35, DirectMatch),
        slot_row("d5", "rule", 0.38, DirectMatch),
        slot_row("m3", "rule", 0.40, DirectMatch),
        slot_row("m4", "rule", 0.45, DirectMatch),
        slot_row("c1", "code_ast", 0.50, DirectMatch),
        slot_row("doc", "doc_section", 0.55, DirectMatch),
    ];
    ranked(&mut rows, &[("c1", 1), ("doc", 2), ("m3", 3), ("m4", 4)]);
    let store_page = super::super::reserve_normative_and_expansion_slots(rows, 100);
    assert_eq!(kept_ids(&store_page), ["c1", "doc"]);
    let mut filtered = store_page;
    filtered.retain(|r| r.payload.memory_type == "rule");
    let page = super::super::reserve_normative_and_expansion_slots(filtered, 5);
    assert_eq!(kept_ids(&page), ["m3", "m4"]);
    assert_eq!(sorted_ids(&page), ["d1", "d2", "d3", "m3", "m4"]);
}

/// Kept rules use the normative places, so a code row that rank fusion put
/// above most rules (an exact symbol found by keywords) keeps its place when
/// the rows kept by meaning are rules.
#[test]
fn kept_rules_use_the_normative_places() {
    use crate::traits::EvidenceKind::DirectMatch;
    let mut rows = vec![
        slot_row("r1", "rule", 0.10, DirectMatch),
        slot_row("c1", "code_ast", 0.15, DirectMatch),
        slot_row("r2", "rule", 0.20, DirectMatch),
        slot_row("r3", "rule", 0.30, DirectMatch),
        slot_row("r4", "rule", 0.40, DirectMatch),
        slot_row("r5", "rule", 0.50, DirectMatch),
        slot_row("r6", "rule", 0.60, DirectMatch),
    ];
    ranked(&mut rows, &[("r6", 1), ("r5", 2)]);
    let page = super::super::reserve_normative_and_expansion_slots(rows, 5);
    assert_eq!(sorted_ids(&page), ["c1", "r1", "r2", "r5", "r6"]);
}

/// Kept rules count toward the normative quota's supply as well as its use:
/// with two kept rules and one other rule, that rule still gets the third
/// normative place ahead of better-scored code rows.
#[test]
fn kept_rules_leave_the_last_normative_place_to_another_rule() {
    use crate::traits::EvidenceKind::DirectMatch;
    let mut rows = vec![
        slot_row("c1", "code_ast", 0.10, DirectMatch),
        slot_row("c2", "code_ast", 0.20, DirectMatch),
        slot_row("c3", "code_ast", 0.30, DirectMatch),
        slot_row("r1", "rule", 0.40, DirectMatch),
        slot_row("r5", "rule", 0.50, DirectMatch),
        slot_row("r6", "rule", 0.60, DirectMatch),
    ];
    ranked(&mut rows, &[("r6", 1), ("r5", 2)]);
    let page = super::super::reserve_normative_and_expansion_slots(rows, 5);
    assert_eq!(sorted_ids(&page), ["c1", "c2", "r1", "r5", "r6"]);
}

/// Kept rules past `MAX_NORMATIVE_DISTANCE` still use normative places, so
/// an exact symbol keeps its place on the page.
#[test]
fn far_kept_rules_still_use_the_normative_places() {
    use crate::traits::EvidenceKind::DirectMatch;
    let mut rows = vec![
        slot_row("c1", "code_ast", 0.10, DirectMatch),
        slot_row("r1", "rule", 0.20, DirectMatch),
        slot_row("r2", "rule", 0.30, DirectMatch),
        slot_row("r3", "rule", 0.40, DirectMatch),
        slot_row("r5", "rule", 0.85, DirectMatch),
        slot_row("r6", "rule", 0.86, DirectMatch),
    ];
    ranked(&mut rows, &[("r6", 1), ("r5", 2)]);
    let page = super::super::reserve_normative_and_expansion_slots(rows, 5);
    assert_eq!(sorted_ids(&page), ["c1", "r1", "r2", "r5", "r6"]);
}

/// A graph-only twin keeps its place when its direct twin ranks outside the
/// two kept rows, as it did before meaning ranks.
#[test]
fn a_graph_twin_keeps_its_place_when_the_direct_twin_is_not_kept() {
    use crate::traits::EvidenceKind::{DirectMatch, OneHop};
    let mut rows = vec![
        slot_row("r1", "rule", 0.10, DirectMatch),
        slot_row("r2", "rule", 0.20, DirectMatch),
        slot_row("r3", "rule", 0.30, DirectMatch),
        slot_row("r4", "rule", 0.40, DirectMatch),
        slot_row("r5", "rule", 0.45, DirectMatch),
        slot_row("hyb::2::code", "code_ast", 0.05, OneHop),
        slot_row("hyb::3::code", "code_ast", 0.65, DirectMatch),
    ];
    ranked(&mut rows, &[("r1", 1), ("r2", 2), ("hyb::3::code", 40)]);
    let page = super::super::reserve_normative_and_expansion_slots(rows, 5);
    let ids = result_ids(&page);
    assert!(ids.contains(&"hyb::2::code".to_string()), "{ids:?}");
    assert!(!ids.contains(&"hyb::3::code".to_string()), "{ids:?}");
}

/// Dedupe keeps the better-scored twin of a logical id. It inherits the
/// dropped twin's better meaning rank, and a twin found only through the
/// graph gives way to a direct twin that has one.
#[test]
fn a_kept_rows_twin_keeps_its_place_after_dedupe() {
    use crate::traits::EvidenceKind::{DirectMatch, OneHop};
    let base = || {
        vec![
            slot_row("r1", "rule", 0.10, DirectMatch),
            slot_row("r2", "rule", 0.20, DirectMatch),
            slot_row("r3", "rule", 0.30, DirectMatch),
            slot_row("r4", "rule", 0.40, DirectMatch),
            slot_row("r5", "rule", 0.45, DirectMatch),
        ]
    };
    let mut rows = base();
    rows.push(slot_row("hyb::2::code", "code_ast", 0.60, DirectMatch));
    rows.push(slot_row("hyb::3::code", "code_ast", 0.65, DirectMatch));
    ranked(&mut rows, &[("hyb::3::code", 1)]);
    let page = super::super::reserve_normative_and_expansion_slots(rows, 5);
    assert_eq!(kept_ids(&page), ["hyb::2::code"]);

    let mut rows = base();
    rows.push(slot_row("hyb::2::code", "code_ast", 0.05, OneHop));
    rows.push(slot_row("hyb::3::code", "code_ast", 0.65, DirectMatch));
    ranked(&mut rows, &[("hyb::3::code", 1)]);
    let page = super::super::reserve_normative_and_expansion_slots(rows, 5);
    assert_eq!(kept_ids(&page), ["hyb::3::code"]);
}

/// A caller that picks a few rows of its own kind (the ruling nudge) puts
/// the two best by meaning among them first and keeps the rest in order.
#[test]
fn put_meaning_kept_first_orders_the_eligible_rows() {
    use crate::traits::EvidenceKind::DirectMatch;
    let mut rows = vec![
        slot_row("a", "rule", 0.1, DirectMatch),
        slot_row("b", "rule", 0.2, DirectMatch),
        slot_row("code", "code_ast", 0.3, DirectMatch),
        slot_row("c", "rule", 0.4, DirectMatch),
        slot_row("d", "rule", 0.5, DirectMatch),
    ];
    ranked(&mut rows, &[("code", 1), ("d", 2), ("c", 3), ("a", 9)]);
    crate::traits::put_meaning_kept_first(&mut rows, |r| r.payload.memory_type == "rule");
    assert_eq!(result_ids(&rows), ["d", "c", "a", "b", "code"]);
}

/// A one-row page keeps the row ranked 1st by meaning, even when the row
/// ranked 2nd has the better blended score.
#[test]
fn reserve_with_limit_one_keeps_meaning_rank_one() {
    use crate::traits::EvidenceKind::DirectMatch;
    let mut rows = vec![
        slot_row("second", "rule", 0.10, DirectMatch),
        slot_row("first", "rule", 0.40, DirectMatch),
    ];
    ranked(&mut rows, &[("first", 1), ("second", 2)]);
    let page = super::super::reserve_normative_and_expansion_slots(rows, 1);
    assert_eq!(result_ids(&page), ["first"]);
}

/// End to end through the store's hybrid search: a rule closest by meaning
/// with no keyword match keeps its place against rows found by both lists.
#[tokio::test]
async fn hybrid_search_keeps_the_closest_rule_by_meaning() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("meaning-top.lbug"), 4).unwrap();
    store.init("mt").await.unwrap();
    for i in 0..8 {
        let mut p = retired_test_payload("fact", "agent", json!({}));
        p.content = format!("deploy pipeline checklist step {i}");
        let v = vec![0.80, 0.60 - 0.01 * i as f32, 0.0, 0.0];
        store
            .upsert("mt", &format!("both-{i}"), v, p)
            .await
            .unwrap();
    }
    let mut rule = retired_test_payload("rule", "owner", json!({}));
    rule.content = "Ship releases only after the owner signs off.".to_string();
    store
        .upsert("mt", "meaning-rule", vec![1.0, 0.0, 0.0, 0.0], rule)
        .await
        .unwrap();
    let page = store
        .search_hybrid_with_domain(HybridDomainSearchRequest {
            principal: "admin",
            namespace: "mt",
            vector: vec![1.0, 0.0, 0.0, 0.0],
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
    assert!(
        result_ids(&page).contains(&"meaning-rule".to_string()),
        "{:?}",
        result_ids(&page)
    );
    assert!(
        page.iter()
            .any(|r| r.id == "meaning-rule"
                && crate::store::ladybug::meaning_ranks::is_meaning_top(r))
    );
}
