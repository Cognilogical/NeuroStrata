# Issue #778 Restore Residuals Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use
> superpowers:subagent-driven-development (recommended) or
> superpowers:executing-plans to implement this plan task-by-task. Steps use
> checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close PR #753 P1-B and P2-1..P2-5 still present on main, and pin the
already-fixed P1-A, without weakening #746/#780 guarantees.

**Architecture:** One module (`src/main.rs` restore helpers) plus its co-change
doc. Identity gains ctime; rollback deletes through a private quarantine;
reclaim reserves every stash with a hard link, re-validates entries, and uses a
non-recursive directory removal; retained stages are reported and same-process
stages become reclaimable through a live-stage registry.

**Tech Stack:** Rust (std, libc), existing bin tests in `src/main.rs`.

**Spec:** `docs/superpowers/specs/2026-12-14-issue-778-restore-residuals-design.md`

## Global Constraints

- No full-workspace `cargo test`; serialize cargo with
  `flock /var/tmp/ns-test.lock`; focused tests plus `cargo check` only.
- No sleeps or timing-race oracles in tests.
- `src/main.rs` changes require a `docs/features-api/cli-reference.md`
  co-change.
- Commit messages use the witty Bill Murray persona.

## Review Focus

- A foreign file swapped into a destination exactly when rollback or reclaim
  undoes work must survive.
- A sole-copy stash must never leave the stage unless a destination copy is
  already durable.
- A planted entry in a stage must never be deleted by the sweep.
- Non-Linux builds must still compile and must not start reclaiming.

---

### Task 1: Identity includes ctime (P2-1)

**Files:** Modify `src/main.rs` (`same_staged_identity`), Test `src/main.rs`
(`mod tests`).

**Interfaces:** Produces: `same_staged_identity(&Metadata, &Metadata) -> bool`
unchanged signature, stricter unix comparison.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn staged_identity_rejects_a_same_length_inode_rewrite() {
    let root = std::env::temp_dir().join(format!("mcp-restore-identity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("member");
    std::fs::write(&path, b"AAAA").unwrap();
    let before = std::fs::symlink_metadata(&path).unwrap();
    std::fs::write(&path, b"BBBB").unwrap();
    let after = std::fs::symlink_metadata(&path).unwrap();
    assert_eq!(before.len(), after.len());
    assert!(!same_staged_identity(&before, &after),
        "a same-length rewrite must change the identity");
    let _ = std::fs::remove_dir_all(&root);
}
```

- [ ] **Step 2: Run it and watch it fail**

`flock /var/tmp/ns-test.lock cargo test --bin neurostrata-mcp staged_identity_rejects_a_same_length_inode_rewrite -- --nocapture`
Expected: FAIL because `(dev, ino, len)` is unchanged.

- [ ] **Step 3: Add ctime to the unix identity**

```rust
before.ctime() == after.ctime() && before.ctime_nsec() == after.ctime_nsec()
```

- [ ] **Step 4: Re-run the test**

Expected: PASS.

- [ ] **Step 5: Commit** (persona message, e.g. "Groundhog checked the inode twice; the second time it was somebody else.")

### Task 2: Rollback deletes only through a verified quarantine (P1-B)

**Files:** Modify `src/main.rs` (`remove_installed_member_if_ours`, rollback
closure), Test `src/main.rs`.

**Interfaces:** Produces:
`remove_installed_member_if_ours(dest: &Path, identity: Option<&Metadata>, stage_dir: &Path, slot: usize) -> bool`.
Returns true when the destination no longer holds a foreign entry.

- [ ] **Step 1: Write failing tests**

  - Foreign replacement: create `installed`, take metadata, replace `dest`
    with different bytes, call the helper with a stage dir; assert `dest`
    still reads the foreign bytes and the helper returned false.
  - Owned member: unchanged dest is removed and the helper returns true.
  - If the quarantine is occupied by a second foreign file, the first
    foreign entry is preserved in the stage (never deleted).

- [ ] **Step 2: Run and watch them fail** (helper signature mismatch is the
      expected first failure; implement the signature in Step 3).

- [ ] **Step 3: Implement**

Move `dest` to `stage_dir/discard-<slot>` with `std::fs::rename`, inspect the
moved entry with `symlink_metadata`, delete only when
`same_staged_identity(identity, &moved)`; otherwise `rename_noreplace` it back
and return false.

- [ ] **Step 4: Re-run the focused tests**; then the existing rollback tests.

- [ ] **Step 5: Commit.**

### Task 3: Reclaim reserves all stashes before deleting any (P2-2)

**Files:** Modify `src/main.rs` (`reclaim_dead_stage_dir`), Test `src/main.rs`.

- [ ] **Step 1: Write the failing multi-stash test**

Stage with `stash-0`, `stash-1`; `dest-0` empty, `dest-1` occupied. Call
reclaim. Assert: returns false; `stash-0` and `stash-1` still in the stage;
`dest-0` absent (reservation undone); `dest-1` unchanged.

- [ ] **Step 2: Watch it fail**: current code moves `stash-0` to `dest-0` and
      then refuses on `stash-1`.

- [ ] **Step 3: Implement**

For each stash in index order call `std::fs::hard_link(&stash, &dest)`.
On any error undo the recorded links via the quarantine helper from Task 2 and
return `Ok(false)`. Only after every link succeeds delete the stash names and
the stage.

- [ ] **Step 4: Re-run** the three existing reclaim tests plus the new one.

- [ ] **Step 5: Commit.**

### Task 4: Reclaim cleans only re-validated entries (P2-3)

**Files:** Modify `src/main.rs` (scan records entry identities; cleanup step),
Test `src/main.rs`.

- [ ] **Step 1: Write the failing test**

Split the scan and cleanup into helpers so the test can: scan a valid stage,
plant `intruder` in it, run cleanup, and assert `intruder` still exists and the
stage is retained.

- [ ] **Step 2: Watch it fail**: current `remove_dir_all` deletes `intruder`.

- [ ] **Step 3: Implement**

Re-read the stage; every entry must match a scanned `(name, kind, dev, ino,
len, ctime)`; unlink each expected entry; finish with
`std::fs::remove_dir(stage_dir)` (non-recursive). On mismatch return
`Ok(false)` after undoing stash reservations.

- [ ] **Step 4: Re-run** reclaim tests.

- [ ] **Step 5: Commit.**

### Task 5: Loud retention and same-process reclaim (P2-4)

**Files:** Modify `src/main.rs` (live-stage registry, reclaim pid check,
restore call sites), Test `src/main.rs`.

- [ ] **Step 1: Write failing tests**

  - `retained_stage_warning_names_the_stage_dir`: the formatting helper for a
    retained stage contains the path.
  - `same_process_dead_stage_is_reclaimable`: marker pid = current pid, stage
    not registered -> reclaim succeeds.
  - `same_process_live_stage_is_refused`: register it -> reclaim refuses.

- [ ] **Step 2: Watch them fail.**

- [ ] **Step 3: Implement**

`static LIVE_STAGES: OnceLock<Mutex<HashSet<PathBuf>>>`; insert on creation,
remove on delete/retention. Reclaim: same pid is refused only when the path is
registered live; other pids still use `process_is_alive`. Both restore call
sites emit `eprintln!("warning: ...")` when the helper returns false.

- [ ] **Step 4: Re-run focused tests.**

- [ ] **Step 5: Commit.**

### Task 6: Integration-level commit-path tests (P2-5)

**Files:** Modify `src/main.rs` (`#[cfg(test)] mod restore_commit_hook` and
hook points in `copy_snapshot_into_place_verified`), Test `src/main.rs`.

- [ ] **Step 1: Write the failing tests**

  - `restore_commit_rollback_preserves_a_swapped_foreign_dest`: arm a hook that
    swaps the installed destination for a foreign file after member 0's
    rename; the identity check must roll back and the foreign bytes must
    survive.
  - `restore_stashing_unwind_restores_already_stashed_companions`: arm a hook
    that fails the second companion stash; the first companion must be back at
    its destination and the stage retained only for the failed stash.

- [ ] **Step 2: Watch them fail** (hook absent -> no swap/failure occurs).

- [ ] **Step 3: Implement the cfg(test) hook module and call it at the two
      points; production builds contain no hook.**

- [ ] **Step 4: Re-run focused tests.**

- [ ] **Step 5: Commit.**

### Task 7: Docs, dispositions, verification

**Files:** Modify `docs/features-api/cli-reference.md`.

- [ ] **Step 1: Update the restore paragraph** to state: reclaim reserves every
      stash before deleting any; on refusal all stashes stay; cleanup unlinks only
      re-validated entries; retained stages are reported; same-process stages are
      reclaimable once retained; rollback quarantines and verifies before delete;
      identity includes ctime on Unix.
- [ ] **Step 2: Run** `cargo fmt --check`, `git diff --check`, the focused
      restore tests, `cargo check`, and the strict task gate.
- [ ] **Step 3: Commit** the doc with the code it describes.

## Self-review

- Spec coverage: P1-A regression row (verified, existing tests), P1-B Task 2,
  P2-1 Task 1, P2-2 Task 3, P2-3 Task 4, P2-4 Task 5, P2-5 Task 6.
- Every task has a RED test before code and a focused re-run.
- Types: `remove_installed_member_if_ours` gains `stage_dir`/`slot` in Task 2
  and is reused by Task 3.
