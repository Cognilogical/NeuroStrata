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
change. Spec first, evals first, then the move. Planning and orchestration are separate from the
subtasks; a reviewer never reviews its own build, and plan verification is independent of
the planner.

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
- **D5 production moves are proven by a small conservation gate** (owner decision,
  2026-12-23). The `verify-store-split.py` rework is dropped: after three rounds it still
  rejected a correct move of the real `StoreCaller` group on scope heuristics, with every
  item hash conserved. M0 gates stay as they are. The pinned M1 approved-delta CI step is
  retired in M2a (owner decision, 2026-12-23): it compared against the pre-M1 tree, so every
  production move failed it.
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

## M2-V: conservation gate for production moves (prerequisite)

`scripts/verify-store-move.py`, a small script beside the M0/M1 verifier, which it reuses
only to parse and hash items. `verify-store-split.py` is not changed.

**A green run proves:**

1. Every base item appears exactly once, at its mapped key, with the same token hash.
2. A changed item is listed with both hashes and differs only in visibility, read at
   declaration position: a `pub` token inside a macro invocation or `macro_rules!` body is an
   argument, not a visibility modifier, so it is never stripped.
   One formatting difference is also accepted: the trailing comma rustfmt adds to a `fn`
   parameter list when a wider visibility makes the signature too long to fit on one line.
3. The only new items are `mod` and `use` items, each listed with its hash.
4. Items move only into modules that held no items at base.
5. Every map and delta entry is used, and no entry is listed twice.
6. Every module that receives moved items is declared by a `mod` chain from
   `store::ladybug`, and each link is a `mod x;` that loads a file. An inline `mod x { }`
   loads no file, so it leaves the file it names as an orphan.
7. A newly added destination `mod` carries no attributes.
8. A moved item keeps the module gate it had at base: a destination chain gated by
   `#[cfg(..)]` or `#![cfg(..)]` fails when the source module was not gated the same way, so
   moved code cannot be compiled out of production builds.

`--base` is a source root, the tree the slice starts from, and not a manifest: a manifest
generated from any tree proves nothing about the real base, and without the base tokens the
visibility-only rule is unprovable. Only `src/store/ladybug.rs` and
`src/store/ladybug/**/*.rs` are examined, so items added outside them are not seen by this
gate; those are left to the compiler, the tests and the reviewers.

**CI.** `verify-store-move.py ci` gates a change only when it adds or modifies a
`docs/superpowers/plans/*-move-map.json` (with its `*-move-delta.json`), comparing HEAD,
read through `git archive HEAD` rather than the working tree, against the merge base. The
trigger is read from `git diff --name-status -z --no-renames`, so a path with a space or a
non-ASCII name still triggers, and a change that deletes a marker fails. A change without a
marker passes. The gate is opt-in, so reviewers require the marker on every slice PR. It
replaces a pinned standing gate, which would have failed any unrelated edit to the store.

**It does not prove** name, trait-method or macro resolution. Those are carried by `rustc`,
clippy, the tests (S9), the visibility diff (S7) and the review of the listed additions.
Two reviewers read every added `use` and every listed change.

**Exit criteria:** its tests pass, including a move of the three real M2a spans taken from
`git archive 6abfec6c`, one failing mutant per rule, and the `ci` cases with and without a
marker.

## Slice scope

Item tables are rebuilt in Task 0 from a fresh inventory. Known at `6abfec6c`.

### M2a #877 `turn.rs`

Three spans at `6abfec6c`, 43 items and 618 item lines (658 with separators): about
2431-2889, 28900-28904 (`READ_TURN_BUDGET`) and 29240-29433. Items: `StoreCaller` + impl, `MAX_TAG_CHARS`, `one_line`, `one_line_compose`,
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
(E0364/E0603), so re-exported items keep `pub` or `pub(crate)`.

| Item or field                                                                                                                                    | In `turn.rs`                                                    | Root import                                                                                      |
| ------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| `StoreCaller` (+ `label`, `namespace` fields)                                                                                                    | `pub(crate)` struct, fields `pub(super)`                        | `use` only where production names it, else `#[cfg(test)] use` (an unused `pub(crate) use` warns) |
| `with_store_caller`, `current_store_caller`, `as_current_caller`, `in_background`                                                                | base visibility                                                 | `pub(crate) use`                                                                                 |
| `StoreBusy`, `BusyRetry`, `BUSY_RETRY_WINDOW`, `BUSY_READ_ATTEMPTS`, `is_store_busy`, `is_store_busy_pre_dispatch`, `store_busy_message`         | `pub`                                                           | `pub use`                                                                                        |
| `StoreBusy` fields `operation`, `budget`, `dispatched`, `held_by`                                                                                | `pub(super)`                                                    | n/a                                                                                              |
| `HolderMark` + `claim`, `HolderSlot`, `StoreTurn` + `new`, `bounded`, `wait_for_turn`, `warn_if_still_held`                                      | `pub(super)`                                                    | private `use`                                                                                    |
| `TurnSlot` (+ `holder`, `last_busy_warn`, `#[cfg(test)] released_holds` fields)                                                                  | `pub(super)`                                                    | none in production root; tests import it through `turn`                                          |
| `TurnHolder` (+ `since`, `seen`, `describe_full`), `MAX_TAG_CHARS`, `BUSY_WARN_INTERVAL`, `LONG_TURN_WARN`, `annotate_store_busy`, `read_holder` | `pub(super)`, not gated: production code in `turn.rs` runs them | `#[cfg(test)] use`                                                                               |
| `store_busy_error_for_test`                                                                                                                      | `#[cfg(test)] pub(crate)`                                       | `#[cfg(test)] pub(crate) use` (called from `guard/semantic.rs:934`)                              |
| `READ_TURN_BUDGET`                                                                                                                               | `pub(super)`: four production sites in the root use it          | private `use`, not gated                                                                         |

Task 0 confirmed the `turn.rs` imports (`anyhow::Result`, `std::sync::Arc`) and that
`mod turn;` has no macro-order constraint. The table is a starting point; Task 0 confirms each row against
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

| ID  | Spec                                                                                                                                                                                                              | Command                                                                                                                                                                                                                                                                                                                                                                                                    | RED on base                                                              |
| --- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| S1  | Test names and ignored state identical to base                                                                                                                                                                    | `cargo test --locked --bin neurostrata-mcp -- --list` and `-- --list --ignored`, both revisions, through the M1 S1 check                                                                                                                                                                                                                                                                                   | no red state (regression guard)                                          |
| S2  | Verifier passes with the slice's move map and approved delta; zero dropped or unexpected items                                                                                                                    | `verify-store-move.py --base <base source root> --move-map <map> --delta <delta> --root .`, the base root unpacked with `git archive <base commit>                                                                                                                                                                                                                                                         | tar -x -C <dir>`                                                         | run the **target** map and delta against the **unmoved** base: it must fail with missing and unexpected items (an empty map exits 0 on the base, so it is not the red state) |
| S3  | Exactly the slice's `mod x;` lines, each a direct child file; no `mod.rs`, no `include!`                                                                                                                          | slice layout check (new; M1's `check_s3` requires `#[cfg(test)]`)                                                                                                                                                                                                                                                                                                                                          | fails: the file is absent                                                |
| S4  | Root shrinks by the moved lines within a stated tolerance, with an upper bound as well as a lower one                                                                                                             | layout report, numbers recorded in Task 0                                                                                                                                                                                                                                                                                                                                                                  | fails: no shrink                                                         |
| S5  | Builds, format, lint                                                                                                                                                                                              | `cargo build --locked --bin neurostrata-mcp`, the same with `--tests`, `clippy` with a base-versus-head warning-diff script (to be written; name recorded here), `cargo fmt --all` twice then `git diff --exit-code`, `scripts/check-staged-quality.sh --production-only` (the `staged-production` job: `unused_imports` fails on a test-only import), prettier and shellcheck on changed docs and scripts | no red state                                                             |
| S6  | Source guards still see the code and still fail on mutants                                                                                                                                                        | guard suites plus per-slice mutation proofs (extend the M1 set). "The spawn-scan guard reads `turn.rs` as production" cannot fail for a zero-spawn file, so it is not asserted                                                                                                                                                                                                                             | mutants only                                                             |
| S7  | Every pre-existing crate path still resolves, and every item and field visibility equals the exact value in the table                                                                                             | compile-only probe listing each path (probe `#[cfg(test)]` items under both configurations) plus a script that diffs visibility against the table (to be written; the manifest records none)                                                                                                                                                                                                               | the visibility diff fails against the unmoved base for each widened item |
| S8  | Diagnostics unchanged: `Display` of `StoreBusy`, `StoreCaller::full`, holder text, limit and budget warnings, recovery strings; the four implicit `module_path!` tracing targets are listed as an accepted change | existing tests plus a script hashing the string literals of moved items                                                                                                                                                                                                                                                                                                                                    | no red state                                                             |
| S9  | Slice tests pass at full thread count and `--test-threads=1`                                                                                                                                                      | `store::ladybug::turn_holder_tests`, `store::ladybug::tests::store_busy`, `store::ladybug::store_migration`, `guard::semantic`                                                                                                                                                                                                                                                                             | no red state                                                             |
| S10 | `scripts/remediation-eval.sh` suites touching the slice pass with receipts                                                                                                                                        | `store-write-turn` and `store-open-migration` (M2a); `store-size-cap`, `checkpoint-latch` (M2b); `wal-zero-record`, `recovery-provenance`, `backup-no-open` (M2c)                                                                                                                                                                                                                                          | no red state                                                             |
| S11 | Import graph acyclic over children: no child imports another child's private items and no child-to-child cycle. The root importing children is expected                                                           | import-graph script (to be written; must resolve glob imports and root re-exports and include `#[cfg(test)]` edges)                                                                                                                                                                                                                                                                                        | fails on a seeded back-edge mutant                                       |
| S12 | Open-PR inventory for `src/store/ladybug.rs` at admission, with rollback order                                                                                                                                    | checked list from `gh pr list`; open PR #927 recorded                                                                                                                                                                                                                                                                                                                                                      | n/a                                                                      |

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
5. Confirm where each `mod turn;` can sit so that textual `macro_rules!` order (notably
   `fault_injected!`) is unchanged; rustc enforces it.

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
5. Two independent reviews by reviewers other than the builder, then the PR bots; fix to no
   P1 or P2.

## Risks

1. **Gate coverage.** The gate proves conservation only; see what it does not prove above.
2. **Visibility drift.** Every widening is a named row; S7 diffs the exact value.
3. **Drop and wait order.** `StoreTurn` and `HolderMark` `Drop` and `wait_for_turn` ordering
   are behaviour. Token-hash equality is the proof; `release()` zeroes the token so there is
   no double warn.
4. **Single definitions.** `STORE_CALLER` and the `SEARCH_PAUSE`/`TURN_WAIT` task-locals each
   keep exactly one definition.
5. **CI.** Required checks on `main`: `build (ubuntu-latest)`, `test (ubuntu)`, `gate-receipt`.
   Also run by the PR: `staged-production`, `staged-quality`, `staged-quality-bash32`, `fmt`,
   the scripts job and the move gate, which each slice PR arms with its marker.
6. **Review size.** M2a moves a few hundred lines; M2b and M2c are larger. Split a slice if
   its diff is not reviewable.
7. **Flake.** `test (ubuntu, shard 2)` AC5 latency flaked once on `main`; do not attribute it
   to M2.
8. **Process cost.** This plan has grown through four review rounds. If M2a's actual move
   needs less than the gate provides, stop building gate features.

## Disposition of review findings

Rows that mention verifier rounds are superseded by D5 (2026-12-23).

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

The M2-V gate and its review. Then Task 0 for M2a with the visibility table
confirmed, the red evals, the extraction tool, and the M2a move. M2b and M2c are re-planned
after M2a lands.
