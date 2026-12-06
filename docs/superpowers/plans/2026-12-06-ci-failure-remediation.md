# CI Failure Remediation Plan (PRs #455, #457, #485, #505)

> **For agentic workers:** execute milestones in order with the `paperthin-review` gate from `.agents/skills/paperthin-review/SKILL.md`. Each milestone has a RED state, a GREEN eval, and a reviewer verdict. Do not start a milestone whose predecessor has no PASS.

**Goal:** return four open pull requests to green required checks without weakening the behaviors they exist to protect.

**Scope:** `Cognilogical/NeuroStrata` at the heads recorded below. #539 is green and out of scope. #490 is merged, so the gate-receipt PR-author fallback is already on `main`.

**Baseline captured:** 2026-12-06, after `git fetch cognilogical main` (`main` at `505520d8`).

## 1. Baseline

| PR | Branch | Head | Failing required checks | Failure signature |
|---|---|---|---|---|
| #455 | `feat/406-durable-event-outbox` | `049b8d25` | `test (ubuntu)` | `E0061`: `store_new_task` takes 8 arguments, 9 supplied. Test call sites in `src/task/mod.rs`. Run [47614605527](https://github.com/Cognilogical/NeuroStrata/actions/runs/47614605527) job `145971771108`. |
| #457 | `feat/409-persisted-embedding-marker` | `28d9c7f9` | `test (ubuntu)` | `store::ladybug::tests::data_bearing_initless_vector_paths_refuse_and_unbound_recycle_passes` panicked at `src/store/ladybug.rs:39317`. `3704 passed; 1 failed; 9 ignored`. Run [47614841543](https://github.com/Cognilogical/NeuroStrata/actions/runs/47614841543) job `145972525508`. |
| #485 | `fix/408-store-migration-hardening` | `9ebe75a9` | `build (ubuntu-latest)`, `build (macos-15)`, `build (windows-latest)`, `test (ubuntu)` | `E0599` for `memories_for_file_forms_without_bridges`, `search_with_code_ast`, `embedding_distances` on `&LadybugStore`; `E0609` twice for `buffer_pool_mb` on `StorageHygieneConfig`. Run [47614773200](https://github.com/Cognilogical/NeuroStrata/actions/runs/47614773200). |
| #505 | `fix/governs-plain-paths` | `51d19fa2` | none at capture time (13 pass, 7 in progress) | Prior head `a946783b` failed `gate-receipt`: detached `main` checkout rejected `fixed@40b279b8`, `fixed@78e1f820`, `fixed@df2ea6ff` as not the PR head or an ancestor. Re-measure before acting. |

Three failure classes are in play: test-code arity drift (#455), a behavioral test regression (#457), and API drift after `main` moved (#485). #505 is procedural.

## 2. Authority

| Decision | Owner |
|---|---|
| Plan approval, milestone order | user |
| Any push to a PR branch | user authorizes per milestone |
| #485 authoritative head (keep, rebase, or restore) | user |
| Force-push or rebase | user, separately |
| Receipt authoring on #505 finding threads | user or maintainer |
| Merge | user, after reviewer PASS and green required checks |

Implementation stops at a HOLD or REJECT verdict, at a missing RED or GREEN artifact, or where the only way forward is a bypass, a force-push, a receipt, or a dependency change.

## 3. Reviewer

`.agents/skills/paperthin-review/SKILL.md` defines the gate: read-only, one milestone per dispatch, eight binary checks, one verdict of PASS, HOLD, or REJECT. The reviewer sees the milestone packet only: spec, eval contract, diff, RED evidence, GREEN evidence, baseline counts, PR head and check state. It does not see implementer reasoning or earlier verdicts, and it does not edit or design.

Independence rules: fresh context per milestone, no reuse of a context that already saw the implementation, and no self-review by the implementer.

## 4. Milestone protocol

1. Write the eval contract before code. It names the command, the expected exit or assertion, and the regression slice.
2. Capture RED on the pre-change head, with command, output, and run or log ID.
3. Change as little as the failure requires.
4. Capture GREEN with the exact eval command, plus the regression slice.
5. Dispatch the reviewer with the packet. Continue only on PASS.
6. Commit, push when authorized, update the PR body with RED and GREEN evidence, run CI and `gate-receipt`, resolve threads.
7. Record the outcome in the ledger in section 8.

Governed Cargo runs come from a fresh ungoverned shell via `~/.local/bin/agent-safe cargo ...`. Never nest `agent-safe`. Admission requires no active execution interlock and a current watchdog heartbeat.

## 5. Milestones

### M0: plan, reviewer skill, baseline

- **PR:** docs-only branch `docs/ci-failure-remediation-plan`.
- **Eval contract:** `git show --stat` lists exactly this plan and the reviewer skill. Section 1 names a head, a failing job, and a signature for each PR. The reviewer skill states eight binary checks and one verdict. `git diff --name-only cognilogical/main...HEAD` contains no `.rs`, no `Cargo.*`, and no `plugins/` file.
- **RED:** not applicable. This milestone adds documents.
- **Exit:** reviewer PASS on plan and eval contracts.
- **Non-goals:** no product code, no CI workflow change, no `eval/registry.json` (this repo has no such convention; eval contracts live in this plan and in the named commands).

### M1: #455 test call arity

- **PR:** #455, `feat/406-durable-event-outbox`.
- **Eval contract:**
  - `cargo test --locked --bin neurostrata-mcp --no-run` exits 0.
  - `cargo test --locked --bin neurostrata-mcp task::tests -- --test-threads=1` passes.
- **RED:** `E0061` at `src/task/mod.rs:18505`, `18573`, and one further site, on head `049b8d25`.
- **Change:** update the test call sites to the current eight-argument `store_new_task`. Do not change the production signature to satisfy stale tests. Where an argument moved into a struct field, pass it in that form and keep the assertion's intent.
- **GREEN:** test binary compiles, owning tests pass, diff limited to those call sites.
- **Review focus:** production behavior unchanged, no test intent dropped, no argument silently discarded.
- **Exit:** `test (ubuntu)` green on a fresh run.

### M2: #457 unbound recycle regression

- **PR:** #457, `feat/409-persisted-embedding-marker`.
- **Eval contract:**
  - `cargo test --locked --bin neurostrata-mcp store::ladybug::tests::data_bearing_initless_vector_paths_refuse_and_unbound_recycle_passes -- --exact --test-threads=1` passes.
  - `cargo test --locked --bin neurostrata-mcp store::ladybug::tests -- --test-threads=1` passes.
  - A guard test proves a data-bearing store whose persisted model differs from the configured model still refuses recycle.
- **RED:** panic at `src/store/ladybug.rs:39317`, with the observed refusal on the unbound recycle path under the changed config.
- **Order of work:** read the test intent and the #409 contract first, then decide whether the assertion is stale against the new marker semantics or the recycle path wrongly refuses a permitted case. Write the guard test before touching the decision logic.
- **Constraint:** the refusal for a mismatched persisted model stays. Only the initless or unbound case may pass through.
- **GREEN:** focused test, guard test, and store slice all pass, with no ignored tests added.
- **Review focus:** invariant preserved, guard test actually exercises a mismatched model, no assertion relaxed to make the suite green.
- **Exit:** `test (ubuntu)` green, `3704+ passed`, zero failures.

### M3: #505 gate-receipt anchoring

- **PR:** #505, `fix/governs-plain-paths`.
- **Eval contract:**
  - `GATE_RECEIPT_REPO=Cognilogical/NeuroStrata bash scripts/gate-receipt.sh --pr 505` exits 0 with zero outstanding findings.
  - The `gate-receipt` CI job passes.
- **RED:** the run on `a946783b` reported one outstanding finding and zero receipts after rejecting three `fixed@` receipt SHAs.
- **Audit first:** check whether those SHAs are ancestors of the current head, whether `scripts/gate-receipt.sh` and the workflow checkout behave as intended on `main` after #490, and whether the receipts belong to findings that no longer exist.
- **Branches of the audit:**
  - Stale receipts: post correct receipts on the finding threads with the authority the maintainer grants, resolve the threads, rerun the gate. No code change.
  - Script or workflow defect: add a failing fixture to `scripts/test-gate-receipt.sh` first, then fix in a separate gate PR. Not inside #505.
- **GREEN:** gate exits 0, zero unresolved review threads.
- **Review focus:** receipt authority is genuine, no impersonation of a maintainer, no gate semantics changed inside a product PR, no workflow edit used as a shortcut.
- **Exit:** #505 checks green.

### M4A: #485 head reconciliation (no code)

- **PR:** #485.
- **Eval contract:** a reconciliation record in the PR thread that contains `git log --oneline 4477482..9ebe75a9`, the merge base with `main`, author and committer of `9ebe75a9`, the diffstat against `4477482`, and the chosen head with a reason.
- **RED:** the compile failures are a symptom. The head moved from the previously pushed `4477482` to `9ebe75a9`, so establish what the branch now contains before editing.
- **Gate:** user decision, with a backup ref created before any rewrite.
- **Exit:** decision recorded, reviewer PASS confirms no code was written first.

### M4B: #485 API drift

- **PR:** #485, fresh governed worktree at the chosen head.
- **Eval contract:**
  - `cargo check --offline --locked` exits 0.
  - Targeted tests for the migration, quarantine, and recovery paths compile and pass.
- **RED:** three `E0599` and two `E0609` errors on head `9ebe75a9`.
- **Change:** map the removed `buffer_pool_mb` to the current `StorageHygieneConfig` fields, and reconcile the three missing `LadybugStore` methods against the current `main` API. Preserve the #408 migration, quarantine, and recovery semantics. Write a regression test for the config mapping before changing call sites.
- **GREEN:** check exits 0, focused tests pass.
- **Review focus:** no semantic change to migration or recovery, no data-loss exposure, no method stubbed to satisfy the compiler.
- **Exit:** compiles, focused tests green.

### M4C: #485 regression, docs, gate

- **PR:** #485.
- **Eval contract:**
  - `cargo test --offline --locked --bin neurostrata-mcp store_migration -- --test-threads=1` meets a re-baselined pass count with zero failures.
  - Docs check passes.
  - `GATE_RECEIPT_REPO=Cognilogical/NeuroStrata bash scripts/gate-receipt.sh --pr 485` exits 0.
- **RED:** new regression tests fail first, and the gate mismatch is captured before the fix.
- **GREEN:** pass counts re-baselined from an actual run, gate at zero outstanding, required checks green.
- **Review focus:** pass counts from real output, tests not weakened, receipts valid for the actual head.
- **Exit:** #485 ready for maintainer review.

### M5: stabilization and handback

- **Eval contract:** required checks green on #455, #457, #485, #505; `gate-receipt` at zero outstanding on each; zero unresolved review threads; every milestone has a PASS verdict in order.
- **Actions:** rerun only a failure with evidence tying it to a known unrelated flake, and record the run ID. File follow-ups for anything left open. Hand back with residual risks named.
- **Exit:** handback.

## 6. Verification matrix

| Milestone | Command | Expected |
|---|---|---|
| M0 | `git diff --name-only cognilogical/main...HEAD` | only the plan and the reviewer skill |
| M1 | `cargo test --locked --bin neurostrata-mcp --no-run` | exit 0 |
| M1 | `cargo test --locked --bin neurostrata-mcp task::tests -- --test-threads=1` | pass |
| M2 | focused `data_bearing_initless_vector_paths...` test | pass |
| M2 | guard test for mismatched persisted model | pass, refusal observed |
| M2 | `cargo test --locked --bin neurostrata-mcp store::ladybug::tests -- --test-threads=1` | pass |
| M3 | `bash scripts/gate-receipt.sh --pr 505` | exit 0, zero outstanding |
| M4A | reconciliation record plus reviewer PASS | no code before the decision |
| M4B | `cargo check --offline --locked` | exit 0 |
| M4C | `cargo test --offline --locked --bin neurostrata-mcp store_migration -- --test-threads=1` | re-baselined count, zero failures |
| M5 | `gh pr checks` for each PR | required checks green |

## 7. Order and stop conditions

M1, M2, and M3 touch separate areas and can run in parallel worktrees with one reviewer each. The default is sequential, which keeps the plan-execution audit simple. #485 runs last because its head decision comes first and its risk is highest.

Stop and hand back when: the reviewer returns HOLD or REJECT; RED or GREEN evidence is missing or not reproducible; the #485 head decision is unresolved; governed Cargo admission is held; a check fails outside the milestone with no evidence linking it to a known flake; or the only path forward needs unauthorized bypass, force-push, receipt authoring, or a dependency change.

## 8. Ledger

| Milestone | PR | State | RED | GREEN | Reviewer | Next |
|---|---|---|---|---|---|---|
| M0 | docs branch | in progress | n/a | eval contracts written | pending | M1 |
| M1 | #455 | ready | `E0061`, run 47614605527 | not captured | not dispatched | M2 |
| M2 | #457 | ready | panic at 39317, run 47614841543 | not captured | not dispatched | M3 |
| M3 | #505 | blocked on audit | prior gate failure on `a946783b` | not captured | not dispatched | M4A |
| M4A | #485 | blocked on user decision | head moved to `9ebe75a9` | n/a | not dispatched | M4B |
| M4B | #485 | blocked on M4A | `E0599` x3, `E0609` x2, run 47614773200 | not captured | not dispatched | M4C |
| M4C | #485 | blocked on M4B | not captured | not captured | not dispatched | M5 |
| M5 | all | blocked | n/a | n/a | not dispatched | handback |
