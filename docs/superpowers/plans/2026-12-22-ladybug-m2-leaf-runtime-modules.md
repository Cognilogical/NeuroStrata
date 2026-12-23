# Ladybug Module Split M2 Plan (DRAFT v2.2): leaf runtime modules

Parent #858. GitHub milestone "M2: Leaf runtime modules" holds three slices: **M2a #877**
`turn.rs`, **M2b #878** `limits.rs` + `checkpoint.rs`, **M2c #879** `wal_recovery.rs`. A
verifier slice **M2-V** comes first. Draft for owner review. Nothing here is implemented.

v2.2 is one normative document. v2 and v2.1 were rejected by independent verification, and
a five-seat adversarial panel then reviewed v2.1 (architecture, Rust correctness, `hate`,
`mandela`, a plan verifier) and a three-seat panel reviewed the M2-V verifier code. Every
accepted finding is folded into the body below. Section "Disposition" lists them. Figures
marked **(re-measure)** come from a panel review and are re-measured in Task 0 before they
are relied on.

M2 is the first milestone that moves **production** code. Module paths change, so the
mechanical verifier needs an approved move map, and several items need a named visibility
change. Spec first, evals first, then the move. Planning and orchestration run on Sonnet;
subtasks run on free models (DeepSeek Flash 1214 or 1017, SubQ Savant); reviews run on a
different free model than the builder; plan verification runs on the Neon orchestrator
model when the provider honours it (a run on 2026-12-22 was served by a Flash worker).

## Base, branches, order

Base `6abfec6c` (M1 merged). One branch and one PR per slice, each independently green and
revertible, in order **M2-V, M2a, M2b, M2c** (rollback in reverse). No two slices run in
parallel: one writer on `src/store/ladybug.rs` at a time (#858 rule). Line anchors come
from `6abfec6c`; refresh them in Task 0.

## Decisions (settled for this draft; owner may overrule)

- **D1 `bounded` moves into `turn.rs`.** Real use: 8 root call sites and 4 in `tests.rs`
  (raw text hits are 10 and 5 because comments match). Keeping it in the root would make
  `turn.rs` call back into the root.
- **D2 `DbAliasState` stays in the root.** It reaches `HolderSlot` through a root `use`.
- **D3 visibility is item-level and minimal.** No item gets a wider visibility than a
  production caller needs. Items reached only by sibling test modules are exposed with
  `#[cfg(test)]` (a `#[cfg(test)] pub(super)` item or a `#[cfg(test)] use`), never as
  production `pub(super)`. Fields that tests construct (`StoreBusy`, `StoreCaller`,
  `TurnHolder`, `TurnSlot`) need `pub(super)` because a struct literal cannot be gated per
  field; they are listed in the visibility table and diffed by S7. `#[cfg(test)]`
  constructors are rejected: a constructor is a code change, not a move.
- **D4 PR shape:** one PR per slice, M2-V first.
- **D5 the verifier is extended, not relaxed.** Its contract (below) is narrower than
  "proves the move is semantically a no-op". Name-resolution failures are left to rustc and
  the tests.
- **D6 M2 means all three slices** (#877, #878, #879).
- **D7 break the limits/WAL cycle with a shared leaf.** `limits.rs` calls
  `try_wal_pair_sizes` (about line 4437) while `wal_recovery.rs` calls `with_store_limits_at`,
  `current_store_bytes_at`, `verifying_config` and `verifying_config_for` (about lines
  3244-3292). Moving M2c ahead of M2b only defers the cycle. Extract `WalSide`,
  `try_wal_pair_sizes` and `wal_pair_sizes` into a third leaf module `wal_probe.rs` that
  imports nothing from `limits` or `wal_recovery`. Decide its exact scope in the M2b/M2c
  Task 0; it lands before M2b.
- **D8 `READ_TURN_BUDGET` moves into `turn.rs` with M2a.** That removes the only
  `turn -> limits` edge (`StoreBusy::for_tests`) and makes `turn.rs` a true leaf. M2b then
  imports it from `turn.rs`, not the reverse.

## M2-V: verifier support for root-to-child production extraction (prerequisite)

`scripts/verify-store-split.py` could not pass a root-to-child production move. A read-only
spike reproduced it on a scratch copy at `6abfec6c`: a pure move of two constants, with the
new `mod`, re-export and `use` approved as additions, exited 1 with inherited-macro-scope
errors; moving a `#[derive]` struct produced 1,250 such errors and a `tokio::task_local!`
block 1,859. Causes: use bindings compared by depth; a plain `mod child;` counted as a
macro boundary because its child contains macro producers; `changes` need the same key on
both sides; one `task_local!` leaving a group renames its sibling's key.

**State.** The verifier work is on branch `t3/verify-store-split-child-move` (commits
`622fdbf6`, `4ccb48c6`, and a bounded round 2). It adds flat, move-mapped use comparison,
mapped-scope macro comparison, a `moved_changes` section, an added-import shadow check,
`glob_additions`, and a live CI gate. Two panel reviews reported false passes (27
reproduced fixtures), so round 2 is bounded by the contract below.

**Verifier contract (what a green run proves).**

1. Every item's token hash is conserved, or its change is an explicit, hash-pinned approved
   change. No item is dropped, duplicated, or silently renamed.
2. Macro and textual scope seen by every item is unchanged, compared against the mapped
   base.
3. Destination modules are new files. A move into a file that existed at base is rejected.
4. Every item and `use` added to a child is an explicit, hash-pinned addition a human
   reviews. Added globs, trait imports and `super::`/`self::` rebinds need a named
   allowance.
5. A bounded set of silent-rebinding classes is rejected (child item shadowing a name a moved
   body uses, `pub(super)` visibility moving with the item, move-map self references).

It does **not** prove name resolution or trait-method resolution is unchanged. Those are
carried by `rustc`, the test suites (S9), the visibility diff (S7) and the reviewed
additions list. Known uncovered classes are listed in the verifier docs after round 2.

**M2-V exit criteria.** All verifier suites green; the historical M0 to M1 verify test
against `6abfec6c` still passes; a live `6abfec6c`-to-`.` gate in CI exercises the approved
delta path with an empty move map and an empty delta; its retarget rule per slice is
documented where the next author looks; round-2 scratch cases re-run with each residual
false pass named and justified; issue #923 is closed by the shadow and path rules.

**Open question (cheap experiment, time-boxed).** One panel seat argued a hash-bijection
check plus the compiler would be enough and M2-V is over-built. Test it: do the M2a move on a
scratch copy, record which of the Task 1 mutants rustc, the tests, and a plain bijection each
catch. If the bijection plus compiler catch every mutant that M2-V's extra checks catch, say
so and stop growing the verifier. Not a blocker for M2-V round 2.

## Slice scope

Item tables are rebuilt in Task 0 from a fresh inventory. Known at `6abfec6c`.

### M2a #877 `turn.rs`

Two spans, about 653 lines and 42 items **(re-measure)**: roughly 2431-2889 and
29236-29433. Items: `StoreCaller` + impl, `MAX_TAG_CHARS`, `one_line`, `one_line_compose`,
`STORE_CALLER` task-local, `with_store_caller`, `current_store_caller`, `as_current_caller`,
`in_background`, `LONG_TURN_WARN`, `BUSY_WARN_INTERVAL`, `TurnHolder` + impls, `TurnSlot`,
`HolderSlot`, `HolderMark` (two impls and a `Drop`), `StoreTurn` + `Drop`, `read_holder`,
`warn_if_long_turn`, `warn_if_still_held`, `wait_for_turn`, `name_holders`,
`annotate_store_busy`, `StoreBusy` + `Display` + `Error`, `#[cfg(test)] StoreBusy::for_tests`,
`is_store_busy`, `is_store_busy_pre_dispatch`, `#[cfg(test)] store_busy_error_for_test`,
`store_busy_message`, `BUSY_READ_ATTEMPTS`, `BUSY_RETRY_WINDOW`, `BusyRetry` + impl
(`with_window` is `pub(crate)`), `bounded`, and (D8) `READ_TURN_BUDGET`.

Stays in the root: `LadybugStore`, `DbAliasState`, `db_alias_state`, and the inherent
`impl LadybugStore` turn methods that carry the `#[track_caller]` attributes and the
`Location::caller()` calls (8 occurrences in the file at `6abfec6c`; recount in Task 0).
`TURN_WAIT` and `SEARCH_PAUSE` share one `tokio::task_local!` in the root (lines about
392-398) and stay there as a single definition. The `SPAWNS_WITHOUT_STORE` table lives in
`turn_holder_tests.rs` (line about 792), not the root.

**Visibility and imports (normative).** Items keep their base visibility unless listed.
Changing a `pub` item to `pub(super)` while re-exporting it with `pub use` is a hard error
(E0365/E0603), so re-exported items keep `pub` or `pub(crate)`.

| Item or field                                                                                                                                    | In `turn.rs`                             | Root import                                                         |
| ------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------- | ------------------------------------------------------------------- |
| `StoreCaller` (+ `label`, `namespace` fields)                                                                                                    | `pub(crate)` struct, fields `pub(super)` | `pub(crate) use`                                                    |
| `with_store_caller`, `current_store_caller`, `as_current_caller`, `in_background`                                                                | base visibility                          | `pub(crate) use`                                                    |
| `StoreBusy`, `BusyRetry`, `BUSY_RETRY_WINDOW`, `BUSY_READ_ATTEMPTS`, `is_store_busy`, `is_store_busy_pre_dispatch`, `store_busy_message`         | `pub`                                    | `pub use`                                                           |
| `StoreBusy` fields `operation`, `budget`, `dispatched`, `held_by`                                                                                | `pub(super)`                             | n/a                                                                 |
| `HolderMark` + `claim`, `HolderSlot`, `StoreTurn` + `new`, `bounded`, `wait_for_turn`, `warn_if_still_held`                                      | `pub(super)`                             | private `use`                                                       |
| `TurnSlot` (+ `holder`, `last_busy_warn`, `#[cfg(test)] released_holds` fields)                                                                  | `pub(super)`                             | none in production root; tests import it through `turn`             |
| `TurnHolder` (+ `since`, `seen`, `describe_full`), `MAX_TAG_CHARS`, `BUSY_WARN_INTERVAL`, `LONG_TURN_WARN`, `annotate_store_busy`, `read_holder` | `#[cfg(test)] pub(super)`                | `#[cfg(test)] use`                                                  |
| `store_busy_error_for_test`                                                                                                                      | `#[cfg(test)] pub(crate)`                | `#[cfg(test)] pub(crate) use` (called from `guard/semantic.rs:934`) |
| `READ_TURN_BUDGET`                                                                                                                               | private unless M2b needs it              | n/a                                                                 |

The table is a starting point from the consumer-map review; Task 0 confirms each row against
the real call sites and S7 enforces it. `turn.rs` imports `anyhow::Result` and
`std::sync::Arc`, and nothing from the root except what Task 0 proves is needed. The
`LONG_TURN_WARN` doc link to `LadybugStore::watch_held_turn` must be qualified as
`super::LadybugStore::watch_held_turn`.

**Other effects to record, not to fix.** Four `tracing::warn!`/`debug!` sites (about lines
2747, 2800, 2881, 29402) use the implicit `module_path!()` target; after the move the target
is `...::store::ladybug::turn`. Prefix `RUST_LOG` filters keep working and no test asserts the
target, but S8 lists it. Line numbers embedded in holder text change for callers inside
`ladybug.rs`; no test asserts a literal line.

### M2b #878 `limits.rs` + `checkpoint.rs` and M2c #879 `wal_recovery.rs`

Specified to milestone level only. Each gets its own Task 0 and plan after M2a lands, with the
`wal_probe.rs` leaf (D7) first. Carry these into those Task 0 inventories.

M2b: `StoreLimits`, limit resolution, cap-lock and byte-estimation helpers, `CheckpointLatch`
(its private `probe` field is read by `checkpoint_latch_tests.rs:251,327`), `CheckpointRun`,
guarded checkpoint helpers, the write-budget helpers (`write_timeout`,
`migration_write_budget`, `parse_write_queue_wait_ms`, `write_queue_wait_budget`,
`write_turn_budget`, `WRITE_QUEUE_WAIT_*_MS`), `MarkDirtyOnDrop` and root `Dirty`,
`explain_engine_error` and private `BUFFER_POOL_BYTES_IN_USE`, `MAX_WRITE_BUDGET_SECS`,
`MAX_CAP_LOCK_WAIT`, `WriteTimeoutEnvGuard`, `WRITE_TIMEOUT_ENV_LOCK`, `edge_provenance_entry`,
the byte estimators that call root `edge_specs`/`EdgeProvenanceSource`, and re-exports for
`StoreLimits`, `DEFAULT_BUFFER_POOL_BYTES`, `MIN_BUFFER_POOL_BYTES`. `engine_in_flight` and
`engine_stats` stay in the root. The test-only `TURN_WAIT` override stays ahead of the
process-wide `OnceLock` parse.

M2c: `wal_recovery.rs` does not use `fault_injected!` (first use about line 14759, defined
about 14357). `PreservedPair.{active,frozen}` and `QuarantinedSide.{artifact,message}` need
`pub(super)`. `LEAKED_RECOVERY_HANDLES`, `RECOVERY_HANDLE_FLAG_TEST_LOCK`, the
`LAST_RECOVERY_ARM` `thread_local!` (widening it changes a `macro_call` hash) and
`RecoveryArm.name` (already `#[cfg(test)] pub`) need handling. `copy_regular_file_create_new_0600`,
`RecoveryArmId`, `ArmRequest`, `RecoveryArm`, `RECOVERY_ARMS` and `recovery_arm` need root
re-exports. `preserve_wal_pair` and `open_after_quarantine` call root
`LadybugStore::configured_snapshot_retention_count`, and `recover_from_wal_failure` returns
root `OpenProvenance`. Platform gates: about 3 `#[cfg(unix)]`/`#[cfg(not(unix))]` items in
M2b and 10 in M2c **(re-measure)**; keep each gate on its item and build both configurations
where the CI matrix does.

## Specs per slice

Each spec has a command and a defined RED state on the base, or is marked "no red state"
with the reason. A spec with no red state is a regression guard, not evidence that the slice
did anything.

| ID  | Spec                                                                                                                                                                                                              | Command                                                                                                                                                                                                                                                                                                                                                                                                    | RED on base                                                                                                                                                                  |
| --- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| S1  | Test names and ignored state identical to base                                                                                                                                                                    | `cargo test --locked --bin neurostrata-mcp -- --list` and `-- --list --ignored`, both revisions, through the M1 S1 check                                                                                                                                                                                                                                                                                   | no red state (regression guard)                                                                                                                                              |
| S2  | Verifier passes with the slice's move map and approved delta; zero dropped or unexpected items                                                                                                                    | `verify-store-split.py verify --base <manifest> --move-map <map> --approved-delta <delta> --root .`                                                                                                                                                                                                                                                                                                        | run the **target** map and delta against the **unmoved** base: it must fail with missing and unexpected items (an empty map exits 0 on the base, so it is not the red state) |
| S3  | Exactly the slice's `mod x;` lines, each a direct child file; no `mod.rs`, no `include!`                                                                                                                          | slice layout check (new; M1's `check_s3` requires `#[cfg(test)]`)                                                                                                                                                                                                                                                                                                                                          | fails: the file is absent                                                                                                                                                    |
| S4  | Root shrinks by the moved lines within a stated tolerance, with an upper bound as well as a lower one                                                                                                             | layout report, numbers recorded in Task 0                                                                                                                                                                                                                                                                                                                                                                  | fails: no shrink                                                                                                                                                             |
| S5  | Builds, format, lint                                                                                                                                                                                              | `cargo build --locked --bin neurostrata-mcp`, the same with `--tests`, `clippy` with a base-versus-head warning-diff script (to be written; name recorded here), `cargo fmt --all` twice then `git diff --exit-code`, `scripts/check-staged-quality.sh --production-only` (the `staged-production` job: `unused_imports` fails on a test-only import), prettier and shellcheck on changed docs and scripts | no red state                                                                                                                                                                 |
| S6  | Source guards still see the code and still fail on mutants                                                                                                                                                        | guard suites plus per-slice mutation proofs (extend the M1 set). "The spawn-scan guard reads `turn.rs` as production" cannot fail for a zero-spawn file, so it is not asserted                                                                                                                                                                                                                             | mutants only                                                                                                                                                                 |
| S7  | Every pre-existing crate path still resolves, and every item and field visibility equals the exact value in the table                                                                                             | compile-only probe listing each path (probe `#[cfg(test)]` items under both configurations) plus a script that diffs visibility against the table (to be written; the manifest records none)                                                                                                                                                                                                               | the visibility diff fails against the unmoved base for each widened item                                                                                                     |
| S8  | Diagnostics unchanged: `Display` of `StoreBusy`, `StoreCaller::full`, holder text, limit and budget warnings, recovery strings; the four implicit `module_path!` tracing targets are listed as an accepted change | existing tests plus a script hashing the string literals of moved items                                                                                                                                                                                                                                                                                                                                    | no red state                                                                                                                                                                 |
| S9  | Slice tests pass at full thread count and `--test-threads=1`                                                                                                                                                      | `store::ladybug::turn_holder_tests`, `store::ladybug::tests::store_busy`, `store::ladybug::store_migration`, `guard::semantic`                                                                                                                                                                                                                                                                             | no red state                                                                                                                                                                 |
| S10 | `scripts/remediation-eval.sh` suites touching the slice pass with receipts                                                                                                                                        | `store-write-turn` and `store-open-migration` (M2a); `store-size-cap`, `checkpoint-latch` (M2b); `wal-zero-record`, `recovery-provenance`, `backup-no-open` (M2c)                                                                                                                                                                                                                                          | no red state                                                                                                                                                                 |
| S11 | Import graph acyclic over children: no child imports another child's private items and no child-to-child cycle. The root importing children is expected                                                           | import-graph script (to be written; must resolve glob imports and root re-exports and include `#[cfg(test)]` edges)                                                                                                                                                                                                                                                                                        | fails on a seeded back-edge mutant                                                                                                                                           |
| S12 | Open-PR inventory for `src/store/ladybug.rs` at admission, with rollback order                                                                                                                                    | checked list from `gh pr list`; open PR #927 recorded                                                                                                                                                                                                                                                                                                                                                      | n/a                                                                                                                                                                          |

The M1 `check_s6` (production-tree hash) cannot pass when production files change. M2
replaces it with S2 plus per-slice mutation proofs.

**Independence rule.** The move map and approved delta are generated by script from two
inventories, then reviewed by a different model against the diff, and they are pinned by
SHA-256. The pin proves the file was not edited after generation, not that it should have
been approved. The independent evidence is the base-commit manifest (made before the
move), the compile and test results, and the reviewed additions list.

## Task 0: baseline, consumer map, measurements (no moves)

1. Fresh inventory manifest and plain and `--ignored` test lists at `6abfec6c`.
2. Re-measure every **(re-measure)** figure; confirm each item's span, attributes and `cfg`;
   record the `#[track_caller]` and `Location::caller()` sites and where they stay.
3. Confirm the visibility table row by row against real call sites; reconcile with the
   consumer-map review (`turn_holder_tests.rs:18-35,124,282,294,360`, `store_migration.rs:5592`,
   `guard/semantic.rs:9,342,765,834,934`, `server.rs:16038,16049,17737`,
   `guard/validator.rs:139,152`, `guard/testkit.rs:572`).
4. Record the root line count and the expected shrink so S4 has both bounds.
5. Re-run the macro-scope numbers the verifier needs: producers removed from root scope
   (about 1,863 downstream items **(re-measure)**), the macro producers between the two spans
   (about 49), and where `mod turn;` can sit so that textual `macro_rules!` order (notably
   `fault_injected!`) is unchanged.

## Task 1: red evals first

Per slice, write the checks so they fail on the base (S2 with the target map on the unmoved
base, S3, S4, S7, S11), then prove each on mutants: drop an item, rename one without a map
entry, change a `Display` string, leave an item in the root, widen `pub(super)` to `pub`, add
a second `STORE_CALLER`, reorder `StoreTurn`'s drop, add a second `Database` opener (M2c),
remove a recovery-arm dispatch (M2c). The mutant list is written by someone other than the
person who writes the checks; the check writer does not see it until the checks are done.

## Per-step loop (TDD)

1. Red eval; confirm red.
2. Move by script: extend `extract-test-modules.py` (or a new tool) to named items over
   disjoint spans with selective visibility edits and split re-exports. The tool is written
   and tested before it is used.
3. `cargo fmt --all` twice, `clippy`, governed tests for the filters in S9.
4. Regenerate the move map and approved delta from two inventories; review; pin by SHA-256.
5. Two independent reviews on free models different from the builder, then Codex; fix to no
   P1 or P2.

## Risks

1. **Verifier coverage.** It narrows the risk, it does not remove it (contract above).
2. **Visibility drift.** Every widening is a named row; S7 diffs the exact value.
3. **Drop and wait order.** `StoreTurn` and `HolderMark` `Drop` and `wait_for_turn` ordering
   are behaviour. Token-hash equality is the proof; `release()` zeroes the token so there is
   no double warn.
4. **Single definitions.** `STORE_CALLER` and the `SEARCH_PAUSE`/`TURN_WAIT` task-locals each
   keep exactly one definition.
5. **CI.** Required checks on `main`: `build (ubuntu-latest)`, `test (ubuntu)`, `gate-receipt`.
   Also run by the PR: `staged-production`, `staged-quality`, `staged-quality-bash32`, `fmt`,
   the scripts job and the live verifier gate. The live gate is retargeted per slice, in the
   same PR that moves items.
6. **Review size.** M2a moves a few hundred lines; M2b and M2c are larger. Split a slice if
   its diff is not reviewable.
7. **Flake.** `test (ubuntu, shard 2)` AC5 latency flaked once on `main`; do not attribute it
   to M2.
8. **Process cost.** This plan has grown through four review rounds. If M2a's actual move
   needs less than the verifier provides, stop building verifier features.

## Disposition of review findings

| Source                | Finding                                                                                                                                                                                    | Disposition                                                             |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------- |
| v1 verification       | Verifier cannot verify root-to-child moves; item table incomplete; `bounded` cycle; wrong consumers; vague specs; missing suites                                                           | accepted in v2                                                          |
| v2 verification       | Ten corrections (re-export `cfg(test)`, `bounded` visibility, `TurnSlot` fields, M2b/M2c cycle, M2b deps, M2c claim withdrawn, M2-V `mod` rule, CI gate sequencing, spec fixes, extractor) | folded into the body in v2.2                                            |
| Panel P1 architecture | D7 option 2 only defers the cycle; D3 widens for tests; S11 contradicts itself; `READ_TURN_BUDGET` placement                                                                               | D7 to `wal_probe.rs`; D3 to `#[cfg(test)]` exposure; S11 restated; D8   |
| Panel P2 Rust         | Visibility rule does not compile with `pub use`; `module_path!` targets move; wrong counts                                                                                                 | visibility table rewritten; S8 notes targets; counts fixed              |
| Panel P3 `hate`       | M2-V may be over-built versus hash bijection plus compiler                                                                                                                                 | open experiment recorded; contract bounds the verifier                  |
| Panel P4 `mandela`    | Delta generated from the tree it approves; 8 of 12 specs have no red state; S7 and S11 not runnable                                                                                        | independence rule; RED column; S7 and S11 specified as scripts to write |
| Panel P5 verifier     | Corrections not in body; `staged-production` unused-import failure; M2-V macro-scope design incomplete; counts; completeness gaps                                                          | folded in; S5 and S10 extended; Task 0 item 5                           |
| Code panel C1         | 27 reproduced false passes                                                                                                                                                                 | verifier contract and bounded round 2                                   |
| Code panel C2 and C3  | Oversized functions, duplicated parser, undocumented schema, five weak fixtures, live gate skips the delta path                                                                            | verifier round 2 phases 2 and 3                                         |

## Sequencing after M2-V

M2-V round 2 (running) and its re-review. Then Task 0 for M2a with the visibility table
confirmed, the red evals, the extraction tool, and the M2a move. M2b and M2c are re-planned
after M2a lands.
