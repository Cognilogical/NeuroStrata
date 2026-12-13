# Session trust / fail-closed claim state (#746) — plan

## Metadata
- Date: 2026-12-13
- Task: `neurostrata-ckcf` (issue `#746`, session fail-closed lane)
- Spec: `docs/superpowers/specs/2026-12-13-session-failclosed-claim-design.md`
- Branch: `issue-746-session-failclosed`; base `origin/main` `66ad15f6`.
- PR: #783. Owner merges only.

## Constraints
- Real fixes with discriminating tests; no weakened assertions, no stubs.
- Focused tests only, serialized under `/var/tmp/ns-test.lock` with
  `CARGO_TARGET_DIR=/var/tmp/ns-746-session-target` and a memory cap.
- No thread resolution by this lane; receipts are head-bound comments.

## Tasks

### Task 1: Re-verify the findings against current main
- [x] Check each candidate file:line in `src/task/claim.rs` and
      `src/task/session_events.rs`.
- [x] #733 F16: stored-end guard was removed in `374b1ebc` with only a comment
      left; no cycle discriminator.
- [x] #739 J-2/J-3/J-6: `view_of` fell through to live on missing/unparseable
      status; nested-status arm untested.
- [x] #713 P2-2 and #723 D-P2-4: still present but overlap the pending
      session-attestation lane; skipped and reported.

### Task 2: Cycle-qualified end guard (P1, then review P1)
- [x] First attempt inverted the rule (previous-cycle stored end blocked the
      current end). Panel review 6320838882 caught it.
- [x] Corrected: previous-cycle stored end does not block; previous-cycle
      incoming end does not supersede; same-cycle `Completed` stays terminal.
- [x] Tests: `previous_cycle_stale_end_does_not_block_current_cycle_end`,
      `previous_cycle_completed_stale_end_does_not_block_current_cycle_end`,
      `incoming_previous_cycle_end_does_not_supersede_current_cycle_end`,
      `completed_end_is_not_overwritten_by_stale_cycle_end`.

### Task 3: Fail-closed stamps (P2-1) and precision (P2-2)
- [x] With a stored end, any missing/unparseable stamp preserves it.
- [x] Compare full RFC3339 instants; document equality semantics.
- [x] Tests: `end_fails_closed_when_*` (4), `end_compares_full_instants_not_whole_seconds`,
      `end_exactly_at_claimed_at_is_same_cycle`.

### Task 4: Explicit outcome (P2-3)
- [x] `EndOutcome { Recorded, Suppressed }`, `#[must_use]`.
- [x] `end_object` persists the reconciled object even when suppressed and logs;
      production callers handle it; test helpers discard or assert.
- [x] Test: `suppressed_end_leaves_state_unchanged_and_is_distinguishable`.
- [x] `src/server.rs:33602` test helper asserts `Recorded` (no ignored must-use).

### Task 5: Fail-closed view (J-2/J-3/J-6, P2-5)
- [x] Top-level status authoritative; non-string/unparseable fails closed.
- [x] Tests: `view_of_fails_closed_when_top_level_status_is_not_a_string`,
      `view_of_falls_back_to_nested_only_when_top_level_is_absent`,
      `view_of_fails_closed_on_none_or_unparseable_status`,
      `view_of_uses_dual_source_status_precedence`.

### Task 6: Verification and handoff
- [x] `cargo fmt --all -- --check`.
- [x] `task::claim::tests` 47 passed / 0 failed.
- [x] `task::session_events::tests` 43 passed / 0 failed.
- [x] `task::resolve::tests` 19 passed / 0 failed.
- [x] Commit `Refs #746`, push, head-bound `fixed@<sha>` receipt,
      `bash scripts/gate-receipt.sh --pr 783` cleared.
- [ ] Fresh panel at the final SHA (requested by the parent).
- [ ] Owner merge (not this lane).
