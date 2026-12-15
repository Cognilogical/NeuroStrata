# PR #752 Full Fix — Reset Race, Lost-Reply Give-Back, Golden Rule Bound

**Date:** 2026-12-12  
**Status:** Proposed (design approved by owner; spec written for review before implementation)  
**Namespace:** `NeuroStrata`  
**Umbrella task:** `neurostrata-jm1x`  
**Child tasks:** `neurostrata-andu` (Ra_F), `neurostrata-2bm7` (Ra_M), `neurostrata-0dlw` (Ra_R)

## Purpose

Close the three remaining PR #752 review gaps so once-per-context delivery for `neurostrata_task_create` / `neurostrata_task_claim` is correct under session reset/compact races, lost MCP replies, and large Golden Rule sets. The fix lands without changing the #743 once-per-context contract for normal callers.

## Non-goals

- No change to `neurostrata_context_plan` / file-touch delivery semantics beyond sharing the existing ledger semantics already used there (no redesign).
- No change to formal verification kernel / Lean decision model.
- No direct push to the owner's branch; no fork writes.
- No refactor of unrelated task/context code.
- No `src/main.rs` CLI surface change.

## Owner-approved landing / process constraints

- PR #752 merged 2026-12-12T15:24:03Z by squash into official `main`; land this as a FOLLOW-ON PR targeting official `main` in `Cognilogical/NeuroStrata`.
- No fork access, no direct push; parent opens the PR, owner merges.
- PR body refs: `Refs #746` / `Refs #743`.
- Work only in `<feature-worktree>` on branch `issue-752-full-fix`, rebased onto official `main` (`d3513cc5` at time of writing). `cfe47bfc` is NOT an ancestor of the squashed `main`; the 6 duplicated PR #752 commits were dropped when the branch was reset.
- Beam write ban honored: IceMan non-Beam spec lane (this doc); implementation by IceMan/Savant lanes per task split.
- Global build/test constraints (implementation): `CARGO_BUILD_JOBS=1 TMPDIR=<tmpdir> CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp <filter> -- --nocapture`, one cargo at a time, no `--all-targets`, no `scripts/check-staged-quality.sh`; commits `--no-verify`, push `NEUROSTRATA_SKIP_GATE=1`; no `#[ignore]`, stubs, skipped tests, or weakened assertions.

## Requirements

1. **Ra_F (reset during reply):** a session epoch change between planning and finalization must not permanently omit context rows that were never delivered; the reply must restore the full context and record nothing for the stale epoch.
2. **Ra_M (lost reply give-back):** task create/claim must support the same `request_id` / `pending` / `settled` / `forget_request` give-back semantics as file_touch; legacy calls with none of these args keep byte-for-byte current behavior.
3. **Ra_R (Golden Rule bound):** task graph context must cap Golden Rule bytes per reply with a whole-rule budget; never truncate a shown rule; never record keys for left-out rules.
4. Every fix ships with discriminating RED/GREEN tests named below.
5. No formal-kernel/Lean decision changes.

## Current evidence (verified at `cfe47bfc`)

### Delivery path (task create/claim)

- `src/task/mod.rs` `leave_out_delivered` (lines ~5298-5342): computes held ids via `plan_once(ledger, Some(scope), &items, usize::MAX)`, prunes held rows from `golden_rules`/`items` lists in `context`, pushes `delivery_key` entries for rows that remain, inserts `already_delivered` + `already_delivered_note` when any held rows exist. Mutates `context` in place; returns keys to record.
- `handle_task_create` (lines ~6387-6405): `reply_scope = delivered.open_reply(&args, &namespace); full_rows = wants_metadata(&args); keys = reply_scope.as_ref().map(|(scope, _)| leave_out_delivered(&mut hits_json, full_rows, delivered, scope));` then trims (`trimmed_graph_context` when not `full_rows`), builds reply JSON, encodes, then `if let Some(((scope, epoch), keys)) = reply_scope.zip(keys) { delivered.record(&scope, Some(epoch), None, false, &keys); }`.
- `handle_task_claim` (lines ~7616-7648): same plan/prune/trim/record shape; records after reply is encoded.
- `DeliveredLedger::open_reply` (`src/context/delivered.rs` lines ~416-435): resolves scope from `session_id`/`stateless`/`agent_id`, requires reported scope, calls `begin_epoch(scope, EpochStart::Resume)`, returns `Option<(SessionScope, u64)>`.
- `DeliveredLedger::record` (`src/context/delivered.rs` lines ~472-520): no-ops when `epoch.is_some_and(|e| e != state.epoch)`; supports `request`/`pending` and give-up bookkeeping.
- `DeliveredLedger::epoch` exists (line ~441) and reads current scope epoch.

### File-touch reference semantics (Ra_M model)

- `file_touch_plan` (`src/server.rs` lines ~3240-3315): parses `pending`/`request_id`/`forget_request`/`settled`/`stateless`; refuses `pending` without `request_id` (`refuse(...)`); computes scope; applies `forget_request` and `settled` before planning; resumes epoch; later records with `request` and `pending`. This is the semantic reference Ra_M must match.

### Golden Rule rendering (Ra_R site)

- `build_task_graph_context` (`src/task/mod.rs` lines ~4849-4935+): collects Golden Rules via `collect_golden_rules`, renders EVERY rule whole (`decorate_content` over full `r.payload.content`), pushes into `golden_json` and prompt lines with no total byte/char budget. Retrieved non-rule hits are capped later (`hits_json.len() >= 5` break), but Golden Rules are not.

### Existing memory/ledger facts

- Memory `8a98c9f7` confirms `plan_once` is pure and callers mark shown keys after full reply assembly; domain strap omission rule is separate (file-touch/snapshot path).
- Memory `33f143ad` records the three gaps (reset race, lost-reply settle, no Golden Rule bound) as the PR #752 follow-up.
- Memory `d104c715` requires Golden Rules to be surfaced in snapshot/task graph context; this fix preserves surfacing but bounds per-reply delivery honestly.

## Design

### Fix A — reset during reply (`Ra_F`, task `neurostrata-andu`)

**Problem:** `leave_out_delivered` prunes rows from context using ledger state at planning time. `record` refuses to record on epoch mismatch. If start/clear/compact lands after planning but before finalization, the current reply omits rows that were never delivered and only a later call restores them.

**Decision (approved):** snapshot the full `auto_retrieved_context` before `leave_out_delivered` at both call sites. At finalization recheck epoch; on mismatch restore full context, remove `already_delivered` / `already_delivered_note`, and do not call `record`.

**Concrete code changes:**

1. `src/task/mod.rs` `handle_task_create` (around lines 6387-6405):

   - Capture `let full_context_snapshot = hits_json.clone();` immediately before the existing `leave_out_delivered(...)` call.
   - Keep existing `leave_out_delivered` mutation + key collection.
   - Compute `let stale_epoch = reply_scope.as_ref().is_some_and(|(scope, epoch)| delivered.epoch(scope) != *epoch);`.
   - If `stale_epoch`: set `hits_json` back to `full_context_snapshot` (the pre-prune full rows). Do not insert/leave `already_delivered` / `already_delivered_note` (the snapshot never had them). Apply the normal shaping for the reply: `trimmed_graph_context(&hits_json)` when `!full_rows`, else use full rows as today.
   - Build/encode reply using that (possibly restored) context.
   - Record only when `!stale_epoch`: `if let (Some(((scope, epoch), keys)), false) = (reply_scope.zip(keys), stale_epoch) { delivered.record(&scope, Some(epoch), request, pending, &keys); }` (request/pending fields come from Fix B; for Fix A alone they remain the existing `None,false`).

2. `src/task/mod.rs` `handle_task_claim` (around lines 7616-7648): apply the identical pattern. Snapshot before `leave_out_delivered`; restore pre-prune full context on stale epoch; skip record on stale epoch; preserve normal full_rows trimming.

3. No lock is held across reply assembly. The existing `DeliveredLedger` epoch check in `record` remains as defense in depth.

**Rejected alternative:** holding the ledger lock across reply assembly (deadlocks lifecycle reports) — rejected.

**Data flow:**

- plan: `open_reply` -> `(scope, epoch)` / `ReplyContext`
- prune: clone full context -> `leave_out_delivered` mutates context, returns keys
- finalize: if `delivered.epoch(scope) != planned_epoch` => restored full context, no record; else => pruned context, record keys.

### Fix B — lost reply give-back (`Ra_M`, task `neurostrata-2bm7`)

**Problem:** both handlers call `delivered.record(&scope, Some(epoch), None, false, &keys)`, so a lost MCP response permanently settles keys. `DeliveredLedger` already implements `forget_request`/`settle`/`record(request,pending)`; file_touch already uses them.

**Decision (approved):** extend `DeliveredLedger::open_reply` and the two task handlers to read optional `request_id`, `pending`, `settled`, `forget_request` args, applying the SAME semantics as file_touch; refuse `pending: true` without a non-blank `request_id`; pass `Some(request_id)` and `pending` into `record`. When none of these args are present, behavior is byte-for-byte today's.

**Concrete code changes:**

1. `src/context/delivered.rs`:

   - Add a small public struct (name: `ReplyContext` or equivalent, concrete) carrying:
     - `pub scope: SessionScope`
     - `pub epoch: u64`
     - `pub request: Option<String>`
     - `pub pending: bool`
   - Change `pub fn open_reply(&self, args: &serde_json::Value, namespace: &str) -> Option<(SessionScope, u64)>` to `pub fn open_reply(&self, args: &serde_json::Value, namespace: &str) -> Result<Option<ReplyContext>, String>`.
   - Inside `open_reply`:
     - Parse `pending` (`args.get("pending").and_then(Value::as_bool) == Some(true)`).
     - Parse `request` as non-empty trimmed `request_id` string (`None` when missing/blank).
     - If `pending && request.is_none()` return `Err("pending requires request_id: a pending touch holds its memories back, and only a request id lets them be settled or given back".to_string())` (same message as file_touch).
     - Resolve `stateless`/session/agent/scope exactly as today; if scope is `None`, return `Ok(None)`.
     - Parse `forget_request` accepting a string or array of strings (same shape as file_touch) and call `self.forget_request(&scope, r)` for each non-empty entry.
     - Parse `settled` as array of strings and call `self.settle(&scope, r)` for each.
     - Require reported scope as today; if not reported return `Ok(None)`.
     - Compute `epoch = self.begin_epoch(&scope, EpochStart::Resume)`.
     - Return `Ok(Some(ReplyContext { scope, epoch, request, pending }))`.
   - Keep existing `record`/`settle`/`forget_request`/`epoch` methods; no semantic change.
   - Signature change breaks 3 existing `open_reply` callers, all tests: `src/context/delivered.rs:612` (closure), `src/task/session_events.rs:1179` (`let opened = fresh.open_reply(...); assert_eq!(opened.is_some(), reported)`), and `src/task/mod.rs:6242`/`:7340` (the two handlers). Adapt each: tests unwrap the `Result` (`.expect("...")`) before the `Option` assertion. No semantic change to what those tests assert.

2. `src/task/mod.rs` `handle_task_create` / `handle_task_claim`:

   - Replace `delivered.open_reply(&args, &namespace)` handling with `match delivered.open_reply(&args, &namespace) { Ok(v) => v, Err(msg) => return serde_json::json!({"error":{"type":"invalid_request","message":msg},"content":[]}).to_string() }`.
   - Use `reply_scope.as_ref().map(|rc| (&rc.scope, rc.epoch))` / direct `rc` fields for planning/restore checks.
   - On finalize record call pass `rc.request.as_deref()` and `rc.pending` (instead of `None, false`).
   - Behavior when no new args are present is identical: `request=None`, `pending=false`, no give-backs/settles, same epoch/resume.

3. `src/server.rs` tool schemas (`neurostrata_task_create` around line ~636-675, `neurostrata_task_claim` around ~676-720):

   - Add optional properties with accurate descriptions:
     - `request_id` (string): "Optional caller-chosen request id for this reply. Pair with `pending: true` to hold delivery keys until `settled`, or send the same id again after a lost reply; use `forget_request` to give keys back after a lost reply. Without it, behavior matches the default once-per-context delivery."
     - `pending` (boolean): "When true, record delivery keys as pending for `request_id` so a lost reply can be given back with `forget_request` or finalized with `settled`. Requires non-blank `request_id`."
     - `settled` (array of string): "Request ids whose pending delivery keys are now confirmed delivered; applied before planning."
     - `forget_request` (string or array of string): "Request id(s) whose recorded delivery keys should be given back (forgotten) before planning, e.g. after a lost MCP response."
   - Update tool descriptions (one sentence each) to mention lost-reply give-back via `request_id`/`pending`/`settled`/`forget_request` with file_touch-equivalent semantics.

4. `docs/features-api/mcp-and-http-api.md` (doc gate co-change because `src/server.rs` is touched): document the four new optional args for `neurostrata_task_create` and `neurostrata_task_claim`, including refusal when `pending` is true without `request_id`, and that omitting them preserves existing behavior.

**Error/edge cases:**

- `pending: true` with missing/blank `request_id` => refusal error, no ledger mutation, no record.
- `forget_request` / `settled` unknown ids are harmless (existing ledger methods already tolerate missing entries).
- `stateless: true` keeps existing behavior (no scope, no record) even if request args are present; request bookkeeping only applies when a scope is active (same as file_touch, where scope gates ledger work).
- Duplicate/replayed `request_id` follows existing `record` replay semantics (old record taken back before re-recording).

### Fix C — Golden Rule bound (`Ra_R`, task `neurostrata-0dlw`)

**Problem:** `build_task_graph_context` renders every collected Golden Rule whole with no total bound.

**Decision (approved):** add a per-reply whole-rule byte budget of 6,500 characters (same default as file_touch `max_bytes` / `FILE_TOUCH_MAX_CHARS`). Include rules in rank order while the NEXT whole rule would still fit; leave the rest out, and DO NOT record keys for the left-out rules so a later call still delivers them. NEVER truncate a rule that is shown. A single rule larger than the budget is still shown whole (fail-open for one oversized rule) — pin this choice explicitly.

**Concrete code changes:**

1. `src/task/mod.rs`:

   - Add `const TASK_GOLDEN_RULE_MAX_BYTES: usize = 6500;` near `build_task_graph_context` (or reuse a clearly named shared constant; decision: define a local const named `TASK_GOLDEN_RULE_MAX_BYTES` with value 6500 and a comment pointing at file_touch's same default, avoiding cross-module coupling).
   - In `build_task_graph_context` (lines ~4849-4870), while iterating `golden_rules` in rank order:
     - Compute the rendered rule text that would be shown: `presented = decorate_content(&r.payload.content, &r.payload.metadata)` (existing).
     - Compute candidate byte size contribution as `presented.len()` (UTF-8 bytes) plus a small fixed per-entry JSON/line overhead is NOT needed if we budget on presented text bytes; **decision:** budget on the sum of `presented.as_bytes().len()` for rules included in `golden_json` / prompt. This is concrete and matches "whole-rule byte budget".
     - If a rule would exceed remaining budget: skip adding it to `golden_json`, skip adding to prompt lines, do NOT add it to `seen_ids`? **Decision:** do not add skipped rules to `golden_json` / prompt / delivered keys. Do add its id to a local `deferred_golden_ids` debug list only if needed for tests (not required). Do not mark it as seen in a way that prevents later delivery; only rules actually emitted are "seen"/delivered.
     - Fail-open: if no rule has been included yet (`golden_json.is_empty()`) and this rule exceeds budget, include it whole anyway (single oversized rule case), then continue to next rules which will not fit.
     - Otherwise include as today.
   - The budget applies to Golden Rule content rendered for the reply (`golden_json`). It does not truncate any rule. Amended by #760: it does not apply to the subagent prompt, which carries every rule, including skipped ones.

2. Delivery key interaction (Fix A/B path): `leave_out_delivered` computes keys from `golden_rules` / `items` present in context. Because left-out rules are not inserted into `golden_json`, they will not be present in the context and therefore will not be recorded as delivered — satisfying "DO NOT record keys for the left-out rules so a later call still delivers them". This requires no change in `leave_out_delivered`.

3. `src/server.rs` tool descriptions for `neurostrata_task_create` / `neurostrata_task_claim`: add one sentence noting Golden Rules are delivered whole in rank order up to a 6,500-byte per-reply budget; rules that do not fit are omitted and may appear on a later call.

4. `docs/features-api/mcp-and-http-api.md`: document the Golden Rule per-reply whole-rule byte budget (6,500 bytes of rendered rule text), rank-order selection, no truncation of shown rules, fail-open for a single oversized rule, and that omitted rules are not recorded as delivered.

**Edge cases:**

- Zero Golden Rules: unchanged.
- All rules fit: unchanged.
- First rule oversized (> 6500 bytes): include it whole (fail-open), include no subsequent rules that would exceed budget.
- Exactly fits boundary: "include rules in rank order while the NEXT whole rule would still fit" => include when cumulative + rule_bytes <= 6500; exclude when > 6500 (except fail-open first rule).
- Budget counts rendered `presented` bytes (post-decoration/provenance text), not raw JSON wrapper overhead.

## Files/components to touch (exact)

| File                                    | Change                                                                                                                                                                                                                                   |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `src/context/delivered.rs`              | Extend `open_reply` to parse/validate request args, apply give-backs/settles, return `Result<Option<ReplyContext>, String>`; add `ReplyContext` struct; add/adjust tests.                                                                |
| `src/task/mod.rs`                       | Fix A snapshot/restore in `handle_task_create` and `handle_task_claim`; Fix B request-aware open_reply handling and record args in both handlers; Fix C Golden Rule byte budget in `build_task_graph_context`; add discriminating tests. |
| `src/task/session_events.rs`            | Adapt the `open_reply` test caller at line ~1179 to the new `Result<Option<ReplyContext>, String>` signature (unwrap before `.is_some()`); assertion unchanged.                                                                          |
| `src/server.rs`                         | Update `neurostrata_task_create` and `neurostrata_task_claim` input schema properties/descriptions for `request_id`, `pending`, `settled`, `forget_request`, and Golden Rule budget note.                                                |
| `docs/features-api/mcp-and-http-api.md` | Doc-gate co-change: document new request args and Golden Rule budget semantics for task create/claim.                                                                                                                                    |

**Not touched:** `src/main.rs` (avoids `docs/features-api/cli-reference.md` co-change), `src/daemon.rs`, formal kernel/Lean files.

**Doc gate:** any `src/server.rs` / `src/daemon.rs` touch requires `docs/features-api/mcp-and-http-api.md` in the same commit. This spec requires that co-change. `src/main.rs` would require `docs/features-api/cli-reference.md`; do not touch it.

## Interfaces / signatures (concrete)

```rust
// src/context/delivered.rs
pub struct ReplyContext {
    pub scope: SessionScope,
    pub epoch: u64,
    pub request: Option<String>,
    pub pending: bool,
}

pub fn open_reply(
    &self,
    args: &serde_json::Value,
    namespace: &str,
) -> Result<Option<ReplyContext>, String>
```

Task handler usage (both handlers):

```rust
let reply_scope = match delivered.open_reply(&args, &namespace) {
    Ok(v) => v,
    Err(msg) => return serde_json::json!({"error":{"type":"invalid_request","message":msg},"content":[]}).to_string(),
};
```

(If the handler already uses a local refusal helper for invalid args, implementer uses that same helper; the refusal must carry the message and prevent recording. Test pins message substring `pending requires request_id` and absence of side effects.)

Golden rule budget:

```rust
const TASK_GOLDEN_RULE_MAX_BYTES: usize = 6500;
```

## Errors and edge cases

- **Pending without request id:** refused before planning/record; no keys recorded; no give-backs/settles applied from that invalid call.
- **Stale epoch at finalization:** full pre-prune context restored; no `already_delivered` / `already_delivered_note`; no record. A later call in the new epoch can deliver/record normally.
- **Lost reply with pending request:** keys invisible to later replies until `settled`; `forget_request` restores them.
- **Legacy callers (no new args):** identical behavior to current #743 path.
- **Oversized single Golden Rule:** shown whole (fail-open); subsequent rules omitted if budget exceeded.
- **Left-out Golden Rules:** not recorded, so future calls can deliver them.
- **Stateless/subagent/unreported scope:** `open_reply` returns `Ok(None)` as today; no request bookkeeping/record.

## Security / privacy

- No new data exposure surface; request ids are opaque caller-supplied strings handled in-memory by the ledger (same as file_touch). Do not log request ids at info level beyond existing debug patterns.
- No secret material added to context.
- No relaxation of namespace/session scoping; give-back/settle operate only within the resolved `SessionScope`.
- Refusal path prevents silent pending-record leak.

## Formal verification reflex

No `formal_kernel` / Lean decision changes. The change is delivery-ledger control flow and reply shaping (Rust runtime only): epoch comparison, request give-back bookkeeping, and a deterministic byte budget. No proof obligations added or removed.

## Acceptance criteria / focused verification

### Ra_F (`neurostrata-andu`)

- Discriminating test: `#[cfg(test)]` hook/fixture fires `ledger.begin_epoch(scope, EpochStart::Compact)` (or equivalent epoch bump) between planning and finalization for task create/claim path; assert omitted rows are back in `auto_retrieved_context`, no `already_delivered`, no `already_delivered_note`, and no keys recorded for that stale epoch.
- Discriminating test: normal reply (no epoch change) still omits previously delivered keys and records as before.
- Existing once-per-context task create/claim tests remain green.

### Ra_M (`neurostrata-2bm7`)

- Test: pending reply's keys are invisible to a second reply until `settled`.
- Test: `forget_request` after a lost reply makes the next reply resend the same memories.
- Test: `pending` without `request_id` is refused (message contains `pending requires request_id`), no record/give-back side effects.
- Test: legacy args (no request fields) still omit/record once, byte-for-byte equivalent behavior.
- Schema/docs updated for both task tools.

### Ra_R (`neurostrata-0dlw`)

- Test: seed >6,500 bytes worth of large Golden Rules; assert reply Golden Rule text bytes <= 6,500 (except fail-open case), each shown rule byte-complete (equals full decorated content), remainder appears on a later call, and left-out rules were not recorded.
- Test: a single rule larger than 6,500 bytes is still shown whole (fail-open) — pinned choice.
- Normal small-rule cases unchanged.

### Commands (focused)

- `CARGO_BUILD_JOBS=1 TMPDIR=<tmpdir> CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp delivered -- --nocapture`
- `CARGO_BUILD_JOBS=1 TMPDIR=<tmpdir> CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp task_create -- --nocapture`
- `CARGO_BUILD_JOBS=1 TMPDIR=<tmpdir> CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp task_claim -- --nocapture`
- `CARGO_BUILD_JOBS=1 TMPDIR=<tmpdir> CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp golden -- --nocapture`
  (one cargo at a time; exact filters selected by implementation to cover new tests.)

## Exit criteria

- IceMan/Savant implementation complete for `neurostrata-andu`, `neurostrata-2bm7`, `neurostrata-0dlw`.
- Discriminating RED/GREEN tests landed for all three fixes.
- Checker-free PASS on the stacked PR.
- CI green.
- Zero unresolved threads.
- Gate-receipt at head.
- Owner merges follow-on PR targeting official `main` in `Cognilogical/NeuroStrata` (PR #752 already merged).
