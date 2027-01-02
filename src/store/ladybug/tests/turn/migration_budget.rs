use super::*;
use crate::store::ladybug::tests::common::{
    alias_target, count_memory, insert_row, memory_ddl, open, seed,
};
use crate::store::ladybug::tests::turn::alias_count;

/// Finding 1 (#590): legacy alias migration must run under the migration
/// write budget, not the 250ms read turn budget used by `with_conn`.
/// PR #741 P2: recovery + alias refresh must run in ONE writer turn so a
/// concurrent upsert cannot observe recovered namespaces with stale aliases.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn load_legacy_aliases_runs_migration_under_migration_write_budget() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    seed(
        &db,
        &memory_ddl("id"),
        &[
            &insert_row("src/main.rs", None, r#"{"namespace":"alpha"}"#),
            // One row per migration branch: an unproven row is quarantined,
            // and a protected import keeps its NULL namespace and metadata.
            &insert_row("orphan-legacy", None, "{}"),
            &insert_row(
                "protected-legacy",
                None,
                r#"{"mesh":{"origin":"foreign"},"kept":"yes"}"#,
            ),
        ],
    );
    let store = open(&db);
    assert_eq!(
        store
            .migration_write_deadline_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );

    let epoch_before = store
        .legacy_alias_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    store
        .load_legacy_aliases()
        .await
        .expect("lazy alias load should migrate under migration budget");
    if !store
        .legacy_aliases_loaded
        .load(std::sync::atomic::Ordering::Acquire)
    {
        // A publication on this database bumped its alias epoch while this
        // load was in flight, so it refused to publish a map that may be
        // stale. The migration work already ran; reload to publish.
        //
        // Assert the cause before retrying: an unloaded cache after a
        // successful load is only excusable as a publication race, and a
        // blind retry would hide any other failure behind a second load.
        assert_ne!(
            store
                .legacy_alias_epoch
                .load(std::sync::atomic::Ordering::Acquire),
            epoch_before,
            "an unloaded cache after a successful load must be an epoch bump, not an arbitrary failure"
        );
        store
            .load_legacy_aliases()
            .await
            .expect("retry alias load after concurrent epoch bump");
    }

    assert_eq!(
        store
            .migration_write_deadline_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "null-namespace recovery and alias refresh must run in one write_with_deadline_migration turn"
    );
    assert!(
        store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire),
        "alias map is published after migration"
    );
    assert_eq!(
        alias_target(&store, "alpha::src/main.rs").await.as_deref(),
        Some("src/main.rs"),
        "recovered row must be present in published alias map"
    );
    assert_eq!(
        count_memory(
            &store,
            &format!(
                "m.id = 'orphan-legacy' AND m.namespace = '{}'",
                QUARANTINE_NAMESPACE
            )
        )
        .await,
        1,
        "an unproven legacy row is quarantined, not left unowned"
    );
    assert_eq!(
        count_memory(&store, "m.id = 'protected-legacy' AND m.namespace IS NULL").await,
        1,
        "a protected import is never quarantined or given a namespace"
    );
    assert_eq!(
        alias_target(&store, "protected-legacy").await,
        None,
        "a protected row is not aliased without corroboration"
    );
}

/// F0583 owner decision: one-turn migration is accepted, so the writer
/// turn is held through BOTH heavy legs (NULL-namespace recovery and alias
/// refresh). Seed many rows so both legs do real work, assert the single
/// migration turn and both legs' effects, and record the measured hold of
/// that writer turn.
#[tokio::test]
async fn one_turn_migration_holds_writer_turn_for_both_heavy_legs() {
    const ROWS: usize = 250;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.lbug");
    let statements: Vec<String> = (0..ROWS)
        .map(|index| {
            insert_row(
                &format!("legacy/file-{index:03}.rs"),
                None,
                r#"{"namespace":"alpha"}"#,
            )
        })
        .collect();
    let refs: Vec<&str> = statements.iter().map(String::as_str).collect();
    seed(&db, &memory_ddl("id"), &refs);
    let store = open(&db);

    let started = std::time::Instant::now();
    store
        .load_legacy_aliases()
        .await
        .expect("both migration legs run in one writer turn");
    let elapsed = started.elapsed();

    assert_eq!(
        store
            .migration_write_deadline_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "recovery and alias refresh share one migration writer turn"
    );
    assert!(
        store
            .legacy_aliases_loaded
            .load(std::sync::atomic::Ordering::Acquire),
        "alias map is published after the combined migration turn"
    );

    // Both heavy legs took effect: every row recovered its namespace and
    // every bare row gained a qualified alias.
    assert_eq!(
        count_memory(&store, "m.namespace = 'alpha'").await,
        ROWS as i64,
        "namespace recovery leg must recover every seeded legacy row"
    );
    assert_eq!(
        alias_count(&store).await,
        ROWS as i64,
        "alias refresh leg must record an alias for every recovered row"
    );
    assert_eq!(
        alias_target(&store, "alpha::legacy/file-000.rs")
            .await
            .as_deref(),
        Some("legacy/file-000.rs")
    );
    assert_eq!(
        alias_target(&store, "alpha::legacy/file-249.rs")
            .await
            .as_deref(),
        Some("legacy/file-249.rs")
    );

    // Measure the actual writer-turn hold recorded when the single
    // migration turn released.
    let holds = store
        .turn_holder
        .released_holds
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let migration_holds: Vec<std::time::Duration> = holds
        .iter()
        .filter(|(what, _)| what == "migrate_legacy_aliases_and_namespaces")
        .map(|(_, held)| *held)
        .collect();
    assert_eq!(
        migration_holds.len(),
        1,
        "the one-turn migration must hold the writer turn exactly once: {holds:?}"
    );
    let held = migration_holds[0];
    assert!(
        held > std::time::Duration::ZERO,
        "the measured writer-turn hold must be positive; elapsed={elapsed:?}"
    );
    assert!(
        held <= elapsed,
        "the turn hold cannot exceed the whole migration call: held={held:?}, elapsed={elapsed:?}"
    );
    eprintln!(
        "F0583 measured one-turn migration writer hold: {held:?} for {ROWS} heavy rows (whole call {elapsed:?})"
    );
}

/// Finding 2 (#590): a writer queued behind a held turn must report busy
/// within the short queue-wait bound, not the full migration budget.
#[tokio::test]
async fn migration_write_queue_wait_times_out_promptly_while_turn_held() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("busy.lbug");
    let store = open(&db);
    store.init("ns").await.expect("init store");

    let _held = store.write_lock.clone().lock_owned().await;
    let start = std::time::Instant::now();
    let err = store
        .write_with_deadline_migration("held migration", |_conn| Ok(()))
        .await
        .expect_err("queued migration must report busy while turn is held");
    let elapsed = start.elapsed();

    assert!(
        is_store_busy(&err),
        "expected store-busy error, got: {err:#}"
    );
    // The wait bound is 250 ms. Assert it actually waited (not an instant
    // refusal) and stayed near the bound rather than stretching to the
    // migration budget: a 1 s ceiling leaves scheduling margin without
    // accepting an 8x drift. The raised-env variant cannot run in-process
    // because the budget is read once per process; its value is covered by
    // `write_queue_wait_parses_every_shape`.
    assert!(
        elapsed >= std::time::Duration::from_millis(200),
        "the writer must really wait for the held turn; elapsed={elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "queue wait must be the short bound, not migration budget; elapsed={elapsed:?}"
    );

    drop(_held);
    store
        .write_with_deadline_migration("after release", |_conn| Ok(()))
        .await
        .expect("migration write should succeed after holder releases");
}

/// F0568 owner decision: the short queue-wait bound is global for every
/// admitted write, independent of that write's execution budget. A
/// long-budget ordinary write queued behind a held turn reports store-busy
/// at the queue-wait bound, not after its 30 s execution budget.
#[tokio::test]
async fn long_budget_admitted_write_queue_wait_uses_the_global_bound() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("busy.lbug");
    let store = open(&db);
    store.init("ns").await.expect("init store");

    let held = store.write_lock.clone().lock_owned().await;
    let start = std::time::Instant::now();
    let err = store
        .write_with_deadline_admitted(
            "long-budget held write",
            None,
            false,
            std::time::Duration::from_secs(30),
            std::panic::Location::caller(),
            |_conn| Ok(()),
        )
        .await
        .expect_err("queued long-budget write must report busy while turn is held");
    let elapsed = start.elapsed();

    assert!(
        is_store_busy(&err),
        "expected store-busy error, got: {err:#}"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(200),
        "the writer must really wait for the held turn; elapsed={elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "queue wait must stay near the global 250ms bound, not the 30s execution budget; elapsed={elapsed:?}"
    );

    drop(held);
    store
        .write_with_deadline_admitted(
            "after release",
            None,
            false,
            std::time::Duration::from_secs(30),
            std::panic::Location::caller(),
            |_conn| Ok(()),
        )
        .await
        .expect("long-budget write should succeed after holder releases");
}

/// Finding 2 (#741 P2): queue wait must not consume the execution budget.
/// Execution deadline starts after turn acquisition.
#[tokio::test]
async fn queued_write_execution_budget_starts_after_turn_acquired() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("busy.lbug");
    let store = open(&db);
    store.init("ns").await.expect("init store");

    // The queue wait runs under a 2 s TURN_WAIT scope so the 600 ms held
    // turn fits comfortably inside it even on a slow macOS runner; the
    // execution budget below is the real assertion, not the queue bound.
    let elapsed = TURN_WAIT
        .scope(std::time::Duration::from_secs(2), async {
            let held = store.write_lock.clone().lock_owned().await;
            let releaser = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                drop(held);
            });

            // Budget is 1000ms. Old code anchored the deadline before the
            // 600ms queue wait, leaving 1000ms - 600ms = 400ms < 550ms for
            // execution, so the statement times out (it fails by 150ms).
            // New code starts the execution deadline after acquiring the
            // turn, so the 550ms statement runs against the full 1000ms
            // budget with 450ms of headroom for OS scheduler/timer slack.
            let start = std::time::Instant::now();
            store
                .write_with_deadline_admitted(
                    "post-queue write",
                    None,
                    false,
                    std::time::Duration::from_millis(1000),
                    std::panic::Location::caller(),
                    |_conn| {
                        std::thread::sleep(std::time::Duration::from_millis(550));
                        Ok(())
                    },
                )
                .await
                .expect("execution budget must be fresh after queue wait");
            releaser.await.expect("releaser");
            start.elapsed()
        })
        .await;

    assert!(
        elapsed >= std::time::Duration::from_millis(1100),
        "test must actually wait in queue then execute: {elapsed:?}"
    );
}
