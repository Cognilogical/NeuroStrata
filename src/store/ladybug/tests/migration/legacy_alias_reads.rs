use super::*;
use crate::store::ladybug::tests::common::{
    alias_target, count_memory, insert_row, memory_ddl, open, rel_table_ddl, row_payload, seed,
    stored_namespace, DIMS,
};
use crate::store::ladybug::tests::migration::support::{edge_count, insert_row_as};

/// Identity is structural, not provenance-based: a legacy bare row written
/// by an older binary with a different user_id still owns its qualified
/// identity and must be aliased. Qualified/current rows are never aliased.
#[tokio::test]
async fn a_legacy_bare_row_with_an_older_user_id_is_aliased() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_as("src/main.rs", Some("alpha"), "{}", "older-binary"),
            &insert_row_as("alpha::src/lib.rs", Some("alpha"), "{}", "older-binary"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.aliases_recorded, 1);
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "the older bare row owns its qualified identity"
    );
    assert!(
        alias_target(&store, "alpha::src/lib.rs").await.is_none(),
        "a qualified row is already current and is not aliased"
    );
}

#[tokio::test]
async fn a_legacy_bare_id_is_found_by_identity_after_migration_not_duplicated() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
            &db,
            &memory_ddl("id"),
            &[
                rel_table_ddl(),
                &insert_row("src/main.rs", Some("alpha"), "{}"),
                &insert_row("src/lib.rs", Some("alpha"), "{}"),
                "MATCH (a:Memory {id: 'src/main.rs'}), (b:Memory {id: 'src/lib.rs'}) CREATE (a)-[:RELATES_TO {source: 'alpha'}]->(b)",
            ],
        );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let report = store.last_migration_report().expect("migration report");
    assert_eq!(report.aliases_recorded, 2);
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );

    store
        .upsert(
            "alpha",
            "alpha::7::src/main.rs",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("re-ingesting the qualified id updates the legacy row");

    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the qualified id must not create a duplicate row"
    );
    let (_, payload) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("legacy row lookup")
        .expect("the legacy row is updated in place");
    assert_eq!(payload.content, "updated");
    let (_, aliased) = store
        .get("alpha", "alpha::7::src/main.rs")
        .await
        .expect("qualified lookup")
        .expect("the qualified id finds the aliased bare row");
    assert_eq!(
        aliased.content, "updated",
        "the aliased row is the one the qualified upsert wrote"
    );
    assert_eq!(edge_count(&store).await, 1, "edges survive the migration");
}

/// Fix 2 (`#408`): a transient alias-table read failure must not be cached
/// as an empty map. The next upsert retries the load and resolves the
/// legacy row instead of creating a duplicate.
#[tokio::test]
async fn a_transient_alias_load_failure_is_retried_on_the_next_upsert() {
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
        .legacy_alias_load_failures
        .store(1, std::sync::atomic::Ordering::SeqCst);

    store
        .upsert(
            "alpha",
            "alpha::7::src/main.rs",
            vec![0.0; DIMS],
            row_payload("first attempt"),
        )
        .await
        .expect_err("a failed alias load must fail closed on the write");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "the failed load must not resolve the alias"
    );
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        1,
        "a failed load must not create a duplicate row"
    );

    store
        .upsert(
            "alpha",
            "alpha::7::src/main.rs",
            vec![0.0; DIMS],
            row_payload("retried"),
        )
        .await
        .expect("the retry loads the alias");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup after retry")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "retried",
        "the retried load resolves the write onto the legacy row"
    );
}

/// Fix 3 (`#408`): when a scoped/canonical counterpart already owns the
/// identity, recording the bare row as its alias would divert a later
/// qualified re-ingest away from the scoped row. The alias is skipped.
#[tokio::test]
async fn a_scoped_counterpart_suppresses_the_legacy_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", Some("alpha"), "{}"),
            &insert_row("alpha::src/main.rs", Some("alpha"), "{}"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(
        alias_target(&store, "alpha::src/main.rs").await.is_none(),
        "the scoped counterpart already owns the canonical identity"
    );

    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("scoped update"),
        )
        .await
        .expect("the qualified upsert lands");

    let (_, scoped) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("scoped lookup")
        .expect("the scoped row exists");
    assert_eq!(scoped.content, "scoped update");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the bare row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "the bare row is not the alias target"
    );
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the qualified re-ingest updates the scoped row, no duplicate"
    );
}

/// A protected canonical row keeps its identity but is never an alias
/// target; the bare row must not be aliased onto it either.
#[tokio::test]
async fn a_protected_canonical_row_suppresses_the_bare_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", Some("alpha"), "{}"),
            &insert_row(
                "alpha::src/main.rs",
                Some("alpha"),
                r#"{"mesh":{"origin":"foreign"}}"#,
            ),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(
        alias_target(&store, "alpha::src/main.rs").await.is_none(),
        "the protected canonical row suppresses the alias"
    );
}

#[test]
fn row_is_protected_distinguishes_external_origin_from_local_annotations() {
    assert!(row_is_protected(Some(r#"{"mesh":{"origin":"foreign"}}"#)));
    assert!(row_is_protected(Some(
        r#"{"mesh":{"origin":"mesh-import"}}"#
    )));
    assert!(!row_is_protected(Some(r#"{"mesh":{"conflict":true}}"#)));
    assert!(!row_is_protected(Some(r#"{"mesh":{"update_id":"u-1"}}"#)));
    assert!(row_is_protected(Some(r#"{"eligibility":"private"}"#)));
    assert!(row_is_protected(Some("not-json")));
}

/// A protected bare legacy row is aliased so qualified reads find it, but
/// the writer turn refuses to overwrite it through that identity.
#[tokio::test]
async fn a_protected_bare_legacy_row_is_aliased_for_reads_but_not_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "src/main.rs",
            Some("alpha"),
            r#"{"mesh":{"origin":"foreign"},"kept":"yes"}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
    let (_, before) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified read")
        .expect("protected legacy row found through its alias");
    assert_eq!(before.content, "content-src/main.rs");

    let error = store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("overwrite"),
        )
        .await
        .expect_err("a protected alias target must not be overwritten");
    assert!(error.to_string().contains("protected"), "{error}");
    let (_, after) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified read after refusal")
        .expect("row remains");
    assert_eq!(after.content, before.content);
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        1,
        "a refused re-ingest must not create a duplicate"
    );
}

/// Direct stewardship by the exact stored id remains allowed; only an
/// alias that would redirect a different requested id is refused.
#[tokio::test]
async fn a_protected_legacy_row_can_be_stewarded_by_its_exact_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "src/main.rs",
            Some("alpha"),
            r#"{"eligibility":"private"}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .upsert(
            "alpha",
            "src/main.rs",
            vec![0.0; DIMS],
            row_payload("stewarded"),
        )
        .await
        .expect("the owner may update the exact protected row");
    let (_, payload) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("direct read")
        .expect("row remains");
    assert_eq!(payload.content, "stewarded");
}

/// The read alias never authorizes deletion of sovereign content.
#[tokio::test]
async fn a_protected_bare_legacy_row_cannot_be_deleted_through_its_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row(
            "src/main.rs",
            Some("alpha"),
            r#"{"mesh":{"origin":"foreign"}}"#,
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let error = store
        .delete("alpha", "alpha::src/main.rs")
        .await
        .expect_err("a protected alias target must not be deleted");
    assert!(error.to_string().contains("protected"), "{error}");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha")
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
}

#[tokio::test]
async fn get_many_returns_the_requested_id_for_an_aliased_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let requested = "alpha::src/main.rs".to_string();
    let rows = store
        .get_many(&["alpha"], std::slice::from_ref(&requested))
        .await
        .expect("get_many");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, requested);
}
