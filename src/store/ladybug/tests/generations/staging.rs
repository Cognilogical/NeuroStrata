use super::*;
use crate::store::ladybug::tests::common::{
    DIMS, FaultGuard, alias_target, count_memory, insert_row, memory_ddl, open, query_count,
    row_payload, seed,
};
use crate::store::ladybug::tests::generations::support::{generation_closed, generation_table_ddl};

/// An expired marker is not an in-flight generation: its scoped write must
/// be rejected instead of falling through to the live legacy row.
#[tokio::test]
async fn an_expired_staging_marker_rejects_a_generation_scoped_write() {
    let dir = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(dir.path().join("staging.lbug"), DIMS).unwrap();
    store.init("alpha").await.unwrap();
    let generation = store.begin_generation("alpha", "source-a").await.unwrap();
    let id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/a.rs");
    let aged = chrono::Utc::now().timestamp() - STAGING_TTL_SECS - 60;
    store
            .with_conn(move |conn| {
                conn.query(&format!(
                    "MATCH (s:StagingGeneration) WHERE s.generation = {generation} SET s.created_at = {aged}"
                ))?;
                Ok(())
            })
            .await
            .unwrap();

    let error = store
        .upsert("alpha", &id, vec![0.0; DIMS], row_payload("too late"))
        .await
        .expect_err("an expired staging marker rejects the write");
    assert!(
        error.to_string().contains("expired"),
        "unexpected error: {error}"
    );
}

/// `#6`: a `begin_generation` that lands after the pre-turn alias lookup
/// must not redirect the write onto the live legacy row. The fresh staging
/// marker keeps the generation-scoped `requested_id`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_staging_marker_keeps_the_generation_scoped_requested_id() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("aliasrace"), "{}")],
    );

    let store = std::sync::Arc::new(open(&db));
    store.init("aliasrace").await.expect("legacy store opens");
    assert_eq!(
        alias_target(&store, "aliasrace::src/main.rs")
            .await
            .as_deref(),
        Some("src/main.rs")
    );

    let guard = alias_race_hook::arm("aliasrace");
    let writer = {
        let store = std::sync::Arc::clone(&store);
        tokio::spawn(async move {
            store
                .upsert(
                    "aliasrace",
                    "aliasrace::1::src/main.rs",
                    vec![0.0; DIMS],
                    row_payload("staged write"),
                )
                .await
        })
    };
    alias_race_hook::wait_until_arrived();

    let generation = store
        .begin_generation("aliasrace", "source-a")
        .await
        .expect("generation begins after the alias lookup");
    assert_eq!(generation, 1);
    drop(guard);

    tokio::time::timeout(std::time::Duration::from_secs(60), writer)
        .await
        .expect("the paused upsert resumes")
        .expect("writer task")
        .expect("the staged upsert lands");

    let (_, staged) = store
        .get("aliasrace", "aliasrace::1::src/main.rs")
        .await
        .expect("staged lookup")
        .expect("the staged row exists");
    assert_eq!(staged.content, "staged write");
    let (_, bare) = store
        .get("aliasrace", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row still exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a fresh marker must keep the write on its scoped id"
    );
    assert_eq!(count_memory(&store, "m.namespace = 'aliasrace'").await, 2);

    store
        .abort_generation("aliasrace", "source-a", generation)
        .await
        .expect("the generation aborts");
    assert!(
        store
            .get("aliasrace", "aliasrace::1::src/main.rs")
            .await
            .expect("staged lookup after abort")
            .is_none()
    );
    let (_, bare) = store
        .get("aliasrace", "src/main.rs")
        .await
        .expect("bare lookup after abort")
        .expect("the legacy row survives the abort");
    assert_eq!(bare.content, "content-src/main.rs");
}

/// `#12`: an aborted generation remains durably closed, so a retried scoped
/// write never falls through the legacy alias.
#[tokio::test]
async fn an_aborted_generation_is_closed_for_a_retried_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store.begin_generation("alpha", "source-a").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert("alpha", &staged_id, vec![0.0; DIMS], row_payload("staged"))
        .await
        .expect("the staged write lands");
    store
        .abort_generation("alpha", "source-a", generation)
        .await
        .expect("the generation aborts");
    assert!(generation_closed(&store, "alpha", generation).await);

    store
        .upsert("alpha", &staged_id, vec![0.0; DIMS], row_payload("retried"))
        .await
        .expect("the retried write lands");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "an aborted generation must not mutate the live bare row"
    );
}

/// `#12`: a source-keyed pointer row alone proves the generation was
/// allocated, even without the namespace counter row.
#[tokio::test]
async fn a_source_keyed_only_pointer_marks_the_generation_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let source_row = "CREATE (:IngestGeneration {id: 'alpha::source-a', namespace: 'alpha', source_key: 'source-a', active_generation: 0, counter: 1})".to_string();
    let memory_ddl_string = memory_ddl("id");
    let legacy_row = insert_row("src/main.rs", Some("alpha"), "{}");
    let statements = vec![
        memory_ddl_string.as_str(),
        legacy_row.as_str(),
        source_row.as_str(),
    ];
    seed(&db, generation_table_ddl(), &statements);

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    assert!(generation_closed(&store, "alpha", 1).await);
    assert!(!generation_closed(&store, "alpha", 2).await);

    store
        .upsert(
            "alpha",
            "alpha::1::src/main.rs",
            vec![0.0; DIMS],
            row_payload("retried"),
        )
        .await
        .expect("the retried write lands");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a closed generation must not overwrite the bare row"
    );
}

/// `#12`: the allocation high-water mark is recorded BEFORE the staging
/// marker and the staged rows are deleted. A counter failure therefore
/// leaves the marker (and the rows) intact — a fresh marker keeps a retried
/// scoped write on its own id — and a successful recording makes
/// `generation_is_closed` durable even if a later delete fails.
#[tokio::test]
async fn an_abort_counter_failure_keeps_the_staging_marker_and_protects_live_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    store.init("alpha").await.expect("legacy store opens");
    let generation = store.begin_generation("alpha", "source-a").await.unwrap();
    // Model a generation whose only allocation evidence is the marker and
    // the source pointer (allocated by an older binary): no namespace
    // counter row proves it.
    store
        .with_conn(|conn| {
            conn.query("MATCH (g:IngestGeneration) WHERE g.id = 'alpha' DELETE g")?;
            Ok(())
        })
        .await
        .expect("the namespace counter row is removed");
    assert!(
        !generation_closed(&store, "alpha", generation).await,
        "without allocation evidence the generation reads as open"
    );

    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", generation, "src/main.rs");
    store
        .upsert("alpha", &staged_id, vec![0.0; DIMS], row_payload("staged"))
        .await
        .expect("the staged write lands");

    let faults = FaultGuard::arm(&store, &[fault_injection::Fault::AbortCounterRecord]);
    let error = store
        .abort_generation("alpha", "source-a", generation)
        .await
        .expect_err("the counter cannot be recorded");
    assert!(
        error
            .to_string()
            .contains("injected counter record failure"),
        "unexpected error: {error}"
    );

    let marker = store
        .with_conn(move |conn| staging_marker_state(conn, "alpha", generation))
        .await
        .expect("marker state");
    assert!(
        matches!(marker, StagingMarkerState::Fresh),
        "the staging marker must survive a failed counter record"
    );
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:StagingGeneration) RETURN count(s)".to_string()
        )
        .await,
        1
    );
    let staged_prefix = escape_ladybug_string(&crate::parser::ingest::generation_scoped_id(
        "alpha", generation, "",
    ));
    assert_eq!(
            query_count(
                &store,
                format!(
                    "MATCH (m:Memory) WHERE m.namespace = 'alpha' AND m.id STARTS WITH '{staged_prefix}' RETURN count(m)"
                )
            )
            .await,
            1,
            "the staged row is still present"
        );

    // The fresh marker keeps the retried write on its scoped id, so the
    // live bare row is untouched even though the generation looks open.
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("retried while the abort is incomplete"),
        )
        .await
        .expect("the retried write lands");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a failed abort must not expose the live bare row"
    );

    drop(faults);
    store
        .abort_generation("alpha", "source-a", generation)
        .await
        .expect("the abort completes once recording works");
    assert!(generation_closed(&store, "alpha", generation).await);
    assert_eq!(
        query_count(
            &store,
            "MATCH (s:StagingGeneration) RETURN count(s)".to_string()
        )
        .await,
        0,
        "the successful abort removes the marker"
    );

    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("retried after abort"),
        )
        .await
        .expect("the retried write lands");
    let (_, bare) = store
        .get("alpha", "src/main.rs")
        .await
        .expect("bare lookup")
        .expect("the legacy row exists");
    assert_eq!(
        bare.content, "content-src/main.rs",
        "a closed generation must not mutate the live bare row"
    );
}

/// `#12`: multi-source pointers keep the live generation open and the
/// aborted one closed.
#[tokio::test]
async fn a_multi_source_store_closes_only_the_aborted_generation() {
    let dir = tempfile::tempdir().unwrap();
    let store = LadybugStore::for_testing(dir.path().join("multi.lbug"), DIMS).unwrap();
    store.init("alpha").await.unwrap();

    let first = store.begin_generation("alpha", "source-a").await.unwrap();
    let staged_id = crate::parser::ingest::generation_scoped_id("alpha", first, "src/a.rs");
    store
        .upsert(
            "alpha",
            &staged_id,
            vec![0.0; DIMS],
            row_payload("source a"),
        )
        .await
        .unwrap();
    store
        .publish_generation("alpha", "source-a", first)
        .await
        .unwrap();

    let second = store.begin_generation("alpha", "source-b").await.unwrap();
    assert_eq!(second, first + 1);
    store
        .abort_generation("alpha", "source-b", second)
        .await
        .unwrap();

    assert!(!generation_closed(&store, "alpha", first).await);
    assert!(generation_closed(&store, "alpha", second).await);
    assert!(!generation_closed(&store, "alpha", second + 1).await);
}

/// `#12`: a store with no `IngestGeneration` table has never begun a
/// generation, so nothing is closed.
#[tokio::test]
async fn a_missing_generation_table_reads_as_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[&insert_row("src/main.rs", Some("alpha"), "{}")],
    );

    let store = open(&db);
    assert!(!generation_closed(&store, "alpha", 1).await);
    assert!(!generation_closed(&store, "alpha", 0).await);
}
