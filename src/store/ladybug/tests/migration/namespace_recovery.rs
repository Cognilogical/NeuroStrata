use super::*;
use crate::store::ladybug::tests::common::{
    count_memory, insert_row, insert_row_with_location, memory_ddl, open, seed, stored_metadata,
    stored_namespace,
};
use crate::store::ladybug::tests::migration::support::{
    memory_ddl_without_namespace, table_exists,
};
use serde_json::json;

#[tokio::test]
async fn a_legacy_row_without_namespace_is_recovered_from_its_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "legacy-file",
            None,
            r#"{"namespace":"alpha","kept":"yes"}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("a legacy store opens");

    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert!(!report.pk_rebuilt);
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 0);
    assert_eq!(report.skipped_reason, None);

    let (_, payload) = store
        .get("alpha", "legacy-file")
        .await
        .expect("row lookup")
        .expect("row recovered into the metadata namespace");
    assert_eq!(payload.metadata["namespace"], json!("alpha"));
    assert_eq!(payload.metadata["kept"], json!("yes"));
}

#[tokio::test]
async fn a_row_with_no_recoverable_namespace_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, r#"{"kept":1}"#)],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("quarantine never blocks open");

    let report = store.last_migration_report().expect("migration report");
    assert!(report.run);
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 1);

    assert_eq!(
        stored_namespace(&store, "orphan-row").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    let (_, payload) = store
        .get_quarantined("orphan-row")
        .await
        .expect("quarantined row lookup")
        .expect("quarantined row still exists");
    assert_eq!(payload.metadata["kept"], json!(1));
    assert_eq!(
        payload.metadata["quarantine"]["reason"],
        json!("unrecoverable_namespace")
    );
}

#[tokio::test]
async fn neither_null_namespace_recovery_nor_quarantine_blocks_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("recoverable", None, r#"{"namespace":"beta"}"#),
            &insert_row("orphan-row", None, "{}"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("open completes");
    let report = store.last_migration_report().expect("migration report");
    // Issue #408: the metadata-named row is restored to `beta`; only the
    // row with no recoverable namespace is quarantined.
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 1);
    assert_eq!(report.skipped_reason, None);

    assert_eq!(count_memory(&store, "m.namespace IS NOT NULL").await, 2);
    assert_eq!(count_memory(&store, "m.namespace = 'beta'").await, 1);
    assert_eq!(
        count_memory(&store, &format!("m.namespace = '{QUARANTINE_NAMESPACE}'")).await,
        1
    );
}

#[tokio::test]
async fn migration_is_skipped_on_an_unverified_recovery_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, "{}")],
    );

    let store = open(&db).with_open_provenance_for_test(OpenProvenance::ChecksumConfigMismatch);
    store
        .init("alpha")
        .await
        .expect("recovery open still opens");

    let report = store.last_migration_report().expect("migration report");
    assert!(!report.run);
    assert_eq!(report.skipped_reason.as_deref(), Some("unverified_open"));
    assert_eq!(stored_namespace(&store, "orphan-row").await, None);
    assert!(!table_exists(&store, "LegacyIdAlias").await);
}

#[tokio::test]
async fn a_missing_namespace_column_is_added_and_a_scoped_id_recovers_its_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl_without_namespace(),
        &[
            "CREATE (:Memory {id: 'gamma::3::src/lib.rs', content: 'c', user_id: 'auto-ingestor', memory_type: 'file', agent_name: 'unknown', location: 'src/lib.rs', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0], name: 'n'})",
        ],
    );

    let store = open(&db);
    store.init("gamma").await.expect("open adds the column");

    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(
        stored_namespace(&store, "gamma::3::src/lib.rs")
            .await
            .as_deref(),
        Some("gamma")
    );
}

#[tokio::test]
async fn a_unique_qualified_match_recovers_a_bare_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/lib.rs", None, "{}"),
            &insert_row("delta::9::src/lib.rs", Some("delta"), "{}"),
        ],
    );

    let store = open(&db);
    store.init("delta").await.expect("unique match recovers");

    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 0);
    assert_eq!(
        stored_namespace(&store, "src/lib.rs").await.as_deref(),
        Some("delta")
    );
}

/// Foreign-mesh provenance makes the row sovereign: recovery may not
/// rewrite its namespace or quarantine it.
#[tokio::test]
async fn a_protected_null_namespace_row_is_never_rewritten_or_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "imported-row",
            None,
            r#"{"namespace":"beta","mesh":{"origin":"foreign"}}"#,
        )],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 0);
    assert_eq!(stored_namespace(&store, "imported-row").await, None);
    assert_eq!(
        count_memory(&store, &format!("m.namespace = '{QUARANTINE_NAMESPACE}'")).await,
        0
    );
}

/// A protected NULL-namespace row whose scoped id corroborates the owner
/// named in metadata is recovered, but its metadata is left byte-identical.
#[tokio::test]
async fn a_protected_null_namespace_row_with_corroborated_owner_is_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let metadata = r#"{"namespace":"beta","mesh":{"origin":"foreign"},"kept":"yes"}"#;
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "beta::7::imported-row",
            None,
            metadata,
            "imported-row",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 1);
    assert_eq!(report.quarantined, 0);
    assert_eq!(
        stored_namespace(&store, "beta::7::imported-row")
            .await
            .as_deref(),
        Some("beta")
    );
    assert_eq!(
        stored_metadata(&store, "beta::7::imported-row")
            .await
            .as_deref(),
        Some(metadata),
        "recovery changes only the namespace, never protected metadata"
    );
}

/// A protected row whose structural owner contradicts its metadata claim
/// is left exactly where the older binary put it, not moved into either
/// tenant and not quarantined.
#[tokio::test]
async fn a_protected_null_namespace_row_with_conflicting_owner_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let metadata = r#"{"namespace":"beta","mesh":{"origin":"foreign"}}"#;
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::7::imported-row",
            None,
            metadata,
            "imported-row",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 0);
    assert_eq!(
        stored_namespace(&store, "alpha::7::imported-row").await,
        None
    );
    assert_eq!(
        stored_metadata(&store, "alpha::7::imported-row")
            .await
            .as_deref(),
        Some(metadata)
    );
}
