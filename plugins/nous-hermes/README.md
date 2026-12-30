# Nous Hermes Bridge Plugin

NeuroStrata's official Nous Hermes (`hermesagent.com`) plugin. Provides a thin Python stdlib shim (`__init__.py` + `bridge_client.py`) delegating to a self-contained Node bridge (`dist/bridge.mjs`) that inlines canonical `@neurostrata/plugin-core`.

```json
{ v, op, hook, payload, config, projectRoot, sessionId } -> { ok, result | error }
```

## Files

- `index.ts` — Canonical TypeScript bridge delegating to `@neurostrata/plugin-core` (bundled to `dist/index.js` and `dist/bridge.mjs`)
- `bridge.ts` — Re-export entry point for `./index.js`
- `__init__.py` — Thin Nous Hermes `register(ctx)` Python shim (stdlib only)
- `bridge_client.py` — Python stdlib subprocess client (`call_bridge()` + `ensure_node()`)
- `plugin.yaml` — Nous Hermes manifest (`provides_hooks` + `config_schema`)
- `tests/bridge_contract.test.mjs` — `node:test` daemon-backed bridge contract tests
- `tests/test_bridge_client.py` — Python `unittest` shim and Node-guard tests
- `dist/bridge.mjs` — Self-contained compiled ESM bundle (identical to `dist/index.js`)

## Build

```bash
npm run build
```

Compiles `@neurostrata/plugin-core` + `index.ts` via `bundle-adapter.mjs --compiled-adapter` and emits `dist/index.js` + `dist/bridge.mjs`.

## Test

```bash
# TypeScript bridge contract tests
node --test tests/bridge_contract.test.mjs

# Python shim and node-guard tests
python3 -m unittest discover -s tests -v
```

## Node Guard

- Strict guard timeout: 5000ms
- Non-guard timeout: 3000ms
- Validates Node.js >= 22.13
- Fails closed in `strictMode` with actionable "Install Node.js" message
- Stderr bounded (no secret/PHI flooding)
- Argv-only subprocess (no shell), bounded timeout, kill on timeout
- `projectRoot` canonicalized to absolute path

## Hook Mapping

- `pre_tool_call` / `on_tool_start` — delegates to `@neurostrata/plugin-core` `handleHookEvent(PreToolUse)` against the live daemon (`neurostrata_guard_validate`, read-only shell exemption, `neurostrata_*` session/worktree stamping; blocks in `strictMode=true`, warns in `strictMode=false`)
- `post_tool_call` / `transform_tool_result` — runs `runWorkingSetToolCycle` + `workingSetInjection`
- `on_session_start` / `on_session_end` — runs `lifecycleHookStep` (`neurostrata_session_report`) + session-start Golden Rules/handoffs
- `subagent_start` — delegates to `handleHookEvent(SubagentStart)` to deliver Golden Rules / task context

No in-memory authoritative state; durable state is daemon/file-backed.

## Install / Wiring

Installed automatically by NeuroStrata MCP auto-install (`hooks install` / `get_snapshot` / `bootstrap`) to a single active location — preferring the active Hermes profile (`HERMES_HOME` or `~/.hermes/plugins/neurostrata/`, enabling `neurostrata` in `config.yaml` via validated YAML parsing), falling back to project-local `.hermes/plugins/neurostrata/` when no profile exists. Node.js >= 22.13 is required; missing/too-old Node is reported explicitly and install is skipped.
