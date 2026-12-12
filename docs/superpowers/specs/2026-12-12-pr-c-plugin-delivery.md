# PR C (#746): plugin agentId, multi-file fallback, settled delivery (#666 V3/V4/V9)

**Status:** design (implementation-ready)  
**Date:** 2026-12-12  
**Task:** `neurostrata-c4fk` (umbrella `neurostrata-x0mo`, namespace `NeuroStrata`)  
**Branch / base:** `issue-746-pr-c` off `d3513cc5` (= official `origin/main`)  
**Worktree:** `<feature-worktree>` (`/var/tmp/ns-746c` local name; no literal maintainer paths in tracked doc content beyond this parenthetical is avoided — use `<feature-worktree>` in commands below)

## Purpose

Fix three verified `plugins/core/index.ts` delivery defects (#666 V3, V4, V9) so file-touch recall is correctly scoped to subagents, older-daemon fallback does not silently drop files, and settled/give-back delivery survives plugin process death by using the daemon's existing `request_id` / `pending` / `settled` / `forget_request` contract.

## Non-goals

- No change to #666 replay-measurement claim (the `-47%` / `270,237`/`143,612` figures are not present in the tree; treated as moot, evidence recorded below).
- No server/daemon/Rust behavior change except what is required by tests? None required; the daemon contract already exists (`src/server.rs` context_plan, `src/context/delivered.rs`).
- No `src/main.rs` CLI changes; no `src/formal_kernel.rs` / Lean changes.
- No new features, no refactors outside the three findings.

## Requirements / acceptance criteria

- R1 (V3): every `prefetchMemoriesForFiles` / `prefetchMemoriesForFile` call that can run in a subagent context passes `agentId` so the daemon scopes recall to that subagent (`callerSession` / event agent id), matching the hook path that already passes it.
- R2 (V4): when an older daemon answers `context_plan` without a `files` array, the plugin falls back by looking up **every** requested file (not only `files[0]`), producing one entry per requested file; no silent drop.
- R3 (V9): a confirmed pending touch is settled via the daemon contract immediately (not only buffered in a process-local map); a failed give-back is attempted directly (no 1s `Promise.race` timer as the only give-back). Process-local maps remain secondary fallback only. A lost reply survives plugin death because the daemon owns the pending/settled/give-back state.
- R4: existing tests updated only where behavior is intentionally corrected (V4 fallback test); no weakened assertions, no stubs, no `#[ignore]`.
- R5: core + all adapter plugin dist bundles / d.ts / maps regenerated and committed with source.
- R6: plugin tests pass (`node --test test.mjs` in `plugins/core`, and adapter tests as applicable per repo convention).

## Current evidence (verified at `d3513cc5`)

- V3 agentId omitted:
  - `plugins/core/index.ts:9365-9373` (after-handler file-touch recall) calls `prefetchMemoriesForFile(..., { recordLedgerDir, resolved, sessionId })` — no `agentId`.
  - `plugins/core/index.ts:9590-9597` (before-handler file-touch recall) calls `prefetchMemoriesForFiles(..., { recordLedgerDir, projectRoot, pending, sessionId: hostSessionId ?? activeSessionId })` — no `agentId`.
  - Hook path already passes agentId: `plugins/core/index.ts:7719-7726` builds `session` including `agent_id` from `opts?.agentId`; `plugins/core/index.ts:9993-9996` spreads `touchSession` which carries `agentId` (`asString(event.agent_id) ?? asString(event.agentId)`, defined ~9896-9899).
- V4 older-daemon fallback drops files:
  - `plugins/core/index.ts:7766-7782` when `!Array.isArray(body.files)` looks up only `files[0]` and sets `body.files = [entry]`.
  - Existing test `plugins/core/test.mjs` "an older daemon still recalls the first file" (around line 1736) asserts only first file recalled for 2-file input — this encodes the buggy behavior and must be updated.
- V9 settled delivery is process-local:
  - `plugins/core/index.ts:7396` `settledPending` Map, `7403` `failedGiveBacks` Map, `7788-7791` `Promise.race([giveBackRequests(...), new Promise(setTimeout 1000).unref()])` (timer is the only give-back bound), `7903-7912` `confirmPrefetchDelivery` only appends to local `settledPending`, `7920-7936` `restorePrefetchDelivery` uses `giveBackRequests`.
  - `src/context/delivered.rs:116-126,477-521` shows daemon owns pending/settled/give-back with 60s settle window and 1h retention; `src/server.rs:3255-3295,3485-3494` applies `forget_request`/`settled` and records `pending`/`request_id`.
- Moot: `rg` for `270237|143612|270,237|143,612` in tree returns no matches (evidence: no replay figures present at HEAD). No code/doc change.

## Concrete design

### V3 — pass `agentId`

Add `agentId` to both missing call sites:

1. **After handler** (`plugins/core/index.ts`, around 9365-9373, inside `tool.execute.after` file-touch block):
   - Compute `agentId` as `asString((event as Record<string, unknown>)?.agent_id) ?? asString((event as Record<string, unknown>)?.agentId) ?? (sessionId ? callerSession(sessionId).agentId : undefined)`.
   - Pass `agentId` in opts: `prefetchMemoriesForFile(config.namespace, fp, { recordLedgerDir: config.projectRoot, resolved, sessionId, ...(agentId ? { agentId } : {}) })`.
2. **Before handler** (`plugins/core/index.ts`, around 9584-9597, inside `tool.execute.before` file-touch block):
   - Compute `sessionId` as already done (`hostSessionId ?? activeSessionId`).
   - Compute `agentId` as `sessionId ? callerSession(sessionId).agentId : undefined` (canonical derivation; same function used elsewhere). Do not read a non-existent in-scope `caller` here (caller is defined later around line 9646).
   - Pass `agentId`: `prefetchMemoriesForFiles(..., { recordLedgerDir: config.projectRoot, projectRoot: config.projectRoot, pending: isMutatingTool(toolName), sessionId, ...(agentId ? { agentId } : {}) })`.

`prefetchMemoriesForFiles` already maps `opts.agentId` into the session payload (lines 7725-7727). No server change.

### V4 — older-daemon fallback iterates all files

Replace the single-file fallback (7767-7782):

- When `!Array.isArray(body.files)`:
  - Build `body.files` by iterating `for (const path of files)` in request order.
  - For each path, attempt `memoriesForFileText(namespace, path, PREFETCH_MAX_CHARS, projectRoot)`; on success parse JSON and set `{ ...asRecord(JSON.parse(text)), path }`; on failure set `{ path }` (existing "shown as a file with nothing found" behavior).
  - Preserve per-file error isolation (one file's lookup failure does not drop others).
  - Keep the comment but update meaning: "older daemon ... each file is looked up as a plain memories_for_file call, as before."
- This changes behavior for multi-file old-daemon calls: previously only first file recalled. Test update required (R4).

### V9 — daemon-owned settled/give-back, no process-local timer as only path

Add helper:

```ts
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

Change `confirmPrefetchDelivery` to async and daemon-first:

- Signature: `export async function confirmPrefetchDelivery(namespace: string, recalls: RecallRef[]): Promise<void>`
- Collect pending requests grouped by session key (same grouping pattern as `restorePrefetchDelivery`).
- For each group call `settleRequests(namespace, session, [...new Set(requests)])` (primary). `settleRequests` queues locally only on failure (secondary fallback).
- Do not rely on the local `settledPending` map as the only delivery mechanism.

Change catch path in `prefetchMemoriesForFiles` (7783-7793):

- Replace `await Promise.race([giveBackRequests(namespace, session, [...retry, requestId]), new Promise((resolve) => setTimeout(resolve, 1000).unref())])` with `await giveBackRequests(namespace, session, [...retry, requestId])`.
- Keep `giveBackRequests`' existing try/catch that appends to `failedGiveBacks` on failure (secondary fallback for next touch). The 1s timer is removed.

Keep `failedGiveBacks` / `settledPending` maps as secondary fallback only; next-touch resend (`retry` / `settled` in request payload, lines 7746-7759/7763-7764) remains.

Update callers:

- `delivered()` in before handler (around 9602-9607) currently calls `confirmPrefetchDelivery` synchronously; make it `async` and `await confirmPrefetchDelivery(...)`, or await at call sites. Since `delivered()` is called in async flow before returning, awaiting is safe.
- Tests calling `confirmPrefetchDelivery` must `await` it.

No daemon/Rust changes. The daemon already accepts `settled` and `forget_request` and owns settle-window/retention.

## Errors / edge cases

- Missing `sessionId` / no `mcpClient`: settle/give-back helpers return early (same as existing giveBackRequests guard).
- Empty request list: no-op.
- Daemon call fails: secondary local queue (bounded by `FAILED_GIVE_BACKS_MAX` / `appendBounded` cap) retains for next touch resend.
- Plugin dies mid-call: daemon has pending record; give-back/settle was attempted directly (no 1s abandonment). If death occurs before attempt, daemon settle window applies (60s) — this is an inherent process-death window; the fix removes the avoidable 1s timer and local-only buffering.
- Duplicate request ids: dedup with `[...new Set(requests)]` as existing code does.
- Older-daemon fallback per-file lookup failure: isolated per file (`{path}` entry), does not abort others.
- `agentId` undefined: omit field (existing conditional spread pattern).

## Security / privacy

No new data flows. `agentId` is already sent by hook path; this makes the other paths consistent. No secrets/logging changes.

## Verification (focused)

- RED/GREEN per finding (see plan).
- Plugin: `cd <feature-worktree>/plugins/core && npm test` (or `node --test test.mjs` per package.json). Run adapter builds/tests per plan.
- Regenerate dist bundles: `cd <feature-worktree>/plugins/core && npx tsc` then for each adapter `cd <feature-worktree>/plugins/<name> && npm run build` (exact commands in plan); confirm `git diff --name-only` includes source + dist + d.ts + maps for all touched plugins.
- No Rust changes expected; if any Rust file is touched accidentally, obey doc gate. Do not touch `src/main.rs`.

## #666 replay -47% (moot)

Evidence at `d3513cc5`: `rg -n "270237|143612|270,237|143,612" <feature-worktree>` returns no matches. The replay-measurement premise is not present in tree; no code or metric change. Record as retired.

## Acceptance checklist

- [ ] V3 agentId passed in after + before handlers; hook path unchanged.
- [ ] V4 fallback iterates all files; old-daemon test updated to expect all files.
- [ ] V9 settle/give-back daemon-first; no 1s timer; confirmPrefetchDelivery async; callers/tests updated.
- [ ] Dist bundles regenerated for core + adapters containing changed code.
- [ ] Plugin tests green.
- [ ] Commits `--no-verify`, each message contains `Refs #746`.
- [ ] PR off `d3513cc5` targets official `main`; no forks; owner merges.
- [ ] checker-free PASS, CI green, zero unresolved threads, gate-receipt at head.
