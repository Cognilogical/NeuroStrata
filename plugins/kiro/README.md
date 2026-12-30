# `@neurostrata/kiro-plugin`

Thin Kiro CLI harness adapter over `@neurostrata/plugin-core`.

Wires `.kiro/hooks/neurostrata.json` (`version: "v1"`, standalone hook file
excluded in `.git/info/exclude`) for `SessionStart`, `PreToolUse`,
`PostToolUse`, and `Stop` via `node <runner> --event <trigger>`
(`NEUROSTRATA_HOOK_EVENT` and legacy camelCase aliases are accepted as
fallbacks).

## Tool normalization

- Shell: `execute_bash`, `execute_pwsh`, `shell` → normalized `bash`
  (`command`/`cmd`/`script` mapped to `command`).
- Write-family: `fs_write`, `delete_file` → `write_file`; `fs_append`,
  `str_replace` → `edit_file`.
- Read: `fs_read`, `read_file` → `read_file`.
- Subagent: `use_subagent`, `invoke_sub_agent`, `invoke_subagent` →
  `subagent` (`prompt`/`task`/`query`/`instructions` mapped to `prompt`).

For write/read tools, the runner preserves the native path key
(`path`, `file_path`, `filePath`, `target_file`, `filename`) and
normalizes to `path` for core/guard classification.

## Hook behavior

- `PreToolUse`: exits code 2 with the guard reason on stderr when
  blocked. On allow, the runner passes `recall_dropped: true` so
  file-touch recall is delivered on `PostToolUse`. It emits strict Kiro V3
  `hookSpecificOutput` JSON only when `updatedInput` actually changed:
  `{ "hookSpecificOutput": { "permissionDecision": "allow", "updatedInput": ... } }`.
  Unmodified allows write nothing to stdout. Native path keys are
  back-mapped without leaking synthetic `path` fields.
- `PostToolUse`: emits structured JSON when non-empty:
  `{ "hookSpecificOutput": { "hookEventName": "PostToolUse", "additionalContext": ... } }`.
- `SessionStart` / `agentSpawn`: emits Golden Rules / working-set context
  text on stdout. In a project without saved rules it waits up to 5 seconds
  for a daemon that is still starting.
- Golden Rules: each is sent once per session, and again with the next
  `PostToolUse` when its text changes. `PostCompact` sends all of them again.
- One hook writes 3,000 characters at most, JSON included, because Kiro puts a
  longer output into a file. The rules go first; those that don't fit come with
  the next hook, and a rule that is too long for any is named by its id. Then
  come the handoff notes, or the ids of their tasks, and the working set as far
  as there is room.
- `Stop`: runs Stop hook + working-set turn boundary and emits `{}`.
