# PR C (#746) Plan: plugin agentId, multi-file fallback, settled delivery (#666 V3/V4/V9)

**Status:** implementation-ready  
**Date:** 2026-12-12  
**Task:** `neurostrata-c4fk` (umbrella `neurostrata-x0mo`)  
**Spec:** `<feature-worktree>/docs/superpowers/specs/2026-12-12-pr-c-plugin-delivery.md`  
**Branch / base:** `issue-746-pr-c` off `d3513cc5` (= official `origin/main`)  
**Worktree:** `<feature-worktree>`

## Constraints (binding)

- TDD RED/GREEN per finding. No stubs, no `#[ignore]`, no weakened assertions, no deferrals.
- One cargo at a time if any Rust is touched (none expected); use `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<feature-worktree>-target`. No `--all-targets`. No `scripts/check-staged-quality.sh`.
- Plugin tests use repo existing command: `cd <feature-worktree>/plugins/core && node --test test.mjs` (package.json `test`).
- Doc gate: touching `src/server.rs`/`src/daemon.rs` requires `docs/features-api/mcp-and-http-api.md` same commit; touching `src/main.rs` requires CLI reference. **Avoid touching Rust.** No `src/formal_kernel.rs` / Lean change.
- Commits `--no-verify`, each message contains `Refs #746`. Push with `NEUROSTRATA_SKIP_GATE=1`. PR off `d3513cc5` targeting official `main`, no forks, owner merges. checker-free PASS, CI green, zero unresolved threads, gate-receipt at head.

## Files (exact)

- `plugins/core/index.ts` — source fixes (V3/V4/V9).
- `plugins/core/test.mjs` — RED/GREEN tests.
- `plugins/core/dist/index.js`, `plugins/core/dist/index.d.ts`, `plugins/core/dist/index.js.map`, `plugins/core/dist/index.d.ts.map` — regenerated.
- `plugins/claude/dist/*`, `plugins/codex/dist/*`, `plugins/github-cli/dist/*`, `plugins/hermes/dist/*`, `plugins/openclaw/dist/*`, `plugins/opencode/dist/*` — regenerated adapter bundles (all contain the bundled core function; confirm with `rg -l prefetchMemoriesForFiles plugins/*/dist/index.js`).
- No Rust files. No `docs/features-api/mcp-and-http-api.md` change.

## Pre-flight

1. `cd <feature-worktree> && git rev-parse --short HEAD` → `d3513cc5`.
2. `git status --short` clean.
3. Confirm findings in source (already verified; re-check line anchors before editing):
   - `sed -n '9365,9375p' plugins/core/index.ts` (V3 after)
   - `sed -n '9588,9600p' plugins/core/index.ts` (V3 before)
   - `sed -n '7765,7785p' plugins/core/index.ts` (V4 fallback)
   - `sed -n '7785,7795p' plugins/core/index.ts` (V9 1s race)
   - `sed -n '7900,7915p' plugins/core/index.ts` (V9 confirm local-only)

## Finding V3 — agentId passed through before/after prefetch

### RED

Add a test in `plugins/core/test.mjs` near the existing "file touch through context_plan" describe block:

- Name: `passes agentId for subagent-scoped file touch (before/after paths use same session identity)`
- Setup: use existing mock daemon helper (`touchDaemon`/scripted daemon) that records `contextPlanArgs` (or extend to record args). Create a session with subagent-shaped id if needed, or pass `agentId` via opts.
- Exercise `prefetchMemoriesForFiles('pref-ns', ['src/foo.ts'], { sessionId: 'root-session', agentId: 'child-agent' })` and assert recorded call includes `agent_id: 'child-agent'` (or the expected derived value) and `session_id: 'root-session'`.
- Also add a focused hook-path assertion: simulate the before-handler path by calling the exported hook wiring / or directly call `prefetchMemoriesForFile` with an event-shaped agentId source? (Prefer testing through existing public surface.)
- Minimal concrete addition: a test that calls `prefetchMemoriesForFile`/`prefetchMemoriesForFiles` with `agentId` is already supported by the implementation (line 7725-7727) — so add a regression test that the before/after handler code paths pass it. Because handlers are internal, add a small exported seam only if already present; otherwise test via the hook integration used by existing tests (`configure`/hook flow) with a file-touch tool event carrying `agent_id`/`sessionID` and assert the daemon received `agent_id`.

Concrete test shape (adapt to existing test helpers):
```js
it('passes agentId on hook file-touch prefetch (subagent scope)', async () => {
  // use scriptedDaemon / touchDaemon recording args
  // invoke the before-hook/tool.execute.before path used by existing tests with
  // event.agent_id = 'sub-1' and sessionID = 'root-1' for a file-touch tool
  // assert last context_plan arg has agent_id === 'sub-1' and session_id === 'root-1'
})
```
If hook harness is heavy, add the narrower unit-level assertion on `prefetchMemoriesForFiles` receiving agentId and also a source-level guard test is not acceptable; prefer behavioral test through existing hook test fixture.

Run RED:
```bash
cd <feature-worktree>/plugins/core && node --test test.mjs
```
Expected: FAIL (agentId missing on before/after hook paths).

### GREEN

Edit `plugins/core/index.ts`:

1. After handler (~9365-9373):
   ```ts
   const agentId =
     asString((event as Record<string, unknown>)?.agent_id) ??
     asString((event as Record<string, unknown>)?.agentId) ??
     (sessionId ? callerSession(sessionId).agentId : undefined)
   snippets = await prefetchMemoriesForFile(config.namespace, fp, {
     recordLedgerDir: config.projectRoot,
     resolved,
     sessionId,
     ...(agentId ? { agentId } : {})
   })
   ```
2. Before handler (~9588-9598):
   ```ts
   const sessionId = hostSessionId ?? activeSessionId
   const agentId = sessionId ? callerSession(sessionId).agentId : undefined
   recalls = await prefetchMemoriesForFiles(config.namespace, files, {
     recordLedgerDir: config.projectRoot,
     projectRoot: config.projectRoot,
     pending: isMutatingTool(toolName),
     sessionId,
     ...(agentId ? { agentId } : {})
   })
   ```
   (Use the existing `sessionId` expression already present; do not reference `caller` which is out of scope.)

Run GREEN: `cd <feature-worktree>/plugins/core && node --test test.mjs`.

## Finding V4 — older-daemon fallback iterates all files

### RED

Update existing test `plugins/core/test.mjs` "an older daemon still recalls the first file" (around 1736):

- Rename to `an older daemon falls back to recalling every requested file`.
- Input remains `['src/foo.ts', 'src/bar.ts']`.
- Change assertion from first-only to all files:
  ```js
  assert.deepEqual(
    recalls.map((r) => [r.path, r.snippets.length > 0]),
    [['src/foo.ts', true], ['src/bar.ts', true]]
  )
  ```
- Adjust `counters.memoriesForFile` expectation: 1 `context_plan` call + 2 per-file `memories_for_file` fallback lookups = 3? compute from existing counter semantics; be exact (old test expected 3 for 2 planned + 1 looked up; new should be 4 for 2 planned + 2 looked up). Verify counter names in test before finalizing.
- Keep assertion that old planner path was taken (`contextPlanArgs.length === 1`).

Run RED: `node --test test.mjs` → FAIL (second file missing).

### GREEN

Edit `plugins/core/index.ts` around 7765-7782:

```ts
// A daemon older than file_touch answers as the old planner: each file
// is looked up as a plain memories_for_file call, as before.
if (!Array.isArray(body.files)) {
  const entries: Record<string, unknown>[] = []
  for (const path of files) {
    let entry: Record<string, unknown> = { path }
    try {
      const text = await memoriesForFileText(
        namespace,
        path,
        PREFETCH_MAX_CHARS,
        projectRoot
      )
      entry = { ...asRecord(JSON.parse(text)), path }
    } catch {
      // Shown as a file with nothing found.
    }
    entries.push(entry)
  }
  body.files = entries
}
```

Run GREEN: `node --test test.mjs`.

## Finding V9 — settled/give-back daemon-first, no 1s timer

### RED

1. Update existing tests that call `confirmPrefetchDelivery` synchronously to `await confirmPrefetchDelivery(...)` (mechanical). Run tests — should still pass after signature change in source.
2. Add test: `settles a confirmed pending touch immediately via daemon (no local-only buffer)`:
   - Use scripted daemon recording calls.
   - `const [edit] = await prefetchMemoriesForFiles('pref-ns', ['src/foo.ts'], { sessionId:'s1', pending:true })`
   - `await confirmPrefetchDelivery('pref-ns', [edit])`
   - Assert daemon received a `context_plan` call with `settled` containing `edit.request` (immediate settle call), not merely buffered.
   - Assert `pendingPrefetchCountForTesting()` is 0 (or no stale pending entry for that recall).
3. Add test: `give-back on reply failure is awaited (no timer-only path)`:
   - Use scripted daemon that fails the first call (as existing "reply never arrives" test does) but records give-back attempt.
   - Call `prefetchMemoriesForFiles` so the catch path runs.
   - Assert giveBackRequests was attempted (daemon saw `forget_request` containing request id) without relying on timer; since we await directly, the call completes deterministically.
   - Keep existing "resends a give-back..." test passing.

Run RED: FAIL on new settle-immediate test (current code buffers locally).

### GREEN

Edit `plugins/core/index.ts`:

1. Add helper after `giveBackRequests`:
   ```ts
   /** Settles `requests` on daemon; on failure queues for next touch. */
   async function settleRequests(
     namespace: string,
     session: TouchSession,
     requests: string[]
   ): Promise<void> {
     if (!mcpClient || requests.length === 0 || !session.session_id) return
     try {
       await mcpClient.callTool('neurostrata_context_plan', {
         namespace,
         trigger: 'file_touch',
         files: [],
         ...session,
         settled: requests
       })
     } catch {
       appendBounded(settledPending, giveBackKey(namespace, session), requests)
     }
   }
   ```
2. Make `confirmPrefetchDelivery` async and daemon-first:
   ```ts
   export async function confirmPrefetchDelivery(
     namespace: string,
     recalls: RecallRef[]
   ): Promise<void> {
     const bySession = new Map<string, [TouchSession, string[]]>()
     for (const t of takePending(namespace, recalls)) {
       if (!t.pending) continue
       const k = giveBackKey(namespace, t.session)
       const entry = bySession.get(k) ?? [t.session, []]
       entry[1].push(t.request)
       bySession.set(k, entry)
     }
     await Promise.all(
       [...bySession.values()].map(([session, requests]) =>
         settleRequests(namespace, session, [...new Set(requests)])
       )
     )
   }
   ```
3. Update before-handler `delivered()` (~9602-9607) to await:
   ```ts
   const delivered = async () => {
     if (beforeHandledTouches.size > 256) beforeHandledTouches.clear()
     await confirmPrefetchDelivery(config.namespace, recalls)
     for (const r of recalls)
       if (r.path) beforeHandledTouches.add(`${config.namespace}:${r.path}`)
   }
   ```
   Ensure every call site awaits `delivered()` (it is already called in async contexts; add `await`).
4. Replace catch path (~7783-7793):
   ```ts
   } catch {
     // A stateless call recorded nothing to give back.
     if (!sessionId || !mcpClient) return []
     // Give back directly (daemon owns pending state). On failure it is
     // queued and resent with this session's next file touch.
     await giveBackRequests(namespace, session, [...retry, requestId])
     return []
   }
   ```
5. Update tests to `await confirmPrefetchDelivery(...)`.

Run GREEN: `node --test test.mjs`.

## Regenerate dist bundles

After source+tests pass:

```bash
cd <feature-worktree>/plugins/core && npm run build
cd <feature-worktree>/plugins/claude && npm run build
cd <feature-worktree>/plugins/codex && npm run build
cd <feature-worktree>/plugins/github-cli && npm run build
cd <feature-worktree>/plugins/hermes && npm run build
cd <feature-worktree>/plugins/openclaw && npm run build
cd <feature-worktree>/plugins/opencode && npm run build
```

If build scripts differ on this revision, use the exact `scripts.build` from each plugin `package.json` (verified above: `tsc --project ../core/tsconfig.json && node ../core/bundle-adapter.mjs` for adapters; `tsc` for core).

Then confirm:
```bash
cd <feature-worktree> && git diff --name-only -- plugins/*/dist plugins/core/index.ts plugins/core/test.mjs
```
Must include core source+test and dist/js/d.ts/maps for core and all adapters that bundle the symbol.

## Focused verification

```bash
cd <feature-worktree>/plugins/core && node --test test.mjs
# if adapters have tests: run them (existing command per package)
cd <feature-worktree>/plugins/opencode && node --test test.mjs
```

No Rust touched → no cargo build/test, no doc gate file needed.

## Commit / PR

- Commit(s) `--no-verify`, message(s) include `Refs #746` (single commit is fine if cohesive; or split by finding only if clearer — but keep reviewable).
- Push: `NEUROSTRATA_SKIP_GATE=1 git push -u origin issue-746-pr-c`
- PR: base official `main`, head `issue-746-pr-c`, from `d3513cc5`. No forks. Owner merges.
- Post-PR: checker-free PASS, CI green, zero unresolved threads, `gate-receipt` at head.

## #666 replay -47% (moot)

No plan item. Evidence: `rg -n "270237|143612|270,237|143,612" <feature-worktree>` → no matches at `d3513cc5`.
