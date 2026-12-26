use super::*;
use crate::store::ladybug::tests::common::{
    PROBE_SOURCE, publish_fixture_generation, retired_test_payload, seed_foreign_prefixed_row,
};
use serde_json::json;

/// Abort is namespace-scoped: a foreign row whose id happens to start with
/// the aborted prefix (a namespace containing the separator, a corrupt
/// import) is neither listed nor deleted.
#[tokio::test]
async fn abort_generation_scoped_to_namespace() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("abort.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    // The direct seed below does not create the namespace's table the
    // way `upsert` does, so the fixture states it explicitly.
    store.init("other").await.unwrap();
    let foreign_id = "gen::1::src/foreign.rs";
    seed_foreign_prefixed_row(
        &store,
        "other",
        foreign_id,
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;

    let generation = store.begin_generation("gen", "src").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("gen", generation, "src/a.rs");
    store
        .upsert(
            "gen",
            &staged_id,
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    let nodes = store.generation_nodes("gen", generation).await.unwrap();
    assert_eq!(nodes, vec![staged_id.clone()], "only this namespace's rows");

    store
        .abort_generation("gen", "src", generation)
        .await
        .unwrap();
    assert!(
        store.get("gen", &staged_id).await.unwrap().is_none(),
        "the staged row is discarded"
    );
    assert!(
        store.get("other", foreign_id).await.unwrap().is_some(),
        "a foreign row with the same id prefix survives the abort"
    );
}

/// The prune/delete API is namespace-scoped, like abort.
#[tokio::test]
async fn delete_generation_is_namespace_scoped() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("delete-gen.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let first = publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/a.rs", "first generation")],
    )
    .await;
    publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/a.rs", "second generation")],
    )
    .await;

    let foreign_id = crate::parser::ingest::generation_scoped_id("gen", first, "src/foreign.rs");
    // Seeded directly: the id names "gen" while the row lives in "other",
    // a historical spelling the public write gate refuses, and exactly
    // the decoy the scoping assertion below needs to stay robust against.
    store.init("other").await.unwrap();
    seed_foreign_prefixed_row(
        &store,
        "other",
        &foreign_id,
        &retired_test_payload("fact", "agent", json!({})),
    )
    .await;

    let deleted = store.delete_generation("gen", first).await.unwrap();
    assert!(deleted > 0, "the superseded generation is deleted");
    assert!(
        store
            .get(
                "gen",
                &crate::parser::ingest::generation_scoped_id("gen", first, "src/a.rs")
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store.get("other", &foreign_id).await.unwrap().is_some(),
        "a foreign row with the same prefix survives"
    );
}

/// An in-flight staged generation is not superseded: deleting it would
/// leave the ingest to publish a pointer onto deleted rows.
#[tokio::test]
async fn delete_generation_refuses_an_in_progress_staging_generation() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("staging-delete.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let staged = store.begin_generation("gen", PROBE_SOURCE).await.unwrap();
    let id = crate::parser::ingest::generation_scoped_id("gen", staged, "src/a.rs");
    store
        .upsert(
            "gen",
            &id,
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();

    let err = store.delete_generation("gen", staged).await.unwrap_err();
    assert!(
        err.to_string().contains("still staging"),
        "the refusal names the in-flight ingest: {err}"
    );
    assert!(
        store.get("gen", &id).await.unwrap().is_some(),
        "the staged rows survive"
    );
    store
        .abort_generation("gen", PROBE_SOURCE, staged)
        .await
        .unwrap();
}
