use super::*;

fn rule(id: &str, content: &str) -> SearchResult {
    SearchResult {
        id: id.to_string(),
        score: 1.0,
        payload: MemoryPayload {
            content: content.to_string(),
            user_id: "owner".to_string(),
            memory_type: "rule".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({}),
        },
        evidence: None,
    }
}

#[test]
fn truncate_bytes_stays_on_a_char_boundary() {
    // "é" is two bytes: a 5-byte budget keeps one whole char plus the
    // ellipsis; a 4-byte budget cannot keep one, so it keeps none.
    assert_eq!(truncate_bytes("ééé", 5), "é...");
    assert_eq!(truncate_bytes("ééé", 4), "...");
    assert_eq!(truncate_bytes("short", 100), "short");
    assert_eq!(truncate_bytes("anything", 3), "");
}

#[test]
fn pack_keeps_whole_rules_while_they_fit() {
    let rules = [rule("a", "first rule"), rule("b", "second rule")];
    let (lines, dropped) =
        pack_golden_rules(&rules, 4096, |r, snippet| format!("{}: {}", r.id, snippet));
    assert!(dropped.is_empty());
    assert_eq!(lines, vec!["a: first rule", "b: second rule"]);
}

#[test]
fn pack_omits_a_rule_whole_when_it_does_not_fit() {
    let long_tail = "Second sentence that would be sliced in the middle. ".repeat(20);
    let rules = [rule("a", &format!("First sentence. {long_tail}"))];
    // Room for the first sentence only would have been enough before, but
    // the whole rule must not be cut to a sentence.
    let budget = "a: First sentence.".len() + 1;
    let (lines, dropped) = pack_golden_rules(&rules, budget, |r, snippet| {
        format!("{}: {}", r.id, snippet)
    });
    assert!(lines.is_empty());
    assert_eq!(dropped, vec!["a".to_string()]);
}

#[test]
fn pack_never_exceeds_the_budget_on_an_exact_fill_boundary() {
    let rules = [rule("a", "first rule"), rule("b", "second rule")];
    let first = "a: first rule";
    let second = "b: second rule";
    // The second line exactly fills the remaining raw room, but the
    // newline joining it to the block does not fit: it must be dropped
    // rather than charged after it was already accepted.
    let budget = first.len() + 1 + second.len();
    let (lines, dropped) = pack_golden_rules(&rules, budget, |r, snippet| {
        format!("{}: {}", r.id, snippet)
    });
    assert_eq!(lines, vec![first.to_string()]);
    assert_eq!(dropped, vec!["b".to_string()]);
    let packed: usize = lines.iter().map(|line| line.len() + 1).sum();
    assert!(packed <= budget, "packed {packed} exceeds budget {budget}");

    // One byte more and the same line fits exactly, with no overrun.
    let (lines, dropped) = pack_golden_rules(&rules, budget + 1, |r, snippet| {
        format!("{}: {}", r.id, snippet)
    });
    assert_eq!(lines.len(), 2);
    assert!(dropped.is_empty());
    let packed: usize = lines.iter().map(|line| line.len() + 1).sum();
    assert_eq!(packed, budget + 1);
}

#[test]
fn pack_counts_rules_the_budget_left_out() {
    let rules = [rule("a", &"x".repeat(4000)), rule("b", "never fits")];
    // The first whole rule fills the budget; the second has no room.
    let (lines, dropped) =
        pack_golden_rules(&rules, 4010, |r, snippet| format!("{}: {}", r.id, snippet));
    assert_eq!(lines.len(), 1);
    assert_eq!(dropped, vec!["b".to_string()]);
}

#[test]
fn session_start_sections_names_the_handoff_note_first() {
    let note = "handoff: finish the packer";
    let rules = [rule("a", "a rule")];
    let (handoff, golden) = session_start_sections(Some(note), &rules);
    assert_eq!(handoff.as_deref(), Some(note));
    assert_eq!(golden, vec!["[rule] a: a rule"]);
}

#[test]
fn session_start_sections_shares_one_byte_budget() {
    let note = "n".repeat(SESSION_START_HANDOFF_MAX_BYTES * 2);
    let rules: Vec<SearchResult> = (0..40)
        .map(|i| rule(&format!("r{i}"), &"word ".repeat(200)))
        .collect();
    let (handoff, golden) = session_start_sections(Some(&note), &rules);
    let handoff = handoff.expect("handoff note");
    assert!(handoff.len() <= SESSION_START_HANDOFF_MAX_BYTES);
    let used: usize = handoff.len() + 1 + golden.iter().map(|g| g.len() + 1).sum::<usize>();
    assert!(
        used <= SESSION_START_SECTION_MAX_BYTES,
        "sections within one budget: {used}"
    );
    assert!(
        golden
            .last()
            .is_some_and(|last| last.contains("more Golden Rules")),
        "dropped rules are named, not silently lost: {golden:?}"
    );
    // The notice names exactly the rules that were not delivered and
    // points to get_snapshot; the count comes from delivered lines.
    let last = golden.last().expect("a last line");
    let delivered = golden.iter().filter(|line| line.starts_with('[')).count();
    let dropped_ids: Vec<String> = rules.iter().skip(delivered).map(|r| r.id.clone()).collect();
    // Room is left, so every id left out is named.
    assert_eq!(last, &golden_rules_dropped_notice(&dropped_ids, usize::MAX));
    assert!(last.contains("call neurostrata_get_snapshot"));
}

#[test]
fn pack_stops_at_the_first_rule_that_could_fit_alone() {
    // A later smaller rule never jumps the queue; a rule too big to ever
    // fit is skipped (rule 9028ffc9).
    let rules = [
        rule("a", &"a".repeat(50)),
        rule("huge", &"h".repeat(500)),
        rule("b", &"b".repeat(60)),
        rule("c", "c"),
    ];
    let (lines, left_out) =
        pack_golden_rules(&rules, 100, |r, snippet| format!("{}: {}", r.id, snippet));
    assert_eq!(lines, vec![format!("a: {}", "a".repeat(50))]);
    assert_eq!(left_out, vec!["huge", "b", "c"]);
}

#[test]
fn session_start_reserves_the_notice_only_when_a_rule_is_left_out() {
    // One rule whose line fits the whole 4,096-byte budget, but not once
    // the notice is set aside: it is sent whole, with no notice.
    let content = "x".repeat(4090 - "[rule] a: ".len());
    let rules = [rule("a", &content)];
    let (_, golden) = session_start_sections(None, &rules);
    assert_eq!(golden, vec![format!("[rule] a: {content}")]);
}

#[test]
fn session_start_keeps_a_rule_only_beside_the_notice_naming_the_rest() {
    // r8 fills the budget exactly beside the count-only notice, but not
    // beside the notice that names r8 and r9; it fits the budget alone,
    // so the walk stops there and the notice names both (rule 9028ffc9).
    let short = golden_rules_short_notice(1).len();
    let target = SESSION_START_SECTION_MAX_BYTES - short - 1;
    let mut rules: Vec<SearchResult> = (0..8)
        .map(|i| rule(&format!("r{i}"), &"a".repeat(400)))
        .collect();
    // "[rule] r8: " is 11 bytes; each line also charges its newline.
    rules.push(rule("r8", &"b".repeat(target - 8 * 412 - 1 - 11)));
    rules.push(rule("r9", &"c".repeat(3000)));
    let (_, golden) = session_start_sections(None, &rules);
    assert_eq!(golden.len(), 9, "{golden:?}");
    assert!(golden[7].starts_with("[rule] r7: "), "{golden:?}");
    assert_eq!(
        golden[8],
        golden_rules_full_notice(&["r8".to_string(), "r9".to_string()])
    );
    let used: usize = golden.iter().map(|l| l.len() + 1).sum();
    assert!(used <= SESSION_START_SECTION_MAX_BYTES, "{used}");
}

#[test]
fn session_start_stops_at_a_rule_that_fits_only_alone() {
    // r0 fits the whole budget alone but not beside any notice: the walk
    // stops at it, so no later, smaller rule goes ahead of it, and the
    // notice names every rule left out.
    let budget = SESSION_START_SECTION_MAX_BYTES;
    let prefix = |id: &str| format!("[rule] {id}: ").len();
    let mut rules = vec![rule("r0", &"x".repeat(budget - 40 - prefix("r0")))];
    for i in 1..11 {
        let id = format!("r{i}");
        rules.push(rule(&id, &"a".repeat(100)));
    }
    let ids: Vec<String> = rules.iter().map(|r| r.id.clone()).collect();
    let (_, golden) = session_start_sections(None, &rules);
    assert_eq!(golden, vec![golden_rules_full_notice(&ids)]);
}

#[test]
fn session_start_names_every_left_out_id_beside_the_rules() {
    // The notice names all 29 rules left out, and the rule before them is
    // kept beside it.
    let ids: Vec<String> = (0..30).map(|i| format!("{:036}", i)).collect();
    let mut rules = vec![rule(&ids[0], &"y".repeat(900))];
    rules.push(rule(&ids[1], &"x".repeat(3000)));
    for id in &ids[2..] {
        rules.push(rule(id, &"z".repeat(4000)));
    }
    let (_, golden) = session_start_sections(None, &rules);
    assert_eq!(golden.len(), 2, "{golden:?}");
    assert!(golden[0].starts_with(&format!("[rule] {}: y", ids[0])));
    assert_eq!(golden[1], golden_rules_full_notice(&ids[1..]));
    let used: usize = golden.iter().map(|g| g.len() + 1).sum();
    assert!(used <= SESSION_START_SECTION_MAX_BYTES, "{used}");
}

/// The count-only notice is sized for the count actually left out: with
/// 100 rules and the first one kept, the notice reads +99, so a first
/// rule that fits beside "+99" is not dropped to make room for "+100".
#[test]
fn session_start_sizes_the_short_notice_for_the_count_left_out() {
    let budget = SESSION_START_SECTION_MAX_BYTES;
    let short99 = golden_rules_short_notice(99).len();
    let prefix = "[rule] r0: ".len();
    let first = "a".repeat(budget - short99 - 2 - prefix);
    let mut rules = vec![rule("r0", &first)];
    for i in 1..100 {
        rules.push(rule(&format!("{i:0>60}"), &"c".repeat(100)));
    }
    let (_, golden) = session_start_sections(None, &rules);
    assert!(
        golden.first().is_some_and(|l| l.starts_with("[rule] r0: ")),
        "the first rule fits beside the +99 notice: {:?}",
        golden
            .iter()
            .map(|l| &l[..l.len().min(40)])
            .collect::<Vec<_>>()
    );
    assert_eq!(golden.len(), 2);
    assert_eq!(golden[1], golden_rules_short_notice(99));
    let used: usize = golden.iter().map(|l| l.len() + 1).sum();
    assert!(used <= budget, "{used} > {budget}");
}

/// A whole id list that fits exactly is sent whole, even when a shorter
/// prefix with ", ..." would be longer.
#[test]
fn dropped_notice_sends_a_whole_list_that_fits_exactly() {
    let ids = vec!["r1".to_string(), "r2".to_string()];
    let full = golden_rules_full_notice(&ids);
    assert_eq!(golden_rules_dropped_notice(&ids, full.len()), full);
}

/// Rules come first once the id list can't fit: when setting aside the
/// notice for the ids left out leaves so many out that their full list is
/// over the budget, the room falls back to the count-and-pointer form and
/// the rules are packed again, instead of keeping the large room for a
/// list that can no longer be written whole.
#[test]
fn session_start_keeps_the_rules_when_the_id_list_stops_fitting() {
    let note = "n".repeat(SESSION_START_HANDOFF_MAX_BYTES * 2);
    let ids: Vec<String> = (0..95)
        .map(|i| format!("00000000-0000-4000-8000-{:012}", i))
        .collect();
    let rules: Vec<SearchResult> = ids.iter().map(|id| rule(id, &"x".repeat(100))).collect();
    let (handoff, golden) = session_start_sections(Some(&note), &rules);
    let budget = SESSION_START_SECTION_MAX_BYTES - handoff.unwrap().len() - 1;
    // Each line is "[rule] <36-byte id>: " + 100 = 144 bytes (+1); with
    // the short notice's room set aside, about 20 fit the 3071 bytes.
    let line = 144 + 1;
    let short = golden_rules_short_notice(95).len() + 1;
    let expected = (budget - short) / line;
    assert!(expected >= 19, "{expected}");
    let kept = golden.iter().filter(|g| g.starts_with("[rule] ")).count();
    assert_eq!(kept, expected, "{golden:?}");
    let notice = golden.last().expect("a notice");
    assert!(notice.starts_with("(+"), "{notice}");
    assert!(
        notice.contains(ids[expected].as_str()),
        "the first id left out is named: {notice}"
    );
    let used: usize = golden.iter().map(|g| g.len() + 1).sum();
    assert!(used <= budget, "{used} > {budget}");
}

#[test]
fn dropped_notice_names_every_id_the_room_allows() {
    let ids: Vec<String> = (0..10).map(|i| format!("{:036}", i)).collect();
    // Room for all: every id, no ", ...".
    let all = golden_rules_dropped_notice(&ids, 4096);
    for id in &ids {
        assert!(all.contains(id.as_str()), "{all}");
    }
    assert!(!all.contains(", ..."), "{all}");
    // Less room: ids while they fit, then ", ...", never over the room.
    let some = golden_rules_dropped_notice(&ids, 200);
    assert!(some.len() <= 200, "{some}");
    assert!(
        some.contains(ids[0].as_str()) && some.contains(", ...;"),
        "{some}"
    );
    // No room for one id: the count and the pointer only.
    let short = golden_rules_dropped_notice(&ids, 70);
    assert_eq!(short, golden_rules_short_notice(10));
    // Not even that: nothing.
    assert_eq!(golden_rules_dropped_notice(&ids, 10), "");
}

/// F4/F0225: the delivered and dropped counts are asserted from a
/// fixture-side model, not read back off the SUT's own output. The model,
/// from the constants alone: the handoff is capped at 1024 bytes (1025
/// with its newline), leaving 3071 of 4096. A whole 200-word rule line is
/// "[rule] rN: " + 1000 = 1011 bytes (+1 newline). Packed with the whole
/// 3071, r0..r2 fit (3036) and r3 does not, so 37 rules are left out.
/// The room set aside is then the notice naming all 37 (r3..r39, under
/// 250 bytes): r0 and r1 fit (2024), r2 needs 1012 of what is left, and
/// could fit alone, so packing stops there and 38 rules are left out. The
/// notice for 38 still fits the room left (3071 - 2024 - 1 = 1046), so
/// the room is set aside again for 38 ids and the walk ends on the same
/// split: r0, r1, and a notice naming r2..r39.
#[test]
fn session_start_sections_pins_the_independently_expected_counts() {
    let note = "n".repeat(SESSION_START_HANDOFF_MAX_BYTES * 2);
    let rules: Vec<SearchResult> = (0..40)
        .map(|i| rule(&format!("r{i}"), &"word ".repeat(200)))
        .collect();
    let (handoff, golden) = session_start_sections(Some(&note), &rules);
    assert_eq!(handoff.unwrap().len(), SESSION_START_HANDOFF_MAX_BYTES);
    assert_eq!(golden_rules_short_notice(40).len(), 54);
    let whole = |i: usize| format!("[rule] r{i}: {}", "word ".repeat(200));
    let ids: Vec<String> = (2..40).map(|i| format!("r{i}")).collect();
    let notice = format!(
        "(+38 more Golden Rules: ids {}; call neurostrata_get_snapshot)",
        ids.join(", ")
    );
    assert_eq!(golden, vec![whole(0), whole(1), notice]);
}

/// A rule whose last sentence carries the point: cutting it to its first
/// sentence would keep the wrong half.
fn rule_with_point_last(id: &str) -> SearchResult {
    rule(
        id,
        &format!(
            "Builds go through the build script. {} Never run cargo directly.",
            "Filler that explains why. ".repeat(20)
        ),
    )
}

#[test]
fn session_start_never_cuts_a_rule_whose_last_sentence_carries_the_point() {
    let big = rule("big", &"word ".repeat(700));
    let point = rule_with_point_last("point");
    let rules = [big.clone(), point.clone(), rule("small", "short rule")];
    let (_, golden) = session_start_sections(None, &rules);
    let whole = |r: &SearchResult| {
        format!(
            "[{}] {}: {}",
            r.payload.memory_type, r.id, r.payload.content
        )
    };
    // Every rule line is a whole rule; "point" is never shortened.
    for line in golden.iter().filter(|line| line.starts_with('[')) {
        assert!(
            rules.iter().any(|r| &whole(r) == line),
            "a rule line was cut: {line}"
        );
    }
    assert!(
        !golden.iter().any(|line| line.contains("Builds go through")
            && !line.contains("Never run cargo directly.")),
        "{golden:?}"
    );
    // A rule left out is named by id in the notice that ends the block.
    if !golden.contains(&whole(&point)) {
        let notice = golden.last().expect("a notice");
        assert!(notice.starts_with("(+"), "{golden:?}");
        assert!(notice.contains("point"), "{golden:?}");
    }
}

/// The number of rules a session-start notice line accounts for, or
/// `None` when the line is a rule.
fn left_out_count(line: &str) -> Option<usize> {
    line.strip_prefix("(+")?.split(' ').next()?.parse().ok()
}

/// Every rule is either sent whole or counted by the notice, and the
/// section stays inside its budget.
fn assert_accounted(golden: &[String], rules: &[SearchResult]) {
    let total: usize = golden.iter().map(|g| g.len() + 1).sum();
    assert!(
        total <= SESSION_START_SECTION_MAX_BYTES,
        "{total} bytes: {golden:?}"
    );
    let mut shown = 0;
    let mut counted = 0;
    // Each shown rule appears once, in rank order: its index in `rules`
    // only goes up, so a repeated or reordered line fails here.
    let mut last_index: Option<usize> = None;
    for line in golden {
        match left_out_count(line) {
            Some(n) => counted += n,
            None => {
                let index = rules
                    .iter()
                    .position(|r| line == &format!("[rule] {}: {}", r.id, r.payload.content));
                let index = index.unwrap_or_else(|| panic!("a rule line was cut: {line}"));
                assert!(
                    last_index.is_none_or(|last| index > last),
                    "a rule is repeated or out of rank order: {golden:?}"
                );
                last_index = Some(index);
                shown += 1;
            }
        }
    }
    assert_eq!(shown + counted, rules.len(), "{golden:?}");
}

// Ported from the closed duplicate branch (task um0e): notice-budget
// edge cases #162 did not pin yet.

#[test]
fn pack_never_splits_multibyte_text() {
    let rules = vec![rule("a", &"é".repeat(1000)), rule("b", &"ü".repeat(1500))];
    let (lines, left_out) = pack_golden_rules(&rules, 2500, |_, c| c.to_string());
    assert_eq!(lines, vec!["é".repeat(1000)]);
    assert_eq!(left_out, vec!["b".to_string()]);
}

#[test]
fn session_start_accounts_for_every_rule_in_a_nearly_full_budget() {
    // 10 lines of 400 bytes leave about 86 free bytes: the 20 rules left
    // out cannot all be named there, so the notice shortens itself.
    let rules: Vec<SearchResult> = (0..30)
        .map(|i| rule(&format!("r{i:02}"), &"x".repeat(388)))
        .collect();
    let (_, golden) = session_start_sections(None, &rules);
    assert_accounted(&golden, &rules);
}

#[test]
fn session_start_names_left_out_rules_in_rank_order() {
    let rules = vec![
        rule("a", &"x".repeat(3900)),
        rule("b", &"x".repeat(500)),
        rule("huge", &"y".repeat(SESSION_START_SECTION_MAX_BYTES + 1)),
        rule("c", &"x".repeat(500)),
    ];
    let (_, golden) = session_start_sections(None, &rules);
    assert_accounted(&golden, &rules);
    let notice = golden.last().unwrap();
    let ids = notice
        .split_once("ids ")
        .and_then(|(_, rest)| rest.split_once(';'))
        .map(|(ids, _)| ids)
        .expect("the notice names ids");
    assert_eq!(
        ids.split(", ").collect::<Vec<_>>(),
        vec!["b", "huge", "c"],
        "{notice}"
    );
}

#[test]
fn session_start_survives_a_first_rule_that_fills_the_budget_exactly() {
    let first = "x".repeat(SESSION_START_SECTION_MAX_BYTES - 1 - "[rule] r000: ".len());
    let mut rules = vec![rule("r000", &first)];
    rules.extend((1..300).map(|i| rule(&format!("r{i:03}"), "Small rule.")));
    let (_, golden) = session_start_sections(None, &rules);
    assert_accounted(&golden, &rules);
}

#[test]
fn session_start_sends_rules_that_fill_the_budget_exactly_with_no_notice() {
    // Four lines of 1023 bytes charge 1024 each: the budget, to the byte.
    let rules: Vec<SearchResult> = (0..4)
        .map(|i| rule(&format!("r{i}"), &"x".repeat(1012)))
        .collect();
    let (_, golden) = session_start_sections(None, &rules);
    assert_eq!(golden.len(), 4, "{golden:?}");
    assert_accounted(&golden, &rules);
}

#[test]
fn session_start_keeps_the_notice_inside_the_budget_when_little_room_is_left() {
    for free in [74, 65, 20, 1] {
        let first = "x".repeat(SESSION_START_SECTION_MAX_BYTES - free - 1 - "[rule] r0: ".len());
        let mut rules = vec![rule("r0", &first)];
        rules.extend((1..10).map(|i| rule(&format!("r{i}"), &"z".repeat(100))));
        let (_, golden) = session_start_sections(None, &rules);
        assert_accounted(&golden, &rules);
    }
}

#[test]
fn get_snapshot_golden_rules_section_sends_every_rule_whole() {
    let rules: Vec<SearchResult> = (0..12)
        .map(|i| rule_with_point_last(&format!("r{i:02}")))
        .collect();
    let section = format_golden_rules_section(&rules);
    for r in &rules {
        assert!(
            section.contains(&format!("`{}`: {}", r.id, r.payload.content)),
            "rule {} is not whole: {section}",
            r.id
        );
    }
    assert!(!section.contains("more Golden Rules"), "{section}");
}

#[test]
fn format_golden_rules_section_has_no_byte_cap() {
    // Formerly: ..._reports_rules_left_out and
    // ..._keeps_header_and_notice_inside_the_budget. The snapshot is the
    // complete source the pointer names, so it leaves no rule out.
    let rules: Vec<SearchResult> = (0..80)
        .map(|i| rule(&format!("r{i:02}"), &"word ".repeat(300)))
        .collect();
    let section = format_golden_rules_section(&rules);
    assert!(section.len() > SESSION_START_SECTION_MAX_BYTES);
    let delivered = section
        .lines()
        .filter(|line| line.starts_with("  - ["))
        .count();
    assert_eq!(delivered, rules.len());
    assert!(!section.contains("more Golden Rules"), "{section}");
}

#[test]
fn latest_task_note_returns_the_latest_trimmed_note_and_skips_blanks() {
    let task_with_history = |history: Value| MemoryPayload {
        content: "task work".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({
            "task": {
                "status": "in_progress",
                "history": history
            }
        }),
    };

    // Reverse scan returns the latest note rather than the first, and trims
    // surrounding whitespace.
    let payload = task_with_history(json!([
        { "status": "open", "note": "first note" },
        { "status": "in_progress", "note": "  latest handoff note \n" }
    ]));
    assert_eq!(
        latest_task_note(&payload).as_deref(),
        Some("latest handoff note")
    );

    // Trailing history entries with no `note` field or a blank/whitespace
    // `note` are skipped so an earlier non-empty note is still found.
    let with_trailing_noteless = task_with_history(json!([
        { "status": "open", "note": "earlier note" },
        { "status": "in_progress", "note": "kept note" },
        { "status": "in_progress" },
        { "status": "in_progress", "note": null },
        { "status": "in_progress", "note": "   \t\n  " }
    ]));
    assert_eq!(
        latest_task_note(&with_trailing_noteless).as_deref(),
        Some("kept note")
    );

    // When every note in history is empty or whitespace-only, None is returned.
    let blank_latest = task_with_history(json!([
        { "status": "open", "note": "" },
        { "status": "in_progress", "note": "   \t\n  " }
    ]));
    assert_eq!(latest_task_note(&blank_latest), None);

    // #636: non-string note values are skipped (not coerced/panicked).
    let non_string_notes = task_with_history(json!([
        { "status": "open", "note": "real note" },
        { "status": "in_progress", "note": 123 },
        { "status": "in_progress", "note": true },
        { "status": "in_progress", "note": {"a": 1} },
        { "status": "in_progress", "note": ["x"] }
    ]));
    assert_eq!(
        latest_task_note(&non_string_notes).as_deref(),
        Some("real note")
    );

    // #644: non-object entries are skipped and scan order is positional
    // (reverse array order), not timestamp order.
    let positional_scan = task_with_history(json!([
        { "status": "open", "at": "2026-06-03T00:00:00Z", "note": "older position" },
        "raw",
        42,
        null,
        { "status": "in_progress", "at": "2026-01-01T00:00:00Z", "note": "newer position despite older timestamp" }
    ]));
    assert_eq!(
        latest_task_note(&positional_scan).as_deref(),
        Some("newer position despite older timestamp")
    );

    // The daemon's own notes are not a handoff, whatever state move or
    // lifecycle report wrote them; an agent's note on a move is.
    let automatic = [
        json!({ "from": "open", "to": "in_progress", "note": "claim" }),
        json!({ "from": "in_progress", "to": "open", "note": "release: session 'ses_a' went stale after 60 minutes" }),
        json!({ "from": "in_progress", "to": "open", "note": "release: session 'ses_a' was taken over by session 'ses_b': it is gone" }),
        json!({ "from": "in_progress", "to": "open", "note": "release: the claim by session 'ses_a' had ended" }),
        json!({ "from": "in_progress", "to": "open", "note": "release: the holder never recorded a session" }),
        json!({ "from": "open", "to": "in_progress", "note": "claim (took over a stale claim by agent-a)" }),
        json!({ "from": "open", "to": "in_progress", "note": "claim (took over a live claim by agent-a: it is gone)" }),
        json!({ "from": "blocked", "to": "open", "note": FOLLOW_UP_ACTIVATED_NOTE }),
        json!({ "from": "in_progress", "to": "in_progress", "note": "renamed: 'old title' -> 'new title'" }),
        json!({ "from": "in_progress", "to": "in_progress", "note": "handoff (compact, 2026-12-08T10:00:00Z): status in_progress." }),
        json!({ "from": "in_progress", "to": "in_progress", "note": "session ses_a replaced by ses_c (clear)" }),
    ];
    for entry in &automatic {
        assert_eq!(
            latest_task_note(&task_with_history(json!([entry]))),
            None,
            "{entry}"
        );
    }
    let mut history =
        vec![json!({ "from": "open", "to": "in_progress", "note": "Next: run the parser tests" })];
    history.extend(automatic);
    assert_eq!(
        latest_task_note(&task_with_history(json!(history))).as_deref(),
        Some("Next: run the parser tests")
    );
    for note in [
        "claim the release slot, then tag",
        "handoff (see below): run the tests",
        "session notes were replaced by a plan",
        "renamed: 'parse' -> 'parse_expr' in the parser; next: fix the callers",
    ] {
        let history = json!([{ "from": "in_progress", "to": "in_progress", "note": note }]);
        assert_eq!(
            latest_task_note(&task_with_history(history)).as_deref(),
            Some(note)
        );
    }

    // #638: A task with an empty history array yields None.
    let no_history = task_with_history(json!([]));
    assert_eq!(latest_task_note(&no_history), None);

    // #638: missing task key and non-array history both yield None.
    let missing_task = MemoryPayload {
        content: "task work".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    assert_eq!(latest_task_note(&missing_task), None);
    let non_array_history = task_with_history(json!("not-an-array"));
    assert_eq!(latest_task_note(&non_array_history), None);
}

#[test]
fn latest_session_handoff_note_picks_handoff_but_skips_replacement() {
    let task_with_history = |history: Value| MemoryPayload {
        content: "task work".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({
            "task": {
                "status": "in_progress",
                "history": history
            }
        }),
    };

    let handoff = "handoff (manual, 2026-12-08T10:00:00Z): status in_progress. Last message: \"Wrote the parser\".";

    // Handoff-only history: session helper returns it, latest_task_note stays None.
    let handoff_only = task_with_history(json!([
        { "from": "open", "to": "in_progress", "note": "claim" },
        { "from": "in_progress", "to": "in_progress", "note": handoff }
    ]));
    assert_eq!(
        latest_session_handoff_note(&handoff_only).as_deref(),
        Some(handoff)
    );
    assert_eq!(latest_task_note(&handoff_only), None);

    // Replacement note is automatic and not handoff-shaped: skip it, pick earlier handoff.
    let replacement_after_handoff = task_with_history(json!([
        { "from": "in_progress", "to": "in_progress", "note": handoff },
        { "from": "in_progress", "to": "in_progress", "note": "session ses_a replaced by ses_c (clear)" }
    ]));
    assert_eq!(
        latest_session_handoff_note(&replacement_after_handoff).as_deref(),
        Some(handoff)
    );

    // A compaction lifecycle handoff wins over an older agent note (aligns with
    // compact reply / latest_handoff) because the compaction is newer.
    let real_before_handoff = task_with_history(json!([
        { "from": "in_progress", "to": "in_progress", "note": "Next: run the parser tests" },
        { "from": "in_progress", "to": "in_progress", "note": handoff }
    ]));
    assert_eq!(
        latest_session_handoff_note(&real_before_handoff).as_deref(),
        Some(handoff)
    );

    // A newer agent note wins over an older compaction handoff: take whichever
    // is newer (except end-like markers never displace an agent note).
    let real_after_handoff = task_with_history(json!([
        { "from": "in_progress", "to": "in_progress", "note": handoff },
        { "from": "in_progress", "to": "in_progress", "note": "Next: run the parser tests" }
    ]));
    assert_eq!(
        latest_session_handoff_note(&real_after_handoff).as_deref(),
        Some("Next: run the parser tests")
    );

    // A non-compaction lifecycle handoff is a generic marker: the agent's own
    // note wins so end/clear/deleted/logout/prompt_input_exit/other/unknown
    // reasons do not hide intentional handoff text. If no agent note exists,
    // fall back to that end-like handoff.
    let end_handoff = "handoff (end, 2026-12-08T10:00:00Z): [untrusted reason] status in_progress.";
    let clear_handoff =
        "handoff (clear, 2026-12-08T10:00:00Z): [untrusted reason] status in_progress.";
    let deleted_handoff =
        "handoff (deleted, 2026-12-08T10:00:00Z): [untrusted reason] status in_progress.";
    let logout_handoff =
        "handoff (logout, 2026-12-08T10:00:00Z): [untrusted reason] status in_progress.";
    let prompt_exit_handoff =
        "handoff (prompt_input_exit, 2026-12-08T10:00:00Z): [untrusted reason] status in_progress.";
    let bypass_handoff = "handoff (bypass_permissions_disabled, 2026-12-08T10:00:00Z): [untrusted reason] status in_progress.";
    let other_handoff =
        "handoff (other, 2026-12-08T10:00:00Z): [untrusted reason] status in_progress.";
    let unknown_handoff = "handoff (some_future_harness_reason, 2026-12-08T10:00:00Z): [untrusted reason] status in_progress.";
    for end_like in [
        end_handoff,
        clear_handoff,
        deleted_handoff,
        logout_handoff,
        prompt_exit_handoff,
        bypass_handoff,
        other_handoff,
        unknown_handoff,
    ] {
        let agent_before = task_with_history(json!([
            { "from": "in_progress", "to": "in_progress", "note": "Next: run the parser tests" },
            { "from": "in_progress", "to": "in_progress", "note": end_like }
        ]));
        assert_eq!(
            latest_session_handoff_note(&agent_before).as_deref(),
            Some("Next: run the parser tests"),
            "agent note must win over {end_like}"
        );
        let no_agent = task_with_history(json!([
            { "from": "open", "to": "in_progress", "note": "claim" },
            { "from": "in_progress", "to": "in_progress", "note": end_like }
        ]));
        assert_eq!(
            latest_session_handoff_note(&no_agent).as_deref(),
            Some(end_like),
            "end-like handoff is fallback when no agent note: {end_like}"
        );
    }

    // Auto/default compaction handoffs still win over an older agent note so the
    // session file stays aligned with compact reply/latest_handoff.
    let auto_handoff = "handoff (auto, 2026-12-08T10:00:00Z): status in_progress. Last message: \"auto compacted\".";
    let agent_before_auto = task_with_history(json!([
        { "from": "in_progress", "to": "in_progress", "note": "Next: run the parser tests" },
        { "from": "in_progress", "to": "in_progress", "note": auto_handoff }
    ]));
    assert_eq!(
        latest_session_handoff_note(&agent_before_auto).as_deref(),
        Some(auto_handoff)
    );
    let compact_default_handoff =
        "handoff (compact, 2026-12-08T10:00:00Z): status in_progress. Last message: \"compacted\".";
    let agent_before_compact = task_with_history(json!([
        { "from": "in_progress", "to": "in_progress", "note": "Next: run the parser tests" },
        { "from": "in_progress", "to": "in_progress", "note": compact_default_handoff }
    ]));
    assert_eq!(
        latest_session_handoff_note(&agent_before_compact).as_deref(),
        Some(compact_default_handoff)
    );

    // A later automatic note is skipped in favor of an earlier real note.
    let auto_after_real = task_with_history(json!([
        { "from": "in_progress", "to": "in_progress", "note": "Next: run the parser tests" },
        { "from": "in_progress", "to": "in_progress", "note": "session ses_a replaced by ses_c (clear)" }
    ]));
    assert_eq!(
        latest_session_handoff_note(&auto_after_real).as_deref(),
        Some("Next: run the parser tests")
    );
}

/// A room the count-only notice fills exactly keeps the notice, so no rule
/// is left out unnamed; one byte less holds no notice, and the rules that
/// fit stay.
#[test]
fn session_start_keeps_a_notice_that_fills_the_room_exactly() {
    let rules = [rule("a", "small one"), rule("b", &"y".repeat(40))];
    let exact = golden_rules_short_notice(1).len() + 1;
    let lines = session_start_rules_within(&rules, exact);
    let used: usize = lines.iter().map(|l| l.len() + 1).sum();
    assert!(used <= exact, "{used} > {exact}: {lines:?}");
    assert_eq!(
        lines,
        vec![golden_rules_short_notice(2)],
        "every rule left out is named: {lines:?}"
    );
    let short = session_start_rules_within(&rules, exact - 1);
    let used: usize = short.iter().map(|l| l.len() + 1).sum();
    assert!(used < exact, "{used} >= {exact}: {short:?}");
    assert_eq!(
        short,
        vec!["[rule] a: small one".to_string()],
        "one byte short, no notice fits and the rule that fits stays"
    );
}

/// At the room the count-only notice fills exactly, leaving a tenth rule
/// out makes the notice a byte too long for it: the earlier packing stays,
/// so the rule that fits is kept rather than lost with the notice.
#[test]
fn session_start_keeps_the_fitting_rule_when_a_tenth_left_out_rule_outgrows_the_room() {
    let mut rules = vec![rule("a", "small one")];
    for id in ["b", "c", "d", "e", "f", "g", "h", "i", "j"] {
        rules.push(rule(id, &"y".repeat(40)));
    }
    let exact = golden_rules_short_notice(1).len() + 1;
    assert_eq!(golden_rules_short_notice(9).len() + 1, exact);
    assert_eq!(golden_rules_short_notice(10).len() + 1, exact + 1);
    let lines = session_start_rules_within(&rules, exact);
    let used: usize = lines.iter().map(|l| l.len() + 1).sum();
    assert!(used <= exact, "{used} > {exact}: {lines:?}");
    assert_eq!(lines, vec!["[rule] a: small one".to_string()]);
}
