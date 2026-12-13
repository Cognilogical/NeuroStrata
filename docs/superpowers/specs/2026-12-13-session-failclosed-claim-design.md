# Session trust / fail-closed claim state (#746) — design

## Metadata
- Date: 2026-12-13
- Task: `neurostrata-ckcf` (issue `#746`, session fail-closed lane)
- Base: `origin/main` `66ad15f6` (branch `issue-746-session-failclosed`, worktree `/var/tmp/ns-746-session`)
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
- A row with no stored end (legacy fields-only row) still records its end.

### Explicit outcome (`claim::EndOutcome`, `src/task/claim.rs:680`)
`end_claim` returns `#[must_use] EndOutcome { Recorded, Suppressed }`.
Production callers handle it: `end_object` logs a suppression and always
persists the reconciled claim object; `read_claim`'s synthesised release,
explicit takeover (`src/task/mod.rs:7354`), and the session handoff
(`src/task/session_events.rs:864`) log when suppressed. Test call sites discard
it explicitly (`let _ =`) or assert it.

### Fail-closed claim view (`claim::view_of`, `src/task/claim.rs:790`)
- A present top-level `status` is authoritative: a non-string or unparseable
  value yields no status and the view fails closed (a live claim is reported
  stale), never falling back to nested `task.status`.
- The nested `task.status` is read only when the top-level key is absent.
- A missing or unparseable status fails closed.

## Verification matrix
| Behavior | Test (`task::claim::tests` unless noted) |
|---|---|
| Previous-cycle stored end does not block | `previous_cycle_stale_end_does_not_block_current_cycle_end` |
| Previous-cycle stored `Completed` does not block | `previous_cycle_completed_stale_end_does_not_block_current_cycle_end` |
| Previous-cycle incoming end does not supersede | `incoming_previous_cycle_end_does_not_supersede_current_cycle_end` |
| Same-cycle `Completed` stays terminal | `completed_end_is_not_overwritten_by_stale_cycle_end` |
| Full-instant precision (same second) | `end_compares_full_instants_not_whole_seconds` |
| Equality is same-cycle | `end_exactly_at_claimed_at_is_same_cycle` |
| Fail closed: missing `claimed_at` | `end_fails_closed_when_claimed_at_is_missing` |
| Fail closed: unparseable `claimed_at` | `end_fails_closed_when_claimed_at_is_unparseable` |
| Fail closed: unparseable incoming stamp | `end_fails_closed_when_incoming_stamp_is_unparseable` |
| Fail closed: unparseable stored stamp | `end_fails_closed_when_stored_end_stamp_is_unparseable` |
| Suppression is observable and inert | `suppressed_end_leaves_state_unchanged_and_is_distinguishable` |
| Non-string top-level status fails closed | `view_of_fails_closed_when_top_level_status_is_not_a_string` |
| Nested status only when top-level absent | `view_of_falls_back_to_nested_only_when_top_level_is_absent` |
| Missing/unparseable status fails closed | `view_of_fails_closed_on_none_or_unparseable_status` |
| Top-level wins over nested | `view_of_uses_dual_source_status_precedence` |

RED evidence was captured by temporarily reverting the precision comparison to
whole seconds and the view to the nested fallback: the precision and non-string
tests failed; 3 of 4 fail-closed tests failed against fail-open logic (the
unparseable-incoming shape was already guarded at the prior head).
