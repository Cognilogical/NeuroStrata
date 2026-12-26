use super::*;
use crate::store::ladybug::tests::common::{
    count_memory, insert_row, memory_ddl, open, query_count, seed, FaultGuard,
};
use crate::store::ladybug::tests::migration::support::{
    edge_count, edge_endpoints, insert_row_into, rebuild_state_ddl, rebuild_state_row,
    rel_ddl_named, table_exists,
};

/// #2: an unverified recovery open must refuse a store whose ledger shows
/// an interrupted rebuild instead of creating a fresh `Memory` table.
#[tokio::test]
async fn an_unverified_open_refuses_a_pending_rebuild_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        rebuild_state_ddl(),
        &[
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
            &rebuild_state_row("Memory__legacy408", "Memory", "backup"),
        ],
    );

    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    let error = store
        .init("alpha")
        .await
        .expect_err("an unverified open refuses a pending rebuild");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert_eq!(
        report.skipped_reason.as_deref(),
        Some("primary_key: interrupted rebuild requires a verified open before access")
    );
    assert!(
        !table_exists(&store, "Memory").await,
        "an unverified open must never create a fresh Memory table over an interrupted swap"
    );
}

/// #3(a): a crash after the node swap but before the relationship swap
/// must roll back both sides together, preserving the legacy topology.
#[tokio::test]
async fn an_interrupted_swap_rolls_back_nodes_and_edges_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_ddl = memory_ddl("name").replace("TABLE Memory ", "TABLE Memory__legacy408 ");
    let rebuilt_rel = rel_ddl_named("RELATES_TO", "Memory", "Memory");
    let rebuild_rel = rel_ddl_named("RELATES_TO__rebuild408", "Memory", "Memory");
    let legacy_rel = rel_ddl_named(
        "RELATES_TO__legacy408",
        "Memory__legacy408",
        "Memory__legacy408",
    );
    let rebuilt_edge = "MATCH (a:Memory {id: 'a'}), (b:Memory {id: 'b'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)";
    let scratch_edge = "MATCH (a:Memory {id: 'a'}), (b:Memory {id: 'b'}) CREATE (a)-[:RELATES_TO__rebuild408 {source: 'alpha'}]->(b)";
    let legacy_edge = "MATCH (a:Memory__legacy408 {id: 'x'}), (b:Memory__legacy408 {id: 'y'}) CREATE (a)-[:RELATES_TO__legacy408 {source: 'alpha'}]->(b)";
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &rebuilt_rel,
            &insert_row("a", Some("alpha"), "{}"),
            &insert_row("b", Some("alpha"), "{}"),
            rebuilt_edge,
            &rebuild_rel,
            scratch_edge,
            &legacy_ddl,
            &legacy_rel,
            &insert_row_into("Memory__legacy408", "x", Some("alpha"), "{}"),
            &insert_row_into("Memory__legacy408", "y", Some("alpha"), "{}"),
            legacy_edge,
            rebuild_state_ddl(),
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
            &rebuild_state_row("Memory__legacy408", "Memory", "backup"),
            &rebuild_state_row("RELATES_TO__rebuild408", "RELATES_TO", "scratch"),
            &rebuild_state_row("RELATES_TO__legacy408", "RELATES_TO", "backup"),
            &rebuild_state_row("__swap_commit__", "Memory", "swapping"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("interrupted swap recovers");

    assert_eq!(count_memory(&store, "true").await, 2);
    let mut ids = edge_endpoints(&store, "RELATES_TO").await;
    ids.sort();
    assert_eq!(
        ids,
        vec![("x".to_string(), "y".to_string())],
        "the rebuilt nodes and mismatched edges must both be rolled back"
    );
    assert_eq!(edge_count(&store).await, 1);
    assert!(!table_exists(&store, "Memory__legacy408").await);
    assert!(!table_exists(&store, "RELATES_TO__legacy408").await);
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        0,
        "recovery clears the ledger it acted on"
    );
}

/// #3(b): a committed swap (sentinel present) is never rolled back; the
/// remaining backups are dropped and the rebuilt tables keep serving.
#[tokio::test]
async fn a_committed_swap_drops_backups_without_rolling_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let legacy_ddl = memory_ddl("name").replace("TABLE Memory ", "TABLE Memory__legacy408 ");
    let legacy_rel = rel_ddl_named(
        "RELATES_TO__legacy408",
        "Memory__legacy408",
        "Memory__legacy408",
    );
    seed(
            &db,
            &memory_ddl("id"),
            &[
                &rel_ddl_named("RELATES_TO", "Memory", "Memory"),
                &insert_row("a", Some("alpha"), "{}"),
                &insert_row("b", Some("alpha"), "{}"),
                "MATCH (a:Memory {id: 'a'}), (b:Memory {id: 'b'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)",
                &legacy_ddl,
                &legacy_rel,
                &insert_row_into("Memory__legacy408", "x", Some("alpha"), "{}"),
                rebuild_state_ddl(),
                &rebuild_state_row("Memory__legacy408", "Memory", "backup"),
                &rebuild_state_row("RELATES_TO__legacy408", "RELATES_TO", "backup"),
                &rebuild_state_row("__swap_commit__", "Memory", "committed"),
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("committed swap recovers");

    assert_eq!(count_memory(&store, "true").await, 2);
    assert_eq!(edge_count(&store).await, 1);
    assert_eq!(
        edge_endpoints(&store, "RELATES_TO").await,
        vec![("a".to_string(), "b".to_string())],
        "a committed swap keeps the rebuilt topology"
    );
    assert!(!table_exists(&store, "Memory__legacy408").await);
    assert!(!table_exists(&store, "RELATES_TO__legacy408").await);
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        0
    );
}

/// #5: a ledger row whose table was never created cannot block recovery,
/// and a recorded scratch table is dropped with its ledger row.
#[tokio::test]
async fn a_recorded_scratch_without_a_table_recovers_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        rebuild_state_ddl(),
        &[
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
            &rebuild_state_row("RELATES_TO__rebuild408", "RELATES_TO", "scratch"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("a missing scratch table never blocks the open");
    assert!(
        table_exists(&store, "Memory").await,
        "the open creates the store it was going to create anyway"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        0
    );
}

/// #5: a recorded scratch table that does exist is removed with its row.
#[tokio::test]
async fn a_recorded_scratch_table_is_removed_with_its_ledger_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        rebuild_state_ddl(),
        &[
            "CREATE NODE TABLE Memory__rebuild408 (id STRING, note STRING, PRIMARY KEY (id))",
            "CREATE (:Memory__rebuild408 {id: 'stray', note: 'left behind'})",
            &rebuild_state_row("Memory__rebuild408", "Memory", "scratch"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("a recorded scratch table is cleaned up");
    assert!(!table_exists(&store, "Memory__rebuild408").await);
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        0
    );
}

/// `#M3`: an unverified open with an unreadable rebuild ledger refuses with
/// the typed error and report instead of creating a fresh `Memory`.
#[tokio::test]
async fn an_unverified_open_refuses_an_unreadable_rebuild_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        "CREATE NODE TABLE RebuildState408 (note STRING, PRIMARY KEY(note))",
        &[],
    );
    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    let error = store
        .init("alpha")
        .await
        .expect_err("an unreadable ledger fails closed");
    assert!(
        error
            .downcast_ref::<LegacyPrimaryKeyMigrationError>()
            .is_some(),
        "unexpected error: {error}"
    );
    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert!(
        report
            .skipped_reason
            .as_deref()
            .unwrap_or_default()
            .starts_with("primary_key:"),
        "unexpected report: {report:?}"
    );
    assert!(
        !table_exists(&store, "Memory").await,
        "an unreadable ledger must never permit fresh Memory DDL"
    );
}

/// `#M3`: a non-not-found catalog probe error fails closed in both the
/// verified and the unverified init path, and creates no `Memory` table.
#[tokio::test]
async fn a_failing_rebuild_ledger_probe_refuses_both_open_paths() {
    for unverified in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.lbug");
        seed(
            &db,
            "CREATE NODE TABLE Anchor (id STRING, PRIMARY KEY(id))",
            &[],
        );
        let store = open(&db);
        let store = if unverified {
            store.with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch)
        } else {
            store
        };
        let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::RebuildLedgerProbe]);
        let error = store
            .init("alpha")
            .await
            .expect_err("a real probe error fails closed");
        assert!(
            error
                .downcast_ref::<LegacyPrimaryKeyMigrationError>()
                .is_some(),
            "unverified={unverified}: {error}"
        );
        let report = store.last_migration_report().expect("migration report");
        assert!(report.run);
        assert!(
            report
                .skipped_reason
                .as_deref()
                .unwrap_or_default()
                .starts_with("primary_key:"),
            "unverified={unverified}: {report:?}"
        );
        assert!(
            !table_exists(&store, "Memory").await,
            "unverified={unverified}: a probe error must not permit Memory DDL"
        );
        drop(_faults);
    }
}
