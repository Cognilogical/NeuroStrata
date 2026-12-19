# Session trust / fail-closed claim state (#746) — plan

## Metadata

- Date: 2026-12-13
- Task: `neurostrata-ckcf` (issue `#746`, session fail-closed lane)
- Spec: `docs/superpowers/specs/2026-12-13-session-failclosed-claim-design.md`
- Branch: `issue-746-session-failclosed`; base `origin/main` `66ad15f6`.
- PR: #783. Owner merges only.

## Constraints

- Real fixes with discriminating tests; no weakened assertions, no stubs.
- Focused tests only, serialized under `<test-lock>` with
  `CARGO_TARGET_DIR=<target-dir>` and a memory cap.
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
      `same_cycle_completed_end_is_terminal`.

### Task 3: Fail-closed stamps (P2-1) and precision (P2-2)

- [x] With a stored end, any missing/unparseable stamp preserves it.
- [x] With no stored end, an unparseable incoming stamp is suppressed (never
      stored); a parseable one records, including a legacy row without
      `claimed_at`.
- [x] `read_claim` synthesises an end only from a readable clock.
- [x] Compare full RFC3339 instants; document equality semantics.
- [x] Tests: `end_fails_closed_when_*` (4), `end_compares_full_instants_not_whole_seconds`,
      `end_exactly_at_claimed_at_is_same_cycle` (discriminates `<=`),
      `no_stored_end_never_records_an_unparseable_stamp`,
      `no_stored_end_and_no_claimed_at_records_a_parseable_stamp`,
      `read_claim_fabricates_no_end_without_a_readable_clock`,
      `read_claim_archives_no_end_without_a_readable_clock`.

### Task 4: Explicit outcome (P2-3)

- [x] `EndOutcome { Recorded, Suppressed }`, `#[must_use]`.
- [x] `end_object` persists the reconciled object even when suppressed and logs;
      production callers handle it; test helpers discard or assert.
- [x] Document per call site why the surrounding mutation is
      outcome-independent, and narrow `EndOutcome`'s doc claim.
- [x] Tests: `suppressed_end_leaves_state_unchanged_and_is_distinguishable`,
      `end_object_keeps_the_reconciled_release_when_the_explicit_end_is_suppressed`.
- [x] `src/server.rs` test helper asserts `Recorded` (no ignored must-use).

### Task 5: Fail-closed view (J-2/J-3/J-6, P2-5)

- [x] Top-level status authoritative; non-string/unparseable fails closed.
- [x] Tests: `view_of_fails_closed_when_top_level_status_is_not_a_string`,
      `view_of_fails_closed_when_top_level_status_is_a_bogus_string`,
      `view_of_falls_back_to_nested_only_when_top_level_is_absent`,
      `view_of_fails_closed_on_none_or_unparseable_status`,
      `view_of_uses_dual_source_status_precedence`.

### Task 6: Verification and handoff

- [x] `cargo fmt --all -- --check`.
- [x] Focused claim/session/resolve tests green (counts recorded in the PR).
- [x] Commit `Refs #746`, push, head-bound `fixed@<sha>` receipt,
      `bash scripts/gate-receipt.sh --pr 783` cleared.
- [x] Fresh panel requested at `fa2e9c08`; verdict 6322026204 requested changes.

### Task 7: Panel round 2 (P2-1 and P3 triage)

- [x] No-stored-end branch suppresses unparseable stamps; a later valid
      `Completed` records.
- [x] `read_claim` no longer fabricates `Ended { at: "" }` from a missing or
      unparseable clock.
- [x] Added the missing tests, renamed the misdescribed flagship test, and
      made the equality test discriminate.
- [x] Spec corrected (RED note, no-stored-end wording, residual design notes).
- [x] Codex P2 at `2d56a7fd` (`session_events.rs:874`): a suppressed handoff end
      no longer leaves a live lease behind an "ended" report; the end is dated
      at the claim's cycle anchor and the outcome reports what happened.
      Test: `end_session_dates_the_end_at_the_anchor_when_the_clock_rolled_back`.

Owner merges; this lane never merges.
