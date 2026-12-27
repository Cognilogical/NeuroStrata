use super::*;
use crate::store::ladybug::tests::common::{
    alias_target, count_memory, insert_row, memory_ddl, open, row_payload, seed, seed_legacy_row,
    FaultGuard, DIMS,
};

/// Fix 1 (`#408`): a staged generation's upsert keeps its generation-scoped
/// id even when the logical path was written by an older binary as a bare
/// id. Rewriting it to the live bare row would let `abort_generation` leave
/// the mutation behind, so the staged row must be its own row.
#[tokio::test]
async fn a_staged_generation_upsert_leaves_the_legacy_bare_row_untouched() {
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
        Some("src/main.rs"),
        "the migration records the legacy row's canonical identity"
    );

    let generation = store.begin_generation("alpha", "docs").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("staged write"),
        )
        .await
        .expect("a staged upsert lands");

    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a staged write must not mutate the live legacy bare row"
    );
    assert!(
        store
            .get("alpha", &staged_id)
            .await
            .expect("staged lookup")
            .is_some(),
        "the staged row keeps its generation-scoped id"
    );

    store
        .abort_generation("alpha", "docs", generation)
        .await
        .expect("abort discards the staged generation");
    assert!(
        store
            .get("alpha", &staged_id)
            .await
            .expect("post-abort lookup")
            .is_none(),
        "abort removes the staged row"
    );
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup after abort")
        .expect("the legacy row survives the abort");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "the live bare row is untouched by the whole staged cycle"
    );
}

/// Fix 2 (`#451`): a `begin_generation` that lands after the pre-turn alias
/// resolution must not let that stale alias divert a staged write onto the
/// live bare row. The writer turn re-reads the marker and pins the scoped
/// id.
#[tokio::test]
async fn a_staging_marker_appearing_after_alias_resolution_keeps_the_scoped_id() {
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
        Some("src/main.rs"),
        "the pre-turn lookup resolves the legacy alias"
    );

    let generation = 1;
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    let _faults = FaultGuard::arm(
        &store,
        &[fault_injection::Fault::StagingMarkerAfterAliasMatch],
    );
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("staged after race"),
        )
        .await
        .expect("the writer turn sees the fresh marker");

    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a marker that appeared after the alias lookup must not let the write"
    );
    let (_, staged) = store
        .get("alpha", &staged_id)
        .await
        .expect("staged lookup")
        .expect("the staged row keeps its scoped id");
    assert_eq!(staged.content, "staged after race");
}

/// Fix 2 (`#451`): a publication that repoints the alias after the caller
/// already read the old mapping must not send the write to the archived
/// bare row. The writer turn re-reads the alias and targets the new row.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_publication_repointing_the_alias_mid_upsert_writes_to_the_new_target() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store.begin_generation("alpha", "docs").await.unwrap();
    let scoped_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert(
            "alpha",
            &scoped_id,
            vec![0.0; DIMS],
            row_payload("published"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", "docs", generation)
        .await
        .unwrap();
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some(scoped_id.as_str()),
        "the publication repoints the alias at its own row"
    );

    // Simulate the racing upsert having already read the pre-publication
    // mapping (bare -> row) before its writer turn began.
    store
        .legacy_aliases
        .write()
        .unwrap()
        .insert("alpha::src/main.rs".to_string(), "src/main.rs".to_string());
    store.legacy_alias_epoch_loaded.store(
        store
            .legacy_alias_epoch
            .load(std::sync::atomic::Ordering::Acquire),
        std::sync::atomic::Ordering::Release,
    );
    store
        .legacy_aliases_loaded
        .store(true, std::sync::atomic::Ordering::Release);

    store
        .upsert(
            "alpha",
            "alpha::src/main.rs",
            vec![0.0; DIMS],
            row_payload("after race"),
        )
        .await
        .expect("the write turn re-reads the repointed alias");
    let (_, published) = store
        .get("alpha", &scoped_id)
        .await
        .expect("published row lookup")
        .expect("the published row is the new target");
    assert_eq!(
        published.content, "after race",
        "the write must land on the repointed target, not the stale one"
    );
    assert_eq!(
        count_memory(&store, "m.id = 'src/main.rs' AND m.namespace = 'alpha'").await,
        0,
        "the archived bare row is not recreated in the live namespace"
    );
}

/// Fix 2 (`#451`): the finalized write id gets one authoritative ownership
/// check. An alias that points at another namespace's row must be refused
/// at write time even though neither the raw nor canonical spelling exists
/// here.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_foreign_owned_alias_target_is_refused_at_write_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(dir.path().join("legacy.lbug"), DIMS).unwrap();
    store.init("alpha").await.unwrap();
    // The foreign row is written straight into the engine after the store
    // opened: a current-binary `upsert` refuses this spelling, and the
    // post-init schema has no `embedding`/`name` columns for it.
    seed_legacy_row(&store, "src/x.rs", "beta").await;
    store
            .with_conn(move |conn| {
                // `init` only creates this table on the legacy-migration path
                // (`migrate_legacy_store`), which a fresh store skips when it
                // creates `Memory` itself, so the fixture owns the DDL here.
                conn.query(
                    "CREATE NODE TABLE LegacyIdAlias (id STRING, namespace STRING, canonical_id STRING, PRIMARY KEY (canonical_id))",
                )?;
                conn.query(
                    "CREATE (:LegacyIdAlias {id: 'src/x.rs', namespace: 'alpha', canonical_id: 'alpha::src/x.rs'})",
                )?;
                Ok(())
            })
            .await
            .unwrap();
    store.invalidate_legacy_aliases();

    let error = store
        .upsert(
            "alpha",
            "alpha::src/x.rs",
            vec![0.0; DIMS],
            row_payload("foreign target"),
        )
        .await
        .expect_err("an alias into another namespace must be refused");
    assert!(
        error.to_string().contains("belongs to namespace 'beta'"),
        "unexpected error: {error}"
    );
    assert!(
        store
            .get("alpha", "alpha::src/x.rs")
            .await
            .unwrap()
            .is_none(),
        "a refused write must land nothing in this namespace"
    );
    let (_, beta) = store
        .get("beta", "src/x.rs")
        .await
        .unwrap()
        .expect("the foreign row is untouched");
    assert_eq!(beta.content, "content-src/x.rs");
}

/// A legacy identity bridge follows the generation that owns the path
/// now: gen 1 archives the bare row and repoints the qualified id at
/// itself, and a gen 2 re-ingest of the same path must repoint the
/// bridge again — never leave it frozen on a superseded generation.
#[tokio::test]
async fn a_superseded_legacy_id_repoints_to_each_new_generation() {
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
        Some("src/main.rs"),
        "the migration records the legacy row's canonical identity"
    );

    let first = store.begin_generation("alpha", "docs").await.unwrap();
    let first_id = crate::parser::ingest::generation_scoped_id("alpha", first, "src/main.rs");
    store
        .upsert("alpha", &first_id, vec![0.0; DIMS], row_payload("gen one"))
        .await
        .expect("stage gen 1");
    store
        .publish_generation("alpha", "docs", first)
        .await
        .expect("publish gen 1");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some(first_id.as_str()),
        "the bridge follows the generation that archived the bare row"
    );
    let (_, via_alias) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified read")
        .expect("gen 1 row found through the bridge");
    assert_eq!(via_alias.content, "gen one");

    let second = store.begin_generation("alpha", "docs").await.unwrap();
    let second_id = crate::parser::ingest::generation_scoped_id("alpha", second, "src/main.rs");
    store
        .upsert("alpha", &second_id, vec![0.0; DIMS], row_payload("gen two"))
        .await
        .expect("stage gen 2");
    store
        .publish_generation("alpha", "docs", second)
        .await
        .expect("publish gen 2");
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some(second_id.as_str()),
        "each new generation repoints the legacy bridge at its own row"
    );
    let (_, via_alias) = store
        .get("alpha", "alpha::src/main.rs")
        .await
        .expect("qualified read")
        .expect("gen 2 row found through the bridge");
    assert_eq!(via_alias.content, "gen two");
}

/// A publication in a store no legacy bare row ever touched must not
/// fabricate an identity bridge: the staged row's own scoped id is the
/// identity, and a path-level alias would redirect live-generation reads
/// and foreign-surface writes onto it.
#[tokio::test]
async fn a_modern_publication_records_no_alias_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fresh.lbug");
    seed(&db, &memory_ddl("id"), &[]);

    let store = open(&db);
    store.init("alpha").await.expect("store opens");
    let generation = store.begin_generation("alpha", "docs").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("fresh write"),
        )
        .await
        .expect("stage the row");
    store
        .publish_generation("alpha", "docs", generation)
        .await
        .expect("publish");

    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await,
        None,
        "no legacy bare row existed, so no bridge is fabricated for the path"
    );
    let evidence_id = staged_id.clone();
    let fabricated_evidence = store
        .with_conn(move |conn| quarantined_superseded_row_exists(conn, generation, &evidence_id))
        .await
        .expect("quarantine evidence query");
    assert!(
        !fabricated_evidence,
        "a staged row with no legacy bare predecessor leaves no quarantine evidence"
    );
    assert!(
        store
            .get("alpha", &staged_id)
            .await
            .expect("staged lookup")
            .is_some(),
        "the row keeps its own generation-scoped identity"
    );
}

#[tokio::test]
async fn an_aborted_scoped_id_never_rewrites_the_live_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );
    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store
        .begin_generation("alpha", "src")
        .await
        .expect("generation begins");
    store
        .abort_generation("alpha", "src", generation)
        .await
        .expect("generation aborts");
    let stale = format!("alpha::{generation}::src/main.rs");
    store
        .upsert("alpha", &stale, vec![0.0; DIMS], row_payload("stale"))
        .await
        .expect("the stale retry is isolated");
    let (_, payload) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("live lookup")
        .expect("live row exists");
    assert_eq!(payload.content, "content-src/main.rs");
}
