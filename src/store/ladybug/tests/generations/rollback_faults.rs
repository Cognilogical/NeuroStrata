use super::*;
use crate::store::ladybug::tests::common::{
    alias_target, publication_fixture, query_count, row_payload, seed_legacy_row, stored_int,
    stored_metadata, stored_namespace, FaultGuard, DIMS,
};

/// #1: a publication whose reconciliation fails after the pointer flip
/// restores the previous generation, its rows, and the bare row it
/// quarantined.
#[tokio::test]
async fn a_failed_publication_restores_the_previous_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();

    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    // `src/c.rs` gets a legacy alias from the first publication, so the
    // failed second publication has an existing alias to restore.
    let first_c = crate::parser::ingest::generation_scoped_id("alpha", first, "src/c.rs");
    seed_legacy_row(&store, "src/c.rs", "alpha").await;
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    store
        .upsert(
            "alpha",
            &first_c,
            vec![0.0; DIMS],
            row_payload("first generation c"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    assert_eq!(
        alias_target(&store, "alpha::src/c.rs").await.as_deref(),
        Some(first_c.as_str())
    );

    // A legacy bare row the next publication will archive and alias.
    seed_legacy_row(&store, "src/b.rs", "alpha").await;
    let bare_metadata = stored_metadata(&store, "src/b.rs")
        .await
        .expect("the bare row keeps its enrichment metadata");
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    let second_c = crate::parser::ingest::generation_scoped_id("alpha", second, "src/c.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    store
        .upsert(
            "alpha",
            &second_c,
            vec![0.0; DIMS],
            row_payload("second generation c"),
        )
        .await
        .unwrap();

    // Break the final reconciliation statement so the publication fails
    // after the pointer flip and after the bare row was quarantined.
    store
        .with_conn(|conn| {
            conn.query("DROP TABLE StagingGeneration")?;
            Ok(())
        })
        .await
        .unwrap();

    let error = store
        .publish_generation("alpha", source, second)
        .await
        .expect_err("reconciliation cannot finish without its staging table");
    assert!(
        !error.to_string().is_empty(),
        "the original error is returned: {error}"
    );

    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(first as i64),
        "the failed publication rolls the pointer back"
    );
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.previous_generation"),
            0
        )
        .await,
        Some(0),
        "the rollback restores the pre-flip previous generation"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await,
        None,
        "an alias created by the failed publication is removed"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/c.rs").await.as_deref(),
        Some(first_c.as_str()),
        "an alias the failed publication repointed is restored"
    );
    assert_eq!(
        stored_namespace(&store, "src/b.rs").await.as_deref(),
        Some("alpha"),
        "the quarantined bare row is restored to its namespace"
    );
    assert_eq!(
        stored_metadata(&store, "src/b.rs").await,
        Some(bare_metadata),
        "the quarantined bare row keeps its metadata"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0,
        "the publication marker is cleared"
    );

    // The previous generation is still the readable one after a reopen.
    drop(store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(first as i64)
    );
    let (_, payload) = store
        .get("alpha", &first_row)
        .await
        .expect("previous generation lookup")
        .expect("the previous generation stays readable");
    assert_eq!(payload.content, "first generation");
    assert_eq!(
        alias_target(&store, "alpha::src/c.rs").await.as_deref(),
        Some(first_c.as_str()),
        "the repair survives the reopen"
    );

    // Abort after a flip restores the recorded previous generation rather
    // than hardcoding zero.
    let version_before_abort = stored_int(
        &store,
        format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.publication_version"),
        0,
    )
    .await
    .expect("the pointer carries a stamp");
    let abort_pointer = pointer.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{abort_pointer}'}}) SET g.active_generation = 3, g.previous_generation = {first}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    store.abort_generation("alpha", source, 3).await.unwrap();
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(first as i64),
        "abort restores COALESCE(previous_generation, 0)"
    );
    let version_after_abort = stored_int(
        &store,
        format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.publication_version"),
        0,
    )
    .await
    .expect("the restored pointer carries a stamp");
    assert_eq!(
            version_after_abort,
            version_before_abort + 1,
            "the abort restore bumps the publication stamp exactly once, so a bracket pinned before it cannot match an A→B→A flip back to the same generation number"
        );
}

/// `#M1`: a marker-clear failure AFTER the atomic rollback commit leaves the
/// pointer and aliases on the previous generation and a `rolled_back`
/// marker; the reopen only cleans that marker up and never reconciles or
/// advances the failed generation (Iceman F1).
#[tokio::test]
async fn a_marker_clear_failure_after_a_rolled_back_publication_recovers_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let version_before = fixture
        .pointer_value("publication_version")
        .await
        .expect("the published pointer carries a stamp");
    let _faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::MarkerClearAfterRollback,
        ],
    );
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the marker cannot be cleared");
    assert!(
        error.to_string().contains("marker could not be cleared"),
        "unexpected error: {error}"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.first as i64),
        "the atomic rollback commit restores the previous generation"
    );
    assert_eq!(fixture.pointer_value("previous_generation").await, Some(0));
    let version_after = fixture
        .pointer_value("publication_version")
        .await
        .expect("the restored pointer carries a stamp");
    assert!(
        version_after > version_before,
        "the rollback restore bumps the publication stamp: {version_before} -> {version_after}"
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("rolled_back"),
        "the durable rollback phase survives the failed clear"
    );
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/b.rs").await,
        None,
        "an alias created by the failed publication is removed"
    );
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/c.rs")
            .await
            .as_deref(),
        Some(fixture.first_c.as_str()),
        "the previous generation's alias is restored"
    );
    assert_eq!(
        stored_namespace(&fixture.store, "src/b.rs")
            .await
            .as_deref(),
        Some("alpha"),
        "the quarantined bare row is restored"
    );
    assert_eq!(
        stored_metadata(&fixture.store, "src/b.rs").await,
        fixture.bare_metadata
    );

    drop(_faults);
    let second = fixture.second;
    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("a rolled_back marker only cleans up");
    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                fixture.pointer
            ),
            0
        )
        .await,
        Some(fixture.first as i64),
        "recovery never advances to the rolled-back generation"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await,
        None,
        "the rolled-back generation is never reconciled"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0,
        "the rolled_back marker is cleared on reopen"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (s:StagingGeneration) WHERE s.generation = {second} RETURN count(s)")
        )
        .await,
        0,
        "the rolled-back generation's staging row is discarded"
    );
}

/// `#M1`: when the atomic rollback commit fails, the pointer stays on the
/// failed generation and the `reconciling` marker survives so `abort` must
/// refuse and startup recovery completes the publication forward.
#[tokio::test]
async fn an_atomic_rollback_commit_failure_leaves_recovery_to_finish_forward() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let _faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::AtomicRollbackCommit,
        ],
    );
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the rollback commit cannot be persisted");
    assert!(
        error.to_string().contains("rolled_back phase"),
        "the error carries both failures: {error}"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "a failed rollback commit leaves the pointer on the failed generation"
    );
    assert_eq!(
        fixture.pointer_value("previous_generation").await,
        Some(fixture.first as i64)
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the reconciling marker is retained for recovery"
    );

    let abort = fixture
        .store
        .abort_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("a publication marker refuses the abort");
    assert!(
        abort.to_string().contains("publication marker"),
        "unexpected abort error: {abort}"
    );
    assert_eq!(
        fixture.generation_row_count(fixture.second).await,
        2,
        "the refused abort deletes no generation rows"
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the refused abort leaves the marker untouched"
    );

    drop(_faults);
    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery finishes the publication");
    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                fixture.pointer
            ),
            0
        )
        .await,
        Some(fixture.second as i64),
        "forward recovery activates the interrupted generation"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some(fixture.second_row.as_str()),
        "forward recovery repoints the legacy identity"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0
    );
}

/// `#M1`: a journal rollback failure never restores the pointer and never
/// clears the marker; `abort` refuses and recovery repairs forward.
#[tokio::test]
async fn a_journal_rollback_failure_leaves_recovery_to_finish_forward() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let _faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::JournalRollback,
        ],
    );
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the journal cannot be rolled back");
    assert!(
        error.to_string().contains("publication rollback failed"),
        "the error carries both failures: {error}"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "an incomplete journal rollback never restores the pointer"
    );
    assert_eq!(
        fixture.pointer_value("previous_generation").await,
        Some(fixture.first as i64)
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the reconciling marker is retained for recovery"
    );
    let abort = fixture
        .store
        .abort_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("a publication marker refuses the abort");
    assert!(
        abort.to_string().contains("publication marker"),
        "unexpected abort error: {abort}"
    );
    assert_eq!(
        fixture.generation_row_count(fixture.second).await,
        2,
        "the refused abort deletes no generation rows"
    );

    drop(_faults);
    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery finishes the publication");
    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                fixture.pointer
            ),
            0
        )
        .await,
        Some(fixture.second as i64)
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some(fixture.second_row.as_str())
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0
    );
}
