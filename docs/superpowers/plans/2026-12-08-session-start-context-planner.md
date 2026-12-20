# Session-Start Context Planner Plan (issue #420, items 7 and 8)

> **For agentic workers:** execute milestones in order. Each milestone has a
> RED state and a GREEN check. Do not start a milestone whose predecessor has
> no green check.

**Goal:** get the rules NeuroStrata already holds into the agent's context at
session start, on every named harness, without waiting out a cold daemon.

**Spec:** `docs/superpowers/specs/2026-12-08-session-start-context-planner-design.md`

**Issue:** #420 items 7, 8 and 9.

## 1. Session-start snapshot budget (item 7)

**RED:** `pack_golden_rules` does not exist; `format_golden_rules_section` cuts
every rule at 280 characters, and the `active_session.json` writer repeats the
same slice.

**Tasks:**

- Add `SESSION_START_SECTION_MAX_BYTES`, `SESSION_START_HANDOFF_MAX_BYTES`,
  `truncate_bytes`, `latest_task_note`, `pack_golden_rules` and
  `session_start_sections` in `src/task/mod.rs`.
- Render `format_golden_rules_section` through the packer.
- Write `handoff_note` and the budgeted `golden_rules` in
  `persist_session_file_dropping_stale`; remove a stale `handoff_note`.
- Render `[NeuroStrata Handoff]` before the Golden Rules in the plugin frame
  and, on OpenCode, in the tier-2 delta frame, never in the tier-0 prefix.

**GREEN:** `cargo test --bin neurostrata-mcp session_start_section_tests`,
`first_sentence`, and `claim_writes_active_session` pass; core tests for the
handoff line pass.

## 2. One injection per epoch on every harness (item 8)

**RED:** the OpenCode CLI runner no-ops the session events; the manifest is
the only trace of rules that do not fit; startup negotiation uses the full
5 s request timeout.

**Tasks:**

- Wire `SessionStart`, `UserPromptSubmit` and `PostToolUse` in
  `plugins/opencode/cli-hook.mjs` to the working-set cycles, matching the
  Claude runner.
- Rotate the deferred Golden Rule window by the persisted `turn_seq` in the
  manifest fallback of `renderWorkingSetFrame`.
- Cap startup capability negotiation at `STARTUP_CAPABILITY_TIMEOUT_MS`
  (750 ms) through the optional `listToolNames` timeout.

**GREEN:** OpenCode runner test injects the active task and a Golden Rule at
`SessionStart`; the core rotation test shows a different rule on each of
`count` calls and every rule within them; the frame never exceeds 4096 bytes.

## 3. Design doc (item 9)

**Tasks:** write the spec at
`docs/superpowers/specs/2026-12-08-session-start-context-planner-design.md`
and this plan, linked both ways (`**Spec:**` here, "implemented by" there).

**GREEN:** both files exist, each names the other.

## 4. Bundles and verification

**Tasks:**

- `npm --prefix plugins/core run build`, then rebuild every adapter bundle.
- `bash scripts/check-plugin-dist-drift.sh`.
- Focused Rust tests and focused Node tests (core, opencode).

**GREEN:** no dist drift; all focused tests pass; `cargo fmt --check` clean.
