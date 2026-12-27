# M5.1 tooling: the checks the test split needs before it moves a test

Issue #885, parent #858; entry point of the M5.1 test split. This spec covers the first commit only: five checks and
the data they read. It renames no test, moves no file, and touches none of `ladybug.rs`, `tests.rs`, `store_migration.rs` or
`ontology_projection_tx_tests.rs`. Facts
verified on `b79f69bd` (`m5.1/tooling`, main); every `path:line` is that commit.

## 1. Problem

M5.1 renames 795 tests into `src/store/ladybug/tests/**` and deletes two files. Nothing can prove afterwards that no
test fell out of a filter, that the test/production boundary survived, or that no test file is unmapped or oversized
— section 9's first three risks.

| In                                                                     | Out                                                                 |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------- |
| E2 rename check, E3 boundary check, C1 suite coverage, E11 index check | The split, the registry rewrite, the marker triplet                 |
| Generator and committed assignment table, validated only               | Running the generator, any test file                                |
| Five self-tests, run by hand                                           | CI edits (they land with the artifacts); R's ratchet; M5.0 (merged) |

## 2. What holds today

**Entry state.** M5.0 is merged as `42cf6f7c2` (#1015): `removals` in the gate (`verify-store-move.py:178`),
`scripts/check-impl-spans.py`, a spawn guard that skips nested test children (`turn_holder_tests.rs:1057-1070`). R is
absent: `grep ratchet` over `.github/` and `scripts/` finds nothing and 34 tracked `.rs` files are at or above 3,000
lines (`wc -l` over `git ls-files '*.rs'`), so the entry gate "M5.0 and R merged" is half met.

**Hosts.** `verify-store-split.py` has the tokenizer (`:227`, `:376`), the item scan (`:1530`, dict `:936-968`), the
test-file predicate (`:3997-4002`), three subcommands (`:4811-4856`), the exit-1 convention (`:4859-4875`), and
refuses `mod.rs` (`:4607-4615`), so `tests.rs` stays the module root; its report here is 44 files, 4 violations, all
size. `verify-store-move.py` is marker-driven (`:80`), hashes items, and has no module tree, so
it cannot host E3. `remediation-eval.sh --check-names` re-runs each command with `--list` (`:157-166`) and only asks
that expected names appear (`:168-202`): a filter that narrows still passes. `test_verify_store_split.py:47-54` pins
the list command and parse rule, `check-impl-spans.py:13-17` the house exit-code shape. No `docs/features-api/store-areas.json`,
`docs/features-api/store-index.md` or rename map exists.

**Count drift since `675ca3eb`**, from `area-assign.py` re-run in a temp copy with this worktree as argument: it
aborts with `AssertionError: ('tests', [575], [])`, because `tests.rs` holds 575 tests and 37,236 lines, not 574 and
37,196. The unassigned test is `local_macro_pattern_allowlisted_vec_preserves_open` at `tests.rs:35556` (#985).
`store_migration.rs` (158 tests, 9,853 lines) and `ontology_projection_tx_tests.rs` (62, 4,210) are unchanged;
`ladybug.rs` moved 12,771 → 12,775; `turn_holder_tests.rs` gained a test in #1015, so the siblings hold 103 and the
total is 898. Its line-pinned `SCANNER` (`area-assign.py:231`) is 23 lines behind — the source-guard
helper block now starts at `tests.rs:27901`. Registry counts are unchanged: 33 suites, 129 paths (127 unique), 58
filtering commands (17 `--exact`) in 14 suites.

## 3. Conventions

- **List file**: UTF-8 text, one full test path per line, captured from `RUSTC_WRAPPER='' cargo test --locked --bin
neurostrata-mcp -- --list` and `… -- --list --ignored`; parse by stripping `: test`
  (`test_verify_store_split.py:50-54`, `remediation-eval.sh:164-166`). Checks never run cargo.
- **Rename map** (input to 4.1, 4.2; written by the generator next commit): `{"schema_version":1,"base_commit":"<sha>",
"renames":{"<old full path>":"<new full path>"}}`.
- **Command grammar**: all 162 commands carry one positional filter; `--exact` and `--skip` follow `--`; three target
  `--test` binaries (suites `tracked-upgrades`, `recall-fanout`, `semantic-evaluation`) and select nothing from the
  `--bin neurostrata-mcp` list.
- **Exit codes**: new scripts 0 pass, 1 a rule failed, 2 unusable input; `verify-cfg-boundary.py` keeps
  its host's 0/1 except that a site file (`--expect`/`--base`) that is not valid UTF-8 or repeats an object key
  is 2. **Strict JSON**: every JSON input (registries, rename map, supersets, areas file, site files) is
  read as UTF-8 and refuses a repeated object key with exit 2 and no traceback; the generator's assignment
  table is the one exception, where a repeated key stays `duplicate row` (exit 1). **Determinism**:
  artifacts sorted, LF, no timestamps, byte-identical between runs.
- **Shared attribute spellings**: `scripts/store_rust_attrs.py` (loaded by path, registered in
  `sys.modules` before `exec_module`, like the parser) is the one copy of the attribute readers used by
  `verify-cfg-boundary.py`, `verify-store-index.py` and `gen-store-test-split.py`: raw identifiers
  (`r#test`, `r#cfg`) normalize to their plain spelling, and `cfg(test,)` counts as exactly `cfg(test)`.
- **Root test modules** are `#[cfg(test)] mod name;` declarations at root scope of `ladybug.rs` only — a mod
  nested inside another mod does not count, whatever its leaf name.
- **Mounted test modules** are file modules declared `#[cfg(test)] mod name;` by a child file. They are test
  code too, named by their full module path, so the leaf name never exempts an unrelated file.
- **Unscannable sources**: `include!` anywhere in the store tree is refused (the scanners cannot see past
  it; `module_path!`/`file!`/`line!` stay allowed), as is `#[path]` in `verify-store-index.py`.

## 4. Items

### 4.1 `scripts/verify-test-rename.py` (E2)

Nothing compares a base list to a head list, so a rename that drops a test is invisible.

```
python3 -I scripts/verify-test-rename.py \
  --old-list OLD --new-list NEW --old-ignored OLD_IGNORED --new-ignored NEW_IGNORED \
  --map docs/superpowers/plans/2026-12-20-ladybug-test-rename-map.json
```

Inputs: four list files and one map; output `names: <n> mapped, <m> ignored` or one `error: <rule>: <detail>` per
problem; nothing written. Rules: each old name has one entry — runnable and old-ignored alike, so an
old-ignored name with no map entry is `unmapped:` too; no entry names a test absent from the old list; no two
olds share a target; every target is in the new list; every new name is some target — runnable and new-ignored
alike, so a new-ignored name no entry targets is `added:` even when it is absent from the new runnable list;
mapped old-ignored equals new-ignored. Exit 0 clean; 1 a rule failed; 2 unusable input (missing file, empty
list, repeated name in one file, malformed map, non-UTF-8 input, repeated key in the map). Messages: `unmapped:`,
`dropped: <old> -> <target>`, `added: <new>`, `duplicate: <target> from <a> and <b>`, `newly ignored:`,
`no longer ignored:`, `stale map entry:`.

**Red-first fixtures** (temp dir of four lists, a map, one run): 1. clean three renames → 0. 2. dropped target → 1
`dropped`. 3. added name → 1 `added`. 4. two olds, one target → 1 `duplicate`. 5. old with no entry → 1 `unmapped`. 6. mapped target ignored only at head → 1 `newly ignored`; 7. its mirror → 1. 8. key absent from old list → 1 `stale
map entry`. 9. repeated name in a list → 2. 10. empty list → 2. 11. missing list → 2. 12. map without `renames` → 2. 13. real pair: the `675ca3eb` list against this tree with an empty map → 1 `unmapped` for each of 795, and 0 with the
identity map — the fixture that proves the check fires on today's unrenamed tree.

**Files**: `scripts/verify-test-rename.py`, `scripts/test_verify_test_rename.py`; **acceptance**: its self-test green,
fixture 13 run by hand.

### 4.2 `scripts/verify-suite-coverage.py` (C1)

`--check-names` cannot see a selection narrow, and the split rewrites 58 filters. `store-write-turn` is the live case:
its filter `store::ladybug::tests::store_busy` selects 16 tests that split 10 into `turn/busy_reads`, 6 into
`turn/write_deadline`.

```
python3 -I scripts/verify-suite-coverage.py \
  --old-list OLD --new-list NEW --old-ignored OLD_IGNORED --new-ignored NEW_IGNORED \
  --base-registry BASE_REG.json --registry eval/registry.json \
  --map MAP.json --supersets SUPERSETS.json [--suite NAME ...]
```

A command is split into words as a shell splits it. One that uses shell syntax (expansion, chaining, redirection,
globs, comments, an open quote) or does not start with `cargo test` is exit 2. Selection: positional tokens before `--` minus `cargo test --locked --bin neurostrata-mcp` (the `--bin=neurostrata-mcp` spelling works too), plus `--exact` and
`--skip NAME` after `--`; a name is selected when a positional filter matches it (equality under `--exact`, substring
otherwise) and no skip value matches it the same way. **At most one positional filter before `--`** (cargo accepts one
TESTNAME); more than one is exit 2. An `=` form is accepted only on options that take a value (`--bin=`, `--test=`,
`--skip=`, `--test-threads=`); on a flag — `--exact=…`, `--locked=…`, `--nocapture=…` — it is exit 2. Commands without
`--bin neurostrata-mcp` are skipped, but one naming a store
test module is exit 2. Per suite: mapped old runnable selection ⊆ new runnable selection (`drop:`); the excess must be
declared in `supersets.suites[<suite>].tests` (`undeclared:`); a declared name that is not an excess is `stale
superset:`; the same three rules apply to ignored names via `.ignored` (an ignored-side gain is `undeclared:`, a declared
ignored name that is not a gain is `stale superset:`). A runnable list (`--old-list`, `--new-list`)
with no test name is exit 2; the ignored lists may be empty. All JSON inputs are strict (a repeated key or non-UTF-8
input is exit 2). Supersets schema:
`{"schema_version":1,"suites":{"<suite>":{"tests":[…],"ignored":[…]}}}`; a suite absent from it is an error only when
it has an excess. Every suite in the base registry must exist in the head registry
(`suite removed: <name>`). Rewritten filters have no identity to pair on, so commands are checked two ways, each
reported as `command removed: <suite>: <command>`: a head suite with fewer commands than its base suite reports every
base command it no longer holds verbatim; a base command that does not target `--bin neurostrata-mcp` must be held
verbatim whatever the counts, so dropping one at an equal head count is reported too. Exit 1. Selection follows the
test harness: `--exact`
applies to skips as to filters, no positional filter selects every name, and a command naming neither `--bin` nor
`--test` runs the binary too. Output `coverage: 33 suites, 14 affected`; exit 0/1/2.

**Red-first fixtures**: 1. identity tree → 0. 2. `store-write-turn` rewritten to both filters → 0. 3. the same with
`turn/write_deadline` omitted → 1 `drop`, naming its six tests. 4. a broad filter that gains a test → 1 `undeclared`,
0 once declared. 5. stale superset entry → 1. 6. an `--exact` filter whose name changed → 1 `drop`. 7. a `--skip`
hiding a matched name → selected on neither side. 8. unknown `--suite`, missing base registry, bad JSON → 2. 9. a new
list missing a renamed test → 1. 10. base registry with `store-write-turn`, head without it → 1 `suite removed`;
head with one of its commands dropped → 1 `command removed`. **Files**: the script, `scripts/test_verify_suite_coverage.py`.

### 4.3 `scripts/verify-cfg-boundary.py` (E3)

A new script. It imports the tokenizer, module tree, item scan and test-file predicate from `verify-store-split.py`
by path, as `verify_m1_test_extraction.py:60-84` does, and writes no second parser. Neither that script nor its
self-test may grow: both are over the 3,000-line ceiling and on the size ratchet's list. The move gate is rejected as
host: no module tree, marker-coupled.

```
python3 -I scripts/verify-cfg-boundary.py --root . \
  [--out SITES.json] [--expect CFG_DELTA.json] [--base SITES.json]
```

Here a **test file** is one under `tests.rs` or `tests/**` (`:3997-4002`), or the file of a `#[cfg(test)]`
module declared at any depth under `src/store/ladybug/`; the sibling test files are therefore test files. A
**cfg(test) module** is a `#[cfg(test)] mod name;` declared at any scope in the store tree — its full module
path (parent :: name) marks only the file(s) holding that exact module's items as test files, never an
unrelated production file that shares the leaf name. The gate is exactly
`cfg(test)` (`cfg(test,)` included), and an inline module does not make its declaring file a test file. An
inline `#[cfg(test)] mod name { … }` also registers its full module path in the test-module prefixes used
to resolve `use` imports, so a production `use` of that inline module's items is still flagged. The file of a
**mounted test module** is a test file as well.

A **site** is `(path, item key)` for every item whose attributes carry a `cfg` predicate mentioning `test` at any
depth, predicate whitespace-collapsed; keys come from the existing scan (`:936-968`), e.g.
`mod:store::ladybug::tests`. Hard rules: the root `mod tests;` (`ladybug.rs:9696-9697`) carries exactly one
`#[cfg(test)]`; no `#[test]`/`#[tokio::test]` in a non-test file; no `use` in a non-test file names a
test module (`super::tests`, `crate::store::ladybug::tests`) — tests may import tests, production may not — and the
`use` is read wherever it sits, module level or inside a fn body, const block or other block, with `self::super::…`
resolved and no trailing `::self` printed, exempting only code gated exactly `cfg(test)`, the use itself or an
enclosing module. The walk checks `use` import declarations only, not qualified path expressions
(`crate::store::ladybug::tests::seed()` in expression position is not an import and is not flagged). A pending
`#[cfg(test)]` attribute is scoped per delimiter frame: `delim_stack` holds the open `(` `[` `{`, and
`angle_stack` / `where_stack` hold one entry per frame plus one outer entry. Each pending attribute records
`(body, delim_depth, angle_depth)` where it was read. A `<` increments the top angle depth only when a
lookahead scan confirms a matching generic closer (`>`, `>=`, `>>=`) before any statement, expression or
match-arm terminator (`;`, `{`, `}`, `)`, `]`, `=>`, `&&`, `||`, `let`, `return`, `use`, `pub`, `mod`,
`struct`, `enum`, `trait`, `impl`, `match`, `if`, `else`, `while`, `for`, `loop`), skipping balanced `(…)`
and `[…]` groups — so a comparison like `a < b` never skews scoping. `>`, `>=` and `>>=` decrement the top
angle depth (by 1, 1 and 2 respectively) and drop pending attributes at the current delimiter depth whose
recorded angle depth exceeds the new value. `;` drops pending attributes at the current delimiter depth
regardless of angle depth and resets the top angle and where state. `{` gates the block on a pending
attribute at the exact current delimiter depth with angle depth 0, then resets the outer frame's angle and
where state and pushes a fresh frame; `}` pops the frame, resets the outer state, drops pending attributes
enclosed by the closed brace, and clears all pending state. `(` and `[` push a fresh frame; `)` and `]`
pop it and drop pending attributes enclosed by the closed delimiter. A `,` inside a generic group (angle
depth > 0) drops pending attributes at that exact delimiter-and-angle scope; a `,` inside a non-where
delimiter group drops pending attributes at that delimiter depth with angle depth 0; a `,` in a `where`
clause at any brace depth preserves them, so an item-level `#[cfg(test)]` survives where-clause predicates.
An attribute on a parameter, generic, match arm, struct field or array element never gates the enclosing
block, while a `;` inside `[u8; 4]` at a deeper delimiter depth never clears an item-level attribute. An
unparseable `use` in non-exempt production code fails closed (exit 1) rather than being silently ignored.
Every site's key resolves. `include!` anywhere in the store tree is refused (exit 1). Delta rules with `--expect`: the current set equals the file's `sites`
as a set and in canonical `(path, item)` order, and a site present on both sides must carry the same `cfg` text
(`cfg changed: <item>`); with `--base`, `changes` describes exactly the difference. Site file:
`{"schema_version":1,"pinned_base":"675ca3eb","sites":[{"path","item","cfg"}],"changes":{"additions":[{"path","item"}],"removals":[…]}}`,
committed next commit as `docs/superpowers/plans/2026-12-25-ladybug-m51-cfg-delta.json`. Exit 0/1 with
`error: <rule>`; a malformed `--expect`/`--base` is 1, the parser's own convention, while a site file that is not
valid UTF-8 or repeats an object key is 2. The layout schema and the host
script do not change.

**Red-first fixtures** (temp trees): 1. today's tree, no `--expect` → 0,
recording 15 root `#[cfg(test)]` mods. 2. `#[cfg(test)]` removed from `mod tests;` → 1. 3. a `#[test]` fn in
`turn.rs` → 1. 4. `use super::tests::X;` in `turn.rs` → 1. 5. `--expect` missing a site → 1 `missing site`. 6. an
extra site → 1 `unexpected site`. 7. unsorted `sites` → 1 `unsorted`. 8. `--base` plus a mismatched `changes` → 1. 9. a new `#[cfg(test)] mod extra;` at the root → 1 — with its file present this needs
`--expect` (the new site is then `missing site`); without `--expect`, or with the module file missing
(`unresolved site`), it fails on its own. 10. malformed `--expect` JSON → 1. **Files**:
`scripts/verify-cfg-boundary.py`, `scripts/test_verify_cfg_boundary.py`.

### 4.4 `scripts/verify-store-index.py` and `docs/features-api/store-areas.json` (E11)

`docs/features-api/store-areas.json`, hand-written for the 22 areas: `test` is a file for a single-file area (`checkpoint`,
`intake`, `mutate`) and a directory otherwise; `production` is many-to-many, starting from the plan's area table (section 5, "Area index"); `untested` carries a reason per file.

```json
{
  "schema_version": 1,
  "module_root": "src/store/ladybug/tests.rs",
  "root_test_modules": [
    "tests",
    "store_identity",
    "identity_properties",
    "store_limits_tests",
    "checkpoint_latch_tests",
    "valid_to_tests",
    "turn_holder_tests",
    "wal_zero_record",
    "wal_semantic_loss",
    "wal_preservation",
    "fault_injection",
    "alias_race_hook",
    "managed_projection_probe"
  ],
  "areas": {
    "turn": {
      "test": "src/store/ladybug/tests/turn",
      "production": ["src/store/ladybug/turn.rs"],
      "sibling_modules": ["turn_holder_tests"],
      "untested": [{ "path": "…", "reason": "…" }]
    }
  }
}
```

```
python3 -I scripts/verify-store-index.py index --root . --areas docs/features-api/store-areas.json --check
python3 -I scripts/verify-store-index.py index --root . --areas docs/features-api/store-areas.json \
  --out docs/features-api/store-index.md
```

Rules, each one `error: <rule>: <detail>`: `module_root` exists, holds no test attribute (reported as `test in
module root`, not `oversize`), and is within 2,000 lines
and 120,000 UTF-8 bytes; every file under `tests/**` sits inside exactly one area's `test` subtree (`unmapped test
file`, `two areas`); every other `.rs` under the store is in some area's `production` or `untested` (`unmapped
production`); the files of the modules in `root_test_modules` are test files, claimed by that list and not by
`production` or `untested`; every listed path exists (`missing path`); every test file is within 2,000 lines and 120,000 bytes
(`oversize`, fixtures for `tests.rs` and a helper file); an area's `test` holds at least one test attribute (`empty
area`); an `untested` entry is refused when any test file contains a whole-word identifier the file declares and no other
production file does (`refused untested`; the declared names include `macro_rules!` and `union` names; name-based, may miss calls); every root-scope `#[cfg(test)] mod` is in
`root_test_modules` (`unknown root test module`), and every `root_test_modules` entry is such a root declaration
(`root test module not declared`); an area claims a mounted test module in its optional
`mounted_test_modules` list; every mounted module is claimed by exactly one area (`unmapped test file`,
`two areas`), a claim nothing mounts fails, and a mounted module is in neither `production` nor `untested`
(`unmapped production`); `include!` or a `#[path]` attribute anywhere in the store tree is exit 2; the areas
file is strict JSON (repeated key, non-UTF-8 → exit 2); `--check` regenerates and compares bytes with `docs/features-api/store-index.md`
(`hand-edited index`, first differing line named). The index lists, per area sorted, the test path, production files,
sibling modules, untested entries with reasons and the run filter `store::ladybug::tests::<area>` — no test names, no
counts; it proves mapping and existence, not usage.

Two kinds of file sit outside every area's directory and are still accepted: `tests/<area>.rs`, the module file of a
directory area, which belongs to that area; and `tests/common.rs` with `tests/common/**`, helpers that two or more areas
use, which are size-checked and hold no test (`test in shared module`).

The coverage check (4.2) accepts only `--locked`, `--bin` and `--test` before `--`, and `--exact`, `--skip`,
`--test-threads` and `--nocapture` after it. Any other option may change which tests run, so it is exit 2.

**Red-first fixtures** (temp trees): 1. clean → 0. 2. `tests.rs` over 2,000 lines → 1. 3. a helper file over 120,000
bytes → 1. 4. unclaimed test or production file → 1 (two fixtures). 5. missing path → 1. 6. area with no tests → 1. 7. file in two areas → 1. 8. one edited byte in the index → 1. 9. refused `untested` entry → 1, accepted one → 0. 10. new root `#[cfg(test)] mod` → 1. 11. missing or malformed areas file → 2. **Files**: the script,
`scripts/test_verify_store_index.py`, `docs/features-api/store-areas.json`; `docs/features-api/store-index.md` follows next commit.

### 4.5 `scripts/gen-store-test-split.py` and the assignment table

The table is keyed by the full old test path; `helpers` is an optional override (without it a helper goes to
`common/` when two or more areas reach it, to `<area>/support.rs` when the area has a folder, else the area file):

```json
{
  "schema_version": 1,
  "pinned_base": "675ca3eb",
  "tests": {
    "store::ladybug::tests::store_busy::a_read_behind_a_held_turn_reports_busy_not_empty": "turn/busy_reads"
  },
  "helpers": { "fn:store::ladybug::tests::seed_form_scan_fixture": "common" }
}
```

```
python3 -I scripts/gen-store-test-split.py check-table --root . \
  --assignments docs/superpowers/plans/2026-12-25-ladybug-m51-test-assignments.json \
  --areas docs/features-api/store-areas.json
```

`check-table` is read-only and is this commit's proof that the table is complete: every test in the three sources has
exactly one row (795 today: 575 + 158 + 62; a repeated key is `duplicate row`, exit 1 — the table is the one JSON
input that keeps that rule instead of exit 2); every row names a test that exists (`unknown test`); every destination is
an area of `docs/features-api/store-areas.json` of the right shape (`bad destination`: a topic under a single-file area, a bare
name or an empty topic for a folder area); no two sources share a full path (`duplicate test name`); every area receives a row (`empty
area in table`); every helper pin names a helper (`unknown helper`); every `sibling_modules` entry is one of the areas
file's `root_test_modules` (`sibling not a root test module`, exit 1); a missing `module_root` or `root_test_modules`
in the areas file is exit 2, not a default; `include!` anywhere in the scanned store tree is exit 2; the areas file
itself is strict JSON (repeated key, non-UTF-8 → exit 2). Output `table: 795 tests, 22 areas, 126 files`;
exit 0/1/2. Rows come from `area-names.txt` at `675ca3eb` with `area-assign.py:210-229`'s six overrides and nine merges
applied, plus one row the plan predates: `local_macro_pattern_allowlisted_vec_preserves_open` →
`source_guards/wal_census` (it sits beside the wal-census negative tests and calls
`check_wal_recovery_modules_contract`, `tests.rs:35556-35567`).

`write` (next commit, never run here) runs in a fixed order: emit area files, area module files, `common/`, support
files and the `mod` lines in `tests.rs`; delete the two source files and their root `mod` lines; run `rustfmt --edition
2021` on every generated or edited file; only then hash items with the guard's own parser, imported by path as
`verify_m1_test_extraction.py:60-84` does, and write the marker triplet, rename map, registry rewrite and the index
via `verify-store-index.py --out`. It refuses to run when a destination exists, `rustfmt` is absent or fails, or
`check-table` fails; two runs on one base are byte-identical.

`unplaceable test`: a source holds more test attributes than test functions (one written inside a macro), so the split
would drop it. The coverage check refuses `--skip` before `--` and filters after it (exit 2), refuses more than one
positional filter before `--`, and accepts an `=` form only on value options (`--bin=`, `--test=`, `--skip=`,
`--test-threads=`), since it would misread the rest. The boundary check exempts a `use` only when its gate is exactly
`cfg(test)` — the use itself or an enclosing item or module — and reads `use` wherever it sits, not only as a module-level
item: a production path to a test module without `use` is left to the compiler.

**Red-first fixtures** (temp fixture repo, two sources, one table): 1. complete → 0. 2. one test unassigned → 1
`unassigned`. 3. stale row → 1. 4. unknown area → 1. 5. bad destination → 1. 6. duplicate name → 1. 7. empty area →

1. 8. unknown helper pin → 1. 9. missing table → 2. The `write` fixtures (twice → identical bytes; an existing destination
      → refused) land with `write` in the next commit. **Files**: the script, `scripts/test_gen_store_test_split.py`, the table under `docs/superpowers/plans/`.

## 5. Implementation order

Five pieces with disjoint file sets. All of them are new files.

| Piece     | Owns                                                                                        | Depends on      |
| --------- | ------------------------------------------------------------------------------------------- | --------------- |
| P1, E2    | `verify-test-rename.py`, `test_verify_test_rename.py`                                       | §3 grammar      |
| P2, C1    | `verify-suite-coverage.py`, `test_verify_suite_coverage.py`                                 | §3 grammar      |
| P3, E3    | `verify-cfg-boundary.py`, `test_verify_cfg_boundary.py`                                     | —               |
| P4, E11   | `verify-store-index.py`, `test_verify_store_index.py`, `docs/features-api/store-areas.json` | —               |
| P5, table | `gen-store-test-split.py`, `test_gen_store_test_split.py`, the table                        | P4's area names |

P5 reads `docs/features-api/store-areas.json` only in `check-table`; while P4 is in flight it uses a fixture copy of the §4.4
schema, and the last step switches to the real file. No file has two owners, and no CI file changes here: the
artifact-backed runs (real lists and map, `--expect` delta, `--out` index, generator `write`) cannot pass until the
next commit creates the files they name, so their wiring belongs there. Local acceptance: green
`scripts/test_verify_test_rename.py`, `scripts/test_verify_suite_coverage.py`, `scripts/test_verify_cfg_boundary.py`, `scripts/test_verify_store_index.py`, `scripts/test_gen_store_test_split.py`.

## 6. Settled and carried over

- `tests.rs` stays the module root (`mod.rs` is refused, `verify-store-split.py:4607-4615`) and is exempt from the
  area rule as `module_root`; after the split it holds `mod` lines and imports only.
- `verify-store-index.py` is the only writer of `docs/features-api/store-index.md`; CI's `--check` is that script.
- The `use` rule is one-way: production may not import tests. Sibling test modules import `super::tests`.
- The cfg-boundary script keeps the parser's exit codes (0 and 1).
- Entry state: M5.0 is merged; the size ratchet (R) is open as a pull request, so the split itself waits for it.
- Not measured here: the 58 source-reading tests, the body-review reassignments in `upsert` and `f0549_…`, whether
  the pinned toolchain names tests by module path, and helper ownership (`area-assign.json` predates #985).
