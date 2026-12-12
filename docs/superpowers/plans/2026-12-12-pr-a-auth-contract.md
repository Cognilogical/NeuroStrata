# PR A (#746) — Auth/session + contract implementation plan

> **For implementer:** follow this plan task-by-task. No unrelated refactors. No implementation outside these 4 findings.

**Goal:** Redact holder session-id leak from task_get/claim views, make env-lock poison recovery consistent, make test helpers stop masking sessionless holder bypass, and align related_rulings contract text with the existing 2048-byte truncation+flags behavior.

**Architecture:** Rendering-only redaction in `claim_view`/`task_summary` (storage unchanged); test-only policy/helper fixes; doc/schema string correction. No kernel/Lean changes.

**Tech Stack:** Rust (`cargo test --bin neurostrata-mcp`), serde_json, existing task claim model.

## Global constraints
- Work only in `<feature-worktree>` on branch `issue-746-pr-a-small` (base `origin/main` b91b7923).
- One cargo at a time. No `--all-targets`. No `scripts/check-staged-quality.sh`.
- Exact test command template:
  `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp <filter> -- --nocapture`
- Commits: `--no-verify`. Push: `NEUROSTRATA_SKIP_GATE=1 git push ...` (or equivalent remote refspec for the branch).
- Doc co-change same commit as code: `src/server.rs` touches => include `docs/features-api/mcp-and-http-api.md`.
- Formal verification reflex: no `src/formal_kernel/**` / Lean / parity row change => no Lean/parity update.

## Task 1 — F1 #649 P1-A: redact holder session_id from GET/claim views

**Files:**
- Modify: `src/task/claim.rs` (`claim_view` 789-801, `view_of` 726-767, add redaction helpers; tests near 1777+)
- Modify: `src/task/mod.rs` (`task_summary` 1330-1358; affected tests if any assert session_id)
- Modify: `src/server.rs` (`task_get` description 682)
- Modify: `docs/features-api/mcp-and-http-api.md` (lines ~59-63)

**Step 1 (RED): add failing tests**
- In `src/task/claim.rs` tests, add `claim_view_redacts_holder_session_id_but_keeps_lease_fields`:
  - Build a live claim via existing `claim(10)` helper; set `holder.agent_id = Some("sub-1")`; add history entry with `by` holder containing session_id.
  - Call `claim_view(&c, KernelClaimState::Live)`.
  - Assert `v["holder"]["agent_id"] == "sub-1"`.
  - Assert `v["holder"].get("session_id").is_none()` (or null absent) — **fails on base** because base serializes session_id.
  - Assert `v["live"]==true`, `claimed_at/seen_at/ended/history` present; history entry holder has no `session_id`; ended.by has no `session_id`.
  - Assert `v["corrupt_downgraded"] == false`.
- In `src/task/mod.rs` tests, add `task_get_redacts_holder_session_id_from_claim_and_summary`:
  - Create+claim task, then `handle_task_get` JSON.
  - Assert `reply["claim"]["holder"].get("session_id").is_none()` and `reply["claim"]["holder"]["agent_id"]` is null/expected.
  - Assert `reply["task"]["session_id"].is_null()` (redacted compat key) and no `session_id` inside claim holder/history.
  - Assert lease fields still present (`live`, `claimed_at`, `seen_at`, `assignee`, `branch`, `worktree`, `history_count`).

Run (expect FAIL on base):
`CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp claim_view_redacts_holder_session_id_but_keeps_lease_fields -- --nocapture`
`CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp task_get_redacts_holder_session_id_from_claim_and_summary -- --nocapture`

**Step 2 (GREEN): minimal implementation**
- `src/task/claim.rs`: add helpers:
  - `fn redacted_holder_view(h: &Holder) -> Value { json!({ "agent_id": h.agent_id }) }`
  - `fn redacted_ended_view(e: &Ended) -> Value` preserving `reason`,`at`,`note` (when Some) and `by` as `redacted_holder_view` when Some.
  - `fn redacted_history_view(history: &[PastClaim]) -> Vec<Value>` mapping each entry with redacted holder/ended.
- `claim_view`: emit redacted holder/ended/history; keep other fields identical.
- `view_of` unheld branch unchanged.
- `src/task/mod.rs` `task_summary`: set `"session_id": Value::Null,` (keep key, redact value). Do not touch `legacy_view_of`/storage paths.
- `src/server.rs:682`: change `holder (assignee, session_id)` -> `holder (assignee, agent_id; session id not disclosed)`. (Also apply F4 text change in this same string during Task 4 commit or this commit; prefer same final commit touching server.rs includes full F4 text — see Task 4.)
- `docs/features-api/mcp-and-http-api.md`: update holder prose/example to show `"holder": { "agent_id": null }` and state session id not disclosed; keep `holder_session_id` takeover input docs unchanged.

**Step 3 (GREEN verify):**
Run the two new tests (same commands) — PASS.

**Step 4 (commit):**
`git add src/task/claim.rs src/task/mod.rs src/server.rs docs/features-api/mcp-and-http-api.md`
`git commit --no-verify -m "fix(task): redact holder session id from claim views"`

## Task 2 — F2 #723 J-P1-5: env-lock poison recovery consistency

**Files:**
- Modify: `src/rebac.rs:528,543`
- Modify: `src/server.rs:15548,15576`
- Test: `src/server.rs` tests or `src/rebac.rs` tests (module already has ENV_LOCK tests)

**Step 1 (RED): add failing test**
- Add `env_lock_poison_does_not_cascade_to_resolve_request_principal` (server tests) or equivalent in rebac tests:
  - Acquire `crate::rebac::ENV_LOCK` poison state deterministically: `let _ = std::panic::catch_unwind(|| { let _g = crate::rebac::ENV_LOCK.lock().unwrap(); panic!("poison"); });`
  - Then call `resolve_request_principal(None)` / `current_authenticated_principal()` path that previously used `unwrap()` on ENV_LOCK (or directly exercise the affected code path). With recover policy this must not panic.
  - Assert function returns a value (e.g. "anonymous" under empty guards) and that a subsequent `ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())` succeeds (lock usable).
  - Note: test must leave lock recovered (unwrap_or_else) so it does not poison later tests.
  - This test fails on base because the affected lock sites panic on poison.

Run (expect FAIL on base before code change / or demonstrates cascade): 
`CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp env_lock_poison_does_not_cascade_to_resolve_request_principal -- --nocapture`

**Step 2 (GREEN): minimal implementation**
- `src/rebac.rs:528,543`: `unwrap()` -> `unwrap_or_else(|e| e.into_inner())`.
- `src/server.rs:15548,15576`: same.

**Step 3 (GREEN verify):**
Run the new test — PASS.

**Step 4 (commit):**
`git add src/rebac.rs src/server.rs`
`git commit --no-verify -m "test: recover poisoned env lock in rebac/server tests"`

(If combined with Task 1 in a single PR commit series, keep commits small and logical; server.rs doc change stays co-changed with its code touch.)

## Task 3 — F3 #723 J-P1-4: test helper does not mask sessionless holder bypass

**Files:**
- Modify: `src/task/mod.rs` (`update_with` 20389-20415, `complete_with` 20417-20448)
- Modify: affected test call sites in `src/task/mod.rs` that relied on implicit holder default

**Step 1 (RED): add failing test**
- Add `missing_session_id_does_not_default_to_holder_for_update_or_complete`:
  - Create task, claim as `ses_a`.
  - Call `update_with(&store, &id, json!({ "note": "x" }))` with **no session_id** (helper default now means no session). Assert it is refused with "is held by" / holder-gate error (because missing means no session, and a live other-held claim refuses sessionless mutation that bypasses gate per F2 policy) OR, if product semantics treat missing as no-session-but-allowed-only-where-allowed, assert the specific expected refusal for a live claimed task.
  - Call `complete_with(&store, &id, json!({}))` missing session_id; assert refused.
  - Then call with explicit holder session `json!({ "session_id": "ses_a" ... })` / appropriate args; assert success.
  - This fails on base because missing session_id is silently replaced with holder session.

Run (expect FAIL on base):
`CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp missing_session_id_does_not_default_to_holder_for_update_or_complete -- --nocapture`

**Step 2 (GREEN): minimal implementation**
- In `update_with` remove auto-holder-default block (20399-20413). Keep explicit-null removal. Comment: missing or explicit null => no session.
- In `complete_with` remove auto-holder-default block (20432-20446). Keep explicit-null removal.
- Mechanically update only call sites that depended on implicit default: add `"session_id": "<holder>"` where the test expects holder-authorized success. Keep explicit-null call sites unchanged.
- Baseline references: 38 rg lines (`update_with|complete_with`); verify after edits no unintended behavior change by running targeted task tests.

**Step 3 (GREEN verify):**
Run new test — PASS.
Run the touched/neighboring task claim/update/complete tests (one cargo invocation per filter/group as needed, one at a time):
`CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp task_claim -- --nocapture`
`CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp task_update -- --nocapture`
`CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp task_complete -- --nocapture`

**Step 4 (commit):**
`git add src/task/mod.rs`
`git commit --no-verify -m "test: stop task helpers from defaulting to holder session"`

## Task 4 — F4 #724 P1-1: related_rulings contract states 2048-byte bound + flags

**Files:**
- Modify: `src/server.rs:682` (task_get description)
- Modify: `docs/features-api/mcp-and-http-api.md:59`
- Test: `src/server.rs` or `src/task/mod.rs` (where server description is testable) / doc+behavior assertion in task tests

**Step 1 (RED): add failing test**
- Add `related_rulings_contract_names_truncation_bound_and_flags`:
  - In code: obtain the task_get tool description string from server tool list / schema constant used in tests (or assert on `include_str!`/source string via a small unit test in server tests) and assert it does **not** contain `"each whole with task_id, title, task_status"` and **does** contain `2048` and `title_truncated` and `note_truncated`.
  - Behavior pin: construct a related ruling note/title longer than 2048 bytes through the existing related_rulings path and assert the returned entry carries `title_truncated: true` or `note_truncated: true` and the field length is bounded (<= 2048 bytes). Use existing related_rulings tests/helpers as pattern.
  - Base fails because description claims "each whole".

Run (expect FAIL on base):
`CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<disk-backed-dir> cargo test --bin neurostrata-mcp related_rulings_contract_names_truncation_bound_and_flags -- --nocapture`

**Step 2 (GREEN): minimal implementation**
- `src/server.rs:682`: replace "each whole with task_id, title, task_status (a done task's ruling is kept and marked done) and at" with: "each with task_id, title, task_status, at, note; title/note are bounded to 2048 bytes (UTF-8 char boundary) and when truncated include title_truncated/note_truncated true (a done task's ruling is kept and marked done)".
- `docs/features-api/mcp-and-http-api.md:59`: same contract correction (remove "whole", add 2048-byte bound + flags).

**Step 3 (GREEN verify):**
Run the new test — PASS.

**Step 4 (commit):**
`git add src/server.rs docs/features-api/mcp-and-http-api.md`
`git commit --no-verify -m "docs(task): align related_rulings contract with truncation flags"`

## Final verification (before handoff/push)
- Run the four new discriminating tests (one cargo at a time).
- Run targeted regressions for touched areas: `claim_view`, task_get/claim/update/complete tests touched by F1/F3 (one cargo at a time).
- Confirm no `scripts/check-staged-quality.sh`, no `--all-targets`.
- `git status` clean except intended commits.
- Push with: `NEUROSTRATA_SKIP_GATE=1 git push -u origin issue-746-pr-a-small` (or repo's expected refspec) after rebase if needed.

## Exit criteria
- IceMan/Savant implementation follows this spec/plan.
- Four discriminating tests fail on base / pass after fix.
- No raw holder session id in claim/task_get view objects or task summary.
- Stored claim session_id and takeover `holder_session_id` flow unchanged.
- Env lock poison no longer cascades in touched tests.
- Helpers no longer mask missing-session holder bypass; affected tests updated mechanically.
- related_rulings docs/schema no longer claim "whole"; truncation bound+flags documented.
- CI green, 0 unresolved threads, gate-receipt at head, PR body `Refs #746`, owner merges.
