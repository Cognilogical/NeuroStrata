# CI Failure Remediation Plan (PRs #455, #457, #485, #505)

> **For agentic workers:** execute milestones in order with the `paperthin-review` gate from `.agents/skills/paperthin-review/SKILL.md`. Each milestone has a RED state, a GREEN eval, and a reviewer verdict. Do not start a milestone whose predecessor has no PASS.

**Goal:** return four open pull requests to green required checks without weakening the behaviors they exist to protect.

**Scope:** `Cognilogical/NeuroStrata` at the heads recorded below. #539 is green and out of scope. #490 is merged, so the gate-receipt PR-author fallback is already on `main`.

**Baseline captured:** 2026-12-06, after `git fetch cognilogical main` (`main` at `505520d8`).

## 1. Baseline

| PR   | Branch                                | Head       | Failing required checks                                                                | Failure signature                                                                                                                                                                                                                                                                       |
| ---- | ------------------------------------- | ---------- | -------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| #455 | `feat/406-durable-event-outbox`       | `049b8d25` | `test (ubuntu)`                                                                        | `E0061`: `store_new_task` takes 8 arguments, 9 supplied, at `src/task/mod.rs:18505,18573,18682`. Run [47614605527](https://github.com/Cognilogical/NeuroStrata/actions/runs/47614605527) job `145971771108`.                                                                            |
| #457 | `feat/409-persisted-embedding-marker` | `28d9c7f9` | `test (ubuntu)`                                                                        | `store::ladybug::tests::data_bearing_initless_vector_paths_refuse_and_unbound_recycle_passes` panicked at `src/store/ladybug.rs:39317`. `3704 passed; 1 failed; 9 ignored`. Run [47614841543](https://github.com/Cognilogical/NeuroStrata/actions/runs/47614841543) job `145972525508`. |
| #485 | `fix/408-store-migration-hardening`   | `9ebe75a9` | `build (ubuntu-latest)`, `build (macos-15)`, `build (windows-latest)`, `test (ubuntu)` | `E0599` for `memories_for_file_forms_without_bridges`, `search_with_code_ast`, `embedding_distances` on `&LadybugStore`; `E0609` twice for `buffer_pool_mb` on `StorageHygieneConfig`. Run [47614773200](https://github.com/Cognilogical/NeuroStrata/actions/runs/47614773200).         |
| #505 | `fix/governs-plain-paths`             | `51d19fa2` | none                                                                                   | `gate-receipt` passes at `51d19fa2` (runs 47634654310, 47634734937). The earlier failure at `a946783b` was a receipt-anchor mismatch that cleared when the branch moved. Remaining gate: full CI green at the final head.                                                               |

Three failure classes are in play: test-code arity drift (#455), a behavioral test regression (#457), and API drift after `main` moved (#485). #505 is already past its procedural failure.

## 2. What the CI signatures do not show

Two branches carry content that `main` has and they no longer do. Both look like merge conflicts resolved toward the branch side, which keeps the compiler quiet only until the dropped code is called.

**#455.** At the merge base `4d372786` (equal to `main`), `src/task/mod.rs` has twelve `secrets::scan_entry_point` call sites, the helpers `scan_resolved_scope` and `scan_raw_task_args`, and `store_new_task` taking nine arguments with a trailing `surface: &str`. At head `049b8d25` it has one `scan_entry_point` call, neither helper, an eight-argument `store_new_task`, and twenty fewer `#[tokio::test]` functions (144 against 164). The tests that still pass `"test_follow_up"` as the ninth argument are the surviving evidence of the #449 secret-refusal funnel, not stale code. The same head also writes an `eval/registry.json` that does not parse: `jq empty` fails at line 864, column 26. No single commit can be reverted to recover the funnel: every merge commit in the branch's history reports zero occurrences of `scan_resolved_scope`, and head differs from `main` in 172 hunks of that file. The three failing tests are byte-identical to `main`'s, so the tests are right and the production plumbing is what went missing. M1 is therefore a merge review of one file, not a revert.

**#485.** At `4d372786`, `src/store/ladybug.rs` defines all three methods the build says are missing, and has no `buffer_pool_mb`. At head `9ebe75a9` the three definitions are gone and `buffer_pool_mb` matches 27 lines of that file, while the callers in `src/server.rs:2748,3810` and the config mapping still reference the newer shape. The branch is one day of `main` behind (`ff4420c4`, `b77307b2`, `505520d8`, all web-ui dependency bumps), so merging `main` again will not fix it: git already considers those paths merged.

Consequence for both: the repair is a reconciliation against `main` for the touched file, not the deletion of the argument or the re-addition of three methods.

## 3. Authority

| Decision                                      | Owner                                               |
| --------------------------------------------- | --------------------------------------------------- |
| Plan approval, milestone order                | user                                                |
| Any push to a PR branch                       | user authorizes per milestone                       |
| #485 head: keep `9ebe75a9` or rewrite history | user                                                |
| Force-push or rebase                          | user, separately                                    |
| Merge                                         | user, after reviewer PASS and green required checks |

Implementation stops at a HOLD or REJECT verdict, at a missing RED or GREEN artifact, or where the only way forward is a bypass, a force-push, a receipt, or a dependency change.

## 4. Reviewer

`.agents/skills/paperthin-review/SKILL.md` defines the gate: read-only, one milestone per dispatch, eight binary checks, one verdict of PASS, HOLD, or REJECT. The reviewer sees the milestone packet only: spec, eval contract, diff, RED evidence, GREEN evidence, counts, PR head and check state, plus the immediate predecessor's PASS verdict and the following milestone's start status (for the ordering check). It does not see implementer reasoning or any other earlier verdicts, and it does not edit or design.

Independence rules: fresh context per milestone, no reuse of a context that already saw the implementation, no self-review by the implementer.

## 5. Milestone protocol

1. Register the milestone's eval suite in `eval/registry.json` before writing code, under `suites.<name>` with `commands`, `tests`, and `thresholds`. The file is the repo's existing eval contract format, version 1, 34 suites at `main`.
2. Capture RED on the pre-change head with command, output, and run or log ID.
3. Change as little as the failure requires.
4. Capture GREEN with the exact command named in the eval contract.
5. Commit and record the commit SHA. The reviewer PASS binds to that SHA only; if the committed tree changes after PASS, re-review before push.
6. Dispatch the reviewer with the packet — including the preceding milestone's PASS verdict and the following milestone's start status — against that exact SHA. Continue only on PASS.
7. Push when authorized, update the PR body with RED and GREEN evidence, run CI and `gate-receipt`, resolve threads.
8. Record the outcome in the ledger in section 9.

Governed Cargo runs come from a fresh ungoverned shell via `~/.local/bin/agent-safe cargo ...`. Never nest `agent-safe`. Admission requires no active execution interlock and a current watchdog heartbeat.

## 6. Milestones

### M0: plan, reviewer skill, baseline

- **PR:** docs-only branch `docs/ci-failure-remediation-plan`.
- **Eval contract:**
  - `git diff --name-only 505520d8...HEAD` lists exactly this plan and the reviewer skill.
  - `git grep -c 'async fn' .agents/skills/paperthin-review/SKILL.md` returns no match, and the skill file names all eight checks and the three verdict values.
  - `jq -e '.suites' eval/registry.json` exits 0 (registry untouched by this milestone).
  - Each milestone below names at least one command and at least one expected result.
- **RED:** not applicable. This milestone adds documents.
- **Exit:** reviewer PASS on plan and eval contracts.
- **Non-goals:** no product code, no CI workflow change, no change to `eval/registry.json` in this milestone.

### M1: #455 lost surface funnel, arity, and registry

- **PR:** #455, `feat/406-durable-event-outbox`.
- **Eval contract:**
  - `git grep -c 'scan_entry_point' src/task/mod.rs` returns 12.
  - `git grep -c '#\[tokio::test\]' src/task/mod.rs` returns at least 164.
  - `jq -e . eval/registry.json` exits 0, and `.suites["event-outbox"]` has non-empty `commands`, `tests` (at least 26 entries), and `thresholds`.
  - `cargo test --locked --bin neurostrata-mcp --no-run` exits 0.
  - `cargo test --locked --bin neurostrata-mcp task::tests::secret_ -- --test-threads=1` passes.
  - `cargo test --locked --bin neurostrata-mcp task::tests -- --test-threads=1` passes.
- **RED:** captured on the original head `049b8d25` before any registry edit, with `~/.local/bin/agent-safe cargo test --locked --bin neurostrata-mcp --no-run`: exit 101, three `E0061`, "could not compile `neurostrata-mcp` (bin \"neurostrata-mcp\" test) due to 3 previous errors". Also `jq empty eval/registry.json` failing at line 864 and the scan counts above, recorded before the registry is repaired.
- **Change:** capture the registry RED first, then reconcile `src/task/mod.rs` against `git show cognilogical/main:src/task/mod.rs`, keeping #455's own task-side deltas where it has any. Restore the nine-argument `store_new_task` with `surface`, both scan helpers, and the twelve call sites. Do not delete the ninth argument from the three tests: they are correct against `main`. Repair the `event-outbox` registry entry so the suite closes its `commands`, `tests`, and `thresholds` keys.
- **GREEN:** every eval line above holds on a fresh run.
- **Review focus:** the funnel is back on all write surfaces, no #455 feature behavior lost in the reconciliation, tests kept rather than deleted, registry valid.
- **Exit:** `test (ubuntu)` green on a fresh run.

### M2: #457 unbound recycle regression

- **PR:** #457, `feat/409-persisted-embedding-marker`.
- **Eval contract:**
  - `cargo test --locked --bin neurostrata-mcp store::ladybug::tests::data_bearing_initless_vector_paths_refuse_and_unbound_recycle_passes -- --exact --test-threads=1` passes.
  - `cargo test --locked --bin neurostrata-mcp store::ladybug::tests::mixed_model_data_bearing_store_still_refuses_recycle -- --exact --test-threads=1` passes, and the test asserts a refusal.
  - `cargo test --locked --bin neurostrata-mcp store::ladybug::tests -- --test-threads=1` reports `0 failed`.
- **RED:** panic at `src/store/ladybug.rs:39317` on head `28d9c7f9`, with `3704 passed; 1 failed; 9 ignored`.
- **Order of work:** read the test intent and the #409 contract, then decide whether the assertion is stale against the new marker semantics or the recycle path refuses a case it should permit. Write the guard test first.
- **Constraint:** refusal for a mismatched persisted model stays. Only the initless or unbound case may pass.
- **GREEN:** the three eval lines hold.
- **Review focus:** invariant preserved, guard test exercises a real mismatch, no assertion relaxed.
- **Exit:** `test (ubuntu)` green.

### M3: #505 final CI

- **PR:** #505, `fix/governs-plain-paths`.
- **Eval contract:**
  - `gh pr checks 505 --repo Cognilogical/NeuroStrata` shows every required check `pass` (completed successfully), with no failure, pending, or running check, at the final head.
  - `GATE_RECEIPT_REPO=Cognilogical/NeuroStrata bash scripts/gate-receipt.sh --pr 505` exits 0 with zero outstanding findings.
  - Unresolved review threads: 0, verified by `gh api graphql -f query='query { repository(owner: "Cognilogical", name: "NeuroStrata") { pullRequest(number: 505) { reviewThreads(first: 100) { nodes { isResolved } } } } }'` returning every `isResolved: true`.
- **RED:** not applicable — the final head already passes `gate-receipt`, so there is no failing eval to fix. The earlier RED (one outstanding finding and zero receipts at `a946783b`) was already resolved.
- **Change:** none unless CI surfaces a new failure. If a failure appears, capture it and treat it as a new milestone.
- **Review focus:** no code changed to chase a check that already passes, no receipt invented.
- **Exit:** #505 ready for maintainer review.

### M4A: #485 head reconciliation (no code)

- **PR:** #485.
- **Eval contract:** a record in the PR thread containing all of the following, each copied from a command run in this session.
  - `git merge-base --is-ancestor 4477482 9ebe75a9` returns true.
  - `git log --format='%h %an <%ae> %s' cognilogical/main..9ebe75a9` lists ten commits with author names and emails, with the three conflict-resolution merges authored by the maintainer.
  - `git rev-list --count 9ebe75a9..cognilogical/main` returns 3, and `git diff --name-only 9ebe75a9..cognilogical/main` lists no `src/` path.
  - `git grep -c '#[tokio::test]' 4d372786 -- src/store/ladybug.rs` returns 452, and `git grep -c '#[tokio::test]' 9ebe75a9 -- src/store/ladybug.rs` returns 478, recording both the `main` baseline and the 26-test #408 delta before any edit.
  - `git grep -c 'fn memories_for_file_forms_without_bridges' 9ebe75a9 -- src/store/ladybug.rs` returns no match while the same command on `4d372786` returns 1.
- **RED:** not applicable — this milestone changes no code; the head-drift facts above are recorded evidence, not a failing eval.
- **GREEN:** not applicable — this milestone changes no code; the eval contract records command output, not a passing test.
- **Recommended decision:** keep `9ebe75a9`. `4477482` is an ancestor, so no earlier work is lost, and the three commits behind `main` are web-ui dependency bumps. The file needs reconciliation, not history rewriting.
- **Gate:** user confirms the head, and a backup ref is created before any rewrite.
- **Exit:** decision recorded, reviewer PASS confirms no code was written first.

### M4B: #485 API drift

- **PR:** #485, fresh governed worktree at the chosen head.
- **Eval contract:**
  - `cargo check --offline --locked` exits 0.
  - `git grep -c 'fn memories_for_file_forms_without_bridges' src/store/ladybug.rs` returns 1, and the same command for `fn search_with_code_ast` and `fn embedding_distances` returns 1 each.
  - `git grep -c 'buffer_pool_mb' src/store/` returns no match.
  - `cargo test --offline --locked --bin neurostrata-mcp store::ladybug::tests::a_legacy_bare_id_is_found_by_identity_after_migration_not_duplicated -- --exact --test-threads=1` passes.
  - `cargo test --offline --locked --bin neurostrata-mcp store::ladybug::tests::migration_is_idempotent_across_two_opens -- --exact --test-threads=1` passes.
- **RED:** three `E0599` and two `E0609` on head `9ebe75a9`, plus the missing definitions above.
- **Change:** reconcile `src/store/ladybug.rs` against `main` so `main`'s newer definitions return, then re-apply the #408 deltas on top. Map the removed `buffer_pool_mb` setting to the current `StorageHygieneConfig` fields rather than restoring the field.
- **GREEN:** all five eval lines hold.
- **Review focus:** no migration, quarantine, or recovery semantic change; no method stubbed; no data-loss path opened.
- **Exit:** compiles, focused tests green.

### M4C: #485 regression, docs, gate

- **PR:** #485.
- **Eval contract:**
  - `git grep -c '#\[tokio::test\]' src/store/ladybug.rs` returns at least 478, where 478 = 452 at `main` plus the 26 tests #408 adds. Both numbers are recorded in M4A before any edit.
  - `cargo test --offline --locked --bin neurostrata-mcp store::ladybug::tests -- --test-threads=1` reports `0 failed` and no newly ignored test.
  - `cargo test --offline --locked --bin neurostrata-mcp store::ladybug::tests::clean_foreign_wal_is_quarantined_and_the_store_opens -- --exact --test-threads=1` passes.
  - `cargo test --offline --locked --bin neurostrata-mcp store::ladybug::tests::a_foreign_frozen_wal_with_an_unknown_active_peer_is_refused_not_quarantined -- --exact --test-threads=1` passes.
  - `bash scripts/check-release-references.sh` exits 0.
  - `bash scripts/check-include-str-targets.sh` exits 0.
  - `GATE_RECEIPT_REPO=Cognilogical/NeuroStrata bash scripts/gate-receipt.sh --pr 485` exits 0.
- **RED:** the named tests fail or do not compile before the change.
- **GREEN:** all seven eval lines hold.
- **Review focus:** test count did not drop, quarantine and refusal behavior both still proven, receipts valid for the actual head.
- **Exit:** #485 ready for maintainer review.

### M5: stabilization and handback

- **Eval contract:** required checks green on #455, #457, #485, #505, verified by `gh pr checks <n> --repo Cognilogical/NeuroStrata` for each PR; `gate-receipt` at zero outstanding on each, verified by `GATE_RECEIPT_REPO=Cognilogical/NeuroStrata bash scripts/gate-receipt.sh --pr <n>`; zero unresolved review threads, verified by the review-thread GraphQL query from M3 for each PR; every milestone M0 through M4C has a PASS verdict in order (M5's own PASS is the result of this eval, not a prerequisite).
- **Actions:** rerun only a failure with evidence tying it to a known unrelated flake, and record the run ID. File each unresolved item as a tracked task with an assignee and next action. Hand back with residual risks named.
- **Exit:** handback.

## 7. Verification matrix

| Milestone | Command                                                                                         | Expected                             |
| --------- | ----------------------------------------------------------------------------------------------- | ------------------------------------ |
| M0        | `git diff --name-only 505520d8...HEAD`                                                          | only the plan and the reviewer skill |
| M0        | `jq -e '.suites' eval/registry.json`                                                            | exit 0                               |
| M1        | `git grep -c 'scan_entry_point' src/task/mod.rs`                                                | 12                                   |
| M1        | `jq -e . eval/registry.json`                                                                    | exit 0                               |
| M1        | `cargo test --locked --bin neurostrata-mcp --no-run`                                            | exit 0                               |
| M1        | `cargo test --locked --bin neurostrata-mcp task::tests -- --test-threads=1`                     | pass                                 |
| M2        | focused `data_bearing_initless_vector_paths...` test                                            | pass                                 |
| M2        | `mixed_model_data_bearing_store_still_refuses_recycle`                                          | pass, refusal observed               |
| M2        | `cargo test --locked --bin neurostrata-mcp store::ladybug::tests -- --test-threads=1`           | 0 failed                             |
| M3        | `gh pr checks 505 --repo Cognilogical/NeuroStrata`                                              | every required check pass            |
| M3        | `GATE_RECEIPT_REPO=Cognilogical/NeuroStrata bash scripts/gate-receipt.sh --pr 505`              | exit 0, zero outstanding             |
| M4A       | reconciliation record plus reviewer PASS                                                        | no code before the decision          |
| M4B       | `cargo check --offline --locked`                                                                | exit 0                               |
| M4B       | `git grep -c 'buffer_pool_mb' src/store/`                                                       | no match                             |
| M4C       | `cargo test --offline --locked --bin neurostrata-mcp store::ladybug::tests -- --test-threads=1` | 0 failed, at least 478 passed        |
| M4C       | `bash scripts/check-release-references.sh`                                                      | exit 0                               |
| M5        | `gh pr checks <n> --repo Cognilogical/NeuroStrata` for each PR                                  | required checks green                |

## 8. Order and stop conditions

Run milestones strictly in order: a milestone may start only after its predecessor has a PASS verdict. Do not run milestones in parallel worktrees — the order gate (check 8) and the shared `eval/registry.json` forbid concurrent starts, and parallel registry edits can drop one suite's registration. #485 runs last because its head decision comes first and its risk is highest.

Stop and hand back when: the reviewer returns HOLD or REJECT; RED or GREEN evidence is missing or not reproducible; the #485 head decision is unresolved; governed Cargo admission is held; a check fails outside the milestone with no evidence linking it to a known flake; or the only path forward needs unauthorized bypass, force-push, receipt authoring, or a dependency change.

## 9. Ledger

| Milestone | PR          | State                                       | RED                                       | GREEN                                               | Reviewer                                  | Next     |
| --------- | ----------- | ------------------------------------------- | ----------------------------------------- | --------------------------------------------------- | ----------------------------------------- | -------- |
| M0        | docs branch | PASS at `c165b3fd`                          | n/a                                       | scope, registry, and every checked literal verified | PASS on third dispatch                    | M1       |
| M1        | #455        | RED captured locally, exit 101              | `E0061` x3, funnel loss, invalid registry | not captured                                        | not dispatched (needs the reconciliation) | M2       |
| M2        | #457        | ready                                       | panic at 39317                            | not captured                                        | not dispatched                            | M3       |
| M3        | #505        | gate-receipt green at `51d19fa2`            | none current                              | partial                                             | not dispatched                            | M4A      |
| M4A       | #485        | evidence gathered, awaits user confirmation | head moved, file lost main content        | n/a                                                 | not dispatched                            | M4B      |
| M4B       | #485        | blocked on M4A                              | `E0599` x3, `E0609` x2                    | not captured                                        | not dispatched                            | M4C      |
| M4C       | #485        | blocked on M4B                              | not captured                              | not captured                                        | not dispatched                            | M5       |
| M5        | all         | blocked                                     | n/a                                       | n/a                                                 | not dispatched                            | handback |
