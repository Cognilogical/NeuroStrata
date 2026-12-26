use super::*;
use crate::store::ladybug::tests::common::{
    DIMS, count_memory, insert_row, insert_row_with_location, memory_ddl, open, seed,
    stored_namespace,
};

/// Ambiguity quarantine (`#408`): a bare id whose only namespace evidence
/// is two different namespaces cannot be assigned to either, so it is
/// quarantined instead of guessed into one of them.
#[tokio::test]
async fn a_bare_id_matching_two_namespaces_is_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", None, "{}"),
            &insert_row("alpha::5::src/main.rs", Some("alpha"), "{}"),
            &insert_row("beta::5::src/main.rs", Some("beta"), "{}"),
        ],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("an ambiguous bare id never blocks the open");

    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 1);
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(
        store
            .get(QUARANTINE_NAMESPACE, "src/main.rs")
            .await
            .expect("ordinary quarantine lookup is refused")
            .is_none(),
        "quarantine is reserved from ordinary reads"
    );
    assert!(
        store
            .get_quarantined("src/main.rs")
            .await
            .expect("recovery lookup")
            .is_some(),
        "the ambiguous row is still reachable through the recovery path"
    );
}

/// A metadata claim that contradicts trusted structural ownership must not
/// expose the row under the tenant it names.
#[tokio::test]
async fn a_conflicting_metadata_claim_is_quarantined_not_exposed_to_another_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::7::src/main.rs",
            None,
            r#"{"namespace":"beta"}"#,
            "src/main.rs",
        )],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("migration never blocks open");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.null_namespace_recovered, 0);
    assert_eq!(report.quarantined, 1);

    assert_eq!(
        stored_namespace(&store, "alpha::7::src/main.rs")
            .await
            .as_deref(),
        Some(QUARANTINE_NAMESPACE)
    );
    assert!(
        store
            .get("beta", "alpha::7::src/main.rs")
            .await
            .expect("beta lookup")
            .is_none()
    );
    assert!(
        store
            .get_quarantined("alpha::7::src/main.rs")
            .await
            .expect("recovery lookup")
            .is_some()
    );
}

#[tokio::test]
async fn quarantined_rows_are_invisible_to_ordinary_list_search_and_export() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, "{}")],
    );

    let store = open(&db);
    store
        .init("alpha")
        .await
        .expect("quarantine never blocks open");
    assert_eq!(store.last_migration_report().unwrap().quarantined, 1);

    assert!(
        store
            .list(QUARANTINE_NAMESPACE, None, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .search(QUARANTINE_NAMESPACE, vec![0.0; DIMS], 10, false, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .get_many(&[QUARANTINE_NAMESPACE], &["orphan-row".to_string()])
            .await
            .unwrap()
            .is_empty()
    );
    let graph = store
        .export_graph(false, true, &std::collections::HashMap::new(), None)
        .await
        .expect("export");
    assert!(
        !graph.to_string().contains("orphan-row"),
        "quarantined rows never enter an ordinary graph export"
    );
}

#[tokio::test]
async fn quarantined_rows_cannot_be_deleted_through_the_ordinary_api() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let predicate = format!("m.namespace = '{QUARANTINE_NAMESPACE}'");
    assert_eq!(count_memory(&store, &predicate).await, 1);
    assert!(
        store
            .delete(QUARANTINE_NAMESPACE, "orphan-row")
            .await
            .is_err(),
        "an ordinary delete must not reach a recovery-only row"
    );
    assert_eq!(count_memory(&store, &predicate).await, 1);
}

#[tokio::test]
async fn quarantine_is_hidden_from_ordinary_export_and_edge_reads() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("orphan-row", None, "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let (docs, edges) = store
        .export_wasm_snapshot(QUARANTINE_NAMESPACE, false)
        .await
        .expect("export path stays callable");
    assert!(docs.is_empty() && edges.is_empty());
    assert!(
        store
            .list_edges(QUARANTINE_NAMESPACE)
            .await
            .expect("edge path stays callable")
            .is_empty()
    );
}

#[tokio::test]
async fn a_tenant_named_like_the_old_quarantine_literal_keeps_its_rows() {
    const LEGACY_TENANT: &str = "_quarantine";
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("tenant-row", Some(LEGACY_TENANT), "{}")],
    );
    let store = open(&db);
    store.init(LEGACY_TENANT).await.expect("legacy store opens");
    let (_, payload) = store
        .get(LEGACY_TENANT, "tenant-row")
        .await
        .expect("ordinary lookup")
        .expect("pre-existing tenant data survives the upgrade");
    assert_eq!(payload.content, "content-tenant-row");
}

#[tokio::test]
async fn conflicting_metadata_cannot_expose_a_row_to_another_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("legacy-file", None, r#"{"namespace":"beta"}"#),
            &insert_row("alpha::legacy-file", Some("alpha"), "{}"),
        ],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(count_memory(&store, "m.namespace = 'beta'").await, 0);
    let predicate = format!("m.namespace = '{QUARANTINE_NAMESPACE}'");
    assert_eq!(count_memory(&store, &predicate).await, 1);
}
