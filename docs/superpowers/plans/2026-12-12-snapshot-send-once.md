# Snapshot Send-Once Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stop `neurostrata_get_snapshot` from resending top-five memories a context already received, and add the shared planner later #743 parts reuse.

**Architecture:** A pure `plan_once` in `src/context/delivered.rs` reads the existing epoch-scoped `DeliveredLedger` and splits ranked rows into shown/omitted/keys. A new snapshot entry point takes the daemon's ledger, scopes by namespace + session + optional agent id, backfills the five slots with unseen rows, reports omitted ids, and marks shown keys only after the reply is assembled.

**Tech Stack:** Rust, serde_json, existing `DeliveredLedger` (sha2 delivery keys), `cargo test --bin neurostrata-mcp`.

**Spec:** `docs/superpowers/specs/2026-12-12-snapshot-send-once-design.md`

## Global Constraints

`<feature-worktree>` in commands below means the checkout of branch
`fix/issue-743-snapshot-once`; substitute the absolute path of that worktree.

- Work only in worktree `<feature-worktree>`, branch `fix/issue-743-snapshot-once`.
- `CARGO_BUILD_JOBS=1`, `TMPDIR=/var/tmp`, disk-backed `CARGO_TARGET_DIR=/var/tmp/ns-743-target`; one cargo at a time.
- No `--all-targets`; no `scripts/check-staged-quality.sh`; commits `--no-verify`; push with `NEUROSTRATA_SKIP_GATE=1`.
- Owner merges only; builders never merge.
- No stubs, TODO/FIXME, `#[ignore]`, deleted blocks or weakened assertions.
- PR body uses `Refs #743`, never `Closes #743`.
- Follow existing file layout: `src/context/delivered.rs`, `src/server.rs`, `docs/features-api/mcp-and-http-api.md`.

## Review Focus

- Blank or absent `session_id`: stateless reply byte-identical to today; never touch ledger.
- All five top rows delivered: backfill with unseen rows; no empty reply when unseen rows exist.
- Backfilled row with a domain: appears in body, not also in domain strap.
- Golden Rule row omitted from body: still present in Golden Rules section.
- Subagent / sibling session / `/clear` epoch: independent delivered sets, resets work.

---

### Task 1: Add the reusable once-only planner

**Files:**

- Modify: `src/context/delivered.rs` (add `DeliveryItem`, `OnceOnlyPlan`, `plan_once` + tests at end of existing `#[cfg(test)]` module)

**Interfaces:**

- Consumes: `delivery_key`, `DeliveredLedger::is_delivered`, `SessionScope` (all already `pub`).
- Produces:

  - `pub struct DeliveryItem { pub id: String, pub content: String }`
  - `pub struct OnceOnlyPlan<'a> { pub show: Vec<&'a DeliveryItem>, pub omitted: Vec<&'a DeliveryItem>, pub keys: Vec<String> }`
  - `pub fn plan_once<'a>(ledger: &DeliveredLedger, scope: Option<&SessionScope>, items: &'a [DeliveryItem], limit: usize) -> OnceOnlyPlan<'a>`

- [ ] **Step 1: Write failing tests** in `src/context/delivered.rs`

Names and assertions:

- `plan_once_keeps_input_order_backfills_and_names_only_omitted`: four items, mark the first two delivered with `delivery_key`, `plan_once(..., limit 3)` → `show` ids `["c","d"]` in order, `omitted` ids `["a","b"]`, `keys` matches `delivery_key` of `show` in order; fourth item beyond limit is neither shown nor omitted.
- `plan_once_shows_a_duplicate_id_once`: duplicate id listed twice, only first shown.
- `plan_once_is_stateless_without_a_scope`: `scope: None` → `show` = first `limit` items, `omitted` and `keys` empty; ledger unchanged (`is_delivered` remains false).
- `plan_once_scopes_by_session_agent_and_namespace`: mark for one scope, plan for sibling session, sibling agent and other namespace each still show the row.

- [ ] **Step 2: Run tests to verify failure**

Run: `cd <feature-worktree> && CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-743-target cargo test --bin neurostrata-mcp plan_once -- --nocapture`
Expected: compile error — `plan_once` not defined.

- [ ] **Step 3: Implement `plan_once`**

Pure function: no ledger writes. For each item in order, dedupe by id; when `scope` is `Some`, skip and push to `omitted` if `ledger.is_delivered(scope, &delivery_key(&item.id, &item.content))`; stop at `limit`; collect `delivery_key` for shown items into `keys`. `scope: None` never reads the ledger.

- [ ] **Step 4: Run tests to verify pass**

Run: same command as Step 2.
Expected: 4 pass, 0 fail.

- [ ] **Step 5: Commit**

`git add src/context/delivered.rs && git commit --no-verify -m "feat(context): reusable once-only delivery planner (#743)"`

---

### Task 2: Wire the planner into `get_snapshot`

**Files:**

- Modify: `src/server.rs` (dispatcher at `:1772`; tool schema at `:343-355`; scoped snapshot path `:7293-7330` and `:7629-7637`, `:8047`; reply assembly `:8314`)

**Interfaces:**

- Consumes: `plan_once`, `DeliveryItem`, `OnceOnlyPlan`, `begin_epoch`, `EpochStart::Resume`, `ReplyContext` from Task 1 and existing ledger API.
- Produces:

  - `async fn get_snapshot_with_delivery(arguments: Value, store: Arc<dyn VectorStore>, delivered: crate::context::delivered::DeliveredLedger) -> Result<String, String>`
  - `handle_get_snapshot(arguments, store)` kept as stateless wrapper.
  - Delivery is recorded via `DeliveredLedger::record_with_generation(...)`
    (epoch/generation/pending/give-back semantics); the test-only
    `mark_delivered` wrapper stays in tests only.

- [ ] **Step 1: Write failing tests** in `src/server.rs` `#[cfg(test)]` module

Each builds a store with 6 ranked rows (access counts 10,9,8,7,6,5; sixth has a domain). Use `DeliveredLedger::default()` and `get_snapshot_with_delivery`. Names and assertions:

- `snapshot_once_omits_delivered_rows_and_backfills`: first scoped call shows ids `1..5`; second shows id `6`, has `### Already delivered (5):` naming ids `1..5`; no id in both body and that line.
- `snapshot_once_is_independent_per_session_agent_and_epoch`: a second session and a subagent `agent_id` each still see ids `1..5`; `begin_epoch(scope, EpochStart::Clear)` restores them for the original scope.
- `snapshot_once_keeps_golden_rules_when_their_row_is_omitted`: a Golden Rule row delivered earlier and excluded from the body still appears in the Golden Rules section.
- `snapshot_once_never_duplicates_a_backfilled_domain_row`: id `6` appears once total (body, not strap).
- `snapshot_without_a_session_stays_stateless`: two calls through `handle_get_snapshot` give identical replies and contain no `Already delivered`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cd <feature-worktree> && CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-743-target cargo test --bin neurostrata-mcp snapshot_once -- --nocapture`
Expected: compile error — `get_snapshot_with_delivery` not defined.

- [ ] **Step 3: Implement the entry point and dispatcher change**

Add `get_snapshot_with_delivery`; keep `handle_get_snapshot` delegating statelessly. Add `agent_id` to the snapshot input schema with the same wording as `file_touch`'s. Resolve scope only for a non-blank session id; call `begin_epoch(scope, EpochStart::Resume)` for scoped calls. After `snapshot_row_live` and the `access_count` sort, remove community summaries (moved earlier from `:8047`), build `DeliveryItem`s, call `plan_once(..., 5)`, use `plan.show` ids as the strap de-dup set (replacing `top5_ids`), and retain only `plan.show` rows for the body. Append `### Already delivered (N): ...` before `body` when omitted is non-empty. After the full string (migration notice + root hint) is built, call
`DeliveredLedger::record_with_generation(scope, epoch, generation, request, pending, &plan.keys)`
and, on `RecordOutcome::StaleEpoch`, `RecordOutcome::StaleGeneration`, or
`RecordOutcome::GivenUp` (non-`Recorded`), restore the left-out keys so the
next reply can resend them. Dispatcher passes `delivered` to the new entry
point.

- [ ] **Step 4: Run tests to verify pass**

Run: same command as Step 2.
Expected: 5 pass, 0 fail.

- [ ] **Step 5: Run the existing snapshot suite for regressions**

Run: `cd <feature-worktree> && CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-743-target cargo test --bin neurostrata-mcp snapshot -- --nocapture`
Expected: all pass, 0 fail.

- [ ] **Step 6: Commit**

`git add src/server.rs && git commit --no-verify -m "feat(snapshot): send frequent memories once per context (#743)"`

---

### Task 3: Docs, tool description, verification and PR

**Files:**

- Modify: `docs/features-api/mcp-and-http-api.md`, `src/server.rs` (snapshot tool description)
- Create: none

**Interfaces:**

- Consumes: final behavior of Tasks 1–2.

- [ ] **Step 1: Update documentation**

Add a short paragraph under `neurostrata_get_snapshot`: `session_id` scopes delivery; `agent_id` gives subagents their own context; the body's top-five rows are sent once per context, backfilled with unseen rows; omitted ids are named in `Already delivered`. Add one matching sentence to the tool description in `src/server.rs`.

- [ ] **Step 2: Verify format and targeted tests**

Run: `cd <feature-worktree> && CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-743-target cargo fmt --check`
Expected: no diff.

Run: same target two commands from Tasks 1–2.
Expected: 0 fail.

- [ ] **Step 3: Commit and push**

`git add docs/features-api/mcp-and-http-api.md src/server.rs && git commit --no-verify -m "docs(snapshot): document once-per-context delivery (#743)"`
`NEUROSTRATA_SKIP_GATE=1 git push origin fix/issue-743-snapshot-once`

- [ ] **Step 4: Open PR and dispatch verification**

Open PR against `main` with body `Refs #743`, problem, changes, tests. Dispatch independent `checker-free` with the in-repo worktree path at PR head. Wait for PASS, all CI green, zero unresolved threads, then hand to owner to merge.
