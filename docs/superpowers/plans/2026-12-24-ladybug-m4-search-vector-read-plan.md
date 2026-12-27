# Ladybug module split, M4 plan: search, read traits and the vector store

> **For agentic workers:** REQUIRED SUB-SKILL: use superpowers:subagent-driven-development or superpowers:executing-plans, one slice at a time. Steps use checkbox syntax.

**Goal:** move the search (#882), vector store (#883) and read-trait (#884) code out of `src/store/ladybug.rs` without changing behaviour.

**Architecture:** mechanical moves of whole top-level items into direct child files, using `scripts/move-store-items.py`, proved by `scripts/verify-store-move.py`. Everything that is not a move (tool change, tests, path rewrite, spec or gate change) lands in its own PR, never inside a move PR.

**Tech stack:** Rust (compiled in CI), Python 3 move tools, GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-20-ladybug-module-split-design.md`. Parent #858.

**Status:** through a three-reviewer panel and an independent review (approved with changes, applied). Nothing is built. **The owner approved the recommended option of every decision in section 8 on 2026-12-24.**

## Global constraints

- Only whole top-level items move. An `impl` block is never split.
- No change to SQL, schema, ranking, errors, lock order, cancellation or existing test names.
- Visibility widens only where a named consumer needs it. Production child files use explicit imports: no `use super::*`, no `#[cfg(test)] mod`, no `#[path]`.
- A move into a file that held items at base is refused by the gate, so each file lands whole.
- Local Cargo only for the governed runs that D-M4-9 approves. Every merge is the owner's.
- No spec or gate edit starts before section 8 is approved.

## 0. Basis and confidence

- Measured on `main` `0a745526`: `src/store/ladybug.rs` is 23,639 lines. All 273 root items other than `use` and `mod` have the same scanner hash as on `3fc18fc0`; M3 removed 178 and added none. **Every slice re-measures**, including every line number quoted here.
- Open PRs touching `ladybug.rs` at that measurement: #938.
- Two reviewers rehearsed moves on scratch copies (before rustfmt): intake 574 lines, graph read about 1,390, files about 1,510, search about 1,890, lexical 509, vector store 5,088 with three imports. `search.rs` has little headroom; re-measure it with the real config and rustfmt. The move gate and `layout --enforce-cycles` passed for the vector store with the P0b rewrites simulated.
- Nothing has been compiled. Visibility, imports and consumers can still be wrong.
- `layout --enforce` already fails on `main` (root, `tests.rs`, `store_migration.rs`, `ontology_projection_tx_tests.rs`). CI runs only `--enforce-cycles`.

## 1. Scope

| Slice | Issue | New file                  | Contents                                                                                                                                                                   |
| ----- | ----- | ------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| P0a   | all   | none                      | tool, gate and spec changes                                                                                                                                                |
| P0b   | #883  | none                      | two textual rewrites in the root                                                                                                                                           |
| T     | all   | none                      | new tests and one strengthened guard                                                                                                                                       |
| M4a   | #884  | `intake.rs`               | the `IntakeStore` impl                                                                                                                                                     |
| M4b   | #884  | `graph_read.rs`           | `TaskStore`, `OntologyStore`, `GraphRead` impls; related traversal; `is_active_id`; the `resolve_canonical_file_seed_id` block; the AST neighbourhood block                |
| M4c   | #884  | `files.rs`                | file-form recall and bridge enrichment block; census types and functions; graph-hit and fallback functions; bridge counter statics and functions; the `census_reads` block |
| M4d   | #882  | `search.rs`, `lexical.rs` | see the partition below                                                                                                                                                    |
| M4e   | #883  | `vector_store.rs`         | the whole `impl VectorStore` block                                                                                                                                         |
| P1    | #883  | none                      | add `--require-all` to the CI size check                                                                                                                                   |

**M4d partition.** `lexical.rs` may import from `search.rs` through the root; `search.rs` never imports from `lexical.rs`. A shared item placed in `lexical.rs` makes a module cycle that the tool refuses.

- `search.rs`: scoring and prefilter helpers, `SearchRowFilter`, `payload_of_row`, `rows_by_id`, `legacy_alias_for_read`, `recheck_rows`, `STRUCTURAL_MEMORY_TYPES`, `SOURCE_RANK_GAIN`, `FEEDBACK_RANK_GAIN`, `is_archived`, `is_registry_row`, `is_mesh_conflicting`, `TantivyLexicalRequest`, `HybridDomainSearchRequest`, the other request and page types, `search_inner`, `search_inner_with_prefilter`.
- `lexical.rs`: lexical rows, hydration, revalidation, `search_lexical_paged` and the lexical-only constants.

`graph_read.rs` takes `is_active_id` and no shared helper. It reaches shared helpers, including `rows_by_id`, through the root, so M4d's re-export keeps that import valid.

## 2. What M4 leaves in the root

About 12,500 lines remain, against a 500-line target. **Everything section 1 does not name stays in the root and belongs to #886**, including `KnownIds` with its helpers and the edge, vault and provenance helpers. The table lists the notable cases.

| Left behind                                                                                                               | Why                                         | Owner                            |
| ------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------- | -------------------------------- |
| Mixed `impl LadybugStore` with lexical, search, metrics and export methods (about 1,100 lines) and the other mixed blocks | cannot be split                             | #886, into new files             |
| `impl AsAny`                                                                                                              | named by no issue                           | #886                             |
| `zero_vector_str`, `materialize_stub_file_node`, `retire_replaced_stubs`                                                  | used only by the vector store               | #886 (D-M4-3)                    |
| `READ_TURNS_BUSY` and its test lock                                                                                       | written by a root method                    | #886                             |
| `SEARCH_PAUSE`, `TURN_WAIT`, `LEXICAL_PUBLISH_AFTER_HYDRATION`, `BRIDGE_ENRICHMENT_TEST_ACTIVE`                           | declared inside macros the tool cannot move | stay in the root                 |
| `FormScanCounts`, `FormScanClock`, `TestCleanupDir`                                                                       | test-only types                             | #885                             |
| Test modules and `tests.rs`                                                                                               | out of scope                                | #885                             |
| Migration and identity methods in the core `impl LadybugStore`                                                            | that block is not split                     | M5b (`lifecycle.rs`), under #886 |

**Handoff to #885 and #886:** each slice receipt lists the root re-exports it added, including test-only ones, and the files it froze. #886 cannot add methods to `search.rs`, `lexical.rs` or `vector_store.rs`.

## 3. Milestones, entry and exit

`P0a → P0b → T → M4a → M4b → M4c → M4d → M4e → P1`. One PR in flight at a time, each branched from `main`. **A milestone starts only when its entry holds, and is done only when every exit item holds.** Exit evidence goes in its receipt.

**Every milestone, entry:** for P0a, `main` with section 8 approved; for every later one, the previous milestone's exit holds, including its posted receipt and post-merge tree check. The CI run on the base commit succeeded apart from the report-only test jobs and D-M4-8, and `gh pr list` shows which open PRs touch `ladybug.rs`. **Every milestone, exit:** CI on the PR head succeeds on the same terms; an independent reviewer's verdict, linked in the receipt, has no open finding; the owner merges; the receipt is posted on the slice's issue (P0a, T and P1 on #858).

| Milestone                | Extra entry                                  | Exit: command or artifact, and expected result                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| ------------------------ | -------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **P0a** tool, gate, spec | section 8 approved                           | `bash scripts/test-verify-store-split.sh`, `python3 scripts/test_move_store_items.py` and `python3 scripts/test_verify_store_move.py` pass, and each new behaviour was first seen to fail; on the PR head the section 4 `--only` command exits 0 and the same command with `--require-all` exits 1; `git diff <base>..HEAD` shows 5,200 in the verifier, eval contract and pinning test, the spec amendments and the new `ci.yml` step with the cycle step kept; `gh issue view 882 883 884` shows the amended text |
| **P0b** root rewrites    | P0a                                          | the receipt holds the `layout --enforce-cycles` command and output, refused before and accepted after; `git diff --exit-code <base>..HEAD -- src/store/ladybug_api_probe.rs` exits 0                                                                                                                                                                                                                                                                                                                                |
| **T** tests and guard    | P0b                                          | the `disposition`, non-CAS barrier and `CONTAINS` faults, each on a draft PR from the T head, **fail** the new test or guard, which passes on the T head; `nextest-list.txt` gains exactly the two new names and `nextest-ignored-list.txt` is identical                                                                                                                                                                                                                                                            |
| **M4a** intake           | T; its two section 5 faults caught           | section 6 steps 1 to 11 for `intake.rs`; `task::intake::tests` passes with a non-zero count                                                                                                                                                                                                                                                                                                                                                                                                                         |
| **M4b** graph read       | its section 5 fault caught                   | section 6 steps 1 to 11 for `graph_read.rs`                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| **M4c** files            | its section 5 fault caught                   | section 6 steps 1 to 11 for `files.rs`; `BRIDGE_ENRICHMENT_TEST_ACTIVE` still in the root                                                                                                                                                                                                                                                                                                                                                                                                                           |
| **M4d** search           | its section 5 fault caught                   | section 6 steps 1 to 11 for `search.rs` and `lexical.rs`; `layout --enforce-cycles` exits 0; both files within 2,000 lines                                                                                                                                                                                                                                                                                                                                                                                          |
| **M4e** vector store     | its four section 5 faults caught; P0b merged | section 6 steps 1 to 11 for `vector_store.rs`, within 5,200 lines                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| **P1** closeout          | M4e                                          | `--require-all` in `ci.yml` and passing; all nine criteria in section 7 checked and recorded on #858; issues closed per section 7                                                                                                                                                                                                                                                                                                                                                                                   |

The first two T fault runs are the section 5 runs for those rows: they happen before T merges, and their patches and run URLs go into the M4a and M4e receipts. The other fault runs happen after T merges and before the slice they guard. `CONTAINS` is a T-only check.

## 4. Preparation

### P0a: tool, gate and spec (one PR)

- [ ] `move-store-items.py`: add the import form `pub_crate_use` with tests. `search_lexical_paged` and `revalidate_lexical_snapshot_page` are `pub(crate)` and used by `server.rs` and `ladybug_api_probe.rs`, so `pub use` cannot re-export them.
- [ ] `verify-store-split.py`: add `layout --only <path>...` and `--require-all`. `--only` checks the size of the named files and nothing else, against `load_layout_config` including its `exceptions`, and **exits 1 on any violation by itself**. A missing named file is skipped unless `--require-all` is given; a missing required file is reported on stderr with exit 1, adding no new report rule. Refused, exit 1: `--require-all` without `--only`, `--only` with `--enforce` or `--enforce-cycles`, a path outside `src/store/ladybug/`, a duplicate, `..` or a symlink. Fixtures assert exit codes for each case, and `vector_store.rs` passing at 5,200 and failing at 5,201.
- [ ] Set the `vector_store.rs` limit (D-M4-5): `DEFAULT_LAYOUT_CONFIG` in `verify-store-split.py`, the eval contract exception with a dated note recording the owner's approval, and in `test_verify_store_split.py` `EXPECTED_EVAL_CONTRACT`, the default-exception assertion and the 4985/4986 fixtures (5200/5201). No second config file. **Do not edit** the `4985` in `2026-12-20-ladybug-module-split-baseline.json`: it records the old tree and a test recomputes it.
- [ ] `ci.yml`: keep the `layout --root . --enforce-cycles` step and add a step, `shell: bash`, running `python3 scripts/verify-store-split.py layout --root . --only src/store/ladybug/{intake,graph_read,files,search,lexical,vector_store}.rs`. Extend `test_ci_workflow_runs_store_split_verifier_and_move_gate` to assert both commands.
- [ ] Spec: add `lexical.rs` to the target layout; amend the non-goal bans on diagnostic-location changes and on splitting `impl VectorStore` (the block moves whole; its body is not split), C8's `cannot grow` (now a fixed 5,200, current block 5,084, growth predates M4) and the evaluation section's threshold rule (this approved exception); add an "Amendments (M4)" section with the section 2 leftovers, the P0b rewrites, the test-only import chain and the D-M4-7 changes.
- [ ] Amend the text of #882, #883 and #884 (D-M4-2).

### P0b: root rewrites (one PR)

- [ ] Change the two `crate::store::ladybug::KnownIds::new` calls in the vector store block to `KnownIds::new`.
- [ ] Change `alias_race_hook::pause_if_armed(…)` there to `pause_if_armed(…)`, with root `#[cfg(test)] use self::alias_race_hook::pause_if_armed;`.
- [ ] Proof: on a scratch copy with the block moved, `layout --enforce-cycles` refuses the full path before the rewrite and accepts the tree after.
- [ ] No move map exists here. The checks are CI, that proof and `git diff --check`.

### T: tests and guard (one PR)

- [ ] `task::intake::tests::list_candidates_filters_on_disposition`: create two candidates, dismiss one, list with `review_state: None` and `disposition: Some(Pending)`, assert `count == total == 1`. It must not send a `review_state` filter, which would hide the fault.
- [ ] `store::ladybug::tests::process_crash_during_non_cas_publication_recovers_old_or_committed_generation`: a child-process test like the CAS one, for the `staged` and `postcommit` barriers in `publish_generation`. A child that exits instead of stopping at the barrier fails the test.
- [ ] Strengthen `check_raw_distance_semantic_contract` in `tests/recall_exact_identifier.rs` to require the equality predicate inside the `find_active_exact_content` item. Today a second copy of `AND m.content = '{}'` in the root satisfies it. Update `valid_lane_source()` and the mutation and `cfg(test)` fixtures to carry an item of that name, keeping their expected errors. Red first: a non-`LIKE` change to the predicate (for example `CONTAINS`) passes before and fails after.

## 5. Faults, before the moves

Each runs on a throwaway draft PR against unmoved code, is archived as `docs/superpowers/plans/<date>-ladybug-m4-fault-*.patch`, and is cancelled once the target shard fails. A surviving fault blocks the slice. No waiver.

| Before | Fault                                                                  | Test that must fail                                                                                    |
| ------ | ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| M4a    | drop the `review_state` predicate in `list_candidates`                 | `task::intake::tests::handle_intake_round_trips_receipts_candidates_and_pagination`                    |
| M4a    | drop the `disposition` predicate                                       | `task::intake::tests::list_candidates_filters_on_disposition`                                          |
| M4b    | stop `fetch_related_subgraph` after one hop                            | `store::ladybug::tests::related_cuts_a_hub_where_the_list_scan_cut_it`                                 |
| M4c    | remove the per-form cap in `rank_and_cap_file_form`                    | `store::ladybug::tests::memories_for_file_forms_matches_per_form_candidate_caps`                       |
| M4d    | reverse the tie-break in `push_bounded_score`                          | `store::ladybug::tests::bounded_prefilter_pins_tie_break_across_input_orders`                          |
| M4e    | change the predicate in `find_active_exact_content` from `=` to `LIKE` | target `recall_exact_identifier`, test `raw_distance_lane_source_carries_the_semantic_contract`        |
| M4e    | remove the `AtomicRollbackCommit` fault branch                         | `store::ladybug::store_migration::an_atomic_rollback_commit_failure_leaves_recovery_to_finish_forward` |
| M4e    | remove a CAS publication barrier call                                  | `store::ladybug::tests::process_crash_during_publication_recovers_old_or_committed_generation`         |
| M4e    | remove a non-CAS publication barrier call                              | `store::ladybug::tests::process_crash_during_non_cas_publication_recovers_old_or_committed_generation` |

Run each target test by exact name (`-- --exact`) and require `1 passed` in the output: `cargo test` exits 0 when a filter matches nothing. The integration test needs `--test recall_exact_identifier`. The search `=`/`LIKE` mutation that #882 asks for is the M4e row, because that predicate moves with the vector store.

## 6. Per-slice steps (M4a to M4e)

- [ ] 1. Re-read the inventory; fix the item list, consumers and line numbers. List every private method of a moved inherent `impl` that is called from another file.
- [ ] 2. Write the move config: items, visibility, `members`, the root re-export form for every moved item, and each child file's imports.
- [ ] 3. Run `python3 scripts/move-store-items.py --base <unmoved tree> --root <scratch copy> --config <move config> --move-map <map> --delta <delta> --visibility <visibility> --rustfmt`.
- [ ] 4. Red first: `python3 scripts/verify-store-move.py verify --base <unmoved tree> --root <unmoved tree> --move-map <map> --delta <delta> --visibility <visibility>` must exit non-zero with `missing item`; the same command with `--root <moved tree>` must pass. Do not use `ci` mode for this: with uncommitted artifacts it prints `no store slice in this change` and exits 0.
- [ ] 5. Apply. Commit the move map, delta and visibility files with their SHA-256s.
- [ ] 6. Gates: `python3 scripts/test_move_store_items.py`, `python3 scripts/test_verify_store_move.py`, `python3 scripts/verify-store-move.py ci --base-ref <base>`, `python3 scripts/verify-store-split.py layout --root . --enforce-cycles`, the P0a size command, `node scripts/check-capability-ledger.mjs validate`, `git diff --check`, `git diff --exit-code <base> -- src/store/ladybug_api_probe.rs`.
- [ ] 7. A reviewer who did not write the slice picks two gate faults and confirms the gate rejects both: change one SQL or string literal; and remove one test-only branch or, where the slice has none (M4a, M4b), add one unlisted item.
- [ ] 8. CI green, including `fmt (cargo fmt)` and `build (windows-latest)`, which are not required checks.
- [ ] 9. `gh run download <base run> -n nextest-test-lists -D <dir>/base` and the same for the PR head run into `<dir>/head`; `diff -r <dir>/base <dir>/head` is empty.
- [ ] 10. Eval suites (section 7) on the clean head commit, each receipt passing; after merge, `git rev-parse <merge>^{tree}` equals that head's tree.
- [ ] 11. Independent review, then the receipt on the issue, under these headings: Base and head; Artifact hashes; Red run; Green run; Gate output; Gate faults; Behaviour faults (patch file and run URL); Test-list diff; Suite receipts; CI run; Diagnostic sites; Re-exports and frozen files; Open PRs; Rollback.

**Known import and visibility traps**

- `use async_trait::async_trait;` is needed for the `TaskStore`, `OntologyStore` and `VectorStore` impls. `IntakeStore` and `GraphRead` use the qualified attribute.
- Any child calling `.row_result()` needs `use super::RowResult;`.
- Trait methods need the trait in scope in production builds: `use crate::traits::VectorStore;` in `lexical.rs` (`take_lexical_row` calls `store.get`), `graph_read.rs` and `vector_store.rs`; `use crate::traits::{GraphRead, VectorStore};` in `files.rs`.
- `lexical.rs` needs `#[cfg(test)] use super::LEXICAL_PUBLISH_AFTER_HYDRATION;`.
- `search.rs` needs `#[cfg(test)] use super::SEARCH_PAUSE;`.
- `vector_store.rs` also needs explicit imports for every root helper it calls, including `KnownIds`; its full file is estimated at under 5,170 lines. Measure it at step 1 of M4e.
- `files.rs` needs `#[cfg(test)] use super::BRIDGE_ENRICHMENT_TEST_ACTIVE;` and `#[cfg(test)] use super::FormScanCounts;`.
- `vector_store.rs` needs `#[cfg(test)] use super::{fault_injection, pause_if_armed, publication_phase_barrier};` (`fault_injected!` expands to a `fault_injection` path that a text search misses).
- Tests call `bound_neighbor_metadata`, `enrich_conceptual_bridges` and `raw_memories_for_single_form`, which are private today: list each in `members`. Private free helpers that get a root re-export need `pub(super)`.

**Lessons from M3**

- No stacked PRs: M3b's stack was squash-merged branch into branch, so none of its code reached `main` until all four slices were re-submitted.
- A hosted macOS runner may never be assigned (D-M4-8).
- Post each receipt as its slice merges.

If `main` changes `ladybug.rs` before a slice merges, regenerate the move from the new base instead of resolving conflicts by hand.

**Diagnostic effects (D-M4-7).** In moved code, `tracing` targets gain the module name, and the direct `std::panic::Location::caller()` in `export_database` reports `vector_store.rs`. No `#[track_caller]` attribute moves. **No existing test checks moved diagnostic output**, so each PR lists its affected sites for the owner to accept. The moved code has no platform `cfg`; `raw_memories_for_forms` has a `cfg(not(test))` branch that CI compiles and no test runs.

## 7. Test plan and acceptance criteria

**Eval suites, every move slice.** A per-slice table proved wrong in review: whole-module filters run moved code from many suites. Each slice therefore runs every suite that reaches the store:

`ingest-hardening`, `lexical-generation`, `lexical-visibility`, `hygiene-repair`, `metadata-owner`, `ingest-correctness`, `generation-retention`, `recall-census-boundary`, `store-open-migration`, `wal-zero-record`, `checkpoint-latch`, `recovery-provenance`, `backup-no-open`, `paths-main-hygiene`, `store-size-cap`, `store-write-turn`, `store-test-strength`, `namespace-id-validation`.

Run each with `scripts/remediation-eval.sh --suite <suite> --receipt <file>` through the governed Cargo launcher (D-M4-9); CI shards run one process per test, and `remediation-evals` does not run these suites' tests. M4a also runs `cargo test --locked --bin neurostrata-mcp task::intake::tests -- --test-threads=1`, which no suite covers, and records the passed count, which must not be zero. This list is authoritative for M4; step 1 checks `eval/registry.json` for new ones. The eval contract's 17-suite `affected_eval_suites` baseline is not edited. Run time is unmeasured.

**Source-reading guards, every slice:** `raw_distance_contract::ladybug_store_overrides_contract_methods`, `raw_distance_contract::exact_identifier_source_paths_exist`, `recall_exact_identifier::raw_distance_lane_source_carries_the_semantic_contract`, `recall_exact_identifier::exact_match_predicates_match_exactly_and_nothing_else`, `v8_decision_test::vocabulary_version_and_tool_summaries_are_consistent`, `store::ladybug::tests::for_testing_uses_small_max_db_size`, `store::ladybug::tests::wal_recovery_arms_census_and_corrupted_rename`, `store::ladybug::turn_holder_tests::every_spawned_task_names_its_store_caller`.

**M4 is done when all of these hold on `main`:**

1. After `python3 scripts/verify-store-split.py inventory --root . --out inv.json`, every item listed in the committed M4 move maps has its target file in `inv.json`, and no other file holds an item of that name.
2. Each of M4a to M4e has a receipt with every step 11 heading filled, a red run that exited non-zero and two gate faults that were rejected.
3. In the same `inv.json`, the only `impl` whose key contains `VectorStore for LadybugStore` outside test files is in `src/store/ladybug/vector_store.rs`, and the only `fn` named `search_inner_with_prefilter` is in `src/store/ladybug/search.rs`.
4. The P1 size command passes with `--require-all`.
5. Both test lists after M4e are identical to those of the commit M4a branched from.
6. Every section 5 fault was caught, with its patch committed and its run URL in the receipt.
7. `git diff --exit-code <M4a base>..HEAD -- src/store/ladybug_api_probe.rs` exits 0 and the test build compiles.
8. Every section 7 suite has a passing receipt on the M4e PR head, and `git rev-parse` shows the merge commit has the same tree as that head.
9. On the P1 merge commit every CI job succeeded except the report-only test jobs; D-M4-8 covers every `macos-15` job, including `staged-quality (macos bash 3.2)`.

**Issue closure.** #882 and #884 close only after their amended text (D-M4-2) is met. #883 closes after P1, against its amended budget.

## 8. Decisions (approved 2026-12-24)

Every recommendation below is approved, including the amendment of the frozen eval contract in D-M4-5(a) and the governed local Cargo runs in D-M4-9. Merging stays a separate instruction.

| ID      | Question and options                                                                                                                                                                                                                                                                                                                                                                                                    | Recommendation                                                                                                             |
| ------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- |
| D-M4-1  | Search code is about 2,400 lines, over the 2,000 limit: two files, or one file with an exception?                                                                                                                                                                                                                                                                                                                       | Two files.                                                                                                                 |
| D-M4-2  | Amend #882 (two files; its `=`/`LIKE` mutation is proven in M4e), #883 (new budget) and #884 (section 2 leftovers, owned by #886)? Without this, closing them overstates what was done.                                                                                                                                                                                                                                 | Yes, in P0a.                                                                                                               |
| D-M4-3  | Three write helpers used only by the vector store: stay in the root, or move with it and grow the over-limit file?                                                                                                                                                                                                                                                                                                      | Stay.                                                                                                                      |
| D-M4-4  | Enforce size limits in CI for the new files only, or for everything (which fails today)?                                                                                                                                                                                                                                                                                                                                | New files only.                                                                                                            |
| D-M4-5  | The vector store block is 5,084 lines; the limit is 4,985 and the eval contract forbids moving a threshold after measuring. (a) Amend the limit now, before any move, to a fixed 5,200 in the verifier, the frozen eval contract and its pinning test, plus spec and #883 text explaining that the growth predates M4; (b) defer M4e until a separate change shrinks the block; (c) stop after M4d and leave #883 open. | (a). It edits a frozen contract knowing the size, so it is your call; (b) is the strict reading and adds a refactor to M4. |
| D-M4-6  | AST neighbourhood block (about 730 lines) in `graph_read.rs` or `files.rs`?                                                                                                                                                                                                                                                                                                                                             | `graph_read.rs`; `files.rs` would pass 2,000.                                                                              |
| D-M4-7  | Accept the diagnostic changes in section 6, which no test guards?                                                                                                                                                                                                                                                                                                                                                       | Yes, with the per-PR site list.                                                                                            |
| D-M4-8  | The `macos-15` jobs are not required and often get no runner. If they have not run on the final commit after one rerun: wait, or accept a governed local macOS build of that commit?                                                                                                                                                                                                                                    | Accept the local build, recorded in the receipt.                                                                           |
| D-M4-9  | Approve governed local Cargo for the section 7 suites on each slice? The alternative is a new gating CI job, added in P0a.                                                                                                                                                                                                                                                                                              | Approve once, up front.                                                                                                    |
| D-M4-10 | Mutation and fuzz tests outside M4, as for M3?                                                                                                                                                                                                                                                                                                                                                                          | Yes; track under #994.                                                                                                     |

## 9. Cost, risks and rollback

- **CI cost:** nine PRs (P0a, P0b, T, M4a to M4e, P1) plus ten throwaway fault runs, on a runner queue that is already slow.
- **Compile misses:** import tables are search-derived; expect fix rounds.
- **Gate or tool defects:** M3 found several; a fix lands separately with a test.
- **Rollback:** revert slice merges in reverse order, keeping marker files; no data or schema change.

## 9. Amendment: two pull requests and local fault runs (owner direction, 2026-12-24)

CI time is the limiting cost of M4, and the owner asked for one pull request per milestone as far as possible. This amends sections 3, 5 and 6.

- **Two pull requests remain after P0a.** The first holds P0b and T. The second holds M4a to M4e and P1. T cannot share a pull request with a move: the move gate accepts only `mod` and `use` additions.
- **One cumulative move map for the second pull request**, regenerated from its base as each slice is added, because the gate refuses a change with more than one move-map marker. Red run, gate faults, test-list diff, eval suites and independent review apply once, to the final head. Each slice still gets its own commit and its own section in the receipt.
- **Section 5 fault runs are local**, under the governed Cargo launcher, replacing the throwaway draft pull requests. The patch files are still committed, and the receipt records the command, exit status and failing test in place of the run URL.
