# Ladybug Module Split M2 Plan (DRAFT v2.1): leaf runtime modules

Parent #858. GitHub milestone "M2: Leaf runtime modules" holds three slices:
**M2a #877** `turn.rs`, **M2b #878** `limits.rs` + `checkpoint.rs`, **M2c #879**
`wal_recovery.rs`. Draft for owner review. Nothing here is implemented.

v2 replaces v1 after an independent plan verification (verdict: reject v1). The
changes: M2 is three slices, not one; the verifier cannot check a production
move today, so a verifier slice comes first; the in-scope item table was
incomplete; the `bounded` recommendation was wrong. Section "Verification
findings and disposition" lists each.

M2 is the first milestone that moves **production** code. Module paths change,
so the mechanical verifier needs an approved move map, and several in-scope
items need a named visibility change. Spec first, evals first, then the move.
Planning and orchestration run on Sonnet; subtasks run on the free models
(DeepSeek Flash 1214 or SubQ Savant); reviews and verification run on a
different free model; plan verification runs on the Neon orchestrator model.

## Base and branches

Base `6abfec6c` (M1 merged). One branch and one PR per slice, each independently
green and revertible, in order M2-V, M2a, M2b, M2c (rollback in reverse). Slices
do not run in parallel: one writer on `src/store/ladybug.rs` at a time (#858
coordination rule). Line anchors come from `6abfec6c`; refresh in Task 0.

## M2-V: verifier support for root-to-child production extraction (prerequisite)

Verification found that `scripts/verify-store-split.py` cannot pass a root-to-child
production move as written. Evidence to reproduce first with a dry run in a
scratch copy, then fix with TDD fixtures:

1. `_verify_inherited_macro_scope` rejects every non-`use` item moved from
   `store::ladybug` to `store::ladybug::turn`, because the root has top-level
   `use` items and the child's parent module differs.
2. Moving `#[derive(...)]` structs and `tokio::task_local!` blocks, and adding a
   macro-bearing `mod turn;`, breaks inherited-macro scope for the items below them.
3. `--move-map` enforces strict hash equality and `approved-delta` requires the
   same key on both sides, so a relocated item whose hash changes (a `pub(super)`
   widening or a rustfmt reflow) cannot be expressed. Only `upstream.renames`
   allows rename plus hash change, and it is limited to upstream drift.
4. The new `mod turn;`, root re-export `use` lines and the child's `use` lines are
   inventoried and fail as `unexpected:` unless listed as additions.
5. A file's lone `tokio::task_local!` loses its discriminator, so
   `STORE_CALLER`'s key changes shape when it moves.

**Reproduced** (read-only spike on a scratch copy of the repo, free model, `scripts/verify-store-split.py`
as of `6abfec6c`). A pure verbatim move of two constants into `turn.rs`, with `mod turn;`,
the re-export and the new `use` approved as additions, still exits 1 with inherited-macro-scope
errors. Moving a `#[derive]` struct produced 1,250 such errors, and a `tokio::task_local!`
block 1,859 (every item below `mod turn;` gains the new module in its scope). All three
claims above are confirmed. Causes in the verifier:

- Use bindings are compared by depth (`base_uses_by_depth != current_uses_by_depth`, about
  line 3054), so a root item and the same item in a child never match.
- A plain `mod child;` counts as a macro boundary when the child contains any macro producer
  (`_inherited_macro_scope`, about lines 2519-2526), and `derive` is not on the non-macro
  attribute allowlist, so one moved derive struct poisons the scope of everything below.
- Top-level `changes` are keyed by one key that must exist on both sides; the only
  rename-plus-hash-change path is `upstream.renames`, which is limited to upstream drift.
  The spike confirmed `upstream.renames` does accept the changed hash itself.
- Moving one `task_local!` out of a group also renames its sibling's key (the discriminator
  disappears when a group shrinks to one).

Minimum verifier changes (to be built test-first as M2-V):

1. Compare use bindings as normalised flat sets mapped through the move map, tolerate a
   parent-module change for approved root-to-child moves, and exclude approved additions.
2. Treat `mod child;` as a macro boundary only when the `mod` item itself carries a macro
   boundary attribute, not because its contents contain macro producers.
3. Make a hash-changing relocation expressible: an optional `to_key` on top-level `changes`,
   or a top-level `moved_changes` section shaped like `upstream.renames` without the upstream
   commit requirement.
4. Keep the child `mod`, re-export and child `use` lines as explicit approved `additions`
   (the verifier already supports this) rather than auto-recognising scaffolding.

M2-V deliverable: red fixtures first (a pure root-to-child move that must pass; a dropped
item, an unmapped rename, a changed body, a duplicate, and an unapproved hash change that must
fail), then the verifier change, then pinned artifacts per slice: base manifest, move map,
approved delta.

Also required: update the CI gate and its pinning test
(`.github/workflows/ci.yml` M1 gate step and `test_verify_store_split.py`'s CI
assertion) atomically, keeping a historical test that pins M1 against `6abfec6c`.
Issue #923 (verifier soundness for ordinary/relative bindings under `--move-map`)
is dormant in M0 and M1 and **becomes live in M2**; M2-V must close or consciously
bound it.

## Slice scope

Item tables are rebuilt in Task 0 from a fresh inventory; the consumer-map review
(read-only) feeds them. Known from verification at `6abfec6c`:

**M2a #877 `turn.rs`** (root spans about 2431-2889 and 29240-29433):
`StoreCaller` + impl, `MAX_TAG_CHARS`, `one_line`, `one_line_compose`,
`STORE_CALLER` task-local, `with_store_caller`, `current_store_caller`,
`as_current_caller`, `in_background`, `LONG_TURN_WARN`, `BUSY_WARN_INTERVAL`,
`TurnHolder` + impls, `TurnSlot` (backs `HolderSlot = Arc<TurnSlot>`),
`HolderSlot`, `HolderMark` (two impls and a `Drop`), `StoreTurn` + `Drop`,
`read_holder`, `warn_if_long_turn`, `warn_if_still_held`, `wait_for_turn`,
`name_holders`, `annotate_store_busy`, `StoreBusy` + `Display` + `Error`,
`#[cfg(test)] StoreBusy::for_tests`, `is_store_busy`,
`is_store_busy_pre_dispatch`, `#[cfg(test)] store_busy_error_for_test`,
`store_busy_message`, `BUSY_READ_ATTEMPTS`, `BUSY_RETRY_WINDOW`, `BusyRetry` + impl
(`with_window` is `pub(crate)`), and `bounded`.
Stays in the root: `LadybugStore`, `DbAliasState`, `db_alias_state`, and the
inherent `impl LadybugStore` turn methods that carry all 8 `#[track_caller]`
attributes and 6 `Location::caller()` calls (lines about 8475-9035), plus the 3
`SPAWNS_WITHOUT_STORE` entries. Record this explicitly so a reviewer does not read
"turn" as including them.

**M2b #878** `limits.rs` + `checkpoint.rs`: `StoreLimits`, limit resolution,
cap-lock and byte-estimation helpers, `CheckpointLatch`, `CheckpointRun`, guarded
checkpoint and stop/re-enable helpers, and the write-budget helpers (`write_timeout`,
`migration_write_budget`, `parse_write_queue_wait_ms`, `write_queue_wait_budget`).
Constraint: the test-only `TURN_WAIT` override stays ahead of the process-wide
`OnceLock` parse. `READ_TURN_BUDGET` belongs here, so M2a's
`#[cfg(test)] StoreBusy::for_tests` needs a `super::` import until M2b lands.

**M2c #879** `wal_recovery.rs`: WAL probe/checksum, preserve/quarantine/open-after-
quarantine, refusal and lenient-action helpers, `RecoveryArmId`, recovery arm tables
and open modes, `recover_from_wal_failure`, and their impl blocks. Dependency:
`fault_injected!` is defined in the root and used by this code; `mod fault_injection;`
must stay above it (M1 S3 already enforces the order). Mutation checks: a second
`Database` opener and a missing recovery-arm dispatch must fail.

## Specs per slice (each names its command; none may be vague)

| ID  | Spec                                                                                                                                                                          | Command                                                                                                                                                           |
| --- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| S1  | Test names and ignored state identical to base                                                                                                                                | `cargo test --locked --bin neurostrata-mcp -- --list` and `-- --list --ignored`, both revisions, through the M1 S1 check                                          |
| S2  | Verifier passes with the slice's move map and approved delta; zero dropped or unexpected items                                                                                | `verify-store-split.py verify --base <manifest> --move-map <map> --approved-delta <delta> --root .`                                                               |
| S3  | Exactly the slice's `mod x;` lines, each a direct child file; no `mod.rs`, no `include!`                                                                                      | slice-specific layout check (new; M1's `check_s3` requires `#[cfg(test)]`)                                                                                        |
| S4  | Root shrinks by the moved lines within a stated tolerance, with an upper bound as well as a lower one                                                                         | layout report; numbers recorded in Task 0                                                                                                                         |
| S5  | Non-test and test builds, `fmt` (twice, then `git diff --exit-code`), `clippy` with a base-versus-head warning diff                                                           | `cargo build/clippy --locked --bin neurostrata-mcp`, `cargo fmt --all`                                                                                            |
| S6  | Source guards still see the code and still fail on mutants; the spawn-scan guard reads the new file as production                                                             | guard suites plus mutation proofs written per slice (extend the M1 set)                                                                                           |
| S7  | Every pre-existing crate path still resolves, including `#[cfg(test)]` items kept under `#[cfg(test)]`; no visibility widens beyond the consumer map                          | compile-only probe listing each path, plus a script that diffs item and field visibility against the map (to be written; the manifest does not record visibility) |
| S8  | Diagnostics unchanged: `Display` text of `StoreBusy`, `StoreCaller::full`, holder descriptions, limit and budget warnings, recovery error strings                             | existing tests plus a script hashing the string literals of moved items                                                                                           |
| S9  | Slice tests pass at full thread count and `--test-threads=1`                                                                                                                  | named filters per slice, for example `store::ladybug::turn_holder_tests`, `guard::semantic`                                                                       |
| S10 | `scripts/remediation-eval.sh` suites touching the slice pass with receipts (`store-write-turn` for M2a)                                                                       | the script                                                                                                                                                        |
| S11 | No module cycle: `turn.rs`, `limits.rs`, `checkpoint.rs` and `wal_recovery.rs` import from the root only for items not yet extracted, and never the reverse beyond re-exports | import-graph script                                                                                                                                               |
| S12 | Open-PR inventory for `src/store/ladybug.rs` taken at admission, with rollback order recorded                                                                                 | `gh pr list` snapshot in the PR                                                                                                                                   |

The M1 `check_s6` (production-tree hash) cannot pass when production files change.
M2 replaces it with S2 plus per-slice mutation proofs.

## Decisions for the owner

- **D1 `bounded`:** v1 recommended leaving it in the root; verification showed that
  creates a root-to-`turn.rs` cycle (the moved `wait_for_turn` calls `bounded`, and
  `bounded` builds the moved `StoreBusy`). Recommend **move it into `turn.rs`**, as
  #877 specifies. Real use counts: 10 in the root, 5 in `tests.rs`, not 49.
- **D2 `DbAliasState`:** stays in the root (shared store state). It reaches
  `HolderSlot` through a root `use`. Unchanged.
- **D3 visibility:** sibling tests construct or read private fields of
  `StoreBusy` (`operation`, `budget`, `dispatched`, `held_by`), `StoreCaller`
  (`label`, `namespace`), `TurnHolder` (`since`, `seen`, `describe_full`) and
  `TurnSlot` (`holder`, `last_busy_warn`, `released_holds`); `store_migration.rs`
  also reads `TurnSlot`. Recommend `pub(super)` on exactly those names, listed in the
  consumer map, rather than adding constructors (a constructor is a code change).
- **D4 PR shape:** one PR per slice (recommended). M2-V ships first.
- **D5 verifier fix scope:** extend `verify-store-split.py` (recommended, and the only
  way to keep the move mechanical and proven), versus relaxing the gate for M2.
  Relaxing the gate loses the 100% conservation guarantee, so it is not recommended.
- **D6 milestone label:** this plan treats M2 as all three slices.

## Task 0: baseline and consumer map (no moves)

1. Fresh inventory manifest and plain and `--ignored` test lists at `6abfec6c`.
2. The read-only consumer-map lane (SubQ Savant) reports each item's uses and the
   minimum visibility it needs. Fold it into this plan and diff against the lists above.
3. Confirm every item's span, attributes and `cfg`. Record `#[track_caller]` and
   `Location::caller()` sites and where they stay.
4. Record Task 0 numbers (counts, root lines, expected shrink) so S4 has a bound.

## Task 1: red evals first

Per slice, write the checks so they fail on the base: S2 against an empty move map,
S3 and S4 (no new file), S7 probe for the new path list, S11. Prove each on mutants:
drop an item, rename one without a map entry, change a `Display` string, leave an
item in the root, widen `pub(super)` to `pub`, add a second `STORE_CALLER`, reorder
`StoreTurn`'s drop, add a second `Database` opener (M2c), remove a recovery-arm
dispatch (M2c). The S7 probe must reference paths that exist at base, so its red
state comes from the visibility-diff script, not from a compile error.

## Per-step loop (TDD)

1. Red eval for the step; confirm red.
2. Move by script, not by hand: extend `extract-test-modules.py` to named items and
   to two disjoint spans, with selective `pub(super)` edits and split re-exports.
3. `cargo fmt --all` twice, `clippy`, then governed tests for the touched filters.
4. Regenerate the move map and approved delta from two inventories; pin both by SHA-256.
5. Two independent reviews on free models (different from the builder), then Codex;
   fix to no P1 or P2.

## Risks

1. **Verifier:** root-to-child checking does not exist yet (M2-V). Without it a
   mechanical-move claim has no proof.
2. **Visibility drift:** every `pub(super)` is a named, mapped widening (D3); S7 checks it.
3. **Behaviour in drop and wait order:** `StoreTurn` and `HolderMark` `Drop`, and
   `wait_for_turn` ordering, are behaviour. Hash equality, not name equality, is the proof.
4. **Single definitions:** `STORE_CALLER` and the `SEARCH_PAUSE` / `TURN_WAIT`
   task-locals must each keep exactly one definition.
5. **Upward edges:** `StoreBusy::for_tests` uses `READ_TURN_BUDGET` (M2b); the
   `LONG_TURN_WARN` doc links `LadybugStore::watch_held_turn`, so the doc link needs a
   qualified path or an import; `store_busy_error_for_test` keeps its `#[cfg(test)]`
   on the re-export.
6. **CI:** the M1 delta gate in `ci.yml` and its pinning test change atomically with M2-V.
7. **Review size:** M2a moves a few hundred lines; M2b and M2c are larger. Split a
   slice if its diff is not reviewable.
8. **Flake:** `test (ubuntu, shard 2)` AC5 latency flaked once on main; do not
   attribute it to M2.

## Verification findings and disposition (v1 reject)

| #   | Finding                                                                                                      | Disposition                                                          |
| --- | ------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------- |
| 1   | Verifier cannot verify root-to-child production moves                                                        | Accepted; new slice M2-V                                             |
| 2   | 14 in-span items missing; wrong line or visibility for `BUSY_RETRY_WINDOW`, `with_window`, `HolderSlot` span | Accepted; table rebuilt in Task 0                                    |
| 3   | D1 creates a cycle and used wrong counts                                                                     | Accepted; D1 reversed                                                |
| 4   | D3 blamed the wrong consumers; sibling tests need field access                                               | Accepted; D3 rewritten                                               |
| 5   | S2 and S4-S9 vague or non-failing; S7 cannot fail on base                                                    | Accepted; specs rewritten with commands; S7 red from visibility diff |
| 6   | Missing `remediation-eval` suite, cycle check, open-PR inventory, `#[track_caller]` note                     | Accepted; S10-S12 added                                              |
| 7   | CI M1 gate and its test break; #923 misdescribed                                                             | Accepted; M2-V updates both                                          |
| 8   | Minor risks and milestone label                                                                              | Accepted; D6 and risks 5                                             |

Finding 1 has since been reproduced by an independent spike (see M2-V); the verifier
line numbers in this plan come from that spike and the verification report.

## M2a consumer map (Task 0 result, read-only review at `6abfec6c`)

Cross-checked against the plan verification; the two reviews agree on every
correction in the table above. Line numbers are from `6abfec6c`.

**Minimum visibility once the items live in `turn.rs`** (everything not listed stays private):

| Item                                                                                                                   | Needs                             | Forced by                                                                                                                                                  |
| ---------------------------------------------------------------------------------------------------------------------- | --------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `StoreCaller.label`, `.namespace`                                                                                      | `pub(super)` fields               | `turn_holder_tests.rs:18-21` builds the literal                                                                                                            |
| `TurnHolder`, fields `since` and `seen`, `describe_full`                                                               | `pub(super)`                      | `turn_holder_tests.rs:35,125,158,368,376,454,495`                                                                                                          |
| `HolderSlot`, `TurnSlot`                                                                                               | `pub(super)`                      | root fields at 2094 and 2423; init at 2904 and 7151; `store_migration.rs:5592-5594`                                                                        |
| `HolderMark`, `HolderMark::claim`                                                                                      | `pub(super)`                      | root 8674 and 8909; tests                                                                                                                                  |
| `StoreTurn`, `StoreTurn::new`                                                                                          | `pub(super)`                      | root 8673, 8840, 8843, 8898, 8908; tests                                                                                                                   |
| `LONG_TURN_WARN`, `warn_if_still_held`, `wait_for_turn`, `annotate_store_busy`                                         | `pub(super)`                      | root 8665, 8900, 8922; tests                                                                                                                               |
| `StoreBusy` fields (`operation`, `budget`, `dispatched`, `held_by`)                                                    | `pub(super)`                      | sibling-test struct literals (`turn_holder_tests.rs:25-31`, `tests.rs:27217-27250,27568-27572`), plus `bounded` if it stays in the root                    |
| `BusyRetry` fields                                                                                                     | private                           | no external access                                                                                                                                         |
| `name_holders`, `STORE_CALLER`, `read_holder`, `warn_if_long_turn`, `MAX_TAG_CHARS`, `one_line*`, `BUSY_WARN_INTERVAL` | private, unless a test needs them | `MAX_TAG_CHARS` is read at `turn_holder_tests.rs:360`, `BUSY_WARN_INTERVAL` at `:296`, `read_holder` at `:35` and others, so those three need `pub(super)` |

**Root re-exports** (crate paths must keep resolving): `pub(crate) use` for
`StoreCaller`, `with_store_caller`, `current_store_caller`, `as_current_caller`,
`in_background`; `pub use` for `StoreBusy`, `BusyRetry`, `BUSY_RETRY_WINDOW`,
`is_store_busy`, `is_store_busy_pre_dispatch`, `store_busy_message`,
`BUSY_READ_ATTEMPTS` (external users: `guard/testkit.rs:572`, `guard/semantic.rs:9,342,765,834,934`,
`server.rs:16038,16049,17737`, `guard/validator.rs:139,152`); `#[cfg(test)] use` for
`store_busy_error_for_test`. A private `use` is enough for the items only tests and
root inherent methods reach.

**Guards.** The spawn-scan guard, `raw_distance_contract`, `recall_exact_identifier`
and `v8_decision_test` all walk the module tree and need no edit for `turn.rs`;
`turn.rs` has no spawn site. Edits are needed in: the verifier (M2-V), M1's `check_s6`
(it hashes an unchanged production tree, so it cannot be reused), the CI gate and its
pinning test. `docs/capabilities.json` and `eval/registry.json` need no change.

**Diagnostics.** No `#[track_caller]`, `file!`, `line!` or `module_path!` sits inside
the in-scope spans. The 8 `#[track_caller]` and 6 `Location::caller()` sites are on
root `impl LadybugStore` methods that stay put. Moving about 455 lines out of the root
shifts the line numbers embedded in holder text for callers that are themselves inside
`ladybug.rs`; no test asserts a literal line, but S8 must show that, not assume it.

**Layout.** `turn.rs` would be roughly 650 lines, under the module limit of 2,000. The
root limit of 500 lines is already exceeded at base, so it is not a new failure.

## Round 2 verification (v2 rejected; v2.1 corrections)

A second independent verification of v2 (Neon orchestrator, read-only) rejected it again.
Most findings are real and are accepted below. v2.1 is therefore a **milestone-level plan**:
M2-V and M2a are specified closely enough to start; M2b and M2c get their own Task 0 and
plan after M2a lands, because their dependencies are not yet mapped well enough to call
mechanical.

### Accepted corrections

1. **`store_busy_error_for_test` re-export** must be `#[cfg(test)] pub(crate) use`, not a
   private `use` (`guard/semantic.rs:934` calls it). Fix in the M2a re-export list.
2. **`bounded`** belongs in `turn.rs` (D1) but is missing from the visibility table and the
   root `use` list: it needs `pub(super)` (callers at root lines 7724-24297 and
   `tests.rs:693-780`) and a root `use self::turn::bounded;`. Remove the stale
   "if it stays in the root" wording wherever it remains.
3. **`TurnSlot` fields** `holder`, `last_busy_warn` and `#[cfg(test)] released_holds` need
   `pub(super)` (`turn_holder_tests.rs:124,282,294`, `store_migration.rs:5592`).
4. **M2b to M2c is cyclic.** `limits.rs` (`measure_store_bytes_at`, about line 3281) calls
   `try_wal_pair_sizes` (about 4437, in the M2c span), while `wal_recovery.rs` calls
   `with_store_limits_at`, `current_store_bytes_at`, `verifying_config` and
   `verifying_config_for` (about 3244-3292, M2b). New decision **D7**: break the cycle before
   M2c, for example by keeping `WalSide` and `try_wal_pair_sizes` outside `wal_recovery.rs`
   (a small shared `wal_probe` placement) or by moving M2c ahead of M2b with the limits
   helpers it needs staying in the root until M2b. Not decided; M2b/M2c cannot be scheduled
   until it is.
5. **M2b dependencies to map in its Task 0:** `CheckpointLatch.probe` (private field read by
   `checkpoint_latch_tests.rs:251,327`, needs `pub(super)`); `TURN_WAIT` shares a root
   `tokio::task_local!` with `SEARCH_PAUSE` and must stay a single root definition that
   `limits.rs` imports ahead of the `OnceLock` parse; `MarkDirtyOnDrop` sits inside the span
   and uses root `Dirty`; `explain_engine_error` reads private `BUFFER_POOL_BYTES_IN_USE`;
   `MAX_WRITE_BUDGET_SECS`, `MAX_CAP_LOCK_WAIT`, `WriteTimeoutEnvGuard` and
   `WRITE_TIMEOUT_ENV_LOCK` need placement; the byte estimators call root
   `edge_specs`/`EdgeProvenanceSource` (upward edges); `StoreLimits`,
   `DEFAULT_BUFFER_POOL_BYTES` and `MIN_BUFFER_POOL_BYTES` need `pub(crate) use`.
6. **M2c correction:** `wal_recovery.rs` does not use `fault_injected!` (first use is at about
   line 14759, defined at about 14357). The plan's earlier claim of a `fault_injected!`
   dependency is withdrawn. Real M2c work instead: `PreservedPair.{active,frozen}` and
   `QuarantinedSide.{artifact,message}` need `pub(super)`; `LEAKED_RECOVERY_HANDLES`,
   `RECOVERY_HANDLE_FLAG_TEST_LOCK`, `RecoveryArm.name` and the `LAST_RECOVERY_ARM`
   `thread_local!` (widening it changes a `macro_call` hash) need handling;
   `copy_regular_file_create_new_0600`, `RecoveryArmId`, `ArmRequest`, `RecoveryArm`,
   `RECOVERY_ARMS` and `recovery_arm` need root re-exports; `preserve_wal_pair` and
   `open_after_quarantine` call root `LadybugStore::configured_snapshot_retention_count`, and
   `recover_from_wal_failure` returns root `OpenProvenance`.
7. **M2-V outline corrections.** Point 2 as written regresses an existing soundness test: a
   plain `mod child;` is a parent-scope boundary when the child file carries an inner
   `#![macro_use]` (`test_verify_store_split.py` about 6600-6634). Refine it to "a child
   makes its parent scope change only through an outer attribute on the `mod` item or an
   inner macro-boundary attribute in the child", not "never because of its contents".
   Point 1 must also reconcile `base_child_mods != current_child_mods` (about line 3062), and
   flattening use-sets while excluding approved child `use` lines opens the #923 hole
   (a child `use` could shadow a root binding); close #923 inside M2-V instead of deferring
   it. `moved_changes` must also feed `declared_renames` in the macro-sensitive order check
   (about line 3466), reject collisions with `--move-map`, and keep the `macro_boundary`
   check. The macro-scope problem also covers the moved `#[derive]` structs and the
   `task_local!`: their removal changes `base_scope` for roughly 1,200 items below line 2431,
   so the comparison must be made against the mapped base, not only the current scope.
8. **CI gate sequencing.** If M2-V replaces the M1 gate step, the live tree has no gate until
   M2a. M2-V must add a live `6abfec6c`-to-`.` gate (with an empty move map and an empty
   delta, then filled by each slice), and update the two pinning tests
   (`test_verify_store_split.py` about 6088 and 8571).
9. **Spec fixes.** S2: its red state needs the target move map against the unmoved base, not
   an empty map (an empty map on the base exits 0). S4: nothing enforces an upper bound, so
   add one to the new slice check. S5: add the `--tests` builds, `git diff --exit-code`
   after `fmt`, and name the warning-diff script. S7: a visibility diff that tolerates
   "private or narrower" passes on the base; make it compare against the exact mapped value,
   and probe `#[cfg(test)]` items under both configurations. S11: "never the reverse beyond
   re-exports" is wrong, because the root's `LadybugStore` legitimately calls the children;
   restate it as "no child imports another child's private items and there is no
   child-to-child cycle". S12: replace the manual snapshot with a checked list. S10: add the
   suites `store-size-cap`, `checkpoint-latch`, `wal-zero-record` and `recovery-provenance`
   for M2b and M2c. S9: name the filters (`store::ladybug::turn_holder_tests`,
   `store::ladybug::tests::store_busy`, `store::ladybug::store_migration`).
10. **Extractor.** `extract-test-modules.py` unwraps whole `mod x { }` blocks; named-item
    extraction over disjoint spans with selective visibility edits and split re-exports is a
    new tool, to be built test-first inside M2-V or as its own subtask.

### Next steps

M2-V first, as its own spec, red fixtures and review round, because every later slice
depends on it. After M2-V, M2a gets a Task 0 refresh against the new verifier. M2b and M2c
wait for D7.
