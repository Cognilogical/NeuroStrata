# Ladybug module split design and baseline contract

## Metadata

- Date: 2026-12-20
- Issues: #858, milestone M0, sub-issue #873
- Branch: `refactor/issue-858-ladybug-split` (base `main` `45b91cbd16069b11cb723de87dffb5e02c0c6165`)
- Status: design/spec and baseline contract
- Scope: behavior-preserving split of `src/store/ladybug.rs` into focused modules under `src/store/ladybug/`

## Problem

`src/store/ladybug.rs` is a single 77,595-line, 3,232,918-byte module at the baseline commit. It contains production store logic and 811 test declarations. `mod tests` alone is 27,004 lines (lines 29,825-56,828) with 505 test declarations. The file has 134 `#[cfg(test)]` sites, 70 commits in the 30 days ending at the baseline, and 17 of 32 `eval/registry.json` suites reference 172 unique `store::ladybug::*` paths.

Source-reading checks and behavior-sensitive attributes are coupled to this layout: `include_str!("ladybug.rs")` at line 50,714, `for_testing_uses_small_max_db_size` at line 40,284, `tests/raw_distance_contract.rs`, `tests/recall_exact_identifier.rs`, `tests/vocabulary/v8_decision_test.rs`, the `ontology_catalog_project` anchor in `docs/capabilities.json`, 8 `#[track_caller]` attributes (plus one comment mention at line 9,059), 24 `Location::caller()` calls, 12 `use super::*` imports, and 12 inherent `impl LadybugStore` blocks. A move must account for each contract before editing code.

## Goals

1. Keep `src/store/ladybug.rs` as the module root and place focused child modules under `src/store/ladybug/`.
2. Preserve observable behavior, SQL, schema, error text, diagnostics, test identities, public/crate paths, and existing source guards.
3. Make items, ownership, visibility, dependencies, and evidence traceable through a complete manifest.
4. Reduce merge-conflict blast radius and file size while recording guardrail evidence.
5. Use red-first tests/checks, mechanical equivalence proofs, and pre-registered evaluation criteria for every move.

## Non-goals

- No behavior, SQL, schema, error-text, diagnostic-location, cfg, feature, dependency, or test-outcome changes in mechanical moves, except the M4 diagnostic changes listed under Amendments (M4).
- No split of `search_inner_with_prefilter` (lines 410-1,937, 1,528 lines) or `impl VectorStore for LadybugStore` (lines 20,555-25,539, 4,985 lines) in the first move program. `vector_store.rs` is an approved exception. Amended for M4: the `impl VectorStore` block moves whole into `vector_store.rs` and its body is not split; see Amendments (M4). M4.1 (#1009) later split the method bodies into `vector_store/` and removed the exception.
- No `include!`-based splitting and no dual `ladybug.rs`/`ladybug/mod.rs` layout.
- No compile-time improvement claim. Compile time is a regression guard only.
- No context-burden reduction claim without a pre-registered measurement task set.

## Target layout

Keep the root file path `src/store/ladybug.rs` so existing module paths remain stable. Child modules are direct children resolved to `src/store/ladybug/<name>.rs`, except `migration`, amended by D2 below (`migration.rs` plus `migration/*.rs`):

| File                                                       | Responsibility                                                                                 |
| ---------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `src/store/ladybug.rs`                                     | Root: shared imports, declarations, `LadybugStore` core state, explicit re-exports, module map |
| `src/store/ladybug/search.rs`                              | Search helpers, search types, search methods; prefilter body stays whole                       |
| `src/store/ladybug/lexical.rs`                             | Lexical rows, hydration, revalidation and paged lexical search (added in M4)                   |
| `src/store/ladybug/turn.rs`                                | `StoreCaller`, turn holders, wait/annotation, `StoreBusy`, `BusyRetry`                         |
| `src/store/ladybug/limits.rs`                              | Store limits, cap lock, byte estimates, write/migration/queue budgets                          |
| `src/store/ladybug/checkpoint.rs`                          | `CheckpointLatch`, checkpoint run helpers                                                      |
| `src/store/ladybug/wal_recovery.rs`                        | WAL preflight, preserve, quarantine, recovery arms, recovery entry                             |
| `src/store/ladybug/identity.rs`                            | Store identity marker, row-identity audits, adoption/first-write/unknown stamps                |
| `src/store/ladybug/migration/`                             | Schema, namespace, legacy-ID, rebuild, and publication submodules                              |
| `src/store/ladybug/vector_store.rs`                        | Whole `impl VectorStore for LadybugStore`                                                      |
| `src/store/ladybug/graph_read.rs`, `files.rs`, `intake.rs` | Read trait impls and file recall/census/graph helpers                                          |
| `src/store/ladybug/<name>.rs`                              | Test modules moved directly as children, preserving module paths                               |

No child module may use `include!` to pull text from another file. The root file must not become a second compatibility monolith; it holds declarations, shared core types, and explicit re-exports only.

## Contracts

| ID                          | Contract                                                                                                                                                                                             | Evidence                                                                  |
| --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- |
| C1 API paths                | Existing `crate::store::ladybug::*` and `src/store/mod.rs` paths/signatures/visibility remain valid; every visibility delta has a named consumer                                                     | Compile-time visibility/API probe; manifest diff                          |
| C2 Item conservation        | Every module, struct, enum, trait impl, inherent impl block, const/static, task-local, macro, function, and test item appears once with the same normalized token hash or an approved move-map entry | Mechanical verifier and mutation fixture tests                            |
| C3 State conservation       | One definition per static, task-local, lock, atomic, and state holder; struct field order and drop behavior unchanged                                                                                | Manifest single-definition checks; compile/tests                          |
| C4 Behavior and diagnostics | SQL, schema, ranking, errors, lock order, cancellation, async order, `#[track_caller]`, and `Location::caller()` output are unchanged unless explicitly approved                                     | Existing tests, location/diagnostic guards, manifest hashes               |
| C5 Test identity            | Test manifests match unless a rename map is approved; zero ignored tests; zero-match filters fail                                                                                                    | `cargo test --list` / `cargo nextest list`, `scripts/remediation-eval.sh` |
| C6 Source guards            | Source-reading tests, `include_str!` census, capability anchor, and eval registry paths keep assertion strength across the module tree                                                               | Retargeted guards with mutation proofs                                    |
| C7 Cfg and dependencies     | No new dependency, feature, `#[allow]`, cfg boundary drift, or production dependence on test-only modules                                                                                            | Cfg probe; dependency diff                                                |
| C8 Layout and size          | No unapproved file exceeds its budget; root target <=500 lines; there is no large-item exception (removed in M4.1)                                                                                   | Layout/size guard with negative controls                                  |
| C9 Guardrails               | Every structural assertion and size guard fails for its intended reason on a fixture                                                                                                                 | Mutation fixtures; negative-control logs                                  |
| C10 Evaluation              | Baselines are frozen; code acceptance and refactor outcome are separate; receipts carry commit, commands, and outcomes                                                                               | Baseline receipt; per-slice evaluation receipts                           |

## Test identity and source contracts

Moving existing top-level `#[cfg(test)] mod name` items into direct child files (`src/store/ladybug/name.rs`) preserves `crate::store::ladybug::name` and test names. Splitting `mod tests` into nested topic modules changes full test paths and requires:

1. An owner-approved `docs/superpowers/plans/2026-12-20-ladybug-test-rename-map.json` mapping old path to new path.
2. Atomic updates to `eval/registry.json` expected test names/commands for all affected suites.
3. Updates to hardcoded test-name references and source guards.
4. Re-baselined `scripts/remediation-eval.sh` receipts with zero ignored tests.

Source-coupled checks migrate first, in #875, with mutation proofs. They must scan the approved module tree, fail on empty targets, and preserve the original assertion strength.

## Amendments (M3)

- **D2 — `migration.rs` plus `migration/*.rs`.** `migration` is the child module `src/store/ladybug/migration.rs`, and its submodules are `src/store/ladybug/migration/<file>.rs` (no `mod.rs`, matching the root). Inside `migration.rs` every child is declared with a plain `mod <file>;` (no visibility, attribute or doc comment) and re-exported with `use self::<file>::…`; a declaration's visibility or attribute is hashed into every item the child declares through the scanner's declared context, so any change there reads as changed moved items. Files that moved code import another moved item through the ladybug root (`use super::X` in `identity.rs`, `use crate::store::ladybug::X` in `migration/*.rs`), never through a sibling path. This amends the target layout's direct-children rule.
- **D13 — `#[cfg(test)] pub use` for three existing `pub` items.** The root re-exports `STORE_IDENTITY_ID` and `STORE_IDENTITY_MARKER_VERSION` as `#[cfg(test)] pub use self::identity::…;` and `ColumnInfo` as `#[cfg(test)] pub use self::migration::…;` because only tests consume them and a binary crate warns on an unused production re-export. Those paths therefore resolve at `crate::store::ladybug::X` only in test builds. This is an accepted exception to C1, following the M2a precedent, and the test-build probe names them in the test configuration.

### Source-guard list

The guards recorded in the frozen baseline artifact keep their assertion strength across the module tree:

- `tests/raw_distance_contract.rs`: `exact_identifier_source_paths_exist`, `ladybug_store_overrides_contract_methods`.
- `tests/recall_exact_identifier.rs`: `raw_distance_lane_source_carries_the_semantic_contract`, `exact_match_predicates_match_exactly_and_nothing_else`.
- `tests/vocabulary/v8_decision_test.rs`: `vocabulary_version_and_tool_summaries_are_consistent`.
- Source anchors: `production_ladybug_source_from_tree` and `read_ladybug_module_tree` (which replaced `include_str!("ladybug.rs")`), `for_testing_uses_small_max_db_size`.
- Capability anchor: `docs/capabilities.json` `ontology_catalog_project` (its anchor is the `src/store/ladybug` directory).
- Source-guard walkers in `src/store/ladybug/tests.rs`, `tests/raw_distance_contract.rs` and `tests/recall_exact_identifier.rs` resolve `mod` declarations from the root into nested directories and reject orphans; `tests/vocabulary/v8_decision_test.rs` (with its deep-nesting fixture) reads every `.rs` file under `ladybug/` without resolving declarations. They already recurse into nested production directories; `migration/` is the first nested production directory and `migration.rs` holds no `#[cfg(test)] mod` because the spawn guard treats a test-gated child of a production module other than the root as production code.

## Amendments (M4)

The plan is `docs/superpowers/plans/2026-12-24-ladybug-m4-search-vector-read-plan.md`; the owner approved its decisions on 2026-12-24.

- **Search in two files (D-M4-1).** `search.rs` and `lexical.rs`. `lexical.rs` may import from `search.rs` through the root; `search.rs` never imports from `lexical.rs`.
- **`vector_store.rs` limit (D-M4-5).** The limit is a fixed 5,200 lines, up from 4,985. This edits a threshold after measuring: the block was 5,084 lines when the limit was amended, and the growth predates M4. The baseline artifact keeps 4,985 as a record of the old tree. The block moves whole and its body is not split. M4.1 (#1009) removed the exception: the trait impl now delegates to files under `vector_store/`, and every file obeys the 2,000-line limit.
- **Root rewrites before the moves.** Inside the vector store block, `crate::store::ladybug::KnownIds::new` becomes `KnownIds::new`, and `alias_race_hook::pause_if_armed` becomes `pause_if_armed` with a root `#[cfg(test)] use self::alias_race_hook::pause_if_armed;`. They land in their own PR, never inside a move.
- **Test-only imports.** A child file reaches a test-only root item through `#[cfg(test)] use super::…`; the item is declared in, or re-exported by, the root under `#[cfg(test)]`.
- **Diagnostic changes (D-M4-7).** In moved code, `tracing` targets gain the module name, and the direct `std::panic::Location::caller()` call in `export_database` reports `vector_store.rs`. No `#[track_caller]` attribute moves. No existing test checks moved diagnostic output, so each PR lists its affected sites.
- **What stays in the root for #886.** Everything the M4 plan's scope table does not name, notably the mixed `impl LadybugStore` blocks, `impl AsAny`, `zero_vector_str`, `materialize_stub_file_node`, `retire_replaced_stubs`, `READ_TURNS_BUSY` with its test lock, and the statics declared inside macros (`SEARCH_PAUSE`, `TURN_WAIT`, `LEXICAL_PUBLISH_AFTER_HYDRATION`, `BRIDGE_ENRICHMENT_TEST_ACTIVE`). The test-only types `FormScanCounts`, `FormScanClock` and `TestCleanupDir`, the test modules and `tests.rs` belong to #885. The migration and identity methods in the core `impl LadybugStore` stay until M5b moves that block whole to `lifecycle.rs`, under #886.

## Baseline artifacts

Baseline artifacts live under `docs/superpowers/plans/`:

- `2026-12-20-ladybug-module-split-baseline.json`: schema, baseline commit, source metrics, test declaration summary, path/reference counts, source-guard list, structural marker counts, commands, and evidence status.
- Manifest/move-map artifacts are generated by the mechanical verifier in #874; baseline values are frozen before the first move.
- Test execution inventories come from authoritative `cargo nextest list` / `cargo test --list` runs in the approved execution workflow; static discovery counts are not substituted for execution manifests.

## Approval and rollout gates

- G0 Spec: owner and independent reviewer approve this spec, baseline receipt, layout, invariants, and evaluation contract before any production move.
- G1 Guardrails: red-first verifier and structural controls are merged and mutation-proven; source guards are retargeted before moving their targets.
- G2 Slice admission: one dependency cluster, complete manifest/move map, live PR coordination lock, and rollback order exist.
- G3 Slice merge: independent review of manifest diff, compile probes, test manifests, eval receipts, and rollback.
- G4 Acceptance: clean-head CI, affected eval receipts, size/layout guards, and final refactor-outcome report complete.

Each slice is one PR, independently green and revertible. Dependent slices revert first. The program may stop after any accepted slice with a consistent tree.

## Evaluation contract

Code acceptance per slice: normalized item hash equality (or approved map), compile-time API/visibility probe, test manifest parity, zero ignored tests, mutation-proven source guards, `cargo fmt --all` followed by `git diff --exit-code`, required CI checks, and `scripts/remediation-eval.sh` for affected suites.

Refactor outcome after slices: root and module line/byte budgets, test file sizes, manifest coverage, guard mutation catch rate, changed files/lines per PR, and a fixed historical merge-conflict replay. These are measured against frozen baselines; thresholds cannot be edited after seeing results, with one owner-approved exception recorded under Amendments (M4). Context-burden reduction remains unclaimed unless a later pre-registered measurement exists.

Anti-gaming: baseline artifacts from clean base, immutable hashes, no threshold/name edits to pass, negative controls, root plus child scanning, no comment-only checks, and separate behavior-test verdicts from refactor metrics.

## Local verification constraints

Use repository-approved execution paths for Rust tests/evals. Do not silently fall back to ungoverned raw Cargo or weaken hooks. Script-level guardrail tests are runnable with the repository Node/Python tools without compiling Rust; Rust evidence is attached from the approved CI/workflow receipts.
