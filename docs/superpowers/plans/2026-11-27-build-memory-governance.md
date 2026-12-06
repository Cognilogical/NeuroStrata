# Build Memory Governance Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bound concurrent Rust compilation at two processes, move new agent worktrees off tmpfs, and give the NeuroStrata daemon an independent memory backstop.

**Architecture:** A committed Cargo `rustc-wrapper` coordinates every checkout through per-user `flock` slots. OpenCode host configuration selects `/var/tmp/<agent>-worktrees` for new worktrees; a systemd user drop-in bounds the daemon. Integration tests measure process counts and host memory rather than inferring safety from configuration alone.

**Tech Stack:** Bash, Cargo configuration, `flock`, strict JSON, systemd user units, OpenCode V2 configuration.

**Spec:** `docs/superpowers/specs/2026-11-27-build-memory-governance-design.md`

## Global Constraints

- Permit at most two live `rustc` invocations across all NeuroStrata checkouts.
- Preserve the compiler argument vector and exact exit status.
- New OpenCode worktrees use `/var/tmp/<agent>-worktrees`; existing source worktrees are never moved or deleted.
- Remove only generated `target` directories after confirming their sessions are idle and recording checkout status.
- Configure daemon `MemoryHigh=5G` and `MemoryMax=6G`; do not change database buffer-pool sizing.
- Use `TMPDIR=/var/tmp/ns-tmp` and disk-backed targets for build verification.
- Do not include existing unrelated changes in any commit. Every Git mutation requires explicit owner confirmation at execution time.

## Review Focus

- Compiler arguments containing spaces and nonzero exits: expect unchanged delivery and status (Task 1, Steps 1–4).
- Terminated compilers: expect kernel lock release without manual stale-file cleanup (Task 1, Steps 1–4).
- Agent overrides of Cargo job counts: expect the semaphore still to cap running compilers (Task 4, Steps 1–2).
- Live or dirty existing worktrees: expect target-only cleanup to preserve source state (Task 3, Steps 3–6).
- Daemon restart and MCP reconnect: expect configured limits plus responsive storage status (Task 5, Steps 3–5).

---

### Task 1: Compiler Semaphore and Focused Tests

**Files:**

- Create: `scripts/rustc-memory-guard.sh`
- Create: `scripts/test-rustc-memory-guard.sh`

**Interfaces:**

- Consumes: Cargo wrapper convention `rustc-memory-guard.sh <rustc> [compiler args...]`.
- Produces: executable wrapper with optional test-only `NEUROSTRATA_RUSTC_LOCK_DIR`; production default `/var/tmp/neurostrata-rustc-$UID`.

- [ ] **Step 1: Write failing wrapper tests**

Create a Bash test runner following `scripts/test-staged-quality.sh` conventions (`set -euo pipefail`, temporary directories, named `run_test` cases, nonzero exit on failure). Use fake compiler scripts and an isolated lock directory under `/var/tmp`. Pin these assertions:

- empty invocation fails and creates no compiler marker;
- one argument containing spaces arrives as one argument, and fake exit `42` becomes wrapper exit `42`;
- three concurrent 2-second fake compilations report maximum active count `2`;
- after terminating a held fake compiler and its wrapper, another invocation acquires a slot and exits `0`;
- an unusable lock directory fails closed rather than invoking the fake compiler.

- [ ] **Step 2: Run tests before implementation**

Run: `TMPDIR=/var/tmp/ns-tmp bash scripts/test-rustc-memory-guard.sh`
Expected: FAIL because `scripts/rustc-memory-guard.sh` does not exist.

- [ ] **Step 3: Implement the wrapper**

Implement `rustc-memory-guard.sh` with two numbered slot files, dynamic Bash file descriptors, nonblocking attempts on both slots, and blocking acquisition when both are occupied. Create the lock directory with mode `0700`; execute `"$@"` without `eval`; release the selected descriptor on completion. Trap shell exits so abnormal wrapper termination does not retain an additional descriptor. Keep lock files themselves in place; flock state, not file existence, defines ownership.

- [ ] **Step 4: Run focused quality checks**

Run:

```bash
TMPDIR=/var/tmp/ns-tmp bash scripts/test-rustc-memory-guard.sh
bash -n scripts/rustc-memory-guard.sh scripts/test-rustc-memory-guard.sh
shellcheck scripts/rustc-memory-guard.sh scripts/test-rustc-memory-guard.sh
```

Expected: all tests PASS; syntax and ShellCheck exit `0`.

- [ ] **Step 5: Commit after explicit owner confirmation**

```bash
git add scripts/rustc-memory-guard.sh scripts/test-rustc-memory-guard.sh
git commit -m "fix: bound concurrent rustc processes"
```

### Task 2: Enable the Semaphore in Every Cargo Checkout

**Files:**

- Modify: `.cargo/config.toml`
- Modify: `docs/features-api/ops/building.md`
- Modify: `scripts/test-rustc-memory-guard.sh`
- Modify: `scripts/build.ps1`
- Modify: `.github/workflows/ci.yml`
- Modify: `.github/workflows/nightly.yml`
- Modify: `.github/workflows/release.yml`
- Modify: `docs/superpowers/specs/2026-11-27-build-memory-governance-design.md`

**Interfaces:**

- Consumes: `scripts/rustc-memory-guard.sh` from Task 1.
- Produces: Cargo defaults `build.jobs = 2` and `build.rustc-wrapper = "scripts/rustc-memory-guard.sh"` on Unix; supported empty `RUSTC_WRAPPER` overrides preserve Windows CI and `build.ps1` without the Bash semaphore.

- [ ] **Step 1: Add a failing configuration assertion**

Extend `scripts/test-rustc-memory-guard.sh` with a test that parses the repository `.cargo/config.toml` using Cargo's supported configuration behavior and asserts the wrapper path and two-job default. If stable Cargo cannot query these values, use an exact-text assertion rather than an unstable `cargo config -Z` flag. Add a second regression asserting all three Windows matrix workflows export empty `RUSTC_WRAPPER` in a Windows-only step and `build.ps1` clears it before Cargo; this assertion must fail before those overrides exist.

- [ ] **Step 2: Run the new assertion before configuration**

Run: `TMPDIR=/var/tmp/ns-tmp bash scripts/test-rustc-memory-guard.sh`
Expected: only the new configuration assertion FAILs.

- [ ] **Step 3: Configure Cargo and document behavior**

Add the `[build]` values from Interfaces while retaining the existing target-specific LLD rustflags. Document the Unix global two-compiler bound, one-time fingerprint rebuild, `/var/tmp` lock location and override, fail-closed behavior after lock-directory creation, and unchanged authority of explicit `CARGO_TARGET_DIR` overrides in `docs/features-api/ops/building.md`. Add Windows-only empty `RUSTC_WRAPPER` steps before Cargo in CI, nightly, and release matrices; clear it in `build.ps1`; document the same override for direct Windows Cargo use. Record the owner-approved Windows exception in the design spec.

- [ ] **Step 4: Verify configuration and shell tests**

Run: `TMPDIR=/var/tmp/ns-tmp bash scripts/test-rustc-memory-guard.sh`
Expected: all tests PASS.

- [ ] **Step 5: Commit after explicit owner confirmation**

```bash
git add .cargo/config.toml docs/features-api/ops/building.md scripts/test-rustc-memory-guard.sh scripts/build.ps1 .github/workflows/ci.yml .github/workflows/nightly.yml .github/workflows/release.yml docs/superpowers/specs/2026-11-27-build-memory-governance-design.md
git commit -m "build: enable cross-worktree rustc semaphore"
```

### Task 3: Move New Worktrees to Disk and Reclaim Idle Targets

**Files:**

- Modify: `$HOME/.config/opencode/opencode.json`
- Modify: `docs/features-api/ops/building.md`
- Remove generated only: the three idle tmpfs-backed worktree `target` directories

**Interfaces:**

- Consumes: documented OpenCode V2 `worktree.directory` setting.
- Produces: new-worktree root `/var/tmp/<agent>-worktrees`; no changes to existing worktree registration.

- [ ] **Step 1: Confirm containment and measure targets**

Run `opencode api GET /api/session/active` and `ps` for processes whose working directories are the three checkouts. Stop if any non-diagnostic session or process is active. Record `du -sb` for each target and `git status --porcelain=v1` for each source checkout.

- [ ] **Step 2: Validate the host configuration change before applying**

Parse the current strict JSON and confirm no existing top-level `worktree` key would be overwritten. Create `/var/tmp/<agent>-worktrees` with the current user's ownership. Add only:

```json
"worktree": { "directory": "/var/tmp/<agent>-worktrees" }
```

- [ ] **Step 3: Verify effective OpenCode configuration**

Run `opencode api GET /api/config` and parse the returned configuration document. Assert its `worktree.directory` equals `/var/tmp/<agent>-worktrees`. Do not create a disposable Git worktree for this check.

- [ ] **Step 4: Remove only verified idle generated targets**

Recheck idle state and the exact three absolute target paths. Remove those directories non-interactively; preserve every source checkout, log, stash, and branch.

- [ ] **Step 5: Verify source preservation and tmpfs recovery**

Repeat `git status --porcelain=v1` in all three checkouts and compare with Step 1. Confirm each target is absent, `/tmp` available space increased by approximately the measured target bytes, and `/var/tmp/<agent>-worktrees` is on the disk filesystem.

- [ ] **Step 6: Document migration semantics and commit repository documentation after explicit owner confirmation**

Record that existing worktrees remain at their current paths and only new worktrees use `/var/tmp/<agent>-worktrees`.

```bash
git add docs/features-api/ops/building.md
git commit -m "docs: describe disk-backed agent worktrees"
```

### Task 4: Concurrent Cargo Stress Verification

**Files:**

- Create: `/var/tmp/ns-memory-governance-results.json`

**Interfaces:**

- Consumes: Tasks 1–3.
- Produces: measured compiler concurrency and host-memory evidence; no repository source changes.

- [ ] **Step 1: Start four independent checks with hostile job overrides**

Select four idle existing checkouts with disk-backed targets. Launch one `cargo check --locked --bin neurostrata-mcp` per checkout with `CARGO_BUILD_JOBS=8`, `TMPDIR=/var/tmp/ns-tmp`, and distinct logs under `/var/tmp`. The override deliberately proves that per-process job settings cannot bypass the wrapper.

- [ ] **Step 2: Sample the actual invariant**

Once per second until all checks finish, record running `rustc` processes whose working directories belong to the selected checkouts, `MemAvailable`, `SwapFree`, `/proc/pressure/memory`, and tmpfs usage. Assert maximum running compiler count `<= 2`; do not count queued/stopped processes as running.

- [ ] **Step 3: Require command and host outcomes**

Expected: all four Cargo commands exit `0`; maximum running `rustc` count is `1` or `2`; no new global kernel OOM appears; swap is not full; final memory pressure returns near its pre-test baseline. Save raw maxima/minima, command statuses, timestamps, and log paths as strict JSON in `/var/tmp/ns-memory-governance-results.json`.

- [ ] **Step 4: Stop on failure without weakening the bound**

If any check fails, preserve its log and process evidence, interrupt its owning lane, and return to systematic debugging. Do not raise the two-slot limit to make the test pass.

### Task 5: Apply and Verify the Daemon Backstop

**Files:**

- Create: `$HOME/.config/systemd/user/neurostrata.service.d/memory.conf`
- Modify: `docs/features-api/ops/building.md`

**Interfaces:**

- Consumes: existing `neurostrata.service` with `Restart=always` and `RestartSec=2`.
- Produces: `MemoryHigh=5G`, `MemoryMax=6G`, and post-restart MCP health evidence.

- [ ] **Step 1: Record baseline**

Record `systemctl --user show neurostrata.service -p MemoryCurrent -p MemoryHigh -p MemoryMax`, daemon PID, and `neurostrata_storage_status` process/storage fields.

- [ ] **Step 2: Install the drop-in**

Create only the `[Service]` drop-in with the two values from Interfaces. Run `systemd-analyze --user verify` on the user unit if supported; otherwise run manager reload and rely on `systemctl show` validation. Do not alter the main unit or database configuration.

- [ ] **Step 3: Reload and restart**

Run `systemctl --user daemon-reload` and `systemctl --user restart neurostrata.service`. Wait for the existing restart policy to settle; do not repeatedly restart a failing service.

- [ ] **Step 4: Verify limits and recovery**

Assert `systemctl --user show` reports `MemoryHigh=5368709120` and `MemoryMax=6442450944` (or systemd's equivalent `5G`/`6G` rendering). Query `neurostrata_storage_status`; expect `role=daemon`, current RSS available, no new checkpoint failure, and a responsive result.

- [ ] **Step 5: Document and commit after explicit owner confirmation**

Document that the cap is a last-resort boundary, not a leak diagnosis, and name the journal/status commands used for future growth investigation.

```bash
git add docs/features-api/ops/building.md
git commit -m "docs: document daemon memory backstop"
```

### Task 6: Final Review and Tracked Handoff

**Files:**

- Modify only if review requires: files owned by Tasks 1–5.

**Interfaces:**

- Consumes: all prior verification outputs.
- Produces: reviewed implementation, extracted architectural memory, completed tracking task, and pushed commits.

- [ ] **Step 1: Run repository checks affected by the changes**

Run focused shell tests, formatting/lint for staged files, and `git diff --check`. Cargo full-suite execution is unnecessary for a wrapper/configuration-only change after Task 4 passes; do not claim unrun suites.

- [ ] **Step 2: Obtain independent review**

Use the checker/reviewer route required by project policy. Supply the spec, plan, diff, and raw stress results. Resolve every confirmed finding before completion.

- [ ] **Step 3: Extract and complete**

Store the measured OOM root cause and enforced invariants with `metadata.extracted_from=["neurostrata-ij28"]`, complete `neurostrata-ij28`, and create a separate tracked task if daemon RSS continues growing below the cap. Any such follow-up needs an assignee and next action; do not describe it as an untracked future item.

- [ ] **Step 4: Push after explicit owner confirmation**

Audit `git stash list`, confirm no unrelated files are staged, run `git pull --rebase` and `git push` only after owner approval, then verify `git status` reports up to date with origin. Never use the gate-skip escape hatch for a healthy database.
