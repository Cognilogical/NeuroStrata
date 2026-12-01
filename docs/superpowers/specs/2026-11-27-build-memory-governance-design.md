# Build Memory Governance Design

## Outcome

Prevent NeuroStrata's parallel agent lanes from exhausting host memory while
retaining two concurrent Rust compiler invocations. New OpenCode worktrees and
their default Cargo targets must live on disk rather than memory-backed `/tmp`.
The daemon must have an independent last-resort memory boundary.

Success means four simultaneous Cargo commands produce no more than two live
`rustc` children, new worktrees resolve below a host-selected disk-backed
directory under `/var/tmp`, the daemon has `MemoryMax=6G`, and the host retains
memory headroom throughout a repeated concurrent-check stress test.

## Evidence and scope

Kernel OOM records and live process tables established aggregate resource
exhaustion, not a single faulty compiler:

- At 15:11, eight `rustc` processes held approximately 19 GiB RSS while the
  daemon held approximately 3.4 GiB.
- Earlier events killed individual 4.1–4.2 GiB `rustc` processes and a
  3.1–3.9 GiB daemon.
- `/tmp` reached 13 GiB used; 8.9 GiB was agent worktree data, primarily three
  Cargo target directories. Swap was fully consumed at the observed peak.
- Interrupting all worker sessions and stopping their compilers restored
  approximately 20 GiB available memory without source changes.

Daemon growth remains separately observable through `src/procmem.rs`; this
design does not claim a daemon leak or alter database sizing. Existing
uncommitted user files are out of scope.

## Approaches considered

1. **Selected: cross-process compiler semaphore, disk worktrees, daemon cap.**
   Enforcement remains effective across independent agents and overrides of
   `CARGO_BUILD_JOBS`. Disk placement removes the largest tmpfs consumer. The
   daemon cap is an independent backstop.
2. Per-command `CARGO_BUILD_JOBS=2` only. Simple, but ten agents can still
   launch twenty compilers; environment and `--jobs` overrides defeat it.
3. A cgroup memory cap only. Contains system-wide impact, but permits severe
   swapping and does not bound process count or tmpfs consumption.

## Components

### Cross-process Rust compiler semaphore

Add `scripts/rustc-memory-guard.sh`, a Bash wrapper around Cargo's real `rustc`
invocation. It uses `flock` and two per-user slot files below
`/var/tmp/neurostrata-rustc-$UID`; the directory is mode `0700`.

For each invocation, the wrapper tries both slots non-blockingly. If neither is
available, it waits on the first slot and retries acquisition. It executes the
argument vector unchanged, propagates its exact exit status, and releases the
slot on every exit path. No compiler output is captured or rewritten. Missing
`flock`, an unusable lock directory, or an empty argument vector fails closed
with a diagnostic rather than running an unbounded compiler.

Configure `.cargo/config.toml` with:

```toml
[build]
jobs = 2
rustc-wrapper = "scripts/rustc-memory-guard.sh"
```

Cargo resolves the wrapper relative to each worktree, so the same committed
configuration applies in the root checkout and every PR worktree. `jobs = 2`
also limits non-Rust build work within one Cargo process; the semaphore is the
cross-process invariant when agents override job counts. Adding a wrapper
changes Cargo's artifact fingerprints, so the first build after rollout may
recompile dependencies. On Windows and macOS the wrapper is disabled:
`scripts/build.ps1` and the Windows and macOS CI jobs clear `$env:RUSTC_WRAPPER`
to an empty value, per owner approval, so the Bash semaphore cannot execute there
(the macOS runner image ships no `flock`). Direct Windows users should set
`$env:RUSTC_WRAPPER = ''`; direct macOS shell users should export an empty
`RUSTC_WRAPPER`. The Linux two-slot semaphore remains the enforced cross-process
bound; environments without `flock` fail closed.

### Disk-backed OpenCode worktrees

Add the documented top-level setting to `$HOME/.config/opencode/opencode.json`,
using the host-selected disk-backed directory:

```json
"worktree": {
  "directory": "/var/tmp/<agent>-worktrees"
}
```

This changes only newly created worktrees. Existing worktrees stay registered
at their current paths; no session, branch, or source checkout is deleted.
After verifying their sessions are idle, remove only the generated `target`
directories in the three idle tmpfs-backed worktrees to release approximately
8 GiB. Preserve all source worktrees and logs. Confirm `git status` in each
affected checkout before and after cleanup.

### Daemon last-resort boundary

Add a systemd user drop-in for `neurostrata.service` containing:

```ini
[Service]
MemoryHigh=5G
MemoryMax=6G
```

`MemoryHigh` throttles growth before the hard limit. `MemoryMax` lets the
existing `Restart=always` policy recover if the daemon crosses 6 GiB instead of
allowing a host-wide OOM. This is deliberately a backstop, not evidence of a
leak. Reload the user manager and restart the daemon during implementation;
record pre/post RSS and confirm MCP storage status responds after recovery.

## Error handling and compatibility

- The wrapper supports paths and arguments containing spaces by preserving
  `"$@"` and never evaluating compiler arguments as shell source.
- Lock files are per UID, avoiding cross-user ownership failures in `/var/tmp`.
- A killed compiler releases its kernel-held flock automatically.
- The wrapper does not serialize Cargo test executables, Cargo itself, or
  arbitrary non-Rust processes; its measured invariant is live `rustc` count.
- Existing `CARGO_TARGET_DIR` overrides remain authoritative. New worktrees on
  disk make the default safe without invalidating those explicit disk targets.
- No automatic removal of existing worktrees, stashes, logs, or source files is
  permitted.

## Verification

1. `bash -n scripts/rustc-memory-guard.sh` and ShellCheck, using the project's
   existing ShellCheck route.
2. Unit-style wrapper probes with fake compiler commands:
   - arguments and exit status pass through unchanged;
   - three simultaneous invocations never exceed two active children;
   - a killed child releases its slot for a subsequent invocation;
   - empty invocation fails without executing anything.
3. Run four concurrent lightweight `cargo check --locked --bin neurostrata-mcp`
   commands in separate existing checkouts. Sample process state every second;
   assert at most two running `rustc` processes whose arguments belong to those
   checkouts. Use `TMPDIR=/var/tmp/ns-tmp` and disk targets.
4. Confirm OpenCode's effective configuration reports the host-selected
   disk-backed `worktree.directory`; do not create a disposable Git worktree
   solely for this test.
5. Confirm `systemctl --user show neurostrata.service` reports the configured
   high/max values, and query `neurostrata_storage_status` after restart.
6. After target-only cleanup, confirm `/tmp` usage falls by the measured target
   total and source checkout status is unchanged.
7. Repeat the concurrent checks while recording `free`, swap, PSI, and tmpfs.
   Pass requires no global kernel OOM, no full swap, and observable memory
   headroom; report actual peak compiler RSS rather than assuming the two-job
   limit alone proves a fixed RAM bound.

## Rollout and follow-up

Apply host configuration first to prevent new tmpfs worktrees, then install the
wrapper and daemon drop-in, clean only verified idle generated targets, and run
verification. Resume PR lanes gradually after the stress test passes. Persist
the measured evidence and the two-compiler invariant in NeuroStrata when the
implementation task completes.
