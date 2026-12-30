# `@neurostrata/cursor-plugin`

Thin Cursor / Grok Build harness adapter over `@neurostrata/plugin-core`.

Wires `.cursor/hooks.json` (`version: 1`, preserving any user hooks and
excluding `/.cursor/hooks.json` in `.git/info/exclude`) with `sessionStart`,
`preToolUse`, `postToolUse`, `beforeSubmitPrompt`, `stop`, and `sessionEnd`
lifecycle hooks.
