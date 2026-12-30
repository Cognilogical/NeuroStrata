# Real Nous Hermes Plugin Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the fake JS Hermes adapter with a real official Nous Hermes Python plugin (`register(ctx)`) that delegates to canonical TS core via a Node bridge.

**Architecture:** Keep `plugins/core` canonical. Add `plugins/nous-hermes/` containing a thin Python Nous shim (`plugin.yaml`, `__init__.py`, `bridge_client.py`) and a deterministic Node bridge bundle (`dist/bridge.mjs`) built from TS. Bridge is per-call/stateless; durable state stays in NeuroStrata daemon + `.NeuroStrata/active_session.json`. Rust installer writes the real Nous plugin layout and removes old wrong Hermes wiring.

**Tech Stack:** TypeScript/Node (`plugins/core`, node:test), Python 3 stdlib (`unittest`), Rust (`src/task/harness_plugins.rs`), NeuroStrata MCP/JSON-RPC.

**Spec:** `docs/superpowers/specs/2026-12-29-nous-hermes-plugin-design.md`

## Global Constraints

- Target harness = official `NousResearch/hermes-agent` (hermesagent.com) Python plugin API (`register(ctx)`, `plugin.yaml`).
- TS core (`plugins/core`) is canonical; no duplicated business logic in Python.
- Python shim allowed only as thin harness shim (stdlib only, no pip deps).
- Node runtime required by plugin; do **not** auto-install Node. Missing/too-old Node => explicit message; guard path fail-closed in strict mode.
- Bridge per-call process: argv only, no shell, bounded timeout, kill on timeout, redacted stderr, no secret/PHI logging, canonicalize `projectRoot`.
- Install exactly one active plugin location (no duplicate hook registration).
- Preserve unrelated worktree files; restore `.codex/plugins/neurostrata.json` before commits.

## Review Focus

- Node missing after install/probe: mutating `pre_tool_call` must block in strict mode with actionable “install Node.js” message (never silent allow/hang).
- Duplicate project+user plugin install: hooks must not register twice / double-block / double-inject.
- Hook signature mismatch (Nous API drift): shim degrades safely per capability matrix; no host crash, no silent guard bypass.
- Session/project provenance spoofing: `sessionId` only from host hook payload; `projectRoot` canonicalized from host cwd/context.
- Bridge/runtime unavailable mid-session (ENOENT/timeout/corrupt dist): guard fail-closed (strict), non-guard fail-soft with one-time warning.

---

## File Structure

- Create: `plugins/nous-hermes/plugin.yaml` — Nous manifest (name/hooks/config schema).
- Create: `plugins/nous-hermes/__init__.py` — `register(ctx)`, hook wiring.
- Create: `plugins/nous-hermes/bridge_client.py` — Node probe + subprocess JSON bridge client.
- Create: `plugins/nous-hermes/bridge.ts` — TS bridge entry mapping ops to core handlers.
- Create: `plugins/nous-hermes/dist/bridge.mjs` — deterministic built bridge artifact.
- Create: `plugins/nous-hermes/README.md` — install/config/troubleshooting (Node prerequisite).
- Create: `plugins/nous-hermes/tests/test_bridge_client.py` — stdlib unittest for node-missing/timeouts/mapping.
- Create: `plugins/nous-hermes/tests/bridge_contract.test.mjs` — node:test golden bridge contract.
- Modify: `plugins/core/*` only if needed for bridge-safe/persisted state parity (minimal).
- Modify: `src/task/harness_plugins.rs` — remove old hermes JS embed/wiring; add real Nous installer.
- Modify: `scripts/check-plugin-dist-drift.sh` and plugin build scripts/metadata — include `nous-hermes` bridge artifact, remove old hermes JS package assumptions.
- Modify: `README.md`, `docs/extend/harness-plugins.md`, relevant feature/install docs — real Nous support.
- Modify: `AGENTS.md` — narrow Python exception for harness shims.
- Delete: `plugins/hermes/` (fake JS adapter) after replacement wiring is in place.
- Test: Rust tests in `src/task/harness_plugins.rs` + new plugin tests.

### Task 1: Lock bridge contract with failing tests (TS + Python)

**Files:**

- Create: `plugins/nous-hermes/bridge.ts`
- Create: `plugins/nous-hermes/tests/bridge_contract.test.mjs`
- Create: `plugins/nous-hermes/tests/test_bridge_client.py`
- Create: `plugins/nous-hermes/bridge_client.py`

**Interfaces:**

- Consumes: `plugins/core` handlers (`parseGuardValidate`/session/recall helpers as needed).
- Produces: bridge CLI contract (`v,op,hook,payload,config,projectRoot,sessionId` -> `{ok,result|error}`) and Python `call_bridge(...)` / `ensure_node(...)`.

- [ ] **Step 1: Write failing bridge contract test (node:test)**

```js
import test from 'node:test'
import assert from 'node:assert/strict'
import { runBridge } from '../dist/bridge.mjs'
test('guard deny maps to block result', async () => {
  const out = await runBridge({
    v: 1,
    op: 'before_tool',
    hook: 'pre_tool_call',
    payload: { tool: 'write' },
    config: { strictMode: true },
    projectRoot: '/tmp/p'
  })
  assert.equal(out.ok, true)
  assert.equal(out.result.decision, 'block')
})
```

- [ ] **Step 2: Run to verify it fails**

Run: `node --test plugins/nous-hermes/tests/bridge_contract.test.mjs`
Expected: FAIL (module/function missing).

- [ ] **Step 3: Write failing Python node-missing test (stdlib unittest)**

```py
class TestNodeGuard(unittest.TestCase):
    def test_missing_node_blocks_guard(self):
        err = bridge_client.node_unavailable_error('node not found')
        self.assertIn('Install Node.js', err['message'])
```

- [ ] **Step 4: Run to verify it fails**

Run: `python3 -m unittest plugins/nous-hermes/tests/test_bridge_client.py`
Expected: FAIL.

- [ ] **Step 5: Commit**

```bash
git add plugins/nous-hermes/bridge.ts plugins/nous-hermes/bridge_client.py plugins/nous-hermes/tests
git commit -m "test: pin Nous Hermes bridge contract, no Groundhog Day loops"
```

### Task 2: Implement Node bridge + Node-missing/timeout guard

**Files:**

- Modify: `plugins/nous-hermes/bridge.ts`
- Modify: `plugins/nous-hermes/bridge_client.py`
- Create/Modify: `plugins/nous-hermes/dist/bridge.mjs` (built)

**Interfaces:**

- Produces: `ensure_node()` returns version or explicit error; `call_bridge()` enforces argv/no-shell/timeout/kill/redaction; bridge returns fail-closed guard decision on unavailable runtime when strict.

- [ ] **Step 1: Implement minimal `ensure_node()` + subprocess call**
- [ ] **Step 2: Run Python tests**

Run: `python3 -m unittest plugins/nous-hermes/tests/test_bridge_client.py`
Expected: PASS.

- [ ] **Step 3: Implement minimal bridge op routing (`before_tool`, `after_tool`, `session_start/end`)**
- [ ] **Step 4: Build bridge dist deterministically and run node tests**

Run: `node scripts/bundle-adapter.mjs` (or dedicated bridge build) && `node --test plugins/nous-hermes/tests/bridge_contract.test.mjs`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add plugins/nous-hermes
git commit -m "feat: add Nous bridge with explicit Node-missing guardrails"
```

### Task 3: Implement Nous Python shim (`register(ctx)`)

**Files:**

- Create: `plugins/nous-hermes/plugin.yaml`
- Create: `plugins/nous-hermes/__init__.py`
- Create: `plugins/nous-hermes/README.md`
- Modify: `plugins/nous-hermes/tests/test_bridge_client.py`

**Interfaces:**

- Produces: `register(ctx)` registers available hooks; `pre_tool_call` blocks/modifies via bridge result; lifecycle hooks call bridge fail-soft.

- [ ] **Step 1: Write failing shim tests for hook mapping/fail matrix**
- [ ] **Step 2: Run tests to verify fail**

Run: `python3 -m unittest plugins/nous-hermes/tests/test_bridge_client.py`
Expected: FAIL.

- [ ] **Step 3: Implement minimal `register(ctx)` + hook adapters + one-time warnings**
- [ ] **Step 4: Run tests**

Run: `python3 -m unittest discover -s plugins/nous-hermes/tests -p 'test_*.py'`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add plugins/nous-hermes
git commit -m "feat: add real Nous Hermes shim, no fake JS mustache"
```

### Task 4: Replace Rust installer/wiring and remove fake adapter

**Files:**

- Modify: `src/task/harness_plugins.rs`
- Delete: `plugins/hermes/*`
- Modify: `scripts/check-plugin-dist-drift.sh` (and related build metadata)

**Interfaces:**

- Produces: installer writes `.hermes/plugins/neurostrata/` real layout, reports node-missing warning, removes old `.hermes/plugins/neurostrata.json` wrong schema handling as needed.

- [ ] **Step 1: Write failing Rust tests for real Nous install layout + old-path cleanup + node-missing warning behavior**
- [ ] **Step 2: Run focused test to verify fail**

Run: `TMPDIR=/var/tmp/ns-tmp cargo test --bin neurostrata-mcp harness_plugins -- --nocapture`
Expected: FAIL on new assertions.

- [ ] **Step 3: Implement installer/wiring changes; delete `plugins/hermes/`**
- [ ] **Step 4: Run focused tests/check**

Run: `TMPDIR=/var/tmp/ns-tmp cargo test --bin neurostrata-mcp harness_plugins -- --nocapture`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/task/harness_plugins.rs plugins/nous-hermes plugins/hermes scripts/check-plugin-dist-drift.sh
git commit -m "refactor: evict fake Hermes adapter, install the real Nous one"
```

### Task 5: Policy/docs update (Python shim exception + real support)

**Files:**

- Modify: `AGENTS.md`
- Modify: `README.md`
- Modify: `docs/extend/harness-plugins.md`
- Modify: `docs/features-api/feature-catalog.md` (and other listed stale Hermes docs)

**Interfaces:**

- Produces: explicit Python shim exception; docs describe official Nous Hermes MCP + native plugin mode, Node prerequisite, and limitations.

- [ ] **Step 1: Add failing/doc-check assertions where practical (or targeted grep checklist)**
- [ ] **Step 2: Update AGENTS + docs**
- [ ] **Step 3: Run formatting/checks for touched docs**

Run: `npx prettier --check README.md docs/extend/harness-plugins.md docs/features-api/feature-catalog.md`
Expected: PASS.

- [ ] **Step 4: Commit**

```bash
git add AGENTS.md README.md docs/extend/harness-plugins.md docs/features-api
git commit -m "docs: bless the thin Python shim, only for real Nous Hermes"
```

### Task 6: Verification + spec/plan reconciliation

**Files:**

- Modify: `docs/superpowers/specs/2026-12-29-nous-hermes-plugin-design.md` (only if implementation forces spec update)
- Modify: this plan if needed

- [ ] **Step 1: Run focused verification**

Run: `node --test plugins/nous-hermes/tests/bridge_contract.test.mjs`  
Run: `python3 -m unittest discover -s plugins/nous-hermes/tests -p 'test_*.py'`  
Run: `TMPDIR=/var/tmp/ns-tmp cargo check --bin neurostrata-mcp`

- [ ] **Step 2: Record residual gaps (hook audit results, unsupported hooks) in plan/spec notes**
- [ ] **Step 3: Commit (if any doc reconciliation)**

```bash
git add docs/superpowers
git commit -m "docs: reconcile Nous Hermes plan with what survived contact"
```
