use super::*;
use crate::store::ladybug::tests::common::{
    PROBE_SOURCE, capped_test_store, generation_payload, publish_fixture_generation,
};
use serde_json::json;

/// Retention keeps the active generation and the one before it (the
/// rollback target), and prunes older history.
#[tokio::test]
async fn retention_keeps_active_and_previous() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("retention.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let mut generations = Vec::new();
    for content in ["first generation", "second generation", "third generation"] {
        generations.push(
            publish_fixture_generation(&store, "gen", PROBE_SOURCE, &[("src/a.rs", content)]).await,
        );
    }
    let id = |generation: u64| {
        crate::parser::ingest::generation_scoped_id("gen", generation, "src/a.rs")
    };

    let deleted = store.prune_generations("gen", 2).await.unwrap();
    assert!(deleted > 0, "the oldest generation has rows to prune");
    assert!(
        store
            .get("gen", &id(generations[0]))
            .await
            .unwrap()
            .is_none(),
        "the superseded generation is gone"
    );
    assert!(
        store
            .get("gen", &id(generations[1]))
            .await
            .unwrap()
            .is_some(),
        "the previous generation stays as the rollback target"
    );
    assert!(
        store
            .get("gen", &id(generations[2]))
            .await
            .unwrap()
            .is_some(),
        "the active generation stays"
    );
    assert_eq!(
        store.prune_generations("gen", 2).await.unwrap(),
        0,
        "a second prune has nothing older than the retained pair"
    );
}

/// Retention retains a staging generation even when newer generations push
/// it out of the newest-`keep` window.
#[tokio::test]
async fn retention_keeps_an_in_progress_generation() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("staging-retain.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    publish_fixture_generation(
        &store,
        "gen",
        "source-a",
        &[("src/a.rs", "source a generation one")],
    )
    .await;
    let staged = store.begin_generation("gen", "source-a").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("gen", staged, "src/a.rs");
    store
        .upsert(
            "gen",
            &staged_id,
            vec![0.0; 4],
            generation_payload("source a generation two", "source-a", json!({})),
        )
        .await
        .unwrap();
    // Push the staged generation out of the newest-two window.
    for (source, path) in [("source-b", "src/b.rs"), ("source-c", "src/c.rs")] {
        let generation = store.begin_generation("gen", source).await.unwrap();
        let id = crate::parser::ingest::generation_scoped_id("gen", generation, path);
        store
            .upsert(
                "gen",
                &id,
                vec![0.0; 4],
                generation_payload("other source", source, json!({})),
            )
            .await
            .unwrap();
        store
            .publish_generation("gen", source, generation)
            .await
            .unwrap();
    }

    let deleted = store.prune_generations("gen", 2).await.unwrap();
    assert_eq!(deleted, 0, "every generation here is active or staged");
    assert!(
        store.get("gen", &staged_id).await.unwrap().is_some(),
        "the staging generation is retained"
    );
    store
        .abort_generation("gen", "source-a", staged)
        .await
        .unwrap();
}

/// Two overlapping ingests of one source each hold a staging row; pruning
/// must protect both, not just the most recent marker.
#[tokio::test]
async fn retention_keeps_every_overlapping_staging_generation() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("overlap-staging.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();

    let first = store.begin_generation("gen", "source-a").await.unwrap();
    let second = store.begin_generation("gen", "source-a").await.unwrap();
    assert_ne!(first, second, "two ingests allocate different numbers");
    let mut staged_ids = Vec::new();
    for (generation, path) in [(first, "src/a1.rs"), (second, "src/a2.rs")] {
        let id = crate::parser::ingest::generation_scoped_id("gen", generation, path);
        store
            .upsert(
                "gen",
                &id,
                vec![0.0; 4],
                generation_payload("overlapping ingest", "source-a", json!({})),
            )
            .await
            .unwrap();
        staged_ids.push(id);
    }
    // Push both staging numbers out of the newest-two window.
    for (source, path) in [("source-b", "src/b.rs"), ("source-c", "src/c.rs")] {
        let generation = store.begin_generation("gen", source).await.unwrap();
        let id = crate::parser::ingest::generation_scoped_id("gen", generation, path);
        store
            .upsert(
                "gen",
                &id,
                vec![0.0; 4],
                generation_payload("other source", source, json!({})),
            )
            .await
            .unwrap();
        store
            .publish_generation("gen", source, generation)
            .await
            .unwrap();
    }

    assert_eq!(
        store.prune_generations("gen", 2).await.unwrap(),
        0,
        "every active/staging generation is retained"
    );
    for id in &staged_ids {
        assert!(
            store.get("gen", id).await.unwrap().is_some(),
            "overlapping staging generation survives: {id}"
        );
    }
    store
        .abort_generation("gen", "source-a", first)
        .await
        .unwrap();
    store
        .abort_generation("gen", "source-a", second)
        .await
        .unwrap();
}

/// An in-flight ingest reads the generation that was active when it began.
/// Protecting only its staging number would let a newer publish push that
/// base outside the window and prune rows carry-forward still needs.
#[tokio::test]
async fn retention_keeps_the_base_of_an_in_flight_ingest() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("staging-base.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let base = publish_fixture_generation(
        &store,
        "gen",
        "source-a",
        &[("src/a.rs", "base generation")],
    )
    .await;
    // A slow ingest stages generation 2 from base generation 1.
    let slow = store.begin_generation("gen", "source-a").await.unwrap();
    let slow_id = crate::parser::ingest::generation_scoped_id("gen", slow, "src/a.rs");
    store
        .upsert(
            "gen",
            &slow_id,
            vec![0.0; 4],
            generation_payload("slow ingest", "source-a", json!({})),
        )
        .await
        .unwrap();
    // Another ingest for the same source publishes 3 and then 4.
    publish_fixture_generation(&store, "gen", "source-a", &[("src/a.rs", "three")]).await;
    publish_fixture_generation(&store, "gen", "source-a", &[("src/a.rs", "four")]).await;

    assert_eq!(
        store.prune_generations("gen", 2).await.unwrap(),
        0,
        "the slow ingest's base and staging generation are retained"
    );
    assert!(
        store
            .get(
                "gen",
                &crate::parser::ingest::generation_scoped_id("gen", base, "src/a.rs")
            )
            .await
            .unwrap()
            .is_some(),
        "the base generation survives for carry-forward"
    );
    assert!(store.get("gen", &slow_id).await.unwrap().is_some());
    store
        .abort_generation("gen", "source-a", slow)
        .await
        .unwrap();
}

/// A marker left by a process that died between begin and publish/abort is
/// recovered after the TTL so its generation can be pruned again.
#[tokio::test]
async fn prune_recovers_abandoned_staging_markers() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("abandoned-staging.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let abandoned = store.begin_generation("gen", "source-a").await.unwrap();
    let abandoned_id = crate::parser::ingest::generation_scoped_id("gen", abandoned, "src/a.rs");
    store
        .upsert(
            "gen",
            &abandoned_id,
            vec![0.0; 4],
            generation_payload("abandoned ingest", "source-a", json!({})),
        )
        .await
        .unwrap();
    // Age the marker past the TTL, as a crash plus a day would.
    let aged = chrono::Utc::now().timestamp() - STAGING_TTL_SECS - 60;
    store
        .with_conn(move |conn| {
            conn.query(&format!(
                "MATCH (s:StagingGeneration) WHERE s.namespace = 'gen' SET s.created_at = {aged}"
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    // Push the abandoned number outside the newest-two window.
    for (source, path) in [("source-b", "src/b.rs"), ("source-c", "src/c.rs")] {
        let generation = store.begin_generation("gen", source).await.unwrap();
        let id = crate::parser::ingest::generation_scoped_id("gen", generation, path);
        store
            .upsert(
                "gen",
                &id,
                vec![0.0; 4],
                generation_payload("published", source, json!({})),
            )
            .await
            .unwrap();
        store
            .publish_generation("gen", source, generation)
            .await
            .unwrap();
    }

    assert!(
        store.prune_generations("gen", 2).await.unwrap() > 0,
        "the abandoned generation is pruned"
    );
    assert!(store.get("gen", &abandoned_id).await.unwrap().is_none());
    let remaining = store
        .with_conn(|conn| {
            let mut rows = conn
                .query("MATCH (s:StagingGeneration) WHERE s.namespace = 'gen' RETURN count(s)")?;
            Ok(rows
                .next()
                .map(|r| r.row_result())
                .transpose()?
                .map(|r| format!("{}", r[0]))
                .unwrap_or_default())
        })
        .await
        .unwrap();
    assert_eq!(remaining, "0", "the abandoned marker is removed");
}

/// Rollback is per source: a quiet source's previous generation can fall
/// outside the namespace-wide newest-two window and must still be kept.
#[tokio::test]
async fn retention_keeps_each_sources_previous_generation() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("per-source-prev.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();

    let a1 = publish_fixture_generation(
        &store,
        "gen",
        "source-a",
        &[("src/a.rs", "source a generation one")],
    )
    .await;
    publish_fixture_generation(
        &store,
        "gen",
        "source-b",
        &[("src/b.rs", "source b generation two")],
    )
    .await;
    // A publishes again: its previous generation is a1, which the
    // namespace-wide newest-two window would otherwise prune.
    publish_fixture_generation(
        &store,
        "gen",
        "source-a",
        &[("src/a.rs", "source a generation three")],
    )
    .await;

    let deleted = store.prune_generations("gen", 2).await.unwrap();
    assert_eq!(
        deleted, 0,
        "active and per-source previous generations are all retained"
    );
    assert!(
        store
            .get(
                "gen",
                &crate::parser::ingest::generation_scoped_id("gen", a1, "src/a.rs")
            )
            .await
            .unwrap()
            .is_some(),
        "source A's rollback target survives the namespace-wide window"
    );
}

/// An upgraded store has no recorded `previous_generation`. The prune
/// recovers each source's rollback target from the retained rows instead
/// of deleting history the first time it runs.
#[tokio::test]
async fn prune_backfills_previous_for_upgraded_stores() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("upgrade-prev.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let a1 = publish_fixture_generation(&store, "gen", "source-a", &[("src/a.rs", "a one")]).await;
    publish_fixture_generation(&store, "gen", "source-a", &[("src/a.rs", "a two")]).await;
    publish_fixture_generation(&store, "gen", "source-b", &[("src/b.rs", "b three")]).await;
    publish_fixture_generation(&store, "gen", "source-b", &[("src/b.rs", "b four")]).await;

    // The upgrade: the new column exists but is empty for every pointer.
    let pointers =
        "MATCH (g:IngestGeneration) WHERE g.namespace = 'gen' SET g.previous_generation = 0";
    store
        .with_conn(|conn| {
            conn.query(pointers)?;
            Ok(())
        })
        .await
        .unwrap();

    let deleted = store.prune_generations("gen", 2).await.unwrap();
    assert_eq!(
        deleted, 0,
        "the fallback retains source A's rollback target (generation {a1})"
    );
    assert!(
        store
            .get(
                "gen",
                &crate::parser::ingest::generation_scoped_id("gen", a1, "src/a.rs")
            )
            .await
            .unwrap()
            .is_some()
    );
}

/// PR #453 re-review: recording recovered rollback targets is itself a
/// growing write. With no headroom it must be refused with the cap-specific
/// error and leave the pointers untouched; essential recovery still works
/// on the full store, and the same backfill runs once headroom exists.
#[tokio::test]
async fn rollback_backfill_is_admitted_against_the_cap_without_blocking_recovery() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("backfill-cap.lbug");
    let seed = capped_test_store(&path, 0).await;
    seed.init("gen").await.unwrap();
    publish_fixture_generation(&seed, "gen", "source-a", &[("src/a.rs", "a one")]).await;
    let a2 = publish_fixture_generation(&seed, "gen", "source-a", &[("src/a.rs", "a two")]).await;
    // An upgraded store has the column but no recorded target.
    seed.with_conn(|conn| {
        conn.query(
            "MATCH (g:IngestGeneration) WHERE g.namespace = 'gen' SET g.previous_generation = 0",
        )?;
        Ok(())
    })
    .await
    .unwrap();
    drop(seed);

    async fn previous_values(store: &LadybugStore) -> Vec<u64> {
        store
                .with_conn(|conn| {
                    let rows = conn.query(
                        "MATCH (g:IngestGeneration) WHERE g.namespace = 'gen' RETURN g.previous_generation",
                    )?;
                    let mut values = Vec::new();
                    for row in rows {
                        let row = row.row_result()?;
                        values.push(format!("{}", row[0]).parse::<u64>().unwrap_or(0));
                    }
                    Ok(values)
                })
                .await
                .unwrap()
    }

    let full = current_store_bytes_at(&path);
    let capped = capped_test_store(&path, full).await;
    let err = capped
        .prune_generations("gen", 2)
        .await
        .expect_err("rollback backfill with no headroom must be refused");
    assert!(err.to_string().contains("STORE_FULL"), "{err}");
    let after = previous_values(&capped).await;
    assert!(
        after.iter().all(|value| *value == 0),
        "a refused backfill must land nothing: {after:?}"
    );

    // Required recovery stays possible on a store at its cap.
    capped
        .init("gen")
        .await
        .expect("idempotent schema recovery still works at the cap");
    capped
        .delete(
            "gen",
            &crate::parser::ingest::generation_scoped_id("gen", a2, "src/a.rs"),
        )
        .await
        .expect("single-id recovery delete still works at the cap");
    drop(capped);

    // With headroom the backfill is admitted and records the target.
    let with_room = capped_test_store(&path, full + 256 * 1024).await;
    with_room
        .prune_generations("gen", 2)
        .await
        .expect("rollback backfill admitted when headroom exists");
    let recorded = previous_values(&with_room).await;
    assert!(
        recorded.iter().any(|value| *value != 0),
        "the recovered rollback target must be persisted: {recorded:?}"
    );
}

/// Prune's delete rechecks the rollback target inside its own write turn;
/// the explicit delete API still permits an operator purge.
#[tokio::test]
async fn prune_rechecks_previous_targets_inside_the_write() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("recheck-prev.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let previous = publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/a.rs", "generation one")],
    )
    .await;
    publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/a.rs", "generation two")],
    )
    .await;
    let previous_id = crate::parser::ingest::generation_scoped_id("gen", previous, "src/a.rs");

    let err = store
        .delete_generation_protected("gen", previous)
        .await
        .expect_err("prune must not remove a rollback target");
    assert!(
        err.to_string().contains("rollback target"),
        "the refusal names the protected target: {err}"
    );
    assert!(
        store.get("gen", &previous_id).await.unwrap().is_some(),
        "the rollback target survives the protected delete"
    );

    assert!(
        store.delete_generation("gen", previous).await.unwrap() > 0,
        "the explicit delete API still purges a previous generation"
    );
    assert!(store.get("gen", &previous_id).await.unwrap().is_none());
}

/// The API documents and enforces the rollback constraint: the active
/// generation cannot be deleted, and the refusal names the rollback target.
#[tokio::test]
async fn rollback_constraint_documented() {
    let root = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(root.path().join("rollback.lbug"), 4).unwrap();
    store.init("gen").await.unwrap();
    let active = publish_fixture_generation(
        &store,
        "gen",
        PROBE_SOURCE,
        &[("src/a.rs", "only generation")],
    )
    .await;

    let err = store.delete_generation("gen", active).await.unwrap_err();
    let message = err.to_string();
    assert!(message.contains("active"), "{message}");
    assert!(
        message.contains("rollback target"),
        "the refusal states why the active generation is protected: {message}"
    );
    assert_eq!(
        store.active_generation("gen", PROBE_SOURCE).await.unwrap(),
        active,
        "the pointer is untouched"
    );
}
