//! AC4 task_complete pre-check — dirty-target normalization (Task 4).
//! Before gating task to Done (Lock 2), verify 0 resolvable targets remain.

/// What the whole-namespace AC4 precheck found, returned to the caller as
/// the consumer-readable surface for declared targets (J-10). Raw spellings
/// stay in this return value for internal diagnostics; logs carry counts
/// only, never the target strings themselves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrecheckSummary {
    pub declared_targets: Vec<String>,
    pub raw_declared_targets: Vec<String>,
    /// How many active source pointers the stable snapshot pinned. Zero means
    /// generation pinning was inapplicable for this namespace (an explicit
    /// "checked, no active sources"), not that the check was skipped: a store
    /// that cannot answer the snapshot fails the precheck with an error.
    pub pinned_sources: usize,
    /// Digest of the pinned `(source_key, generation, version)` rows, not just
    /// their count: a same-count source change must still be visible to the
    /// early-vs-commit census warning. Deterministic within one process
    /// (`DefaultHasher`), which is the only scope that comparison needs.
    pub pinned_fingerprint: u64,
}

/// Full AC4 pass over one namespace before completion: normalize declared
/// targets in place, then re-classify and enforce the gate (orphaned targets
/// warn and pass; resolvable declared targets block).
///
/// This pass writes. `task_complete` runs it at commit time, under the claim
/// lock, after authorization was revalidated; the early precheck uses
/// [`precheck_namespace_without_writes`] instead, so a completion that
/// authorization will refuse cannot rewrite stored declarations.
///
/// Scope note (P3-5): this pass is namespace-wide and runs before the
/// completion batch exists. The commit-time recheck in
/// `task_complete` (`src/task/mod.rs`) is deliberately narrower - only the
/// batch's own targets - and additionally retirement/existence-checks them
/// under CAS guards in the committing batch. The two passes are
/// complementary legs of one gate, not two definitions of it.
pub async fn normalize_and_precheck_namespace(
    store: &dyn crate::traits::VectorStore,
    namespace: &str,
) -> Result<PrecheckSummary, String> {
    crate::events::subscribers::post_ingest_normalize::normalize_namespace_targets(
        store, namespace,
    )
    .await
    .inspect_err(|e| {
        tracing::warn!("precheck normalize_namespace_targets failed for '{namespace}': {e}");
    })?;
    precheck_namespace_without_writes(store, namespace).await
}

/// Read-only leg of the AC4 precheck: classify the namespace exactly as a
/// normalization pass would leave it, but write nothing.
///
/// Declared targets are normalized on the bracketed in-memory snapshot (the
/// same rewrite `post_ingest_normalize::normalize_namespace_targets` persists)
/// before classification, so a resolvable target passes or blocks identically
/// to the mutating pass. No row is written, which keeps the precheck outside
/// the claim lock from changing the store before the authoritative holder
/// check (#891 P2 / S-3).
pub async fn precheck_namespace_without_writes(
    store: &dyn crate::traits::VectorStore,
    namespace: &str,
) -> Result<PrecheckSummary, String> {
    // The AC4 gate must not guess: classifying without the live generation set
    // would let a superseded declaration rebind onto another source's row, so a
    // failed read blocks instead of falling back (#632). Bracket list() with a
    // row-pinned active-generation snapshot (source_key, active_generation,
    // publication_version) before and after; the publication version detects an
    // A→B→A flip that restores the same active generation number.
    let bracketed = crate::diagnostic::bracket::bracket_generation_rows(
        store,
        namespace,
        crate::diagnostic::bracket::DEFAULT_MAX_ATTEMPTS,
        crate::diagnostic::bracket::RowReadRetry::FailFast,
        "",
        || async move {
            store
                .list(namespace, None, None)
                .await
                .map_err(|e| e.to_string())
        },
    )
    .await
    .map_err(|failure| match failure {
        crate::diagnostic::bracket::BracketFailure::Unstable { max_attempts, .. } => format!(
            "generation set unstable for namespace '{namespace}': \
             active_generation_snapshot changed across list() after {max_attempts} attempts"
        ),
        crate::diagnostic::bracket::BracketFailure::Snapshot { error, .. }
        | crate::diagnostic::bracket::BracketFailure::RowRead { error, .. } => error,
    })?;
    let mut memories = bracketed.rows;
    let pinned_sources = bracketed.pinned.len();
    let pinned_fingerprint = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bracketed.pinned.hash(&mut hasher);
        hasher.finish()
    };

    // Apply the rewrite in memory: identical skips and KnownIds view to the
    // persisted pass, so classification sees what normalization would store.
    let ids: Vec<String> = memories.iter().map(|m| m.id.clone()).collect();
    let known = crate::store::ladybug::KnownIds::new(ids.iter().map(String::as_str));
    for mem in &mut memories {
        if !crate::events::subscribers::post_ingest_normalize::is_normalizable_declaration_row(mem)
        {
            continue;
        }
        crate::events::subscribers::post_ingest_normalize::normalize_payload_metadata(
            &known,
            namespace,
            &mut mem.payload.metadata,
        );
    }

    let summary = crate::diagnostic::classify::classify_normalizable_namespace_targets(
        namespace,
        &memories,
        &bracketed.active_generations,
    );
    match crate::diagnostic::classify::classify_unmatched(
        summary.materialized,
        summary.declared,
        summary.orphaned,
    ) {
        Ok(Some(warning)) => tracing::warn!("{warning}"),
        Ok(None) => {}
        Err(e) => tracing::warn!("task_complete_precheck classify_unmatched blocked: {e}"),
    }
    // J-10: surface raw declared targets to the caller via the returned
    // summary (what was stored, not only resolved ids). Logs carry the
    // count only - raw target strings stay out of log output.
    if !summary.raw_declared_targets.is_empty() {
        tracing::debug!(
            "ac4 precheck raw declared targets: {} unique",
            summary.raw_declared_targets.len()
        );
    }
    task_complete_precheck(&summary.declared_targets)?;
    Ok(PrecheckSummary {
        declared_targets: summary.declared_targets,
        raw_declared_targets: summary.raw_declared_targets,
        pinned_sources,
        pinned_fingerprint,
    })
}

pub fn task_complete_precheck(dirty_target_ids: &[String]) -> Result<(), String> {
    if dirty_target_ids.is_empty() {
        Ok(()) // AC4 passes: doctor reports 0 resolvable targets
    } else {
        Err(format!(
            "AC4 blocked: {} resolvable targets dirty before task_complete (must normalize via ThalamicBus post-ingest subscriber)",
            dirty_target_ids.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn precheck_empty_ok() {
        assert!(task_complete_precheck(&[]).is_ok());
    }

    #[tokio::test]
    async fn precheck_passes_a_rule_with_a_plain_own_namespace_target() {
        let mock = crate::guard::testkit::MockStore::new();
        let store: &dyn crate::traits::VectorStore = &mock;
        let payload = |user_id: &str, metadata: serde_json::Value| crate::traits::MemoryPayload {
            content: "test row".into(),
            user_id: user_id.into(),
            memory_type: "rule".into(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        store
            .upsert(
                "ns",
                "ns::3::src/hello.rs",
                vec![0.0; 4],
                payload("auto-ingestor", serde_json::json!({})),
            )
            .await
            .unwrap();
        // Post-ingest normalize stores this plain form on purpose.
        store
            .upsert(
                "ns",
                "rule-1",
                vec![0.0; 4],
                payload(
                    "agent",
                    serde_json::json!({ "governs": ["ns::src/hello.rs"] }),
                ),
            )
            .await
            .unwrap();
        assert!(normalize_and_precheck_namespace(store, "ns").await.is_ok());
    }

    /// A rule naming a moved or deleted file keeps its target: normalization
    /// must not relink it to another file whose path ends the same way.
    #[tokio::test]
    async fn precheck_keeps_a_plain_target_whose_file_is_gone() {
        let mock = crate::guard::testkit::MockStore::new();
        let store: &dyn crate::traits::VectorStore = &mock;
        let payload = |user_id: &str, metadata: serde_json::Value| crate::traits::MemoryPayload {
            content: "test row".into(),
            user_id: user_id.into(),
            memory_type: "rule".into(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        store
            .upsert(
                "ns",
                "ns::3::src/x.rs",
                vec![0.0; 4],
                payload("auto-ingestor", serde_json::json!({})),
            )
            .await
            .unwrap();
        store
            .upsert(
                "ns",
                "rule-1",
                vec![0.0; 4],
                payload(
                    "agent",
                    serde_json::json!({ "governs": ["ns::missing/src/x.rs"] }),
                ),
            )
            .await
            .unwrap();
        // An orphaned target warns and passes.
        assert!(normalize_and_precheck_namespace(store, "ns").await.is_ok());
        let (_, rule) = store.get("ns", "rule-1").await.unwrap().unwrap();
        assert_eq!(
            rule.metadata["governs"],
            serde_json::json!(["ns::missing/src/x.rs"])
        );
    }

    /// #700: a generation-pointer flip between the before/after reads retries;
    /// when the set stabilizes, precheck succeeds with the stable set.
    #[tokio::test]
    async fn precheck_retries_when_generation_set_flips_then_stabilizes() {
        let mock = crate::guard::testkit::MockStore::new();
        mock.set_active_generations_seq(vec![
            std::collections::HashSet::from([1_u64]),
            std::collections::HashSet::from([2_u64]), // flip
            std::collections::HashSet::from([2_u64]),
            std::collections::HashSet::from([2_u64]), // stable
        ]);
        let store: &dyn crate::traits::VectorStore = &mock;
        assert!(normalize_and_precheck_namespace(store, "ns").await.is_ok());
    }

    /// #700: a never-stable generation set must fail closed with a bounded,
    /// distinct error (no infinite retry).
    #[tokio::test]
    async fn precheck_generation_set_unstable_returns_bounded_error() {
        let mock = crate::guard::testkit::MockStore::new();
        // Alternating sets: every before/after pair differs, forever.
        let mut seq = Vec::new();
        for _ in 0..20 {
            seq.push(std::collections::HashSet::from([1_u64]));
            seq.push(std::collections::HashSet::from([2_u64]));
        }
        mock.set_active_generations_seq(seq);
        let store: &dyn crate::traits::VectorStore = &mock;
        let err = normalize_and_precheck_namespace(store, "ns")
            .await
            .expect_err("unstable generation set must fail closed");
        assert!(
            err.contains("generation set unstable"),
            "expected distinct unstable-generation error, got: {err}"
        );
    }

    /// An explicit empty snapshot is an APPLICABLE answer ("checked, none"),
    /// not a silent skip: the precheck succeeds and reports zero pinned
    /// sources, so a caller can tell it apart from a store that could not
    /// answer at all.
    #[tokio::test]
    async fn precheck_reports_an_explicit_empty_snapshot_as_inapplicable() {
        let mock = crate::guard::testkit::MockStore::new();
        mock.set_active_generation_snapshot_seq(vec![Vec::new(), Vec::new()]);
        let store: &dyn crate::traits::VectorStore = &mock;
        let summary = normalize_and_precheck_namespace(store, "ns")
            .await
            .expect("an empty snapshot is an answer, not a failure");
        assert_eq!(
            summary.pinned_sources, 0,
            "the summary says the pinning was inapplicable instead of hiding it"
        );
        assert_eq!(
            mock.active_generation_snapshot_seq_remaining(),
            0,
            "both bracket reads really happened (the empty answer was not cached or skipped)"
        );
    }

    /// The empty answer is a census, not a vacuous pass over an empty world:
    /// rows exist, yet the store reports no active source pointers, and the
    /// precheck says "inapplicable" (0) instead of silently skipping.
    #[tokio::test]
    async fn precheck_labels_an_empty_snapshot_over_existing_rows_as_inapplicable() {
        let mock = crate::guard::testkit::MockStore::new();
        crate::traits::VectorStore::upsert(
            &mock,
            "ns",
            "ns::3::src/hello.rs",
            vec![0.0; 4],
            crate::traits::MemoryPayload {
                content: "ingested row".into(),
                user_id: "auto-ingestor".into(),
                memory_type: "code_ast".into(),
                agent_name: None,
                location: "src/hello.rs".into(),
                location_lines: String::new(),
                metadata: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        assert!(
            !crate::traits::VectorStore::list(&mock, "ns", None, None)
                .await
                .unwrap()
                .is_empty(),
            "the namespace really has rows, so the bracket is not empty on the row side"
        );
        mock.set_active_generation_snapshot_seq(vec![Vec::new(), Vec::new()]);
        let store: &dyn crate::traits::VectorStore = &mock;
        let summary = normalize_and_precheck_namespace(store, "ns")
            .await
            .expect("an explicit empty snapshot is inapplicable, not a skip");
        assert_eq!(
            summary.pinned_sources, 0,
            "the caller sees the census, not a hidden skip"
        );
    }

    /// The other side of the same distinction: a store that cannot report the
    /// snapshot blocks the precheck with its error. It must never degrade to
    /// an empty set, which would pass the bracket vacuously.
    #[tokio::test]
    async fn precheck_blocks_when_the_store_cannot_report_the_snapshot() {
        let mock = crate::guard::testkit::MockStore::new();
        mock.set_active_generation_snapshot_fails(true);
        let store: &dyn crate::traits::VectorStore = &mock;
        let error = normalize_and_precheck_namespace(store, "ns")
            .await
            .expect_err("an unanswerable snapshot must block, not pass vacuously");
        assert!(
            error.contains("active_generation_snapshot configured to fail"),
            "the error names the unavailable snapshot: {error}"
        );
    }

    /// #664 P2-4: an A→B→A flip that restores the same active generation
    /// number must NOT pass the bracket. The row-pinned snapshot includes
    /// publication_version, so the ABA is detected and precheck retries.
    #[tokio::test]
    async fn precheck_detects_aba_generation_flip_by_publication_version() {
        let mock = crate::guard::testkit::MockStore::new();
        // Same generation number (1) but publication_version changes (A->B->A).
        // Old set-only bracket would wrongly accept the first pair.
        mock.set_active_generation_snapshot_seq(vec![
            vec![("src".to_string(), 1_u64, 1_u64)], // before: A
            vec![("src".to_string(), 1_u64, 3_u64)], // after:  A' (ABA, version bumped)
            vec![("src".to_string(), 1_u64, 3_u64)], // retry before: stable
            vec![("src".to_string(), 1_u64, 3_u64)], // retry after:  stable
        ]);
        let store: &dyn crate::traits::VectorStore = &mock;
        assert!(
            normalize_and_precheck_namespace(store, "ns").await.is_ok(),
            "stable snapshot pair must pass after ABA is detected and retried"
        );
        // Discriminating: old set-only code would accept on the first pair and
        // leave 2 scripted snapshots unconsumed. Row-pinned snapshot must retry.
        assert_eq!(
            mock.active_generation_snapshot_seq_remaining(),
            0,
            "ABA pair must be rejected then retried (all 4 snapshots consumed)"
        );
    }

    /// The unscripted MockStore fallback must detect what its version claims:
    /// an A→B→A flip and a same-set source swap both leave the endpoint tuple
    /// looking identical, so only a publication-write stamp can expose them.
    #[tokio::test]
    async fn mock_snapshot_fallback_detects_endpoint_invisible_aba_and_source_swap() {
        use std::collections::HashSet;
        let mock = crate::guard::testkit::MockStore::new();
        let generations =
            |rows: &[(String, u64, u64)]| rows.iter().map(|row| row.1).collect::<Vec<_>>();

        mock.set_active_generations(HashSet::from([1]));
        let first = crate::traits::VectorStore::active_generation_snapshot(&mock, "ns")
            .await
            .unwrap();
        mock.set_active_generations(HashSet::from([2]));
        mock.set_active_generations(HashSet::from([1]));
        let after_aba = crate::traits::VectorStore::active_generation_snapshot(&mock, "ns")
            .await
            .unwrap();
        assert_eq!(
            generations(&first),
            generations(&after_aba),
            "the endpoints look identical, which is what makes the version necessary"
        );
        assert_ne!(
            first, after_aba,
            "an A→B→A flip must change the fallback's publication version"
        );

        let before_swap = crate::traits::VectorStore::active_generation_snapshot(&mock, "ns")
            .await
            .unwrap();
        mock.set_active_generations(HashSet::from([1]));
        let after_same_set = crate::traits::VectorStore::active_generation_snapshot(&mock, "ns")
            .await
            .unwrap();
        assert_ne!(
            before_swap, after_same_set,
            "a same-set publication write must still change the version"
        );

        // A real source swap: the same generation number moves from one
        // source to another. The source key is part of the identity, so the
        // fixture models the swap rather than re-calling a same-set setter.
        mock.set_active_sources(vec![("src/a.rs".to_string(), 1)]);
        let before_source_swap =
            crate::traits::VectorStore::active_generation_snapshot(&mock, "ns")
                .await
                .unwrap();
        mock.set_active_sources(vec![("src/b.rs".to_string(), 1)]);
        let after_source_swap = crate::traits::VectorStore::active_generation_snapshot(&mock, "ns")
            .await
            .unwrap();
        assert_eq!(
            generations(&before_source_swap),
            generations(&after_source_swap),
            "the source swap leaves the generation number unchanged"
        );
        assert_ne!(
            before_source_swap[0].0, after_source_swap[0].0,
            "the fixture swaps the source key, not just the setter call"
        );
        assert_ne!(
            before_source_swap, after_source_swap,
            "a source swap must still change the publication version"
        );
    }

    /// The census warning must see a source change that keeps the count: the
    /// pinned rows are fingerprinted, not only counted.
    #[tokio::test]
    async fn precheck_fingerprint_sees_a_same_count_source_change() {
        let mock = crate::guard::testkit::MockStore::new();
        let source_a = vec![("src/a.rs".to_string(), 1_u64, 1_u64)];
        let source_b = vec![("src/b.rs".to_string(), 1_u64, 1_u64)];

        mock.set_active_generation_snapshot_seq(vec![source_a.clone(), source_a]);
        let first = normalize_and_precheck_namespace(&mock, "ns").await.unwrap();
        mock.set_active_generation_snapshot_seq(vec![source_b.clone(), source_b]);
        let second = normalize_and_precheck_namespace(&mock, "ns").await.unwrap();

        assert_eq!(
            first.pinned_sources, second.pinned_sources,
            "both snapshots pin exactly one source"
        );
        assert_ne!(
            first.pinned_fingerprint, second.pinned_fingerprint,
            "a same-count source change must still change the fingerprint"
        );
    }

    /// F0561: the summary carries both the resolved target a normalization
    /// pass would write and the raw target as stored. The gate refuses while a
    /// declared target exists, so the blocking error is where the precheck can
    /// observe the classification; the Ok path always has both lists empty.
    #[tokio::test]
    async fn precheck_blocks_a_raw_target_that_resolves_to_a_materialized_id() {
        let mock = crate::guard::testkit::MockStore::new();
        for (id, user_id, memory_type, metadata) in [
            (
                "ns::3::src/x.rs",
                "auto-ingestor",
                "file",
                serde_json::json!({}),
            ),
            // Legacy exact_edge_targets without vault_source: normalization
            // preserves the target un-rewritten, while classify_target still
            // enforces AC4 so the resolvable raw target blocks completion.
            (
                "rule-1",
                "alice",
                "rule",
                serde_json::json!({ "governs": ["src/x.rs"], "exact_edge_targets": true }),
            ),
        ] {
            crate::traits::VectorStore::upsert(
                &mock,
                "ns",
                id,
                vec![0.0; 4],
                crate::traits::MemoryPayload {
                    content: String::new(),
                    user_id: user_id.into(),
                    memory_type: memory_type.into(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .unwrap();
        }
        let snapshot = vec![("src".to_string(), 3_u64, 1_u64)];
        mock.set_active_generation_snapshot_seq(vec![snapshot.clone(), snapshot]);
        let store: &dyn crate::traits::VectorStore = &mock;
        let error = normalize_and_precheck_namespace(store, "ns")
            .await
            .expect_err("a resolvable but not materialized target is fixable and blocks");
        assert!(
            error.contains("AC4 blocked: 1 resolvable targets dirty"),
            "the raw target classified as one declared target: {error}"
        );
    }

    /// The fingerprint census test above counts; this one pins the summary
    /// fields a caller consumes: with no declared targets both lists are
    /// empty, so a later change that starts leaking raw spellings into the
    /// Ok path is caught.
    #[tokio::test]
    async fn precheck_ok_summary_carries_no_declared_or_raw_targets() {
        let mock = crate::guard::testkit::MockStore::new();
        mock.set_active_generation_snapshot_seq(vec![Vec::new(), Vec::new()]);
        let store: &dyn crate::traits::VectorStore = &mock;
        let summary = normalize_and_precheck_namespace(store, "ns")
            .await
            .expect("an empty snapshot is an answer");
        assert!(summary.declared_targets.is_empty());
        assert!(summary.raw_declared_targets.is_empty());
    }

    #[tokio::test]
    async fn precheck_ignores_unnormalized_targets_on_auto_ingestor_and_qualified_rows() {
        let mock = crate::guard::testkit::MockStore::new();
        // Seed a distinct, properly normalized row that is neither
        // auto-ingested nor namespace-qualified.
        crate::traits::VectorStore::upsert(
            &mock,
            "ns",
            "ns::src/real.rs",
            vec![0.0; 4],
            crate::traits::MemoryPayload {
                content: String::new(),
                user_id: "alice".into(),
                memory_type: "file".into(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        for (id, user_id, metadata) in [
            // Auto-ingestor user_id: skipped by user_id arm only.
            (
                "ingested-bare-doc",
                "auto-ingestor",
                serde_json::json!({ "related_to": ["src/real.rs"] }),
            ),
            // Qualified id with auto-ingestor user_id: skipped by BOTH arms.
            (
                "ns::src/generated.rs",
                "auto-ingestor",
                serde_json::json!({ "related_to": ["src/real.rs"] }),
            ),
            // Qualified id with non-ingestor user_id: skipped by qualified id arm only.
            (
                "ns::src/main.rs",
                "alice",
                serde_json::json!({ "related_to": ["src/real.rs"] }),
            ),
        ] {
            crate::traits::VectorStore::upsert(
                &mock,
                "ns",
                id,
                vec![0.0; 4],
                crate::traits::MemoryPayload {
                    content: String::new(),
                    user_id: user_id.into(),
                    memory_type: "file".into(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .unwrap();
        }
        let store: &dyn crate::traits::VectorStore = &mock;
        normalize_and_precheck_namespace(store, "ns")
            .await
            .expect("ingested/qualified rows are skipped by normalization and must not block AC4");
        // Removing either skip arm would let normalization rewrite the
        // skipped rows' declared target to the materialized row id.
        for (id, user_id) in [
            ("ingested-bare-doc", "auto-ingestor"),
            ("ns::src/main.rs", "alice"),
        ] {
            let metadata = mock.metadata_of("ns", id).expect("seeded row");
            assert_eq!(
                metadata["related_to"][0],
                serde_json::json!("src/real.rs"),
                "row {id} ({user_id}) must not be rewritten by normalization"
            );
        }
    }
}
