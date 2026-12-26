use super::*;

/// A WAL too large for the pool to checkpoint, as one big relink leaves it:
/// without the stop, each write's post-commit checkpoint and each periodic
/// checkpoint failed again and grew the file each time.
#[tokio::test]
async fn a_checkpoint_out_of_pool_is_not_retried() {
    use crate::traits::VectorStore;
    // `checkpoint_failures` is process-global, and the latch tests assert
    // it does not move for a skip (#211).
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let pool = |mb: u64| {
        SystemConfig::default()
            .max_db_size(512 * 1024 * 1024)
            .buffer_pool_size(mb * 1024 * 1024)
    };
    {
        let store = LadybugStore::with_system_config(&path, 4, pool(256)).unwrap();
        store
                .with_conn(|c| {
                    c.query(
                        "CREATE NODE TABLE M (id STRING, content STRING, meta STRING, emb FLOAT[256], PRIMARY KEY (id))",
                    )?;
                    for start in (0..16000).step_by(2000) {
                        c.query(&format!(
                            "UNWIND range({start}, {}) AS k CREATE (:M {{id: 'id' + string(k), \
                             content: 'content number ' + string(k) + ' lorem ipsum dolor sit amet', \
                             meta: '{{\"k\":' + string(k) + '}}', \
                             emb: cast(list_transform(range(1, 256), x -> to_double(x + k) / 1000.0), 'FLOAT[256]')}})",
                            start + 1999
                        ))?;
                    }
                    c.query("CHECKPOINT")?;
                    Ok(())
                })
                .await
                .unwrap();
    }
    let store = LadybugStore::with_system_config(&path, 4, pool(8)).unwrap();
    store
            .with_conn(|c| {
                // Many small transactions with no checkpoint between them.
                c.query("CALL auto_checkpoint=false")?;
                for a in 1..=9 {
                    for b in 0..=9 {
                        c.query(&format!(
                            "MATCH (m:M) WHERE m.id STARTS WITH 'id{a}{b}' SET m.meta = m.meta + 'x', m.content = m.content + 'y', m.emb = m.emb"
                        ))?;
                    }
                }
                c.query("CALL auto_checkpoint=true")?;
                Ok(())
            })
            .await
            .unwrap();

    let size = || std::fs::metadata(&path).unwrap().len();
    let before = size();
    let mut failed_writes = 0;
    for i in 0..8 {
        let q = format!("MATCH (m:M {{id: 'id{i}'}}) SET m.meta = 'small'");
        if store
            .with_conn(move |c| c.query(&q).map(|_| ()).map_err(Into::into))
            .await
            .is_err()
        {
            failed_writes += 1;
        }
    }
    let cfg = crate::storage::StorageHygieneConfig::default();
    let status_before = crate::storage::compute_storage_status(&path, &cfg);
    let mut failed_checkpoints = 0;
    for _ in 0..4 {
        if store.checkpoint().await.is_err() {
            failed_checkpoints += 1;
        }
        // A backup checkpoints first; it must not retry either.
        let export = root.path().join("export");
        if store
            .export_database(export.to_str().unwrap())
            .await
            .is_err()
        {
            failed_checkpoints += 1;
        }
    }
    let status_after = crate::storage::compute_storage_status(&path, &cfg);
    let grown = size() - before;
    eprintln!(
        "grew {grown} bytes; {failed_writes} writes and {failed_checkpoints} checkpoints failed"
    );
    assert_eq!(
        failed_checkpoints, 8,
        "the WAL fit the pool; nothing was tested"
    );
    assert!(
        store.checkpoints.is_stopped(),
        "the first failed checkpoint must latch"
    );
    assert!(
        status_after.checkpoints_stopped,
        "status must report the latch"
    );
    assert_eq!(
        status_after.checkpoint_failures,
        status_before.checkpoint_failures + 1,
        "only the first attempt may fail; the latch turns the rest into skips"
    );
    assert_eq!(
        status_after.checkpoint_skips,
        status_before.checkpoint_skips + 7,
        "the seven latched attempts must be counted as skips"
    );
    assert_eq!(
        setting(&store, "auto_checkpoint").await,
        "false",
        "the latch must turn auto-checkpoint off"
    );
    assert_eq!(
        setting(&store, "force_checkpoint_on_close").await,
        "false",
        "the latch must turn checkpoint-on-close off"
    );
    assert!(
        failed_writes <= 1,
        "{failed_writes} writes hit a failing post-commit checkpoint"
    );
    // The bound is per failed checkpoint: on lbug 0.22.x each failed
    // attempt left ~92 KiB behind, but 0.23.1 leaves ~543 KiB
    // (measured 4,448,256 bytes over these 8 attempts), so the old
    // flat 1 MiB bound no longer fits. The latch behaviour this test
    // guards — failed checkpoints are not retried — is unchanged;
    // only the per-attempt cost grew.
    //
    // On lbug 0.24.1 the original fixture (8,000 seeded rows, 32 MB
    // reopen pool) no longer exercises the latch at all: the engine
    // checkpoints the whole WAL inside the pool, every attempt
    // succeeds, and the count assertion above fails on its own
    // premise. The fixture is recalibrated to 16,000 seeded rows and
    // an 8 MB reopen pool — the smallest joint sizing at which the
    // first checkpoint attempt genuinely exhausts the pool (rows
    // alone at 32 MB or 16 MB, and the pool alone at 8,000 rows,
    // each leave every attempt succeeding, measured with an
    // instrumented sweep of this fixture). At the recalibrated
    // sizing the measured growth over the 8 failed attempts is
    // 0 bytes: the first attempt fails before it writes anything and
    // the latch turns every later attempt into a skip. The bound
    // keeps its form as an upper guard — growth beyond it would mean
    // a retry wrote megabytes the latch exists to prevent.
    assert!(
        grown < 8 * 768 * 1024,
        "ladybug.db grew {grown} bytes over failed checkpoints"
    );

    // Closing must not retry it either: the engine checkpoints on close
    // unless told not to.
    let at_stop = size();
    drop(store);
    let on_close = size() as i64 - at_stop as i64;
    eprintln!("close changed ladybug.db by {on_close} bytes");
    assert_eq!(on_close, 0, "closing the store retried the checkpoint");
}

/// `checkpoint_failures` is process-global, so a test that reads it must
/// not run beside the one test that deliberately fails checkpoints. A
/// poisoned lock is recovered: a panic elsewhere is not a reason to hide
/// this assertion.
pub(super) async fn counter_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

/// What the engine says when a standalone CHECKPOINT cannot fit.
fn pool_error() -> anyhow::Error {
    anyhow::anyhow!(
        "Buffer manager exception: Unable to allocate memory! The buffer pool is full and no \
             memory could be freed!"
    )
}

/// What a write's post-commit checkpoint says when it cannot fit. That
/// failure leaves one standalone probe, because the standalone CHECKPOINT
/// does not hold the write's memory.
fn post_commit_pool_error() -> anyhow::Error {
    anyhow::anyhow!("post-commit checkpoint failed: {}", pool_error())
}

fn wal_path(store: &std::path::Path) -> PathBuf {
    let mut os = store.as_os_str().to_os_string();
    os.push(".wal");
    PathBuf::from(os)
}

fn wal_len(store: &std::path::Path) -> u64 {
    std::fs::metadata(wal_path(store))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// Reads an engine setting back through `current_setting`, which is how the
/// `CALL auto_checkpoint=...` the latch issues takes effect.
async fn setting(store: &LadybugStore, name: &'static str) -> String {
    store
        .with_conn(move |conn| {
            let mut rows = conn.query(&format!("CALL current_setting('{name}') RETURN *"))?;
            let row = rows
                .next()
                .expect("current_setting returns one row")
                .row_result()
                .expect("current_setting row");
            Ok(format!("{}", row[0]).to_lowercase())
        })
        .await
        .expect("read the setting")
}

/// #211: the latch is visible in status, and a skip is counted as a skip.
///
/// At the baseline the field does not exist, so this does not compile; with
/// the latch wired into the status it reports `checkpoints_stopped` and a
/// skip count that `checkpoint_failures` does not move for.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_skipped_checkpoint_counts_as_a_skip_not_a_failure() {
    use crate::traits::VectorStore;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let cfg = crate::storage::StorageHygieneConfig::default();
    let before = crate::storage::compute_storage_status(&path, &cfg);

    // An out-of-pool CHECKPOINT of our own latches with no probe left.
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_pool_failure(conn, &latch, &pool_error(), true);
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.checkpoints.is_stopped(), "the latch must be set");

    let err = store
        .checkpoint()
        .await
        .expect_err("a latched checkpoint must be skipped");
    assert!(err.to_string().contains("checkpoint skipped"), "{err}");

    let after = crate::storage::compute_storage_status(&path, &cfg);
    assert!(
        after.checkpoints_stopped,
        "status must say checkpoints are stopped (#211)"
    );
    assert_eq!(
        after.checkpoint_skips,
        before.checkpoint_skips + 1,
        "a skipped checkpoint is counted (#211)"
    );
    assert_eq!(
        after.checkpoint_failures, before.checkpoint_failures,
        "a skip is not a failed attempt, so it must not move checkpoint_failures (#211)"
    );
    assert_eq!(
        after.last_checkpoint_duration_ms, before.last_checkpoint_duration_ms,
        "no checkpoint ran, so no outcome is recorded"
    );
}

/// #211: a checkpoint that fits while the latch is set puts the engine's
/// checkpointing back and clears the latch.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_successful_checkpoint_after_the_latch_reenables_the_engine() {
    use crate::traits::VectorStore;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let cfg = crate::storage::StorageHygieneConfig::default();

    // A post-commit failure: the latch turns both settings off, exactly as
    // the real one does, and leaves one standalone probe.
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_pool_failure(conn, &latch, &post_commit_pool_error(), false);
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.checkpoints.is_stopped());
    assert!(
        store
            .checkpoints
            .probe
            .load(std::sync::atomic::Ordering::Acquire),
        "a post-commit failure allows one standalone attempt"
    );
    assert_eq!(setting(&store, "auto_checkpoint").await, "false");
    assert_eq!(setting(&store, "force_checkpoint_on_close").await, "false");

    // The standalone CHECKPOINT has the pool to itself and fits.
    store
        .checkpoint()
        .await
        .expect("the probe must run the checkpoint");

    assert!(
        !store.checkpoints.is_stopped(),
        "a successful checkpoint clears the latch (#211)"
    );
    assert_eq!(
        setting(&store, "auto_checkpoint").await,
        "true",
        "auto-checkpoint is back on after the success (#211)"
    );
    assert_eq!(
        setting(&store, "force_checkpoint_on_close").await,
        "true",
        "checkpoint-on-close is back on after the success (#211)"
    );
    let status = crate::storage::compute_storage_status(&path, &cfg);
    assert!(!status.checkpoints_stopped);
    assert_eq!(
        status.checkpoint_skips, 0,
        "the probe was an attempt, not a skip"
    );
}

/// #211/#198: the probe is not a retry loop. A second out-of-pool failure
/// keeps the latch, disarms the probe, and the next checkpoint is skipped
/// without touching the database.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_repeated_out_of_pool_failure_keeps_the_latch() {
    use crate::traits::VectorStore;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let cfg = crate::storage::StorageHygieneConfig::default();

    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_pool_failure(conn, &latch, &post_commit_pool_error(), false);
            Ok(())
        })
        .await
        .unwrap();

    // The probe runs, and runs out of pool again: the latch stays and no
    // further attempt is armed.
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            assert!(latch.take_probe(), "the probe was armed");
            stop_checkpoints_after_pool_failure(conn, &latch, &pool_error(), true);
            Ok(())
        })
        .await
        .unwrap();

    assert!(
        store.checkpoints.is_stopped(),
        "a repeated out-of-pool failure keeps the latch (#198)"
    );
    assert!(
        !store
            .checkpoints
            .probe
            .load(std::sync::atomic::Ordering::Acquire),
        "the probe is armed once, so nothing retries"
    );

    let before = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let skipped = crate::storage::compute_storage_status(&path, &cfg);
    let err = store
        .checkpoint()
        .await
        .expect_err("a latched checkpoint is skipped, not retried");
    assert!(err.to_string().contains("checkpoint skipped"), "{err}");
    let after = crate::storage::compute_storage_status(&path, &cfg);
    assert_eq!(
        after.checkpoint_skips,
        skipped.checkpoint_skips + 1,
        "the skip is counted"
    );
    assert_eq!(
        after.checkpoint_failures, skipped.checkpoint_failures,
        "the skip is not a failure"
    );
    assert_eq!(
        std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        before,
        "a skipped checkpoint must not touch ladybug.db"
    );
}

/// #211: after the re-enable, a clean close checkpoints on the way out, so
/// the next open has nothing to replay and does not call it unclean.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_clean_close_after_the_re_enable_leaves_no_write_ahead_log() {
    use crate::traits::VectorStore;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    {
        let store = LadybugStore::for_testing(&path, 4).unwrap();
        let latch = store.checkpoints.clone();
        store
            .with_conn(move |conn| {
                conn.query("CALL auto_checkpoint=false")?;
                conn.query("CREATE NODE TABLE L (id STRING, PRIMARY KEY (id))")?;
                conn.query("CREATE (:L {id: 'a'})")?;
                stop_checkpoints_after_pool_failure(conn, &latch, &post_commit_pool_error(), false);
                Ok(())
            })
            .await
            .unwrap();
        assert!(
            wal_len(&path) > 0,
            "the write is in the WAL before the checkpoint"
        );
        assert!(store.checkpoints.is_stopped());

        store
            .checkpoint()
            .await
            .expect("the probe must run the checkpoint");
        assert!(
            !store.checkpoints.is_stopped(),
            "the close is only clean because the latch cleared"
        );
    }

    assert_eq!(
        wal_len(&path),
        0,
        "a clean close after the re-enable leaves no WAL (#211)"
    );
    let preserved: Vec<_> = std::fs::read_dir(root.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".wal.unclean."))
        .collect();
    assert!(
        preserved.is_empty(),
        "the next open must not treat this close as unclean: {preserved:?}"
    );
}
