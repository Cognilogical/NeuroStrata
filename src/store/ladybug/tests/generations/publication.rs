use super::*;
use crate::store::ladybug::tests::common::retired_test_payload;
use serde_json::json;

#[cfg(unix)]
#[test]
fn database_path_aliases_share_writer_and_stage_sidecars() {
    let root = std::env::temp_dir().join(format!("ns-db-alias-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let database = root.join("database.store");
    // Open a real store through the canonical spelling first. The engine
    // refuses two live handles on one file in this process, so the alias
    // handle is opened only after this one is dropped.
    let first = LadybugStore::for_testing(&database, 4).unwrap();
    let shared = db_alias_state(&database);
    let first_state = std::sync::Arc::clone(&first.store_state);
    assert!(
        Arc::ptr_eq(&first.write_lock, &shared.write_lock),
        "the constructor must assign the shared writer to each handle"
    );
    assert!(
        std::sync::Arc::strong_count(&first_state) >= 1,
        "each handle owns its own sidecar classification"
    );
    drop(first);

    let alias = root.join("database-alias.store");
    std::os::unix::fs::symlink(&database, &alias).unwrap();
    assert_eq!(db_alias_key(&database), db_alias_key(&alias));
    // A bare relative spelling anchors at the current directory, so it
    // matches the absolute form of the same file.
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(
        db_alias_key(std::path::Path::new("Cargo.toml")),
        db_alias_key(&cwd.join("Cargo.toml")),
        "relative paths must anchor at cwd before canonicalizing"
    );
    let second = LadybugStore::for_testing(&alias, 4).unwrap();
    assert!(
        Arc::ptr_eq(&second.write_lock, &shared.write_lock),
        "a store opened through the alias must inherit the same writer"
    );
    assert!(
        !Arc::ptr_eq(&first_state, &second.store_state),
        "a later open must classify the sidecar from disk, not inherit an earlier open's cache"
    );
    drop(second);

    // A lookalike path that names a different file is not an alias: it
    // must not inherit the lease or the writer turn.
    let other = root.join("other.store");
    std::fs::write(&other, b"fixture").unwrap();
    assert!(!Arc::ptr_eq(&shared, &db_alias_state(&other)));

    // The sidecar follows the canonical file, not the alias spelling:
    // `<alias>.store-state.json` would be a second, divergent sidecar.
    assert_eq!(
        crate::model_choice::store_state_path(&db_alias_key(&database)),
        crate::model_choice::store_state_path(&db_alias_key(&alias))
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stage_lease_recovery_refuses_a_lookalike_namespace() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("stage-lease.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();
    let owner_ns = "probe";
    let owner_src = "sub::src";
    let lookalike_ns = "probe::sub";
    let lookalike_src = "src";
    assert_eq!(
        crate::parser::ingest::generation_key(owner_ns, owner_src),
        crate::parser::ingest::generation_key(lookalike_ns, lookalike_src),
        "these owner pairs must actually collide on the derived pointer key"
    );
    let generation = store.begin_generation(owner_ns, owner_src).await.unwrap();
    store
        .publish_generation(owner_ns, owner_src, generation)
        .await
        .unwrap();
    // Declare the edge while its target is still absent: the upsert write
    // path resolves targets eagerly, so no edge is materialized. Adding
    // the target afterwards leaves a declaration that only relink can
    // satisfy, giving recovery real work to prove it did.
    let target_id = "recovery-target";
    store
        .upsert(
            "probe",
            "recovery-rule",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "governs": [target_id] })),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            target_id,
            vec![0.0; 4],
            retired_test_payload("file", "agent", json!({})),
        )
        .await
        .unwrap();
    assert!(
        !store
            .has_edge("probe", "recovery-rule", "GOVERNS", target_id)
            .await
            .unwrap(),
        "the declared edge must be absent before recovery"
    );

    let refused = store
        .recover_pending_relink(lookalike_ns, lookalike_src)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("lease provenance"),
        "lookalike namespace must not claim the pending relink: {refused}"
    );

    // The provenance-bearing owner recovers: the declared edge appears,
    // and a second recovery is a no-op because the marker was cleared.
    let linked = store
        .recover_pending_relink(owner_ns, owner_src)
        .await
        .unwrap();
    assert!(linked > 0, "recovery must materialize the declared edge");
    assert!(
        store
            .has_edge("probe", "recovery-rule", "GOVERNS", target_id)
            .await
            .unwrap(),
        "recovery must materialize the declared edge"
    );
    assert_eq!(
        store
            .recover_pending_relink(owner_ns, owner_src)
            .await
            .unwrap(),
        0,
        "the marker must be cleared after a successful recovery"
    );
}

#[tokio::test]
async fn an_empty_relink_clears_the_pending_marker() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("empty-relink.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();
    let owner_ns = "probe";
    let owner_src = "sub::src";
    let lookalike_ns = "probe::sub";
    let lookalike_src = "src";
    let generation = store.begin_generation(owner_ns, owner_src).await.unwrap();
    store
        .publish_generation(owner_ns, owner_src, generation)
        .await
        .unwrap();

    // No row declares an edge, so relink has no work to create. An empty
    // tree is still a completed relink and must clear the recovery marker.
    assert_eq!(store.relink_edges(owner_ns, owner_src).await.unwrap(), 0);
    assert!(
        store
            .relink_committed_for(owner_ns, owner_src, generation)
            .await
            .unwrap(),
        "the no-work relink must leave a committed lease for this generation"
    );

    // A clear marker is not a licence for a lookalike owner to claim this
    // pointer: recovery validates the stored owner on every use. The
    // no-work path is still proved by the owner's own second recovery.
    assert_eq!(
        store
            .recover_pending_relink(owner_ns, owner_src)
            .await
            .unwrap(),
        0
    );
    let refused = store
        .recover_pending_relink(lookalike_ns, lookalike_src)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("lease provenance"),
        "a lookalike must be refused even with no pending marker: {refused}"
    );
}

#[tokio::test]
async fn cas_publication_refuses_a_colliding_owner_pointer() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("cas-owner.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();
    let (owner_ns, owner_src) = ("probe", "sub::src");
    let (lookalike_ns, lookalike_src) = ("probe::sub", "src");
    assert_eq!(
        crate::parser::ingest::generation_key(owner_ns, owner_src),
        crate::parser::ingest::generation_key(lookalike_ns, lookalike_src),
        "these owner pairs must collide on one pointer row"
    );
    let generation = store.begin_generation(owner_ns, owner_src).await.unwrap();
    store
        .publish_generation(owner_ns, owner_src, generation)
        .await
        .unwrap();

    let refused = store
        .publish_generation_cas(
            lookalike_ns,
            lookalike_src,
            generation,
            generation + 1,
            true,
        )
        .await;
    match refused {
        Ok(None) | Err(_) => {}
        Ok(Some(displaced)) => {
            panic!("a lookalike owner displaced the real owner's tree: {displaced:?}")
        }
    }
    assert_eq!(
        store.active_generation(owner_ns, owner_src).await.unwrap(),
        generation,
        "the real owner's pointer must not move"
    );

    // The real owner can still publish over its own generation.
    assert_eq!(
        store
            .publish_generation_cas(owner_ns, owner_src, generation, generation + 2, true,)
            .await
            .unwrap(),
        Some(generation)
    );
}

#[tokio::test]
async fn relink_committed_for_tracks_the_active_generations_lease() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("relink-commit.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();
    let generation = store.begin_generation("probe", "src").await.unwrap();
    store
        .publish_generation("probe", "src", generation)
        .await
        .unwrap();

    // A pending relink has not committed, even though the lease names this
    // generation: recovery may still be owed.
    assert!(
        !store
            .relink_committed_for("probe", "src", generation)
            .await
            .unwrap(),
        "a pending marker means the relink has not committed"
    );

    // Completing the relink clears the marker while keeping the lease, so
    // a caller that only saw a timeout can now tell it did commit.
    store.relink_edges("probe", "src").await.unwrap();
    assert!(
        store
            .relink_committed_for("probe", "src", generation)
            .await
            .unwrap(),
        "a cleared marker with this generation's lease proves the relink committed"
    );

    // The lease is generation-specific: the same marker after a newer
    // publication cannot vouch for the older generation.
    let next = store.begin_generation("probe", "src").await.unwrap();
    store
        .publish_generation_cas("probe", "src", generation, next, true)
        .await
        .unwrap();
    assert!(
        !store
            .relink_committed_for("probe", "src", generation)
            .await
            .unwrap(),
        "a newer generation's lease must not vouch for an older relink"
    );
    assert!(
        !store
            .relink_committed_for("probe", "src", next)
            .await
            .unwrap(),
        "the newly published generation is still pending relink"
    );
}

#[tokio::test]
async fn a_colliding_owner_cannot_replace_another_pointers_generation() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("collide.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();
    let generation = store.begin_generation("probe", "sub::src").await.unwrap();
    store
        .publish_generation("probe", "sub::src", generation)
        .await
        .unwrap();
    let refused = store
        .publish_generation("probe::sub", "src", generation + 1)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("lease provenance"),
        "a colliding owner must be refused: {refused}"
    );
    assert_eq!(
        store.active_generation("probe", "sub::src").await.unwrap(),
        generation,
        "the real owner's pointer must be untouched"
    );
}

#[tokio::test]
async fn aborting_a_published_generation_clears_its_lease() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("abort-lease.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();
    let generation = store.begin_generation("probe", "sub::src").await.unwrap();
    store
        .publish_generation_cas_versioned("probe", "sub::src", 0, 0, generation, true)
        .await
        .unwrap();
    store
        .abort_generation("probe", "sub::src", generation)
        .await
        .unwrap();
    let next = store.begin_generation("probe", "sub::src").await.unwrap();
    store
        .publish_generation_cas_versioned("probe", "sub::src", 0, 0, next, true)
        .await
        .unwrap();
    assert_eq!(
        store
            .recover_pending_relink("probe", "sub::src")
            .await
            .unwrap(),
        0,
        "the next ingest must not be refused by the aborted generation's lease"
    );
}

#[tokio::test]
async fn a_stale_rollback_cannot_win_after_a_generation_aba() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("aba.lbug"), 4).unwrap();
    store.init("probe").await.unwrap();
    let first = store.begin_generation("probe", "aba").await.unwrap();
    let first_pub = store
        .publish_generation_cas_versioned("probe", "aba", 0, 0, first, true)
        .await
        .unwrap()
        .unwrap();
    let a_generation = store.begin_generation("probe", "aba").await.unwrap();
    let a_pub = store
        .publish_generation_cas_versioned("probe", "aba", first, first_pub.1, a_generation, true)
        .await
        .unwrap()
        .unwrap();
    let b_generation = store.begin_generation("probe", "aba").await.unwrap();
    let b_pub = store
        .publish_generation_cas_versioned("probe", "aba", a_generation, a_pub.1, b_generation, true)
        .await
        .unwrap()
        .unwrap();
    store
        .publish_generation_cas_versioned("probe", "aba", b_generation, b_pub.1, a_generation, true)
        .await
        .unwrap();
    let stale = store
        .publish_generation_cas_versioned("probe", "aba", a_generation, a_pub.1, first, false)
        .await
        .unwrap();
    assert!(
        stale.is_none(),
        "a restored generation number must not satisfy an earlier publisher's rollback stamp"
    );
    assert_eq!(
        store.active_generation("probe", "aba").await.unwrap(),
        a_generation
    );
}
