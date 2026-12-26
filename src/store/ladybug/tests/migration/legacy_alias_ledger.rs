use super::*;
use crate::store::ladybug::tests::common::{
    count_memory, insert_row, memory_ddl, open, query_count, row_payload, seed, FaultGuard, DIMS,
};
use crate::store::ladybug::tests::migration::support::{
    alias_migration_state, assert_interrupted_alias_ledger_init_leaves_nothing,
    assert_qualified_write_updates_bare_row, assert_single_owned_complete_ledger, table_exists,
};

/// `#8`/`#15`: an interrupted alias migration leaves `LegacyIdAlias` partial
/// and the ledger `in_progress`. A later unverified recovery open must refuse
/// to publish that partial map and must fail a qualified write closed instead
/// of duplicating the row the missing alias would hide.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn an_unverified_open_refuses_incomplete_alias_ledger() {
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
    }
    assert_eq!(
        alias_migration_state(&store).await.as_deref(),
        Some("in_progress"),
        "the interrupted pass left the ledger unfinished"
    );
    drop(store);

    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    let error = store
        .load_legacy_aliases()
        .await
        .expect_err("an unverified open must refuse a partial alias map");
    assert!(
        format!("{error}").contains("incomplete"),
        "unexpected error: {error:?}"
    );

    let error = store
        .upsert(
            "alpha",
            "alpha::src/b.rs",
            vec![0.0; DIMS],
            row_payload("must not duplicate"),
        )
        .await
        .expect_err("an incomplete alias ledger must fail the write closed");
    assert!(
        format!("{error}").contains("incomplete"),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the refused write created no duplicate"
    );
}

/// `#5`: a table named like the alias ledger but owned by someone else (or
/// written by an incompatible schema) must never be read as the ledger or
/// overwritten by the migration.
#[tokio::test]
async fn an_incompatible_alias_ledger_schema_is_refused_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyAliasMigrationState (id STRING, payload STRING, PRIMARY KEY (id))",
                "CREATE (:LegacyAliasMigrationState {id: '__legacy_alias_migration__', payload: 'user-data'})",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    let reason = report.skipped_reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        reason.contains("incompatible schema"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "LegacyIdAlias").await,
        "the refused leg never creates the alias table"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (s:LegacyAliasMigrationState {id: '__legacy_alias_migration__'}) WHERE s.payload = 'user-data' RETURN count(s)"
                    .to_string()
            )
            .await,
            1,
            "the user-owned ledger row is untouched"
        );
}

/// `#5`: an *exact-schema* user table is still not migration-owned. The
/// ledger only overwrites a table it can prove it wrote — exact columns plus
/// a single sentinel row carrying the migration owner token and a legal
/// state. A user sentinel with its own state/owner, or a legacy 2-column
/// sentinel, must be refused and left byte-for-byte untouched.
#[tokio::test]
async fn an_exact_schema_user_owned_alias_ledger_sentinel_is_refused_and_left_untouched() {
    // Subcase A: exactly the 3-column migration schema, but the sentinel
    // row belongs to a user service.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyAliasMigrationState (id STRING, state STRING, owner STRING, PRIMARY KEY (id))",
                "CREATE (:LegacyAliasMigrationState {id: '__legacy_alias_migration__', state: 'user-state', owner: 'user-service'})",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    let reason = report.skipped_reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "LegacyIdAlias").await,
        "the refused leg never creates the alias table"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (s:LegacyAliasMigrationState) WHERE s.state = 'user-state' AND s.owner = 'user-service' RETURN count(s)"
                    .to_string()
            )
            .await,
            1,
            "the user-owned sentinel keeps its own state and owner"
        );
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:LegacyAliasMigrationState) RETURN count(s)".to_string()
        )
        .await,
        1,
        "no migration row was merged into the user table"
    );

    // Subcase B: the pre-ownership 2-column ledger shape is also foreign
    // now — a user table cannot be adopted by schema coincidence.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyAliasMigrationState (id STRING, state STRING, PRIMARY KEY (id))",
                "CREATE (:LegacyAliasMigrationState {id: '__legacy_alias_migration__', state: 'user-state'})",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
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
        !table_exists(&store, "LegacyIdAlias").await,
        "the refused leg never creates the alias table"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:LegacyAliasMigrationState) WHERE s.state = 'user-state' RETURN count(s)"
                .to_string()
        )
        .await,
        1,
        "the 2-column user sentinel is untouched"
    );
}

/// `#16`: engine DDL is auto-commit, so initializing the alias ledger with a
/// bare `CREATE` could leave an empty, unowned table under the ledger name if
/// the open died before its sentinel row — and every later retry would then
/// refuse that table, blocking the alias leg forever. Initialization is
/// staged instead: create a scratch table, commit the sentinel row there, and
/// publish it with one atomic rename. An interrupt before the sentinel or
/// before the rename must leave no ledger at all, the retry must complete
/// with one owned sentinel, and the recovered alias must still let a
/// qualified write update the legacy bare row in place.
#[tokio::test]
async fn an_interrupted_alias_ledger_initialization_recovers_cleanly_on_retry() {
    // Subcase A: the failure lands after the scratch `CREATE NODE TABLE` and
    // before the sentinel row is inserted.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(&db, &memory_ddl("id"), &[legacy_row.as_str()]);

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(
            &store,
            &[fault_injection::Fault::AliasLedgerInitBeforeSentinel],
        );
        store
            .init("alpha")
            .await
            .expect("an interrupted ledger stage never blocks the open");
        assert_interrupted_alias_ledger_init_leaves_nothing(&store).await;
    }

    store.init("alpha").await.expect("the retry stages again");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(
        report.skipped_reason, None,
        "the retried open completes every leg"
    );
    assert!(
        report.aliases_recorded >= 1,
        "the retry records the missing alias: {report:?}"
    );
    assert_single_owned_complete_ledger(&store).await;
    assert_qualified_write_updates_bare_row(&store).await;

    // Subcase B: the failure lands after the sentinel row is committed to
    // the staging table and before the publish rename.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(&db, &memory_ddl("id"), &[legacy_row.as_str()]);

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::AliasLedgerPublishRename]);
        store
            .init("alpha")
            .await
            .expect("an unpublished ledger stage never blocks the open");
        assert_interrupted_alias_ledger_init_leaves_nothing(&store).await;
    }

    store.init("alpha").await.expect("the retry stages again");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(
        report.skipped_reason, None,
        "the retried open completes every leg"
    );
    assert!(
        report.aliases_recorded >= 1,
        "the retry records the missing alias: {report:?}"
    );
    assert_single_owned_complete_ledger(&store).await;
    assert_qualified_write_updates_bare_row(&store).await;

    // Subcase C: a pre-existing, empty 3-column table under the ledger name
    // is still a foreign table — staged creation is only for a name the
    // catalog does not already own, so the open refuses it untouched.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_row = insert_row("src/a.rs", Some("alpha"), "{}");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                "CREATE NODE TABLE LegacyAliasMigrationState (id STRING, state STRING, owner STRING, PRIMARY KEY (id))",
                legacy_row.as_str(),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("the open never blocks");
    let report = store.last_migration_report().expect("migration report");
    let reason = report.skipped_reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("alias_recording_failed"),
        "unexpected report: {report:?}"
    );
    assert!(
        reason.contains("incompatible schema"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "LegacyIdAlias").await,
        "the refused leg never creates the alias table"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (s:{ALIAS_MIGRATION_STATE_TABLE}) RETURN count(s)"),
        )
        .await,
        0,
        "the pre-existing empty table is left untouched"
    );
}
