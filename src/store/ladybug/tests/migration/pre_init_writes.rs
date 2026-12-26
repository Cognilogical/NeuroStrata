use super::*;
use crate::store::ladybug::tests::common::{
    alias_target, count_memory, insert_row, memory_ddl, open, row_payload, seed, stored_namespace,
    FaultGuard, DIMS,
};
use crate::store::ladybug::tests::migration::support::{
    rebuild_state_ddl, rebuild_state_row, table_exists,
};

#[tokio::test]
async fn a_pre_init_upsert_finds_a_metadata_named_null_namespace_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("legacy-file", None, r#"{"namespace":"alpha"}"#)],
    );
    let store = open(&db);
    store
        .upsert(
            "alpha",
            "alpha::legacy-file",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("a write before init resolves the legacy row");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 1);
}

/// `#17`: a verified pre-init write recovers eligible NULL namespaces
/// before aliasing, so the qualified write updates the legacy row in place.
#[tokio::test]
async fn a_pre_init_write_recovers_null_namespaces_before_aliasing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#)],
    );

    let store = open(&db);
    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("pre-init write"),
        )
        .await
        .expect("the pre-init write lands");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha"),
        "the NULL namespace is recovered before the alias is used"
    );
    assert_eq!(count_memory(&store, "true").await, 1);
    let (_, row) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("lookup")
        .expect("the row exists");
    assert_eq!(row.content, "pre-init write");

    store.init("alpha").await.expect("the later init migrates");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 0);
    assert_eq!(count_memory(&store, "true").await, 1, "no duplicate row");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
}

/// `#17`: an existing (empty or stale) alias table must not suppress NULL
/// recovery. A pre-init write still recovers the bare row before aliasing,
/// so the qualified write updates it in place instead of duplicating it.
#[tokio::test]
async fn an_existing_alias_table_still_recovers_pending_null_rows_before_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    // The alias table already exists — exactly what a partially completed
    // migration leaves behind — but holds no entry for the bare row.
    let alias_table = "CREATE NODE TABLE LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))";
    seed(
        &db,
        alias_table,
        &[
            &memory_ddl("id"),
            &insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#),
        ],
    );

    let store = open(&db);
    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("the pre-init write lands");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha"),
        "the pending NULL row is recovered even though the alias table exists"
    );
    assert_eq!(count_memory(&store, "true").await, 1, "no duplicate row");
    let (_, row) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("lookup")
        .expect("the recovered row exists");
    assert_eq!(row.content, "updated");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );

    store.init("alpha").await.expect("the later init migrates");
    assert_eq!(
        count_memory(&store, "true").await,
        1,
        "the later init keeps the single recovered row"
    );
}

/// `#17`: a failed namespace recovery during `init` does not record
/// aliases, so the store cannot present an alias table beside recoverable
/// NULL rows. The open stays non-blocking, and the next write retries and
/// recovers before writing.
#[tokio::test]
async fn a_failed_init_namespace_recovery_skips_alias_creation_and_recovers_before_next_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#)],
    );

    let store = open(&db);
    {
        let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::NullNamespaceRecovery]);
        store
            .init("alpha")
            .await
            .expect("a failed namespace recovery never blocks the open");
        let report = store.last_migration_report().expect("migration report");
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .contains("namespace_recovery_failed"),
            "unexpected report: {report:?}"
        );
        assert!(
            !table_exists(&store, "LegacyIdAlias").await,
            "a failed namespace recovery must not record aliases"
        );
    }

    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("recovered on write"),
        )
        .await
        .expect("the post-init write retries recovery");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha"),
        "the next write recovers the NULL row before aliasing"
    );
    assert_eq!(count_memory(&store, "true").await, 1, "no duplicate row");
    let (_, row) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("lookup")
        .expect("the recovered row exists");
    assert_eq!(row.content, "recovered on write");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
}

/// `#17`: a pre-init write refuses a legacy primary key (or a pending
/// rebuild) instead of building aliases from a half-migrated catalog.
#[tokio::test]
async fn a_pre_init_write_refuses_a_legacy_primary_key_without_init() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("name"),
        &[&insert_row("legacy-file", Some("alpha"), "{}")],
    );
    let store = open(&db);
    let error = store
        .upsert(
            "alpha",
            "alpha::legacy-file",
            vec![0.0; DIMS],
            row_payload("must refuse"),
        )
        .await
        .expect_err("a legacy primary key refuses the lazy alias load");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("pending.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            rebuild_state_ddl(),
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
            &insert_row("legacy-file", Some("alpha"), "{}"),
        ],
    );
    let store = open(&db);
    let error = store
        .upsert(
            "alpha",
            "alpha::legacy-file",
            vec![0.0; DIMS],
            row_payload("must refuse"),
        )
        .await
        .expect_err("a pending rebuild refuses the lazy alias load");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
}

/// `#17`, `#8`, `#15`: an unverified recovery open never mutates persistent
/// state from its unauthenticated view, and a qualified write that would
/// depend on a migration it did not run fails closed.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn an_unverified_pre_init_open_does_not_mutate_aliases_or_null_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#)],
    );

    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    store
        .load_legacy_aliases()
        .await
        .expect("the lazy load answers empty");
    assert!(!table_exists(&store, "LegacyIdAlias").await);
    assert_eq!(stored_namespace(&store, "src/main.rs").await, None);

    // A qualified write must not migrate the unauthenticated view, and it
    // must not create a duplicate beside the unmigrated NULL row either.
    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("unverified"),
        )
        .await
        .expect_err("unverified write must refuse pending legacy migration");
    assert_eq!(
        count_memory(&store, "true").await,
        1,
        "the refused write left exactly the seeded row"
    );
    assert!(!table_exists(&store, "LegacyIdAlias").await);
    assert_eq!(stored_namespace(&store, "src/main.rs").await, None);
}
