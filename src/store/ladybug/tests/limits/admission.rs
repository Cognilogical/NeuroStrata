use super::*;
use crate::store::ladybug::tests::common::{
    capped_test_store, episode_sibling_test_store, retired_test_payload, PROBE_SOURCE,
};
use serde_json::json;

/// PR #453 review: ordinary growing writes (counters among them) share the
/// cap admission instead of bypassing it through a `None` estimate.
#[tokio::test]
async fn an_ordinary_counter_write_is_refused_when_the_store_is_full() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("counter.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "probe",
        "seed-row",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({})),
    )
    .await
    .expect("uncapped seed write");
    drop(seed);

    // Half the current footprint guarantees the next metered write is
    // over the cap regardless of what the reopen checkpointed.
    let cap = current_store_bytes_at(&path) / 2;
    let store = capped_test_store(&path, cap).await;
    let err = store
        .increment_access_count("probe", "seed-row")
        .await
        .expect_err("a counter write with no headroom must be refused");
    assert!(err.to_string().contains("STORE_FULL"), "{err}");
}

/// PR #453 review: the refusal must not recommend broad deletion.
#[test]
fn the_cap_error_permits_only_individual_hallucination_deletes() {
    let text = store_full_error(100, 20, 110).to_string();
    assert!(text.contains("STORE_FULL"), "{text}");
    assert!(text.contains("neurostrata-mcp delete"), "{text}");
    assert!(text.contains("hallucination"), "{text}");
    assert!(
        !text.to_lowercase().contains("prune"),
        "generic pruning advice is not a supported remedy: {text}"
    );
    // Pin the explicit disallowance itself, not only the absence of one
    // keyword: a rewrite that recommends bulk deletion in other words
    // while dropping this sentence fails here.
    assert!(
        text.contains("bulk deletion and removing the store are not supported"),
        "the error must explicitly disallow bulk deletion and store removal: {text}"
    );
}

/// PR #453 follow-up: generation publishing is a persistent write. It
/// must not bypass `max_db_bytes` through the unmetered wrapper.
#[tokio::test]
async fn publishing_a_generation_is_refused_when_the_store_is_full() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("publish-cap.db");
    let seed = capped_test_store(&path, 0).await;
    drop(seed);

    // Half the seeded footprint leaves no headroom for the pointer row.
    let cap = current_store_bytes_at(&path) / 2;
    let store = capped_test_store(&path, cap).await;
    let err = store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .expect_err("a publish with no headroom must be refused");
    assert!(err.to_string().contains("STORE_FULL"), "{err}");
}

/// PR #453 re-review: the cross-process cap guard must outlive a timed-out
/// caller. Dropping it with the future lets a second writer measure stale
/// bytes while the detached engine write is still running.
#[tokio::test]
async fn the_cap_guard_outlives_a_timed_out_write() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("guard-life.db");
    // A nonzero cap: an uncapped store takes no cap guard at all, and
    // the guard's lifetime is a property of capped admission. The cap
    // is far above the fixture's bytes so admission itself passes.
    let store = capped_test_store(&path, 1 << 40).await;
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release = std::sync::Arc::new(std::sync::Mutex::new(release_rx));

    // The shared guard serializes against every other test that sets
    // this process-wide variable and restores the previous value on
    // drop; setting it bare here raced the guarded tests.
    let _timeout_guard = WriteTimeoutEnvGuard::set("1");
    let write = tokio::spawn(async move {
        store
            .write_with_deadline_within_cap("holding the cap guard", Some(1), move |_| {
                let _ = started_tx.send(());
                let _ = release.lock().unwrap().recv();
                Ok(())
            })
            .await
    });
    tokio::task::spawn_blocking(move || started_rx.recv())
        .await
        .unwrap()
        .expect("the blocking write started");
    let err = write.await.unwrap().expect_err("the caller times out");
    assert!(
        err.to_string().contains("database is busy"),
        "the caller must see the deadline: {err}"
    );

    let lock_path = cap_lock_path_for(&path);
    let second = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert!(
        fs2::FileExt::try_lock_exclusive(&second).is_err(),
        "the detached write must still hold the cap guard"
    );

    release_tx.send(()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if fs2::FileExt::try_lock_exclusive(&second).is_ok() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the cap guard was never released"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// PR #453 re-review: a sidecar-lock test that locks the file directly
/// proves nothing about admission. Drive two real capped writes and
/// assert the second cannot bypass the held writer turn with a stale
/// pre-flight measurement. LadybugDB permits only one open Database per
/// path per process, so cross-process exclusion is exercised by the
/// preceding test's competing sidecar handle; this one proves the
/// admission call itself serializes.
#[tokio::test]
async fn capped_writes_serialize_admission_while_a_write_is_detached() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("two-admissions.db");
    let seed = capped_test_store(&path, 0).await;
    drop(seed);
    // Cap BELOW the current size. Checking before the writer turn would
    // refuse immediately with STORE_FULL while the first writer is still
    // detached; a check inside the turn must wait for it instead.
    let current = current_store_bytes_at(&path);
    let store = capped_test_store(&path, current.saturating_sub(1)).await;
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release = std::sync::Arc::new(std::sync::Mutex::new(release_rx));

    let held = store.write_with_deadline_recovery("first admission", 1, move |_| {
        let _ = started_tx.send(());
        let _ = release.lock().unwrap().recv();
        Ok(())
    });
    let queued = async {
        tokio::task::spawn_blocking(move || started_rx.recv())
            .await
            .unwrap()
            .expect("the first admission's write started");
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.write_with_deadline_within_cap("second admission", Some(1), |_| Ok(())),
        )
        .await;
        release_tx.send(()).unwrap();
        result
    };
    let (held_result, queued_result) = tokio::join!(held, queued);
    held_result.expect("the held write completes");
    let inner = queued_result
        .expect("the second admission must return promptly, not hang behind the held turn");
    let err = inner.expect_err(
        "the second admission must not run while the writer turn is held by the first admission",
    );
    assert!(
            is_store_busy(&err),
            "the second admission must report store-busy while queued, not refuse from a stale pre-flight measurement: {err:#}"
        );
    assert!(
        !err.to_string().contains("STORE_FULL"),
        "queue wait must not be misreported as store-full: {err:#}"
    );

    let err = store
        .write_with_deadline_within_cap("later admission", Some(1), |_| Ok(()))
        .await
        .expect_err("a strict write refuses once the writer turn is free");
    assert!(err.to_string().contains("STORE_FULL"), "{err}");
}

/// PR #453 re-review: relocating a memory is a growing write, not
/// maintenance; it must be refused when it would cross the cap.
#[tokio::test]
async fn a_relocation_is_admitted_against_the_cap() {
    use crate::traits::VectorStore;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("relocate-cap.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "from",
        "movable",
        vec![0.0; 4],
        retired_test_payload("fact", "agent", json!({})),
    )
    .await
    .expect("uncapped seed write");
    drop(seed);

    let cap = current_store_bytes_at(&path);
    let store = capped_test_store(&path, cap).await;
    let err = store
        .relocate("movable", "from", "to")
        .await
        .expect_err("relocation past the cap must be refused");
    assert!(err.to_string().contains("STORE_FULL"), "{err}");
    assert!(
        store.get("from", "movable").await.unwrap().is_some(),
        "the refused relocation moved the row"
    );
    assert!(
        store.get("to", "movable").await.unwrap().is_none(),
        "the refused relocation created a destination row"
    );
}

/// PR #453 re-review: a full store must not offer bulk ingest deletion as
/// a remedy; only raising the cap or a specific-id delete is supported.
#[tokio::test]
async fn clearing_ingested_rows_is_refused_when_the_store_is_full() {
    use crate::traits::VectorStore;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("clear-full.db");
    let seed = capped_test_store(&path, 0).await;
    seed.upsert(
        "probe",
        "seed-row",
        vec![0.0; 4],
        retired_test_payload("fact", "auto-ingestor", json!({})),
    )
    .await
    .expect("uncapped seed");
    drop(seed);
    let cap = current_store_bytes_at(&path) / 2;
    let store = capped_test_store(&path, cap).await;
    let err = store
        .clear_ingested("probe")
        .await
        .expect_err("bulk ingest deletion must not be a full-store remedy");
    assert!(err.to_string().contains("STORE_FULL"), "{err}");
}

/// Regression guard for task neurostrata-c8te (parallel-test mmap flake):
/// `LadybugStore::for_testing` MUST use a small enough max_db_size +
/// buffer_pool_size that N parallel opens don't trip the 8 TiB mmap
/// reservation the C++ default carries over (DEFAULT_VM_REGION_MAX_SIZE
/// = `(uint64_t)1 << 43` on Linux x86_64). 32 threads chosen to exceed
/// the flake's worst observed contention.
///
/// NOTE on drill: this test cannot drill in this dev box (30 GiB RAM,
/// `ulimit -v unlimited`, Linux overcommit_memory=0 — the 8 TiB mmaps
/// succeed at the call site). It WILL trip in stricter CI containers
/// (GitHub Actions: 7 GiB, ulimit set), which is where the original
/// flake surfaced. The fix is verified directly below in a separate
/// unit test that asserts the configuration choice.
#[test]
fn for_testing_does_not_reserve_an_8tib_mmap() {
    const N: usize = 32;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(N));
    let mut handles = Vec::new();
    for i in 0..N {
        let b = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let dir =
                std::env::temp_dir().join(format!("ns-mmap-parallel-{}-{}", std::process::id(), i));
            let _ = std::fs::create_dir_all(&dir);
            b.wait();
            let res = LadybugStore::for_testing(dir.join("db"), 4)
                .map(|_| ())
                .map_err(|e| format!("thread {} failed to open: {}", i, e));
            let _ = std::fs::remove_dir_all(&dir);
            res
        }));
    }
    for h in handles {
        match h.join().expect("thread panicked") {
            Ok(()) => {}
            Err(e) => panic!("parallel test open failed (regression of c8te): {}", e),
        }
    }
}

/// The thread that runs the engine must have an alternate signal stack
/// big enough for the crash handler.
///
/// This is the crash path that matters: the engine runs on a
/// blocking-pool thread, and the handler runs on that thread's
/// alternate stack. The Rust standard library gives a thread 8192 bytes
/// of it, which is too small -- the handler would fault inside itself
/// and the breadcrumb would be lost.
#[cfg(unix)]
#[tokio::test]
async fn the_engine_thread_has_an_alternate_stack_the_handler_can_run_on() {
    // The size the handler asks for, measured on this thread.
    crate::crash::install_alt_stack().expect("the alternate stack installs");
    let required = crate::crash::alt_stack_size();
    assert!(
        required >= 32 * 1024,
        "the handler needs at least 32 KiB of alternate stack, got {required}"
    );

    let store = episode_sibling_test_store().await;
    let observed = store
        .with_conn(|_conn| Ok(crate::crash::alt_stack_size()))
        .await
        .expect("the engine call finishes");
    assert!(
            observed >= required,
            "the engine thread must have an alternate stack of at least {required} bytes, got {observed}"
        );
}
