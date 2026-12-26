use super::*;
use crate::store::ladybug::tests::common::{open, query_count, seed};
use crate::store::ladybug::tests::migration::support::{
    assert_artifact_collision_survives_two_opens, rebuild_state_ddl, table_exists,
};

#[tokio::test]
async fn a_scratch_node_name_collision_survives_two_opens() {
    assert_artifact_collision_survives_two_opens("Memory__rebuild408", false).await;
}

#[tokio::test]
async fn a_scratch_relationship_name_collision_survives_two_opens() {
    assert_artifact_collision_survives_two_opens("RELATES_TO__rebuild408", true).await;
}

#[tokio::test]
async fn a_backup_node_name_collision_survives_two_opens() {
    assert_artifact_collision_survives_two_opens("Memory__legacy408", false).await;
}

#[tokio::test]
async fn a_backup_relationship_name_collision_survives_two_opens() {
    assert_artifact_collision_survives_two_opens("RELATES_TO__legacy408", true).await;
}

/// `#M5`: a ledger row whose `phase` is unreadable refuses the open and
/// performs no DDL, retaining both the ledger and the physical tables.
#[tokio::test]
async fn an_unreadable_rebuild_ledger_phase_refuses_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        rebuild_state_ddl(),
        &[
            "CREATE (:RebuildState408 {artifact: 'Memory__rebuild408', original: 'Memory'})",
            "CREATE NODE TABLE Memory__rebuild408 (id STRING, note STRING, PRIMARY KEY(id))",
            "CREATE (:Memory__rebuild408 {id: 'user', note: 'keep'})",
        ],
    );
    let store = open(&db);
    let error = store
        .init("alpha")
        .await
        .expect_err("an unreadable ledger row refuses the open");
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
        table_exists(&store, "Memory__rebuild408").await,
        "a malformed ledger row must not authorize a DROP"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory__rebuild408) RETURN count(a)".to_string()
        )
        .await,
        1,
        "the physical table keeps its rows"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        1,
        "the unreadable ledger row is never deleted"
    );
    assert!(
        !table_exists(&store, "Memory").await,
        "the refusal happens before any Memory DDL"
    );
}

/// `#M5`: an unsafe identifier in the ledger is refused before any
/// destructive DDL; nothing is dropped, renamed, or forgotten.
#[tokio::test]
async fn an_unsafe_rebuild_ledger_identifier_refuses_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            rebuild_state_ddl(),
            &[
                "CREATE (:RebuildState408 {artifact: 'Memory; DROP TABLE Victim', original: 'Memory', phase: 'scratch'})",
                "CREATE NODE TABLE Victim (id STRING, note STRING, PRIMARY KEY(id))",
                "CREATE (:Victim {id: 'keep', note: 'keep'})",
                "CREATE NODE TABLE Memory__rebuild408 (id STRING, note STRING, PRIMARY KEY(id))",
                "CREATE (:Memory__rebuild408 {id: 'user', note: 'keep'})",
            ],
        );
    let store = open(&db);
    let error = store
        .init("alpha")
        .await
        .expect_err("an unsafe ledger identifier refuses the open");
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
    assert_eq!(
        query_count(&store, "MATCH (a:Victim) RETURN count(a)".to_string()).await,
        1,
        "the ledger cannot redirect a DROP at another table"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:Memory__rebuild408) RETURN count(a)".to_string()
        )
        .await,
        1,
        "no ALTER/DROP runs before the ledger is validated"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (a:RebuildState408) RETURN count(a)".to_string()
        )
        .await,
        1,
        "the invalid ledger row is retained"
    );
    assert!(!table_exists(&store, "Memory").await);
}
