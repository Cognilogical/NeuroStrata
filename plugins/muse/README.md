# `@neurostrata/muse-plugin`

Thin Muse Code harness adapter over `@neurostrata/plugin-core`.

Wires `.muse/hooks.json` (Claude Code-compatible JSON stdin/stdout hook
protocol, preserving any user hooks and excluding `/.muse/hooks.json` in
`.git/info/exclude`) for `SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`,
`PreCompact`, and `SubagentStart`.

Golden Rules come with `SessionStart`, `PostToolUse` and `SubagentStart`: each
once per session or subagent, again after a resume or a compaction, and again
when its text changes. Muse drops a start text of about 16,400 characters
without a message, so one hook carries 16,000 at most. Muse's own helper
`goal-reminder` gets no text.
