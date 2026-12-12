# Restore Stash & Rollback Safety Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stop dead-stage sweeps from deleting sole-copy stashed companions, and stop rollback from deleting foreign files that replaced committed restore members.

**Architecture:** Hoist the fixed companion-suffix list to module scope so reclaim can reconstruct stash destinations from a stage dir name; restore stashes with an "existing dest wins" guard before deleting a dead stage dir; route rollback deletions through an identity check that never removes a file whose inode differs from the one this restore installed.

**Tech Stack:** Rust, `std::fs` (`symlink_metadata`, `rename`, `remove_file`), existing `same_staged_identity`.

**Spec:** `docs/superpowers/specs/2026-12-12-restore-stash-safety.md`

## Global Constraints

- Feature worktree path is given by the dispatcher; substitute `<feature-worktree>` with that absolute path in every command. Never commit a local absolute path into tracked docs (doc_gate rejects `/home/kenton` and `/tmp/opencode`).
- Build limit: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp <filter>`. One cargo process at a time.
- No `scripts/check-staged-quality.sh`, no `--all-targets`, no `#[ignore]`, no skipped tests, no weakened assertions, no stubs/TODO/deferrals.
- Commits use `--no-verify`; push uses `NEUROSTRATA_SKIP_GATE=1`.
- Owner merges only. PR body says `Refs #746`. Never `Closes #...`.
- No Beam model may write files. Implementation lane: IceMan `opencode-go/iceman-contributor-free` or Savant `opencode-go/subq-savant-1.4-free`.

## Review Focus

- Occupied companion dest at recovery time → must refuse reclaim and leave both files intact (Task 1 test 2).
- Non-UTF-8 target name in stage dir → must still recover the stash (Task 1 uses encoded bytes).
- Malformed / duplicate / out-of-range `stash-<index>` → must refuse reclaim, never delete (Task 1 test 3).
- Dangling symlink companion stashed as `stash-*` → must be recoverable by rename, not rejected as "not a file" (Task 1 code step allows symlink stash entries).
- Foreign file swapped into a committed dest → rollback must preserve it (Task 2 test 2).

---

### Task 1: Restore sole-copy stashes before reclaiming a dead stage dir

**Files:**
- Modify `<feature-worktree>/src/main.rs` — module const near `RESTORE_STAGE_MARKER`; `reclaim_dead_stage_dir`; local `companion_suffixes` in `copy_snapshot_into_place_verified`; `mod tests` near line 4694.
- Test: `<feature-worktree>/src/main.rs` (`mod tests`).

**Interfaces:**
- Consumes: `RESTORE_STAGE_MARKER`, `restore_stage_prefix`, `process_is_alive`, `same_staged_identity`, existing test helpers `restore_stage_leftovers`.
- Produces: `const RESTORE_COMPANION_SUFFIXES: [&str; 5]`; `fn restore_stage_target_name(stage_dir: &Path) -> Option<OsString>`; `reclaim_dead_stage_dir(&Path) -> io::Result<bool>` (signature unchanged, behavior extended).

- [ ] **Step 1: Write three failing tests in `mod tests`**

```rust
#[cfg(target_os = "linux")]
#[test]
fn dead_stage_reclaim_restores_the_only_copy_of_a_stashed_companion() {
    // stage .restored.restore-0-deadbeef with creator-pid=0 and stash-0=b"only-copy-wal"
    // reclaim_dead_stage_dir(&stage) == Ok(true)
    // !stage.exists()
    // appended(&root.join("restored"), ".wal") reads b"only-copy-wal"
}

#[cfg(target_os = "linux")]
#[test]
fn dead_stage_reclaim_refuses_when_companion_dest_is_occupied() {
    // same stage; pre-create root/restored.wal = b"newer-wal"
    // reclaim_dead_stage_dir(&stage) == Ok(false)
    // stash-0 still reads b"only-copy-wal"; dest still reads b"newer-wal"; stage exists
}

#[cfg(target_os = "linux")]
#[test]
fn dead_stage_reclaim_refuses_an_unknown_stash_index() {
    // stage with creator-pid=0 and stash-99=b"unknown"
    // reclaim_dead_stage_dir(&stage) == Ok(false)
    // stage exists; stash-99 reads b"unknown"
}
```

- [ ] **Step 2: Run them and confirm they fail**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp dead_stage_reclaim -- --nocapture`
Expected: FAIL (current reclaim deletes stash or returns wrong bool).

- [ ] **Step 3: Add the const and target-name helper**

```rust
const RESTORE_COMPANION_SUFFIXES: [&str; 5] = [
    ".wal", ".wal.checkpoint", ".store-state.json", ".shadow", ".pinned.tmp",
];

fn restore_stage_target_name(stage_dir: &std::path::Path) -> Option<std::ffi::OsString>;
```

Use `as_encoded_bytes()` + `rposition` on `.restore-` + `OsStr::from_encoded_bytes().to_os_string()`; return `None` when the target part is empty.

- [ ] **Step 4: Rewrite `reclaim_dead_stage_dir` scan + recovery**

Keep every existing refusal (dir-only, uid, marker file, pid, unknown entry). During the scan: `creator-pid` must be a regular file; `member-*` must be a regular file; `stash-<index>` must parse as `usize`, be `< RESTORE_COMPANION_SUFFIXES.len()`, be unique, and be a file or symlink; anything else returns `Ok(false)`. After the scan, parse `restore_stage_target_name(stage_dir)`; for each stash compute dest by pushing the suffix onto the target's `OsString` (same as local `appended`); if `symlink_metadata(dest).is_ok()` or `rename(stash, dest)` fails, return `Ok(false)` immediately; only after all stashes are restored call `remove_dir_all(stage_dir)` and `Ok(true)`.

- [ ] **Step 5: Replace the local companion array**

In `copy_snapshot_into_place_verified`, delete the local `companion_suffixes = [...]` array and iterate `RESTORE_COMPANION_SUFFIXES` instead. Behavior must stay byte-identical.

- [ ] **Step 6: Run Task 1 tests + neighboring regression tests**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp dead_stage_reclaim -- --nocapture`
Expected: PASS all 3.
Run: `... cargo test --bin neurostrata-mcp copy_snapshot_into_place -- --nocapture`
Expected: PASS including `copy_snapshot_into_place_reclaims_a_dead_restores_stage_directory`.

- [ ] **Step 7: Commit**

`git add src/main.rs docs/superpowers/specs/2026-12-12-restore-stash-safety.md docs/superpowers/plans/2026-12-12-restore-stash-safety.md && git commit --no-verify -m "fix(restore): restore sole-copy stashes before reclaiming dead stage (#746)"`

---

### Task 2: Rollback removes only our installed inode

**Files:**
- Modify `<feature-worktree>/src/main.rs` — rollback closure (~9305), new helper near `same_staged_identity`, `mod tests`.
- Test: `<feature-worktree>/src/main.rs` (`mod tests`).

**Interfaces:**
- Consumes: `same_staged_identity(before: &Metadata, after: &Metadata) -> bool`, `StagedMember.verified: Option<(File, Metadata)>`.
- Produces: `fn remove_installed_member_if_ours(dest: &Path, identity: Option<&std::fs::Metadata>)`.

- [ ] **Step 1: Write two failing tests**

```rust
#[test]
fn rollback_helper_removes_an_unchanged_installed_member() {
    // write dest=b"ours"; let meta = symlink_metadata(dest)
    // remove_installed_member_if_ours(&dest, Some(&meta))
    // assert !dest.exists()
}

#[test]
fn rollback_helper_preserves_a_foreign_replacement() {
    // write other=b"installed"; meta = metadata(other)
    // overwrite dest=b"foreign" (new inode)
    // remove_installed_member_if_ours(&dest, Some(&meta))
    // assert dest reads b"foreign"
}
```

- [ ] **Step 2: Run them; confirm failure**

Run: `... cargo test --bin neurostrata-mcp rollback_helper -- --nocapture`
Expected: FAIL (helper does not exist).

- [ ] **Step 3: Implement helper and wire rollback**

Helper: compute `ours = identity.map(|id| symlink_metadata(dest).map(|now| same_staged_identity(id, &now)).unwrap_or(false)).unwrap_or(false)`; call `remove_file(dest)` only when `ours`. In the rollback closure replace `let _ = std::fs::remove_file(&member.dest);` with `remove_installed_member_if_ours(&member.dest, member.verified.as_ref().map(|(_, m)| m));`. Do not change unwind order, companion restore, or stage removal.

- [ ] **Step 4: Run Task 2 + full restore test set**

Run: `... cargo test --bin neurostrata-mcp rollback_helper -- --nocapture` → PASS.
Run: `... cargo test --bin neurostrata-mcp copy_snapshot_into_place -- --nocapture` → PASS.

- [ ] **Step 5: Commit**

`git add src/main.rs && git commit --no-verify -m "fix(restore): never roll back a foreign dest on inode mismatch (#746)"`

---

### Task 3: Parent verification and PR hand-off

**Files:** none (verification only).

**Interfaces:**
- Consumes: the two commits above on branch `issue-746-pr-b`.

- [ ] **Step 1: Run the full bin test suite once**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp`
Expected: all PASS, zero ignored.

- [ ] **Step 2: Run doc gate**

Run: `... cargo test --bin neurostrata-mcp doc_gate_passes_on_live_repository -- --nocapture`
Expected: PASS.

- [ ] **Step 3: Run `git diff --check`, push branch**

`git diff --check b91b7923..HEAD`; `NEUROSTRATA_SKIP_GATE=1 git push -u origin issue-746-pr-b`. Open PR to `main` titled `fix(restore): protect sole-copy stashes and foreign dests (#746)`, body `Refs #746` plus the two findings and test evidence. Do not merge.

- [ ] **Step 4: Independent checker-free PASS, CI green, zero threads, gate-receipt at head**

Parent runs these; do not self-approve.
