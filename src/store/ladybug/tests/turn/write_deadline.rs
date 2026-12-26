use super::*;
use crate::store::ladybug::tests::common::{
    found_ids, fresh_store, search_with_a_write_behind_it, store_with_a_linked_row,
};
use crate::store::ladybug::tests::turn::{
    cancel_after_dispatch, expected_busy_message, wait_until,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

#[tokio::test]
async fn a_write_that_outstays_its_deadline_says_the_database_is_busy() {
    let slow = async {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        Ok::<(), anyhow::Error>(())
    };

    let err = bounded(
        "deleting a memory",
        std::time::Duration::from_millis(50),
        true,
        slow,
    )
    .await
    .unwrap_err()
    .to_string();

    assert!(err.contains("the database is busy"), "{}", err);
    assert!(err.contains("deleting a memory"), "{}", err);
    // The caller is released, not the query -- saying so is the point.
    assert!(err.contains("may still be running"), "{}", err);
}

#[tokio::test]
async fn waiting_a_turn_to_write_counts_against_the_deadline() {
    // The shape write_with_deadline uses: the queue for the single writer
    // sits inside the bound, so a caller stuck behind a stalled write is
    // told the database is busy rather than waiting for its turn forever.
    let lock = tokio::sync::Mutex::new(());
    let held = lock.lock().await;

    let err = bounded(
        "writing a memory",
        std::time::Duration::from_millis(50),
        false,
        async {
            let _turn = lock.lock().await;
            Ok::<(), anyhow::Error>(())
        },
    )
    .await
    .unwrap_err()
    .to_string();

    assert!(err.contains("the database is busy"), "{}", err);
    drop(held);
}

/// The invariant the writer's turn exists for. Held by the caller, giving
/// up released it while the statement was still running, and the next
/// writer opened a second transaction against an engine that already had
/// one -- which is how one stalled write became five in a row (bead
/// neurostrata-4nk).
#[tokio::test]
async fn giving_up_does_not_hand_on_a_turn_that_is_still_in_use() {
    let lock = Arc::new(tokio::sync::Mutex::new(()));

    // Stands in for a statement spawn_blocking cannot cancel: it owns the
    // turn and keeps it for as long as it runs.
    let turn = Arc::clone(&lock).lock_owned().await;
    let statement = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(turn);
    });

    let err = bounded(
        "writing a memory",
        std::time::Duration::from_millis(20),
        false,
        async {
            let _held = Arc::clone(&lock).lock_owned().await;
            Ok::<(), anyhow::Error>(())
        },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("the database is busy"), "{}", err);

    assert!(
        lock.try_lock().is_err(),
        "the turn was handed on while the statement was still running"
    );

    statement.await.expect("the statement finishes");
    assert!(
        lock.try_lock().is_ok(),
        "the turn is free once the statement has actually ended"
    );
}

#[tokio::test]
async fn a_write_inside_its_deadline_is_left_alone() {
    let quick = async { Ok::<u8, anyhow::Error>(7) };
    let out = bounded(
        "writing a memory",
        std::time::Duration::from_secs(5),
        false,
        quick,
    )
    .await
    .unwrap();
    assert_eq!(out, 7);
}

#[test]
fn the_write_deadline_can_be_overridden() {
    {
        let _guard = WriteTimeoutEnvGuard::set("90");
        assert_eq!(write_timeout(), std::time::Duration::from_secs(90));
    }
    {
        // A nonsense or zero value falls back rather than disabling the bound.
        let _guard = WriteTimeoutEnvGuard::set("0");
        assert_eq!(write_timeout(), std::time::Duration::from_secs(30));
    }
}

/// Every shape of the queue-wait setting is decided without touching the
/// process environment: absent, malformed, zero and negative keep the
/// default, a real value is honored, and a huge one is capped.
#[test]
fn write_queue_wait_parses_every_shape() {
    assert_eq!(parse_write_queue_wait_ms(None), 250);
    assert_eq!(parse_write_queue_wait_ms(Some("0")), 250);
    assert_eq!(parse_write_queue_wait_ms(Some("-5")), 250);
    assert_eq!(parse_write_queue_wait_ms(Some("soon")), 250);
    assert_eq!(parse_write_queue_wait_ms(Some(" 750 ")), 750);
    assert_eq!(parse_write_queue_wait_ms(Some("999999999")), 60_000);
}

#[tokio::test]
async fn a_turn_wait_past_its_budget_returns_typed_store_busy() {
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;

    let err = match store
        .acquire_write_turn_within(
            "writing a memory",
            Duration::from_millis(20),
            std::panic::Location::caller(),
        )
        .await
    {
        Ok(_) => panic!("a held turn must not be acquired within 20ms"),
        Err(e) => e,
    };

    assert!(is_store_busy(&err), "{err:?}");
    assert_eq!(
        store_busy_message(&err),
        Some(expected_busy_message("writing a memory"))
    );
    assert!(err.to_string().contains("the database is busy"), "{err}");
    drop(held);
}

#[tokio::test]
async fn store_busy_is_recoverable_in_under_five_seconds() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;

    let busy = match store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| Ok(7u8))
        .await
    {
        Ok(_) => panic!("a held turn must not be read within 20ms"),
        Err(e) => e,
    };
    assert!(is_store_busy(&busy), "{busy:?}");

    // The same caller succeeds once the turn is free: busy is a wait,
    // not a failure of the store.
    drop(held);
    // Recovery is the assertion. Scheduler and blocking-pool delays
    // are not the store's busy condition, so no wall-clock bound here.
    let value = store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), |_| Ok(7u8))
        .await
        .expect("the read recovers");
    assert_eq!(value, 7);
}

#[tokio::test]
async fn a_waiting_write_runs_before_a_search_expands_the_graph() {
    let (_dir, store) = store_with_a_linked_row().await;
    let (found, finished) = search_with_a_write_behind_it(&store, 1, |_| {
        std::thread::sleep(Duration::from_millis(50));
        Ok(())
    })
    .await;
    let found = found.unwrap();
    assert_eq!(found_ids(&found.results), ["seed", "linked"]);
    assert!(!found.incomplete, "no row was lost");
    assert_eq!(finished, ["write", "search"]);
}

#[tokio::test]
async fn a_dispatched_write_marks_dirty_when_its_caller_is_cancelled() {
    let (_dir, store) = fresh_store().await;
    let started = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

    cancel_after_dispatch(&store, Arc::clone(&started), release_rx).await;
    release_tx.send(()).expect("release the statement");

    wait_until(|| store.dirty.is_set(), Duration::from_secs(2)).await;
    assert!(
        store.dirty.is_set(),
        "a write dispatched before its caller gave up must still mark dirty"
    );
}

#[tokio::test]
async fn a_write_error_after_mutation_keeps_the_dirty_flag() {
    let (_dir, store) = fresh_store().await;

    let outcome = store
        .write_with_deadline("writing a memory", |conn| -> Result<()> {
            conn.query("CREATE NODE TABLE StoreBusyProbe(id INT64, PRIMARY KEY(id))")?;
            conn.query("CREATE (:StoreBusyProbe {id: 1})")?;
            anyhow::bail!("simulated failure after the row landed")
        })
        .await;

    assert!(outcome.is_err(), "{outcome:?}");
    assert!(
        store.dirty.is_set(),
        "a write that mutated before failing must keep the dirty flag"
    );
}

#[tokio::test]
async fn a_write_cancelled_before_dispatch_neither_dispatches_nor_marks_dirty() {
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let dispatched = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&dispatched);

    let mut write = Box::pin(store.write_with_deadline("writing a memory", move |_| {
        flag.store(true, Ordering::SeqCst);
        Ok(())
    }));
    let queued = tokio::time::timeout(Duration::from_millis(100), &mut write).await;
    assert!(
        queued.is_err(),
        "the write must still be queued behind the held turn"
    );
    drop(write);
    drop(held);

    // No statement was dispatched, so nothing may run or mark itself.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !dispatched.load(Ordering::SeqCst),
        "a cancelled queued write must not dispatch"
    );
    assert!(
        !store.dirty.is_set(),
        "a cancelled queued write must not mark dirty"
    );
}

#[tokio::test]
async fn a_cancelled_write_leaves_the_turn_free_once_the_statement_ends() {
    let (_dir, store) = fresh_store().await;
    let started = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

    cancel_after_dispatch(&store, Arc::clone(&started), release_rx).await;

    // The caller is gone, but the statement is still running and must
    // keep the turn until it actually finishes.
    assert!(
        Arc::clone(&store.write_lock).try_lock().is_err(),
        "the turn was released while the statement was still running"
    );

    release_tx.send(()).expect("release the statement");
    wait_until(
        || Arc::clone(&store.write_lock).try_lock().is_ok(),
        Duration::from_secs(2),
    )
    .await;
    assert!(
        Arc::clone(&store.write_lock).try_lock().is_ok(),
        "the turn is free once the statement has ended"
    );
}
