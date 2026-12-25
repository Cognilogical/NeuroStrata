# M4.1 plan: split the VectorStore impl

> **For agentic workers:** one stage at a time, in order. Steps use checkbox syntax.

**Spec:** `docs/superpowers/specs/2026-12-24-ladybug-m41-vector-store-split-design.md` (#1009).

**Constraints:** local Cargo only through `agent-safe`, one heavy build at a time; long governed runs are launched detached; one push when the stages are done; merges are the owner's.

## Stage 0: entry and re-measure

- [ ] M4 eval suites and required CI are green on its final head; receipts posted.
- [ ] Re-measure the eleven methods on that head. Stop if a method is new, gone, or grew past a target file's budget.
- [ ] Check open PRs that touch `vector_store.rs`.

## Stage 1: evals before moves

- [ ] Write `scripts/test_verify_store_extraction.py` with fixture trees: one passing case and every rejection in the spec's E2 list. Run it; it fails because the tool is missing.
- [ ] Write `scripts/verify-store-extraction.py` (`verify` and `ci` modes), reusing the scanner and tokenizer in `verify-store-split.py`. Run until E2 passes.
- [ ] Add the CI step beside the move gate, with its test.
- [ ] Add suite `vector-store-split` to `eval/registry.json` with these tests, then run it green on the base:
  - `a_staging_marker_appearing_after_alias_resolution_keeps_the_scoped_id`
  - `a_fresh_staging_marker_keeps_the_generation_scoped_requested_id`
  - `a_marker_clear_failure_after_a_rolled_back_publication_recovers_cleanly`
  - `an_atomic_rollback_commit_failure_leaves_recovery_to_finish_forward`
  - `abort_restores_the_pointer_before_deleting_rows`
  - `an_abort_counter_failure_keeps_the_staging_marker_and_protects_live_rows`
  - `process_crash_during_publication_recovers_old_or_committed_generation` and `process_crash_during_non_cas_publication_recovers_old_or_committed_generation` (register all eight by full path, `--exact`, `ignored: 0`)
- [ ] Write one fault patch per hook (table below) and record each named test failing on the base.

Exit: E2 and E4 green; every E5 patch proven.

## Stages 2 to 7: extractions

| Stage     | Methods                                 | File            | Hooks to prove again                                                                                                                                                                |
| --------- | --------------------------------------- | --------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 2 (pilot) | `export_graph`                          | `export.rs`     | none                                                                                                                                                                                |
| 3         | `relink_edges`, `rebind_declared_edges` | `relink.rs`     | none; record the covering tests and one behaviour fault each                                                                                                                        |
| 4         | the four generation methods             | `generation.rs` | the six barrier sites (`staged` and `postcommit` twice, `precommit`, `after-flip`); `AtomicRollbackCommit`; `MarkerClearAfterRollback`; `AbortPointerRestore`; `AbortCounterRecord` |
| 5         | `delete`, `relocate`                    | `mutate.rs`     | none; record the covering tests and one behaviour fault each                                                                                                                        |
| 6         | `init`                                  | `init.rs`       | none; one behaviour fault in schema setup                                                                                                                                           |
| 7         | `upsert`                                | `upsert.rs`     | alias race pause; `StagingMarkerAfterAliasMatch`                                                                                                                                    |

Every stage, in this order:

- [ ] Add the stage's methods to the extraction map. Run E1; it fails because the helpers do not exist (red).
- [ ] Move the bodies, write the delegations, add `mod` and `use` items. No other edit.
- [ ] Run E1 (green), E3 on the new file, E7 and `rustfmt --check`.
- [ ] Governed `cargo check --offline --locked --all-targets`, then suite E4.
- [ ] Apply the stage's fault patches; each named test fails.
- [ ] Record the moved `tracing` and `#[track_caller]` sites.
- [ ] Commit: `refactor(store): extract <methods> from the VectorStore impl (#1009)`.

A red E1 after the move means the move is wrong. Do not edit the map to fit.

Stage 7 also removes the 5,200-line exception from the spec, `verify-store-split.py`, its test and the CI size step, which gains the files under `vector_store/`.

## Patches, commits and the exception removal

- Fault patches are archived as `docs/superpowers/plans/2026-12-24-ladybug-m41-fault-<hook>.patch`. Each is proven on the base, then regenerated against the child file in the stage that moves its method.
- Stage 1 ends with a commit; `remediation-eval.sh` refuses a dirty tree, so suite E4 runs on that commit.
- Stage 7 edits together: both specs, `scripts/verify-store-split.py`, `scripts/test_verify_store_split.py` (exception and CI-command assertions), `docs/superpowers/plans/2026-12-20-ladybug-eval-contract.json` and `.github/workflows/ci.yml`; then run `bash scripts/test-verify-store-split.sh`.

## Close

- [ ] On the final clean head: E1, E3, E6, E7, every E5 patch, the existing store suites.
- [ ] Production-only build has no warning in changed files.
- [ ] Independent review, including two gate faults the reviewer chooses.
- [ ] One push, one PR, CI green, test lists identical to the base.
- [ ] Receipt on #1009; owner merges; verify the merged tree; close #1009.

## Risks and rollback

- A source guard that reads method bodies in `vector_store.rs` may fail after a move. Fix the guard in its own commit with a mutation proof; never weaken it.
- `upsert.rs` is the closest to 2,000 lines after imports. Re-measure in stage 0.
- Rollback is reverting the stage commits, newest first. No data or schema changes.
