use super::*;
use crate::store::ladybug::tests::common::{
    DIMS, FaultGuard, alias_target, count_memory, insert_row, memory_ddl, open,
    publication_fixture, row_payload, seed, stored_metadata, stored_namespace,
};
use crate::store::ladybug::tests::migration::support::{alias_migration_state, table_exists};

/// `#M2`: a real snapshot-query error propagates through the production
/// `?` before a PRE-EXISTING alias is repointed. The fault corrupts the
/// query only when an alias already exists, so the failure lands on the
/// alias this test asserts about — and an `.ok()` regression would read
/// the error as "no alias" and delete it instead.
#[tokio::test]
async fn an_alias_snapshot_read_failure_never_repoints_the_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let fixture = publication_fixture(&db).await;
    let _faults = FaultGuard::arm(&fixture.store, &[fault_injection::Fault::AliasSnapshotRead]);
    let error = fixture
        .store
        .publish_generation("alpha", "source-a", fixture.second)
        .await
        .expect_err("the alias snapshot query fails");
    let message = error.to_string();
    assert!(
        message.contains("could not read the previous legacy alias"),
        "unexpected error: {error}"
    );
    assert!(
        message.to_lowercase().contains("does not exist")
            || message.to_lowercase().contains("not found")
            || message.contains("NonExistentSnapshotTable408"),
        "the failure must be the engine's own query error: {error}"
    );
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/c.rs")
            .await
            .as_deref(),
        Some(fixture.first_c.as_str()),
        "the pre-existing alias is untouched"
    );
    assert_eq!(
        fixture.pointer_value("active_generation").await,
        Some(fixture.first as i64),
        "the failed publication rolls the pointer back"
    );
    assert_eq!(fixture.marker_count().await, 0);
    // The rollback still removes what the attempt created before the
    // failing snapshot read.
    assert_eq!(
        alias_target(&fixture.store, "alpha::src/b.rs").await,
        None,
        "an alias created earlier in the same attempt is deleted"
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
}

/// A publication on another database must not invalidate this store's
/// cached alias map: the publication epoch is keyed per database path, not
/// shared process-wide.
#[tokio::test]
async fn an_alias_epoch_bump_on_another_database_does_not_invalidate_this_cache() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store.load_legacy_aliases().await.expect("cache the alias");
    assert!(
        store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire)
    );

    let other_dir = tempfile::tempdir().unwrap();
    let other = open(&other_dir.path().join("other.lbug"));
    other.invalidate_legacy_aliases();

    // A reload would hit the injected failure; a cache hit resolves.
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::src/main.rs")
            .await
            .expect("the other database's publication leaves this cache valid")
            .as_deref(),
        Some("src/main.rs")
    );
}

/// A failed alias lookup is not a read miss: with a direct hit the read
/// still answers (and says the lookup failed), and without one the
/// original error chain survives to the caller.
#[tokio::test]
async fn a_failed_alias_lookup_keeps_its_error_and_only_forgives_a_direct_hit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("alias-read.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("the store opens");
    // Force the alias map to reload, and that reload to fail.
    store.invalidate_legacy_aliases();
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let (_, payload) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("a direct hit is not turned into an error")
        .expect("the direct row exists");
    assert_eq!(payload.content, "content-src/main.rs");

    // Nothing answers the read: the alias failure is the error, with its
    // cause still attached.
    store
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let error = store
        .get("alpha", "alpha::no/such.rs")
        .await
        .expect_err("a miss plus an alias failure is an error");
    let chain = format!("{error:#}");
    assert!(
        chain.contains("legacy alias lookup failed during read"),
        "{chain}"
    );
    assert!(
        chain.contains("legacy id alias load failed (injected transient failure)"),
        "the source error is preserved: {chain}"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_cached_alias_is_revalidated_after_another_handle_publishes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .load_legacy_aliases()
        .await
        .expect("cache the pre-publication alias");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
    // The engine forbids two `Database` handles in one process, so model
    // the other handle's publication by repointing the stored alias and
    // bumping the per-database epoch exactly as that handle would.
    store
        .with_conn(|conn| {
            conn.query(
                "MATCH (a:LegacyIdAlias {canonical_id: 'alpha::src/main.rs'}) \
                     SET a.id = 'alpha::9::src/main.rs'",
            )?;
            Ok(())
        })
        .await
        .expect("alias repointed");
    store
        .legacy_alias_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::src/main.rs")
            .await
            .expect("revalidated lookup")
            .as_deref(),
        Some("alpha::9::src/main.rs")
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn an_alias_load_racing_a_publication_is_not_installed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .legacy_alias_load_race
        .store(1, std::sync::atomic::Ordering::Relaxed);
    store
        .load_legacy_aliases()
        .await
        .expect("the read itself succeeds");
    assert!(
        !store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire),
        "a map that raced a publication stays unloaded"
    );
}

/// A load that races a publication on a handle which already cached an
/// alias map must discard that map and mark the cache unloaded. Leaving
/// `loaded == true` beside the pre-race map would serve the stale target on
/// the next lookup.
#[tokio::test]
async fn an_alias_load_racing_a_publication_clears_an_already_loaded_cache() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .load_legacy_aliases()
        .await
        .expect("cache the pre-publication alias");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );

    // The other handle's publication repoints the stored alias; this
    // handle's in-flight load reads the new map but loses the race to
    // install it.
    store
        .with_conn(|conn| {
            conn.query(
                "MATCH (a:LegacyIdAlias {canonical_id: 'alpha::src/main.rs'}) \
                     SET a.id = 'alpha::9::src/main.rs'",
            )?;
            Ok(())
        })
        .await
        .expect("alias repointed");
    store
        .legacy_alias_load_race
        .store(1, std::sync::atomic::Ordering::Relaxed);
    store
        .load_legacy_aliases()
        .await
        .expect("the read itself succeeds");
    assert!(
        !store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire),
        "a raced load must not leave the pre-race map marked current"
    );
    assert!(
        store
            .legacy_aliases
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty(),
        "the pre-race map is discarded"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("alpha::9::src/main.rs"),
        "the next lookup re-reads the repointed target"
    );
}

/// `#17`: a failure partway through alias recording leaves a real but
/// incomplete `LegacyIdAlias` table. The open reports it and stays
/// non-blocking, but the partial table must never be trusted: a qualified
/// write while it is still incomplete fails closed, and once the fault is
/// gone the same write records the missing alias and updates in place.
#[tokio::test]
async fn a_mid_alias_recording_failure_fails_closed_and_recovers_before_next_qualified_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    // Two bare rows in one tenant and zero NULL namespaces: the alias leg
    // is the only thing that can keep a qualified write from duplicating
    // the second row.
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", Some("alpha"), "{}"),
            &insert_row("src/b.rs", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    let guard = FaultGuard::arm(
        &store,
        &[fault_injection::Fault::AliasRecordingAfterFirstInsert],
    );
    store
        .init("alpha")
        .await
        .expect("a partial alias pass never blocks the open");
    let report = store.last_migration_report().expect("migration report");
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        table_exists(&store, "LegacyIdAlias").await,
        "the table exists but is incomplete"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/a.rs").await.as_deref(),
        Some("src/a.rs"),
        "the first alias landed before the injected failure"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await,
        None,
        "the second alias never landed"
    );

    // Still incomplete: a qualified write must fail closed rather than
    // create the duplicate the missing alias would hide.
    let error = store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("must not duplicate"),
        )
        .await
        .expect_err("an incomplete alias table must fail the write closed");
    assert!(
        format!("{error}").contains("alias recording failed"),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the refused write created no duplicate"
    );

    drop(guard);

    store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("recovered on write"),
        )
        .await
        .expect("the post-recovery write lands");
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the recovered write updates the bare row in place"
    );
    let (_, row) = store
        .get("alpha", "alpha::src/b.rs")
        .await
        .expect("lookup")
        .expect("the row exists");
    assert_eq!(row.content, "recovered on write");
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some("src/b.rs")
    );
    assert_eq!(
        alias_migration_state(&store).await.as_deref(),
        Some("complete"),
        "the reconciled pass records durable completion"
    );
}

/// `#17`: the `schema_ready` fast path retries a migration leg that failed
/// on the first open, so the partial alias table is reconciled before any
/// qualified write can read it.
#[tokio::test]
async fn schema_ready_fast_path_retries_after_alias_recording_failed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/a.rs", Some("alpha"), "{}"),
            &insert_row("src/b.rs", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::AliasRecordingAfterFirstInsert],
        );
        store
            .init("alpha")
            .await
            .expect("a partial alias pass never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("alias_recording_failed"),
            "unexpected report: {report:?}"
        );
        assert!(
            store
                .schema_ready
                .load(std::sync::atomic::Ordering::Acquire),
            "the failed leg does not block the schema"
        );
    }

    store.init("alpha").await.expect("the fast path retries");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(
        report.skipped_reason, None,
        "the retried open completes every leg"
    );
    assert_eq!(report.aliases_recorded, 1, "only the missing alias is new");
    assert_eq!(
        alias_target(&store, "alpha::src/b.rs").await.as_deref(),
        Some("src/b.rs")
    );

    store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("updated in place"),
        )
        .await
        .expect("the qualified write updates the reconciled row");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 2);
    let (_, row) = store
        .get("alpha", "alpha::src/b.rs")
        .await
        .expect("lookup")
        .expect("the row exists");
    assert_eq!(row.content, "updated in place");
}
