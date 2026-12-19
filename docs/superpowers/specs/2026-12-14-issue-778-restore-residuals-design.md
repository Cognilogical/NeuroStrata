# Restore Safety Residuals (issue #778, PR #753 lane)

> Worktree placeholder: `<feature-worktree>` = the issue-778 restore feature
> worktree. Tracked docs must not contain absolute local paths (doc_gate).

## Goal

Re-verify every PR #753 finding against current main and close the ones still
present, without weakening the #746/#780 guarantees:

- **P1-A** check-then-rename at the three stash restore sites.
- **P1-B** check-then-delete in `remove_installed_member_if_ours`.
- **P2-1** `(dev, ino, len)` identity is collidable by inode reuse.
- **P2-2** reclaim half-restores stashes when a later stash is refused.
- **P2-3** reclaim's final recursive delete removes entries never validated.
- **P2-4** retained stages are silent and same-process stages are unreclaimable.
- **P2-5** no integration-level discriminating test pins the wiring.

## Verified disposition on main @ 311a0957

| Finding | State on main                      | Evidence                                                                                                                                |
| ------- | ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| P1-A    | Fixed by #780 (`rename_noreplace`) | reclaim, rollback restore and stashing unwind all reach `rename_noreplace`; concurrency tests exist for the primitive and one call site |
| P1-B    | Present                            | `remove_installed_member_if_ours` samples metadata then `remove_file(dest)` by pathname                                                 |
| P2-1    | Present                            | `same_staged_identity` (unix) compares only `dev`, `ino`, `len`                                                                         |
| P2-2    | Present                            | reclaim renames stashes in a loop and returns on the first refusal, leaving earlier stashes at their dests                              |
| P2-3    | Present                            | reclaim ends with `remove_dir_all(stage_dir)`                                                                                           |
| P2-4    | Present                            | both callers discard the helper result; `pid == self` is always refused                                                                 |
| P2-5    | Present                            | tests are helper-level; no commit-path rollback or multi-stash reclaim test                                                             |

P1-A is kept as a regression row, not re-fixed.

## Invariants

1. **Identity is not spoofable by inode reuse.** On Unix the staged identity
   includes the inode change time (`ctime` + nanoseconds), which userspace
   cannot set. Length-preserving in-place rewrites and reused inodes are both
   rejected by the identity oracle.
2. **A foreign entry is never deleted by rollback.** Rollback removes a
   committed destination only through a private quarantine: move the current
   entry into the stage directory, verify the moved inode against the installed
   identity, delete only on a match, otherwise put it back with a no-replace
   rename. A mismatch never deletes.
3. **Reclaim is all-or-nothing for stashes.** Every stash destination is
   reserved with a no-replace hard link before any stash name is deleted. If
   any reservation fails, earlier reservations are undone and the function
   reports refusal with every stash still in the stage directory.
4. **Reclaim never recursively deletes unvalidated entries.** After the
   reservations, the stage entries are re-validated against the identities
   captured at scan time; only those exact entries are unlinked, then the
   directory is removed with a non-recursive `remove_dir`. An entry planted
   after validation makes `remove_dir` fail instead of being deleted.
5. **A retained stage is reported, not silent.** Both restore call sites emit a
   warning naming the stage directory when a stash could not be restored.
6. **A stage retained by this process is reclaimable later.** A process-local
   registry distinguishes a live stage from one this process retained; a
   same-pid stage not in the registry is treated as dead. A stage still live
   in this process is still refused.
7. **Wiring is tested at the level it changed.** Deterministic test-only hooks
   drive the real commit loop through its rollback closure (foreign swap and
   stashing unwind) and the reclaim scan/cleanup boundary (planted entry).

## Design decisions

- Keep `rename_noreplace` as the only no-replace primitive; do not add a
  platform-specific second definition.
- `same_staged_identity` stays one function: unix adds `ctime`/`ctime_nsec`,
  non-unix keeps length plus modification time.
- Rollback quarantine names are `discard-<n>` inside the private stage
  directory. A crash between move and restore strands the foreign entry in the
  stage, never deletes it; reclaim rejects the unknown name and keeps the
  stage for manual recovery.
- Reclaim reserves stashes with `std::fs::hard_link` (same filesystem: the
  stage is a sibling of the target). A hard link leaves the stash in place, so
  a failed reservation cannot move a sole copy.
- Reclaim cleanup records each entry's `(name, kind, dev, ino, len, ctime)`
  at scan time and re-checks it immediately before unlinking.
- Test hooks are `#[cfg(test)]` and armed per target path, following the
  existing `restore_test_barrier` precedent; production builds contain none.

## Formal verification reflex

Evaluated per AGENTS.md: this is filesystem staging, not a state machine,
gate, ACL, CRDT, lease or conservation invariant modelled in
`formal_kernel.rs`. No Lean/formal_kernel change; Rust tests pin the
invariants.

## Tests required

- Identity: same inode and length, changed ctime -> not equal.
- Rollback quarantine: foreign replacement preserved byte-identical; owned
  member removed.
- Reclaim multi-stash: first dest empty, second occupied -> refusal, both
  stashes intact, first dest left empty.
- Reclaim planted entry: an entry appearing between scan and cleanup is not
  deleted and the stage is retained.
- Same-process reclaim: a stage whose marker names the current pid is
  reclaimable when not live, refused when registered live.
- Retained-stage warning: helper returns false and the caller path is
  exercised (the warning text is asserted through a testable formatting
  helper, not by capturing stderr).
- Commit-path integration: a swapped foreign destination during the commit
  loop is preserved by the real rollback; a forced stashing failure restores
  the already-stashed companions.

## Exit

Done only when fmt, diff-check, focused tests and the strict task gate pass,
checker-free returns PASS, CI is green, threads are resolved, the PR is
opened as a draft with `Refs #778`, and the owner merges.
