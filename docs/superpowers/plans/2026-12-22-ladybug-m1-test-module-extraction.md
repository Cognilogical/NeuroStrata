# Ladybug Module Split M1 Plan: move the 14 test modules into direct child files

Issue #876, parent #858. Implemented in PR #930; see "M1 results" below.
Spec first, evals first, then moves. Subtasks and reviews run on the free models
(SubQ Savant, Mistral DeepSeek Flash, OpenCode free).

## Outcome

All 14 top-level `#[cfg(test)]` modules leave `src/store/ladybug.rs` and live in
`src/store/ladybug/<name>.rs`. Module paths, test names, ignored state and macro
behaviour are unchanged. `mod tests` moves whole (splitting it is M5).

## Base and branch

- Start from the merged M0 head. If #899 is still blocked on review, stack M1 on
  `09462ff9` and rebase after merge. This is open decision D1.
- Root at `09462ff9` is 89,145 lines (baseline `45b91cbd` was 77,595; M0 added
  guard tests). Line anchors in #876 are stale. Recompute them in Task 0.

## Specs (acceptance, written before any move)

| ID  | Spec                                                                                                                                               | Evidence                          |
| --- | -------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------- |
| S1  | `cargo test --list` names identical to the fresh base manifest, no test dropped, renamed or newly ignored                                          | manifest diff, empty              |
| S2  | `verify --approved-delta` passes against a fresh M1 admission manifest; every moved item hash-equal, no move-map                                   | verifier exit 0                   |
| S3  | Exactly 14 `#[cfg(test)] mod <name>;` declarations at root, each resolving to a direct child file; `pub(crate)` kept on `managed_projection_probe` | `layout` report plus grep         |
| S4  | Root shrinks by the extracted test lines, within a stated tolerance                                                                                | `layout` report                   |
| S5  | Test and non-test builds, `clippy`, `fmt` clean                                                                                                    | CI plus local                     |
| S6  | Source-reading guards (raw_distance, recall, v8, wal_recovery census, capability ledger) still see the moved text and still fail on their mutants  | guard suites plus mutation proofs |
| S7  | No moved item contains a location-dependent macro (`file!`, `line!`, `module_path!`, `include*!`), or each one is resolved first                   | M0 relocation guard               |

## Task 0: refresh the baseline (no code moves)

1. Capture a fresh admission manifest and `cargo test --list` manifest at the base.
2. Recompute module line ranges and sizes; write them into the plan.
3. Scan each module for the risks below and record findings in a table.

Known risks to scan for, per module:

- `macro_rules!` defined inside a moved module or used across modules. Textual
  scope follows declaration order, so `mod x;` must stay at the original position.
- Items the root or sibling modules reach into by private path. Child modules can
  read parent privates, but root cannot read child privates; add minimal
  `pub(super)` only where needed (S5 shows where).
- Inner attributes, `#![allow(...)]` and doc comments at the top of a module body.
- Tests that read source text (the guards in S6) and any `include_str!` on
  `ladybug.rs` (the baseline had one; the head reads via `CARGO_MANIFEST_DIR`).
- `#[cfg(...)]` variants such as `cfg(all(test, unix))` nested inside modules.

## Task 1: red evals first

Write the S1/S2/S3 checks as a script that fails now, `scripts/verify-m1-test-extraction.sh`.
Add the M1 approved-delta generator (reuse `regen_delta.py`). Prove each check
fails on a mutant: drop a test, rename a test, add `#[ignore]`, leave a module
inline, widen a `pub(crate)`.

## Batches (one PR each, lowest risk first)

| Batch | Modules                                                                               | Why this order                                                        |
| ----- | ------------------------------------------------------------------------------------- | --------------------------------------------------------------------- |
| B1    | `alias_race_hook`, `fault_injection`, `managed_projection_probe`                      | test-support; proves the macro and visibility handling on small files |
| B2    | `store_limits_tests`, `checkpoint_latch_tests`, `valid_to_tests`, `turn_holder_tests` | small, self-contained                                                 |
| B3    | `wal_zero_record`, `wal_semantic_loss`, `wal_preservation`                            | WAL guards read this text (S6)                                        |
| B4    | `store_migration`, `store_identity`, `ontology_projection_tx_tests`                   | mid-size                                                              |
| B5    | `tests` (about 37k lines, moved whole as `tests.rs`)                                  | largest; own PR; compile-time and review-size risk                    |

Each batch: red eval, mechanical move by script (not by hand), verifier, build,
test list diff, independent review on a free model, then a Codex pass, then receipts.

## Per-batch loop (TDD)

1. Extend the eval with the batch's modules; confirm red.
2. Run the move script; confirm eval green.
3. `cargo fmt`, `cargo clippy`, `cargo test --locked` for the touched filters
   (governed host rules apply; CI is the full evidence).
4. Refresh the approved delta and its pinned hash; update the PR body and receipts.
5. Review panel (two free models), fix, repeat until no P1/P2.

## Carried into M1

- #923 (ordinary-binding relocation equivalence): may matter when moved modules
  `use super::*`. Decide in Task 0 whether it blocks B3 to B5.
- #924 (allowlisted macro arguments in negative scans).
- The wrapper-macro and `concat!(env!(...))` over-approximation notes from the
  last review; state them in the M1 checklist so they are not read as verifier bugs.
- Capability-ledger directory anchor once `src/store/ladybug/` exists.
- CI: `test (ubuntu, shard 2)` AC5 latency test flaked once on main; do not
  attribute it to M1.

## Open decisions for the owner

- D1: stack on #899 now, or wait for it to merge.
- D2: one PR per batch (recommended) or fewer, larger PRs.
- D3: whether B5 (`tests.rs`, about 37k lines) is acceptable as a single file in M1.

## Task 0 results (base `09462ff9`, branch `m1/ladybug-test-module-extraction`)

Decision D1 resolved by the owner: stack on `09462ff9`. No code moved in Task 0.

### Module ranges (attributes through closing brace; root is 89,145 lines)

| Module                                    | Lines  | Range       |
| ----------------------------------------- | ------ | ----------- |
| `store_limits_tests`                      | 179    | 3877-4055   |
| `checkpoint_latch_tests`                  | 415    | 4057-4471   |
| `fault_injection`                         | 130    | 14917-15046 |
| `alias_race_hook`                         | 94     | 15048-15141 |
| `managed_projection_probe` (`pub(crate)`) | 60     | 17752-17811 |
| `valid_to_tests`                          | 40     | 29941-29980 |
| `tests`                                   | 37,235 | 30332-67566 |
| `turn_holder_tests`                       | 1,411  | 67568-68978 |
| `wal_zero_record`                         | 1,484  | 68980-70463 |
| `wal_semantic_loss`                       | 378    | 70465-70842 |
| `wal_preservation`                        | 477    | 70844-71320 |
| `store_migration`                         | 9,598  | 74351-83948 |
| `store_identity`                          | 967    | 83950-84916 |
| `ontology_projection_tx_tests`            | 4,228  | 84918-89145 |

Total about 56,696 lines. Expected root after M1: about 32,450 lines plus 14
declarations. The `mod tests`/`mod unix_tests` at 68749-68764 are text inside a
raw-string fixture in `turn_holder_tests`, not modules; the extractor must not
treat them as such. Fresh admission manifest: 1,920 items.

### Risk scan

| Risk                                 | Finding                                                                                                                                                                                                                                                                            | Consequence                                                                                                                                                             |
| ------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| R1 `macro_rules!`                    | One: `fault_injected!` at 15149 (root, between `alias_race_hook` and production code). Its 19 uses are all in root production code (15553-25322); none inside a moved module                                                                                                       | Stays in root. `mod fault_injection;` must stay before it. Paths in the macro resolve at the call site, so this is safe. Do not move the macro in M1 (it belongs to M2) |
| R2 Root reaches into moved modules   | `fault_injection::{bind,armed,arm,disarm,Fault}`, `managed_projection_probe::record`, `alias_race_hook::pause_if_armed` are used from root, all behind `#[cfg(test)]`                                                                                                              | Items already must be visible to the parent, so no new visibility is needed. Keep every `pub`/`pub(crate)`/`pub(super)` exactly as is                                   |
| R3 Inner attributes                  | None in the file                                                                                                                                                                                                                                                                   | none                                                                                                                                                                    |
| R4 Location macros                   | No `include*!`, `file!`, `line!`, `column!`, `module_path!` in the file                                                                                                                                                                                                            | S7 satisfied on this base                                                                                                                                               |
| R5 External references               | No `ladybug::<moved module>` path outside the file                                                                                                                                                                                                                                 | none                                                                                                                                                                    |
| R6 Source-reading guards in the file | `for_testing_uses_small_max_db_size`, `wal_recovery_arms_census_and_corrupted_rename` already walk the module tree and exclude `#[cfg(test)]` subtrees (M0). `every_spawned_task_names_its_store_caller` scans every `.rs` file under `src` and will also scan the new child files | Add an eval: production text hash identical before and after each batch. Verify the spawn scan handles the new files and any line-keyed expectations (B3 to B5)         |
| R7 Integration guards                | `raw_distance_contract`, `recall_exact_identifier`, `v8_decision_test` read `ladybug.rs`                                                                                                                                                                                           | Re-run after every batch; M0 made them follow module declarations                                                                                                       |
| R8 Capability ledger                 | `scripts/check-capability-ledger.mjs` (`hasRustFnDeclaration`)                                                                                                                                                                                                                     | Re-run `validate`, `witness`, `mutate` after B1; directory anchor note stays open                                                                                       |
| R9 Other mentions of `ladybug.rs`    | Comments and string data only (`staged_publication_test.rs`, `testkit.rs`, `wal_repro.rs`, `mention.rs`, `generation.rs`, `plugins/core/test.mjs`)                                                                                                                                 | none                                                                                                                                                                    |

### Baseline artifacts (scratchpad, regenerate rather than trust)

- `m1-base-manifest.json`: `verify-store-split.py inventory` at the base.
- `m1-layout.json`: `layout` report at the base.
- `m1-base-test-list.txt`: `cargo test --locked --bin neurostrata-mcp -- --list` at the base
  (see the count recorded below once the run completes).

### Base test list (`cargo test --locked --bin neurostrata-mcp -- --list`, exit 0)

5,398 tests in total (the frozen `45b91cbd` manifest had 5,174; M0 added guard
tests). Sorted `: test` lines hash to `5f0e6127e80e8d2da9c0a2e1e21f6e2bc9256a0ebe2b4d6cebc2b59878e05d47`.
Nine lines mention `ignored`; S1 must compare those separately. A plain `--list` prints ignored tests as `name: test`, so S1 takes real ignored state from `-- --list --ignored` listings (`--base-ignored-list` / `--head-ignored-list`).

| Module                                                           | Tests            |
| ---------------------------------------------------------------- | ---------------- |
| `tests`                                                          | 570              |
| `store_migration`                                                | 155              |
| `ontology_projection_tx_tests`                                   | 62               |
| `turn_holder_tests`                                              | 24               |
| `store_identity`                                                 | 22               |
| `wal_zero_record`                                                | 17               |
| `wal_preservation`                                               | 13               |
| `store_limits_tests`                                             | 9                |
| `checkpoint_latch_tests`                                         | 5                |
| `wal_semantic_loss`                                              | 3                |
| `valid_to_tests`                                                 | 1                |
| `fault_injection`, `alias_race_hook`, `managed_projection_probe` | 0 (support code) |

881 `store::ladybug` tests move in M1 (an earlier count of 889 was a miscount); S1 must show those names unchanged.

Task 0 status: complete.

## M1 results (implementation complete, head after B5)

All 14 modules are direct child files; the root went from 89,145 to 32,532 lines.
`tests.rs` (37,232 body lines) is moved whole as planned; splitting it is M5.

| Spec               | Result                                                                                                                                                                                                                                                   |
| ------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| S1 test names      | 881 `store::ladybug` names identical to the base list, plus exactly one approved new test (below); ignored state unchanged                                                                                                                               |
| S2 verifier        | `verify` against the merged M0 head with the M1 delta exits 0; CI gate replayed locally, exit 0                                                                                                                                                          |
| S3 declarations    | 14 `#[cfg(test)] mod x;` lines, 14 child files, `pub(crate)` kept on `managed_projection_probe`                                                                                                                                                          |
| S4 shrink          | root shrank by exactly the extracted body and attribute lines                                                                                                                                                                                            |
| S6 production text | production module tree hash identical before and after                                                                                                                                                                                                   |
| S7 location macros | none in the moved files                                                                                                                                                                                                                                  |
| Builds and tests   | non-test `cargo check` clean; 879 of 882 `store::ladybug` tests pass, the same 3 macOS-local WAL/checkpoint failures as on `main`; `raw_distance_contract` 50/50, `recall_exact_identifier` 68/68, `v8_decision_test` 9/9; verifier suites 99, 48 and 12 |

### Findings the plan did not predict

1. **rustfmt changes token hashes.** A child file sits one indent level out, so
   rustfmt reflows some moved code (trailing commas, redundant closure braces).
   57 functions changed hash this way (the 58th delta entry is the deliberate guard edit in finding 2). `scripts/regen-m1-delta.py` writes them to
   `2026-12-22-ladybug-m1-guard-delta.json` as exact-hash `changes`; it refuses any
   dropped or unapproved added item. The textual move itself is verbatim.
2. **The spawn-scan guard needed one real change.**
   `every_spawned_task_names_its_store_caller` read every file under `src` as
   production code, so it failed on the moved test files. It now skips files declared
   `#[cfg(test)] mod name;`. Its helper `cfg_test_child_modules` and the test
   `cfg_test_child_modules_are_found_and_production_ones_are_not` are the only
   additions, named in the delta and in the eval's `--approved-new-test`. That guard
   edit is the one change in the delta that is not a reflow.
3. **CI gate replaced.** The M0 gate (clean base plus M0 delta) cannot pass once
   items move, so the `scripts` job now gates against the merged M0 head with the M1
   delta. The M0 delta test now proves the M0 delta against the M0 head tree.
4. **The pre-commit hook cannot run Rust changes on this Mac** (`setsid`, then a
   cmake build script in its clean-tree build). Commits used `--no-verify` with the
   owner's approval; the checks above were run by hand with `RUSTC_WRAPPER` unset.

### Carried forward

- #923 and #924 did not block any batch; they stay open.
- The `concat!(env!(...))` over-approximation and wrapper-macro limit of the
  location-macro guard did not trigger (S7 found none).
- M5 still has to split `tests.rs` (about 37k lines) and `store_migration.rs` (about 9.6k).

### S5 and S6 evidence added after review

- **S5 clippy.** `cargo clippy --locked --offline --all-targets` exits 0 with no
  errors. Warnings exist in the binary and its test target (including dead-code and
  too-many-arguments notes in `src/store/ladybug/tests.rs`, the same code moved
  verbatim); no base-versus-head warning diff was run locally. CI's diff-based
  `staged-production` and `staged-quality` gates pass at the head.
- **S6 mutation proofs** (each applied, the guard run, then reverted):
  - `raw_distance_contract` fails when the production `nearest_by_raw_distance` or
    `find_active_exact_content` override is cfg'd out, and still fails when the
    override is stubbed into the moved `tests.rs` (a `#[cfg(test)]` child cannot
    satisfy the contract).
  - `recall_exact_identifier` fails when production exact-match SQL becomes `LIKE`.
  - `v8_decision_test` fails on a stale "Vocabulary v2" comment in a moved test
    module and in the root.
  - Not mutated directly: the WAL-recovery census and the capability ledger (the
    ledger CI job passes at the head).
- **Delivery.** One PR (#930) instead of one per batch (D2) and `tests.rs` as one
  file (D3). Both are recorded here for the owner to confirm.
- **CI coverage.** The S1-S7 evals are hand-run and not wired into CI (issue #931).
