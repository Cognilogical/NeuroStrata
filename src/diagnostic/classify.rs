//! AC4 doctor classification: Materialized / Declared / Orphaned.
//! - Materialized: the declared target names a node the store holds exactly.
//! - Declared: the target does not name a node exactly, but `KnownIds::resolve`
//!   maps it to one (legacy suffix / qualified-id normalization). A resolvable
//!   declared target is *fixable* and therefore blocking for AC4.
//! - Orphaned: resolvable by nothing — warning only, non-blocking.
//!
//! Exact-row semantics are derived from verified vault/system provenance on the
//! source row (`vault_source == true` via `has_exact_edge_targets`), never from a
//! caller-supplied bool/flag. An exact (vault) row binds only the literal id or
//! its own-namespace-stripped alias; it never suffix/legacy-resolves.

use crate::store::ladybug::{edge_specs, has_exact_edge_targets, GenerationScope, KnownIds};
use crate::traits::{SearchResult, VectorStore};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetClass {
    Materialized,
    Declared(String),
    Orphaned,
}

/// Classify one declared target against the known id set, deriving exact-row
/// semantics from the source row's verified vault/system provenance metadata
/// (never from a caller-supplied flag).
pub fn classify_target(
    known: &KnownIds<'_>,
    namespace: &str,
    row_metadata: &serde_json::Value,
    target: &str,
) -> TargetClass {
    let exact_row = has_exact_edge_targets(row_metadata);
    if exact_row {
        // Exact (vault-provenance) row: bind only the literal id or its
        // own-namespace-stripped alias (`exact_target_match`), never a
        // generation node or suffix match. Anything else is orphaned (deferred
        // until its exact peer is imported), not a fixable declared target.
        return if crate::parser::ingest::exact_target_match(namespace, target, |candidate| {
            known.contains(candidate)
        })
        .is_some()
        {
            TargetClass::Materialized
        } else {
            TargetClass::Orphaned
        };
    }

    if known.contains(target) {
        return TargetClass::Materialized;
    }

    match known.resolve(target) {
        // Post-ingest normalization stores own-namespace targets as plain
        // `ns::path`. Such a target counts as stored only when it resolves to a
        // node of that same path (generation aside) and the row is not
        // exact-target; one reached through a different path still needs fixing.
        Some(resolved)
            if crate::parser::ingest::is_stored_plain_target(
                namespace, exact_row, target, &resolved,
            ) =>
        {
            TargetClass::Materialized
        }
        Some(resolved) => TargetClass::Declared(resolved),
        None => TargetClass::Orphaned,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetClassificationSummary {
    pub materialized: usize,
    pub declared: usize,
    pub orphaned: usize,
    /// Canonical resolved ids a normalization pass would write.
    pub declared_targets: Vec<String>,
    /// Raw declared target ids as stored on the edge (for CLI display).
    pub raw_declared_targets: Vec<String>,
    pub orphaned_targets: Vec<String>,
}

#[cfg(test)]
pub fn classify_namespace_targets(
    namespace: &str,
    memories: &[crate::traits::SearchResult],
    active_generations: &std::collections::HashSet<u64>,
) -> TargetClassificationSummary {
    classify_namespace_targets_with_filter(namespace, memories, active_generations, |_| true)
}

/// AC4 classification matching `post_ingest_normalize::normalize_namespace_targets`:
/// `KnownIds` is built from ALL rows in `memories`, while declared edges are
/// classified only on rows normalization is allowed to rewrite.
pub fn classify_normalizable_namespace_targets(
    namespace: &str,
    memories: &[crate::traits::SearchResult],
    active_generations: &std::collections::HashSet<u64>,
) -> TargetClassificationSummary {
    classify_namespace_targets_with_filter(
        namespace,
        memories,
        active_generations,
        crate::events::subscribers::post_ingest_normalize::is_normalizable_declaration_row,
    )
}

fn classify_namespace_targets_with_filter(
    namespace: &str,
    memories: &[crate::traits::SearchResult],
    active_generations: &std::collections::HashSet<u64>,
    include_source: impl Fn(&crate::traits::SearchResult) -> bool,
) -> TargetClassificationSummary {
    // F0160: classification deliberately pins the namespace's live generations
    // (`GenerationScope::NamespacePinned`) because it classifies targets across
    // every source in the namespace: a superseded generation's rows are history
    // and must not count as targets, and a declaration whose generation is
    // still active somewhere must not be rebound onto another source's newer
    // row (#632). Relink deliberately stays source-scoped
    // (`GenerationScope::SourceActive`); both build through `KnownIds::for_scope`.
    // A settled empty set is not "no pin": see `KnownIds::new` for why an empty
    // unpinned set keeps the legacy no-filter behavior, and
    // `KnownIds::pinned_settled` for the exact settled form used when the
    // snapshot proves there are no active generations.
    let known = KnownIds::for_scope(
        memories.iter().map(|m| m.id.as_str()),
        GenerationScope::NamespacePinned {
            active_generations,
            settled: true,
        },
    );
    let mut summary = TargetClassificationSummary::default();
    // Counts stay per-edge; the reported lists are sets in first-seen order,
    // so one target declared by many rows is named once, not once per row.
    let mut seen_declared: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_raw: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_orphaned: std::collections::HashSet<String> = std::collections::HashSet::new();

    for m in memories {
        if !include_source(m) {
            continue;
        }
        for edge in edge_specs(&m.payload.metadata) {
            match classify_target(&known, namespace, &m.payload.metadata, &edge.target_id) {
                TargetClass::Materialized => summary.materialized += 1,
                TargetClass::Declared(resolved_id) => {
                    summary.declared += 1;
                    if !resolved_id.is_empty() && resolved_id != edge.target_id {
                        tracing::debug!(
                            "edge '{}' -> '{}' resolved to declared target '{}'",
                            m.id,
                            edge.target_id,
                            resolved_id
                        );
                    }
                    // The summary reports the id a normalization pass would
                    // write — the resolved one when resolution produced it,
                    // the raw target otherwise — so downstream consumers
                    // (the AC4 precheck) name the canonical fixable id.
                    let reported = if resolved_id.is_empty() {
                        edge.target_id.clone()
                    } else {
                        resolved_id
                    };
                    if seen_declared.insert(reported.clone()) {
                        summary.declared_targets.push(reported);
                    }
                    // Keep the raw declared target for doctor/CLI reporting.
                    if seen_raw.insert(edge.target_id.clone()) {
                        summary.raw_declared_targets.push(edge.target_id.clone());
                    }
                }
                TargetClass::Orphaned => {
                    summary.orphaned += 1;
                    if seen_orphaned.insert(edge.target_id.clone()) {
                        summary.orphaned_targets.push(edge.target_id.clone());
                    }
                }
            }
        }
    }

    summary
}

/// The AC4 gate over one classification. A resolvable declared target can still
/// be fixed in place, so it blocks; an orphan cannot be fixed by normalization,
/// so it warns and passes.
pub fn classify_unmatched(
    materialized: usize,
    declared: usize,
    orphaned: usize,
) -> Result<Option<String>, String> {
    if declared > 0 {
        return Err(format!(
            "AC4 blocked: {} resolvable declared targets remain unmaterialized (materialized={}, orphaned={})",
            declared, materialized, orphaned
        ));
    }
    if orphaned > 0 {
        return Ok(Some(format!(
            "AC4 warning: {} orphaned targets (non-blocking; materialized={})",
            orphaned, materialized
        )));
    }
    Ok(None)
}

/// How many times a pinned read retries when an ingest publication flips the
/// active generation set between the row read and its bracket.
pub const PIN_READ_ATTEMPTS: usize = 3;

/// Read rows with the live generation set bracketed around them, through the
/// same shared bracket as the doctor and the AC4 precheck (one implementation,
/// pinning `(source_key, generation, publication_version)` so an A→B→A flip is
/// caught and flips back off instead of hot-looping).
///
/// The pin is `None` when the bracket never settled after its bounded attempts:
/// callers may still use the rows, but must not present them as pinned (doctor
/// skips the namespace, the daemon omits the field). A store-contract failure is
/// an error, as before. Never loops unbounded (F1).
pub async fn read_rows_with_optional_pin(
    store: &dyn VectorStore,
    namespace: &str,
) -> anyhow::Result<(Vec<SearchResult>, Option<std::collections::HashSet<u64>>)> {
    use crate::diagnostic::bracket::{bracket_generation_rows, BracketFailure, RowReadRetry};
    match bracket_generation_rows(
        store,
        namespace,
        PIN_READ_ATTEMPTS,
        RowReadRetry::Retry,
        "classify",
        || async {
            store
                .list(namespace, None, None)
                .await
                .map_err(|e| e.to_string())
        },
    )
    .await
    {
        Ok(bracketed) => Ok((bracketed.rows, Some(bracketed.active_generations))),
        Err(BracketFailure::Unstable { rows, .. }) => Ok((rows, None)),
        Err(BracketFailure::Snapshot { error, .. } | BracketFailure::RowRead { error, .. }) => {
            Err(anyhow::anyhow!(error))
        }
    }
}

/// Fail-closed variant: a namespace whose generation set cannot be pinned is
/// an error, so classification never runs against a transient view.
pub async fn read_pinned_snapshot(
    store: &dyn VectorStore,
    namespace: &str,
) -> anyhow::Result<(Vec<SearchResult>, std::collections::HashSet<u64>)> {
    let (rows, pin) = read_rows_with_optional_pin(store, namespace).await?;
    match pin {
        Some(active) => Ok((rows, active)),
        None => anyhow::bail!(
            "active generation set for '{namespace}' kept changing after {PIN_READ_ATTEMPTS} attempts; refusing to classify a transient view"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(generations: &[u64]) -> std::collections::HashSet<u64> {
        generations.iter().copied().collect()
    }

    #[test]
    fn unmatched_zero_targets_passes() {
        assert_eq!(classify_unmatched(5, 0, 0), Ok(None));
    }

    #[test]
    fn unmatched_orphans_warn_non_blocking() {
        let expected = Ok(Some(
            "AC4 warning: 2 orphaned targets (non-blocking; materialized=5)".to_string(),
        ));
        let got = classify_unmatched(5, 0, 2);
        assert_eq!(got, expected);
    }

    #[test]
    fn unmatched_resolvable_declared_blocks() {
        let got = classify_unmatched(5, 1, 0);
        assert!(got.is_err());
        let msg = got.unwrap_err();
        assert!(msg.starts_with("AC4 blocked:"), "got: {}", msg);
        assert!(msg.contains("resolvable declared targets"), "got: {}", msg);
    }

    fn row(id: &str, user_id: &str, metadata: serde_json::Value) -> crate::traits::SearchResult {
        crate::traits::SearchResult {
            id: id.to_string(),
            score: 0.0,
            payload: crate::traits::MemoryPayload {
                content: String::new(),
                user_id: user_id.to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata,
            },
            evidence: None,
        }
    }

    #[test]
    fn f0181_multi_generation_plain_target_is_not_orphaned() {
        // Two generation ids for same (namespace, path), pointer-less/ambiguous.
        let known = KnownIds::new(["MyProj::1::src/lib.rs", "MyProj::2::src/lib.rs"]);
        let class = classify_target(
            &known,
            "MyProj",
            &serde_json::json!({}),
            "MyProj::src/lib.rs",
        );
        assert!(
            matches!(class, TargetClass::Declared(_) | TargetClass::Materialized),
            "ambiguous multi-generation plain target must not be orphaned: {class:?}"
        );
    }

    #[test]
    fn classify_target_materialized_when_exact() {
        let known = KnownIds::new(["NeuroStrata::src/lib.rs"]);
        assert_eq!(
            classify_target(
                &known,
                "NeuroStrata",
                &serde_json::json!({}),
                "NeuroStrata::src/lib.rs"
            ),
            TargetClass::Materialized
        );
    }

    #[test]
    fn classify_target_declared_when_resolvable() {
        // Bare logical path resolves to the qualified id the store holds.
        let known = KnownIds::new(["NeuroStrata::src/lib.rs"]);
        match classify_target(&known, "NeuroStrata", &serde_json::json!({}), "src/lib.rs") {
            TargetClass::Declared(resolved) => assert_eq!(resolved, "NeuroStrata::src/lib.rs"),
            other => panic!("expected Declared, got {:?}", other),
        }
    }

    #[test]
    fn classify_target_orphaned_when_unresolvable() {
        let known = KnownIds::new(["NeuroStrata::src/lib.rs"]);
        assert_eq!(
            classify_target(
                &known,
                "NeuroStrata",
                &serde_json::json!({}),
                "docs/absent.md"
            ),
            TargetClass::Orphaned
        );
    }

    #[test]
    fn classify_target_exact_row_plain_target_is_orphaned() {
        let known = KnownIds::new(["ns::3::src/x.rs"]);
        // Exact-row semantics require verified vault provenance alongside the
        // marker: a vault row binds only the literal id or its stripped alias.
        assert_eq!(
            classify_target(
                &known,
                "ns",
                &serde_json::json!({ "exact_edge_targets": true, "vault_source": true }),
                "ns::src/x.rs"
            ),
            TargetClass::Orphaned
        );
        // The marker alone is not provenance: without `vault_source` the row is
        // not exact, so the plain target resolves to the generation node.
        assert_eq!(
            classify_target(
                &known,
                "ns",
                &serde_json::json!({ "exact_edge_targets": true }),
                "ns::src/x.rs"
            ),
            TargetClass::Materialized
        );
    }

    /// Counts stay per-edge while the reported lists dedupe: one target
    /// declared by two rows is counted twice but named once, which is the view
    /// the AC4 precheck consumes.
    #[test]
    fn classify_namespace_targets_dedupes_reported_targets_but_not_counts() {
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["src/x.rs"] }),
            ),
            row(
                "rule-2",
                "agent",
                serde_json::json!({ "governs": ["src/x.rs"] }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[3]));
        assert_eq!(s.declared, 2, "counts stay per edge");
        assert_eq!(
            s.declared_targets,
            ["ns::3::src/x.rs"],
            "the consumer sees the resolved target once"
        );
        assert_eq!(s.raw_declared_targets, ["src/x.rs"], "raw targets dedupe");
    }

    #[test]
    fn classify_namespace_targets_counts_classes() {
        let memories = [
            crate::traits::SearchResult {
                id: "NeuroStrata::src/lib.rs".to_string(),
                score: 0.0,
                payload: crate::traits::MemoryPayload {
                    content: String::new(),
                    user_id: "auto-ingestor".to_string(),
                    memory_type: "file".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: serde_json::json!({}),
                },
                evidence: None,
            },
            crate::traits::SearchResult {
                id: "NeuroStrata::src/main.rs".to_string(),
                score: 0.0,
                payload: crate::traits::MemoryPayload {
                    content: String::new(),
                    user_id: "auto-ingestor".to_string(),
                    memory_type: "file".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: serde_json::json!({
                        "related_to": ["src/lib.rs", "docs/absent.md", "NeuroStrata::src/lib.rs"]
                    }),
                },
                evidence: None,
            },
        ];
        let s = classify_namespace_targets("NeuroStrata", &memories, &active(&[]));
        assert_eq!(s.materialized, 1);
        assert_eq!(s.declared, 1);
        assert_eq!(
            s.declared_targets,
            vec!["NeuroStrata::src/lib.rs".to_string()]
        );
        assert_eq!(s.raw_declared_targets, vec!["src/lib.rs".to_string()]);
        assert_eq!(s.orphaned, 1);
        assert_eq!(s.orphaned_targets, vec!["docs/absent.md".to_string()]);
    }

    /// I-3: counts stay per-edge, but reported target lists name each
    /// unique target once, however many rows declare it.
    #[test]
    fn classify_summary_lists_dedupe_targets() {
        let memories = vec![
            row(
                "NeuroStrata::src/lib.rs",
                "auto-ingestor",
                serde_json::json!({}),
            ),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["src/lib.rs", "docs/absent.md"] }),
            ),
            row(
                "rule-2",
                "agent",
                serde_json::json!({ "governs": ["src/lib.rs", "docs/absent.md"] }),
            ),
        ];
        let s = classify_namespace_targets("NeuroStrata", &memories, &active(&[]));
        assert_eq!(s.declared, 2, "counts remain per-edge");
        assert_eq!(s.orphaned, 2, "counts remain per-edge");
        assert_eq!(
            s.declared_targets,
            vec!["NeuroStrata::src/lib.rs".to_string()]
        );
        assert_eq!(s.raw_declared_targets, vec!["src/lib.rs".to_string()]);
        assert_eq!(s.orphaned_targets, vec!["docs/absent.md".to_string()]);
    }

    #[test]
    fn classify_namespace_targets_accepts_a_plain_own_namespace_target() {
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["ns::src/x.rs"] }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[3]));
        assert_eq!(s.declared, 0, "{:?}", s.declared_targets);
        assert_eq!(s.materialized, 1);
    }

    #[test]
    fn classify_namespace_targets_counts_an_exact_rows_plain_target_as_orphaned() {
        // An exact-target row binds only the literal id or its stripped
        // alias, never the generation node, and normalization skips exact-target
        // rows, so a target that only matches a generation node is orphaned
        // rather than a fixable declared target that blocks AC4.
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "note-1",
                "agent",
                serde_json::json!({
                    "governs": ["ns::src/x.rs"],
                    "exact_edge_targets": true,
                    "vault_source": true,
                }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[3]));
        assert_eq!(s.materialized, 0);
        assert_eq!(s.declared, 0);
        assert_eq!(s.orphaned, 1);

        // Without verified vault provenance the marker does not make an exact
        // row: the plain target resolves to the generation node.
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "note-1",
                "agent",
                serde_json::json!({
                    "governs": ["ns::src/x.rs"],
                    "exact_edge_targets": true,
                }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[3]));
        assert_eq!(s.materialized, 1);
        assert_eq!(s.declared, 0);
        assert_eq!(s.orphaned, 0);
    }

    #[test]
    fn classify_namespace_targets_still_counts_a_bare_path_as_declared() {
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["src/x.rs"] }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[3]));
        assert_eq!(s.declared, 1);
        assert_eq!(s.declared_targets, vec!["ns::3::src/x.rs".to_string()]);
        assert_eq!(s.raw_declared_targets, vec!["src/x.rs".to_string()]);
    }

    #[test]
    fn classify_namespace_targets_still_counts_another_namespaces_plain_target() {
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["ns::src/x.rs"] }),
            ),
        ];
        let s = classify_namespace_targets("other", &memories, &active(&[3]));
        assert_eq!(s.declared, 1);
    }

    #[test]
    fn classify_namespace_targets_counts_a_plain_target_to_a_missing_path_as_orphaned() {
        // `src/x.rs` ends the declared path, but no node is stored as
        // `ns::missing/src/x.rs`: the target is gone, not fixable.
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["ns::missing/src/x.rs"] }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[3]));
        assert_eq!(s.materialized, 0);
        assert_eq!(s.declared, 0, "{:?}", s.declared_targets);
        assert_eq!(s.orphaned_targets, vec!["ns::missing/src/x.rs".to_string()]);
    }

    #[test]
    fn classify_namespace_targets_pins_a_still_active_generation() {
        // Gen 2 is still active for its source; the gen 3 row belongs to a
        // different source. The declaration names gen 2, so it is not
        // superseded and must not rebind onto the newer row.
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["ns::2::src/x.rs"] }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[2, 3]));
        assert_eq!(s.declared, 0, "{:?}", s.declared_targets);
        assert_eq!(s.orphaned_targets, vec!["ns::2::src/x.rs".to_string()]);
    }

    #[test]
    fn classify_namespace_targets_still_remaps_a_superseded_generation() {
        // Gen 2 is no longer active anywhere: the declaration is superseded
        // and #556 remaps it onto the published row.
        let memories = [
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["ns::2::src/x.rs"] }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[3]));
        assert_eq!(s.declared_targets, vec!["ns::3::src/x.rs".to_string()]);
        assert_eq!(s.orphaned, 0);
    }

    #[test]
    fn classify_namespace_targets_ignores_superseded_rows() {
        // Two generations hold the same logical path; only gen 3 is active, so
        // a plain declaration resolves to it instead of going ambiguous.
        let memories = [
            row("ns::2::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row("ns::3::src/x.rs", "auto-ingestor", serde_json::json!({})),
            row(
                "rule-1",
                "agent",
                serde_json::json!({ "governs": ["ns::src/x.rs"] }),
            ),
        ];
        let s = classify_namespace_targets("ns", &memories, &active(&[3]));
        // The plain target resolves unambiguously to the live gen-3 row and is
        // recognized as already-stored form, so it materializes -- with gen 2
        // still indexed the path would be ambiguous and orphan.
        assert_eq!(s.materialized, 1);
        assert_eq!(s.orphaned, 0);
        assert!(s.declared_targets.is_empty());
    }

    /// F1: a generation flip between the row read and its bracket retries the
    /// whole read; the settled set is the one returned.
    #[tokio::test]
    async fn pinned_read_retries_a_moved_generation_then_settles() {
        let mock = crate::guard::testkit::MockStore::new();
        mock.set_active_generations_sequence(vec![
            active(&[1]),
            active(&[2]),
            active(&[2]),
            active(&[2]),
        ]);
        let store: &dyn VectorStore = &mock;
        let (_, pin) = read_pinned_snapshot(store, "ns").await.unwrap();
        assert_eq!(pin, active(&[2]));
    }

    /// F1: an unsettled set is never guessed. The fail-closed read errors, and
    /// the optional-pin read still returns rows but no pin.
    #[tokio::test]
    async fn pinned_read_fails_closed_when_the_set_never_settles() {
        let mock = crate::guard::testkit::MockStore::new();
        mock.set_active_generations_sequence((1..=6).map(|g| active(&[g])).collect());
        let store: &dyn VectorStore = &mock;
        let err = read_pinned_snapshot(store, "ns")
            .await
            .expect_err("an unstable pin must fail closed");
        assert!(err.to_string().contains("kept changing after"), "{err}");

        let mock = crate::guard::testkit::MockStore::new();
        mock.set_active_generations_sequence((1..=6).map(|g| active(&[g])).collect());
        let store: &dyn VectorStore = &mock;
        let (_, pin) = read_rows_with_optional_pin(store, "ns").await.unwrap();
        assert_eq!(pin, None, "an unsettled pin is omitted, never guessed");
    }

    /// K7: the third attempt is the last one. A set that settles on the third
    /// read is pinned; a fourth attempt would read past the sequence. This
    /// discriminates PIN_READ_ATTEMPTS == 3 from any other value.
    #[tokio::test]
    async fn pinned_read_settles_on_the_third_attempt_but_no_later() {
        let mock = crate::guard::testkit::MockStore::new();
        mock.set_active_generations_sequence(vec![
            active(&[1]),
            active(&[2]),
            active(&[3]),
            active(&[4]),
            active(&[4]),
            active(&[4]),
        ]);
        let store: &dyn VectorStore = &mock;
        let (_, pin) = read_rows_with_optional_pin(store, "ns").await.unwrap();
        assert_eq!(pin, Some(active(&[4])), "the third attempt settles the pin");
    }

    /// F0311: a publication that restores the same generation number is still
    /// a moved pin. The shared bracket compares the full snapshot rows,
    /// publication version included, so a generation-only match must not
    /// accept the read.
    #[tokio::test]
    async fn pinned_read_rejects_a_same_generation_publication_flip() {
        let mock = crate::guard::testkit::MockStore::new();
        // Every before/after pair differs in the publication version only, for
        // every attempt: a generation-only comparison would call each pair
        // stable, and a shorter script would exhaust into the unscripted
        // fallback and settle by accident.
        mock.set_active_generation_snapshot_seq(
            (0..6)
                .map(|i| vec![("k".to_string(), 1, if i % 2 == 0 { 1 } else { 2 })])
                .collect(),
        );
        let store: &dyn VectorStore = &mock;
        let (_, pin) = read_rows_with_optional_pin(store, "ns").await.unwrap();
        assert_eq!(
            pin, None,
            "a version change is a moved pin, not a stable generation set"
        );
    }
}
