use super::*;
use crate::store::ladybug::tests::common::{
    alias_target, publication_fixture, query_count, row_payload, stored_int, stored_metadata,
    stored_namespace, FaultGuard, DIMS,
};

/// A recovery that ADVANCES the pointer past an interrupted publication
/// bumps the row-pinned publication stamp. The crash is simulated as a
/// marker left in `reconciling` while the durable pointer still names the
/// old generation (the flip was lost): recovery finishes forward, and a
/// bracket pinned before it must not match afterwards.
#[tokio::test]
async fn recovery_advance_bumps_the_publication_version() {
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
    fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the reconciliation and the journal rollback fail");
    drop(_faults);
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "the failed publication left its flip behind"
    );
    // Simulate the crash that lost the durable flip: the marker still says
    // reconciling, but the old generation is the one active on disk.
    let pointer = fixture.pointer.clone();
    let first = fixture.first;
    fixture
            .store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{pointer}'}}) SET g.active_generation = {first}, g.previous_generation = 0"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    let version_before = fixture
        .pointer_value("publication_version")
        .await
        .expect("the pointer carries a stamp");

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
        "recovery advances the pointer to the interrupted generation"
    );
    let version_after = stored_int(
        &store,
        format!(
            "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.publication_version",
            fixture.pointer
        ),
        0,
    )
    .await
    .expect("the recovered pointer carries a stamp");
    assert!(
        version_after > version_before,
        "the recovery advance bumps the publication stamp: {version_before} -> {version_after}"
    );
}

/// The claim is scoped to the IngestGeneration pointer: a recovery that
/// only RECONCILES leftovers (the flip is already durable) moves the
/// legacy alias and quarantines bare rows, but not the snapshot pointer,
/// so the stamp stays put. Without this evidence the claim "every pointer
/// move bumps the stamp" could only be read as covering reconcile too.
#[tokio::test]
async fn recovery_reconcile_without_a_pointer_move_keeps_the_publication_version() {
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
    fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the reconciliation and the journal rollback fail");
    drop(_faults);
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "the flip is durable: recovery will reconcile, not advance"
    );
    let version_before = fixture
        .pointer_value("publication_version")
        .await
        .expect("the pointer carries a stamp");

    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery reconciles the interrupted publication");
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some(fixture.second_row.as_str()),
        "the reconcile leg really ran and repointed the legacy alias"
    );
    let version_after = stored_int(
        &store,
        format!(
            "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.publication_version",
            fixture.pointer
        ),
        0,
    )
    .await
    .expect("the reconciled pointer carries a stamp");
    assert_eq!(
        version_after, version_before,
        "no snapshot pointer move, no stamp bump: the claim is scoped to IngestGeneration"
    );
}

/// `#M1`: a selective bare-row rollback failure with a SUCCESSFUL alias
/// delete leaves a heterogeneous partial state — the bare row stays in
/// `__neurostrata_migration_quarantine_408_b76e9591` while the alias this
/// publication created is gone. Startup recovery must rebuild that alias
/// from the quarantined row's
/// `superseded_by_generation` record instead of fabricating nothing.
#[tokio::test]
async fn a_selective_bare_row_rollback_failure_still_recovers_the_alias_forward() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    // `src/b.rs` is a genuine legacy bare row created after the first
    // publication, so the second publication creates its alias from
    // scratch instead of repointing an existing one.
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/b.rs").await,
        None,
        "the fixture starts without an alias for the legacy bare row"
    );

    let faults = FaultGuard::arm(
        &fixture.store,
        &[
            fault_injection::Fault::PublicationReconcile,
            fault_injection::Fault::JournalBareRowRollback,
        ],
    );
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the bare-row restore fails");
    assert!(
        error.to_string().contains("publication rollback failed"),
        "the error aggregates both failures: {error}"
    );
    assert_eq!(
        stored_namespace(&fixture.store, "src/b.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE),
        "the bare row is still quarantined: its restore failed"
    );
    let archived = stored_metadata(&fixture.store, "src/b.rs")
        .await
        .expect("the quarantined row keeps its metadata");
    let archived: Value = serde_json::from_str(&archived).expect("quarantine metadata JSON");
    assert_eq!(
        archived
            .get("superseded_by_generation")
            .and_then(Value::as_u64),
        Some(fixture.second),
        "the quarantine record names the superseding generation"
    );
    assert_eq!(
        archived
            .get("quarantine")
            .and_then(|quarantine| quarantine.get("scoped_id"))
            .and_then(Value::as_str),
        Some(fixture.second_row.as_str()),
        "the quarantine record names the scoped row that superseded it"
    );
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/b.rs").await,
        None,
        "the new alias delete succeeded: the heterogeneous partial state exists"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.second as i64),
        "the failed rollback leaves the pointer on the failed generation"
    );
    assert_eq!(
        fixture.marker_phase().await.as_deref(),
        Some("reconciling"),
        "the reconciling marker survives for forward recovery"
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

    drop(faults);
    drop(fixture.store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store
        .init("alpha")
        .await
        .expect("recovery reconstructs the bridge from the quarantine record");
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some(fixture.second_row.as_str()),
        "forward recovery rebuilds the legacy alias"
    );
    let (_, payload) = store
        .get("alpha", "alpha::src/b.rs")
        .await
        .unwrap()
        .expect("the qualified identity resolves to the active generation");
    assert_eq!(
        payload.content, "second generation",
        "the alias reaches the active generation's content"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0,
        "recovery clears the publication marker"
    );
    assert_eq!(
        query_count(
            &store,
            format!(
                "MATCH (s:StagingGeneration) WHERE s.generation = {} RETURN count(s)",
                fixture.second
            )
        )
        .await,
        0,
        "recovery clears the staging row"
    );

    let identity = format!(
        "MATCH (m:Memory) WHERE m.id = 'src/b.rs' OR m.id = '{}' RETURN count(m)",
        escape_ladybug_string(&fixture.second_row)
    );
    let before = query_count(&store, identity.clone()).await;
    assert_eq!(
        before, 2,
        "only the quarantined bare row and the scoped row carry the identity"
    );
    store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("rewritten through the alias"),
        )
        .await
        .unwrap();
    let (_, payload) = store
        .get("alpha", "alpha::src/b.rs")
        .await
        .unwrap()
        .expect("the aliased row is still readable");
    assert_eq!(payload.content, "rewritten through the alias");
    assert_eq!(
        query_count(&store, identity).await,
        before,
        "a qualified write resolves onto the existing row, creating no duplicate"
    );
}

/// `#M1`: abort restores the pointer BEFORE deleting rows, so a pointer
/// restoration failure aborts the whole operation with the rows intact.
#[tokio::test]
async fn abort_restores_the_pointer_before_deleting_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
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
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    let setup_pointer = pointer.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{setup_pointer}'}}) SET g.active_generation = {second}, g.previous_generation = {first}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();

    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::AbortPointerRestore]);
    let error = store
        .abort_generation("alpha", source, second)
        .await
        .expect_err("the pointer cannot be restored");
    assert!(
        error.to_string().contains("injected pointer restore"),
        "unexpected error: {error}"
    );
    let prefix = crate::parser::ingest::generation_scoped_id("alpha", second, "");
    assert_eq!(
            query_count(
                &store,
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = 'alpha' AND m.id STARTS WITH '{}' RETURN count(m)",
                    escape_ladybug_string(&prefix)
                )
            )
            .await,
            1,
            "no row is deleted before the pointer restore succeeds"
        );
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(second as i64)
    );
    drop(_faults);
}

/// A successful abort that RESTORES the pointer to the previously active
/// generation is a pointer move, so it must bump the row-pinned publication
/// stamp. Paired with `recovery_reconcile_without_a_pointer_move_keeps_the_publication_version`,
/// this discriminates "every pointer move bumps" from "only publish bumps":
/// the reconcile leg moves no pointer and keeps the stamp, this one moves it.
#[tokio::test]
async fn abort_pointer_restore_bumps_the_publication_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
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
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    // Simulate the failed-publication flip: the pointer names the aborted
    // generation and remembers the one it replaced.
    let setup_pointer = pointer.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (g:IngestGeneration {{id: '{setup_pointer}'}}) SET g.active_generation = {second}, g.previous_generation = {first}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    let version_before = stored_int(
        &store,
        format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.publication_version"),
        0,
    )
    .await
    .expect("the pointer carries a stamp");

    store
        .abort_generation("alpha", source, second)
        .await
        .expect("the abort restores the pointer");

    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(first as i64),
        "the abort restored the previously active generation"
    );
    let version_after = stored_int(
        &store,
        format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.publication_version"),
        0,
    )
    .await
    .expect("the restored pointer carries a stamp");
    assert_eq!(
            version_after,
            version_before + 1,
            "a pointer-restoring abort is a pointer move and bumps the stamp exactly once: {version_before} -> {version_after}"
        );
}
