# Issue #778 hygiene lane: #742 / #745 / #754 / #763 residuals

**Status:** implemented; PR #814 is `MERGEABLE` (draft, `REVIEW_REQUIRED`), closing the current-head review notes
**Date:** 2026-12-14
**Task:** `neurostrata-nng4` (namespace `NeuroStrata`)
**Branch / base:** `fix/issue-778-hygiene-nng4` off `311a0957` (= official `origin/main`)
**Worktree:** `<feature-worktree>`

## Purpose

Issue #778 consolidated the post-merge panel findings that were still present on
main for a batch of merged PRs. This lane handles the task/docs hygiene rows from
#742, #745, #754 and #763: documentation that no longer matches the shipped
graph or the shipped reply shapes, one under-asserting test, and the one
"once per context" gap for related rulings (R5, tracked as
`neurostrata-nng4`, closed in this lane).

No unintended production behaviour drift. The one intended behaviour change is
R5: related rulings are sent once per context on claim and task_get. Every
finding is re-verified against the current main before a change is made, and a
row that is already fixed on main is dispositioned as fixed, not re-fixed.

## Requirements / acceptance criteria

- R1 (#742 P3-2, P3-3, P3-4): `.cargo/audit.toml` names the real quick-xml
  consumers. The header says spareval reaches quick-xml only through
  sparesults; the closure text includes `reasonable 0.5.0-a2` as a third direct
  consumer; and the historical record keeps both review arms (the sparesults
  release arm and the 2026-12-16 calendar arm).
- R2 (#745 P2-1): `task_update_reply_leaves_out_the_description` pins every
  field of the update reply's `task_summary` by name (not a sample), and the
  rename and note-only update shapes are covered too, so dropping or renaming a
  summary field fails the test.
- R3 (#745 P3-1, P3-5, P3-7, P3-8, P3-9): the omission comment qualifies the
  save-time redaction edge and states the measured size saving; the API doc
  hedges "almost always" like the comment and documents the deliberate
  complete/update asymmetry; the CHANGELOG records the reply-contract change.
- R4 (#745 P3-6): the exact-sentence tool-description pin is re-checked. It is a
  deliberate contract pin (the panel accepted the bounded brittleness), so it
  stays as-is.
- R5 (#754 P2-2): related rulings follow the same once-per-context rule as the
  memory context on every surface that emits them. Claim and task_get route
  `related_rulings` through `leave_out_delivered_rulings` and record what they
  sent, so a repeat claim omits a ruling the context holds and a later task_get
  knows the claim already sent it.
- R6 (#763 P2-1, P2-2): the landed #754 plan/spec are treated as historical
  records. The plan carries a historical note, its embedded test snippet matches
  what shipped, and gate-bypass, machine-local and ephemeral values
  (`--no-verify`, `NEUROSTRATA_SKIP_GATE=1`, a machine-local target dir, an
  internal review-thread id, task ids, a pre-merge base) are replaced with
  durable guidance.

## Non-goals

- #745 P3-2 (stringly-typed post-hoc removal) and P3-4 (`as_object_mut` no-op):
  maintainability and latent-fragility findings with no behaviour today; no
  named summary variant is introduced in a hygiene lane.
- The other #778 rows from #654, #749, #752, #753, #756, #757, #758, #769, #771
  and #772: separate lanes.

## Constraints

- No stubs, deferrals, `#[ignore]`, skipped tests, weakened assertions, or
  timing-race oracles.
- TDD for the code leg: a discriminating RED test first, then the minimal fix.
- Targeted tests only; never the full-workspace `cargo test`.
- No merges and no fork writes.

## Scenario staging API note (Refs #799)

- Internal Rust API refactor (not MCP/HTTP wire): `stage_scenario_memory` and
  `stage_scenario_twin` now take typed stage structs (`ScenarioMemoryStage`,
  `ScenarioTwinStage`) instead of long positional argument lists. This was done
  in `9979cbac` (`src/rdf/scenario.rs`) to carry the staged row/stage shape needed
  by action-batch CAS/fingerprint verification for inactive stored rows without
  collapsing them to the absent sentinel. Callers/tests were updated in the same
  change; no external MCP/HTTP contract changed.
