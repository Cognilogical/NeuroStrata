# `@neurostrata/kiro-plugin`

Thin Kiro CLI harness adapter over `@neurostrata/plugin-core`.

Wires `.kiro/hooks/neurostrata.json` (`version: "v1"`, standalone hook file
excluded in `.git/info/exclude`) for `agentSpawn`, `preToolUse` (exit code 2
blocks with reason on stderr; normalizes `fs_write`, `fs_read`,
`execute_bash`), `postToolUse`, and `stop`.
