use super::*;
use crate::store::ladybug::tests::common::{
    DIMS, FaultGuard, alias_target, query_count, row_payload, seed_legacy_row, stored_int,
    stored_metadata, stored_namespace,
};

/// #10: replaying a stale publication marker must never roll the pointer
/// back from a newer active generation.
#[tokio::test]
async fn a_stale_publication_marker_never_rolls_back_a_newer_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();

    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();

    seed_legacy_row(&store, "src/keep.rs", "alpha").await;
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/keep.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second keep"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, second)
        .await
        .unwrap();
    assert_eq!(
        alias_target(&store, "alpha::src/keep.rs").await.as_deref(),
        Some(second_row.as_str())
    );

    let marker = publication_marker_id("alpha", source, first);
    let staging = format!(
        "{}::{}",
        crate::parser::ingest::generation_key("alpha", source),
        first
    );
    let seed_conn = marker.clone();
    let staging_seed = staging.clone();
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "CREATE (:{PUBLICATION_STATE_TABLE} {{id: '{}', namespace: 'alpha', source_key: 'source-a', generation: {first}, phase: 'reconciling'}})",
                    escape_ladybug_string(&seed_conn)
                ))?;
                conn.query(&format!(
                    "CREATE (:StagingGeneration {{id: '{}', namespace: 'alpha', source_key: 'source-a', generation: {first}, base_generation: 0, created_at: {}}})",
                    escape_ladybug_string(&staging_seed),
                    chrono::Utc::now().timestamp()
                ))?;
                Ok(())
            })
            .await
            .unwrap();

    drop(store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();

    assert_eq!(
        stored_int(
            &store,
            format!(
                "MATCH (g:IngestGeneration {{id: '{}'}}) RETURN g.active_generation",
                escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source))
            ),
            0
        )
        .await,
        Some(second as i64),
        "the newer generation stays active"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/keep.rs").await.as_deref(),
        Some(second_row.as_str()),
        "the newer generation's alias is untouched"
    );
    assert_eq!(
        query_count(
            &store,
            format!(
                "MATCH (p:{PUBLICATION_STATE_TABLE} {{id: '{}'}}) RETURN count(p)",
                escape_ladybug_string(&marker)
            )
        )
        .await,
        0,
        "the stale marker is removed"
    );
    assert_eq!(
        query_count(
            &store,
            format!(
                "MATCH (s:StagingGeneration {{id: '{}'}}) RETURN count(s)",
                escape_ladybug_string(&staging)
            )
        )
        .await,
        0,
        "the stale staging row is removed"
    );
}

/// `#M1`: a `rolled_back` marker whose generation is still active violates
/// the atomic rollback invariant, so the open fails closed instead of
/// silently clearing the marker.
#[tokio::test]
async fn a_rolled_back_marker_over_the_active_generation_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", source, first)
        .await
        .unwrap();
    let marker = publication_marker_id("alpha", source, first);
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "CREATE (:{PUBLICATION_STATE_TABLE} {{id: '{}', namespace: 'alpha', source_key: 'source-a', generation: {first}, phase: 'rolled_back'}})",
                    escape_ladybug_string(&marker)
                ))?;
                Ok(())
            })
            .await
            .unwrap();

    drop(store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    let error = store
        .init("alpha")
        .await
        .expect_err("the invariant violation fails closed");
    assert!(
        error.to_string().contains("rolled_back"),
        "unexpected error: {error}"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        1,
        "the marker is retained, never silently cleared"
    );
}

/// Recommended #1: the journal restores a NULL metadata property as NULL,
/// never as an empty string, when a publication rolls back.
#[tokio::test]
async fn a_publication_rollback_restores_a_null_bare_metadata_as_null() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    // A legacy bare row that carries no metadata property at all.
    store
            .with_conn(|conn| {
                conn.query(&format!(
                    "CREATE (:Memory {{id: 'src/n.rs', namespace: 'alpha', content: 'legacy', user_id: 'u', memory_type: 'file', agent_name: 'x', location: 'src/n.rs', location_lines: '', embedding: [{}]}})",
                    ["0.0"; DIMS].join(",")
                ))?;
                Ok(())
            })
            .await
            .unwrap();
    assert_eq!(
        stored_metadata(&store, "src/n.rs").await,
        None,
        "the fixture starts with a NULL metadata property"
    );
    let staged = crate::parser::ingest::generation_scoped_id("alpha", first, "src/n.rs");
    store
        .upsert("alpha", &staged, vec![0.0; DIMS], row_payload("staged"))
        .await
        .unwrap();
    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::PublicationReconcile]);
    store
        .publish_generation("alpha", source, first)
        .await
        .expect_err("the reconciliation fails");
    drop(_faults);
    assert_eq!(
        stored_namespace(&store, "src/n.rs").await.as_deref(),
        Some("alpha"),
        "the quarantined bare row is restored"
    );
    assert_eq!(
        stored_metadata(&store, "src/n.rs").await,
        None,
        "a NULL metadata property is restored as NULL, not an empty string"
    );
}

/// Recommended #3: multiple pending markers for one source replay in
/// ascending generation order, so each builds on the one before it.
#[tokio::test]
async fn multiple_pending_markers_replay_in_ascending_generation_order() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("generations.lbug");
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let source = "source-a";
    let first = store.begin_generation("alpha", source).await.unwrap();
    let first_row = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    store
        .upsert(
            "alpha",
            &first_row,
            vec![0.0; DIMS],
            row_payload("first generation"),
        )
        .await
        .unwrap();
    let second = store.begin_generation("alpha", source).await.unwrap();
    let second_row = crate::parser::ingest::generation_scoped_id("alpha", second, "src/b.rs");
    store
        .upsert(
            "alpha",
            &second_row,
            vec![0.0; DIMS],
            row_payload("second generation"),
        )
        .await
        .unwrap();
    // Both publications are pending, and neither staging row has been
    // cleared: recovery must replay them oldest first.
    let markers: Vec<String> = [first, second]
        .iter()
        .map(|generation| publication_marker_id("alpha", source, *generation))
        .collect();
    store
            .with_conn(move |conn| {
                ensure_publication_state(conn)?;
                for (index, marker) in markers.iter().enumerate() {
                    let generation = [first, second][index];
                    conn.query(&format!(
                        "CREATE (:{PUBLICATION_STATE_TABLE} {{id: '{}', namespace: 'alpha', source_key: 'source-a', generation: {generation}, phase: 'reconciling'}})",
                        escape_ladybug_string(marker)
                    ))?;
                }
                Ok(())
            })
            .await
            .unwrap();

    drop(store);
    let store = LadybugStore::for_testing(&db, DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let pointer = escape_ladybug_string(&crate::parser::ingest::generation_key("alpha", source));
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.active_generation"),
            0
        )
        .await,
        Some(second as i64),
        "the newest pending generation ends up active"
    );
    assert_eq!(
        stored_int(
            &store,
            format!("MATCH (g:IngestGeneration {{id: '{pointer}'}}) RETURN g.previous_generation"),
            0
        )
        .await,
        Some(first as i64),
        "the previous pointer proves the markers replayed oldest first"
    );
    assert_eq!(
        query_count(
            &store,
            format!("MATCH (p:{PUBLICATION_STATE_TABLE}) RETURN count(p)")
        )
        .await,
        0
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:StagingGeneration) RETURN count(s)".to_string()
        )
        .await,
        0
    );
}
