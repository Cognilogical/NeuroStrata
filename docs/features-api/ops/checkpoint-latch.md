# The Checkpoint Latch

> **Why you care:** When a checkpoint cannot fit in the database engine's buffer
> pool, or fails with a storage error (damaged data, a full disk), NeuroStrata
> stops retrying it for the rest of the process. Writes keep
> landing, but they stay in the write-ahead log (WAL) until a checkpoint
> succeeds or the process is restarted with a bigger pool. Status now says so
> (`checkpoints_stopped`, `checkpoint_skips`), and this page is the recovery
> step.

---

## 1. What the latch is

A CHECKPOINT flushes the WAL into `ladybug.db`. It needs buffer-pool memory for
the pages it is writing. If the pool is too small for the work in the log, the
engine fails the checkpoint part way: the pages it had already added stay in
`ladybug.db`, the WAL is left as it was, and every retry fails the same way
while growing the file again.

The engine retries a checkpoint after each write commit once the WAL is past its
16 MB auto-checkpoint threshold, and the daemon asks for one every checkpoint
interval. On exactly the workload that exhausted the pool, that is a retry loop
that only grows the database.

So the first time a checkpoint runs out of buffer pool, NeuroStrata latches.
It does the same when our own CHECKPOINT fails with a storage error (the engine
reports `Storage exception` or `IO exception`): a retry fails the same way, and
each attempt grows `ladybug.db` and its `ladybug.db.shadow` file
(LadybugDB/ladybug#1595). On 2026-12-24 such a checkpoint was retried after
every commit until the shadow file reached 81 GB and filled the disk. A timeout
waiting for open transactions does not latch; it is retried as before.

When it latches:

- `CALL auto_checkpoint=false` and `CALL force_checkpoint_on_close=false` are
  issued on the shared database config;
- no further checkpoint is attempted, and each request the latch skips is
  counted;
- a warning is printed naming the error and its recovery.

The latch is **in memory and per process**. Nothing persists it: a restart
starts with the engine's checkpointing at its defaults, which is why restart is
the recovery step.

### One standalone attempt is still allowed

A buffer-pool failure that comes from a write's _post-commit_ checkpoint leaves
one standalone attempt armed, because that checkpoint runs inside the write with the
write's memory already held, while a standalone CHECKPOINT afterwards has the
pool to itself and may well fit. If that one attempt succeeds, the engine's
checkpointing is turned back on
(`CALL auto_checkpoint=true`, `CALL force_checkpoint_on_close=true`) and the
latch is cleared. Both settings must come back: if either CALL fails, the one
that succeeded is turned off again and the latch stays until a restart.

If it fails again, the latch stays and nothing retries. There is no retry loop:
the attempt is armed once per latch, not per interval. A storage failure arms no
attempt: a standalone CHECKPOINT fails the same way and grows the files again.
If the attempt itself fails with a storage error (a full disk, say), storage
becomes the latch's cause and its warning is printed.

A forced post-commit checkpoint (COPY FROM, CREATE INDEX) that fails with a
storage error does not latch at all: lbug reports that the commit's changes are
not in the WAL, so only a later CHECKPOINT keeps them. The next CHECKPOINT is
that one, and it latches if it fails the same way. A forced post-commit failure
of either kind is also remembered until one of our checkpoints succeeds: while
it is, the latch warning, skip error and close warning add that a restart may
lose those changes (unless the engine checkpointed since), and to save a copy of
the store directory first.

If turning the engine's own checkpointing off fails (the `CALL` itself errors,
which needs a broken connection), a warning says the engine may keep retrying
until restart. NeuroStrata's own checkpoints stay stopped either way.

## 2. What it costs while it is set

- New writes still commit: they go to the WAL, not to a lost buffer.
- `ladybug.db` stops growing (nothing is being flushed into it), but the **WAL
  grows** with the writes that arrive, and the 16 MB auto-checkpoint bound no
  longer applies because auto-checkpointing is off.
- Nothing in the WAL is lost on a clean restart: the next open replays it. A
  crash or a hard kill before that replay is the risk — everything since the
  last successful checkpoint is only in the log. The exception is a forced
  post-commit checkpoint that failed (above): lbug says its changes are not in
  the WAL and may be lost on restart unless a later CHECKPOINT succeeds. If
  that failure also poisoned the WAL, lbug refuses writes until restart, and
  the commit survives only if its record reached storage.
- Disk usage is the practical limit. "The WAL grows without the 16 MB bound"
  means until the latch clears, the process restarts, or the disk fills; it does
  not grow forever.

## 3. Seeing it in status

`storage_status` (the MCP tool and the daemon's `/storage/status`) reports two fields
for this. The path-only `neurostrata-mcp storage status` cannot see an
in-process latch, so it reports the defaults; `neurostrata-mcp status` probes
the daemon/store and does not report these fields.

| Field                 | Meaning                                                                                                                                                                                                  |
| :-------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `checkpoints_stopped` | `true` when this process has latched and is not checkpointing. `false` once a checkpoint succeeds again and both engine settings come back on, or after a restart.                                       |
| `checkpoint_skips`    | How many checkpoint requests the latch skipped, for the life of the process. Skips are counted **separately** from `checkpoint_failures`: a skip is not an attempt, so it never moves the failure count. |

`checkpoint_failures` counts periodic and explicit checkpoints that failed,
including one that could not get the store in time; a skip never moves it.
When the store has a readable state file, each failure is also saved there,
so the count is normally a total across restarts, not only this process. If
that save fails, only this process's in-memory count moves, and status shows
the larger of that and the saved count. A store showing one new failure and a
large `checkpoint_skips` is latched after a single failed attempt, not
repeatedly failing.

Both fields are optional in the JSON (serde defaults): an older client sees them
absent, and a status payload written before they existed still parses.

## 4. Recovery

1. Note the warning/status. If a warning says a COPY FROM or CREATE INDEX
   committed while its checkpoint failed, save a copy of the store directory
   before stopping: lbug kept those changes out of the WAL, so the replay may
   not bring them back. Then stop the process. Everything else is in the WAL,
   and the next open replays it.
2. For a storage error: free disk space if the disk is full, then restart. If
   the failure is a damaged store rather than a full disk, keep the WAL and see
   [`wal-recovery.md`](wal-recovery.md).
   For a buffer-pool failure, raise the pool and restart:

   ```bash
   # ~/.config/neurostrata/config.json
   { "store": { "buffer_pool_bytes": 805306368 } }
   ```

   The pool is configured in bytes only. Or, per process:

   ```bash
   NEUROSTRATA_BUFFER_POOL_BYTES=805306368 neurostrata-mcp daemon
   ```

   `0` hands sizing back to the engine (it sizes the pool to most of the
   machine's memory). Values below the floor are raised to it.

3. The restart replays the WAL and checkpoints it with the larger pool. Confirm
   with `storage_status`: `checkpoints_stopped` is `false`, `wal_bytes` is back
   near zero after the first checkpoint.

Do **not** delete a `*.wal` file to "fix" this. It holds the writes that are not
in `ladybug.db` yet. If a recovery open refuses, follow
[`wal-recovery.md`](wal-recovery.md) — the refused
bytes are preserved, not discarded.

### Why the next open says "the last shutdown was not clean"

A clean close normally checkpoints on the way out. With the latch set, the
checkpoint is skipped by design, so the WAL is still there and the next open
reports an unclean shutdown and preserves a copy of the log. That report is
expected in this one case; the open also names both causes and their recovery:
a larger-pool restart after a buffer-pool failure, or keeping the log and
freeing disk space after a storage error. The preserved copy is
a forensic artifact, not evidence of a crash.

When the latch cleared before the close (the standalone attempt succeeded), both
engine settings are back on, the close checkpoints, no WAL is left behind, and
the next open is clean.

## 5. What this does not do

- It does not resize the pool. Sizing is a configuration decision (see
  `store.buffer_pool_bytes`); the floor exists because a pool too small for a
  single query makes queries fail.
- It does not remove the retry loop's cause. It removes the retries.
- It does not persist the latch across restarts. A restart is the recovery.
