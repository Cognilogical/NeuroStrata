use super::*;
use crate::store::ladybug::tests::common::{
    SCAN_FORM_A, SCAN_FORM_B, create_form_scan_edge, create_form_scan_row, retired_test_store,
    seed_form_scan_fixture, superseded_chain_store,
};
use crate::store::ladybug::tests::files::support::{
    observable_form_retrieval, per_form_retrieval_baseline, seed_form_cap_rows,
};
use serde_json::json;

#[tokio::test]
async fn memories_for_file_forms_runs_one_physical_scan_set() {
    let store = retired_test_store().await;
    seed_form_scan_fixture(&store).await;
    let types = ["rule".to_string(), "fact".to_string()];
    let forms = [SCAN_FORM_A.to_string(), SCAN_FORM_B.to_string()];
    let duplicates = [SCAN_FORM_A.to_string(), "./src\\l'ib.rs/".to_string()];
    for (forms, ancestors, expected_ids, baseline_counts, batched_counts) in [
        (
            forms.as_slice(),
            true,
            &[
                "exact-a",
                "exact-b",
                "directory-a",
                "directory-b",
                "fallback-a",
                "fallback-b",
            ][..],
            (2, 2, 2),
            (1, 1, 1),
        ),
        (
            forms.as_slice(),
            false,
            &["exact-a", "exact-b", "fallback-a", "fallback-b"][..],
            (2, 0, 2),
            (1, 0, 1),
        ),
        (&[][..], true, &[][..], (0, 0, 0), (0, 0, 0)),
        (
            duplicates.as_slice(),
            true,
            &["exact-a", "directory-a", "fallback-a"][..],
            (1, 1, 1),
            (1, 1, 1),
        ),
    ] {
        per_form_retrieval_baseline(&store, None, forms, None, ancestors, &types, &[], 20)
            .await
            .unwrap();
        assert_eq!(store.form_scans.take(), baseline_counts);
        let result = store
            .memories_for_file_forms("probe", None, forms, None, ancestors, &types, &[], 20)
            .await
            .unwrap();
        let ids: Vec<_> = result.hits.iter().map(|hit| hit.id.as_str()).collect();
        assert_eq!(ids, expected_ids);
        assert_eq!(store.form_scans.take(), batched_counts);
    }
}

#[tokio::test]
async fn memories_for_file_forms_matches_per_form_hits_and_filters() {
    let store = retired_test_store().await;
    seed_form_scan_fixture(&store).await;
    store
        .with_conn(|conn| {
            for (id, kind, location, metadata) in [
                (
                    "probe::src/l'ib.rs#function:entry@1",
                    "symbol",
                    SCAN_FORM_A,
                    json!({}),
                ),
                (
                    "probe::2::/tmp/ns-scan/src/l'ib.rs",
                    "file",
                    SCAN_FORM_B,
                    json!({}),
                ),
                (
                    "probe::2::fallback-scoped",
                    "fact",
                    "",
                    json!({"governs": [SCAN_FORM_B]}),
                ),
                ("exact-scoped", "rule", "", json!({})),
                ("symbol-rule", "rule", "", json!({})),
                ("bridge-via", "file", "aux.rs", json!({})),
                (
                    "bridge-target",
                    "procedure",
                    "",
                    json!({"domain": ["runtime"]}),
                ),
                (
                    "fallback-either",
                    "fact",
                    "",
                    json!({"governs": ["./src", SCAN_FORM_A, SCAN_FORM_B]}),
                ),
            ] {
                create_form_scan_row(conn, id, kind, location, metadata)?;
            }
            for (from, to, edge) in [
                (
                    "exact-scoped",
                    "probe::2::/tmp/ns-scan/src/l'ib.rs",
                    "GOVERNS",
                ),
                ("exact-b", "probe::2::/tmp/ns-scan/src/l'ib.rs", "GOVERNS"),
                (
                    "symbol-rule",
                    "probe::src/l'ib.rs#function:entry@1",
                    "GOVERNS",
                ),
                (
                    "probe::src/l'ib.rs",
                    "probe::src/l'ib.rs#function:entry@1",
                    "CONTAINS",
                ),
                ("exact-a", "bridge-via", "RELATES_TO"),
                ("fallback-a", "bridge-via", "RELATES_TO"),
                ("bridge-via", "bridge-target", "RELATES_TO"),
            ] {
                create_form_scan_edge(conn, from, to, edge)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    store
        .publish_generation("probe", "source-a", 1)
        .await
        .unwrap();
    store
        .publish_generation("probe", "source-b", 2)
        .await
        .unwrap();

    let forward = [SCAN_FORM_A.to_string(), SCAN_FORM_B.to_string()];
    let reverse = [SCAN_FORM_B.to_string(), SCAN_FORM_A.to_string()];
    let rules = ["rule".to_string()];
    let facts = ["fact".to_string()];
    let excluded = ["exact-a".to_string()];
    for (forms, source, types, exclude, explanation) in [
        (
            &forward,
            None,
            &[][..],
            &[][..],
            Some("declares governs src".to_string()),
        ),
        (
            &reverse,
            None,
            &[][..],
            &[][..],
            Some(format!("declares governs {SCAN_FORM_B}")),
        ),
        (&forward, Some("source-a"), &rules[..], &excluded[..], None),
        (
            &forward,
            Some("source-a"),
            &facts[..],
            &[][..],
            Some("declares governs src".to_string()),
        ),
    ] {
        let baseline = per_form_retrieval_baseline(
            &store,
            source,
            forms,
            Some("entry"),
            true,
            types,
            exclude,
            20,
        )
        .await
        .unwrap();
        let find_hit = |id: &str| baseline.hits.iter().find(|hit| hit.id == id);
        assert_eq!(
            find_hit("fallback-either").map(|hit| &hit.explanation),
            explanation.as_ref()
        );
        if source.is_none() {
            assert_eq!(
                find_hit("symbol-rule").unwrap().match_kind,
                GraphMatchKind::ExactSymbol
            );
            assert_eq!(find_hit("exact-a").unwrap().linked_files, 2);
            assert_eq!(find_hit("fallback-a").unwrap().linked_files, 1);
            assert!(
                find_hit("exact-a")
                    .unwrap()
                    .conceptual_bridges
                    .iter()
                    .any(|bridge| {
                        bridge.via_id == "bridge-via" && bridge.target_id == "bridge-target"
                    })
            );
            assert!(find_hit("exact-scoped").is_some());
            assert!(find_hit("probe::2::fallback-scoped").is_some());
        } else {
            assert!(baseline.hits.iter().all(|hit| hit.memory_type == types[0]));
            assert!(find_hit("exact-a").is_none());
            assert!(find_hit("exact-scoped").is_none());
            assert!(find_hit("probe::2::fallback-scoped").is_none());
        }
        let actual = store
            .memories_for_file_forms(
                "probe",
                source,
                forms,
                Some("entry"),
                true,
                types,
                exclude,
                20,
            )
            .await;
        assert_eq!(
            observable_form_retrieval(actual),
            observable_form_retrieval(Ok(baseline))
        );
    }
}

#[tokio::test]
async fn memories_for_file_forms_matches_per_form_retirement_boundary() {
    let store = retired_test_store().await;
    seed_form_scan_fixture(&store).await;
    let start = 1_800_000_000;
    let valid_to = start + 1;
    store
        .with_conn(move |conn| {
            for (id, path) in [
                ("retiring-first", SCAN_FORM_A),
                ("retiring-second", SCAN_FORM_B),
            ] {
                create_form_scan_row(
                    conn,
                    id,
                    "fact",
                    "",
                    json!({"governs": [path], "valid_to": valid_to}),
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

    // Both reads start at the same second. The second form's edge stage
    // ends at the retirement boundary, before its metadata evaluation.
    let reset_clock = || {
        *store.form_scans.clock.lock().unwrap() = Some(FormScanClock {
            now: start,
            advance_after_edges_for: SCAN_FORM_B,
        });
    };
    let forms = [SCAN_FORM_A.to_string(), SCAN_FORM_B.to_string()];
    let types = ["fact".to_string()];
    reset_clock();
    let baseline = per_form_retrieval_baseline(&store, None, &forms, None, false, &types, &[], 20)
        .await
        .unwrap();
    assert!(baseline.hits.iter().any(|hit| hit.id == "retiring-first"));
    assert!(!baseline.hits.iter().any(|hit| hit.id == "retiring-second"));
    assert_eq!(store.form_scans.take(), (2, 0, 2));

    reset_clock();
    let actual = store
        .memories_for_file_forms("probe", None, &forms, None, false, &types, &[], 20)
        .await;
    assert_eq!(store.form_scans.take(), (1, 0, 1));
    assert_eq!(
        observable_form_retrieval(actual),
        observable_form_retrieval(Ok(baseline))
    );
}

#[tokio::test]
async fn memories_for_file_forms_matches_per_form_candidate_caps() {
    let store = retired_test_store().await;
    let types = ["fact".to_string()];
    let forms = [SCAN_FORM_A.to_string(), SCAN_FORM_B.to_string()];
    seed_form_cap_rows(&store, SCAN_FORM_A, "cap-a-", 520).await;
    seed_form_cap_rows(&store, SCAN_FORM_B, "cap-b-", 520).await;

    for exceeds_per_form_cap in [false, true] {
        if exceeds_per_form_cap {
            seed_form_cap_rows(&store, SCAN_FORM_B, "cap-extra-", 505).await;
        }
        let a = store
            .raw_memories_for_single_form("probe", None, SCAN_FORM_A, None, false, &types, &[])
            .await
            .unwrap();
        let b = store
            .raw_memories_for_single_form("probe", None, SCAN_FORM_B, None, false, &types, &[])
            .await
            .unwrap();
        assert_eq!((a.0.len(), a.1), (520, false));
        assert_eq!(
            (b.0.len(), b.1),
            if exceeds_per_form_cap {
                (1_024, true)
            } else {
                (520, false)
            }
        );
        assert!(a.0.iter().all(|hit| hit.id.starts_with("cap-a-")));
        assert!(
            b.0.iter()
                .all(|hit| hit.id.starts_with("cap-b-") || hit.id.starts_with("cap-extra-"))
        );

        let baseline =
            per_form_retrieval_baseline(&store, None, &forms, None, false, &types, &[], 20)
                .await
                .unwrap();
        assert_eq!(baseline.candidate_truncated, exceeds_per_form_cap);
        assert_eq!(baseline.hits.len(), 20);
        let actual = store
            .memories_for_file_forms("probe", None, &forms, None, false, &types, &[], 20)
            .await;
        assert_eq!(
            observable_form_retrieval(actual),
            observable_form_retrieval(Ok(baseline))
        );
    }
}

#[tokio::test]
async fn memories_for_file_forms_matches_per_form_failures_and_empty_input() {
    let store = retired_test_store().await;
    seed_form_scan_fixture(&store).await;
    let forms = [SCAN_FORM_B.to_string(), SCAN_FORM_A.to_string()];
    for (
        forms,
        failed,
        first_error,
        fail_metadata,
        baseline_counts,
        batched_counts,
        expected_ids,
    ) in [
        (
            forms.as_slice(),
            &[SCAN_FORM_B][..],
            None,
            false,
            (1, 1, 1),
            (1, 1, 1),
            &["exact-a", "directory-a", "fallback-a"][..],
        ),
        (
            forms.as_slice(),
            &[SCAN_FORM_A, SCAN_FORM_B][..],
            Some(SCAN_FORM_B),
            false,
            (0, 0, 0),
            (0, 0, 0),
            &[][..],
        ),
        (
            &[][..],
            &[SCAN_FORM_A, SCAN_FORM_B][..],
            None,
            false,
            (0, 0, 0),
            (0, 0, 0),
            &[][..],
        ),
        // Discovery succeeded once as a batch before the shared metadata
        // failure. Both forms must replay individually after that error.
        (
            forms.as_slice(),
            &[][..],
            None,
            true,
            (2, 2, 2),
            (3, 3, 2),
            &[
                "exact-a",
                "exact-b",
                "directory-a",
                "directory-b",
                "fallback-a",
                "fallback-b",
            ][..],
        ),
    ] {
        *store.form_scans.exact_failures.lock().unwrap() =
            failed.iter().map(|path| path.to_string()).collect();
        store
            .form_scans
            .fail_shared_metadata
            .store(fail_metadata, std::sync::atomic::Ordering::Relaxed);
        let baseline =
            per_form_retrieval_baseline(&store, None, forms, None, true, &[], &[], 20).await;
        match first_error {
            Some(path) => assert_eq!(
                baseline.as_ref().unwrap_err().to_string(),
                format!("injected exact-file query failure for {path:?}")
            ),
            None => {
                let out = baseline.as_ref().unwrap();
                let ids: Vec<_> = out.hits.iter().map(|hit| hit.id.as_str()).collect();
                assert_eq!(ids, expected_ids);
                assert!(!out.candidate_truncated);
            }
        }
        assert_eq!(store.form_scans.take(), baseline_counts);
        let actual = store
            .memories_for_file_forms("probe", None, forms, None, true, &[], &[], 20)
            .await;
        assert_eq!(
            observable_form_retrieval(actual),
            observable_form_retrieval(baseline)
        );
        assert_eq!(store.form_scans.take(), batched_counts);
    }
}

#[tokio::test]
async fn file_recall_leaves_out_a_superseded_memory_without_valid_to() {
    let store = superseded_chain_store().await;
    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 10,
        })
        .await
        .expect("graph read succeeds");
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, vec!["rule-c"]);
}
