# Open-PR Remediation Roadmap (TDD, eval-first)

> **For agentic workers:** work one PR per worktree, one RED→GREEN pair per
> fix. Track every step as a NeuroStrata task, never a markdown checklist:
> create or claim it (`neurostrata_task_create` / `neurostrata_task_claim`),
> record its task id beside the step, note progress with
> `neurostrata_task_update`, and finish it with `neurostrata_task_complete`
> (which requires an extracted memory). The task gate must pass before each
> push.

**Goal:** Take the four open Cognilogical/NeuroStrata PRs (#505, #455, #485,
#457) from their current blocked state to merged on `main`, with each fix
proven RED before it is made GREEN and with a registered eval receipt for
every behavior that moves.

**Architecture:** #505 is process-only (no code). #455 and #485 are restore
jobs — a conflict resolution on each branch dropped `main` code, so the
"red" evidence is a compile failure and the fix is restoration, not new
design. #457 is the only behavioral change: the persisted embedding marker
refuses a pass-through recycle that its own test says must succeed, so it
starts with a semantics decision and a test matrix written before the code.

**Tech Stack:** Rust 2021, Cargo (offline, locked), governed `agent-safe`
dispatcher, `eval/registry.json` + `agent-safe scripts/remediation-eval.sh`
receipts, NeuroStrata task tools (`neurostrata_task_*`) for tracking,
GitHub Actions (ubuntu/macos/windows builds), Node plugin suites (untouched
by this plan).

---

## Global Constraints

- Worktrees: `~/Git-SCM/ns-wt/{505-governs,455-outbox,485-quarantine,457-marker}`
  plus one `integration` worktree for cross-PR ordering. Never work in
  `~/Git-SCM/NeuroStrata` or another task's worktree.
- Tracking is NeuroStrata tasks only (AGENTS.md): `neurostrata_task_create` /
  `neurostrata_task_claim` before a step, `neurostrata_task_update` notes as
  it moves, `neurostrata_task_complete` at the end. No markdown checklists,
  TodoWrite, or `bd` tracking.
- Rust and eval commands go through the governed launcher:
  `~/.local/bin/agent-safe cargo check --locked --all-targets`,
  `~/.local/bin/agent-safe cargo test --locked --bin neurostrata-mcp <filter>`,
  and `~/.local/bin/agent-safe scripts/remediation-eval.sh <suite> --receipt …`.
  Never run the eval script bare: its `cargo` invocations stay under admission
  + watchdog controls only when launched through `agent-safe`.
  Admission (`agent-safe --status` = PASS) and watchdog `NORMAL` are required
  before each heavy run; a `STORAGE_GROWTH_RATE` WARNING means wait.
- Offline test linking needs the cached ONNX Runtime dylib, exported so the
  child `agent-safe cargo` inherits it:
  `export ORT_LIB_LOCATION=/Volumes/Build/rust/targets/agents/ns-467-governed-verify_-202159d7d26b7246/debug`
  and `export ORT_PREFER_DYNAMIC_LINK=1` (or prefix every Cargo invocation
  with both assignments; unexported shell variables do not reach the child).
- Commit tracked changes before running evals: `remediation-eval.sh` exits 3
  on a dirty tracked tree, and `EVAL_ALLOW_DIRTY=1` receipts `HEAD` rather
  than the changes. Receipts must come from the clean updated head.
- Merge order is serialized by CI: do not start the next PR until the
  post-merge `main` push run for the previous one is `success`.
- No dependency installation, no `Cargo.lock` churn, no branch force-push.
- `neurostrata-mcp` is absent on this host, so the pre-push task gate does not
  run; every push records that gap in the PR comment.
- Evidence for every step: command, exit code, test counts, CI job URL,
  eval receipt path. No merge on "looks green".

## Baseline evidence (2026-12-06)

| PR | Head | Behind `main` | Failure |
| --- | --- | --- | --- |
| #505 | `a946783b` | 10 | none; all 9 threads resolved; checks green; one approval missing |
| #455 | `049b8d25` | 3 | E0061 ×3: `store_new_task` takes 8 args, tests pass 9 (`src/task/mod.rs:18505,18573,18682`) |
| #485 | `9ebe75a9` | 3 | E0599 ×3 missing `LadybugStore` methods + E0609 ×2 `StorageHygieneConfig.buffer_pool_mb` (`src/server.rs:3810,2748,2989`, `src/store/ladybug.rs:2050,2054`) |
| #457 | `28d9c7f9` | 3 | `store::ladybug::tests::data_bearing_initless_vector_paths_refuse_and_unbound_recycle_passes` panics `ladybug.rs:39317` — expects recycle success, gets marker refusal (`BGESmallENV15` vs `GTEBaseENV15`) |

Local baselines (governed `agent-safe`, worktree `ns-wt/460-lexical`, warm
target dir, 2026-12-06) reproduce the CI evidence:

- **#455 @ `049b8d25`** — `cargo check --locked --all-targets` exit 101:
  E0061 ×3 at `src/task/mod.rs:18505,18573,18682`, definition at `617`.
- **#485 @ `9ebe75a9`** — `cargo check --locked --all-targets` exit 101:
  E0599 ×2 per method (`server.rs:3810,2748,2989`, dyn and concrete store)
  plus E0609 `buffer_pool_mb` at `store/ladybug.rs:2050` and `2054`.
- **#457 @ `28d9c7f9`** — targeted test exit 101:
  `data_bearing_initless_vector_paths_refuse_and_unbound_recycle_passes`
  panics at `ladybug.rs:39317` with the marker refusal
  (`BGESmallENV15` vs `GTEBaseENV15`); 3713 filtered out.
- **#505 @ `a946783b`** — no compile or test baseline to reproduce; green
  already, approval only.

Root causes, verified by ancestry checks:

- **#455:** `main`'s `store_new_task` carries a 9th `surface: &str` and the
  #411/#449 `scan_task_row_payload` refusal; the branch's merge kept the old
  8-arg body while its tests already pass 9 args.
- **#485:** base `4d372786` has `search_with_code_ast`,
  `embedding_distances`, `memories_for_file_forms_without_bridges` (#495) and
  the `buffer_pool_mb` legacy-key handling; the branch's `ladybug.rs` lost
  them while `server.rs` still calls them.
- **#457:** the branch teaches the store to persist an embedding marker and
  refuses mismatches on every vector path, including a stored-vector recycle
  that must not embed anything.
- **#505:** all review threads resolved with dispositions; #516 filed for the
  mesh-row migration follow-up; only `APPROVED` is missing.

## Order and conflict surface

Merge order: **#505 → #455 → #485 → #457**.

| PR | Files | Order rationale |
| --- | --- | --- |
| #505 | `src/store/ladybug.rs`, `src/parser/generation.rs`, `src/events/subscribers/post_ingest_normalize.rs` | review-only; shrinking `ladybug.rs` first |
| #455 | `src/task/mod.rs`, `src/events/` | disjoint from `ladybug.rs`; fastest restore |
| #485 | `src/store/ladybug.rs`, `src/config.rs` | must land before #457's `ladybug.rs` work |
| #457 | `src/store/ladybug.rs`, `src/model_choice.rs` | needs a semantics ruling before code |

## Task 1 — #505: update, re-run, approve

Task record `T1` ("#505: update, re-run, approve"): create it with
`neurostrata_task_create` or claim it with `neurostrata_task_claim`, then
record the returned id in this heading. Each step below tracks `T1`.

1. `[T1]` Merge `cognilogical/main` into `fix/governs-plain-paths`; confirm no
   conflict (`src/store/ladybug.rs` is the only hot file).
2. `[T1]` Commit any tracked changes from the merge so evals see a clean head.
3. `[T1]` Re-run `agent-safe scripts/remediation-eval.sh paths-main-hygiene
   --receipt …` and `agent-safe scripts/remediation-eval.sh
   namespace-id-validation`; attach both receipts.
   `namespace-id-validation` prints JSON but writes no receipt artifact:
   capture stdout to a file (e.g. `receipts/505/namespace-id-validation.json`)
   and attach that file.
4. `[T1]` `agent-safe cargo check --locked --all-targets` on the updated head.
5. `[T1]` Request approval citing the thread dispositions and #516; on
   approval, merge with a merge commit.
6. `[T1]` Confirm the post-merge `main` push run is `success` before starting
   #455, then complete `T1` with `neurostrata_task_complete`.

## Task 2 — #455: restore `store_new_task`, prove outbox behavior

Task record `T2` ("#455: restore store_new_task and prove outbox behavior"):
create or claim it and record the returned id here. Each step tracks `T2`.

1. `[T2]` RED (compile): `agent-safe cargo check --locked --all-targets`
   reproduces E0061 ×3 in `src/task/mod.rs` tests. Record this compile failure
   as the RED evidence; the behavioral test cannot run while the test target
   does not compile.
2. `[T2]` GREEN (compile): restore `main`'s `store_new_task` (surface arg +
   scan gate) and reconcile every caller in the branch; keep the tests'
   `"test_follow_up"` argument.
3. `[T2]` RED (behavior, only after the compile blockers are resolved):
   write/extend a test that a staged follow-up still gets a collision-free id
   and that `scan_task_row_payload` refuses a secret on the task surface; run
   it and record the failure before changing the behavior it exposes. If it
   passes on the restored build, strengthen it until it actually proves the
   refusal and the id guarantee.
4. `[T2]` Register `event-outbox` in `eval/registry.json` (ack/prefix/retry
   tests, `ignored: 0`), run it after the behavior change, and attach its
   receipt before merge.
5. `[T2]` Prove the restored task-surface scanner with a `task::` or
   `store-write-turn` receipt (they exercise `store_new_task` /
   `scan_task_row_payload`); `secret-precision` does not, so keep it only as
   the generic secret-path receipt. Commit tracked changes first so both
   receipts come from the clean head.
6. `[T2]` Full gates: check-all-targets, `events::`, `task::`,
   `store-write-turn`, `event-outbox`, `secret-precision` receipts; 3-OS CI;
   approval; merge.
7. `[T2]` Confirm the post-merge `main` push run is `success` before starting
   #485, then complete `T2` with `neurostrata_task_complete`.

## Task 3 — #485: restore dropped store impls

Task record `T3` ("#485: restore dropped store impls"): create or claim it
and record the returned id here. Each step tracks `T3`.

1. `[T3]` RED (compile): `agent-safe cargo check --locked --all-targets`
   reproduces the 5 errors at the file/line list above. This E0599/E0609
   failure is the pre-restoration RED evidence.
2. `[T3]` RED (behavior) on a buildable comparison revision: run the #495
   context tests and `store-open-migration` at `4d372786` (or a clean
   worktree of it) and record which fail there. The branch cannot run them
   before the missing `LadybugStore` methods are restored (E0599 blocks the
   build), so branch-side behavioral checks happen after restoration.
3. `[T3]` GREEN: restore the three `LadybugStore` methods and
   `buffer_pool_mb` handling from `4d372786`, reconciled with the PR's
   quarantine and legacy-alias changes. Diff against the base, do not
   hand-patch.
4. `[T3]` Add a thin regression test that calls each restored method through
   its public surface, so a later bad merge fails a test and not only a
   build.
5. `[T3]` Re-run the #495 context tests and `store-open-migration` on the
   restored branch; commit tracked changes first, then attach receipts.
6. `[T3]` Receipts: `store-open-migration`; `namespace-id-validation` via
   the governed eval script (capture its stdout JSON as an attachable
   artifact); `store-size-cap` for the legacy `buffer_pool_mb` config handling
   (if no suite covers that test, register it in an eval suite and require
   it).
7. `[T3]` Cargo test gate, not a receipt: full `store::ladybug::tests::` run
   (379 at `4d372786`) via `agent-safe cargo test --locked --bin
   neurostrata-mcp store::ladybug::tests::`. It is a Cargo filter, not a
   registered eval suite, so `remediation-eval.sh` would return "unknown
   suite".
8. `[T3]` 3-OS CI; approval; merge; confirm the post-merge `main` push run is
   `success` before starting #457; complete `T3` with
   `neurostrata_task_complete`.

## Task 4 — #457: decide, then fix the marker scope

Task record `T4` ("#457: marker semantics decision and fix"): create or
claim it and record the returned id here. Each step tracks `T4`.

1. `[T4]` **Decision gate (blocking):** confirm that a store-read vector
   recycled under a changed configured model must succeed (the branch's test
   name and `main` behavior say yes) and that refusal applies only where this
   process embeds or serves. Record the ruling on the PR before code. If the
   ruling goes the other way, amend the test and the operator-facing message
   instead.
2. `[T4]` RED: write the semantics matrix before touching code —
   (a) chat/embed under mismatch refuses, (b) init-less vector search
   refuses, (c) stored-read recycle under changed config succeeds,
   (d) marker is persisted on init and reported on mismatch.
3. `[T4]` GREEN: scope the marker check to embed/serve paths; leave the
   persisted marker authoritative for search.
4. `[T4]` Register the matrix as an `embedding-marker` eval suite (or extend
   `store-open-migration`), `ignored: 0`; run it after the behavior change and
   attach its receipt before merge.
5. `[T4]` Extend `lexical-visibility` to assert
   `embedding_identity_refusal_message` on a mismatch (it currently only reads
   it), run it, and attach the receipt. `secret-precision` is not a stand-in
   for this refusal path.
6. `[T4]` Cargo test gate, not a receipt: `store::ladybug::tests::` via
   `agent-safe cargo test --locked --bin neurostrata-mcp
   store::ladybug::tests::`.
7. `[T4]` 3-OS CI; approval; merge; confirm the post-merge `main` push run is
   `success`; complete `T4` with `neurostrata_task_complete`.

## Task 5 — Final verification

Task record `T5` ("final verification across #505/#455/#485/#457"): create
or claim it and record the returned id here. Each step tracks `T5`.

1. `[T5]` Every merged PR: branch up to date, no open threads, approval on the
   final head, required checks green, eval receipts attached.
2. `[T5]` Post-merge `main` push runs are `success` after each PR; re-run the
   four suites on `main` and attach the receipts.
3. `[T5]` #516, #534, #535, #536 remain open and independent; no work folded
   in.
4. `[T5]` Complete `T5` with `neurostrata_task_complete`.

## Risks

- #485's dropped block may exceed the 5 reported errors; budget two restore
  iterations and diff against `4d372786` rather than reconstructing by hand.
- #485's behavioral baseline comes from the buildable `4d372786`, not the
  branch; re-run the same tests after restoration or the comparison proves
  nothing.
- #455's behavioral RED can run only after the E0061 restore; until then the
  compile failure is the RED evidence. If the behavioral test passes on the
  restored build, strengthen it before claiming a RED→GREEN pair.
- #455's restoration can re-break outbox tests written against the 8-arg
  shape; run `events::` locally before pushing and require the new
  `event-outbox` receipt.
- Dirty-tree receipts are invalid: `remediation-eval.sh` exits 3 on tracked
  changes, and `EVAL_ALLOW_DIRTY=1` receipts `HEAD` instead of the changes.
- #457's ruling may change docs and the refusal message; do not start code
  before the ruling, and extend `lexical-visibility` so its receipt proves
  the message rather than only reading it.
- #505's 10-commit gap makes a stale approval worthless; update first.
- Known noise: Windows plugin symlink test, skipped `Proof` check, watchdog
  growth WARNINGs.
