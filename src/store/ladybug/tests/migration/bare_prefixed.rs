use super::*;
use crate::store::ladybug::tests::common::{
    DIMS, alias_target, count_memory, insert_row, insert_row_with_location, memory_ddl, open,
    query_count, row_payload, seed, stored_namespace,
};
use crate::store::ladybug::tests::migration::support::insert_row_with_content;

#[tokio::test]
async fn a_bare_id_starting_with_its_namespace_keeps_its_identity() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("alpha::src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("updated"),
        )
        .await
        .expect("re-ingest the qualified identity");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 1);
    let (_, payload) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified lookup")
        .expect("the legacy row owns its qualified identity");
    assert_eq!(payload.content, "updated");
}

/// `#11`: a legacy bare path that begins with `"alpha::"` is aliased onto
/// its doubled qualified id and updated/read through both spellings.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_bare_prefixed_identity_is_updated_through_the_qualified_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::foo",
            Some("alpha"),
            "{}",
            "alpha::foo",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "alpha::alpha::foo").await.as_deref(),
        Some("alpha::foo")
    );

    store
        .upsert(
            "alpha",
            "alpha::alpha::foo",
            vec![0.0; DIMS],
            row_payload("qualified update"),
        )
        .await
        .expect("the qualified write lands");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 1);
    let (_, by_qualified) = store
        .get("alpha", "alpha::alpha::foo")
        .await
        .expect("qualified lookup")
        .expect("the row resolves through the alias");
    assert_eq!(by_qualified.content, "qualified update");
    let (_, by_bare) = store
        .get("alpha", "alpha::foo")
        .await
        .expect("bare lookup")
        .expect("the row keeps its stored id");
    assert_eq!(by_bare.content, "qualified update");
}

/// `#11`: publishing a generation-scoped copy archives the bare prefixed
/// row and repoints the doubled identity at the published row.
#[tokio::test]
async fn publishing_archives_a_bare_prefixed_row_and_repoints_its_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::foo",
            Some("alpha"),
            "{}",
            "alpha::foo",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store.begin_generation("alpha", "source-a").await.unwrap();
    store
        .upsert(
            "alpha",
            "alpha::1::alpha::foo",
            vec![0.0; DIMS],
            row_payload("published"),
        )
        .await
        .expect("the staged write lands");
    store
        .publish_generation("alpha", "source-a", generation)
        .await
        .expect("the generation publishes");

    assert_eq!(
        alias_target(&store, "alpha::alpha::foo").await.as_deref(),
        Some("alpha::1::alpha::foo")
    );
    assert!(
        store
            .get_quarantined("alpha::foo")
            .await
            .expect("recovery lookup")
            .is_some(),
        "the superseded bare row is archived into quarantine"
    );
    assert!(
        store
            .get("alpha", "alpha::1::alpha::foo")
            .await
            .expect("published lookup")
            .is_some()
    );
}

/// `#11`: a bare `foo` and a bare `alpha::foo` coexist without either
/// being aliased onto the other.
#[tokio::test]
async fn coexisting_bare_paths_do_not_cross_alias() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("foo", Some("alpha"), "{}"),
            &insert_row_with_location("alpha::foo", Some("alpha"), "{}", "alpha::foo"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(
        alias_target(&store, "alpha::foo").await.is_none(),
        "the exact qualified id is already owned by a live row"
    );
    assert_eq!(
        alias_target(&store, "alpha::alpha::foo").await.as_deref(),
        Some("alpha::foo")
    );
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 2);
}

/// `#11`: a location-less bare row whose id begins with `"alpha::"` is
/// updated in place by a qualified re-ingest, and reads agree.
#[tokio::test]
async fn a_locationless_prefixed_bare_row_is_updated_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::bar",
            Some("alpha"),
            "{}",
            "",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    store
        .upsert(
            "alpha",
            "alpha::alpha::bar",
            vec![0.0; DIMS],
            row_payload("re-ingested"),
        )
        .await
        .expect("the qualified re-ingest lands");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 1);
    let (_, by_qualified) = store
        .get("alpha", "alpha::alpha::bar")
        .await
        .expect("qualified read")
        .expect("the read path resolves the same row");
    assert_eq!(by_qualified.content, "re-ingested");
    let (_, by_bare) = store
        .get("alpha", "alpha::bar")
        .await
        .expect("bare read")
        .expect("the row keeps its stored id");
    assert_eq!(by_bare.content, "re-ingested");
}

/// `#11`: a symbol row under a legacy bare path that begins with
/// `"alpha::"` carries the *prefix* as its location
/// (`id = "alpha::foo#fn_bar"`, `location = "alpha::foo"`), so a qualified
/// re-ingest lands on it instead of adding a duplicate, and the write turn
/// records the durable bridge for the reads that follow.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_symbol_under_a_prefixed_bare_path_is_updated_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_with_location("alpha::foo", Some("alpha"), "{}", "alpha::foo"),
            &insert_row_with_location("alpha::foo#fn_bar", Some("alpha"), "{}", "alpha::foo"),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    // Retire the migration alias so only the writer-turn fallback can
    // identify the row, exactly as for a bare path an older binary wrote
    // after `init` last built the alias table.
    let retire = format!(
        "MATCH (a:LegacyIdAlias {{canonical_id: '{}'}}) DELETE a",
        escape_ladybug_string("alpha::alpha::foo#fn_bar")
    );
    store
        .with_conn(move |conn| {
            conn.query(&retire)?;
            Ok(())
        })
        .await
        .expect("migration alias retired");
    store.invalidate_legacy_aliases();
    assert!(
        alias_target(&store, "alpha::alpha::foo#fn_bar")
            .await
            .is_none()
    );

    store
        .upsert(
            "alpha",
            "alpha::alpha::foo#fn_bar",
            vec![0.0; DIMS],
            row_payload("symbol update"),
        )
        .await
        .expect("the qualified symbol write lands");
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        2,
        "the write lands on the existing symbol row, not a duplicate"
    );
    let (_, by_qualified) = store
        .get("alpha", "alpha::alpha::foo#fn_bar")
        .await
        .expect("qualified read")
        .expect("the bridge resolves the same row");
    assert_eq!(by_qualified.content, "symbol update");
    let (_, by_stored) = store
        .get("alpha", "alpha::foo#fn_bar")
        .await
        .expect("stored-id read")
        .expect("the row keeps its stored id");
    assert_eq!(by_stored.content, "symbol update");
    assert_eq!(
        alias_target(&store, "alpha::alpha::foo#fn_bar")
            .await
            .as_deref(),
        Some("alpha::foo#fn_bar"),
        "the upsert turn records the durable bridge"
    );
}

/// `#11`: resolving a prefixed bare row in order to delete it must not
/// record a `LegacyIdAlias`; the alias would outlive the row it names and
/// every later qualified read would chase a missing id.
#[tokio::test]
async fn deleting_a_prefixed_bare_row_leaves_no_alias_behind() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "alpha::bar",
            Some("alpha"),
            "{}",
            "",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    // A location-less prefixed path is not aliased by migration, so the
    // delete itself has to resolve the stored row through the fallback.
    assert!(alias_target(&store, "alpha::alpha::bar").await.is_none());

    store
        .delete("alpha", "alpha::alpha::bar")
        .await
        .expect("the qualified delete resolves and removes the stored row");
    assert_eq!(count_memory(&store, "m.namespace = 'alpha'").await, 0);
    assert!(
        alias_target(&store, "alpha::alpha::bar").await.is_none(),
        "a delete must not persist an alias to the row it removed"
    );
}

/// `#11`: a bare `alpha::foo` coexists with the canonical row
/// `alpha::alpha::foo`. Migration suppresses the bare alias because the
/// canonical identity already has a live owner, so the prefixed fallback
/// must not divert a qualified read, write, or delete onto the bare row;
/// doing so would overwrite the bare row and leave the canonical row stale.
#[tokio::test]
async fn prefixed_bare_fallback_preserves_coexisting_canonical_owner_on_upsert_read_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_with_content("alpha::foo", Some("alpha"), "alpha::foo", "bare-content"),
            &insert_row_with_content(
                "alpha::alpha::foo",
                Some("alpha"),
                "alpha::foo",
                "canonical-content",
            ),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(
        alias_target(&store, "alpha::alpha::foo").await.is_none(),
        "the canonical owner suppresses the bare alias"
    );
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::alpha::foo")
            .await
            .expect("alias resolution"),
        None,
        "the fallback must not claim the bare row the canonical owner supersedes"
    );

    let (_, canonical) = store
        .get("alpha", "alpha::alpha::foo")
        .await
        .expect("canonical read")
        .expect("the canonical row is the qualified identity");
    assert_eq!(canonical.content, "canonical-content");

    store
        .upsert(
            "alpha",
            "alpha::alpha::foo",
            vec![0.0; DIMS],
            row_payload("updated-canonical"),
        )
        .await
        .expect("the canonical write lands");
    let (_, updated) = store
        .get("alpha", "alpha::alpha::foo")
        .await
        .expect("canonical read after update")
        .expect("the canonical row still resolves");
    assert_eq!(updated.content, "updated-canonical");
    let (_, bare) = store
        .get("alpha", "alpha::foo")
        .await
        .expect("bare read after update")
        .expect("the bare row is left in place");
    assert_eq!(
        bare.content, "bare-content",
        "the canonical write must not overwrite the coexisting bare row"
    );

    store
        .delete("alpha", "alpha::alpha::foo")
        .await
        .expect("the qualified delete removes the canonical row");
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        1,
        "only the canonical row is removed"
    );
    let (_, remaining) = store
        .get("alpha", "alpha::foo")
        .await
        .expect("bare read after delete")
        .expect("the bare row survives the canonical delete");
    assert_eq!(remaining.content, "bare-content");
}

/// `#11`: a bare `alpha::foo` coexists with the generation-scoped owner
/// `alpha::7::alpha::foo` of the same canonical identity. Migration
/// suppresses the bare alias here too, so the fallback must not divert a
/// scoped write onto the bare row.
#[tokio::test]
async fn prefixed_bare_fallback_preserves_coexisting_scoped_owner() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row_with_content("alpha::foo", Some("alpha"), "alpha::foo", "bare-content"),
            &insert_row_with_content(
                "alpha::7::alpha::foo",
                Some("alpha"),
                "alpha::foo",
                "scoped-content",
            ),
        ],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::alpha::foo")
            .await
            .expect("alias resolution"),
        None,
        "the scoped owner suppresses the bare alias for the canonical id"
    );
    assert_eq!(
        store
            .resolve_legacy_alias("alpha", "alpha::7::alpha::foo")
            .await
            .expect("scoped alias resolution"),
        None,
        "the scoped request names its own live row, never the bare fallback"
    );

    store
        .upsert(
            "alpha",
            "alpha::7::alpha::foo",
            vec![0.0; DIMS],
            row_payload("updated-scoped"),
        )
        .await
        .expect("the scoped write lands");
    let (_, scoped) = store
        .get("alpha", "alpha::7::alpha::foo")
        .await
        .expect("scoped read after update")
        .expect("the scoped row still resolves");
    assert_eq!(scoped.content, "updated-scoped");
    let (_, bare) = store
        .get("alpha", "alpha::foo")
        .await
        .expect("bare read after update")
        .expect("the bare row is left in place");
    assert_eq!(
        bare.content, "bare-content",
        "the scoped write must not overwrite the coexisting bare row"
    );
}

/// `#2`: a protected row whose namespace is still `NULL` still owns its id.
/// The in-turn collision check must treat a `NULL` namespace as a foreign
/// owner instead of silently relocating that row into the writing tenant.
#[tokio::test]
async fn upsert_refuses_a_null_namespace_row_that_owns_the_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row_with_location(
            "shared-id",
            None,
            r#"{"eligibility":"private"}"#,
            "shared-id",
        )],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert_eq!(
        stored_namespace(&store, "shared-id").await,
        None,
        "a protected import keeps its NULL namespace"
    );

    let error = store
        .upsert(
            "alpha",
            "shared-id",
            vec![0.0; DIMS],
            row_payload("must not relocate"),
        )
        .await
        .expect_err("a NULL-namespace row is a cross-namespace collision");
    assert!(
        format!("{error}").contains("cross-namespace id collision"),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        stored_namespace(&store, "shared-id").await,
        None,
        "the refused write left the namespace untouched"
    );
    assert_eq!(
            query_count(
                &store,
                "MATCH (m:Memory {id: 'shared-id'}) WHERE m.content = 'content-shared-id' RETURN count(m)"
                    .to_string()
            )
            .await,
            1,
            "the refused write left the row's content untouched"
        );
}
