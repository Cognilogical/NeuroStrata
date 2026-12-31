# File taxonomy and layout

Where source and test files go, how big they may be, and how to decide before creating one.
Read this before adding a file or moving code.

## 1. Rules

1. A file's path says what it is about: domain, then area, then topic. Split a file when it holds two topics,
   even a small one. Do not split by size alone.
2. Aim to keep files below 2,000 lines, and plan a topic split before a file gets there.
3. 4,500 lines is the hard ceiling. No new file reaches it, and no change pushes a file across it.
4. Where CI already enforces a lower limit, that limit applies. The store layout guard uses 2,000 for the files
   it is told to check.
5. Tests use the same area names as production code.

Limits count physical lines of hand-written code, comments included. Generated and vendored files are exempt.

CI checks the 4,500-line ceiling and the per-file caps across the repository
(`scripts/verify-source-size.py`); the 2,000-line aim is left to authors and reviewers.
Section 6 lists the files that were over the earlier 3,000-line ceiling.

## 2. Taxonomy

| Level     | Meaning                                 | Path                                         | Example                         |
| --------- | --------------------------------------- | -------------------------------------------- | ------------------------------- |
| Domain    | A subsystem with its own public surface | `src/<domain>.rs` + `src/<domain>/`          | `src/store/ladybug.rs`          |
| Area      | One capability inside the domain        | `<domain>/<area>.rs` + `<area>/`             | `ladybug/identity.rs`           |
| Topic     | One concern inside the area             | `<domain>/<area>/<topic>.rs`                 | `ladybug/identity/gate.rs`      |
| Test area | Tests of one area                       | `<domain>/tests/<area>.rs` + `tests/<area>/` | `tests/identity/first_write.rs` |

- An area that needs no topics is one file, `<area>.rs`.
- Once an area has a folder, `<area>.rs` holds only `mod` and `use` lines. Otherwise parent and child import each other.
- Stop at topic level: no folders inside an area folder.
- Names are `snake_case` nouns for the concern. Not allowed: `mod.rs`, `include!`, `#[path]`, `util`, `misc`,
  `common` for production code, `part2`, or a number suffix.
- Test helpers used by one area live in that area (`tests/<area>/support.rs`); helpers used by several live in
  `tests/common/`.
- When one `tests/<area>/support.rs` would pass the line limit, the area's helpers live in named topic files
  beside it (`tests/<area>/<topic>.rs`, named for the concern such as `source_guards/rust_lexemes`), each
  declared with a plain `mod <topic>;`; that is a topic split, not a size split.

## 3. Store layout (`src/store/ladybug`)

This is the target structure. Most of it does not exist yet: code moves in stages under issues #885 and #886,
and each move may refine the topic names. The root `ladybug.rs` keeps types, `Drop`,
`mod` lines and re-exports. `tests.rs` keeps the `mod` list and shared imports.

| Area            | Production topics                                                                                                                                                | Test topics                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| --------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `action_batch`  | commit, enrich, rewrite, rows                                                                                                                                    | identity, legacy_rows, row_state                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `checkpoint`    | `checkpoint.rs`                                                                                                                                                  | `tests/checkpoint.rs`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `edges`         | known_ids, reconcile, write_shape, targets, dangling, provenance, list, spec, link_types                                                                         | declaration_resolution, known_ids, provenance, targets_together, vocabulary, write_shape                                                                                                                                                                                                                                                                                                                                                                                                              |
| `export`        | graph, database, copy, wasm                                                                                                                                      | database, graph, no_open                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `files`         | forms, census, fallback, bridges, edge_hits, discover, stubs, symbols, result                                                                                    | census, census_folded, fallback, forms_bridges, forms_recall, governs, stubs                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `generations`   | publish, pointers, active, prune, delete                                                                                                                         | crash_recovery, delete, publication, recovery_versions, retention, rollback_faults, rollback_markers, snapshot_fail_closed, staging, visibility                                                                                                                                                                                                                                                                                                                                                       |
| `graph_read`    | ast_summary, subgraph, neighborhood, tasks, canonical_file, active                                                                                               | episode_siblings, evidence_paths, expansion_budget, listing, neighborhood, related_links                                                                                                                                                                                                                                                                                                                                                                                                              |
| `hygiene`       | plan, repair                                                                                                                                                     | repair, repair_concurrency, shape_and_stamping                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `identity`      | gate, store_state, marker, vector_gate, locked_unknown, audit, write_guard, adoption, first_write, errors, key, state                                            | data_bearing, descriptor, first_write, locked_unknown_open, locked_unknown_stamp, serving_adoption, store_state                                                                                                                                                                                                                                                                                                                                                                                       |
| `intake`        | `intake.rs`                                                                                                                                                      | `tests/intake.rs`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `lexical`       | hydrate, tantivy, index, index_docs                                                                                                                              | acl, batch_reads, continuation, generation_visibility, hybrid, hydration_backstop, index, paging_offsets, paging_truncation, pointer_scoping, tantivy_exclusion, tantivy_ownership, tantivy_paging                                                                                                                                                                                                                                                                                                    |
| `lifecycle`     | init, open                                                                                                                                                       | none                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `limits`        | estimate, cap, config, budget, delete_estimate                                                                                                                   | admission, cap_lock, estimates, size_cap                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `migration`     | namespace, rebuild, rebuild_run, namespace_recovery, publication, null_rows, legacy_alias_reads, legacy_alias, alias_cache, catalog, schema, codec, legacy_store | alias_delete, alias_publication, bare_prefixed, forged_claims, ledger_collisions, legacy_alias_cache, legacy_alias_ledger, legacy_alias_reads, namespace_recovery, pre_init_writes, primary_key_rebuild, quarantine_leaks, quarantine_mutators, quarantine_rows, rebuild_ledger, rebuild_values, recovery_chunks, recovery_ledger                                                                                                                                                                     |
| `mutate`        | body                                                                                                                                                             | `tests/mutate.rs`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `ontology`      | catalog_ops, catalog_load, refresh, reconcile, graph_conn, catalog_bridge, index_load                                                                            | batch_projection, catalog_read, reconcile, reconcile_review, record_refusals, refresh, reserved_namespaces, upsert_projection, write_hooks                                                                                                                                                                                                                                                                                                                                                            |
| `records`       | machine, list, legacy_rows                                                                                                                                       | legacy_rows, machine_records                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `relink`        | replay                                                                                                                                                           | mention_scope, replay                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `rows`          | row, metadata, transaction, validity and Cypher helpers; quarantine refusals                                                                                     | none                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `search`        | prefilter, normative, filter, metrics, scoring, dispatch, rank, request                                                                                          | between_turns, domain_filter, exact_recall, prefilter, ranking, visibility                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `source_guards` | none                                                                                                                                                             | attribute_syntax, attributes, cfg_attributes, cfg_items, cfg_scan_state, cfg_test_block, cfg_test_operand_skip, cfg_test_statement, cfg_test_stripping, control_flow, engine_config, guard_tokens, inline_generics, inline_modules, inline_statements, inline_tails, lexeme_failures, macro_paths, module_declarations, module_discovery, module_text, module_tree, production_sources, rust_items, rust_lexemes, source_contracts, source_fixtures, source_masking, test_subtree_modules, wal_census |
| `turn`          | write, holder, access, busy, caller, stats                                                                                                                       | busy_reads, busy_retry, migration_budget, write_deadline                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `upsert`        | body                                                                                                                                                             | identity, metadata                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `vector_store`  | `vector_store.rs` (the trait impl)                                                                                                                               | none                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `wal_probe`     | `wal_probe.rs`                                                                                                                                                   | none                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `wal_recovery`  | recover, quarantine, refusal, arms, preserve, safe_files, probe, inspect                                                                                         | preservation, provenance, strict_mode, unverified_replay                                                                                                                                                                                                                                                                                                                                                                                                                                              |

`source_guards` has tests only. `lifecycle`, `rows`, `vector_store` and `wal_probe` have no test area of their
own and are covered by the tests of the areas that call them. Tests in other areas can also exercise a file, so
run the full store tests after changing shared code.

The `search` row is only partly realized. `src/store/ladybug/search.rs` is still one flat file at 1,925 of its
2,000-line cap, so `src/store/ladybug/meaning_ranks.rs` sits beside it as a temporary sibling: it holds the
meaning-rank helpers `search.rs` calls (`annotate_meaning_ranks`, `is_meaning_top`, `reserve`) and folds into
`search/rank.rs` when #886 splits `search.rs`. Its tests already follow the area rule: they live in
`tests/search/meaning_ranks.rs`, and `tests/search.rs` holds the `mod` line for them.

Order of adoption for the store:

1. Tests move into their areas (#885).
2. Root code moves into flat files named after the areas (#886). The root keeps its re-export lines, so callers
   keep paths such as `ladybug::KnownIds`.
3. Later: production code moves into the area and topic folders above, the method bodies under `vector_store/`
   move into their areas, and test modules that sit beside `tests.rs` (for example `wal_zero_record.rs`) move
   under `tests/<area>/`.

Until step 3 reaches an area, new production code for it goes in the flat `<area>.rs` file, or in
`<area>/<topic>.rs` where that folder already exists.
Flat topic files that already sit beside their area file: `known_ids.rs` and `link_types.rs` (`edges`) and
`meaning_ranks.rs` (`search`, above). `link_types.rs`, the link checks' type read, moved out of
`generations.rs` when that file reached its line budget.
`generation_reads.rs` (`generations`) holds the generation tests' helpers for the generation tables:
reads, and the cleanup of abandoned staging markers. It moved out of `generations.rs` for the same reason.

Run one test area (after the test move):

```sh
cargo test --locked --bin neurostrata-mcp store::ladybug::tests::identity:: -- --test-threads=1
```

## 4. Rubric for a new file

### Decide

1. Does an existing topic own this concern? Add to it, unless that takes it to 2,000 lines or gives it a second
   concern.
2. Which area owns it? Pick the area whose data or behaviour it changes. If two fit, pick the one that owns the
   data.
3. If no area fits, add one only for a capability with its own callers and tests, and add it to section 3.
4. If a single-file area now has two concerns, make it a folder with two topic files.
5. Put its tests in the same area under `tests/`.

### Check

Every row must pass before the file is merged.

| #   | Criterion       | Pass                                                         | Fail                                          |
| --- | --------------- | ------------------------------------------------------------ | --------------------------------------------- |
| 1   | Placement       | The path names domain, area and topic                        | Lands at the root or beside unrelated files   |
| 2   | One concern     | Its `//!` header says what it holds in one sentence          | The sentence needs "and" to join two subjects |
| 3   | Name            | A reader can guess the contents from the path                | `util`, `misc`, `helpers2`, `new_`            |
| 4   | Size            | Below 2,000 lines, or a written reason and a split plan      | 4,500 or more                                 |
| 5   | Dependencies    | No new import cycle between files                            | Parent and child import each other            |
| 6   | Visibility      | The narrowest that compiles; outside paths kept by re-export | `pub` to avoid thinking about it              |
| 7   | Tests           | Tests sit in the matching area                               | Tests added to the root or an unrelated area  |
| 8   | Discoverability | Section 3 still describes the tree                           | A new area is missing from section 3          |

### When a file nears 2,000 lines

- Split along concerns and give each its own topic file.
- If one function is the bulk of the file, refactor the function first, in its own change.
- A trait `impl` stays one block. Keep it short and move method bodies into topic files as
  `pub(super)` helpers.
- A large inherent `impl` may become several `impl` blocks in different files.

## 5. Moving existing code

- A move changes no behaviour. Keep moves and edits in separate pull requests.
- Move each item as few times as the plan allows. For the store, section 3 gives the order.
- Say which check proves the move. `scripts/verify-store-move.py` compares whole items, so it cannot prove that
  splitting an `impl` block preserved it; `scripts/verify-store-extraction.py` covers only the methods it lists.
- Moving code changes `tracing` targets and caller locations; list them in the pull request.
- Moving a test changes its full name; update `eval/registry.json` and any script that names it.

## 6. Files at or over the ceiling

Measured at `d0426e33`: 40 files at 3,000 lines or more, and 19 more between 2,000 and 2,999.
The store files are covered by #885 and #886, and #1012 tracks the files outside the store. A listed file must stay
at or under its limit in `source-size-baseline.tsv`, unless it is a fix that cannot reasonably live elsewhere; say so
in the pull request. The table below is that earlier measurement, not the current limits.

| File                                                | Lines  |
| --------------------------------------------------- | ------ |
| `src/task/mod.rs`                                   | 50,264 |
| `src/server.rs`                                     | 42,076 |
| `src/store/ladybug/tests.rs`                        | 37,196 |
| `plugins/core/test.mjs`                             | 21,916 |
| `src/main.rs`                                       | 16,181 |
| `src/rdf/taxonomy.rs`                               | 14,553 |
| `plugins/core/index.ts`                             | 13,342 |
| `src/store/ladybug.rs`                              | 12,771 |
| `src/rdf/action.rs`                                 | 10,172 |
| `scripts/test_verify_store_split.py`                | 9,874  |
| `src/store/ladybug/store_migration.rs`              | 9,853  |
| `src/rdf/reasoning.rs`                              | 9,798  |
| `src/parser/ingest.rs`                              | 9,369  |
| `src/task/harness_plugins.rs`                       | 8,439  |
| `src/synaptic_mesh/import.rs`                       | 8,237  |
| `src/daemon.rs`                                     | 8,099  |
| `tests/recall_exact_identifier.rs`                  | 7,547  |
| `src/vault_ld/vault_sync.rs`                        | 6,854  |
| `tests/raw_distance_contract.rs`                    | 6,681  |
| `src/ingest_watch.rs`                               | 6,077  |
| `src/task/session_events.rs`                        | 6,071  |
| `src/judgment/laya_onnx.rs`                         | 6,059  |
| `src/formal_kernel.rs`                              | 5,596  |
| `src/store/ladybug/vector_store.rs`                 | 5,130  |
| `scripts/verify-store-split.py`                     | 4,863  |
| `src/kernel/mod.rs`                                 | 4,676  |
| `crates/ontobug/src/ladybug.rs`                     | 4,428  |
| `src/store/ladybug/ontology_projection_tx_tests.rs` | 4,210  |
| `src/root_marker.rs`                                | 4,082  |
| `src/events/bus.rs`                                 | 3,848  |
| `src/synaptic_mesh/worker.rs`                       | 3,829  |
| `src/rdf/ontology.rs`                               | 3,825  |
| `src/registry.rs`                                   | 3,604  |
| `src/rdf/scenario.rs`                               | 3,402  |
| `src/task/claim.rs`                                 | 3,340  |
| `src/graphql/mod.rs`                                | 3,220  |
| `src/store/wal_accounting.rs`                       | 3,157  |
| `src/paths.rs`                                      | 3,124  |
| `tests/lean_parity_test.rs`                         | 3,009  |
