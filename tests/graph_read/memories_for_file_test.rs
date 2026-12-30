//! Pins the `memories_for_file` ranking contract without a library target.
//!
//! The crate ships a binary only (see `Cargo.toml`), so this test compiles the
//! crate-free `graph_read::memories_for_file` module from its real path -- the
//! same pattern `tests/ingest/staged_publication_test.rs` uses for the id/hash
//! helpers.

#[allow(dead_code)]
#[path = "../../src/graph_read/memories_for_file.rs"]
mod memories_for_file;

use memories_for_file::{
    DEFAULT_LIMIT, DEFAULT_MEMORY_TYPES, GraphMatchKind, MAX_LIMIT, MemoryHit, NOT_SHOWN_NOTE,
    cites_path, fan_out_bucket, freshness_priority, memory_type_priority, not_shown_entry,
    query_failure_response, rank_hits, recall_line_chars, recommended_next_actions,
    split_whole_within,
};
use serde_json::{Value, json};

fn hit(
    id: &str,
    kind: GraphMatchKind,
    memory_type: &str,
    access_count: i64,
    metadata: Value,
) -> MemoryHit {
    MemoryHit {
        id: id.to_string(),
        memory_type: memory_type.to_string(),
        content: format!("content of {}", id),
        match_kind: kind,
        access_count,
        explanation: String::new(),
        metadata,
        conceptual_bridges: Vec::new(),
        linked_files: 0,
    }
}

/// A hit with the fan-out count `set_linked_files` would have measured.
fn hit_with_fan_out(
    id: &str,
    kind: GraphMatchKind,
    memory_type: &str,
    metadata: Value,
    linked_files: usize,
) -> MemoryHit {
    let mut h = hit(id, kind, memory_type, 0, metadata);
    h.linked_files = linked_files;
    h
}

#[test]
fn rank_hits_orders_enforced_rule_before_narrow_advisory() {
    // Same match kind: a broad ENFORCED rule (4 linked files, fan-out bucket
    // 1) must outrank a one-file PARTIAL advisory rule (bucket 0). Before
    // #208 the fan-out segment sat above the type segment, so the advisory won.
    let mut hits = vec![
        hit_with_fan_out(
            "narrow-advisory",
            GraphMatchKind::ExactFile,
            "rule",
            json!({ "enforcement": "PARTIAL" }),
            1,
        ),
        hit_with_fan_out(
            "broad-enforced",
            GraphMatchKind::ExactFile,
            "rule",
            json!({ "enforcement": "ENFORCED" }),
            4,
        ),
    ];
    assert_eq!(
        fan_out_bucket(1),
        fan_out_bucket(4) - 1,
        "buckets must differ"
    );
    rank_hits(&mut hits);
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, vec!["broad-enforced", "narrow-advisory"]);
}

#[test]
fn enforced_rule_survives_top_five_truncation() {
    // The default page is five hits. Five narrow advisory rules must not push
    // the one ENFORCED rule off the page.
    let mut hits = vec![hit_with_fan_out(
        "enforced-broad",
        GraphMatchKind::ExactFile,
        "rule",
        json!({ "enforcement": "ENFORCED" }),
        4,
    )];
    for i in 0..5 {
        hits.push(hit_with_fan_out(
            &format!("advisory-{i}"),
            GraphMatchKind::ExactFile,
            "rule",
            json!({ "enforcement": "PARTIAL" }),
            1,
        ));
    }
    rank_hits(&mut hits);
    hits.truncate(DEFAULT_LIMIT);
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert!(ids.contains(&"enforced-broad"), "page was {ids:?}");
    assert_eq!(hits.len(), DEFAULT_LIMIT);
}

#[test]
fn fan_out_still_breaks_ties_within_one_enforcement_class() {
    // Both PARTIAL rules share a type priority, so fan-out is still the
    // tiebreaker: the one-file rule says more about the file than the four-file
    // rule.
    let narrow = json!({ "enforcement": "PARTIAL" });
    let broad = json!({ "enforcement": "PARTIAL" });
    assert_eq!(
        memory_type_priority("rule", &narrow),
        memory_type_priority("rule", &broad)
    );
    let mut hits = vec![
        hit_with_fan_out("broad-partial", GraphMatchKind::ExactFile, "rule", broad, 4),
        hit_with_fan_out(
            "narrow-partial",
            GraphMatchKind::ExactFile,
            "rule",
            narrow,
            1,
        ),
    ];
    rank_hits(&mut hits);
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, vec!["narrow-partial", "broad-partial"]);
}

#[test]
fn match_kind_priority_orders_best_first() {
    assert!(GraphMatchKind::ExactSymbol.priority() < GraphMatchKind::ExactFile.priority());
    assert!(GraphMatchKind::ExactFile.priority() < GraphMatchKind::SymbolTwoHop.priority());
    assert!(GraphMatchKind::SymbolTwoHop.priority() < GraphMatchKind::AncestorDirectory.priority());
    assert!(GraphMatchKind::AncestorDirectory.priority() < GraphMatchKind::Related.priority());
    assert!(GraphMatchKind::Related.priority() < GraphMatchKind::MetadataFallback.priority());
    assert!(GraphMatchKind::MetadataFallback.priority() < GraphMatchKind::CitesFile.priority());
}

#[test]
fn the_citation_match_kind_serializes_by_name() {
    assert_eq!(json!(GraphMatchKind::CitesFile), json!("cites_file"));
    assert!(!GraphMatchKind::CitesFile.is_link());
    assert!(GraphMatchKind::MetadataFallback.is_link());
}

#[test]
fn a_citation_names_the_file_in_any_spelling_the_writer_used() {
    for raw in [
        "src/a.rs",
        "./src/a.rs",
        "src\\a.rs",
        "src/a.rs:12-20",
        "src/a.rs:7",
        "proj::src/a.rs",
        "proj::3::src/a.rs",
        "src/a.rs::Foo::bar",
    ] {
        assert!(cites_path(raw, "src/a.rs"), "{raw} cites src/a.rs");
    }
    for raw in ["", "src/b.rs", "a.rs", "src/a.rs.bak", "lib/src/a.rs"] {
        assert!(!cites_path(raw, "src/a.rs"), "{raw} does not cite src/a.rs");
    }
    assert!(cites_path("C:/repo/src/a.rs", "C:/repo/src/a.rs"));
}

#[test]
fn memory_type_priority_ranks_enforced_rules_first() {
    let enforced = json!({ "enforcement": "ENFORCED" });
    let partial = json!({ "enforcement": "PARTIAL" });
    let shaped_fact = json!({ "topology": {} });
    let plain_fact = json!({});
    assert!(memory_type_priority("rule", &enforced) < memory_type_priority("rule", &partial));
    assert!(memory_type_priority("rule", &partial) < memory_type_priority("fact", &shaped_fact));
    assert!(
        memory_type_priority("fact", &shaped_fact) < memory_type_priority("procedure", &json!({}))
    );
    assert!(
        memory_type_priority("procedure", &json!({})) < memory_type_priority("fact", &plain_fact)
    );
}

#[test]
fn freshness_priority_ranks_verified_first() {
    assert!(
        freshness_priority(&json!({ "verification": { "status": "verified" } }))
            < freshness_priority(&json!({}))
    );
    assert!(
        freshness_priority(&json!({}))
            < freshness_priority(&json!({ "verification": { "status": "contradicted" } }))
    );
}

#[test]
fn rank_hits_orders_by_kind_then_type_then_access_count() {
    let mut hits = vec![
        hit(
            "ancestor-rule",
            GraphMatchKind::AncestorDirectory,
            "rule",
            100,
            json!({ "enforcement": "ENFORCED" }),
        ),
        hit(
            "exact-fact",
            GraphMatchKind::ExactFile,
            "fact",
            100,
            json!({}),
        ),
        hit(
            "exact-rule",
            GraphMatchKind::ExactFile,
            "rule",
            0,
            json!({ "enforcement": "ENFORCED" }),
        ),
    ];
    rank_hits(&mut hits);
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, vec!["exact-rule", "exact-fact", "ancestor-rule"]);
}

#[test]
fn rank_hits_breaks_related_ties_by_access_count_descending() {
    let mut hits = vec![
        hit(
            "a",
            GraphMatchKind::Related,
            "rule",
            1,
            json!({ "enforcement": "ENFORCED" }),
        ),
        hit(
            "b",
            GraphMatchKind::Related,
            "rule",
            99,
            json!({ "enforcement": "ENFORCED" }),
        ),
    ];
    rank_hits(&mut hits);
    assert_eq!(hits[0].id, "b");
    assert_eq!(hits[1].id, "a");
}

#[test]
fn rank_hits_puts_the_newest_direct_match_first() {
    let mut hits = vec![
        hit(
            "older",
            GraphMatchKind::ExactFile,
            "rule",
            99,
            json!({ "valid_from": 1_700_000_000 }),
        ),
        hit(
            "newer",
            GraphMatchKind::ExactFile,
            "rule",
            0,
            json!({ "valid_from": 1_800_000_000 }),
        ),
    ];
    rank_hits(&mut hits);
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, vec!["newer", "older"]);
}

#[test]
fn constants_match_the_spec_defaults() {
    assert_eq!(DEFAULT_LIMIT, 5);
    assert_eq!(MAX_LIMIT, 20);
    assert_eq!(DEFAULT_MEMORY_TYPES, ["rule", "fact", "procedure"]);
}

// --- Task 4: conditional escalation from memories_for_file -----------------

#[test]
fn high_blast_radius_escalates_to_two_hop() {
    // blast_radius_count >= 15 -> T_HIGH_BLAST -> neurostrata_related(max_hops:2).
    let resp = recommended_next_actions(16, &[], 0, false, "NeuroStrata", Some("sym::foo"));
    assert_eq!(resp["status"], "success");
    let actions = resp["next_actions"].as_array().expect("next_actions array");
    assert!(!actions.is_empty(), "expected an escalation action");
    assert_eq!(actions[0]["trigger_id"], "T_HIGH_BLAST");
    assert_eq!(actions[0]["tool"], "neurostrata_related");
    assert_eq!(actions[0]["args"]["max_hops"], 2);
    assert_eq!(actions[0]["args"]["id"], "sym::foo");
    assert_eq!(actions[0]["args"]["namespace"], "NeuroStrata");
}

#[test]
fn empty_lookup_routes_to_locate() {
    // An empty lookup is T_AMBIGUOUS -> neurostrata_locate. Empty is NOT
    // "no governance": no response field may claim governance absence.
    let resp = recommended_next_actions(0, &[], 0, true, "NeuroStrata", Some("src/foo.rs"));
    assert_eq!(resp["status"], "empty");
    let actions = resp["next_actions"].as_array().expect("next_actions array");
    assert_eq!(actions[0]["trigger_id"], "T_AMBIGUOUS");
    assert_eq!(actions[0]["tool"], "neurostrata_locate");
    assert_eq!(actions[0]["args"]["namespace"], "NeuroStrata");
    assert_eq!(actions[0]["args"]["query"], "src/foo.rs");
    let lowered = resp.to_string().to_ascii_lowercase();
    for forbidden in ["no governance", "no rules", "governance absence"] {
        assert!(
            !lowered.contains(forbidden),
            "field claims absence: {forbidden}"
        );
    }
}

#[test]
fn empty_lookup_without_usable_seed_abstains() {
    // P2: an empty lookup with no seed cannot form a schema-valid `query`;
    // it must abstain with a suppressed_reason, not emit a locate with "".
    let resp = recommended_next_actions(0, &[], 0, true, "NeuroStrata", None);
    assert_eq!(resp["status"], "empty");
    assert_eq!(resp["next_actions"].as_array().unwrap().len(), 0);
    let reason = resp["suppressed_reason"]
        .as_str()
        .expect("suppressed_reason");
    assert!(
        reason.contains("no usable") && reason.contains("narrow"),
        "reason was {reason:?}"
    );
    let blank = recommended_next_actions(0, &[], 0, true, "NeuroStrata", Some("   "));
    assert_eq!(blank["next_actions"].as_array().unwrap().len(), 0);
}

#[test]
fn ordinary_single_file_edit_does_not_escalate() {
    // blast radius 3, no bridges -> no escalation; one-hop data is already
    // present in the response. suppressed_reason explains the abstention.
    let resp = recommended_next_actions(3, &[], 0, false, "NeuroStrata", Some("sym::x"));
    assert_eq!(resp["status"], "success");
    assert_eq!(resp["next_actions"].as_array().unwrap().len(), 0);
    let reason = resp["suppressed_reason"]
        .as_str()
        .expect("suppressed_reason");
    assert!(reason.contains("1-hop"), "reason was {reason:?}");
}

#[test]
fn conceptual_bridge_suggests_object_view() {
    let resp = recommended_next_actions(
        3,
        &["target-rule".to_string()],
        0,
        false,
        "NeuroStrata",
        Some("sym::seed"),
    );
    let actions = resp["next_actions"].as_array().unwrap();
    assert_eq!(actions[0]["trigger_id"], "T_SEED_EDGE");
    assert_eq!(actions[0]["tool"], "neurostrata_object_view");
    assert_eq!(actions[0]["args"]["id"], "target-rule");
    assert_eq!(actions[0]["args"]["namespace"], "NeuroStrata");
}

#[test]
fn staged_diff_scope_emits_schema_valid_args_only() {
    // diff_tour declares no `git_ref` argument: emit only {namespace, diff_text}.
    let resp = recommended_next_actions(3, &[], 3, false, "NeuroStrata", Some("sym::x"));
    let actions = resp["next_actions"].as_array().unwrap();
    assert_eq!(actions[0]["trigger_id"], "T_DIFF");
    assert_eq!(actions[0]["tool"], "neurostrata_diff_tour");
    let args = actions[0]["args"].as_object().unwrap();
    let mut keys: Vec<&str> = args.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["diff_text", "namespace"]);
    assert!(
        !args.contains_key("git_ref"),
        "diff_tour has no git_ref arg"
    );
}

#[test]
fn high_blast_without_seed_emits_no_related_action() {
    // A high blast radius with no usable seed must NOT emit a schema-invalid
    // related action with args.id == "".
    let resp = recommended_next_actions(16, &[], 0, false, "NeuroStrata", None);
    assert_eq!(resp["next_actions"].as_array().unwrap().len(), 0);
    let reason = resp["suppressed_reason"].as_str().unwrap();
    assert!(reason.contains("usable seed"), "reason was {reason:?}");

    // Whitespace-only seed is equally unusable.
    let resp = recommended_next_actions(16, &[], 0, false, "NeuroStrata", Some("   "));
    assert_eq!(resp["next_actions"].as_array().unwrap().len(), 0);
}

#[test]
fn next_actions_are_capped_at_three() {
    let bridges: Vec<String> = (0..5).map(|i| format!("bridge-{i}")).collect();
    let resp = recommended_next_actions(16, &bridges, 3, false, "NeuroStrata", Some("sym::x"));
    assert_eq!(resp["next_actions"].as_array().unwrap().len(), 3);
}

#[test]
fn query_failure_response_keeps_legacy_fields_and_adds_receipt_fields() {
    // Finding 1: a failed lookup carries the additive §5 receipt fields so it
    // is never misread as "no governance". Legacy fields keep exact values.
    let resp = query_failure_response("src/server.rs", "boom: query failed");
    assert_eq!(resp["memories"], json!([]));
    assert_eq!(resp["unsupported"], json!(false));
    assert_eq!(resp["path"], json!("src/server.rs"));
    assert_eq!(resp["error"], json!("boom: query failed"));
    assert_eq!(resp["status"], "failed");
    assert_eq!(resp["next_actions"], json!([]));
    let reason = resp["suppressed_reason"]
        .as_str()
        .expect("suppressed_reason present when no actions fired");
    assert!(
        !reason.trim().is_empty(),
        "abstention must say why no actions fired"
    );
    let lowered = resp.to_string().to_ascii_lowercase();
    for forbidden in ["no governance", "no rules", "governance absence"] {
        assert!(
            !lowered.contains(forbidden),
            "field claims absence: {forbidden}"
        );
    }
}

fn row(id: &str, content: &str) -> Value {
    json!({ "id": id, "memory_type": "rule", "content": content })
}

#[test]
fn recall_line_chars_counts_the_printed_line_in_utf16_units() {
    // "[NeuroStrata rule r1] abc" is 25 units, plus the newline.
    assert_eq!(recall_line_chars("rule", "r1", "abc"), 26);
    // A character outside the BMP is two UTF-16 units, as a JS length counts it.
    assert_eq!(recall_line_chars("rule", "r1", "\u{1F600}"), 25);
}

#[test]
fn split_whole_within_never_cuts_and_keeps_rank_order() {
    let long = "x".repeat(300);
    let rows = vec![
        row("first", "short"),
        row("too-long", &long),
        row("third", "also short"),
    ];
    // Room for both short memories and the long one's pointer. While the
    // first is placed, room is kept for a pointer line for each later memory,
    // and a pointer line is longer than "also short".
    let budget = recall_line_chars("rule", "first", "short")
        + recall_line_chars("rule", "too-long", NOT_SHOWN_NOTE)
        + recall_line_chars("rule", "third", NOT_SHOWN_NOTE);
    let (whole, not_shown) = split_whole_within(rows, budget);
    let ids = |v: &[Value]| v.iter().map(|r| r["id"].clone()).collect::<Vec<_>>();
    // A later, smaller memory still fits after a long one is left out.
    assert_eq!(ids(&whole), [json!("first"), json!("third")]);
    assert_eq!(ids(&not_shown), [json!("too-long")]);
    // Whatever is sent is sent whole.
    assert_eq!(whole[0]["content"], json!("short"));
    assert_eq!(whole[1]["content"], json!("also short"));
}

#[test]
fn split_whole_within_counts_the_pointer_line_it_sends() {
    let long = "x".repeat(300);
    let rows = vec![row("too-long", &long), row("small", "fits")];
    // Room for the small memory alone, but not for it plus the pointer line.
    let budget = recall_line_chars("rule", "small", "fits")
        + recall_line_chars("rule", "too-long", NOT_SHOWN_NOTE)
        - 1;
    let (whole, not_shown) = split_whole_within(rows, budget);
    assert!(whole.is_empty());
    assert_eq!(not_shown.len(), 2);
}

/// A memory that fills the whole budget would leave the pointer after it
/// over `max_chars`, so it becomes a pointer too.
#[test]
fn split_whole_within_keeps_room_for_the_pointers_after_it() {
    // Long enough that the two pointer lines alone fit in its budget.
    let filler = "y".repeat(400);
    let rows = vec![row("fills", &filler), row("too-long", &"x".repeat(5000))];
    let budget = recall_line_chars("rule", "fills", &filler);
    let (whole, not_shown) = split_whole_within(rows, budget);
    let sent: usize = whole
        .iter()
        .map(|r| {
            recall_line_chars(
                "rule",
                r["id"].as_str().unwrap(),
                r["content"].as_str().unwrap(),
            )
        })
        .chain(
            not_shown
                .iter()
                .map(|r| recall_line_chars("rule", r["id"].as_str().unwrap(), NOT_SHOWN_NOTE)),
        )
        .sum();
    assert!(sent <= budget, "sent {sent} > {budget}");
    assert_eq!(not_shown.len(), 2);
}

#[test]
fn split_whole_within_sends_everything_when_it_fits_and_nothing_when_zero() {
    let rows = vec![row("a", "one"), row("b", "two")];
    let (whole, not_shown) = split_whole_within(rows.clone(), usize::MAX);
    assert_eq!(whole.len(), 2);
    assert!(not_shown.is_empty());
    let (whole, not_shown) = split_whole_within(rows, 0);
    assert!(whole.is_empty());
    assert_eq!(not_shown.len(), 2);
}

#[test]
fn not_shown_entry_is_a_pointer_without_any_text_of_the_memory() {
    let entry = not_shown_entry(&row("rule-9", "SECRET BODY TEXT"), "src/lib.rs");
    assert_eq!(
        entry,
        json!({"id": "rule-9", "memory_type": "rule", "path": "src/lib.rs", "note": NOT_SHOWN_NOTE})
    );
    assert!(!entry.to_string().contains("SECRET"));
    assert!(NOT_SHOWN_NOTE.contains("neurostrata_get_memory"));
}
