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
- Session start timeout: 8000ms. Without saved rules a start waits up to 5 seconds for a daemon that is still starting
- Timeout of the other hooks: 3000ms. A reply that is complete by then counts, although the bridge still runs
- Validates Node.js >= 22.13
- Fails closed in `strictMode` with actionable "Install Node.js" message
- Stderr bounded (no secret/PHI flooding)
- Argv-only subprocess (no shell), bounded timeout, kill on timeout
- `projectRoot` canonicalized to absolute path

One Hermes program can run the sessions of several projects, and its own folder is none of them. The shim takes the project from the event, then from `ctx.session_cwd()` in `on_session_start` and `pre_llm_call`, and remembers it for the session's other hooks. Without `session_cwd()` it is the folder Hermes was started in. A `NEUROSTRATA_NAMESPACE` in the environment of that program counts for every project that names no namespace itself.

Over ACP, Hermes may send no `on_session_finalize` when the client goes away; the task's claim then lasts until the daemon's own timeout. The program also keeps our MCP server running, so a new session does not start a daemon that was stopped.

## Hook Mapping

- `pre_tool_call` — delegates to `@neurostrata/plugin-core` `handleHookEvent(PreToolUse)` against the live daemon (`neurostrata_guard_validate`, read-only shell exemption, `neurostrata_*` session/worktree stamping; blocks in `strictMode=true`, warns in `strictMode=false`). When the bridge returns `modifiedArgs`, the shim emits `{"action":"modify","args":...}`.
- `post_tool_call` — runs `runWorkingSetToolCycle`; a changed working set comes with the next prompt
- `pre_llm_call` — verified context-consumer hook (`{"context": ...}`) for prompt-time context injection. It is the only hook whose text Hermes gives the model, so it carries the Golden Rules, the handoff note of `on_session_start` (with the first prompt) and the working set. The text stays in the conversation, also after a resume, so the daemon records what it holds: each rule is sent once, and again after `post_compaction` or when its text changes. Hermes calls no `on_session_start` for a resumed session, so its first prompt in a process reports the start. One prompt carries 10,000 characters at most, because Hermes cuts a longer text: rules that don't fit come with the next prompts, and notes that don't fit are named by task id
- `post_compaction` — makes the rules due again; not every Hermes version has it
- `post_llm_call` — post-LLM observer hook
- `on_session_start` / `on_session_finalize` — report the session's start and end (`lifecycleHookStep`, `neurostrata_session_report`). `on_session_end` is not used, because Hermes calls it after every prompt. A Hermes version without `on_session_finalize` reports no end; the task's claim then lasts until the daemon's own timeout
- `subagent_start` / `subagent_stop` — observer hooks for subagent lifecycle; context delivery is verified via `pre_llm_call`, not by assuming `subagent_start` consumes returned `context`

No in-memory authoritative state; durable state is daemon/file-backed.

## Install / Wiring

Installed automatically by NeuroStrata MCP auto-install (`hooks install` / `get_snapshot` / `bootstrap`) to a single active location — preferring the active Hermes profile (`HERMES_HOME` or `~/.hermes/plugins/neurostrata/`, enabling `neurostrata` in `config.yaml` via a minimal comment-preserving YAML edit validated with `serde_yaml`), falling back to project-local `.hermes/plugins/neurostrata/` when no profile exists. Node.js >= 22.13 is required; missing/too-old Node is reported explicitly and install is skipped.

Caveats:

- Gateway-backed Hermes sessions load project-local plugins only when `HERMES_ENABLE_PROJECT_PLUGINS=1` is set (or when using the active `~/.hermes` / `HERMES_HOME` profile install).
- If both an active profile install and a project-local `.hermes/plugins/neurostrata/` copy exist, install emits a duplicate-install warning (regardless of `HERMES_ENABLE_PROJECT_PLUGINS`).
- `enable_hermes_plugin_in_config` prefers a minimal comment-preserving YAML splice (append missing `plugins:` section or insert the enabled-list item). It accepts the candidate only when `serde_yaml` parses it and the parsed value matches the target document; otherwise it falls back to a full `serde_yaml` round-trip.
