# Restore Stash & Rollback Safety (issue #746, PR B)

> Worktree placeholder: `<feature-worktree>` = the PR B feature worktree.
> Tracked docs must not contain absolute local paths (doc_gate).

## Goal

Close the two P1 data-loss findings from PR #664 that remain on current main:

1. **P1-2** — `reclaim_dead_stage_dir` treats `stash-*` entries as reclaimable
   and `remove_dir_all` deletes them. A stash is the *only* copy of a
   pre-existing companion moved aside by a crashed restore, so a later
   restore's sweep destroys the user's file.
2. **P1-3** — the commit rollback closure calls `remove_file(&member.dest)`
   for every committed member. When a same-account actor swaps a foreign file
   into a dest after install, the inode-mismatch branch calls
   `rollback(index + 1)`, which deletes that foreign file.

No change to snapshot verification, checksums, restore success behavior, or
the public CLI surface.

## Current code anchors (line numbers at census; find by symbol)

- `src/main.rs`: `RESTORE_STAGE_MARKER`, `restore_stage_prefix`,
  `reclaim_dead_stage_dir`, `sweep_dead_stage_dirs`, `same_staged_identity`,
  `copy_snapshot_into_place_verified`, local `companion_suffixes` array,
  local `appended` closure, `StagedMember { verified }`, rollback closure.
- Tests in `src/main.rs` `mod tests`:
  `copy_snapshot_into_place_reclaims_a_dead_restores_stage_directory`,
  `copy_snapshot_into_place_leaves_a_foreign_stage_directory_alone`.

## Invariants (must hold after the fix)

1. **No loss of a sole copy.** If a dead stage dir contains one or more
   `stash-<index>` entries, those entries are restored to their companion
   paths before the stage dir is deleted. Restoration uses the fixed
   companion suffix list, in index order.
2. **No overwrite during recovery.** If a companion dest already exists
   (file, symlink, or directory), the stash is *not* moved onto it and the
   stage dir is *not* reclaimed — `reclaim_dead_stage_dir` returns `false`.
   Same for a malformed/duplicate/out-of-range stash index, or a rename
   failure. The stage dir and all stash contents stay byte-identical for
   manual recovery.
3. **Foreign file preservation on rollback.** A dest is removed only when
   its current metadata has the same `(dev, ino, len)` identity as the staged
   inode that was installed. A swapped, replaced, or missing dest is left
   untouched. On non-Unix, `same_staged_identity` remains the identity
   oracle; do not introduce a platform-specific second definition.
4. **Existing safety checks unchanged.** Directory-only reclaim, owner uid
   check, marker regular-file check, live-pid check, rejection of unknown
   entries, and rejection of non-`member-*` staged copies all stay.
5. **Successful restore unchanged.** The normal commit and stash-discard
   path is not functionally altered.

## Design decisions

- Hoist the five companion suffixes into a module-level const
  `RESTORE_COMPANION_SUFFIXES` so reclaim can reconstruct destinations;
  replace the local array in `copy_snapshot_into_place_verified` with it.
- Add a helper that extracts the target file name from a stage directory
  name (`.<name>.restore-<pid>-<nonce>`) using encoded bytes so non-UTF-8
  target names survive (existing J-6 guarantee).
- `reclaim_dead_stage_dir` scans entries once, collecting validated stash
  indices, then restores stashes, then removes the stage dir. A stash entry
  may be a regular file **or** a symlink (the original companion could be a
  dangling symlink); `member-*` and `creator-pid` must remain regular files.
- Extract the rollback delete decision into a small helper that takes the
  dest path and the installed identity, so the foreign-file case is directly
  testable without racing a live rename. Rollback calls this helper per
  committed member; all other rollback steps (companion restore, stage
  removal) stay as they are.

## Formal verification reflex

Evaluated per AGENTS.md: `formal_kernel.rs` and `TaskClaim.lean` model
task-claim/gate/lease semantics, not filesystem restore staging. This change
does not touch a state machine, gate, ACL, CRDT, lease, or conservation
invariant expressed there — no Lean/formal_kernel edit required. The
invariants above are pinned by Rust tests instead.

## Tests required

- Dead stage with a sole `stash-0`: reclaim returns `true`, stage dir gone,
  target's `.wal` companion holds the stashed bytes.
- Dead stage with `stash-0` but an occupied `.wal` dest: reclaim returns
  `false`, stash bytes and stage dir intact, dest unchanged.
- Dead stage with `stash-99` (out of range): reclaim returns `false`, stage
  dir and stash intact.
- Rollback helper with an unchanged installed file: dest removed.
- Rollback helper with a foreign replacement (different inode): dest
  preserved byte-identical.
- Existing reclaim, foreign-stage, symlink-stage, file-stage, sidecar-dir,
  and atomic-copy tests still pass.

## Exit

PR B is done only when the branch has a discriminating test for every
invariant, independent checker-free PASS, CI green, zero unresolved threads,
`gate-receipt` at the same head, body `Refs #746`, and owner merge.
