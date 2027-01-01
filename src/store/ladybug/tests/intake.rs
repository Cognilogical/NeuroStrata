use crate::store::ladybug::tests::common::retired_test_store;

/// Candidates created in the same second tie on created_at, so the id
/// orders them: the listing is in id order, and adjacent pages neither
/// skip nor repeat a candidate.
#[tokio::test]
async fn intake_candidates_with_one_created_at_are_listed_by_id_across_pages() {
    use crate::traits::IntakeStore;
    let store = retired_test_store().await;
    store
            .with_conn(|conn| {
                for id in ["cand-3", "cand-1", "cand-5", "cand-4", "cand-2"] {
                    conn.query(&format!(
                        "CREATE (:IntakeCandidate {{id: '{id}', namespace: 'probe', receipt_id: 'r', title: '{id}', review_state: 'pending', disposition: 'pending', cas_version: 1, created_at: '2026-12-02T00:00:00Z', updated_at: '2026-12-02T00:00:00Z'}})"
                    ))?;
                }
                Ok(())
            })
            .await
            .unwrap();
    let page = |offset: usize, limit: usize| {
        store.list_candidates(crate::task::intake::ListCandidatesRequest {
            namespace: "probe".to_string(),
            review_state: None,
            disposition: None,
            limit: Some(limit),
            offset: Some(offset),
        })
    };
    let ids = |r: crate::task::intake::IntakeListResponse<crate::task::intake::IntakeCandidate>| {
        r.items.into_iter().map(|c| c.id).collect::<Vec<_>>()
    };
    let all = ids(page(0, 10).await.unwrap());
    assert_eq!(all, ["cand-1", "cand-2", "cand-3", "cand-4", "cand-5"]);
    let mut paged = ids(page(0, 2).await.unwrap());
    paged.extend(ids(page(2, 2).await.unwrap()));
    paged.extend(ids(page(4, 2).await.unwrap()));
    assert_eq!(paged, all, "pages skip or repeat no candidate");
}

/// R8: `linked` runs the same task-existence check as `created`, so a
/// candidate cannot be linked to a missing (or cross-namespace) task.
#[tokio::test]
async fn resolve_candidate_rejects_linked_missing_task() {
    let store = retired_test_store().await;
    let err = crate::traits::IntakeStore::resolve_candidate(
        &store,
        crate::task::intake::ResolveCandidateRequest {
            namespace: "probe".to_string(),
            candidate_id: "cand-linked-no-task".to_string(),
            disposition: crate::task::intake::Disposition::Linked,
            task_id: Some("task-does-not-exist".to_string()),
            cas_version: 0,
        },
    )
    .await
    .expect_err("linked to a non-existent task must fail");
    assert!(
        err.contains("does not refer to an existing task"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn list_receipts_errors_on_corrupt_detected_intents_json() {
    use crate::traits::IntakeStore;

    let err = super::super::intake::parse_detected_intents("{not-json", "receipt-123").unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("corrupt detected_intents JSON for intake receipt 'receipt-123'"),
        "unexpected parse error: {msg}"
    );

    let store = retired_test_store().await;
    store
        .with_conn(|conn| {
            conn.query(
                "CREATE (:IntakeReceipt {id: 'r-corrupt', namespace: 'probe', source_kind: 'manual', source_revision: '', source_digest: 'd', detected_intents: '{not-json', raw_text: 'x', created_at: '2026-12-02T00:00:00Z'})",
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let err = store
        .list_receipts(crate::task::intake::ListReceiptsRequest {
            namespace: "probe".to_string(),
            limit: Some(10),
            offset: Some(0),
        })
        .await
        .expect_err("corrupt detected_intents JSON must fail list_receipts");
    assert!(
        err.contains("corrupt detected_intents JSON"),
        "unexpected list_receipts error: {err}"
    );
}
