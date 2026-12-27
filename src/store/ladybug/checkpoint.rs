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
    /// Why the latch engaged: 0 not engaged, 1 a full buffer pool, 2 a storage
    /// error. Only the follow-up messages read it; each cause has its own
    /// recovery.
    cause: Arc<std::sync::atomic::AtomicU8>,
    /// Set when the engine's forced post-commit checkpoint (COPY FROM, CREATE
    /// INDEX) failed with a pool or storage error: lbug keeps that commit out
    /// of the WAL, so only a later successful CHECKPOINT keeps it. Cleared when
    /// one of ours succeeds. The latch messages read it, since a restart may
    /// then lose the commit.
    unflushed_forced_commit: Arc<std::sync::atomic::AtomicBool>,
}

/// Added to the latch messages (pool and storage) while
/// [`CheckpointLatch::has_unflushed_forced_commit`].
const UNFLUSHED_FORCED_COMMIT_NOTE: &str =
    " A COPY FROM or CREATE INDEX in this process committed while its checkpoint failed. Unless \
     the engine checkpointed since, lbug kept those changes out of the WAL, so a restart may lose \
     them. Save a copy of the store directory first. See \
     docs/features-api/ops/checkpoint-latch.md.";

impl CheckpointLatch {
    pub(super) fn new(store_path: PathBuf) -> Self {
        Self {
            store_path: Arc::new(store_path),
            stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            probe: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cause: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            unflushed_forced_commit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// The failure that engaged the latch, if it is set.
    pub(super) fn cause(&self) -> Option<LatchingFailure> {
        match self.cause.load(std::sync::atomic::Ordering::Acquire) {
            1 => Some(LatchingFailure::PoolFull),
            2 => Some(LatchingFailure::Storage),
            _ => None,
        }
    }

    /// Whether a forced post-commit checkpoint failed (pool or storage) and
    /// none of our checkpoints has succeeded since.
    pub(super) fn has_unflushed_forced_commit(&self) -> bool {
        self.unflushed_forced_commit
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The storage note, when it applies.
    pub(super) fn unflushed_note(&self) -> &'static str {
        if self.has_unflushed_forced_commit() {
            UNFLUSHED_FORCED_COMMIT_NOTE
        } else {
            ""
        }
    }

    /// What a dirty store closing with checkpoints stopped prints: its writes
    /// stay in the WAL, and the recovery for the latch's cause.
    pub(super) fn close_warning(&self) -> String {
        match self.cause() {
            Some(LatchingFailure::Storage) => format!(
                "{}{}",
                "WARNING: closing with checkpoints stopped after a storage error. The writes stay \
                 in the write-ahead log, so the next open replays them and reports an unclean \
                 shutdown. That report is expected here: keep the log, and free disk space if the \
                 disk is full. See docs/features-api/ops/checkpoint-latch.md.",
                self.unflushed_note()
            ),
            _ => format!(
                "{}{}",
                "WARNING: closing with checkpoints stopped after a buffer-pool failure. The writes \
                 stay in the write-ahead log, so the next open replays them and reports an unclean \
                 shutdown. That report is expected here: restart with a larger pool \
                 (NEUROSTRATA_BUFFER_POOL_BYTES or store.buffer_pool_bytes; 0 lets the engine size \
                 it) and the log is checkpointed. See docs/features-api/ops/checkpoint-latch.md.",
                self.unflushed_note()
            ),
        }
    }

    /// The error a skipped checkpoint returns: what stopped checkpoints and
    /// what the operator does about it. Both wordings begin with
    /// [`SKIPPED_PREFIX`], which [`is_checkpoint_skip`] looks for.
    pub(super) fn skip_message(&self) -> String {
        match self.cause() {
            Some(LatchingFailure::Storage) => format!(
                "checkpoint skipped: an earlier one failed with a storage error and a retry would \
                 grow ladybug.db and its shadow file; keep the WAL, free disk space if the disk is \
                 full, and restart.{}",
                self.unflushed_note()
            ),
            _ => format!(
                "checkpoint skipped: an earlier one ran out of buffer pool and a retry would \
                 grow ladybug.db; raise NEUROSTRATA_BUFFER_POOL_BYTES and restart.{}",
                self.unflushed_note()
            ),
        }
    }

    fn store_path(&self) -> &std::path::Path {
        self.store_path.as_path()
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Latch after a failure that latches. Says whether this call engaged the
    /// latch: a repeated failure finds it already set and changes nothing, so
    /// the config CALLs and the warning stay once-per-process.
    ///
    /// The one standalone probe is armed only for a post-commit pool failure:
    /// a standalone CHECKPOINT may fit a pool the write was also holding, but a
    /// storage error fails it the same way and grows the files again.
    fn engage(&self, kind: LatchingFailure, explicit: bool) -> Engaged {
        let code = match kind {
            LatchingFailure::PoolFull => 1,
            LatchingFailure::Storage => 2,
        };
        // The cause is stored before the latch is set, so a reader that sees
        // the latch also sees why. It only rises: a storage failure while a
        // pool latch is set (the probe failing on a full disk) makes storage
        // the cause, since freeing disk is then the recovery that matters.
        let before = self
            .cause
            .fetch_max(code, std::sync::atomic::Ordering::AcqRel);
        // The probe is armed before the latch is set, so a checkpoint that
        // sees the latch (a shutdown reading it before admission) also sees
        // the probe. Engaging runs under the connection lock, so no other
        // engage races this one.
        let already = self.stopped.load(std::sync::atomic::Ordering::Acquire);
        if !already {
            self.probe.store(
                !explicit && kind == LatchingFailure::PoolFull,
                std::sync::atomic::Ordering::Release,
            );
        }
        if self.stopped.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return if code > before {
                Engaged::Promoted
            } else {
                Engaged::Unchanged
            };
        }
        crate::storage::snapshot::record_checkpoints_stopped(self.store_path(), true);
        Engaged::New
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
        self.cause.store(0, std::sync::atomic::Ordering::Release);
        crate::storage::snapshot::record_checkpoints_stopped(self.store_path(), false);
    }

    /// Count a checkpoint the latch skipped (#211). Distinct from a failure:
    /// nothing was attempted, so `checkpoint_failures` must not move.
    fn record_skip(&self) {
        crate::storage::snapshot::record_checkpoint_skip(self.store_path());
    }

    /// Whether the next checkpoint will be skipped: the latch is set and its
    /// one probe is spent.
    pub(super) fn next_skips(&self) -> bool {
        self.is_stopped() && !self.probe.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether a checkpoint is skipped before it waits for the connection:
    /// the latch is set and its one probe is spent. Checking only under the
    /// lock would let a busy store turn a skip into a failed attempt (#211).
    /// [`guarded_checkpoint`] checks again under the lock.
    pub(super) fn skips_before_admission(&self) -> bool {
        if !self.next_skips() {
            return false;
        }
        self.record_skip();
        true
    }
}

/// What an open that found a WAL left behind adds: a process whose
/// checkpoints were latched off leaves exactly that WAL on a clean close.
pub(super) const LATCHED_CLOSE_OPEN_HINT: &str =
    "If that process logged `checkpoints_stopped`, it stopped checkpointing on purpose and this \
     log is what it left. After a checkpoint ran out of buffer pool, restart with a larger pool \
     (NEUROSTRATA_BUFFER_POOL_BYTES or store.buffer_pool_bytes; 0 lets the engine size it) so the \
     replay is checkpointed. After a storage error, keep this log and free disk space if the disk \
     was full. See docs/features-api/ops/checkpoint-latch.md.";

/// How every skipped-checkpoint error begins.
const SKIPPED_PREFIX: &str = "checkpoint skipped:";

/// Whether a checkpoint's error is the latch skipping it, not a failed
/// attempt: nothing ran, so callers neither count it nor retry it.
pub(crate) fn is_checkpoint_skip(err: &anyhow::Error) -> bool {
    err.to_string().starts_with(SKIPPED_PREFIX)
}

/// What [`CheckpointLatch::engage`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engaged {
    /// The latch was off and is now set.
    New,
    /// The latch was already set for a full pool; the cause is now storage.
    Promoted,
    /// The latch was already set for this cause or a stronger one.
    Unchanged,
}

/// The checkpoint failures that latch. Each one leaves the WAL as it was and
/// pages behind in ladybug.db and its shadow file, so a retry fails the same way
/// and grows them again (LadybugDB/ladybug#1595). Anything else, such as a
/// timeout waiting for open transactions, passes and is retried as before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LatchingFailure {
    /// The buffer pool could not hold the checkpoint (#198).
    PoolFull,
    /// The engine failed reading or writing its own storage: damaged data, or
    /// a full disk.
    Storage,
}

pub(super) fn latching_failure(text: &str) -> Option<LatchingFailure> {
    if text.contains("buffer pool is full") {
        Some(LatchingFailure::PoolFull)
    } else if text.contains("Storage exception") || text.contains("IO exception") {
        Some(LatchingFailure::Storage)
    } else {
        None
    }
}

/// Whether a write's error is the engine's post-commit checkpoint failing
/// rather than the write itself. lbug 0.23.1 reports a forced post-commit
/// checkpoint (COPY FROM, CREATE INDEX on a large ART) as "Transaction committed
/// successfully, but the checkpoint it requires failed. ...". Its automatic
/// post-commit checkpoint only prints a warning to stderr, which NeuroStrata
/// cannot see.
fn is_post_commit_checkpoint_failure(text: &str) -> bool {
    text.contains("but the checkpoint it requires failed")
}

/// After a checkpoint fails in a way a retry repeats, stop checkpointing for
/// the rest of this process (see [`CheckpointLatch`] and [`latching_failure`]).
///
/// `explicit` is our own CHECKPOINT; otherwise only the engine's forced
/// post-commit checkpoint counts, not an ordinary query that failed.
///
/// A forced post-commit checkpoint that fails with a storage error does not
/// latch: lbug says that commit's changes are not in the WAL, so only a later
/// CHECKPOINT keeps them. Our next CHECKPOINT is that one, and it latches if it
/// fails the same way.
pub(super) fn stop_checkpoints_after_failure(
    conn: &Connection,
    latch: &CheckpointLatch,
    err: &anyhow::Error,
    explicit: bool,
) {
    let text = err.to_string();
    let Some(kind) = latching_failure(&text) else {
        return;
    };
    let post_commit = is_post_commit_checkpoint_failure(&text);
    if !explicit && post_commit {
        latch
            .unflushed_forced_commit
            .store(true, std::sync::atomic::Ordering::Release);
    }
    if !explicit && (!post_commit || kind == LatchingFailure::Storage) {
        return;
    }
    match latch.engage(kind, explicit) {
        Engaged::Unchanged => return,
        // The engine's checkpointing is already off; say what changed.
        Engaged::Promoted => {
            warn_latched(latch, kind, &text);
            return;
        }
        Engaged::New => {}
    }
    // A failed switch leaves the engine checkpointing on its own, retrying the
    // failure the latch exists to stop; our own checkpoints stay skipped. Said
    // on stderr, beside the latch warning, so the operator sees it.
    for (what, e) in
        turn_off_engine_checkpoints(|call| conn.query(call).map(|_| ()).map_err(|e| e.to_string()))
    {
        crate::util::stderr_line(format_args!(
            "WARNING: could not turn off the engine's {what} ({e}); it may keep retrying the \
             failed checkpoint until restart. NeuroStrata's own checkpoints stay stopped."
        ));
    }
    warn_latched(latch, kind, &text);
}

/// Turn off the engine's auto-checkpoint and its checkpoint on close, through
/// `query`. Returns each switch that failed, as (what it is, the error), so
/// the caller can warn that the engine may keep retrying.
pub(super) fn turn_off_engine_checkpoints(
    query: impl Fn(&str) -> std::result::Result<(), String>,
) -> Vec<(&'static str, String)> {
    [
        (
            "CALL auto_checkpoint=false",
            "auto-checkpoint after commits",
        ),
        // The engine also checkpoints when the database closes.
        (
            "CALL force_checkpoint_on_close=false",
            "checkpoint on close",
        ),
    ]
    .into_iter()
    .filter_map(|(call, what)| query(call).err().map(|e| (what, e)))
    .collect()
}

/// The warning printed when checkpoints stop: what failed and its recovery.
fn warn_latched(latch: &CheckpointLatch, kind: LatchingFailure, text: &str) {
    match kind {
        LatchingFailure::PoolFull => crate::util::stderr_line(format_args!(
            "WARNING: a checkpoint ran out of buffer pool. Each failed attempt leaves pages behind \
             in ladybug.db, so checkpoints are off until one succeeds or the process restarts; \
             writes still reach the write-ahead log, which is why storage status now reports \
             checkpoints_stopped and counts skipped checkpoints in checkpoint_skips. Raise \
             NEUROSTRATA_BUFFER_POOL_BYTES (or store.buffer_pool_bytes; 0 lets the engine size it) \
             and restart to checkpoint them. See docs/features-api/ops/checkpoint-latch.md.{}",
            latch.unflushed_note()
        )),
        LatchingFailure::Storage => crate::util::stderr_line(format_args!(
            "WARNING: a checkpoint failed with a storage error: {text}. Each failed attempt grows \
             ladybug.db and its shadow file, so checkpoints are off until one succeeds or the \
             process restarts; writes still reach the write-ahead log unless the engine now refuses \
             them (then only a restart helps), and storage status reports checkpoints_stopped. Do \
             not delete the WAL. Free disk space if the disk is full, then \
             restart. See docs/features-api/ops/checkpoint-latch.md.{}",
            latch.unflushed_note()
        )),
    }
}

/// Turn the engine's checkpointing back on after one succeeded while the latch
/// was set (#211). Nothing else re-enables it: the latch switched off
/// `auto_checkpoint` and `force_checkpoint_on_close` on the shared database
/// config, and leaving them off is what made a clean close leave a WAL behind.
///
/// If either CALL fails the latch stays, because the engine is still not
/// checkpointing on its own; the operator's restart is the recovery either way.
fn re_enable_checkpoints(conn: &Connection, latch: &CheckpointLatch) {
    if !re_enable_engine_checkpoints(|call| conn.query(call).map(|_| ()).map_err(|e| e.to_string()))
    {
        return;
    }
    latch.clear();
    tracing::info!(
        "a checkpoint succeeded again; the engine's checkpointing is back on and the checkpoint \
         latch is cleared"
    );
}

/// Turn both engine settings back on through `query`, all or nothing: if one
/// CALL fails, the one that succeeded is turned off again, so a latch that
/// stays set never sits beside an engine that checkpoints on its own. Returns
/// whether both are on.
pub(super) fn re_enable_engine_checkpoints(
    query: impl Fn(&str) -> std::result::Result<(), String>,
) -> bool {
    let auto = query("CALL auto_checkpoint=true");
    let on_close = query("CALL force_checkpoint_on_close=true");
    if let Err(e) = &auto {
        tracing::warn!("could not turn the engine's auto-checkpoint back on: {e}");
    }
    if let Err(e) = &on_close {
        tracing::warn!("could not turn the engine's checkpoint-on-close back on: {e}");
    }
    let back_off = match (auto.is_ok(), on_close.is_ok()) {
        (true, true) => return true,
        (false, false) => return false,
        (true, false) => (
            "CALL auto_checkpoint=false",
            "auto-checkpoint after commits",
        ),
        (false, true) => (
            "CALL force_checkpoint_on_close=false",
            "checkpoint on close",
        ),
    };
    // Only the setting that did come back on is turned off again.
    if let Err(e) = query(back_off.0) {
        crate::util::stderr_line(format_args!(
            "WARNING: could not turn the engine's {} back off ({e}) after a partial re-enable; \
             it may keep checkpointing on its own until restart.",
            back_off.1
        ));
    }
    false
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
/// a failure that latches. Runs under the connection lock, so a write that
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
        Err(e) => stop_checkpoints_after_failure(conn, latch, e, true),
        // The probe is what makes this reachable: a checkpoint issued while the
        // latch is set succeeded, so the pool has room and the engine's own
        // checkpointing can come back (#211).
        Ok(()) if was_stopped => {
            latch
                .unflushed_forced_commit
                .store(false, std::sync::atomic::Ordering::Release);
            re_enable_checkpoints(conn, latch);
        }
        Ok(()) => latch
            .unflushed_forced_commit
            .store(false, std::sync::atomic::Ordering::Release),
    }
    CheckpointRun::Attempted(result)
}
