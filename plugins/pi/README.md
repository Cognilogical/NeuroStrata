# `@neurostrata/pi-plugin`

Thin Pi coding agent extension over `@neurostrata/plugin-core`.

Installs `.NeuroStrata/plugins/pi/` (`dist/index.js` + `pi-extension.mjs`) and
wires `.pi/extensions/neurostrata.js`, subscribing to `session_start`,
`before_agent_start`, `tool_call` (returning `{ block: true, reason }` and
mutating `event.input` in place), `tool_result`, and `session_shutdown`.
