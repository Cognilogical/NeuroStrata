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
    forced_post_commit_error(&pool_error().to_string())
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
            stop_checkpoints_after_failure(conn, &latch, &pool_error(), true);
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

/// A busy store must not turn a latched skip into a failed attempt or a busy
/// error: checkpoint and backup decide the skip before waiting for the turn
/// (#211).
#[tokio::test]
async fn a_latched_checkpoint_behind_a_held_turn_is_a_skip() {
    use crate::traits::VectorStore;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let cfg = crate::storage::StorageHygieneConfig::default();
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_failure(conn, &latch, &pool_error(), true);
            Ok(())
        })
        .await
        .unwrap();
    let before = crate::storage::compute_storage_status(&path, &cfg);

    let export = root.path().join("export");
    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let err = store
        .checkpoint()
        .await
        .expect_err("a latched checkpoint must be skipped");
    let backup = store
        .export_database(export.to_str().unwrap())
        .await
        .expect_err("a latched backup must be skipped");
    drop(held);

    assert!(super::checkpoint::is_checkpoint_skip(&err), "{err}");
    assert!(super::checkpoint::is_checkpoint_skip(&backup), "{backup}");
    let after = crate::storage::compute_storage_status(&path, &cfg);
    assert_eq!(after.checkpoint_skips, before.checkpoint_skips + 2);
    assert_eq!(
        after.checkpoint_failures, before.checkpoint_failures,
        "no CHECKPOINT ran behind the held turn, so no failure is counted"
    );
}

/// The early skip leaves an armed probe alone: behind a held turn, the one
/// standalone retry after a post-commit pool failure waits for the turn and
/// stays armed, instead of being skipped (#211).
#[tokio::test]
async fn an_armed_probe_behind_a_held_turn_is_not_skipped() {
    use crate::traits::VectorStore;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let cfg = crate::storage::StorageHygieneConfig::default();
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_failure(conn, &latch, &post_commit_pool_error(), false);
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.checkpoints.is_stopped(), "the latch must be set");
    let before = crate::storage::compute_storage_status(&path, &cfg);

    let held = Arc::clone(&store.write_lock).lock_owned().await;
    let err = store
        .checkpoint()
        .await
        .expect_err("the turn is held, so the probe cannot run");
    drop(held);

    assert!(!super::checkpoint::is_checkpoint_skip(&err), "{err}");
    let after = crate::storage::compute_storage_status(&path, &cfg);
    assert_eq!(after.checkpoint_skips, before.checkpoint_skips);
    assert!(
        store
            .checkpoints
            .probe
            .load(std::sync::atomic::Ordering::Acquire),
        "the probe must still be armed for the next checkpoint"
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
            stop_checkpoints_after_failure(conn, &latch, &post_commit_pool_error(), false);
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
            stop_checkpoints_after_failure(conn, &latch, &post_commit_pool_error(), false);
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
            stop_checkpoints_after_failure(conn, &latch, &pool_error(), true);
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
                stop_checkpoints_after_failure(conn, &latch, &post_commit_pool_error(), false);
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

/// A dirty store closed while a storage latch is set does not checkpoint on
/// the way out, and neither does the engine: the WAL is left for the next
/// open, instead of one more failed checkpoint growing the files.
#[tokio::test]
async fn a_close_with_a_storage_latch_does_not_checkpoint() {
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
                let err = anyhow::anyhow!(
                    "Query execution failed: Storage exception: String dictionary index is \
                     outside the offset table."
                );
                stop_checkpoints_after_failure(conn, &latch, &err, true);
                Ok(())
            })
            .await
            .unwrap();
        store.dirty.mark();
        assert!(wal_len(&path) > 0, "the write is in the WAL");
        assert_eq!(
            store.checkpoints.cause(),
            Some(super::checkpoint::LatchingFailure::Storage)
        );
    }
    assert!(
        wal_len(&path) > 0,
        "neither our close nor the engine's checkpointed a latched store"
    );
}

/// Which checkpoint failures latch (neurostrata-i0oc). A pool failure did
/// before; a storage failure now does too, because a retry repeats it and grows
/// ladybug.db and its shadow file. A wait for open transactions does not.
#[test]
fn storage_and_disk_failures_latch_but_transaction_waits_do_not() {
    use super::checkpoint::{latching_failure, LatchingFailure};
    assert_eq!(
        latching_failure(&pool_error().to_string()),
        Some(LatchingFailure::PoolFull)
    );
    assert_eq!(
        latching_failure(
            "Query execution failed: Storage exception: String dictionary index is outside the \
             offset table."
        ),
        Some(LatchingFailure::Storage)
    );
    assert_eq!(
        latching_failure(
            "IO exception: Cannot write to file. path: ladybug.db.shadow numBytesWritten: 0. \
             Error 112: There is not enough space on the disk.."
        ),
        Some(LatchingFailure::Storage)
    );
    assert_eq!(
        latching_failure(
            "Timeout waiting for active transactions to leave the system before checkpointing."
        ),
        None
    );
    assert_eq!(latching_failure("the database is busy"), None);
}

/// Our CHECKPOINT failing with a storage error turns the engine's own
/// checkpointing off, the same as a pool failure (neurostrata-i0oc). On
/// 2026-12-24 the engine retried such a checkpoint after every commit and the
/// shadow file reached 81 GB.
#[tokio::test]
async fn a_storage_failure_of_our_checkpoint_latches() {
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            let err = anyhow::anyhow!(
                "Query execution failed: Storage exception: String dictionary index is outside \
                 the offset table."
            );
            stop_checkpoints_after_failure(conn, &latch, &err, true);
            Ok(())
        })
        .await
        .unwrap();
    assert!(
        store.checkpoints.is_stopped(),
        "a storage failure must latch"
    );
    assert_eq!(setting(&store, "auto_checkpoint").await, "false");
    assert_eq!(setting(&store, "force_checkpoint_on_close").await, "false");

    // The next checkpoint is skipped, and its error names the storage
    // recovery, not the buffer pool's.
    use crate::traits::VectorStore;
    let skipped = store.checkpoint().await.expect_err("the latch skips it");
    assert!(
        super::checkpoint::is_checkpoint_skip(&skipped),
        "the daemon must see it as a skip"
    );
    let text = skipped.to_string();
    assert!(text.contains("storage error"), "{text}");
    assert!(!text.contains("BUFFER_POOL"), "{text}");
}

/// A wait for open transactions is not a storage failure: it must not stop
/// checkpoints, or one slow reader would switch them off until a restart.
#[tokio::test]
async fn a_transaction_timeout_does_not_latch() {
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            let err = anyhow::anyhow!(
                "Timeout waiting for active transactions to leave the system before \
                 checkpointing."
            );
            stop_checkpoints_after_failure(conn, &latch, &err, true);
            Ok(())
        })
        .await
        .unwrap();
    assert!(!store.checkpoints.is_stopped());
    assert_eq!(setting(&store, "auto_checkpoint").await, "true");
}

/// lbug 0.23.1's wording for a forced post-commit checkpoint that failed
/// (transaction_manager.cpp), around the engine error it carries.
fn forced_post_commit_error(inner: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Query execution failed: Transaction committed successfully, but the checkpoint it \
         requires failed. Its changes are not in the WAL and may be lost on restart unless a \
         later CHECKPOINT succeeds; run CHECKPOINT rather than the statement again: {inner}"
    )
}

/// A forced post-commit checkpoint that failed with a storage error does not
/// latch: lbug says the commit's changes are not in the WAL, so only a later
/// CHECKPOINT keeps them, and ours must still run.
#[tokio::test]
async fn a_forced_post_commit_storage_failure_does_not_latch() {
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let result: Result<()> = store
        .with_conn(|_| {
            Err(forced_post_commit_error(
                "Storage exception: String dictionary index is outside the offset table.",
            ))
        })
        .await;
    assert!(result.is_err(), "the write's own error is still returned");
    assert!(!store.checkpoints.is_stopped());
    assert_eq!(setting(&store, "auto_checkpoint").await, "true");
}

/// lbug's real wording of a forced post-commit pool failure latches and arms
/// the one standalone attempt. If that attempt then fails with a storage error,
/// storage becomes the cause, so the skip names the storage recovery.
#[tokio::test]
async fn a_storage_failure_of_the_probe_makes_storage_the_cause() {
    use super::checkpoint::LatchingFailure;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let result: Result<()> = store
        .with_conn(|_| Err(forced_post_commit_error(&pool_error().to_string())))
        .await;
    assert!(result.is_err());
    assert!(
        store.checkpoints.is_stopped(),
        "a post-commit pool failure latches"
    );
    assert_eq!(store.checkpoints.cause(), Some(LatchingFailure::PoolFull));
    assert!(store.checkpoints.take_probe(), "it arms the one attempt");
    use crate::traits::VectorStore;
    let pool_skip = store
        .checkpoint()
        .await
        .expect_err("the probe is spent, so skipped");
    assert!(
        super::checkpoint::is_checkpoint_skip(&pool_skip),
        "the daemon must see the pool wording as a skip too: {pool_skip}"
    );

    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            let err = anyhow::anyhow!(
                "IO exception: Cannot write to file. path: ladybug.db.shadow numBytesWritten: 0. \
                 Error 112: There is not enough space on the disk.."
            );
            stop_checkpoints_after_failure(conn, &latch, &err, true);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(store.checkpoints.cause(), Some(LatchingFailure::Storage));
    let text = store.checkpoint().await.expect_err("skipped").to_string();
    assert!(text.contains("storage error"), "{text}");
}

/// An ordinary query that fails with a storage error (a damaged row, say) is
/// not a checkpoint failure: it must not switch checkpoints off.
#[tokio::test]
async fn an_ordinary_query_storage_failure_does_not_latch() {
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let result: Result<()> = store
        .with_conn(|_| {
            Err(anyhow::anyhow!(
                "Query execution failed: Storage exception: String dictionary index is outside \
                 the offset table."
            ))
        })
        .await;
    assert!(result.is_err());
    assert!(!store.checkpoints.is_stopped());
    assert_eq!(setting(&store, "auto_checkpoint").await, "true");
}

const DISK_FULL: &str = "Query execution failed: Storage exception: String dictionary index is \
                         outside the offset table.";

/// After a forced post-commit checkpoint fails with a storage error, lbug
/// keeps that commit out of the WAL. If our next CHECKPOINT then latches on a
/// storage error, nothing checkpoints before a restart, so the storage
/// messages must say a restart may lose those changes.
#[tokio::test]
async fn a_failed_forced_commit_is_named_in_the_storage_latch_messages() {
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let result: Result<()> = store
        .with_conn(|_| Err(forced_post_commit_error(DISK_FULL)))
        .await;
    assert!(result.is_err());
    assert!(
        !store.checkpoints.is_stopped(),
        "the forced failure does not latch"
    );
    assert!(store.checkpoints.has_unflushed_forced_commit());

    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_failure(conn, &latch, &anyhow::anyhow!(DISK_FULL), true);
            Ok(())
        })
        .await
        .unwrap();
    use crate::traits::VectorStore;
    let skip = store.checkpoint().await.expect_err("skipped").to_string();
    assert!(skip.contains("COPY FROM or CREATE INDEX"), "{skip}");
    assert!(skip.contains("may lose them"), "{skip}");
    let close = store.checkpoints.close_warning();
    assert!(close.contains("COPY FROM or CREATE INDEX"), "{close}");
}

/// The daemon decides whether to promise a retry from the store itself,
/// through the trait object it holds: no reason while a checkpoint can run or
/// the one probe is armed, and the skip's own message, forced-commit note
/// included, once the next checkpoint will be skipped.
#[tokio::test]
async fn the_skip_reason_follows_the_latch_through_the_store_trait() {
    use super::checkpoint_skip_reason;
    use crate::traits::VectorStore;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let as_trait: &dyn VectorStore = &store;
    assert_eq!(checkpoint_skip_reason(as_trait), None, "not latched");

    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_failure(conn, &latch, &post_commit_pool_error(), false);
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.checkpoints.is_stopped());
    assert_eq!(
        checkpoint_skip_reason(as_trait),
        None,
        "the probe is armed, so the next checkpoint runs"
    );
    assert!(store.checkpoints.take_probe());
    let spent = checkpoint_skip_reason(as_trait).expect("the probe is spent");
    assert!(spent.contains("buffer pool"), "{spent}");

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let as_trait: &dyn VectorStore = &store;
    let result: Result<()> = store
        .with_conn(|_| Err(forced_post_commit_error(DISK_FULL)))
        .await;
    assert!(result.is_err());
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_failure(conn, &latch, &anyhow::anyhow!(DISK_FULL), true);
            Ok(())
        })
        .await
        .unwrap();
    let storage = checkpoint_skip_reason(as_trait).expect("a storage latch skips");
    assert!(storage.contains("storage error"), "{storage}");
    assert!(storage.contains("may lose them"), "{storage}");
}

/// The shutdown loop's decision, run against a real store: a failure after
/// which checkpoints are skipped stops at once with the skip's message, and
/// every other line carries the note for a forced commit outside the WAL.
#[tokio::test]
async fn the_final_checkpoint_decision_reads_the_store() {
    use crate::daemon::checkpoint_notes::final_failure;
    use std::time::Duration;
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let result: Result<()> = store
        .with_conn(|_| Err(forced_post_commit_error(DISK_FULL)))
        .await;
    assert!(
        result.is_err(),
        "a forced commit outside the WAL, not latched"
    );
    let busy = anyhow::anyhow!("timeout waiting for active transactions");
    let wait = Duration::from_secs(1);
    assert!(
        final_failure(&busy, &store, 1, wait, false).is_none(),
        "not latched and before the deadline: retried"
    );
    let gave_up = final_failure(&busy, &store, 3, wait, true)
        .expect("past the deadline it stops")
        .to_string();
    assert!(gave_up.contains("may lose them"), "{gave_up}");

    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_failure(conn, &latch, &anyhow::anyhow!(DISK_FULL), true);
            Ok(())
        })
        .await
        .unwrap();
    let stopped = final_failure(&anyhow::anyhow!(DISK_FULL), &store, 1, wait, false)
        .expect("a latched store stops at once")
        .to_string();
    assert!(stopped.contains("stopped checkpoints"), "{stopped}");
    assert!(stopped.contains("may lose them"), "{stopped}");
}

/// Without a failed forced commit the storage messages carry no such note,
/// and a successful checkpoint clears the mark.
#[tokio::test]
async fn a_successful_checkpoint_clears_the_failed_forced_commit() {
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let result: Result<()> = store
        .with_conn(|_| Err(forced_post_commit_error(DISK_FULL)))
        .await;
    assert!(result.is_err());
    assert!(store.checkpoints.has_unflushed_forced_commit());
    use crate::traits::VectorStore;
    store
        .checkpoint()
        .await
        .expect("a healthy store checkpoints");
    assert!(!store.checkpoints.has_unflushed_forced_commit());

    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_failure(conn, &latch, &anyhow::anyhow!(DISK_FULL), true);
            Ok(())
        })
        .await
        .unwrap();
    let skip = store.checkpoint().await.expect_err("skipped").to_string();
    assert!(!skip.contains("COPY FROM"), "{skip}");
}

/// Set in the child process of [`latch_warnings_survive_a_full_disk_behind_stderr`].
const STDERR_CHILD: &str = "NEUROSTRATA_TEST_STDERR_CHILD";

/// The child half: with stderr on a full device, latch a store on a storage
/// error and close it dirty (the latch warning and the close warning go to
/// stderr), then open it again, which finds the WAL left behind and prints the
/// unclean-shutdown and WAL-recovery lines; the daemon's periodic and final
/// checkpoint warnings follow. As the control, `eprintln!` in the
/// same place panics. Does nothing unless the parent set [`STDERR_CHILD`].
#[tokio::test]
async fn stderr_child_latches_a_store() {
    let Ok(mode) = std::env::var(STDERR_CHILD) else {
        return;
    };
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
                stop_checkpoints_after_failure(conn, &latch, &anyhow::anyhow!(DISK_FULL), true);
                Ok(())
            })
            .await
            .unwrap();
        store.dirty.mark();
        assert!(store.checkpoints.is_stopped());
    }
    assert!(wal_len(&path) > 0, "the latched close left the WAL");
    let reopened = LadybugStore::for_testing(&path, 4).expect("the WAL replays");
    // The daemon's checkpoint warnings write to the same stderr: first on the
    // reopened store, which is not latched, then on one latched here.
    {
        use crate::daemon::checkpoint_notes::{final_failure, PeriodicNotes};
        use std::time::Duration;
        let busy = anyhow::anyhow!("timeout waiting for active transactions");
        let backoff: fn(u32) -> Duration = |_| Duration::from_secs(1);
        let minute = Duration::from_secs(60);
        PeriodicNotes::default().failed(&busy, &reopened, minute, backoff);
        assert!(final_failure(&busy, &reopened, 1, minute, false).is_none());

        let latch = reopened.checkpoints.clone();
        reopened
            .with_conn(move |conn| {
                stop_checkpoints_after_failure(conn, &latch, &anyhow::anyhow!(DISK_FULL), true);
                Ok(())
            })
            .await
            .unwrap();
        let disk = anyhow::anyhow!(DISK_FULL);
        PeriodicNotes::default().failed(&disk, &reopened, minute, backoff);
        assert!(final_failure(&disk, &reopened, 1, minute, false).is_some());
    }
    drop(reopened);
    if mode == "eprintln" {
        eprintln!("this write fails, and eprintln! panics");
    }
}

/// A warning written to a full disk must not panic the process. Runs this test
/// binary again three ways: with stderr in a file, to show the latch, close
/// and open-path lines are really printed; with stderr on /dev/full, where
/// they must not panic; and the `eprintln!` control on /dev/full, which must
/// fail, so the setup really breaks stderr.
#[cfg(unix)]
#[test]
fn latch_warnings_survive_a_full_disk_behind_stderr() {
    let full = std::path::Path::new("/dev/full");
    if !full.exists() {
        return; // macOS has no /dev/full
    }
    // The child's test path. If this file moves, the child matches no test,
    // prints nothing and exits 0, and the checks below fail loudly.
    const CHILD: &str = "store::ladybug::checkpoint_latch_tests::stderr_child_latches_a_store";
    let run = |mode: &str, stderr: std::fs::File| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([CHILD, "--exact", "--nocapture", "--test-threads=1"])
            .env(STDERR_CHILD, mode)
            .stdout(std::process::Stdio::null())
            .stderr(stderr)
            .status()
            .unwrap()
    };
    let full_disk = || std::fs::OpenOptions::new().write(true).open(full).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("stderr.log");
    assert!(run("latch", std::fs::File::create(&log).unwrap()).success());
    let printed = std::fs::read_to_string(&log).unwrap();
    for line in [
        "a checkpoint failed with a storage error",
        "closing with checkpoints stopped",
        "the last shutdown was not clean",
        "WARNING: checkpoint failed and checkpoints are stopped",
        "WARNING: checkpoint failed, so recent writes stay in the log until one succeeds. Retrying",
        "Final checkpoint refused (attempt 1), retrying",
        "ERROR: final checkpoint failed and checkpoints are stopped",
    ] {
        assert!(
            printed.contains(line),
            "the child never printed {line:?}:\n{printed}"
        );
    }

    assert!(
        run("latch", full_disk()).success(),
        "a store print panicked on a full disk"
    );
    assert!(
        !run("eprintln", full_disk()).success(),
        "eprintln! did not fail: /dev/full is not breaking stderr, so nothing was tested"
    );
}

/// A forced post-commit checkpoint that ran out of pool also leaves its commit
/// out of the WAL. When the one probe then fails with a storage error, the
/// storage skip error still carries the note.
#[tokio::test]
async fn a_forced_pool_failure_keeps_the_note_after_the_probe_fails() {
    let _guard = counter_lock().await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ladybug.db");
    let store = LadybugStore::for_testing(&path, 4).unwrap();
    let result: Result<()> = store
        .with_conn(|_| Err(forced_post_commit_error(&pool_error().to_string())))
        .await;
    assert!(result.is_err());
    assert!(store.checkpoints.has_unflushed_forced_commit());
    assert!(
        store.checkpoints.take_probe(),
        "the probe is armed, then spent here"
    );
    // While the pool is the cause, its messages carry the note too.
    use crate::traits::VectorStore;
    let pool_skip = store.checkpoint().await.expect_err("skipped").to_string();
    assert!(pool_skip.contains("BUFFER_POOL"), "{pool_skip}");
    assert!(
        pool_skip.contains("COPY FROM or CREATE INDEX"),
        "{pool_skip}"
    );
    let pool_close = store.checkpoints.close_warning();
    assert!(pool_close.contains("buffer-pool failure"), "{pool_close}");
    assert!(
        pool_close.contains("COPY FROM or CREATE INDEX"),
        "{pool_close}"
    );
    let latch = store.checkpoints.clone();
    store
        .with_conn(move |conn| {
            stop_checkpoints_after_failure(conn, &latch, &anyhow::anyhow!(DISK_FULL), true);
            Ok(())
        })
        .await
        .unwrap();
    let skip = store.checkpoint().await.expect_err("skipped").to_string();
    assert!(skip.contains("storage error"), "{skip}");
    assert!(skip.contains("COPY FROM or CREATE INDEX"), "{skip}");
}

/// Each engine switch that fails is reported, so the latch can warn that the
/// engine may keep retrying; the other switch is still tried.
#[test]
fn a_failed_engine_switch_is_reported_and_the_other_still_runs() {
    let tried = std::cell::RefCell::new(Vec::new());
    let failed = super::checkpoint::turn_off_engine_checkpoints(|call| {
        tried.borrow_mut().push(call.to_string());
        if call.contains("auto_checkpoint") {
            Err("connection is closed".to_string())
        } else {
            Ok(())
        }
    });
    assert_eq!(tried.borrow().len(), 2, "both switches are tried");
    assert_eq!(
        failed,
        vec![(
            "auto-checkpoint after commits",
            "connection is closed".to_string()
        )]
    );
    assert!(super::checkpoint::turn_off_engine_checkpoints(|_| Ok(())).is_empty());
}

/// Re-enabling the engine is all or nothing: when one CALL fails, the one that
/// succeeded is turned off again, so the latch never stays set beside an
/// engine that checkpoints on its own.
#[test]
fn a_partial_re_enable_turns_the_engine_back_off() {
    let calls = std::cell::RefCell::new(Vec::new());
    let on = super::checkpoint::re_enable_engine_checkpoints(|call| {
        calls.borrow_mut().push(call.to_string());
        if call == "CALL force_checkpoint_on_close=true" {
            Err("connection is closed".to_string())
        } else {
            Ok(())
        }
    });
    assert!(!on);
    assert!(
        calls
            .borrow()
            .iter()
            .any(|c| c == "CALL auto_checkpoint=false"),
        "auto-checkpoint, which did come back on, is turned off again: {:?}",
        calls.borrow()
    );
    assert!(
        !calls
            .borrow()
            .iter()
            .any(|c| c == "CALL force_checkpoint_on_close=false"),
        "the setting that never came back on is left alone: {:?}",
        calls.borrow()
    );

    // The reverse: checkpoint-on-close came back, auto-checkpoint did not.
    let calls = std::cell::RefCell::new(Vec::new());
    let on = super::checkpoint::re_enable_engine_checkpoints(|call| {
        calls.borrow_mut().push(call.to_string());
        if call == "CALL auto_checkpoint=true" {
            Err("connection is closed".to_string())
        } else {
            Ok(())
        }
    });
    assert!(!on);
    assert!(
        calls
            .borrow()
            .iter()
            .any(|c| c == "CALL force_checkpoint_on_close=false"),
        "checkpoint-on-close, which did come back on, is turned off again: {:?}",
        calls.borrow()
    );
    assert!(
        !calls
            .borrow()
            .iter()
            .any(|c| c == "CALL auto_checkpoint=false"),
        "auto-checkpoint never came back on, so it is left alone: {:?}",
        calls.borrow()
    );
    assert!(super::checkpoint::re_enable_engine_checkpoints(|_| Ok(())));
}
