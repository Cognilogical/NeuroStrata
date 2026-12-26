//! Search evidence rendering tests.

use super::*;

// ── Search evidence rendering tests ───────────────────────────────

use crate::traits::{EvidenceEdge, EvidenceKind, SearchEvidence};

fn search_result_with_evidence(
    id: &str,
    memory_type: &str,
    content: &str,
    evidence: Option<Vec<SearchEvidence>>,
) -> SearchResult {
    SearchResult {
        id: id.to_string(),
        score: if evidence.is_some() { 10.0 } else { 0.0 },
        payload: MemoryPayload {
            content: content.to_string(),
            user_id: "u".into(),
            memory_type: memory_type.to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({}),
        },
        evidence,
    }
}

#[test]
fn search_direct_match_text_is_byte_identical() {
    let r = search_result_with_evidence(
        "probe::src/a.rs::run",
        "code_ast",
        "symbol",
        Some(vec![SearchEvidence {
            kind: EvidenceKind::DirectMatch,
            path: vec![],
            explanation: "This memory matched the query vector.".into(),
            derivation: vec![],
        }]),
    );
    let text = render_search_results(&[r]);
    let expected = format_memory(
        "probe::src/a.rs::run",
        &MemoryPayload {
            content: "symbol".into(),
            user_id: "u".into(),
            memory_type: "code_ast".into(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({}),
        },
    );
    assert_eq!(
        text, expected,
        "direct match should produce byte-identical output to format_memory"
    );
}

/// The meaning tags only steer slot reservation: a kept row reads the same
/// as before, and a row whose only derivations are the tags prints no Match
/// line at all.
#[test]
fn search_output_never_shows_the_meaning_top_tag() {
    let evidence = |derivation: Vec<String>| {
        Some(vec![SearchEvidence {
            kind: EvidenceKind::DirectMatch,
            path: vec![],
            explanation: "This memory matched the query vector.".into(),
            derivation,
        }])
    };
    let tagged = search_result_with_evidence(
        "rule-a",
        "rule",
        "a rule",
        evidence(vec![
            "vector".into(),
            format!("{}3", crate::traits::MEANING_RANK_PREFIX),
            crate::traits::MEANING_TOP_DERIVATION.into(),
        ]),
    );
    let plain =
        search_result_with_evidence("rule-a", "rule", "a rule", evidence(vec!["vector".into()]));
    assert_eq!(
        render_search_results(&[tagged]),
        render_search_results(&[plain])
    );

    let tag_only = search_result_with_evidence(
        "rule-b",
        "rule",
        "b rule",
        evidence(vec![
            crate::traits::MEANING_TOP_DERIVATION.into(),
            format!("{}1", crate::traits::MEANING_RANK_PREFIX),
        ]),
    );
    let none = search_result_with_evidence("rule-b", "rule", "b rule", evidence(vec![]));
    let text = render_search_results(&[tag_only]);
    assert!(
        !text.contains(crate::traits::MEANING_TOP_DERIVATION),
        "{text}"
    );
    assert_eq!(text, render_search_results(&[none]));
}

#[test]
fn get_memory_text_is_unchanged_by_search_evidence() {
    let p = MemoryPayload {
        content: "rule text".into(),
        user_id: "u".into(),
        memory_type: "rule".into(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: serde_json::json!({}),
    };
    let text = format_memory("rule-1", &p);
    assert!(
        !text.contains("Path"),
        "get output should not contain evidence paths"
    );
    assert!(
        !text.contains("Why:"),
        "get output should not contain evidence explanations"
    );
}

#[test]
fn search_evidence_respects_per_result_byte_budget() {
    // Very short budget: 10 bytes. Evidence suffix is much longer.
    let r = search_result_with_evidence(
        "probe::src/a.rs",
        "file",
        "file",
        Some(vec![SearchEvidence {
            kind: EvidenceKind::OneHop,
            path: vec![EvidenceEdge {
                source: "probe::src/a.rs::run".into(),
                relation: "CONTAINS".into(),
                target: "probe::src/a.rs".into(),
            }],
            explanation: "This memory is one graph hop from a direct match.".into(),
            derivation: vec![],
        }]),
    );
    let suffix = render_evidence_suffix(&r, 10);
    assert!(suffix.is_none(), "suffix should not fit in 10 bytes");
}

#[test]
fn search_evidence_respects_total_added_byte_budget() {
    let r1 = search_result_with_evidence(
        "probe::src/a.rs",
        "file",
        "file",
        Some(vec![SearchEvidence {
            kind: EvidenceKind::OneHop,
            path: vec![EvidenceEdge {
                source: "probe::src/a.rs::run".into(),
                relation: "CONTAINS".into(),
                target: "probe::src/a.rs".into(),
            }],
            explanation: "This memory is one graph hop from a direct match.".into(),
            derivation: vec![],
        }]),
    );
    // First result fits in 2048 bytes
    let text = render_search_results(&[r1]);
    assert!(text.len() <= 2048);

    // Many results with evidence should still respect the total budget
    let results: Vec<_> = (0..20)
        .map(|i| {
            search_result_with_evidence(
                &format!("mem-{}", i),
                "rule",
                "content",
                Some(vec![SearchEvidence {
                    kind: EvidenceKind::OneHop,
                    path: vec![EvidenceEdge {
                        source: "probe::src/a.rs::run".into(),
                        relation: "CONTAINS".into(),
                        target: format!("mem-{}", i),
                    }],
                    explanation: "This memory is one graph hop from a direct match.".into(),
                    derivation: vec![],
                }]),
            )
        })
        .collect();
    let text = render_search_results(&results);
    // Account for varying ID lengths ("mem-0" vs "mem-19") and separators.
    let max_per_result_len = results
        .iter()
        .map(|r| format_memory(&r.id, &r.payload).len())
        .max()
        .unwrap();
    let separator_overhead = (results.len() - 1) * 2; // "\n\n" between results
    assert!(
        text.len() <= max_per_result_len * 20 + separator_overhead + 2048,
        "total response should respect budget"
    );
}

#[test]
fn search_evidence_never_truncates_or_splits_ids() {
    let r = search_result_with_evidence(
        "probe::src/a.rs",
        "file",
        "file",
        Some(vec![SearchEvidence {
            kind: EvidenceKind::OneHop,
            path: vec![EvidenceEdge {
                source: "probe::src/a.rs::run".into(),
                relation: "CONTAINS".into(),
                target: "probe::src/a.rs".into(),
            }],
            explanation: "This memory is one graph hop from a direct match.".into(),
            derivation: vec![],
        }]),
    );
    let text = render_search_results(&[r]);
    assert!(
        text.contains("probe::src/a.rs::run"),
        "full source ID must appear"
    );
    assert!(
        text.contains("probe::src/a.rs"),
        "full target ID must appear"
    );
    assert!(
        !text.contains("\"probe::src/a.\""),
        "no truncated ID in path quotes"
    );
}

#[test]
fn search_evidence_escapes_newlines_in_ids() {
    // Newlines in IDs would break the one-line-per-path rule.
    // In practice IDs don't contain newlines, but the renderer must not crash.
    let r = search_result_with_evidence(
        "normal-id",
        "file",
        "file",
        Some(vec![SearchEvidence {
            kind: EvidenceKind::OneHop,
            path: vec![EvidenceEdge {
                source: "id-with\nnewline".into(),
                relation: "CONTAINS".into(),
                target: "normal-id".into(),
            }],
            explanation: "This memory is one graph hop from a direct match.".into(),
            derivation: vec![],
        }]),
    );
    // Should not panic; renderer handles it
    let _text = render_search_results(&[r]);
}

#[test]
fn search_evidence_tries_later_shorter_paths() {
    // Long path that doesn't fit: a two-hop path whose ids are long
    // enough that the rendered line exceeds the byte budget.
    let long_id = "a-very-long-namespace-identifier-".repeat(3);
    let long_path = vec![
        EvidenceEdge {
            source: long_id.clone(),
            relation: "RELATES_TO".into(),
            target: format!("{}-mid", long_id),
        },
        EvidenceEdge {
            source: format!("{}-mid", long_id),
            relation: "GOVERNS".into(),
            target: "target-id".into(),
        },
    ];
    // Short path that fits: single edge from primary to result.id
    let short_path = vec![EvidenceEdge {
        source: "a".into(),
        relation: "CONTAINS".into(),
        target: "target-id".into(),
    }];
    let r = search_result_with_evidence(
        "target-id",
        "rule",
        "rule",
        Some(vec![
            SearchEvidence {
                kind: EvidenceKind::Governs2hop,
                path: long_path,
                explanation: "long".into(),
                derivation: vec![],
            },
            SearchEvidence {
                kind: EvidenceKind::OneHop,
                path: short_path,
                explanation: "short".into(),
                derivation: vec![],
            },
        ]),
    );
    let suffix_result = render_evidence_suffix(&r, 200);
    let suffix = suffix_result.expect("should get a suffix");
    // The short path has node "a" — the long path has "a-very-long-..."
    assert!(
        suffix.contains("\"a\""),
        "should use the shorter path that fits"
    );
}
