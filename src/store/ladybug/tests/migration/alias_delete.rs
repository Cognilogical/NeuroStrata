use super::*;
use crate::store::ladybug::tests::common::{
    alias_target, count_memory, insert_row, memory_ddl, open, row_payload, seed, stored_namespace,
    DIMS,
};

#[tokio::test]
async fn a_qualified_delete_removes_the_aliased_legacy_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(alias_target(&store, "alpha::src/main.rs").await.is_some());
    store
        .delete("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified delete resolves the alias");
    assert_eq!(count_memory(&store, "true").await, 0);
}

/// A differently-cased owned prefix is the same owner; the delete resolves
/// the alias through the canonical spelling, not the raw one.
#[tokio::test]
async fn a_case_variant_qualified_delete_removes_the_aliased_legacy_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs")
    );
    store
        .delete("alpha", "ALPHA::src/main.rs")
        .await
        .expect("the canonical spelling resolves the alias");
    assert_eq!(count_memory(&store, "true").await, 0);
    assert!(
        alias_target(&store, "alpha::src/main.rs").await.is_none(),
        "delete retires the alias that pointed at the removed row"
    );
}

/// The canonical-spelling delete must still refuse a protected alias
/// target: a case-variant request is not license to overwrite sovereignty.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_case_variant_qualified_delete_refuses_a_protected_alias_target() {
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
        .delete("alpha", "ALPHA::src/main.rs")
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

/// A foreign prefix is refused before alias resolution: a same-path bare
/// row in this namespace must never be deleted through another's id.
#[tokio::test]
async fn a_foreign_prefixed_delete_is_refused_before_alias_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let error = store
        .delete("alpha", "beta::src/main.rs")
        .await
        .expect_err("a foreign-prefixed delete must state the ownership rule");
    assert!(error.to_string().starts_with("ERROR [ID]"), "{error}");
    assert!(error.to_string().contains("names namespace"), "{error}");
    assert_eq!(
        stored_namespace(&store, "src/main.rs").await.as_deref(),
        Some("alpha"),
        "the bare row the foreign id resembles is untouched"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "the refused delete leaves the alias in place"
    );
}

/// A stale alias whose target row is gone must not recreate a deleted bare
/// legacy row. The writer turn retires the alias and writes the canonical
/// identity instead.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_deleted_legacy_row_is_not_resurrected_through_a_stale_alias() {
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
        .delete("alpha", "alpha::src/main.rs")
        .await
        .expect("the qualified delete removes the legacy row");
    assert_eq!(count_memory(&store, "true").await, 0);
    // Recreate the mapping exactly as a crash between the row delete and
    // the alias cleanup would leave it.
    store
            .with_conn(|conn| {
                conn.query(
                    "CREATE (:LegacyIdAlias {id: 'src/main.rs', namespace: 'alpha', canonical_id: 'alpha::src/main.rs'})",
                )?;
                Ok(())
            })
            .await
            .unwrap();
    store.invalidate_legacy_aliases();

    store
        .upsert(
            "alpha",
            "alpha::7::src/main.rs",
            vec![0.0; DIMS],
            row_payload("re-ingested"),
        )
        .await
        .expect("the stale alias is ignored rather than resurrecting the row");
    assert!(
        store.get("alpha", "src/main.rs").await.unwrap().is_none(),
        "the deleted bare row must not be recreated"
    );
    let (_, payload) = store
        .get("alpha", "alpha::7::src/main.rs")
        .await
        .unwrap()
        .expect("the write lands under the canonical identity");
    assert_eq!(payload.content, "re-ingested");
    assert!(
        alias_target(&store, "alpha::src/main.rs").await.is_none(),
        "the stale alias is retired by the writer turn"
    );
}
