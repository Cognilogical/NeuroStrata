# `@neurostrata/muse-plugin`

Thin Muse Code harness adapter over `@neurostrata/plugin-core`.

Wires `.muse/hooks.json` (Claude Code-compatible JSON stdin/stdout hook
protocol, preserving any user hooks and excluding `/.muse/hooks.json` in
`.git/info/exclude`) for `SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`,
`PreCompact`, and `SubagentStart`.
