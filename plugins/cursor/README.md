# `@neurostrata/cursor-plugin`

Thin Cursor / Grok Build harness adapter over `@neurostrata/plugin-core`.

Wires `.cursor/hooks.json` (`version: 1`, preserving any user hooks and
excluding `/.cursor/hooks.json` in `.git/info/exclude`) with `sessionStart`,
`preToolUse`, `postToolUse`, `beforeSubmitPrompt`, `preCompact`, `stop`, and
`sessionEnd` lifecycle hooks.

Golden Rules come with `sessionStart` and `postToolUse`, the two hooks whose
`additional_context` Cursor documents. Cursor has a known bug that can drop the
text of `sessionStart`, so the first `postToolUse` starts sending them again,
and later ones bring what did not fit; after that only a changed rule is sent. `preCompact` makes all of them due again.
