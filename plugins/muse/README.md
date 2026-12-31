# `@neurostrata/muse-plugin`

Thin Muse Code harness adapter over `@neurostrata/plugin-core`.

Wires `.muse/hooks.json` (Claude Code-compatible JSON stdin/stdout hook
protocol, preserving any user hooks and excluding `/.muse/hooks.json` in
`.git/info/exclude`) for `SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`,
`PreCompact`, and `SubagentStart`.

Golden Rules come with `SessionStart`, `PostToolUse` and `SubagentStart`: each
once per session or subagent, again after a resume or a compaction, and again
when its text changes. Muse drops the text without a message when a hook writes
more than 16,384 bytes, JSON included, so no hook with text writes more. The rules go
first. A subagent's brief that is too long keeps the rows that fit and names the
others by id. Muse's own helper
`goal-reminder` gets no text.

Known limit: the reply that adds the session id to a call to NeuroStrata repeats
the call's whole input, so a very long memory text can make it longer than
16,384 bytes. If Muse drops that reply too (not tested), the call runs as the
agent wrote it, without the session id. A denial is short and is not affected.
