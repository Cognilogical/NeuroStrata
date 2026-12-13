# PR A (#746) — Auth/session + contract fixes

## Metadata
- Date: 2026-12-12
- Task: `neurostrata-pibu` (issue `#746`, PR A)
- Base: `origin/main` `b91b7923` (branch `issue-746-pr-a-small` in `<feature-worktree>`)
- Scope: exactly the 4 post-merge P1 findings listed below. No other behavior changes.
- Status: design/spec only (no implementation in this session).

## Purpose
Close four small but real contract/auth leaks on the task-claim surface: holder session-id disclosure, env-lock poison cascade, test-helper holder-gate masking, and a false "whole ruling" contract. The fixes are mechanical, test-pinned, and keep the existing claim model.

## Non-goals
- No change to claim storage format, claim row schema, or `Holder.session_id` persistence.
- No change to takeover input contract (`holder_session_id` remains the out-of-band owner-supplied arg; refusal text still does not disclose it).
- No change to kernel decision predicates (`formal_kernel::{may_change_status,evaluate_claim_decision,...}`) or their Lean/parity surface.
- No change to task lifecycle semantics, staleness windows, receipt format, or SynapticMesh behavior.
- No new dependencies, no feature flags, no "phase 2" follow-up.

## Requirements / acceptance
1. `task_get` / claim views no longer disclose raw holder session ids (holder, ended.by, history holders/by). Lease state, assignee, agent_id, timestamps, ended reason/at/note, history presence/order, and `corrupt_downgraded` remain visible.
2. `holder_session_id` takeover input path and stored claim `session_id` remain intact.
3. Env-lock poisoning in rebac/server tests cannot cascade into later lock users in the same process.
4. `update_with`/`complete_with` test helpers no longer mask sessionless-bypass regressions: missing session id means no session; explicit `null` still means no session; tests that need holder authority pass it explicitly.
5. `related_rulings` contract/docs/schema state the 2048-byte bound and truncation flags; no "whole" claim remains for truncated fields.
6. Every fix has a discriminating test that fails on base, no `#[ignore]`, no weakened assertions.
7. Doc co-change rule satisfied in the same commit as code: `src/server.rs` / `docs/features-api/mcp-and-http-api.md` (and `src/main.rs`/CLI ref only if touched — not touched).

## Current evidence (verified on base)

### F1 — #649 P1-A holder session_id disclosure (`task_get` / claim views)
- `src/task/claim.rs:18-23` `Holder` derives `Serialize, Deserialize` and carries `pub session_id: String` and optional `agent_id`.
- `src/task/claim.rs:726-767` `view_of` returns `claim_view(&c, st)`; for unheld rows returns `holder: null`.
- `src/task/claim.rs:789-801` `claim_view` serializes raw holder: `"holder": c.holder,` plus `ended: c.ended`, `history: c.history` (both contain `Holder` values with `session_id`).
- `src/task/mod.rs:8187-8191` `handle_task_get` builds reply with `"claim": lease` from `claim::view_of(...)`.
- `src/task/mod.rs:1330-1378` `task_summary` emits `"session_id": holder.session_id,` (compat copy) — same raw session id leak surface in GET/claim/list task summaries.
- `src/task/mod.rs:7395,7522,8187,31901` all view consumers route through `claim::view_of` (claim responses + task_get + tests); no plugin reads `holder.session_id` from responses (`rg` over `plugins/` found only input-side `session_id` args in tests/types).
- `src/server.rs:681-682` tool description advertises `holder (assignee, session_id)` and says `related_rulings ... each whole...` (F4 also here).
- `docs/features-api/mcp-and-http-api.md:59-61,76` documents claim object with holder `session_id` and example includes `"session_id":"ses_a"`.
- Refusal text already redacts: `src/task/claim.rs:651` says "not disclosed here" and does not include session id.

### F2 — #723 J-P1-5 env-lock poison inconsistency
- `src/rebac.rs:528,543` `ENV_LOCK.lock().unwrap()` (panic on poison).
- `src/server.rs:15548,15576` `crate::rebac::ENV_LOCK.lock().unwrap()` (panic on poison).
- `src/task/mod.rs:20646` uses `ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())`; many other tests in the same codebase use recover policy.
- `src/rebac.rs:358` defines `pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());` shared by rebac/server tests.

### F3 — #723 J-P1-4 test helper masks holder gate
- `src/task/mod.rs:20389-20415` `update_with`: when `session_id` is explicit JSON null it removes it (means "no session"); when missing it loads the task and injects the stored holder `session_id` (lines 20399-20413).
- `src/task/mod.rs:20417-20448` `complete_with`: same default-to-holder behavior (lines 20432-20446).
- `src/task/mod.rs:21005` comment already states "explicit null => \"no session\" (update_with/complete_with strip it)" — confirms the intended explicit-null contract.
- Call-site baseline (`rg -n 'update_with\\(|complete_with\\(' src/task/mod.rs`): 38 matching lines on base = 2 fn defs + 1 comment + 2 test-name lines (`23143`, `24765`) + 1 `complete_with_lesson` def + 32 call/use sites. Mechanical session-id additions are required only for calls that currently rely on the missing-session default; calls that already pass `session_id`/explicit null remain unchanged.

### F4 — #724 P1-1 related_rulings "each whole" contract false
- `src/task/mod.rs:2160-2183` truncates `title`/`note` to 2048 bytes on a char boundary, sets `title_truncated` / `note_truncated` true when truncated.
- `src/server.rs:660` tool description (task_update) states "names up to three..." but not "whole"; `src/server.rs:682` task_get description says "task_decisions ... whole, and related_rulings ... each whole with task_id, title, task_status ... and at".
- `docs/features-api/mcp-and-http-api.md:59` says "task_decisions ... each as ... with the whole content ... and `related_rulings` ... each whole with `task_id`, `title`, `task_status` and `at`".

## Concrete design

### F1 — redact holder session_id from claim/task views (keep storage + takeover)
**Decision:** redact session id at view/summary rendering only; do not touch stored claim structs/serde/storage, do not touch `Holder::of_caller`, `read_claim`, `write_claim`, `write_legacy_holder`, lock/holder comparison logic, or kernel checks.

Code changes:
1. `src/task/claim.rs` (new helpers, near `claim_view`): add
   - `fn redacted_holder_view(h: &Holder) -> Value { json!({ "agent_id": h.agent_id }) }`
   - `fn redacted_ended_view(e: &Ended) -> Value` returning `{reason, at, by: e.by.as_ref().map(redacted_holder_view), note}` (omit absent optionals exactly as serde would for `note`/`by`? keep explicit `by: null`/absence consistent with existing serialized shape by emitting fields present today: `reason`, `at`, and `by`/`note` only when `Some`).
   - `fn redacted_past_claim_view(p: &PastClaim) -> Value` returning `{holder: redacted_holder_view(&p.holder), claimed_at, ended: redacted_ended_view(&p.ended)}`.
2. `src/task/claim.rs:789-801` `claim_view`: replace `"holder": c.holder` with `"holder": redacted_holder_view(&c.holder)`; replace `"ended": c.ended` with `"ended": c.ended.as_ref().map(redacted_ended_view)` (or null); replace `"history": c.history` with redacted history array. Keep `live/claimed_at/seen_at/corrupt_downgraded` unchanged.
3. `src/task/claim.rs:726-741` `view_of` unheld branch stays `holder: null` (no session id to leak). No shape change.
4. `src/task/mod.rs:1330-1358` `task_summary`: change `"session_id": holder.session_id,` to `"session_id": Value::Null,` (redacted compat field; key retained for shape stability, value never discloses). Internal holder logic continues using `claim::legacy_view_of` / `claim::read_claim`, not summary.
5. `src/server.rs:682` task_get description: replace `holder (assignee, session_id)` with `holder (assignee, agent_id; session id not disclosed)`. Also update F4 text in same string (see F4).
6. `docs/features-api/mcp-and-http-api.md:59-61` update prose to: holder object carries `agent_id` for a subagent and does not disclose `session_id`; example becomes `"holder": { "agent_id": null }`.
7. Keep docs lines about `holder_session_id` takeover input (line 76) unchanged.

Exact JSON shape after fix (held, active):
```json
"claim": {
  "holder": { "agent_id": null },
  "assignee": "agent-name",
  "live": true,
  "claimed_at": "2026-12-07T09:00:00Z",
  "seen_at": "2026-12-07T09:20:00Z",
  "ended": null,
  "history": [],
  "corrupt_downgraded": false
}
```
History entry shape after fix:
```json
{ "holder": { "agent_id": null }, "claimed_at": "...", "ended": { "reason": "taken_over", "at": "...", "by": { "agent_id": "sub" }, "note": "..." } }
```
Top-level task summary keeps `"session_id": null` (redacted compat key). No `session_id` key appears inside any `claim.holder` / `claim.history[].holder` / `claim.ended.by` / `claim.history[].ended.by` object.

Affected consumers / call sites:
- `src/task/claim.rs` `claim_view`, `view_of` (definition + tests).
- `src/task/mod.rs` `task_summary`, and all reply builders using `view_of` (`7395`, `7522`, `8187`, tests around `31901`).
- `src/server.rs` tool schema/description string (682).
- `docs/features-api/mcp-and-http-api.md` (lines ~59-63 example/prose).
- Plugins: no code change required (no response-side `holder.session_id` reads found); plugin tests that construct inputs with `session_id` remain valid (input arg, not response field).

### F2 — env-lock poison recovery policy
**Decision:** recover from poison for the shared test env lock (`ENV_LOCK`). This matches existing usage in `src/task/mod.rs` and prevents an unrelated panic from cascading across tests sharing the process lock. Do not touch unrelated `Mutex` fields guarding mock counters.

Code changes:
- `src/rebac.rs:528` change `let _lock = ENV_LOCK.lock().unwrap();` to `let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());`
- `src/rebac.rs:543` same.
- `src/server.rs:15548` change `let _lock = crate::rebac::ENV_LOCK.lock().unwrap();` to `let _lock = crate::rebac::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());`
- `src/server.rs:15576` same.

No product behavior change (tests only).

### F3 — test helper must not mask sessionless holder bypass
**Decision:** missing `session_id` in `update_with`/`complete_with` means no session (do not auto-load holder). Explicit JSON `null` continues to mean no session (remove key). Tests that need holder authority must pass `session_id` explicitly.

Code changes:
- `src/task/mod.rs:20389-20415` `update_with`: keep the explicit-null branch (`is_some_and(Value::is_null)` => remove). Delete the `else if args.get("session_id").is_none() { ... load holder ... }` block (lines 20399-20413). Result: missing => absent => no session.
- `src/task/mod.rs:20417-20448` `complete_with`: same deletion (lines 20432-20446).
- Update comment on both helpers to: "explicit null or missing session_id => no session (sessionless-bypass tests rely on this); callers that need holder authority pass session_id explicitly."
- Mechanically update affected test call sites that currently depend on implicit holder default by adding `"session_id": "<holder session>"` (or equivalent existing session var/id used in that test). No product code changes.

Call-site expectation:
- `update_with` def + call sites: 1 def (`20389`) + 18 call sites currently in tests (`20491,20507,20774,20795,20812,20834,20850,20858,20918,20934,20984,20993,21012,21056,...` per rg baseline) — adjust only those missing session_id and expecting holder-authorized success.
- `complete_with` def + call sites: 1 def (`20417`) + 10 call sites (`20884,20896,20927,20955,20972,21030,21067,25145,25191,25218`).
- `complete_with_lesson` helper (line 25318) and its 4 calls (`21223,21241,25254,25415,25458`) route through real completion path; confirm whether they pass session_id; adjust if needed.
- Verify final count with `rg -n 'update_with\\(|complete_with\\(' src/task/mod.rs` (38 lines baseline) and ensure no test relies on implicit default.

### F4 — related_rulings contract states 2048-byte bound + truncation flags
**Decision:** correct contract text (schema description + docs) to match existing behavior; keep truncation flags and 2048 bound unchanged.

Code changes:
- `src/server.rs:682` task_get description: replace `and related_rulings: notes the ruling detector flags ... each whole with task_id, title, task_status (a done task's ruling is kept and marked done) and at.` with text stating: each entry carries `task_id`, `title`, `task_status`, `at`, `note`; `title` and `note` are bounded to 2048 bytes (UTF-8 char boundary) and when truncated the entry includes `title_truncated: true` / `note_truncated: true`.
- `docs/features-api/mcp-and-http-api.md:59` same correction (replace "each whole with task_id, title, task_status and at" with bounded/flags contract).

No runtime behavior change; flags already emitted by `src/task/mod.rs:2177-2183`.

## Security / privacy
- F1 reduces credential/session identifier exposure in read responses (defense in depth; refusal path already redacted).
- No new secrets stored. No raw session id logged.
- Takeover remains owner-authorized and out-of-band; no disclosure added.

## Errors / edge cases
- Claim with no holder: `claim.holder` remains `null` (unchanged).
- Ended/history entries with absent `by` or `note` keep absent/null shape as before; only holder identity is redacted.
- Corrupt downgraded claim still reports `corrupt_downgraded: true`.
- Missing session_id in helper now means unauthenticated caller in tests — tests expecting refusal must assert error, tests expecting success must pass holder session.
- Poisoned ENV_LOCK is recovered by first subsequent lock user; test leaves lock usable.

## Formal verification reflex
- No change touches `src/formal_kernel/**` decision/predicate code, Lean theorem files, or Lean/parity bridge mappings. `claim_view`/summary rendering, test helpers, env-lock test policy, and docs/schema text are outside the formal kernel.
- Statement: **no Lean/parity update required**.

## Out of scope / not touched
- `src/main.rs` not touched (no CLI reference change needed).
- `src/daemon.rs` not touched.
- No new MCP tool names/params except description text correction.
- No plugin behavior changes.
