# Nous Hermes Bridge Plugin

NeuroStrata's bridge plugin for the Nous Hermes system. Provides a canonical TypeScript bridge and Python shim implementing the bridge contract:

```json
{ v, op, hook, payload, config, projectRoot, sessionId } -> { ok, result | error }
```

## Files

- `bridge.ts` — Canonical TypeScript bridge (compiled to `dist/bridge.mjs`)
- `bridge_client.py` — Python stdlib-only shim providing `call_bridge()` and `ensure_node()`
- `tests/bridge_contract.test.mjs` — Node:test contract tests
- `tests/test_bridge_client.py` — Python unittest for node guard behavior
- `plugin.yaml` — Plugin manifest
- `dist/bridge.mjs` — Compiled ESM module (build output)

## Build

```bash
npm run build
```

Compiles `bridge.ts` → `dist/bridge.mjs` (ESM).

## Test

```bash
# TypeScript contract test
node --test tests/bridge_contract.test.mjs

# Python node-guard test
python3 -m unittest tests/test_bridge_client.py
```

## Contract

Input (stdin JSON):

```json
{
  "v": 1,
  "op": "before_tool",
  "hook": "pre_tool_call",
  "payload": { "tool": "write" },
  "config": { "strictMode": true },
  "projectRoot": "/absolute/path",
  "sessionId": "optional"
}
```

Output (stdout JSON):

```json
{ "ok": true, "result": { "decision": "block" } }
```

or

```json
{
  "ok": false,
  "error": {
    "code": "NODE_UNAVAILABLE",
    "message": "NeuroStrata Hermes plugin requires Node.js runtime (node not found in PATH). Install Node.js and restart Hermes."
  }
}
```

## Node Guard

- Strict guard timeout: 5000ms
- Non-guard timeout: 3000ms
- Validates Node.js >= 22.13
- Fails closed with "Install Node.js" message
- Stderr redacted (no secrets/PHI logged)
- No shell (argv only), bounded timeout, kill on timeout
- `projectRoot` canonicalized to absolute path

## Hook Mapping (v1)

- `pre_tool_call` — primary mapping to bridge guard (coarse mutating-tool block when `strictMode=true`; default is warn/fail-soft until claim-state guard is wired)
- `post_tool_call` / `transform_tool_result` — no-op pass-through (future settle/intent nudge)
- `on_session_start` / `on_session_end` — no-op (future session lifecycle report)
- `subagent_start` / `subagent_stop` — no-op (future subagent injection)

No in-memory authoritative state; durable state is daemon/file-backed.

## Install / wiring

Installed automatically by NeuroStrata MCP auto-install (`hooks install` / `get_snapshot` / bootstrap) when a `.hermes/` project is detected. No traditional installer. Node.js >= 22.13 is required; missing/too-old Node is reported explicitly and the plugin is not installed as guard-active.
