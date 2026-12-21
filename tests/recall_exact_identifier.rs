//! R12: Recall completeness + exact-identifier lane verification.
//!
//! The crate ships a binary target only (`src/main.rs`), so an integration
//! test cannot import the module tree. The recall-closure state (the join
//! between a recall and its later promotion — the completeness half of R12)
//! lives in `src/recall_metrics.rs`, compiled here from its real path: the
//! behavior under test is the file the binary ships, not a transcription. The
//! shared lock-poisoning helper it acquires mutexes through is compiled from
//! its real path too.
//!
//! The exact-identifier/raw-distance SQL lane itself drives the real
//! LadybugDB store, so it is exercised by store-level unit tests; this target
//! additionally pins the *shipped source* of that lane against semantic
//! drift (exact `=` matching, deterministic distance ordering, the R16
//! decimal-array defense) rather than merely checking that files exist.

#![allow(dead_code)]

#[path = "../src/recall_metrics.rs"]
mod recall_metrics;
#[path = "../src/util.rs"]
mod util;
// The upgraded-search filter module is also deliberately `crate::`-free, so
// the exact-identifier behavior below is exercised against the real shipped
// code compiled from its source path — not a transcription.
#[path = "../src/search.rs"]
mod search;

use search::{
    fact_shape_matches, is_stale_for_filter, path_prefix_matches, type_allowed, SearchFilters,
};
use std::path::{Path, PathBuf};

use recall_metrics::{
    acquire_test_lock, domain_filter_snapshot, recall_snapshot, record_domain_query,
    record_promotion, record_recall,
};

/// The recall→promotion join: a promotion of an id that a previous recall in
/// the same namespace returned counts, exactly once; a promotion of an id
/// that was never recalled does not.
#[test]
fn promotion_joins_a_previous_recall() {
    let _guard = acquire_test_lock();
    let ns = "r12-join-ns";
    record_recall(ns, &["11111111-1111-1111-1111-111111111111".to_string()]);

    assert!(
        record_promotion(ns, "11111111-1111-1111-1111-111111111111"),
        "promotion of a recently recalled id must join the recall"
    );
    assert!(
        !record_promotion(ns, "11111111-1111-1111-1111-111111111111"),
        "the same id cannot join the recall twice: remember-in-recall removes it"
    );
    assert!(
        !record_promotion(ns, "22222222-2222-2222-2222-222222222222"),
        "an id that was never recalled must not join"
    );
    assert!(
        !record_promotion("r12-other-ns", "33333333-3333-3333-3333-333333333333"),
        "the join is per-namespace"
    );
}

/// An empty recall response (the lane returned zero candidates) feeds nothing
/// into the join state.
#[test]
fn empty_recall_response_records_nothing_joinable() {
    record_recall("r12-empty-ns", &[]);
    assert!(
        !record_promotion("r12-empty-ns", "44444444-4444-4444-4444-444444444444"),
        "empty recall must not poison the join state"
    );
}

/// Counters move with recorded events: `recall_promotions` only advances on a
/// successful join, and the domain-filter counters distinguish a narrowed
/// query from a fallback — the two open questions R12 measures.
#[test]
fn counters_reflect_recorded_events() {
    let _guard = acquire_test_lock();
    let before = recall_snapshot();
    let before_promoted = before["recall_promotions"].as_u64().unwrap_or(0);

    record_recall(
        "r12-counters-ns",
        &["55555555-5555-5555-5555-555555555555".to_string()],
    );
    assert!(record_promotion(
        "r12-counters-ns",
        "55555555-5555-5555-5555-555555555555"
    ));

    let after = recall_snapshot();
    assert_eq!(
        after["recall_promotions"].as_u64().unwrap_or(0),
        before_promoted + 1,
        "one successful join increments recall_promotions by exactly one"
    );

    let dom_before = domain_filter_snapshot();
    record_domain_query(true, false, true);
    let dom_after = domain_filter_snapshot();
    assert_eq!(
        dom_after["domain_queries_total"].as_u64().unwrap_or(0),
        dom_before["domain_queries_total"].as_u64().unwrap_or(0) + 1,
    );
    assert_eq!(
        dom_after["domain_narrowed_hits"].as_u64().unwrap_or(0),
        dom_before["domain_narrowed_hits"].as_u64().unwrap_or(0) + 1,
    );
    assert_eq!(
        dom_after["domain_fallback_vector"].as_u64().unwrap_or(0),
        dom_before["domain_fallback_vector"].as_u64().unwrap_or(0),
        "a narrowed query must not count as a fallback"
    );
}

/// Reads the active Ladybug module tree: root `ladybug.rs` plus every regular
/// `.rs` file beneath sibling `ladybug/` recursively. Symlinks are not followed.
fn read_module_tree(root_file: &Path) -> Result<Vec<(String, String)>, String> {
    let root_meta = std::fs::symlink_metadata(root_file).map_err(|e| {
        format!(
            "module root {} is missing or unreadable: {e}",
            root_file.display()
        )
    })?;
    if root_meta.file_type().is_symlink() {
        return Err(format!(
            "module root is a symlink and will not be followed: {}",
            root_file.display()
        ));
    }
    if !root_meta.is_file() {
        return Err(format!(
            "module root is not a regular file: {}",
            root_file.display()
        ));
    }
    let parent = root_file.parent().unwrap_or_else(|| Path::new("."));
    let root_name = root_file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("module root has no UTF-8 name: {}", root_file.display()))?
        .to_string();
    let root_text = std::fs::read_to_string(root_file)
        .map_err(|e| format!("module root {} is unreadable: {e}", root_file.display()))?;
    let mut out = vec![(root_name, root_text)];
    let module_dir = root_file.with_extension("");
    if let Ok(dir_meta) = std::fs::symlink_metadata(&module_dir) {
        if !dir_meta.file_type().is_symlink() && dir_meta.is_dir() {
            walk_module_dir(&module_dir, parent, &mut out)?;
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn walk_module_dir(
    dir: &Path,
    base_parent: &Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("module directory {} is unreadable: {e}", dir.display()))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("module entry {} is unreadable: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_module_dir(&path, base_parent, out)?;
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let rel = path
                .strip_prefix(base_parent)
                .map_err(|e| format!("module path {} escapes its tree: {e}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("module file {} is unreadable: {e}", path.display()))?;
            out.push((rel, text));
        }
    }
    Ok(())
}

fn combined_module_source(modules: &[(String, String)]) -> String {
    modules
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn write_temp_tree(label: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ns-ladybug-recall-guard-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    for (rel, text) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, text).expect("write fixture module");
    }
    root
}

fn check_raw_distance_semantic_contract(ladybug: &str, traits: &str) -> Result<(), String> {
    // Exact-identifier lane: equality matching, not substring matching.
    if !ladybug.contains("AND m.content = '{}'") {
        return Err("exact-content dedup must match content by equality".to_string());
    }
    if ladybug.contains("m.content LIKE") {
        return Err("the dedup lane must never degrade to LIKE matching".to_string());
    }

    // Raw-distance lane: ordered by the raw distance itself, ties broken by
    // the deterministic id ordering, never by a boosted score.
    if !ladybug.contains("ORDER BY dist ASC, m.id ASC") {
        return Err(
            "raw distance candidates must be ordered by raw distance ASC with deterministic id tie-break"
                .to_string(),
        );
    }
    if !ladybug.contains("array_distance(m.embedding, ") {
        return Err(
            "raw distance must be measured by the engine's array_distance, not recomputed"
                .to_string(),
        );
    }

    // R16: a vector written into SQL is always decimal (0 → "0.0"), so the
    // ARRAY_DISTANCE binder never sees a pure-integer array.
    if !(ladybug.contains("\".0\"") || ladybug.contains("\"0.0\"")) {
        return Err("R16 decimalization of integer vector components must ship".to_string());
    }

    // The trait surface the lane implements.
    for name in [
        "nearest_by_raw_distance",
        "find_active_exact_content",
        "RawDistanceQuery",
        "RawDistanceCandidate",
        "ExactContentCandidate",
    ] {
        if !traits.contains(name) {
            return Err(format!("traits.rs must declare the contract name: {name}"));
        }
    }
    Ok(())
}

/// The shipped source of the exact-identifier/raw-distance lane carries its
/// semantic contract: exact `=` content matching (not a LIKE/prefix match),
/// raw-distance ASC ordering with a deterministic tie-break on id, and the R16
/// integer-array decimalization that keeps the ARRAY_DISTANCE binder valid.
#[test]
fn raw_distance_lane_source_carries_the_semantic_contract() {
    let root_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/ladybug.rs");
    let modules = read_module_tree(&root_file).expect("Ladybug module tree readable");
    let ladybug = combined_module_source(&modules);
    let traits = std::fs::read_to_string("src/traits.rs").expect("traits.rs readable");
    check_raw_distance_semantic_contract(&ladybug, &traits)
        .unwrap_or_else(|error| panic!("{error}"));
}

fn valid_lane_source() -> &'static str {
    "const EXACT: &str = \"AND m.content = '{}'\";\n\
     const ORDER: &str = \"ORDER BY dist ASC, m.id ASC\";\n\
     const DIST: &str = \"array_distance(m.embedding, {})\";\n\
     const DECIMAL: &str = \"0.0\";\n"
}

fn valid_traits_source() -> &'static str {
    "fn nearest_by_raw_distance();\nfn find_active_exact_content();\n\
     pub struct RawDistanceQuery;\npub struct RawDistanceCandidate;\n\
     pub struct ExactContentCandidate;\n"
}

#[test]
fn mutated_raw_distance_contracts_are_rejected() {
    let traits = valid_traits_source();
    check_raw_distance_semantic_contract(valid_lane_source(), traits)
        .expect("control fixture must pass");
    let cases: [(&str, &str, &str); 5] = [
        (
            "AND m.content = '{}'",
            "AND m.content LIKE '{}'",
            "exact-content dedup must match content by equality",
        ),
        (
            "ORDER BY dist ASC, m.id ASC",
            "ORDER BY dist ASC, m.id ASC\n// m.content LIKE",
            "must never degrade to LIKE",
        ),
        (
            "ORDER BY dist ASC, m.id ASC",
            "ORDER BY score DESC, m.id ASC",
            "ordered by raw distance ASC",
        ),
        (
            "array_distance(m.embedding, {}",
            "dot_product(m.embedding, {}",
            "array_distance",
        ),
        (
            "const DECIMAL: &str = \"0.0\";",
            "const DECIMAL: &str = \"0\";",
            "R16 decimalization",
        ),
    ];
    for (old, replace_with, expected_error) in cases {
        let mutated = valid_lane_source().replace(old, replace_with);
        assert_ne!(
            mutated,
            valid_lane_source(),
            "mutation fixture must change source: {expected_error}"
        );
        let error = check_raw_distance_semantic_contract(&mutated, traits)
            .expect_err("mutated contract must fail");
        assert!(
            error.contains(expected_error),
            "error should name {expected_error:?}, got: {error}"
        );
    }
    for missing in [
        "nearest_by_raw_distance",
        "find_active_exact_content",
        "RawDistanceQuery",
        "RawDistanceCandidate",
        "ExactContentCandidate",
    ] {
        let mutated_traits = valid_traits_source().replace(missing, "removed_name");
        let error = check_raw_distance_semantic_contract(valid_lane_source(), &mutated_traits)
            .expect_err("missing trait contract name must fail");
        assert!(
            error.contains(missing),
            "error should name the missing trait name {missing}: {error}"
        );
    }
}

#[test]
fn relocated_lane_in_child_module_satisfies_contract() {
    let tree = write_temp_tree(
        "relocated-lane",
        &[
            ("ladybug.rs", "pub struct LadybugStore;\n"),
            (
                "ladybug/vector_store.rs",
                "fn lane() {\n    let a = \"AND m.content = '{}'\";\n    let b = \"ORDER BY dist ASC, m.id ASC\";\n    let c = \"array_distance(m.embedding, {})\";\n    let d = \"0.0\";\n}\n",
            ),
        ],
    );
    let modules = read_module_tree(&tree.join("ladybug.rs")).expect("fixture module tree readable");
    assert!(
        modules
            .iter()
            .any(|(path, _)| path == "ladybug/vector_store.rs"),
        "reader must include child module files"
    );
    let combined = combined_module_source(&modules);
    check_raw_distance_semantic_contract(&combined, valid_traits_source())
        .expect("contract tokens found in child module must pass");
    let _ = std::fs::remove_dir_all(&tree);
}

// ── 3. exact-identifier / exact-match behavioral lane ───────────────────────

/// The exact-matching predicate behavior, exercised on the real shipped
/// `src/search.rs` compiled from its source path above: identifiers match by
/// exact equality (never by substring or case-folding), the path prefix is a
/// real boundary-prefix match, a fact's shape is keyed by the exact
/// `decision` object presence, and staleness excludes exact "changed" source
/// currency only when semantic verification is not "verified".
#[test]
fn exact_match_predicates_match_exactly_and_nothing_else() {
    // Exact type identity: a declared list matches those types and only
    // those; a case variant is a different identifier and must not pass.
    let filters = SearchFilters {
        memory_types: vec!["fact".to_string()],
        fact_shape: None,
        path_prefix: None,
        path_prefix_forms: Vec::new(),
        exclude_stale: false,
        include_code_ast: false,
    };
    assert!(type_allowed("fact", &filters));
    assert!(!type_allowed("Fact", &filters), "match is case-exact");
    assert!(
        !type_allowed("factor", &filters),
        "match is not a substring"
    );
    assert!(!type_allowed("code_ast", &filters));

    // code_ast stays opt-in.
    let with_ast = SearchFilters {
        memory_types: vec![],
        fact_shape: None,
        path_prefix: None,
        path_prefix_forms: Vec::new(),
        exclude_stale: false,
        include_code_ast: true,
    };
    assert!(type_allowed("fact", &with_ast));
    assert!(type_allowed("code_ast", &with_ast));

    // Path prefix: a real segment-boundary-anchored starts_with, empty
    // prefix means "no filter", not "match nothing".
    assert!(path_prefix_matches("src/store/ladybug.rs", Some("src/")));
    assert!(
        !path_prefix_matches("src/store/ladybug.rs", Some("sources/")),
        "a wrong prefix must not match"
    );
    assert!(path_prefix_matches("anything", Some("")));
    assert!(path_prefix_matches("anything", None));

    // Fact shape: exact-shaped keys, checked on the decision object itself.
    assert!(fact_shape_matches(
        &serde_json::json!({"decision": {"component": "c"}}),
        "decision"
    ));
    assert!(
        !fact_shape_matches(&serde_json::json!({"Decision": {}}), "decision"),
        "key is exact"
    );
    assert!(
        !fact_shape_matches(&serde_json::json!({"decision": null}), "decision"),
        "a null key is absent"
    );
    assert!(fact_shape_matches(
        &serde_json::json!({"topology": {}}),
        "topology"
    ));
    assert!(fact_shape_matches(&serde_json::json!({}), "any"));

    // Staleness: exclude exactly "changed"-unless-verified, nothing else.
    let changed_unverified =
        serde_json::json!({"source_currency": "changed", "verification": {"status": "unverified"}});
    let changed_verified =
        serde_json::json!({"source_currency": "changed", "verification": {"status": "verified"}});
    let untouched = serde_json::json!({"source_currency": "unchanged"});
    assert!(is_stale_for_filter(&changed_unverified));
    assert!(!is_stale_for_filter(&changed_verified));
    assert!(!is_stale_for_filter(&untouched));
    assert!(!is_stale_for_filter(&serde_json::json!({})));
}
