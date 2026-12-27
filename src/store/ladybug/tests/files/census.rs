use super::*;
use crate::store::ladybug::tests::common::{retired_test_payload, retired_test_store};
use serde_json::json;

/// Of two memories that govern the same file, the one linked to fewer
/// files ranks first, even when the broader one is newer and more read.
#[tokio::test]
async fn a_memory_linked_to_fewer_files_ranks_first_for_a_file() {
    let store = retired_test_store().await;
    for path in ["src/a.rs", "src/b.rs", "src/c.rs"] {
        let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
        file_payload.location = path.to_string();
        store
            .upsert(
                "probe",
                &format!("probe::{path}"),
                vec![0.0; 4],
                file_payload,
            )
            .await
            .unwrap();
    }
    store
        .upsert(
            "probe",
            "broad",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "governs": ["probe::src/a.rs", "probe::src/b.rs", "probe::src/c.rs"],
                    "access_count": 9,
                    "valid_from": 1_800_000_000,
                }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "narrow",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({ "governs": ["probe::src/a.rs"], "valid_from": 1_700_000_000 }),
            ),
        )
        .await
        .unwrap();

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, vec!["narrow", "broad"]);
}

/// Superseded-generation targets left behind after re-ingestion do not
/// inflate a rule's `linked_files` fan-out count.
#[tokio::test]
async fn superseded_generation_targets_do_not_inflate_linked_files() {
    let store = retired_test_store().await;
    for path in ["src/old1.rs", "src/old2.rs"] {
        let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
        file_payload.location = path.to_string();
        store
            .upsert(
                "probe",
                &format!("probe::1::{path}"),
                vec![0.0; 4],
                file_payload,
            )
            .await
            .unwrap();
    }
    store
        .publish_generation("probe", "source-a", 1)
        .await
        .unwrap();

    for path in ["src/a.rs", "src/b.rs", "src/c.rs"] {
        let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
        file_payload.location = path.to_string();
        store
            .upsert(
                "probe",
                &format!("probe::2::{path}"),
                vec![0.0; 4],
                file_payload,
            )
            .await
            .unwrap();
    }
    store
        .publish_generation("probe", "source-a", 2)
        .await
        .unwrap();

    store
        .upsert(
            "probe",
            "broad",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "governs": [
                        "probe::2::src/a.rs",
                        "probe::2::src/b.rs",
                        "probe::2::src/c.rs"
                    ],
                    "access_count": 9,
                    "valid_from": 1_800_000_000,
                }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "narrow",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "governs": [
                        "probe::2::src/a.rs",
                        "probe::1::src/old1.rs",
                        "probe::1::src/old2.rs"
                    ],
                    "valid_from": 1_700_000_000,
                }),
            ),
        )
        .await
        .unwrap();

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/a.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, vec!["narrow", "broad"]);
    assert_eq!(hits[0].linked_files, 1);
}

/// Cross-namespace file targets sharing the same repository-relative
/// `location` do not collapse into a single file in `set_linked_files`.
#[tokio::test]
async fn cross_namespace_targets_with_same_relative_path_do_not_collapse() {
    let store = retired_test_store().await;
    for ns in ["probe", "other_a", "other_b"] {
        let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
        file_payload.location = "src/lib.rs".to_string();
        store
            .upsert(ns, &format!("{ns}::src/lib.rs"), vec![0.0; 4], file_payload)
            .await
            .unwrap();
    }
    store
        .upsert(
            "probe",
            "cross_project",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "governs": [
                        "probe::src/lib.rs",
                        "other_a::src/lib.rs",
                        "other_b::src/lib.rs"
                    ],
                    "access_count": 9,
                    "valid_from": 1_800_000_000,
                }),
            ),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "single_project",
            vec![0.0; 4],
            retired_test_payload(
                "rule",
                "agent",
                json!({
                    "governs": ["probe::src/lib.rs"],
                    "valid_from": 1_700_000_000,
                }),
            ),
        )
        .await
        .unwrap();

    let hits = store
        .memories_for_file(crate::traits::MemoriesForFileRequest {
            namespace: "probe",
            source: None,
            path: "src/lib.rs",
            symbol: None,
            include_ancestors: true,
            memory_types: &["rule".to_string()],
            exclude_ids: &[],
            limit: 5,
        })
        .await
        .expect("graph read succeeds");
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, vec!["single_project", "cross_project"]);
    assert_eq!(hits[0].linked_files, 1);
    assert_eq!(hits[1].linked_files, 3);
}

/// The `linked_files` census batches the hit ids at `LINKED_FILES_ID_BATCH`,
/// so the seam between two batches must not lose a hit: every memory here
/// governs the same two files (`src/a.rs`, `src/b.rs`), and every count must
/// be exactly 2 -- once through the production entry point (two batches,
/// because the hit set is one batch plus a remainder) and once at width 3,
/// which splits the same hits into many batches. A hit dropped from the
/// census reads 0 instead of 2, which is what `take(1)` on the batch loop
/// trips here at `boundary-128`.
///
/// Double-counting is structurally impossible rather than test-proven: the
/// chunks are disjoint, each id accumulates into its own `HashSet`, and the
/// query is `RETURN DISTINCT`, so no seam mutant in this shape can produce
/// a 4. The test therefore witnesses the drop seam only; it does not prove
/// a doubling immunity that the structure already guarantees.
#[tokio::test]
async fn linked_files_census_stays_exact_across_the_id_batch_boundary() {
    let store = retired_test_store().await;
    let hit_count = LINKED_FILES_ID_BATCH + 3;
    for path in ["src/a.rs", "src/b.rs"] {
        let mut file_payload = retired_test_payload("file", "auto-ingestor", json!({}));
        file_payload.location = path.to_string();
        store
            .upsert(
                "probe",
                &format!("probe::{path}"),
                vec![0.0; 4],
                file_payload,
            )
            .await
            .unwrap();
    }
    for i in 0..hit_count {
        store
            .upsert(
                "probe",
                &format!("boundary-{i:03}"),
                vec![0.0; 4],
                retired_test_payload(
                    "rule",
                    "agent",
                    json!({
                        "governs": ["probe::src/a.rs", "probe::src/b.rs"],
                        "valid_from": 1_700_000_000,
                    }),
                ),
            )
            .await
            .unwrap();
    }
    let seeded: Vec<MemoryHit> = (0..hit_count)
        .map(|i| MemoryHit {
            id: format!("boundary-{i:03}"),
            memory_type: "rule".to_string(),
            content: String::new(),
            match_kind: GraphMatchKind::ExactFile,
            access_count: 0,
            explanation: String::new(),
            metadata: json!({}),
            conceptual_bridges: Vec::new(),
            linked_files: 0,
        })
        .collect();

    let mut hits = seeded.clone();
    let production = store
        .with_conn(move |conn| {
            set_linked_files(conn, &mut hits)?;
            Ok(hits)
        })
        .await
        .expect("census succeeds");
    assert_eq!(production.len(), hit_count);
    for hit in &production {
        assert_eq!(hit.linked_files, 2, "production batch, id {}", hit.id);
    }

    let mut hits = seeded;
    let split = store
        .with_conn(move |conn| {
            set_linked_files_batched(conn, &mut hits, 3)?;
            Ok(hits)
        })
        .await
        .expect("census succeeds");
    assert_eq!(split.len(), hit_count);
    for hit in &split {
        assert_eq!(hit.linked_files, 2, "batched-by-3, id {}", hit.id);
    }
}
