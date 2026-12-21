# Session trust / fail-closed claim state (#746) — design

## Metadata

- Date: 2026-12-13
- Task: `neurostrata-ckcf` (issue `#746`, session fail-closed lane)
- Base: `origin/main` `66ad15f6` (branch `issue-746-session-failclosed`, worktree `<feature-worktree>`)
- Scope: claim end-cycle semantics, fail-closed claim view/stamps, explicit end outcome.
- Status: implemented (`src/task/claim.rs`, `src/task/mod.rs`, `src/task/resolve.rs`, `src/task/session_events.rs`, `src/server.rs` test helper).

## Purpose

Close the #733 F16 regression (the stored-end guard was removed with no cycle
discriminator left) and the #739 J-2/J-3/J-6 fail-open claim view, without
touching the unrelated session-attestation work owned by another lane.

## Non-goals

- No change to claim storage format, `Holder`, staleness windows, or kernel
  decision predicates.
- No change to folder-evidence or session attestation (owned by a separate
  pending lane); #713 P2-2 and #723 D-P2-4 are reported, not patched here.
- No new dependencies.

## Semantics

### Cycle-qualified end (`claim::end_claim`, `src/task/claim.rs:694`)

A claim's current cycle starts at `claimed_at`.

- An end stamp **strictly before** `claimed_at` belongs to a previous cycle;
  an end **exactly at** `claimed_at` is the current cycle.
- Instants are compared as full RFC3339 `DateTime` values (fractional seconds
  included), never as whole-second timestamps.
- A stored end from a previous cycle never blocks the current cycle's end.
- An incoming end from a previous cycle never supersedes the current end.
- With a stored end, a missing or unparseable `claimed_at`, stored end stamp,
  or incoming stamp fails closed: the stored end is preserved.
- With no stored end, a parseable incoming stamp is recorded (including a
  legacy row without `claimed_at`); an unparseable incoming stamp is
  suppressed, because storing it would create an end no later call could read
  and would lock the claim forever.
- `read_claim` synthesises an end only from a readable clock: a missing or
  unparseable `seen_at`/`claimed_at` produces no `Ended { at: "" }`.

### Explicit outcome (`claim::EndOutcome`, `src/task/claim.rs:680`)

`end_claim` returns `#[must_use] EndOutcome { Recorded, Suppressed }`.
`Suppressed` guarantees no end was written; it does not roll back a caller's
surrounding mutation. Per call site:

- `read_claim`'s synthesised release: no other mutation; a suppressed outcome
  leaves the claim as read.
- `end_object`: persists the reconciled claim object regardless. That is
  outcome-independent because the reconciled object is the authority (the
  suppressed explicit end leaves it unchanged, and a provisional release has a
  readable stamp).
- Explicit takeover (`src/task/mod.rs`): the holder replacement proceeds
  regardless; the kernel decision grants it and the end record is history that
  `replace_holder` archives.
- Session handoff (`src/task/session_events.rs`): the handoff proceeds
  regardless; the session's end clears the lease and the end record is
  history. When the event stamp predates the claim's cycle (a backward clock
  or a future-dated claim), the end is dated at the claim's own cycle anchor
  so the lease still clears, and the outcome reports `ended` only when an end
  exists.
  Test call sites discard it explicitly (`let _ =`) or assert it.

### Fail-closed claim view (`claim::view_of`, `src/task/claim.rs:790`)

- A present top-level `status` is authoritative: a non-string or unparseable
  value yields no status and the view fails closed (a live claim is reported
  stale), never falling back to nested `task.status`.
- The nested `task.status` is read only when the top-level key is absent.
- A missing or unparseable status fails closed.
- Trust basis: the view names the holder from the claim's stored
  `session_id`, which is a bearer identifier -- the view does not verify
  that the caller is that session. The view is read-only disclosure, and
  every mutation re-checks authority (the holder equality or principal
  gates on the task paths), so widening the view widens what a caller may
  read, not what it may change. A caller-scoped read should still be
  preferred; the view never grants authority by itself.

## Verification matrix

| Behavior                                         | Test (`task::claim::tests` unless noted)                                      |
| ------------------------------------------------ | ----------------------------------------------------------------------------- |
| Previous-cycle stored end does not block         | `previous_cycle_stale_end_does_not_block_current_cycle_end`                   |
| Previous-cycle stored `Completed` does not block | `previous_cycle_completed_stale_end_does_not_block_current_cycle_end`         |
| Previous-cycle incoming end does not supersede   | `incoming_previous_cycle_end_does_not_supersede_current_cycle_end`            |
| Same-cycle `Completed` stays terminal            | `same_cycle_completed_end_is_terminal`                                        |
| Full-instant precision (same second)             | `end_compares_full_instants_not_whole_seconds`                                |
| Equality is same-cycle (discriminates `<=`)      | `end_exactly_at_claimed_at_is_same_cycle`                                     |
| Fail closed: missing `claimed_at`                | `end_fails_closed_when_claimed_at_is_missing`                                 |
| Fail closed: unparseable `claimed_at`            | `end_fails_closed_when_claimed_at_is_unparseable`                             |
| Fail closed: unparseable incoming stamp          | `end_fails_closed_when_incoming_stamp_is_unparseable`                         |
| Fail closed: unparseable stored stamp            | `end_fails_closed_when_stored_end_stamp_is_unparseable`                       |
| Suppression is observable and inert              | `suppressed_end_leaves_state_unchanged_and_is_distinguishable`                |
| No stored end never stores empty/garbage         | `no_stored_end_never_records_an_unparseable_stamp`                            |
| Legacy no-anchor row still records               | `no_stored_end_and_no_claimed_at_records_a_parseable_stamp`                   |
| No fabricated end without a clock                | `read_claim_fabricates_no_end_without_a_readable_clock`                       |
| No fabricated archived end                       | `read_claim_archives_no_end_without_a_readable_clock`                         |
| Persist-on-suppression representation            | `end_object_keeps_the_reconciled_release_when_the_explicit_end_is_suppressed` |
| Future-dated claim handoff ends at the anchor    | `end_session_dates_the_end_at_the_anchor_when_the_clock_rolled_back`          |
| True backward wall clock still ends the lease    | `end_session_dates_the_end_at_the_anchor_when_the_wall_clock_went_back`       |
| Handoff reports only a recorded end              | `handoff_action_reports_only_a_recorded_end`                                  |
| Non-string top-level status fails closed         | `view_of_fails_closed_when_top_level_status_is_not_a_string`                  |
| Bogus-string top-level status fails closed       | `view_of_fails_closed_when_top_level_status_is_a_bogus_string`                |
| Nested status only when top-level absent         | `view_of_falls_back_to_nested_only_when_top_level_is_absent`                  |
| Missing/unparseable status fails closed          | `view_of_fails_closed_on_none_or_unparseable_status`                          |
| Top-level wins over nested                       | `view_of_uses_dual_source_status_precedence`                                  |

RED evidence: against the previous head `f67c1896`, all four fail-closed stamp
tests fail. An earlier note said "3 of 4" because that measurement came from an
intermediate local revert, not from `f67c1896`. The precision test fails under a
whole-second comparison and the non-string view tests fail under the nested
fallback.

## Residual design notes (accepted, documented)

- `claimed_at` is the record's own cycle anchor; there is no independent check
  of it. A wrong anchor can only misclassify which cycle an end belongs to.
- A bad `claimed_at` beside a stored end makes `end_claim` suppress while that
  state persists. Repair is via holder replacement or the revive path; this is
  a deliberate fail-closed choice, not a lock without escape.
- The anchor-retried handoff end is future-dated until the wall clock catches
  up. For that window the holder's revive path is suspended (`revive_due`
  refuses a future-dated end); this is the accepted cost of clearing the lease
  truthfully instead of reporting `ended` over a live claim.
- The retry re-stamps what could look like a previous-cycle end as
  current-cycle, and the event carries no cycle id to tell them apart. A
  verbatim replay of the handoff note is already dropped by the repeat/replay
  check before the retry. For a delayed distinct-note end the residual is
  genuinely indistinguishable from clock skew; the retry chooses to clear the
  live lease over stranding it, and this is accepted. The retry's own
  `Suppressed` arm is unreachable under the current guard: reaching the retry
  requires a suppression, which requires a readable anchor later than the
  event stamp; an unreadable anchor records on the first call, and the retry
  stamp is the anchor, accepted by same-cycle equality. Only a
  guard-semantics change could reach it; a no-anchor suppression keeps a warn
  diagnostic and reports `handoff`, never `ended`.
