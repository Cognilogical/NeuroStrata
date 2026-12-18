# 754 RtE — refresh ruling title in delivered markers

## Context

- Namespace: `NeuroStrata`. Task: the RtE title-refresh follow-on work.
- Worktree: `<feature-worktree>`, branch `<feature-branch>`, based on the then-current official `main`.
- PR #754 is merged (not a draft); this change resolves its RtE title-refresh review thread.

## Problem (verified)

`leave_out_delivered_rulings` (`src/task/mod.rs:2423-2467`) plans delivery with `DeliveryItem.id = delivery_key("ruling:{task_id}@{at}", note)` (note text is part of id; timestamp+task disambiguates). When a ruling was already delivered in the session scope, it is omitted from `related_rulings` and named in `related_rulings_already_delivered` as `{task_id, task_status, at}` (refreshed status in the marker construction starting at `:2453`). Before this change the marker did **not** carry `title`. A task renamed after its ruling note was delivered leaves the stale old title in agent context; the agent has no refreshed title to read without fetching history.

## Goal

Refresh the omitted-ruling marker so it carries the CURRENT `title` from the ruling row, alongside the already-refreshed `task_status`. Do not resend the ruling note and do not duplicate delivery.

## Non-goals

- No change to `DeliveryItem.id` / `delivery_key` inputs.
- No resend of the full ruling note on rename (note text unchanged; rename must not duplicate it).
- No change to ruling selection, ordering, truncation, or detection logic.
- No `src/main.rs` change. No `formal_kernel/` or Lean change.
- No unrelated refactor.

## Design (owner-approved)

1. **Marker shape** (`src/task/mod.rs`, `leave_out_delivered_rulings`):
   - Extend omitted marker object from `{task_id, task_status, at}` to `{task_id, title, task_status, at}`.
   - Source `title` from the current ruling row (`r["title"]`) — the same row already used for refreshed `task_status`.
   - Keep delivery identity unchanged: `DeliveryItem { id: delivery_key("ruling:{task_id}@{at}", note), content: note }` stays identical.
   - Update function doc comment to document the marker carries current `title` and `task_status`.
2. **API description** (`src/server.rs:818`, `neurostrata_task_get` tool description at `:819`):
   - State omitted-ruling markers are `{task_id, title, task_status, at}` (current title and task_status refreshed each time; note not resent).
3. **Doc gate co-change** (`docs/features-api/mcp-and-http-api.md`, `neurostrata_task_get` section):
   - State that with a `session_id`, an already-delivered related ruling is left out and named in `related_rulings_already_delivered` as `{task_id, title, task_status, at}` with current title and task_status; note text is not resent. Keep existing guidance about `include_history: true` / read-back.
4. **No behavior change** for: first delivery, non-repeated rulings, stateless/no-session callers, subagents, compact/clear epoch semantics.

## Errors / edge cases

- Missing/empty title in row: `r["title"]` serializes as JSON null/missing exactly as the row provides; no panic (consistent with existing `r["task_status"]`/`r["task_id"]` use).
- Rename with identical delivery key: omission still holds (id unchanged) so note is not resent; only marker title refreshes — desired.
- Two notes same timestamp: existing id includes note text; unaffected.
- Truncated titles: marker carries the current (possibly truncated, as built by `related_rulings`) title; no new truncation logic.

## Security / privacy

No new data exposure: title is already returned in full `related_rulings` entries on first delivery; marker now mirrors the same current field. No secrets, no new IO.

## Acceptance criteria

- After delivering a ruling, renaming the source task, then calling `task_get` again in same reported session: `related_rulings` omits the ruling (not resent), `related_rulings_already_delivered` contains marker with `title == new title` and refreshed `task_status`.
- Existing status-refresh / delivered-once behavior remains green.
- Non-repeated rulings unaffected (full entry still delivered with title).
- `src/server.rs` and `docs/features-api/mcp-and-http-api.md` agree on marker shape.
- Focused + full `--bin neurostrata-mcp` tests pass; fmt check clean.

## Verification

- RED: add rename-refresh test, observe failure (marker lacks `title`).
- GREEN: implement marker title.
- Commands (one cargo at a time):
  - `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo test --bin neurostrata-mcp <filter> -- --nocapture`
  - `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo fmt --check`
  - `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo test --bin neurostrata-mcp -- --nocapture`
- No `--all-targets`, no `scripts/check-staged-quality.sh`.

## Landing

- The PR from this feature branch targets official `main` in `Cognilogical/NeuroStrata` (PR #754 has merged). No fork writes, no direct push to the base PR branch.
- PR body: `Refs #746` / `Refs #743` (do not claim fix/close of umbrella). Parent opens PR and replies/resolves threads; owner merges.
- Commits go through the repository hooks with `Refs #746`/`Refs #743`; push through the pre-push gate.
- Exit: RED/GREEN, fmt check, focused + full `--bin neurostrata-mcp`, checker-free PASS, CI green, zero unresolved threads, gate-receipt at head, owner merges.
- No `#[ignore]`, stubs, skipped tests, weakened assertions, deferrals.
