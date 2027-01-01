# Session-Start Context Planner — Design Spec (issue #420, items 7 and 8)

Date: 2026-12-08
Namespace: `NeuroStrata`
Task: `neurostrata-kh97`
Status: implemented

This spec covers items 7 and 8 of issue #420:

7. **Session-start snapshot:** a byte budget and named sections; the handoff
   note, Golden Rules as whole rules, then the ids of the rest (see 2.2).
8. **Session start on every harness:** one injection per epoch on Claude Code,
   Codex, Copilot and OpenCode; rules that did not fit arrive on later tool
   calls; session start does not wait for a daemon that is still starting.

It is implemented by
`docs/superpowers/plans/2026-12-08-session-start-context-planner.md`.

## 1. Problem

Agents keep breaking rules NeuroStrata already holds, because the rule never
reaches the agent:

- `get_snapshot` took 4.9 s at the median, so 18 of 26 session starts hit the
  plugin's 5 s timeout and the agent started with no rules.
- Rules run about 1,400 characters at the median, but Golden Rules in the task
  block were cut at 280 characters, often mid-sentence.
- Session events on some harnesses never injected the working-set context at
  all, and a manifest line was the only trace of rules that did not fit a
  frame.

## 2. Item 7: the session-start snapshot

### 2.1 One byte budget, named sections

`src/task/mod.rs` exposes `SESSION_START_SECTION_MAX_BYTES` (4096) for the two
named sections written to `.NeuroStrata/active_session.json`:

- `handoff_note`: the latest note a person or agent wrote on the active
  task's history (notes the daemon writes by itself are skipped), rendered
  first. It is capped at `SESSION_START_HANDOFF_MAX_BYTES` (a quarter of the
  section budget) with `truncate_bytes`, which cuts on a character boundary
  and marks a cut with `...`.
- `golden_rules`: packed by `pack_golden_rules` into the rest of the budget.

`session_start_sections` composes them. The count-of-dropped-rules notice
(`(+N more Golden Rules: call neurostrata_get_snapshot)`) is charged to the
same budget: packed lines are shed, and counted as dropped, until the notice
fits. A rule is never silently lost without its count.

### 2.2 Whole rules only, then the ids of the rest

Superseded: the first-sentence fallback is gone, because a rule cut to its
first sentence loses the sentence that carries a correction. Golden Rules are
never cut. `pack_golden_rules` keeps whole rules in list order while their
rendered lines fit and stops at the first rule that does not fit but could fit
the budget alone (only a rule too big to ever fit is skipped). When a rule is
left out, `session_start_sections` packs again with room set aside for the
notice that names every rule left out, and repeats while that set grows: a
rule is kept only if it fits beside that notice (rule 9028ffc9). Once the full
id list no longer fits the budget, rules come first: the room drops to the
notice's short form and the rules are packed once more. It then writes one
notice line,
`(+N more Golden Rules: ids a, b; call neurostrata_get_snapshot)`, that lists
the ids of the rules left out while they fit the bytes the rules left (`, ...`
marks the rest; with no room for an id it is
`(+N more Golden Rules: call neurostrata_get_snapshot)`). When every rule fits
the whole budget, no room is set aside and there is no notice.
`format_golden_rules_section` (the snapshot body) sends every rule whole with
no byte cap: it is the complete source that pointer names. When a rules read
fails, the snapshot section, `neurostrata_task_list`'s `golden_rules_prompt`
and the caller's task context (`auto_retrieved_context.golden_rules_read_failure`
and a line in `subagent_prompt_injection`) say so in a line of their own,
beside the rules that could be read, instead of showing no rules. The snapshot's
domain strap never shows a Golden Rule: the rule is already whole in its own
section.

`persist_session_file_dropping_stale` writes `handoff_note` and the budgeted
`golden_rules`. When the active task has no note, a previous task's
`handoff_note` is removed rather than left stale.

### 2.3 Plugin side

The core plugin reads the named sections. `wsHandoffLine` renders
`[NeuroStrata Handoff] ...` immediately after the frame header and before the
Golden Rules heading in the full working-set frame. On OpenCode it goes into
the tier-2 delta frame, with its own 512-byte limit. The tier-0 prefix holds
Golden Rules only, so a handoff never pushes a rule out of it. Golden rules
remain immortal nodes; the frame keeps as many as fit.

## 3. Item 8: session start on every harness

### 3.1 Harness matrix

The working-set frame is delivered at `SessionStart` through each harness's
hook runner:

| Harness              | Runner                            | Session start               | Tool calls               |
| -------------------- | --------------------------------- | --------------------------- | ------------------------ |
| Claude Code          | `plugins/claude/cli-hook.mjs`     | `runWorkingSetContextCycle` | `runWorkingSetToolCycle` |
| Codex                | `plugins/codex/cli-hook.mjs`      | `runWorkingSetContextCycle` | `runWorkingSetToolCycle` |
| Copilot (github-cli) | `plugins/github-cli/cli-hook.mjs` | `runWorkingSetContextCycle` | `runWorkingSetToolCycle` |
| OpenCode             | `plugins/opencode/cli-hook.mjs`   | `runWorkingSetContextCycle` | `runWorkingSetToolCycle` |

OpenCode's CLI runner previously answered `SessionStart`, `UserPromptSubmit`
and `PostToolUse` with a no-op. It now mirrors the Claude runner: context at
session start, prompt anchors on submit, and the tool cycle after each tool.

### 3.2 One injection per epoch

The frame is upserted, never appended: a context sink holds at most one
working-set frame. Within an epoch the persisted `last_injected_fingerprint`
makes an unchanged frame a no-op, while a changed frame replaces the previous
one. Compaction increments the epoch and clears the injection memory, so the
next context hook re-injects the baseline. Re-injection after a change is
intentional: it replaces, it does not duplicate.

### 3.3 Rules that did not fit arrive later

Superseded by [Golden Rules delivery](../../extend/harness-plugins.md#golden-rules-delivery): frames hold no rules, and the daemon keeps the record.

One function, `wsDecideRuleWindow` (`plugins/core/index.ts`), decides every
frame's rules from the session file's `golden_rules` list (`wsRuleSet`). When
the whole list does not fit, the frame shows a window of whole rules: it
always leads with one whole rule, even one larger than the 4,096-byte budget
(the frame then grows; a budget never cuts or drops a rule), adds the next
rules in list order while they fit, and names every rule it does not show in
a `[NeuroStrata Golden Rules Not Shown]` line. There is no manifest line. The
next window starts after the last rule shown, read from the delivered rules
mark (`golden_injected_fingerprint`), and only a mark whose MAC checks moves
it, so a call or turn that delivers nothing never skips a window. Once every
rule went out, the window rests on the last one and the rules stop being
resent; Hermes and OpenClaw, which report no compaction or clear, record that
resting mark as one naming no window (`wrapAtRest`), so their windows start
over at the list head. A session start (compaction, resume) and a mark that names no window
of the current rules (nothing sent yet, or a rule changed) start again at the
list head. Rules the session file names but does not carry, and those it
counts without naming, stay pointers in the Not Shown line: the plugin keeps
no copy of a rule the daemon did not send.

### 3.4 A cold daemon does not hold session start

Startup capability negotiation is a probe, not a request. `listToolNames`
accepts a timeout override and `negotiateCapabilities` passes
`STARTUP_CAPABILITY_TIMEOUT_MS` (750 ms) instead of the full request timeout
(5 s by default). The session-start context path is file-backed
(`active_session.json` and the working set) and works without the daemon; tool
calls keep the full timeout and retry the daemon normally.

## 4. Non-Goals

- No ranking, embedding, or retrieval-weight changes.
- No new harness plugin for hosts outside the four named in #420; their hook
  contracts are their own.
- No weakening of the working-set frame cap (`WORKING_SET_MAX_FRAME_BYTES`).

## 5. Verification

- Rust: `task::session_start_section_tests` (byte budget, character boundary,
  whole-rule packing in list order, shared budget, dropped-rule notice:
  `session_start_keeps_a_rule_only_beside_the_notice_naming_the_rest`,
  `session_start_stops_at_a_rule_that_fits_only_alone`,
  `session_start_names_every_left_out_id_beside_the_rules`,
  `session_start_keeps_the_rules_when_the_id_list_stops_fitting`), and the
  active-session persistence test.
- Node: core working-set rendering tests (manifest rotation, handoff
  ordering), the session-context epoch test, and the OpenCode runner
  `SessionStart` injection test.
- `bash scripts/check-plugin-dist-drift.sh` after rebuilding the adapter
  bundles.
