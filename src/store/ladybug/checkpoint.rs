use anyhow::Result;
use lbug::Connection;
use std::path::PathBuf;
use std::sync::Arc;

/// The buffer-pool latch (#198, surfaced by #211).
///
/// A checkpoint that runs out of buffer pool stops checkpointing for the rest
/// of the process: such a checkpoint fails part way, keeps the pages it had
/// already added to ladybug.db, and leaves the WAL as it was, so every retry
/// fails the same way and grows the file again. The engine retries after each
/// write commit once the WAL is past its auto-checkpoint threshold (16 MB), and
/// the daemon every 30 s, so the file keeps growing for as long as writes come
/// in. The writes stay in the WAL, and a restart with a bigger pool
/// checkpoints them.
///
/// The latch is process-local and in memory: nothing persists it, so a new
/// process starts with the engine's checkpointing at its defaults.
#[derive(Clone)]
pub(super) struct CheckpointLatch {
    /// The store this latch belongs to. The status mirror is keyed by path, so
    /// two stores in one process cannot report each other's state.
    store_path: Arc<PathBuf>,
    /// Set once a checkpoint ran out of buffer pool; no checkpoint is attempted
    /// after it except the single `probe` below.
    stopped: Arc<std::sync::atomic::AtomicBool>,
    /// Whether one standalone CHECKPOINT may still be tried. Set when the
    /// failure came from the engine's post-commit checkpoint: that one runs
    /// inside a write, with the write's memory already held, while a standalone
    /// CHECKPOINT afterwards has the pool to itself and may well fit. It is
    /// taken (cleared) by the first attempt, so a second out-of-pool failure
    /// leaves the latch set and nothing retries -- the loop #198 removed.
    pub(super) probe: Arc<std::sync::atomic::AtomicBool>,
}

impl CheckpointLatch {
    pub(super) fn new(store_path: PathBuf) -> Self {
        Self {
            store_path: Arc::new(store_path),
            stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            probe: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn store_path(&self) -> &std::path::Path {
        self.store_path.as_path()
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Latch after a buffer-pool failure. Returns whether this call engaged the
    /// latch: a repeated failure finds it already set and changes nothing, so
    /// the config CALLs and the warning stay once-per-process.
    fn engage(&self, explicit: bool) -> bool {
        if self.stopped.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return false;
        }
        self.probe
            .store(!explicit, std::sync::atomic::Ordering::Release);
        crate::storage::snapshot::record_checkpoints_stopped(self.store_path(), true);
        true
    }

    /// Consume the one allowed standalone attempt, if there is one.
    pub(super) fn take_probe(&self) -> bool {
        self.probe.swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// A checkpoint succeeded while the latch was set and the engine's
    /// checkpointing is back on: clear the latch. The skip count stays, like
    /// every other running total in the status.
    fn clear(&self) {
        self.probe
            .store(false, std::sync::atomic::Ordering::Release);
        self.stopped
            .store(false, std::sync::atomic::Ordering::Release);
        crate::storage::snapshot::record_checkpoints_stopped(self.store_path(), false);
    }

    /// Count a checkpoint the latch skipped (#211). Distinct from a failure:
    /// nothing was attempted, so `checkpoint_failures` must not move.
    fn record_skip(&self) {
        crate::storage::snapshot::record_checkpoint_skip(self.store_path());
    }
}

/// After a checkpoint runs out of buffer pool, stop checkpointing for the rest
/// of this process (see [`CheckpointLatch`] for why).
///
/// `explicit` is our own CHECKPOINT; otherwise only the engine's post-commit
/// checkpoint counts, not an ordinary query that ran out of pool.
pub(super) fn stop_checkpoints_after_pool_failure(
    conn: &Connection,
    latch: &CheckpointLatch,
    err: &anyhow::Error,
    explicit: bool,
) {
    let text = err.to_string();
    if !text.contains("buffer pool is full")
        || !(explicit || text.contains("post-commit checkpoint failed"))
        || !latch.engage(explicit)
    {
        return;
    }
    if let Err(e) = conn.query("CALL auto_checkpoint=false") {
        tracing::warn!("could not turn off the engine's auto-checkpoint: {e}");
    }
    // The engine also checkpoints when the database closes.
    if let Err(e) = conn.query("CALL force_checkpoint_on_close=false") {
        tracing::warn!("could not turn off the engine's checkpoint on close: {e}");
    }
    eprintln!(
        "WARNING: a checkpoint ran out of buffer pool. Each failed attempt leaves pages behind in \
         ladybug.db, so checkpoints are off until one succeeds or the process restarts; writes \
         still reach the write-ahead log, which is why storage status now reports \
         checkpoints_stopped and counts skipped checkpoints in checkpoint_skips. Raise \
         NEUROSTRATA_BUFFER_POOL_BYTES (or store.buffer_pool_bytes; 0 lets the engine size it) \
         and restart to checkpoint them. See docs/ops/checkpoint-latch.md."
    );
}

/// Turn the engine's checkpointing back on after one succeeded while the latch
/// was set (#211). Nothing else re-enables it: the latch switched off
/// `auto_checkpoint` and `force_checkpoint_on_close` on the shared database
/// config, and leaving them off is what made a clean close leave a WAL behind.
///
/// If either CALL fails the latch stays, because the engine is still not
/// checkpointing on its own; the operator's restart is the recovery either way.
fn re_enable_checkpoints(conn: &Connection, latch: &CheckpointLatch) {
    let auto = conn.query("CALL auto_checkpoint=true");
    let on_close = conn.query("CALL force_checkpoint_on_close=true");
    if let Err(e) = &auto {
        tracing::warn!("could not turn the engine's auto-checkpoint back on: {e}");
    }
    if let Err(e) = &on_close {
        tracing::warn!("could not turn the engine's checkpoint-on-close back on: {e}");
    }
    if auto.is_err() || on_close.is_err() {
        return;
    }
    latch.clear();
    tracing::info!(
        "a checkpoint fit the buffer pool again; the engine's checkpointing is back on and the \
         buffer-pool latch is cleared"
    );
}

/// What [`guarded_checkpoint`] did (#211). A skip is not a failure: the latch
/// prevented the attempt, so the caller must not record a failed outcome.
pub(super) enum CheckpointRun {
    /// The latch is set and its one probe is spent: no CHECKPOINT was issued.
    Skipped,
    /// A CHECKPOINT was issued; this is its result.
    Attempted(Result<()>),
}

/// Our CHECKPOINT, skipped once checkpoints are stopped and stopping them on
/// a buffer-pool failure. Runs under the connection lock, so a write that
/// stopped them while this waited is seen.
pub(super) fn guarded_checkpoint(conn: &Connection, latch: &CheckpointLatch) -> CheckpointRun {
    let was_stopped = latch.is_stopped();
    if was_stopped && !latch.take_probe() {
        latch.record_skip();
        return CheckpointRun::Skipped;
    }
    let result = conn
        .query("CHECKPOINT")
        .map(|_| ())
        .map_err(anyhow::Error::from);
    match &result {
        Err(e) => stop_checkpoints_after_pool_failure(conn, latch, e, true),
        // The probe is what makes this reachable: a checkpoint issued while the
        // latch is set succeeded, so the pool has room and the engine's own
        // checkpointing can come back (#211).
        Ok(()) if was_stopped => re_enable_checkpoints(conn, latch),
        Ok(()) => {}
    }
    CheckpointRun::Attempted(result)
}
