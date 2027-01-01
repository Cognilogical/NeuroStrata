# `@neurostrata/antigravity-plugin`

Thin Antigravity harness adapter over `@neurostrata/plugin-core`.

## Overview

Antigravity discovers workspace lifecycle hooks from `.agents/hooks.json` using
a strict protojson camelCase stdin/stdout contract (`SessionStart`,
`PreToolUse`, `PostToolUse`, `PreInvocation`, `Stop`).

This adapter bundles `@neurostrata/plugin-core` into `dist/index.js` and ships
`cli-hook.mjs` to translate Antigravity hook payloads and replies:

- **`SessionStart`** — reports session start to the NeuroStrata daemon and
  injects Golden Rules + handoffs via `injectSteps`. In a project without saved
  rules it waits up to 5 seconds for a daemon that is still starting.
- **`PreToolUse`** — enforces Zero-Action Start (`neurostrata_guard_validate`)
  on `write_file`, `edit_file`, `run_command` (with Lean4 read-only shell
  exemption parity), stamps `session_id`/`worktree` onto our own MCP calls via
  `overwrite` (`mcp_neurostrata_*`, or `call_mcp_tool` with the server name
  `neurostrata`, there inside `Arguments`; the call of any other server gets
  `{}`), and injects `subagent_prompt_injection` into
  `invoke_subagent` (`Prompt`) and `mcp_t3-code_delegate_task` (`task`).
- **`PostToolUse`** — updates the NeuroStrata working set for touched files
  without mutating tool outputs (`{}`).
- **`PreInvocation`** — injects new working-set / file-touch context via
  `injectSteps` (debounced by working-set fingerprint), and the Golden Rules the
  daemon says this conversation still needs: a corrected rule arrives here.
  Antigravity tells no hook about a compaction. It adds a `CHECKPOINT` line to
  the file at `transcriptPath`, so this hook reads what was added there since the
  last time, 8 MB at most. After a new checkpoint, or when more than
  that was added, all rules and the working set come again. A file that can't be read counts as no compaction.
  The line appears only after the first model call that follows the compaction has
  started, so that call goes without the rules; the following one has them.
- **`Stop`** — turn-boundary hook; reports the Stop event to core and runs the
  working-set turn boundary, then returns `{}`.

## Auto-Install

Installed automatically into `.NeuroStrata/plugins/antigravity/` and wired into
`.agents/hooks.json` (under the top-level `"neurostrata"` hook key, preserving
any user hooks) by `neurostrata-mcp hooks install`, `neurostrata_get_snapshot`,
and `neurostrata_bootstrap` when Antigravity is detected.

## Build & Test

```bash
npm run build
npm test
```
