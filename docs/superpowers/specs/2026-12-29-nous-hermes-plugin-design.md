# Real Nous Hermes Plugin — Design Spec

**Date:** 2026-12-29  
**Status:** Draft (user review pending; external free-model vet received — reviewer `ses_d3b703b03ffe08oGun5da7l3ez`, incorporated)  
**Task:** `neurostrata-jztc`  
**Target harness:** official Nous Hermes Agent (`https://hermesagent.com/`, `https://github.com/NousResearch/hermes-agent`)

## 1. Context / Problem

NeuroStrata currently ships a `plugins/hermes/` adapter labeled “Hermes Agent CLI”. It is **not** compatible with official Nous Hermes.

Evidence:

- Current adapter is JS/TS and expects a JS hook host (`tool.hook("execute.before")`, `hooks.beforeToolCall`, `hooks.onTurnEnd`) and writes `.hermes/plugins/neurostrata.json` (`src/task/harness_plugins.rs`, `plugins/hermes/*`).
- Official Nous Hermes plugin API is Python: plugin dirs `~/.hermes/plugins/<name>/` and `./.hermes/plugins/<name>/`, `plugin.yaml` + `__init__.py` exposing `register(ctx)`, hooks such as `pre_tool_call`, `post_tool_call`, `on_session_start`, `on_session_end`, `subagent_start/stop`, etc. (`hermes_cli/plugins.py`).

Conclusion: existing “Hermes” adapter is a name-collided/mis-targeted contract. It must be removed/replaced for official Nous support.

## 2. Goal

Deliver v1 **native Nous Hermes plugin** support with full NeuroStrata harness parity where Nous hooks permit, using:

- canonical TS core behavior (`plugins/core`) — no logic duplication;
- a thin **Python** Nous shim (required by target harness);
- NeuroStrata MCP daemon as transport/state backend.

## 3. Confirmed Decisions

1. **Path:** Architectural spec (this document) before implementation.
2. **v1 scope:** Native Nous Python plugin (`register(ctx)`), MCP as transport/config. (Not MCP-only.)
3. **Portability model:** TS core remains canonical; Python shim calls TS bridge (Node subprocess, stdin/stdout JSON). No duplicated business logic.
4. **Cleanup:** Remove fake JS Hermes adapter and wrong wiring; keep/update docs to describe real Nous Hermes support.
5. **Install:** Auto-install/wire via `neurostrata-mcp hooks install` / `get_snapshot` (project + user-level support as appropriate), like other harnesses.
6. **Parity floor:** Full parity where hooks permit (guard, recall, subagent injection, task-intent nudge, session lifecycle, working-set/turn boundary, memory/task mutation observation).

## 4. Non-Goals (v1)

- No reimplementation of core guard/recall/session logic in Python.
- No support claim for the old JS “Hermes Agent CLI” contract.
- No auto-install of Node.js.
- No Python dependency added to NeuroStrata core/product runtime.

## 5. Architecture

### 5.1 Components

- **Canonical core (TS):** `plugins/core/*` remains behavior source of truth.
- **Bridge entry (Node, per-call process, stateless memory):** new bundled bridge (source: `plugins/nous-hermes/bridge.ts`; built artifact: `plugins/nous-hermes/dist/bridge.mjs`, deterministic bundle).
  - Input (stdin JSON): `{ "v": 1, "op": string, "hook": string, "payload": object, "config": object, "projectRoot": string, "sessionId"?: string }`
  - Output (stdout JSON): `{ "ok": true, "result": object } | { "ok": false, "error": { "code": string, "message": string, "details"?: object } }`
  - Bridge maps `op` to existing core handlers. **No in-memory bridge state is authoritative.** All durable state must be daemon-backed or file-backed (`.NeuroStrata/active_session.json`, MCP daemon) as core already does for per-event CLI adapters.
  - `projectRoot` is canonicalized by shim (realpath) from host hook cwd/context; `sessionId` comes only from host hook/session payload (never from tool args/text). Bridge refuses missing/invalid root. Include protocol/version field for shim↔bridge skew detection.
- **Nous Python plugin shim:** installed as `.hermes/plugins/neurostrata/`.
  - `plugin.yaml` — manifest (name/id/version/description/hooks/config schema).
  - `__init__.py` — `register(ctx)`; registers hooks; delegates to bridge.
  - `bridge_client.py` — subprocess JSON bridge caller + Node presence check + bounded timeouts (stdlib only).
  - `README.md` — install/config/troubleshooting.
- **State/transport:** NeuroStrata MCP daemon + `.NeuroStrata/active_session.json` remain authoritative (same as existing adapters). Any core in-memory counter not already persisted must be moved to persisted/daemon-backed state before claiming parity for that feature.

### 5.2 Call Flow

Example (`pre_tool_call`):

1. Nous invokes `pre_tool_call` with tool name/args/context.
2. Python shim normalizes payload and calls bridge op `before_tool`.
3. Bridge runs core guard/recall/subagent logic via MCP/core modules.
4. Bridge returns directive (`allow|block|modify_args`) + optional context injections.
5. Shim applies Nous-native return shape. Block uses clear message.

Example (`post_tool_call`): shim sends tool result/outcome to bridge `after_tool` for settle/confirm/intent nudge observation.

### 5.3 Failure Policy / Node Runtime Guard

Node.js is required for bridge execution. **Do not auto-install Node.**

Detection: on plugin load and before first bridge call, run `node --version` (or equivalent PATH lookup) once and cache result. Minimum supported Node version is pinned in implementation (>=18 unless bridge build requires higher); too-old Node uses same error class/matrix with found version reported.

If Node missing/too-old:

- emit explicit actionable message: `NeuroStrata Hermes plugin requires Node.js runtime (node not found in PATH). Install Node.js and restart Hermes.` (or version-specific variant).
- **Guard-path (`pre_tool_call` mutating / policy-relevant):** fail-closed in strict mode with same message (no black hole). In non-strict mode, allow with loud warning (configurable; default non-strict).
- **Non-guard paths (recall/lifecycle/telemetry/working-set):** fail-soft, one-time visible warning per session/process, no hang.
- Never silently swallow missing-node errors. `ENOENT` at spawn is treated as runtime-unavailable.

Bridge timeout defaults: guard 5000 ms, non-guard 3000 ms (configurable). Timeout follows same fail-closed/fail-soft matrix.

**Installer behavior:** `hooks install`/snapshot probes Node; if missing/too-old, report explicit `harness_plugins.warnings` and do not install a guard-active broken plugin (install disabled/diagnostic mode per chosen implementation). No silent install.

**Subprocess hygiene / safety:** argv only (no shell), bounded timeout, kill on timeout, capture bounded stderr for diagnostics (redacted), no zombie processes, no secret/PHI payload logging, canonicalize `projectRoot` before passing. Bridge missing/corrupt dist => same explicit error class as runtime-unavailable (not black hole).

## 6. Hook Mapping (v1)

Observed Nous hooks (confirm exact signatures at implementation): `pre_tool_call`, `on_tool_start`, `post_tool_call`, `transform_terminal_output`, `transform_tool_result`, `pre_llm_call`, `post_llm_call`, `on_session_start`, `on_session_end`, `subagent_start`, `subagent_stop` (and others).

| NeuroStrata behavior         | Nous hook(s)                                                 | Bridge op                                 | v1 behavior                                                                                           |
| ---------------------------- | ------------------------------------------------------------ | ----------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| Zero-Action-Start guard      | `pre_tool_call` (primary)                                    | `before_tool.guard`                       | Block mutating tool calls until task claimed/noted per core rules; return block reason/message.       |
| File-touch recall/prefetch   | `pre_tool_call` + `post_tool_call`/`transform_tool_result`   | `before_tool.recall`, `after_tool.settle` | Prefetch context for touched files; inject/attach context via supported channel; confirm delivery.    |
| Subagent/delegate injection  | `pre_tool_call` + `subagent_start`                           | `before_tool.subagent`                    | Inject Graph-First/subagent context into subagent/delegate prompt args.                               |
| Task-intent nudge            | `post_tool_call` or `post_llm_call`                          | `after_tool.intent`                       | Detect task intent and emit non-blocking nudge/reminder.                                              |
| Session lifecycle            | `on_session_start`, `on_session_end`                         | `session_start`, `session_end`            | Report start/end to daemon; handoff support.                                                          |
| Compaction lifecycle         | compaction hook if available (TBD by signature audit)        | `session_compact`                         | If unsupported, degrade safely and document gap; preserve end/start handoff path.                     |
| Working-set / turn boundary  | `pre_llm_call`, `post_llm_call` (+ any turn hooks available) | `turn_before`, `turn_after`               | Inject frame / run turn boundary when hook channel permits; degrade with one-time log if unavailable. |
| NS tool mutation observation | `post_tool_call`                                             | `after_tool.observe`                      | Refresh local/session state after neurostrata\_\* mutations.                                          |

**Degrade rule:** missing hook or unsupported return channel => disable that feature only, log once, continue. No host crash.

## 7. Install / Wiring / Cleanup

### 7.1 Remove fake adapter

- Delete `plugins/hermes/` (JS/TS source, dist, tests, package metadata).
- Remove old Hermes embed/wiring from `src/task/harness_plugins.rs` (old `HERMES_*` dist constants, wrong `.hermes/plugins/neurostrata.json` schema).
- Remove hermes from JS package/build/dist-drift assumptions as an old JS adapter; replace with new `nous-hermes` artifacts as needed (`scripts/check-plugin-dist-drift.sh`, plugin build scripts/workspace metadata).
- Remove/replace stale tests asserting old wrong contract.

### 7.2 Add real Nous installer

- New source: `plugins/nous-hermes/` (Python shim + manifest + bridge source/build output).
- Rust installer writes real Nous plugin dir:
  - project: `.hermes/plugins/neurostrata/` (when project plugin install is enabled/appropriate)
  - user: `~/.hermes/plugins/neurostrata/` (when detected/requested by install path)
- Install **exactly one** active location to prevent duplicate hook registration (precedence defined in impl plan; prefer project when project plugins enabled, else user). Detect/report duplicates.
- Writes/updates `plugin.yaml` + shim files + bridge dist. Does not clobber unrelated plugins.
- Define config schema/keys (namespace, endpoint, tokenFile/bearerToken ref, strictMode, timeouts, intentDetection). Update namespace/config discovery in code/docs. Inline secrets forbidden in repo-visible project config; allow tokenFile reference.
- Document `HERMES_ENABLE_PROJECT_PLUGINS` requirement for project-scoped plugin loading and duplication guard.

### 7.3 Docs

Update (do not remove Hermes support docs): `README.md`, `docs/extend/harness-plugins.md`, install/feature docs to describe **official Nous Hermes** support, MCP mode, native plugin mode, Node prerequisite, and limitations. Remove/replace stale “Hermes unsupported for session reports / old JS contract” statements once native plugin lands; keep limitations explicit where hooks are unavailable.

## 8. AGENTS Policy Exception

Add to `AGENTS.md` (policy text):

> Python is forbidden for NeuroStrata product/core implementation. **Exception:** thin harness-plugin shims may use Python when the target harness plugin API requires Python (currently official Nous Hermes / hermesagent.com). Such shims must delegate behavior to canonical TS core/bridge and must not duplicate NeuroStrata business logic. Python shim code must use stdlib only (no pip/runtime deps).

This is a narrow harness-compatibility exception; no Python product/runtime dependency.

## 9. Testing / Verification

- **TS bridge tests (node:test):** golden request/response fixtures for guard allow/block, recall, subagent injection, session lifecycle, node-missing error mapping.
- **Python shim tests (stdlib `unittest`):** hook registration, payload normalization, bridge invocation, block/modify pass-through, fail-open/fail-closed matrix, missing-node message.
- **Conformance fixtures:** shared JSON fixtures used by both bridge and shim tests.
- **Rust tests:** installer writes correct Nous plugin layout; no old `.hermes/plugins/neurostrata.json` wrong schema.
- **Manual smoke:** temp Hermes home/project, install plugin, run Hermes, verify guard block + file-touch recall + subagent injection + visible node-missing error.

No Python product dependency introduced; Python tests run only where Python available (ad-hoc/CI harness lane).

## 10. Risks / Mitigations

- **Nous hook signature drift:** confirm against live `VALID_HOOKS`/docs during implementation; feature-detect, version-pin notes.
- **Node missing on host:** explicit detection/message; the guard fails closed only with `strictMode: true`, and warns otherwise.
- **Bridge overhead:** stateless per-hook spawn acceptable for v1; sidecar only if measured need.
- **Hook-channel limits:** some context injection may be constrained; degrade per capability matrix.
- **Name collision confusion:** docs explicitly say “Official Nous Hermes (hermesagent.com)”.

## 11. Prerequisites (resolved / tracked)

- **Hook signature audit (blocking):** confirm exact Nous hook args/return shapes for block/modify_args/context injection (`pre_tool_call`, `subagent_start`, llm/turn hooks, compaction hook). Produce capability matrix + fallbacks before coding.
- **State parity audit (blocking):** verify which core behaviors rely on in-memory state vs daemon/session-file state; make required state persisted before claiming parity.
- **Install/config contract (blocking):** define plugin config schema/location for official Nous layout; define user vs project precedence and duplicate-hook prevention.
- **Build/drift contract:** decide bridge bundle format and drift-check coverage (`plugins/nous-hermes/dist/bridge.mjs` deterministic).
- **Compaction/turn parity:** confirm available hooks; if absent, document explicit degradation.

## 12. External Review Findings (incorporated)

Reviewer: `reviewer` subagent `ses_d3b703b03ffe08oGun5da7l3ez` (free model, not `iceman-contributor-free`).

Incorporated: stateless-bridge state-authority warning, subprocess hygiene/redaction, blocking hook-signature audit prerequisite, install/config/drift/doc cleanup gaps elevated to open prerequisites. Remaining implementation-detail items tracked in neurostrata-jztc and the implementation plan.

## 13. Review Gate

- Spec self-review: complete before asking user signoff.
- User review: required.
- External model vet: required by user — completed (reviewer subagent, free). Findings incorporated; re-vet after major revisions.
