# Open-PR Remediation Roadmap (TDD, eval-first)

> **For agentic workers:** work one PR per worktree, one RED→GREEN pair per
> fix. Steps use checkbox (`- [ ]`) syntax for tracking.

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
dispatcher, `eval/registry.json` + `scripts/remediation-eval.sh` receipts,
GitHub Actions (ubuntu/macos/windows builds), Node plugin suites (untouched
by this plan).

---

## Global Constraints

- Worktrees: `~/Git-SCM/ns-wt/{505-governs,455-outbox,485-quarantine,457-marker}`
  plus one `integration` worktree for cross-PR ordering. Never work in
  `~/Git-SCM/NeuroStrata` or another task's worktree.
- Rust commands go through the governed launcher:
  `~/.local/bin/agent-safe cargo check --locked --all-targets` and
  `~/.local/bin/agent-safe cargo test --locked --bin neurostrata-mcp <filter>`.
  Admission (`agent-safe --status` = PASS) and watchdog `NORMAL` are required
  before each heavy run; a `STORAGE_GROWTH_RATE` WARNING means wait.
- Offline test linking needs the cached ONNX Runtime dylib:
  `ORT_LIB_LOCATION=/Volumes/Build/rust/targets/agents/ns-467-governed-verify_-202159d7d26b7246/debug`
  `ORT_PREFER_DYNAMIC_LINK=1`.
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

- [ ] Merge `cognilogical/main` into `fix/governs-plain-paths`; confirm no
      conflict (`src/store/ladybug.rs` is the only hot file).
- [ ] Re-run `scripts/remediation-eval.sh paths-main-hygiene --receipt …` and
      `namespace-id-validation`; attach both receipts to the PR.
- [ ] `agent-safe cargo check --locked --all-targets` on the updated head.
- [ ] Request approval citing the thread dispositions and #516; on approval,
      merge with a merge commit.
- [ ] Confirm the post-merge `main` push run is `success` before starting #455.

## Task 2 — #455: restore `store_new_task`, prove outbox behavior

- [ ] RED: `agent-safe cargo check --locked --all-targets` reproduces E0061 ×3
      in `src/task/mod.rs` tests.
- [ ] RED (behavior): write/extend a test that a staged follow-up still gets a
      collision-free id and that `scan_task_row_payload` refuses a secret on
      the task surface — run it; it cannot pass before the 9-arg body exists.
- [ ] GREEN: restore `main`'s `store_new_task` (surface arg + scan gate) and
      reconcile every caller in the branch; keep the tests' `"test_follow_up"`
      argument.
- [ ] Register `event-outbox` in `eval/registry.json` (ack/prefix/retry tests,
      `ignored: 0`) and run `secret-precision` to prove the restored scanner.
- [ ] Full gates: check-all-targets, `events::`, `task::`, `store-write-turn`,
      `secret-precision` receipts; 3-OS CI; approval; merge.

## Task 3 — #485: restore dropped store impls

- [ ] RED: `agent-safe cargo check --locked --all-targets` reproduces the 5
      errors at the file/line list above.
- [ ] RED (behavior): run the #495 context tests and
      `store-open-migration`; record which fail before restoration.
- [ ] GREEN: restore the three `LadybugStore` methods and `buffer_pool_mb`
      handling from `4d372786`, reconciled with the PR's quarantine and
      legacy-alias changes. Diff against the base, do not hand-patch.
- [ ] Add a thin regression test that calls each restored method through its
      public surface, so a later bad merge fails a test and not only a build.
- [ ] Receipts: `store-open-migration`, `namespace-id-validation`,
      `store::ladybug::tests::` (379 at `4d372786`); 3-OS CI; approval; merge.

## Task 4 — #457: decide, then fix the marker scope

- [ ] **Decision gate (blocking):** confirm that a store-read vector recycled
      under a changed configured model must succeed (the branch's test name and
      `main` behavior say yes) and that refusal applies only where this process
      embeds or serves. Record the ruling on the PR before code. If the ruling
      goes the other way, amend the test and the operator-facing message
      instead.
- [ ] RED: write the semantics matrix before touching code —
      (a) chat/embed under mismatch refuses, (b) init-less vector search
      refuses, (c) stored-read recycle under changed config succeeds,
      (d) marker is persisted on init and reported on mismatch.
- [ ] GREEN: scope the marker check to embed/serve paths; leave the persisted
      marker authoritative for search.
- [ ] Register the matrix as an `embedding-marker` eval suite (or extend
      `store-open-migration`), `ignored: 0`; re-run `lexical-visibility`
      because it reads `embedding_identity_refusal_message`.
- [ ] Full gates: `store::ladybug::tests::`, 3-OS CI, approval, merge.

## Task 5 — Final verification

- [ ] Every merged PR: branch up to date, no open threads, approval on the
      final head, required checks green, eval receipts attached.
- [ ] Post-merge `main` push runs are `success`; re-run the four suites on
      `main` and attach the receipts.
- [ ] #516, #534, #535, #536 remain open and independent; no work folded in.

## Risks

- #485's dropped block may exceed the 5 reported errors; budget two restore
  iterations and diff against `4d372786` rather than reconstructing by hand.
- #455's restoration can re-break outbox tests written against the 8-arg shape;
  run `events::` locally before pushing.
- #457's ruling may change docs and the refusal message; do not start code
  before the ruling.
- #505's 10-commit gap makes a stale approval worthless; update first.
- Known noise: Windows plugin symlink test, skipped `Proof` check, watchdog
  growth WARNINGs.
