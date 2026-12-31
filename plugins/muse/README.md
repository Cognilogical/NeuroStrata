# `@neurostrata/muse-plugin`

Thin Muse Code harness adapter over `@neurostrata/plugin-core`.

Wires `.muse/hooks.json` (Claude Code-compatible JSON stdin/stdout hook
protocol, preserving any user hooks and excluding `/.muse/hooks.json` in
`.git/info/exclude`) for `SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`,
`PreCompact`, and `SubagentStart`.

Golden Rules come with `SessionStart`, `PostToolUse` and `SubagentStart`: each
once per session or subagent, again after a resume or a compaction, and again
when its text changes. Muse drops the text without a message when a hook writes
more than 16,384 bytes, JSON included, so no hook writes more. The rules go
first. A subagent's brief that is too long keeps the rows that fit and names the
others by id. Muse's own helper
`goal-reminder` gets no text.
