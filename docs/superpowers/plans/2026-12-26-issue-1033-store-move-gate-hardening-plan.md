# Issue #1033 store move-gate hardening — implementation plan

Base commit: `c06725527a6608b9faed2c1859ad2436c630fdb9`. Design:
`docs/superpowers/specs/2026-12-26-issue-1033-store-move-gate-hardening-design.md`. Frozen numbers,
commands and thresholds: `docs/superpowers/plans/2026-12-26-issue-1033-eval-contract.json`.

**Task counts: Track 1 has 10 tasks (T1.1–T1.10). Track 2 has 11 tasks (T2.1–T2.11). Twenty-one in
total**, against 35 in the previous revision. Track 1 closes the false passes and the false refusals
and is the critical path; Track 2 is refactoring, package split, complexity, modularisation and
receipt work, and never blocks Track 1.

Every task below is written to be executed by an implementer with no other context than this file,
the task's own section, and the repository at the base commit.

## Global Constraints

### Baseline and evidence

Every number in this plan was measured at `c06725527` with `python3 -I`. No compiler ran for any of
them. Where a step quotes output, that output is what the command printed at the base commit.

Where this plan and the eval contract disagree, the contract's measured value is the authority and
the disagreement is named on the line. The plan names no alternative number.

### How a line range is stated

A range is **confirmation, not instruction**: the anchor text in bold is the instruction. Before
editing, print the range and compare:

```bash
python3 -I -c "import ast;t=ast.parse(open('scripts/verify-store-split.py').read());print([(n.name,n.lineno,n.end_lineno) for n in ast.walk(t) if isinstance(n,(ast.FunctionDef,ast.ClassDef)) and n.name in ('_parse_items','record','record_inner')])"
```

runs at `c06725527` and prints:

```text
[('_parse_items', 906, 1436), ('record', 924, 974), ('record_inner', 976, 987)]
```

If the print differs from the range in the task, stop: the tree has moved and the task must be
re-measured before it is run. **A nested function's end line is the outer function's end line only
when it is the last thing in it.** `_parse_items` ends at 1,436 with
`raise VerifierError(f"unsupported top-level item …")` in its tail; `record_inner` ends at 987 and is
not the end of the function. An anchor that stops at 987 moves 531 of 531 lines minus its tail and
leaves the `raise` behind.

### What a RED must be

A RED is a rule or a guard firing wrongly, demonstrated on a fixture tree through the real CLI or the
repository's own harness, with the message the failure must print and the `OK` line it prints
instead. A RED that fails because a file does not exist is forbidden, except where the check is
literally existence, and then it is `test -e <path>`, which exits **1**.

Measured at `c06725527`:

- `python3 -I scripts/does_not_exist.py` exits **2** and prints
  `can't open file '<path>': [Errno 2] No such file or directory`. Any step that quotes exit 1 for an
  absent module is wrong.
- `test -e scripts/store_verify/lexer.py` exits **1** today, because the path is absent.
- `grep -c <pattern> <file>` prints `0` and exits **0** when the pattern occurs once, and prints `0`
  and exits **1** when it occurs not at all. **Read the count, never the exit code.** An assertion of
  the form "`grep -c` returns 1, so the check is red" is not an assertion of anything.
- The gate's success line is `verify-store-move: OK (<N> base items conserved, <M> moved, <A> added,
<C> changed)` and its failure line is `FAIL: <label>: <detail>`. Assertions match the label.

### Size ceilings after #1036

PR #1036 is merged at the base commit and made a baseline row a cap:

- `CEILING = 4500` (`scripts/verify-source-size.py:41`); a file at or over it with no row fails.
- A row is a cap. **No task lowers a row. No task asserts that a row equals its file.** That
  mechanic is deleted from the tree and must not be reintroduced anywhere.
- A shrink is a reminder, not a failure: rule 3 is retired and rule 7 is gone.
- Headroom is large: `scripts/verify-store-split.py` is 4,873 against a cap of 7,309;
  `scripts/test_verify_store_split.py` is 10,022 against 15,033.
- **This change makes no edit to `docs/features-api/source-size-baseline.tsv`.** Every PR's
  acceptance includes `git diff --name-only` not naming it. New suites are under 2,500 lines, so they
  need no row.

### CI wiring policy

`T1.8` wires every suite that exists when it runs, its own suite included. Each task that creates a
suite _after_ `T1.8` adds its own line to the `scripts (ubuntu)` step list in the same commit. No
earlier task may edit `.github/workflows/ci.yml`; the file is touched by `T1.7`, `T1.8` and the
Track 2 tasks that create suites, and by nothing else.

### Files lists are exhaustive

A task's `Files:` block names every file it creates, modifies or deletes. A changed file that the
block does not name is a scope violation and the task is held. If a task's own Interfaces need a file
its list omits, the list is wrong — add it there, in the plan, before dispatch.

### Committed text

No committed file names a person, an organisation's internal path, or a vendor, model or tier of any
language model. Paths are repository-relative, or `/tmp/...` for scratch.

### Reviewer badges

`scripts/gate-receipt.sh:4-7` treats a bare `P1`/`P2` badge, or a bold `**P1**`/`**P2**`, in any
review body or inline comment as a gating marker, and then requires a `fixed@<sha>` or `filed #<n>`
receipt or the required `gate-receipt` check fails. Reviewers use `VERDICT: HOLD` plus `REQUIRED:`
and never a bare priority badge. This is the executor notice for every PR in this plan.

### One commit per task

Each task ends in one commit. The message is given in the task. No commit mixes two tasks, and no
commit lowers a threshold after seeing a result — a threshold edited after a measurement is a defect,
not a fix.

### Version control hygiene

Do not commit on top of a dirty tree that holds unrelated changes. `git status --porcelain` before
each commit names only what the task's `Files:` block names.

## Pull-request grouping

The eight PRs, their order, merge gate and rollback are stated in the design's section 7 and repeated
field-for-field in the contract's `prs`. Summary:

| PR   | Tasks                         | Order | Track |
| ---- | ----------------------------- | ----- | ----- |
| PR-1 | documents only                | 1     | —     |
| PR-2 | T1.1                          | 2     | 1     |
| PR-3 | T1.2, T1.3, T1.4, T1.10       | 3     | 1     |
| PR-4 | T1.5, T1.6, T1.7              | 4     | 1     |
| PR-5 | T1.8, T1.9                    | 5     | 1     |
| PR-6 | T2.1, T2.2, T2.3, T2.11       | 6     | 2     |
| PR-7 | T2.4, T2.5                    | 7     | 2     |
| PR-8 | T2.6, T2.7, T2.8, T2.9, T2.10 | 8     | 2     |

Land #1032 before PR-4. Either order works for #1034; if it lands first, re-measure the two area file
line counts in `E3`.

## Track 1 — close the false passes and the false refusals

### Task T1.1 — The pre-flight spike: is `rust-analyzer` installable on the pinned channel

**Files:**

- Create: `docs/superpowers/plans/2026-12-26-issue-1033-spike-receipt.md` — the transcript.
- Modify: `docs/superpowers/plans/2026-12-26-issue-1033-eval-contract.json` —
  `milestones[0].spike` only.
- No source file. This task writes no code and touches no `.py` or `.rs`.

**Steps**

1. **Read the pinned channel.** Run: `cat rust-toolchain.toml`. Measured at `c06725527`: `channel =
"1.100.0"`, `profile = "minimal"`, `components = ["rustfmt", "clippy"]` — no `rust-analyzer`.
2. **RED.** Run: `rustup component list --toolchain 1.100.0 | grep -c 'rust-analyzer.*(installed)'`.
   Read the count, not the exit code, and record it verbatim when this step runs: the pattern matches
   only lines marked `(installed)`, which the unscoped `grep -c rust-analyzer` cannot distinguish — it
   counts the listed line whether or not the component is installed. On a host with no `rustup` the command fails with `No such file or
directory`, which is the same finding — no compiler layer is installed today — and is recorded as
   such. This is the one diagnostic in the plan whose subject is the toolchain rather than a fixture.
3. **Run to verify it fails, then spike.** The failure is the component being absent, or `rustup`
   being absent; either is the RED and it is recorded verbatim. Then run, on the governed runner:
   `rustup toolchain install 1.100.0 --profile minimal --component rust-analyzer`, and
   `rust-analyzer --version`.
4. **Run to verify it passes.** `rust-analyzer --version` prints a version string and exits 0, and the
   same count command now counts the installed line — the repo-wide `grep -c rust-analyzer rust-toolchain.toml`
   still prints `0` (measured at the base commit), so the pin is unchanged, and that is part of the
   acceptance, not an oversight.
5. **Record.** Write the receipt: the exact commands, their exit codes, the resolved
   `rust-analyzer` version or the failure text, and which of `T1.6`/`T1.7` therefore proceed.
6. **Acceptance.** `python3 -m json.tool docs/superpowers/plans/2026-12-26-issue-1033-eval-contract.json`
   exits 0; `milestones[0].spike.status_at_base` is one of `available`, `unavailable` or
   `fallback_channel_required`, and the receipt's last line names the same value;
   `git diff --name-only` names only the two files above.
7. **Commit.** `docs(#1033): record the rust-analyzer pre-flight spike (T1.1)`

**Fallback, stated here because the next task reads it.** If step 3 fails: install a different
channel **inside the `store-move-oracle` job only** — never edit `rust-toolchain.toml` — and record
`fallback_channel_required`. If that is also declined, `T1.6` and `T1.7` are cancelled, `B1` becomes
a residual in the design's section 9, `Q8` and `Q10` lose their subject, `T1.5` still lands because
it needs only `rustc`, and no aggregator edit happens.

### Task T1.2 — One lexer (`B2`)

**Files:**

- Modify: `scripts/check-impl-spans.py` — delete `_scan_char` (baseline `:57-82`), `_scan_string`
  (`:85-97`), `_scan_raw_string` (`:100-132`) and `tokenize` (`:135-212`); add the `_load`
  indirection and read `tokenize` from the split verifier; keep `Span` (`:45-54`), `_header`
  (`:215-222`), `impl_spans` (`:225-351`) and `main` (`:354-382`).
- Modify: `scripts/test_check_impl_spans.py`
- Re-measure:
  `python3 -I -c "import ast;t=ast.parse(open('scripts/check-impl-spans.py').read());print([(n.name,n.lineno,n.end_lineno) for n in t.body if isinstance(n,ast.FunctionDef)])"`
  → `[('_scan_char', 57, 82), ('_scan_string', 85, 97), ('_scan_raw_string', 100, 132), ('tokenize', 135, 212), ('_header', 215, 222), ('impl_spans', 225, 351), ('main', 354, 382)]`

**Steps**

1. **RED.** In `scripts/test_check_impl_spans.py`, add `test_one_lexer_in_the_tree`: it walks every
   `scripts/*.py`, counts `def tokenize(` at module level by AST, and asserts the count is `1` and
   that its file is `scripts/verify-store-split.py`; it then asserts
   `check-impl-spans.py`'s module has a `tokenize` attribute that **is** the split module's
   `tokenize`.
2. **Run to verify it fails.** Run: `python3 -I scripts/test_check_impl_spans.py`.
   Expected: `FAILED (failures=1)` with
   `AssertionError: 2 modules define tokenize: ['scripts/check-impl-spans.py', 'scripts/verify-store-split.py']`.
   That is two independent lexers in the tree, which is `B2`. The file exists, so this is not a
   missing-file failure.
3. **Implement.** Add the repository's existing `_load` indirection to `check-impl-spans.py` — the
   pattern is `verify-store-move.py:151-164`, which loads a sibling script by path through
   `importlib.util.spec_from_file_location`. Load `verify-store-split.py` once at module level, bind
   `tokenize = _load(...).tokenize`, and delete the four functions. `main` and `impl_spans` are
   unchanged. `Span` stays: the split lexer's token type is not an implementation detail of the span
   checker's public output.
4. **Run to verify it passes.** Run: `python3 -I scripts/test_check_impl_spans.py` → `Ran 25 tests`,
   `OK`. Run `python3 -I scripts/check-impl-spans.py` → exit **0**, last line at the base commit was
   `largest: <root>/src/store/ladybug/action_batch.rs:57-1814: 1758 lines: impl LadybugStore`, and
   every line of the span listing must be byte-identical to the base commit's output.
5. **Acceptance.** `grep -c 'def tokenize' scripts/check-impl-spans.py` prints `0`;
   `grep -c 'def tokenize' scripts/verify-store-split.py` prints `1`;
   `python3 -I scripts/test_check_impl_spans.py` is `OK`; the span listing matches the recorded base
   output; `git diff --name-only` does not name `docs/features-api/source-size-baseline.tsv`.
6. **Commit.** `refactor(store-move): one lexer in the tree (B2)`

### Task T1.3 — The glob closure and the residents (`A1`, `A2`, `A6`)

**Files:**

- Modify: `scripts/verify-store-move-names.py` — `_Scope.lookup` (baseline `:1025-1032`, in `_Scope`
  `:932-1063`), and the resident comparison that `A1`/`A2` reach, `_trait_failures` (`:1288-1384`)
  around `:1322`.
- Create: `scripts/test_verify_store_move_hardening.py`
- Modify: `scripts/test_verify_store_move_scopes.py` — add one passing control (`T1.9` extends it).
- Re-measure:
  `python3 -I -c "import ast;t=ast.parse(open('scripts/verify-store-move-names.py').read());print([(n.name,n.lineno,n.end_lineno) for n in ast.walk(t) if isinstance(n,ast.FunctionDef) and n.name in ('lookup','targets','opaque_globs','_trait_failures','_resident_name_failures')])"`
  → `lookup` at 1025, `_trait_failures` 1288-1384, `_resident_name_failures` 1559-1601.

**Steps**

1. **RED, part one (`A6`).** In `scripts/test_verify_store_move_hardening.py`, add
   `test_a_three_hop_glob_chain_is_followed`: build a fixture tree where `c` declares
   `trait First { fn pick(&self) -> u8; }`, `b` takes `use super::c::*;`, `a` takes
   `use super::b::*;`, `m0` takes `use super::a::*;`, and a function moved into `m0` calls
   `value.pick()`. Assert the gate's output contains `trait import`.
   - Also add `test_lookup_is_complete_over_the_module_graph`, a unit test on the real `_Scope` with
     synthetic items and tokens: with the three-hop chain above, `lookup('First', 'store::ladybug::m0')`
     must return `{'store::ladybug::c::First'}`.
2. **Run to verify it fails.** Run: `python3 -I scripts/test_verify_store_move_hardening.py`.
   Expected, both assertions: the unit test fails with `AssertionError: set() !=
{'store::ladybug::c::First'}` — this is measured, and the base behaviour is
   `lookup First in m0: set()`; the CLI test fails with
   `AssertionError: 'trait import' not found in 'verify-store-move: OK (5 base items conserved, 1 moved, 0 added, 0 changed)'`.
   A false pass, reproduced.
3. **RED, part two (`A1`, `A2`).** Add `test_a_moved_caller_is_compared_against_source_residents` and
   `test_a_moved_caller_is_compared_against_inline_mod_residents`: in the first, the destination
   module declares `fn limit(&self) -> u8` and the moved body reads `limit`; in the second, the
   resident sits in a nested inline `mod` inside the destination file. Assert `name shadowed` or
   `trait import` names the resident.
4. **Run to verify it fails.** Same command. Expected: both assertions fail on the gate's `OK` line —
   the resident is never compared, so the gate passes a move whose binding changed.
5. **Implement.** Replace `lookup`'s `depth=2` counter with a visited-set walk: keep a `frozenset` of
   modules already expanded, follow every glob in `bindings(module)[1]` that is not in it, and union
   the result. The module graph is finite, so the walk terminates and returns the complete answer;
   a cyclic graph terminates on the visited set. Then widen the resident comparison so the source
   module, the destination module and any inline `mod` inside either are all compared — the predicate
   at `:1322` currently skips when `module not in current_scope.bindings(home)[1]`, which is the
   single-glob case only.
6. **Run to verify it passes.** `python3 -I scripts/test_verify_store_move_hardening.py` → `OK`;
   `python3 -I scripts/test_verify_store_move.py` → `Ran 132 tests`, `OK`; `python3 -I
scripts/test_verify_store_move_scopes.py` → `Ran 10 tests`, `OK`; `python3 -I
scripts/test_verify_store_move_populated.py` → `Ran 104 tests`, `OK`; and the compatibility
   receipt from the contract's `commands.compatibility_receipt` exits **0** with both `OK (…)` lines
   byte-identical to the recorded text.
7. **Acceptance.** The five suites above are `OK`; the compatibility receipt exits 0 and its two `OK`
   lines match the contract's `measured_baseline.compatibility_receipt.ok_lines` exactly; the new
   suite's passing control (`T1.9`) is present and passes; `grep -c 'def lookup.*depth=2' scripts/verify-store-move-names.py`
   prints `0` — the `opaque_globs` counter at `:1038` is `T1.4`'s, which removes it; `git diff --name-only` names no `.tsv`.
8. **Commit.** `fix(store-move): follow the whole glob closure and compare residents (A1, A2, A6)`

### Task T1.4 — The two fail-closed closures (`P1`, `P3`)

**Files:**

- Modify: `scripts/verify-store-move-names.py` — the opaque-glob net (baseline `:1100-1122`, opening
  condition at `:1107`) and `_Scope.opaque_globs` (`:1038-1063`), whose `depth=2` cap this task
  replaces with the same visited-set walk `T1.3` gives `lookup`; `_called_names` (`:1260-1273`), `_method_sensitive` (`:879-893`),
  `_trait_failures` (`:1288-1384`).
- Modify: `scripts/test_verify_store_move_hardening.py`
- Re-measure:
  `python3 -I -c "import ast;t=ast.parse(open('scripts/verify-store-move-names.py').read());print([(n.name,n.lineno,n.end_lineno) for n in ast.walk(t) if isinstance(n,ast.FunctionDef) and n.name in ('_called_names','_method_sensitive','_trait_failures')])"`
  → `_method_sensitive` 879-893, `_called_names` 1260-1273, `_trait_failures` 1288-1384.

**Steps**

1. **RED, part one (`P1`).** Add `test_a_method_call_is_held_against_an_opaque_glob`: the destination
   module takes `use std::io::*;` and the moved body's caller reads `write_all`; assert the gate
   prints a `FAIL: opaque scope:` line naming `std::io`. Also add the matched control from the census:
   the same tree with `use super::other::*;` and a store-declared `First` must still print
   `trait import`. Also add `test_a_chained_opaque_glob_is_still_opaque`: the same tree with `m0` globbing `a`, `a`
   globbing `b` and `b` holding `use std::io::*;`, asserting the same `FAIL: opaque scope:` line
   naming `std::io`; measured at the base commit the destination reports no opaque glob, so the
   line is absent.
2. **RED, part two (`P3`).** Add `test_a_tree_declared_macro_invocation_is_resolved` and its twin
   `test_the_direct_call_twin_is_refused`: the moved body is `pick_it!(value)` in the first and
   `value.pick()` in the second, with `macro_rules! pick_it { ($v:expr) => { $v.pick() } }` declared
   in the tree. Assert the twin prints `trait import` and the macro form prints `FAIL: macro
expansion:` naming `pick_it`.
3. **Run to verify it fails.** Run: `python3 -I scripts/test_verify_store_move_hardening.py`.
   Expected: the `P1` assertion fails with `AssertionError: 'opaque scope' not found in
'verify-store-move: OK (5 base items conserved, 1 moved, 0 added, 0 changed)'`; the `P3` assertion
   fails the same way while its twin **passes** — the divergence the census measured as
   `pick_it!(value)` exit 0 against `value.pick()` exit 1.
4. **Implement.** `P1`: drop the `if before` gate at `:1107` for the method-leaf case — when a moved
   body's method leaf name has no `before` target, still consult
   `current_scope.opaque_globs(after_module)`, and refuse with `opaque scope` naming the glob.
   `P3`: extend `_called_names` so an invocation of a macro whose declaration is in the tree
   contributes the names its body calls, and refuse with `macro expansion` when the destination
   module supplies a different binding for one of them. A macro declared outside the tree is
   unreadable, which is the same refusal.
5. **Run to verify it passes.** The new suite is `OK`; `scripts/test_verify_store_move.py` `Ran 132
tests` `OK`; the compatibility receipt exits 0 with both `OK` lines unchanged — this is the proof
   that `P1` and `P3` are silent on the 173 historical moves.
6. **Acceptance.** Both new labels are emitted by a rule and enumerated in the gate's label
   population; `Q10`'s allowlist (four labels) is a subset of that population;
   `grep -c 'opaque scope' scripts/verify-store-move-names.py` and
   `grep -c 'macro expansion' scripts/verify-store-move-names.py` each print at least `1`; the
   compatibility receipt is byte-identical.
7. **Commit.** `fix(store-move): refuse where the gate cannot read, for method calls and macros (P1, P3)`

### Task T1.5 — Layer 2a: the fixture compilation oracle (`D2`, `B3`, `P4`)

**Files:**

- Create: `scripts/store_oracle/fixture_compile_oracle.py`
- Create: `scripts/store_oracle/__init__.py`
- Create: `scripts/test_fixture_compile_oracle.py`
- Modify: `scripts/test_verify_store_move.py` — the docstring of the suite and of its `inventory`
  helper (`:361-363`), stating `B3`'s limitation in the form the issue accepted.
- Re-measure:
  `python3 -I -c "import ast;t=ast.parse(open('scripts/test_verify_store_move.py').read());print([(n.name,n.lineno,n.end_lineno) for n in ast.walk(t) if isinstance(n,ast.FunctionDef) and n.name=='inventory'])"`
  → the harness's `inventory` helper at `:361`.

**Steps**

1. **RED.** Add `test_every_scope_fixture_compiles` to `scripts/test_fixture_compile_oracle.py`: it
   collects the fixture bodies `test_verify_store_move_scopes.py` builds, writes each to a directory
   under `tempfile.mkdtemp()`, calls `compile_outcome(path)`, and asserts `outcome == 'parsed'` for
   every one. In the same commit create `scripts/store_oracle/fixture_compile_oracle.py` as a shell
   whose `compile_outcome` returns `{'outcome': 'unchecked'}`, so the RED is an assertion on the
   corpus and **not** an import or missing-module failure.
2. **Run to verify it fails.** Run: `python3 -I scripts/test_fixture_compile_oracle.py`. Expected:
   `FAILED (failures=1)` with `AssertionError: scopes fixture is unchecked, not parsed` — the corpus
   that must now be parsed. Measured base fact behind it: `test_verify_store_move_scopes.py` holds 42
   lines containing `trait` and 0 containing `impl`, so no fixture is compilable Rust for trait
   resolution (`D2`).
3. **Implement the oracle.** `fixture_compile_oracle.py` exposes
   `compile_outcome(path) -> CompileOutcome`, where `CompileOutcome` is a strict object with
   `path`, `exit_code`, `message` and `outcome` in `{'parsed', 'rejected', 'tool_missing'}`. It runs
   `rustc --edition 2021 --emit=metadata --crate-type lib --out-dir <tmp> <path>` through
   `subprocess.run` with a timeout of 60 s. `tool_missing` when `rustc` is not on `PATH`, which
   keeps the module importable on a machine with no toolchain. Nothing in
   `scripts/store_verify/` may import this module (`Q7`).
4. **GREEN.** Add the `impl`-bearing fixtures: each scope fixture gains a `trait`/`impl` pair that
   `rustc` accepts, so `test_every_scope_fixture_compiles` passes with `parsed`. Rewrite the
   `use self::*;` fixtures as a `rejected` case with the compiler's own message (`P4`), so the
   language claim the suite asserted with no oracle is now the compiler's claim.
5. **Record `B3`.** Add the docstring sentence to `test_verify_store_move.py`: the expected inventory
   is computed with `SPLIT._scan_root_with_tokens`, the scanner `verify()` uses, so a consistent
   mis-tokenization is invisible to both sides of every assertion in this suite; Layer 2a and Layer 2b
   are the oracles that do not share the scanner.
6. **Run to verify it passes.** `python3 -I scripts/test_fixture_compile_oracle.py` → `OK` on a host
   with `rustc`; `tool_missing` outcomes and a single `skipped`-style assertion on a host without one,
   never a crash. `python3 -I scripts/test_verify_store_move_scopes.py` → `OK`.
7. **Acceptance.** `test -e scripts/store_oracle/fixture_compile_oracle.py` exits 0;
   `test -e scripts/store_verify` exits **1**, which is the negative half of `Q7`: the Layer 1
   package does not exist yet, so this task cannot check its boundary and does not try; the
   boundary test itself is created by `T2.1` in `scripts/test_store_verify_layering.py`;
   `python3 -c "import ast;print(...)"` over `scripts/store_oracle/` shows no third-party import;
   the docstring sentence is present.
8. **Commit.** `feat(store-oracle): compile the fixtures instead of trusting the scanner (D2, B3, P4)`

### Task T1.6 — Layer 2b: the semantic oracle and `--semantic-oracle` (`B1`)

**Files:**

- Create: `scripts/store_oracle/scip_decode.py`
- Create: `scripts/store_oracle/scip_oracle.py`
- Create: `scripts/scip_oracle_main.py`
- Create: `scripts/test_scip_oracle.py`
- Modify: `scripts/verify-store-move.py` — `main` (`:1902-1934`) and `build_parser`, adding
  `--semantic-oracle <receipt>`.
- Re-measure:
  `python3 -I -c "import ast;t=ast.parse(open('scripts/verify-store-move.py').read());print([(n.name,n.lineno,n.end_lineno) for n in t.body if isinstance(n,ast.FunctionDef) and n.name in ('main','verify','_verify_commits')])"`
  → `verify` 1420-1579, `_verify_commits` 1863-1889, `main` 1902-1934.

**Steps**

1. **Read the spike.** `milestones[0].spike.status_at_base` in the contract decides whether this task
   proceeds. If it is `unavailable` and the fallback is declined, this task is cancelled, `B1` becomes
   a residual, and `T1.7` is cancelled with it.
2. **RED.** Add `test_the_surface_rejects_an_unknown_flag`: run
   `python3 -I scripts/verify-store-move.py verify --semantic-oracle /dev/null` and assert the exit
   code is **2** and the message names the flag as recognised, not unknown.
3. **Run to verify it fails.** At the base commit the same command prints, measured:
   `verify-store-move.py: error: unrecognized arguments: --semantic-oracle /dev/null` and exits **2**.
   The RED is the _message_: `unrecognized arguments` must not appear; the flag must be accepted and
   the receipt path validated.
4. **Implement.** `scip_decode.py` decodes `index.scip` as the protobuf it is: read the top-level
   `Document` messages, and inside each `Occurrence` read `range` (four int32 positions), `symbol`
   (string) and `symbol_roles`, then reduce one occurrence to the four-field record
   (`symbol`, `definition_line`, `definition_column`, `kind`) this gate compares, with strict objects
   throughout and a truncated record rejected by name. No third-party import is allowed in either
   oracle module, so the varint reader is hand-written and tested against a hand-built message.
   `scip_oracle.py` exposes
   `oracle_receipt(base_root, head_root, moves) -> dict` carrying `base_tree` and `head_tree` in
   `Q8`'s tagged form, the per-name definitions, `content_hash`, `receipt_path`, `exit_code` and
   `command`. `verify-store-move.py` reads the receipt, requires exact `base_tree`/`head_tree` match
   and exits **2** on a mismatch, and clears a refusal only for a label in `Q10`'s allowlist.
5. **Run to verify it passes.** `python3 -I scripts/test_scip_oracle.py` → `OK`;
   `python3 -I scripts/verify-store-move.py verify --semantic-oracle /dev/null` exits 2 with a
   _receipt_ error and not an argument error; the compatibility receipt still exits 0.
6. **Acceptance.** `--semantic-oracle` appears in `--help`; a receipt built over the two fixture trees
   clears a `trait import` refusal and a receipt with a foreign `base_tree` exits 2; a receipt
   attempting to clear `stale change` exits 2 (`Q10`); the four allowlisted labels are exactly the
   four in the contract's `thresholds.semantic_oracle_clearable_rules`.
7. **Commit.** `feat(store-move): let a verified receipt clear a name-resolution refusal (B1)`

### Task T1.7 — The `store-move-oracle` job and the aggregator

**Files:**

- Modify: `.github/workflows/ci.yml` — a new job, plus `test:`'s `needs:` list (baseline `:151-160`)
  and its env block (`:165-174`) and loop (`:175-193`).
- Modify: `docs/superpowers/plans/2026-12-26-issue-1033-eval-contract.json` — `prs[3]` only.
- Re-measure: `grep -n 'needs:' .github/workflows/ci.yml` → `151`; `sed -n '160,194p'
.github/workflows/ci.yml` shows four env exports and the loop.

**Steps**

1. **RED.** The aggregator is the check that can go red for the whole repository. Add
   `test_the_aggregator_reads_the_oracle_result` to `scripts/test_scip_oracle.py`: it parses
   `.github/workflows/ci.yml`, asserts the `test:` job's `needs:` list names `store-move-oracle`, and
   asserts every `needs[...]` read in the aggregator step uses bracket syntax —
   `${{ needs['store-move-oracle'].result }}`. Assert on the parsed list, not on the file text.
2. **Run to verify it fails.** Expected: `AssertionError: store-move-oracle is not in the test job's
needs: ['test-shards', 'formal', 'capability-ledger', 'staged-production', 'remediation-evals',
'scripts', 'source-size-ratchet']` — the seven measured entries.
3. **Implement.** Add the job: installs the pinned toolchain with the component (or the fallback
   channel in the job only), runs `scripts/scip_oracle_main.py`, uploads the receipts, and **succeeds
   vacuously** — never `skipped` — when the delta holds no store file, because `skipped` fails the
   aggregator. Set `timeout-minutes: 30` explicitly: `grep -c 'timeout-minutes'
.github/workflows/ci.yml` is `1` today, and a hang and a `cancelled` result are the same failure to
   the aggregator. Add the eighth `needs:` entry, its env export and its loop entry in the same
   commit, in bracket syntax, which `ci.yml:166-167` states as the rule.
4. **Run to verify it passes.** `python3 -I scripts/test_scip_oracle.py` → `OK`. Then read the job and
   the aggregator back and confirm the env export name and the loop entry match by exact string.
5. **Acceptance.** `needs:` holds eight entries; the env block holds eight; the loop holds eight; the
   two new strings match exactly; the job has `timeout-minutes`; the aggregator step is the **last
   commit of PR-4**, so reverting PR-4 reverts the shared-CI edit alone.
6. **Commit.** `ci(#1033): gate the store move check on the oracle receipt (T1.7)`

### Task T1.8 — Every Python suite runs in a workflow (`E1`, `E2`)

**Files:**

- Create: `scripts/test_workflow_wiring.py`
- Modify: `.github/workflows/ci.yml` — the `scripts (ubuntu)` step list; and the `Store move
conservation gate` step (`:838-849`) for `E1`'s one line.
- Re-measure: `ls scripts/test_*.py | wc -l` → `19`; `ls scripts/test-*.sh | wc -l` → `12`.

**Steps**

1. **RED.** `test_every_python_suite_runs_in_a_workflow` builds the reachability set from **`run:`
   text with YAML comments stripped, resolving `bash scripts/test-*.sh` wrappers**, and asserts every
   `scripts/test_*.py` and every `scripts/test-*.sh` is present in a `run:` block. The predicate is the point of the task; a raw text scan over the
   workflow files is satisfied by a comment — measured: the string
   `# python3 -I scripts/test_fake_suite.py is only in a comment` contains the basename.
2. **Run to verify it fails.** Expected: `AssertionError: 3 test files run by no workflow: ['test_classify_ratchet_prs.py', 'test_gen_store_test_split.py', 'test-rustc-memory-guard.sh']`. Those three names are the measured
   residue at `c06725527` under the correct predicate. The naive predicate returns six —
   `test_classify_ratchet_prs.py`, `test_extract_m1_tools.py`, `test_gen_store_test_split.py`,
   `test_verify_m1_test_extraction.py`, `test_verify_store_split.py`, `test-rustc-memory-guard.sh` — and the three extra names are
   run through `bash scripts/test-verify-store-split.sh` at `ci.yml:790`. The task's own suite,
   `test_workflow_wiring.py`, is in its **own** wiring list: a predicate over `scripts/test_*.py`
   that omits the file making the assertion reproduces `E1`.
3. **Implement.** Strip comments, split each workflow into `run:` blocks, resolve every
   `bash scripts/test-*.sh` named in a `run:` block to the `scripts/test_*.py` it invokes, and union.
   Then wire the two suites: `test_gen_store_test_split.py` into the `Store move conservation gate`
   step after the seven suites it lists, and `test_classify_ratchet_prs.py` into the `scripts
(ubuntu)` step list. Wire `test-rustc-memory-guard.sh` as its own `run:` line in the `scripts (ubuntu)` step list; it is a shell suite, so it is wired directly and not through a wrapper. Wire `test_workflow_wiring.py` and every suite Track 1 has created
   (`test_verify_store_move_hardening.py`, `test_fixture_compile_oracle.py`, `test_scip_oracle.py`)
   in the same commit.
4. **Run to verify it passes.** `python3 -I scripts/test_workflow_wiring.py` → `OK`.
   `git diff --name-only` names `ci.yml` and the new suite.
5. **Acceptance.** The suite is `OK`; the reachability residue is empty; every suite this change has
   created by this point is named in a `run:` block; `grep -c 'test_workflow_wiring' 
.github/workflows/ci.yml` prints at least `1`. Later tasks (`T2.1`–`T2.5`, `T2.9`) each add their
   own line in their own commit, because this task cannot wire a file that does not exist yet.
6. **Commit.** `ci(#1033): run every Python suite, and keep it that way (E1, E2)`

### Task T1.9 — Positive controls and the one uncovered rule (`D1`, `P6`)

**Files:**

- Modify: `scripts/test_verify_store_move_scopes.py` — add one passing control per trait rule
  (baseline: one passing control at `:48`, nine negatives).
- Modify: `scripts/test_verify_store_move.py` — a fixture for `stale change`
  (`verify-store-move.py:1485`).
- Modify: `scripts/test_verify_store_move_hardening.py` — one passing control per new label, `opaque scope` and `macro expansion`, beside the refusals `T1.4` adds.
- Re-measure: `grep -c 'stale change' scripts/test_verify_store_move.py` → `0` at the base commit.

**Steps**

1. **RED, part one (`D1`).** Add `test_one_passing_control_per_trait_rule`: enumerate the labels the
   trait rules can emit (`trait import`, `trait lost`, then the two `T1.4` adds, `opaque scope` and
   `macro expansion`) and assert each has at least one case whose
   expected outcome is `OK` and one whose expected outcome is a failure.
2. **RED, part two (`P6`).** Add `test_a_stale_change_is_refused`: a delta entry whose hash still
   equals the base hash, asserting the exact text `FAIL: stale change: <key> still has its base hash`.
3. **Run to verify it fails.** `grep -c 'stale change' scripts/test_verify_store_move.py` prints `0`,
   so the `P6` test fails on its own assertion, not on a missing file; the `D1` test fails with
   `AssertionError: trait import has no passing control` — the one control at `:48` is a `let` shadow,
   so neither trait label has one and the enumeration order decides which name is printed; state the
   order in the test.
4. **Implement.** Write the fixtures. Each control differs from its negative in one token — the
   census's discipline — so a control cannot pass for a reason unrelated to the rule.
5. **Run to verify it passes.** Both suites `OK`; `scripts/test_verify_store_move.py` reports `Ran 133
tests`; `scripts/test_verify_store_move_scopes.py` reports at least `Ran 12 tests`.
6. **Acceptance.** Every allowlisted label in `Q10` has a passing control and a failing case; the
   `stale change` string appears in a test file; both suites `OK`; the compatibility receipt exits 0.
7. **Commit.** `test(store-move): a control per trait rule and a fixture for stale change (D1, P6)`

### Task T1.10 — The raw-identifier guard (`A3`, `A4`, `A5`)

**Files:**

- Modify: `scripts/verify-store-split.py` — a new `_find_raw_identifiers(tokens)` beside
  `_find_path_attributes` (`:4150-4166`, detector `_is_path_attribute` `:4131-4147`), and the call
  site beside the `#[path]` check (`:1565-1570`).
- Modify: `scripts/test_verify_store_move_hardening.py`
- Re-measure:
  `python3 -I -c "import ast;t=ast.parse(open('scripts/verify-store-split.py').read());print([(n.name,n.lineno,n.end_lineno) for n in t.body if isinstance(n,ast.FunctionDef) and n.name in ('_is_path_attribute','_find_path_attributes')])"`
  → `_is_path_attribute` 4131-4147, `_find_path_attributes` 4150-4166.

**Steps**

1. **RED.** Add `test_a_raw_identifier_is_refused_before_any_rule_runs`: build a fixture tree whose
   `src/store/ladybug.rs` holds `pub fn r#type() -> u8 { 1 }`, run
   `python3 -I scripts/verify-store-split.py inventory --root <tree> --out /tmp/raw.json`, and assert
   exit **1** with `raw identifier at src/store/ladybug.rs:1: r#type`.
2. **Run to verify it fails.** Measured at the base commit: exit **0** and the manifest holds
   `items: ['fn:store::ladybug::r#type', 'struct:store::ladybug::S']`. The spelling with the prefix
   becomes the item key. So the assertion fails on the missing message, not on a missing file.
3. **Implement.** Walk the file's tokens once; a token whose text starts `r#` and whose remainder is a
   Rust keyword or identifier is a raw identifier. Raise
   `VerifierError(f"raw identifier at {rel}:{line}: {spelling}")` before any item is parsed, exactly
   where `#[path]` aborts the scan. The gate then refuses rather than guessing, which is the honest
   position while the token carries one spelling: `A3`, `A4` and `A5` are detected on arrival instead
   of silently mis-compared.
4. **Run to verify it passes.** The new suite `OK`; `python3 -I scripts/test_verify_store_split.py`
   `Ran 196 tests` `OK`; `grep -rnE 'r#[A-Za-z_][A-Za-z0-9_]*' src/store/ | grep -vc '"'` prints `0`,
   so no token in the tree is a raw identifier — every spelling of one at `c06725527` sits inside a
   string literal, which the token walk never reads — and the control is the whole existing suite
   staying green. Read the count, not the exit code: `grep -vc` exits 1 when the count is 0.
5. **Acceptance.** The fixture is refused with the message and exit 1; `src/store/` is unaffected;
   the compatibility receipt exits 0 with both `OK` lines identical; the guard is named in the
   contract's `thresholds` as the interim for `A3`/`A4`/`A5` and is removed only by `T2.10`.
6. **Commit.** `fix(store-move): detect a raw identifier instead of mis-comparing one (A3, A4, A5)`

## Track 2 — refactoring, package split, complexity, modularisation and receipts

Track 2 never blocks Track 1. Each task below is independently green and independently revertible
inside its PR.

### Task T2.1 — The Layer 1 package, the pinned bootstrap and the layering guard (`C3`)

**Files:**

- Create: `scripts/store_verify/__init__.py`
- Create: `scripts/store_verify/constants.py`
- Create: `scripts/test_store_verify_layering.py`
- Modify: the five entrypoints, each gaining the package import and the bootstrap that puts
  `scripts/` on `sys.path` under `python3 -I`: `verify-store-move.py`, `verify-store-move-names.py`,
  `verify-store-split.py`, `move-store-items.py`, `check-impl-spans.py`.
- Re-measure: `ls scripts/store_verify/ 2>/dev/null | wc -l` → `0` at the base commit.

**Steps**

1. **RED.** `test_bootstrap_precedes_the_package_import` asserts, for each of the five entrypoints,
   that it imports `store_verify` at all and that its `sys.path` bootstrap is textually **before**
   that import; the first half is what fails at the base commit, where no entrypoint imports the
   package. It also adds `test_each_entrypoint_runs_under_isolated_mode`, which runs each entrypoint
   as a subprocess with `python3 -I` and asserts the output does not contain `ModuleNotFoundError`.
   `test_no_compiler_call_inside_the_layer_one_package` walks every `scripts/store_verify/*.py` by
   AST and asserts no import of `subprocess` and no reference to `rustc`, `cargo` or `rust-analyzer`;
   with the package created in step 3 it is the test `Q7` and the design's §5.1 invariant name.
2. **Run to verify it fails.** Expected: `AssertionError: verify-store-move.py does not import
store_verify`; the ordering half is the guard that must stay green once step 3 adds the import, and
   the ordering failure it catches is `verify-store-move.py imports store_verify before it sets
sys.path`.
3. **Implement.** Add the five-line bootstrap and the import to each entrypoint **in this commit**,
   with the bootstrap first. `constants.py` holds the six shared names:
   `STORE_MODULE`, `KEYWORDS`, `MULTI_PUNCT`, `DELIM_PUNCT`, `BINDING_KINDS` and `IMPORTABLE_KINDS`.
   `MULTI_PUNCT` has exactly 22 entries at `verify-store-split.py:51-74` and one reader at `:350`;
   `KEYWORDS` is `verify-store-move-names.py:68-76` and `BINDING_KINDS` `:51-53`. Move them, re-export
   nothing.
4. **Run to verify it passes.** The layering suite `OK`; all five entrypoints exit as they did at the
   base commit; every existing suite `OK`.
5. **Acceptance.** Five entrypoints import the package and each bootstraps first;
   `grep -c 'ModuleNotFoundError' <each suite's output>` prints `0`; `constants.py` holds exactly the
   six names; no suite regresses.
6. **Commit.** `refactor(store-verify): one package, one bootstrap, one layering guard (C3)`

### Task T2.2 — One JSON helper and one fixture loader (`C2`, `D3`)

**Files:**

- Modify: `scripts/verify-store-move.py` — `_strict_object` (`:200-206`), `_scan` (`:320-324`).
- Modify: `scripts/move-store-items.py` — `_strict_object` (`:200-206`), `_scan` (`:407-411`).
- Modify: `scripts/verify-store-split.py` — `_strict_json_object` (`:1714-1720`).
- Modify: the five suites holding a loader copy and the two inline loaders:
  `test_verify_store_move.py:274`, `:1388`, `test_verify_store_move_scopes.py:16`,
  `test_verify_store_move_populated.py:18`, `test_verify_store_move_stacked.py:11`,
  `test_verify_store_move_read_positions.py:16`, `test_move_store_items.py:285`.
- Create: `scripts/store_verify/json_util.py`, `scripts/store_verify/test_harness.py`
- Modify: `scripts/test_store_verify_layering.py`
- Re-measure: `grep -c 'def _strict_object' scripts/verify-store-move.py scripts/move-store-items.py`
  → `1` and `1`; `grep -c 'def _scan(' scripts/*.py` → `2`.

**Steps**

1. **RED.** Add `test_one_strict_json_helper_and_one_loader`: by AST, count module-level definitions
   named `_strict_object`, `_strict_json_object` and `_load` across `scripts/*.py`, and assert the
   first two are `0` and the loader is `0` once the harness is the only definition.
2. **Run to verify it fails.** Expected: `AssertionError: 3 strict JSON helpers: ['verify-store-move.py:200',
'move-store-items.py:200', 'verify-store-split.py:1714']` and the seven loader sites named.
3. **Implement.** `json_util.py` holds `strict_json_object` and `compact`; each of the three call
   sites is replaced by an import. `test_harness.py` holds one `_load` and one `GateCase`; the seven
   copies are deleted and their users import the harness. The duplicate-key hook is preserved
   verbatim, including its `duplicate JSON key: {key}` message and the `reject_duplicate_keys`
   negative control.
4. **Run to verify it passes.** All suites `OK`; grep counts are `0`, `0`, `1` in the harness only.
5. **Acceptance.** The counts above; every suite `OK`; the compatibility receipt exits 0; the
   duplicate-key negative control still fails as it did.
6. **Commit.** `refactor(store-verify): one JSON helper and one fixture loader (C2, D3)`

### Task T2.3 — One item inventory, extracted

**Files:**

- Create: `scripts/store_verify/parser.py` (new module) — the extracted
  `_parse_items` through its tail.
- Modify: `scripts/verify-store-split.py` — call the extracted function.
- Create: `scripts/test_store_verify_parser.py`
- Re-measure:
  `python3 -I -c "import ast;t=ast.parse(open('scripts/verify-store-split.py').read());print([(n.name,n.lineno,n.end_lineno) for n in ast.walk(t) if isinstance(n,ast.FunctionDef) and n.name in ('_parse_items','record','record_inner')])"`
  → `[('_parse_items', 906, 1436), ('record', 924, 974), ('record_inner', 976, 987)]`

**Steps**

1. **RED.** `test_the_inventory_is_byte_identical_after_the_move`: write the manifest before the
   change and after it, and assert the two files are byte-identical. The anchor for the move is
   **`def _parse_items` through its `raise VerifierError(f"unsupported top-level item …")` tail,
   baseline `:906-1436`** — not through `record_inner`, which ends at 987 and would leave 449 lines
   behind.
2. **Run to verify it fails.** Expected: `AssertionError: parser.py does not hold _parse_items`. The
   assertion is on the module's contents, not on a file's presence.
3. **Implement.** Move the function and its two nested helpers into `parser.py`, import it from the
   verifier, and leave `verify-store-split.py`'s entrypoint surface unchanged. The moved function
   keeps its behaviour byte for byte: no reformatting inside the moved text in this commit, so the
   manifest's `hash` values cannot move.
4. **Run to verify it passes.** `python3 -I scripts/test_store_verify_parser.py` → `OK`; the two
   manifests are byte-identical; `scripts/test_verify_store_split.py` `Ran 196 tests` `OK`;
   `scripts/test_verify_store_extraction.py` `Ran 84 tests` `OK`.
5. **Acceptance.** Manifests byte-identical; `_parse_items` absent from `verify-store-split.py`;
   the four suites above `OK`; `wc -l scripts/verify-store-split.py` is under its cap of 7,309.
6. **Commit.** `refactor(store-verify): extract the item parser, manifest unchanged (T2.3)`

### Task T2.4 — The complexity checker and the seeded exemption ratchet (`C1`)

**Files:**

- Create: `scripts/store_verify/cc_check.py`
- Create: `scripts/test_store_verify_cc.py`
- Create: `docs/features-api/store-verify-cc-exemptions.tsv`
- Modify: `.github/workflows/ci.yml` — this task's suite line.
- Re-measure:
  `python3 -I -c "import ast;t=ast.parse(open('scripts/verify-store-split.py').read());print(max((n.lineno,n.name) for n in ast.walk(t) if isinstance(n,ast.FunctionDef)))"`
  → the measurement script in `T2.5` reproduces the table; the base counts are in the contract.

**Steps**

1. **RED.** `test_the_checker_reproduces_the_measured_baseline`: run the checker over the five
   scripts and assert it reports **48** functions above CC 15, with per-file counts 25, 9, 6, 6, 2 and
   worst values 138, 130, 101, 58, 46. Those five numbers are measured at `c06725527` under the
   convention in the contract's `measured_baseline.complexity.cc_convention`.
2. **Run to verify it fails.** Expected: `AssertionError: cc_check.py does not exist` is not the
   assertion; the assertion is `AssertionError: expected 48 functions above 15, got 0` because the
   checker is not wired yet.
3. **Implement.** `cc_check.py` counts `1` per function plus `if`/`for`/`while`/`except`/`with`/
   `assert`/`IfExp`, plus `len(BoolOp.values)-1` per `and`/`or`, plus one per comprehension clause and
   one per comprehension `if` — the contract's convention, stated in the module docstring. The
   exemption TSV seeds exactly the functions over 15, one row per function, and the checker fails when
   a function over 15 has no row **or** when a row names a function that is not over 15.
4. **Run to verify it passes.** `python3 -I scripts/test_store_verify_cc.py` → `OK` with the five
   measured numbers.
5. **Acceptance.** The 48/25/9/6/6/2/138/130/101/58/46 numbers reproduce; the exemption file has one
   row per offending function; the checker is wired in CI; `git diff --name-only` names no `.rs` file
   and does not name `docs/features-api/source-size-baseline.tsv` — the one `.tsv` this change adds is
   `docs/features-api/store-verify-cc-exemptions.tsv`, and adding it is the point of the task.
6. **Commit.** `feat(store-verify): a complexity ratchet seeded from the measured baseline (C1)`

### Task T2.5 — The complexity drain (`C1`)

**Files:**

- Modify: `scripts/verify-store-split.py` — `_parse_items` (if still over 15 after `T2.3`),
  `_verify_inherited_macro_scope` (`:2977-3310`, CC 130), `verify_tree` (`:3313-3697`, CC 101),
  `find_import_edges` (`:4322`, CC 97), `_parse_use_item_metadata` (`:2744`, CC 96),
  `_verify_macro_sensitive_order` (`:2247`, CC 87).
- Modify: `scripts/verify-store-move.py` — `verify` (`:1420-1579`, CC 58), `_verify_range`
  (`:1753-1843`, CC 40), `load_delta` (`:244`, CC 31).
- Modify: `scripts/verify-store-move-names.py` — `_local_names` (`:434`, CC 37),
  `_trait_failures` (`:1288-1384`, CC 36).
- Modify: `scripts/move-store-items.py` — `build` (`:1082-1376`, CC 83), `artifacts` (`:1433-1550`,
  CC 33), `_member` (`:585`, CC 24), `_remove_intervals` (`:923`, CC 20), `_render` (`:721`, CC 18),
  `_context_lookup` (`:1387`, CC 16).
- Modify: `scripts/check-impl-spans.py` — `impl_spans` (`:225-351`, CC 46). Its `tokenize` (CC 37)
  is gone after `T1.2`.
- Modify: `docs/features-api/store-verify-cc-exemptions.tsv` — one row removed per commit.
- Re-measure: the six worst at the base commit are
  `_parse_items 138 @906`, `_verify_inherited_macro_scope 130 @2977`, `verify_tree 101 @3313`,
  `find_import_edges 97 @4322`, `_parse_use_item_metadata 96 @2744`, `_verify_macro_sensitive_order
87 @2247`.

**Steps**

1. **RED.** `test_the_exemption_file_is_empty` asserts the TSV holds zero rows.
2. **Run to verify it fails.** Expected: `AssertionError: 48 exemptions remain` — read from the file,
   not from a missing path.
3. **Implement, one function per commit, largest first.** Extracting a branch into a named helper is
   the only allowed transformation: no behaviour change, no reformatting of the moved text, and the
   suite set below green after every step. Each step removes exactly one exemption row, so the count
   is monotonically non-increasing and a step that empties it early is visible in the diff.
4. **Run to verify it passes.** `scripts/test_verify_store_split.py` (`Ran 196 tests`),
   `test_verify_store_move.py` (132), `test_verify_store_move_populated.py` (104),
   `test_move_store_items.py` (86), `test_check_impl_spans.py`, `test_verify_store_extraction.py` (84)
   — all `OK`; `scripts/test_store_verify_cc.py` `OK`; the compatibility receipt exits 0 with both
   `OK` lines identical.
5. **Acceptance.** Zero exemptions; the checker green; every suite above `OK`; the receipt identical;
   no file grows past its cap.
6. **Commit.** `refactor(store-verify): bring every function under CC 15 (C1)`

### Task T2.6 — The mover takes its four modules (`C4`)

**Files:**

- Modify: `scripts/move-store-items.py` — remove the `GATE = _load(...)` binding (`:195`) and the 13
  `GATE.` attribute accesses on 11 lines (`:197`, `:517`, `:578`, `:582`, `:1032`, `:1067`, `:1070`,
  `:1072`, `:1491` ×2, `:1508` ×2, `:1535`); replace `GATE.main(argv)` at `:1032` with a
  `subprocess.run` naming `verify-store-move.py`.
- Modify: `scripts/test_store_verify_layering.py`
- Re-measure: `grep -o 'GATE\.' scripts/move-store-items.py | wc -l` → `13`;
  `grep -c 'GATE\.' scripts/move-store-items.py` → `11` (two lines hold two each).

**Steps**

1. **RED.** `test_the_mover_binds_no_gate_module`: assert no module-level assignment whose value is a
   `_load(...)` call is named `GATE`, no `GATE.` attribute access appears, and the mover's
   `store_verify` import set is a subset of `{constants, lexer, parser, json_util}`.
2. **Run to verify it fails.** Expected: `AssertionError: GATE is bound at module level from a
_load(...) call` and `AssertionError: 13 GATE. attribute accesses remain`. The count is 13 and the
   line count is 11; an assertion written against `grep -c` rather than `grep -o` would be wrong.
3. **Implement.** `IMPORTABLE_KINDS` from `constants`; the nine helpers re-expressed over
   `store_verify` primitives where one exists and otherwise retargeted to the module that owns the
   behaviour; the gate invocation becomes a subprocess. The `.text` reads inside the moved bodies are
   untouched in this task.
4. **Run to verify it passes.** `scripts/test_store_verify_layering.py` `OK`;
   `python3 -I scripts/test_move_store_items.py` `Ran 86 tests` `OK`.
5. **Acceptance.** `grep -o 'GATE\.' scripts/move-store-items.py | wc -l` prints `0`; the import set
   is the four names; 86 tests `OK`.
6. **Commit.** `refactor(store-move): the mover stops loading the gate (C4)`

### Task T2.7 — Delete the `NAMES` re-export proxy (`C3`)

**Files:**

- Modify: `scripts/verify-store-move.py` — delete `_load_names` (`:151-164`) and the proxy block
  `:167-197` (the `NAMES = _load_names()` binding at `:167` plus 30 alias lines,
  `SPLIT = NAMES.SPLIT` through `STORE_MODULE = NAMES.STORE_MODULE`).
- Modify: `scripts/verify-store-move-names.py` — reduced to a shim that re-exports from
  `store_verify` and holds no rule.
- Modify: `scripts/test_store_verify_layering.py`
- Re-measure: `grep -c 'NAMES' scripts/verify-store-move.py` → `31` (the binding plus 30 aliases);
  `sed -n '167p'` → `NAMES = _load_names()`; `sed -n '197p'` → `STORE_MODULE = NAMES.STORE_MODULE`.

**Steps**

1. **RED.** `test_no_reexport_proxy_in_the_move_gate` asserts no module-level `NAMES.*` alias block
   and no `_load_names()` call site, and `test_the_names_entrypoint_is_present` asserts
   `test -e scripts/verify-store-move-names.py` — the file must become a shim, **never absent**.
2. **Run to verify it fails.** Expected: `AssertionError: 30 NAMES aliases remain` and
   `AssertionError: _load_names is still bound`.
3. **Implement.** Convert from one point: every consumer imports the module that owns the behaviour,
   and `verify-store-move-names.py` becomes a one-line re-export shim that keeps its bootstrap. It
   stays one of the five Layer 1 entrypoints, so its absence would fail
   `test_bootstrap_precedes_the_package_import`.
4. **Run to verify it passes.** The layering suite `OK`; `scripts/test_verify_store_move.py` 132
   `OK`; the compatibility receipt exits 0.
5. **Acceptance.** `grep -c 'NAMES' scripts/verify-store-move.py` prints `0`;
   `test -e scripts/verify-store-move-names.py` exits 0; five entrypoints still run under `-I`.
6. **Commit.** `refactor(store-move): delete the NAMES re-export proxy (C3)`

### Task T2.8 — Split the populated suite by concern (`C3`)

**Files:**

- Modify: `scripts/test_verify_store_move_populated.py` (2,900 lines) — split into files by concern.
- Create: the sibling suites the split produces, each under 2,500 lines.
- Modify: `.github/workflows/ci.yml` — one line per new suite.
- Re-measure: `wc -l scripts/test_verify_store_move_populated.py` → `2900`;
  `python3 -I scripts/test_verify_store_move_populated.py` → `Ran 104 tests`.

**Steps**

1. **RED.** `test_the_populated_suite_is_under_the_ceiling` asserts every file the split produces is
   under 2,500 lines and that the union of their test names equals the 104 names the single file
   reports.
2. **Run to verify it fails.** Expected: `AssertionError: 1 file over 2500 lines` naming
   `test_verify_store_move_populated.py` (2,900 lines at the base commit) — the only file of the
   populated suite over the ceiling before the split; each file the split produces must come in
   under 2,500.
3. **Implement.** Split by concern, not by size: one file per subject the suite already groups its
   cases by. Move the text unchanged; no test is renamed in this commit, so the name union is a check
   rather than a coincidence.
4. **Run to verify it passes.** Every resulting suite `OK`; the union of test names equals the base
   set; the wiring suite `OK`.
5. **Acceptance.** No file over 2,500 lines; 104 tests still run; every new file is named in a `run:`
   block; `git diff --name-only` names no `.tsv`.
6. **Commit.** `refactor(store-tests): split the populated suite by concern (C3)`

### Task T2.9 — Addressable eval receipts (`P7`)

**Files:**

- Create: `scripts/store_verify/receipts.py`
- Create: `scripts/test_receipts.py`
- Modify: `.github/workflows/ci.yml` — this task's suite line.
- Modify: `docs/superpowers/plans/2026-12-26-issue-1033-eval-contract.json` — `fixture_receipts` and
  `milestone_receipts` entries.
- Re-measure: `python3 -c "import json;d=json.load(open('docs/superpowers/plans/2026-12-26-issue-1033-eval-contract.json'));print(len(d['fixture_receipts']['entries']),len(d['milestone_receipts']['entries']))"`
  → `0 0` at the base commit.

**Steps**

1. **RED.** `test_a_receipt_is_addressable`: assert `validate_receipts` rejects an entry missing any
   of `path`, `command`, `exit_code`, `content_hash`, `tree_sha`, and rejects an entry whose
   `content_hash` does not equal `sha256(command + '\n' + tree_sha + '\n' + exit_code)`.
2. **Run to verify it fails.** Expected: `ModuleNotFoundError` is **not** the assertion; the assertion
   is `AssertionError: receipts.py does not validate content_hash`, reached by importing the module
   that this task creates in its first step as an empty shell.
3. **Implement.** `receipts.py` validates and writes; the contract gains one entry per fixture and one
   per closed PR, each carrying `{path, command, exit_code, content_hash, tree_sha}`. A locally
   produced entry carries no `ci_run_url`, and that is recorded as a non-gap.
4. **Run to verify it passes.** `python3 -I scripts/test_receipts.py` → `OK`; `python3 -m json.tool`
   on the contract exits 0.
5. **Acceptance.** Validation rejects each of the five missing fields and a wrong `content_hash`;
   the contract has one entry per fixture; `json.tool` exits 0.
6. **Commit.** `feat(eval): address every receipt to a run (P7)`

### Task T2.10 — `Token.name`, and the guard retires (`A7`, `A3`, `A4`, `A5`)

**Files:**

- Modify: every script that reads `.text` for an identifier, plus `Token` itself:
  `verify-store-split.py` (175 `.text` reads), `verify-store-move-names.py` (84),
  `verify-store-move.py` (34), `move-store-items.py` (19), `test_verify_store_split.py` (5),
  `gen_store_test_split_write.py` (36), `verify-store-extraction.py` (44), `check-impl-spans.py` (0).
  Measured total: 397. No compiler ran.
- Modify: `scripts/verify-store-split.py` — remove the `T1.10` guard in the same commit that makes it
  unnecessary.
- Modify: `scripts/test_verify_store_move_hardening.py` — the guard's test becomes a
  representation test.
- Re-measure:
  `python3 -I -c "import ast,pathlib;print(sum(1 for f in ['scripts/verify-store-split.py','scripts/verify-store-move-names.py','scripts/verify-store-move.py','scripts/move-store-items.py'] for x in ast.walk(ast.parse(pathlib.Path(f).read_text())) if isinstance(x,ast.Attribute) and x.attr=='text'))"`
  → `312` for those four files (175 + 84 + 34 + 19); 397 over all eight.

**Steps**

1. **RED.** `test_a_raw_identifier_round_trips`: a fixture whose item is `r#type` must be compared
   against `type` and must **pass** the gate, and a fixture whose spelling differs must still be
   refused. Today the guard refuses the first, which is why the two tests are written together.
2. **Run to verify it fails.** Expected: `AssertionError: raw identifier refused: FAIL: raw identifier
at src/store/ladybug.rs:1: r#type` — the guard firing on a tree the representation makes benign.
3. **Implement.** `Token` gains `name`, the bare spelling; every identifier comparison reads `.name`
   and never `.text`; `_bare` becomes the only derivation and its call sites are the only ones left.
   Remove the guard when the last `.text` identifier read is gone, in the same commit.
4. **Run to verify it passes.** The hardening suite `OK`; all suites `OK`; the compatibility receipt
   exits 0 with both `OK` lines identical.
5. **Acceptance.** No `.text` read compares or derives an identifier: the count of `.text` reads
   whose comparison operand is an identifier literal is `0` in the three entrypoints and the mover
   (25 at the base commit); `.text` may stay on punctuation comparisons, which is why the measured
   312 is not the target. `grep -c 'raw identifier' scripts/verify-store-split.py` prints `0`; the
   guard's test now asserts round-tripping; no suite regresses. If instead `Token.text` is renamed
   outright, say so in this task and list all eight files with their 397 reads.
6. **Commit.** `refactor(store-verify): one spelling, one name, and the guard retires (A3, A4, A5, A7)`

### Task T2.11 — The commit predicate names what it means (`P8`)

**Files:**

- Modify: `scripts/verify-store-move.py` — `_verify_commits` (`:1863-1889`), the predicate at
  `:1878` and the message at `:1879-1883`.
- Modify: `scripts/test_verify_store_move.py` — two fixtures.
- Re-measure: `sed -n '1878p' scripts/verify-store-move.py` →
  `merges = [commit for commit, *parents in commits if len(parents) != 1]`.

**Steps**

1. **RED.** `test_a_zero_parent_commit_is_named_a_root`: feed `rev-list --parents` output holding one
   zero-parent commit and one two-parent merge, and assert the first is reported as
   `FAIL: root commit <sha> in a change with more than one move-map marker: …` and the second as
   `FAIL: merge commit <sha> …`.
2. **Run to verify it fails.** At the base commit both are reported as `merge commit`; measured with
   real `rev-list --parents` output the predicate returns `['a841afae2cf8', '2d58c7f3d8d5']` for
   parent counts `[('a841afae', 0), ('2d58c7f3', 2)]`, naming a commit with **0 parents** as a merge.
3. **Implement.** Narrow the predicate to `len(parents) > 1` for the merge case and add a
   `len(parents) == 0` branch with its own message. Exit code is unchanged in every path: 1.
4. **Run to verify it passes.** The suite `OK`; the compatibility receipt exits 0 — the 173 historical
   moves contain no zero-parent commit, so nothing about them changes.
5. **Acceptance.** Two distinct messages; the same exit code on both; the receipt identical.
6. **Commit.** `fix(store-move): name a root commit as a root (P8)`

## What is not here

- No task lowers a `source-size-baseline.tsv` row, and no task edits that file.
- No task edits `rust-toolchain.toml`. The fallback channel lives inside one CI job.
- `F1`, `P2`, `P5` and `P9` have no task: each is refused with the evidence in the design's section
  3.3.
- `E3` has no task: it is a deferral with a re-measure trigger, recorded in the contract as
  `deferred_items.E3`.
