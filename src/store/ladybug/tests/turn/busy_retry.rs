use super::*;
use crate::store::ladybug::tests::common::{fresh_store, retired_test_store};
use std::sync::atomic::Ordering;
use std::time::Duration;

#[test]
fn the_engines_refusal_is_recognised_as_a_collision() {
    let refusal = anyhow::anyhow!(
            "Query execution failed: Cannot start a new write transaction in the system. Only one write transaction at a time is allowed in the system."
        );
    assert!(is_write_collision(&refusal));
}

#[test]
fn an_ordinary_failure_is_not_retried_as_a_collision() {
    let other = anyhow::anyhow!("Binder exception: Table Memory does not exist");
    assert!(!is_write_collision(&other));
}

/// A read that is busy because another caller holds the turn succeeds
/// on a retry once the turn frees. The release is tied to the first
/// observed busy result, not to a wall-clock sleep, so the test proves
/// "busy, then freed, then retried" without a release/attempt race.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_read_is_retried_until_the_turn_frees() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);
    let held = Arc::new(std::sync::Mutex::new(Some(
        store.hold_turn_for_tests().await,
    )));
    store.read_attempts.store(0, Ordering::Relaxed);
    let value = BusyRetry::start()
        .read("probe read", || {
            let held = Arc::clone(&held);
            let store = Arc::clone(&store);
            let read = |_: &lbug::Connection<'_>| Ok(42u64);
            async move {
                let result = store
                    .read_with_turn_within("reading a memory", Duration::from_millis(20), read)
                    .await;
                if result.as_ref().is_err_and(is_store_busy_pre_dispatch) {
                    drop(held.lock().expect("held turn lock").take());
                }
                result
            }
        })
        .await
        .expect("the read succeeds once the turn frees");
    assert_eq!(value, 42);
    let tries = store.read_attempts.load(Ordering::Relaxed);
    assert_eq!(
        tries, 2,
        "the first try was busy, so the value came from a retry; the released turn let the second succeed: {tries}"
    );
}

/// A store that stays busy still fails, with the busy error. A wide
/// window keeps the time limit out of the way and a short read-turn
/// budget keeps the busy detection deterministic, so the attempt limit
/// is the only bound and the count is exact.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_still_busy_after_the_retries_returns_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);
    let held = store.hold_turn_for_tests().await;
    store.read_attempts.store(0, Ordering::Relaxed);

    let err = BusyRetry::with_window(Duration::from_secs(3600))
        .read("probe read", || {
            let store = Arc::clone(&store);
            let read = |_: &lbug::Connection<'_>| Ok(42u64);
            async move {
                store
                    .read_with_turn_within("reading a memory", Duration::from_millis(20), read)
                    .await
            }
        })
        .await
        .expect_err("a held turn stays busy");
    drop(held);

    assert!(is_store_busy_pre_dispatch(&err), "{err:?}");
    let tries = store.read_attempts.load(Ordering::Relaxed);
    assert_eq!(
        tries, BUSY_READ_ATTEMPTS as usize,
        "every allowed retry was spent on a still-busy store: {tries}"
    );
}

/// Only a busy turn that dispatched nothing is retried: a real query
/// error and a busy write that may still be running return at once.
#[tokio::test]
async fn other_errors_are_not_retried() {
    let dispatched = || -> anyhow::Error {
        StoreBusy {
            operation: "writing a memory".to_string(),
            budget: Duration::from_millis(250),
            dispatched: true,
            held_by: None,
        }
        .into()
    };
    for make in [
        Box::new(|| anyhow::anyhow!("parser error")) as Box<dyn Fn() -> anyhow::Error>,
        Box::new(dispatched),
    ] {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let err = BusyRetry::start()
            .read("probe", || {
                calls.fetch_add(1, Ordering::Relaxed);
                let err = make();
                async move { Err::<(), _>(err) }
            })
            .await
            .expect_err("the error comes back");
        assert!(!is_store_busy_pre_dispatch(&err), "{err:?}");
        assert_eq!(calls.load(Ordering::Relaxed), 1, "{err}");
    }
}

/// With time left, a busy read stops at its tries. Once the window is
/// over, it gets its first try only. Neither window comes near its
/// limit, so a slow machine cannot change the counts.
#[tokio::test]
async fn the_tries_and_the_window_are_both_limits() {
    for (window, tries) in [
        (Duration::from_secs(3600), BUSY_READ_ATTEMPTS),
        (Duration::ZERO, 1),
    ] {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let err = BusyRetry::with_window(window)
            .read("probe", || {
                calls.fetch_add(1, Ordering::Relaxed);
                async { Err::<(), _>(StoreBusy::for_tests("reading", false)) }
            })
            .await
            .expect_err("the busy error comes back");
        assert!(is_store_busy_pre_dispatch(&err), "{err:?}");
        assert_eq!(calls.load(Ordering::Relaxed), tries, "{window:?}");
    }
}

/// A busy shared multi-form read reports busy. It must not replay one
/// read per form behind the same holder: that fan-out made contention
/// worse while the store was already busy.
#[tokio::test]
async fn a_busy_shared_form_read_does_not_fan_out_per_form() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let store = retired_test_store().await;
    super::seed_form_scan_fixture(&store).await;
    let forms = [
        super::SCAN_FORM_A.to_string(),
        super::SCAN_FORM_B.to_string(),
    ];
    let held = store.hold_turn_for_tests().await;
    store.read_attempts.store(0, Ordering::Relaxed);

    // The shared read (`raw_memories_for_forms`) is the first read in
    // `memories_for_file_forms_without_bridges` to take a turn, so the
    // busy error below comes from it, not from an earlier read.
    let err = store
        .memories_for_file_forms("probe", None, &forms, None, true, &[], &[], 20)
        .await
        .expect_err("a held turn is busy");
    drop(held);

    assert!(is_store_busy(&err), "{err:?}");
    assert_eq!(
        store.read_attempts.load(Ordering::Relaxed),
        1,
        "one shared read, no per-form replays"
    );
}
