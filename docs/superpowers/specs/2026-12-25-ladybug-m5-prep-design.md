# M5.0 preparation: gate, guard and layout stability before the test split

Issue #885 and #886, parent #858. Entry point of M5.1. One pull request, no file moved, no test
renamed. Facts are verified on `f08bd559` (branch `m5.0/prep`); line numbers are that commit's.

## 1. Problem

M5.1 deletes two test files and moves 794 tests into area folders. It needs what does not exist yet — a
gate that can record a removed item, a guard that skips nested test files, five layout-stable tests,
`module_path!` in test files, a span check — and the large `impl LadybugStore` block under 2,000 lines.

## 2. Scope and non-goals

| In                                                                            | Out                                                             |
| ----------------------------------------------------------------------------- | --------------------------------------------------------------- |
| `removals` in the move gate, with refusal cases                               | Any committed delta that uses it (that is M5.1)                 |
| Spawn guard skips nested test files; `module_path!` in test files only        | Other walkers; the general location-macro rule                  |
| Five tests made de-indent stable, by a documented one-off command             | A committed de-indent script, renames, assertions, reformatting |
| Crash tests derive their own names                                            | The third self-spawning test, `store_limits_tests.rs` (§7 Q3)   |
| Marker filenames pinned in the gate self-test                                 | Changing the gate's marker pattern                              |
| `scripts/check-impl-spans.py`, its self-test, one step in the existing CI job | New CI jobs or required checks                                  |
| In-place cut of one `impl LadybugStore` block, proved by `git diff`           | Moving code, or cutting any other `impl` block                  |

Also out: the 120,000-byte rule, the root budget, `--enforce` wiring, the nine siblings, `eval/registry.json`.

## 3. What holds today

`load_delta` reads only `additions` and `changes` and ignores every other top-level key
(`verify-store-move.py:161-188`). The source-guard walker in `tests.rs` already excludes by directory
prefix (`:31311-31314`), so only the spawn guard needs 4.2. `module_path` is a forbidden location macro in
every file (`verify-store-split.py:3987-3995`, `:4609-4616`).

## 4. Items

One item per commit; "governed lane" is the build lane, so `cargo` commands are the orchestrator's.

### 4.1 `removals` in the move gate

**Today.** `load_delta` (`verify-store-move.py:161-188`) reads `additions` and `changes` and ignores
every other top-level key, so a delta carrying `removals` loads as if the section were absent, and
removing an item still fails as `missing item` (`:851-853`). The two modules M5.1 deletes hold
`mod:store::ladybug::{store_migration,ontology_projection_tx_tests}` and 3 and 4 ordinal-keyed `use` items.

**Required.** An optional `removals` list of `{key, from_hash, reason}`. An entry is refused unless the
key is unique, names a base item, is in neither `renames` nor `changes`, `from_hash` equals that item's
hash, no current item has that key (so it cannot return as a same-key addition), and the entry is used.
The base item must be kind `mod`, test-only at base through itself or an enclosing module
(`_test_only`, `:633-652`) with no current item in that module or below it, or kind `use`, whose
enclosing module is test-only at base and holds no current item in it or below. Any other kind is
refused, as is a root `#[cfg(test)] use`, because the root is never emptied. Every top-level key other than
`additions`, `changes`, `removals` and the descriptive keys committed deltas carry (`schema_version`,
`issue`, `milestone`, `base_commit`, `description`, `upstream`) is refused. A removal entry covers its own
item only; everything else a removed module held is still accounted for by a rename or a change. A module gated only by an
`#![cfg(test)]` inside its own file cannot be removed; the gate fails closed on it.

**Red first.** Part A, runs now: add a fixture to `scripts/test_verify_store_move.py` — base with
`#[cfg(test)] mod x;` holding one test, head deleting the declaration and the file, a delta listing the
removal — then `python3 -I scripts/test_verify_store_move.py -k emptied` fails with `missing item`.
Part B shows the fail-open:

```
python3 -I - <<'PY'   # a delta whose only extra key is `removals` loads: it is ignored
import importlib.util as u, json, pathlib, tempfile as t
v = u.module_from_spec(s := u.spec_from_file_location("v", "scripts/verify-store-move.py"))
s.loader.exec_module(v)
p = pathlib.Path(t.mkdtemp()) / "d.json"
p.write_text(json.dumps({"additions": [], "changes": [], "removals": [{"key":
    "mod:store::ladybug::x", "from_hash": "a" * 64, "reason": "emptied"}]}))
print(v.load_delta(p))   # prints ({}, {}) today
PY
```

Fixtures to commit: passes — an emptied test `mod` and its `use`; refused — another kind, a non-test
module, one still holding items, an unused entry, a key still at head, a removal plus a same-key
addition, a root `#[cfg(test)] use`, a changed gate, a removal with no entry, a misspelt section.

**Files.** `scripts/verify-store-move.py`, `scripts/test_verify_store_move.py`.
**Acceptance.** `python3 -I scripts/test_verify_store_move.py` green (110 tests today); locally
`python3 -I scripts/verify-store-move.py ci --base-ref cognilogical/main` prints `no store slice in this
change` — `origin` here is a stale fork; CI keeps its own base ref. **Rollback.** Revert.

### 4.2 Spawn guard: nested files of test-only modules

**Today.** `every_spawned_task_names_its_store_caller` collects the root `#[cfg(test)] mod name;`
children (`turn_holder_tests.rs:1028-1060`) and skips a file when its path relative to
`src/store/ladybug`, minus `.rs`, is that name (`:1108-1115`). So `tests.rs` is skipped, but
`tests/turn/busy_reads.rs` is read as production. No `tests/` directory exists here, so nothing is
misread today; the defect fires when M5.1 creates it.

**Required.** Skip when the first component of that relative path is a test child, so its own file and
anything under its directory; a production child (`migration/`, `vector_store/`) is still scanned.

**Red first.** Governed lane, in a scratch copy: create `src/store/ladybug/tests/turn/probe.rs`
containing `tokio::task::spawn(async {});`, then `~/.local/bin/agent-safe cargo test --locked --bin
neurostrata-mcp every_spawned_task_names_its_store_caller` fails, listing it as an unlisted spawn. Do
not commit the probe: the layout report flags it as `orphan_file`. After the fix the run passes, and a
unit test on the extracted predicate covers `tests/turn/x`, `tests` and `migration/x`.

**Files.** `src/store/ladybug/turn_holder_tests.rs`. **Acceptance.** Governed lane: the guard test passes
with and without the probe file. **Rollback.** Revert.

### 4.3 Five tests that change tokens when de-indented

**Today.** The three inline modules of `tests.rs` sit one level deeper than the files M5.1 moves them
into, so de-indenting a body by four spaces changes the token stream of five tests and the move would
need `changes` entries for identical code — the class the M1 delta records as reflowed only because the
move removed one indent level.

| Test                                                       | Line  | Change under one less indent level                                                |
| ---------------------------------------------------------- | ----- | --------------------------------------------------------------------------------- |
| `lexical_rows_read_in_batches_are_the_rows_get_returns`    | 26928 | `.map(String::from)` loses its trailing comma (26945)                             |
| `exact_names_skip_the_types_a_search_never_returns`        | 27263 | `.chain([...])` loses its trailing comma (27265-27270)                            |
| `a_busy_read_is_retried_until_the_turn_frees`              | 27719 | the `Ok(42u64)` closure gains a block body (27736)                                |
| `a_read_still_busy_after_the_retries_returns_busy`         | 27760 | the same closure (27775)                                                          |
| `a_topology_on_a_memory_that_is_not_a_fact_is_not_checked` | 12569 | a `\`-continued string literal is re-indented, so the string token's text changes |

All five are in this pull request; the last is in `mod topology`, not `mod store_busy`, which the plan
text missed. Over the three modules: 7, 6 and 51 functions, five unstable, 58 stable.

**Required.** Bind the closure and the two arrays to locals so the format is identical at both depths,
and make the topology message depth-stable: one physical line, or `concat!`. No script ships; the
command below is the check, from the repo root, formatting each copy at its own depth — the current one
inside its `mod` wrapper, the moved one de-indented at top level — and comparing `strip_visibility`
tokens per function.

```
python3 -I - <<'PY'
import importlib.util as u, pathlib, subprocess as sp, tempfile as t
v = u.module_from_spec(s := u.spec_from_file_location("v", "scripts/verify-store-move.py")); s.loader.exec_module(v)
src = pathlib.Path("src/store/ladybug/tests.rs").read_text().splitlines(); tmp = pathlib.Path(t.mkdtemp())
def fns(text, tag):
    p = tmp / tag; p.write_text(text + "\n"); sp.run(["rustfmt", "--edition", "2021", str(p)], check=True)
    toks, out, k = v.SPLIT.tokenize(p.read_text()), {}, 0
    while k < len(toks) - 1:
        if toks[k].text == "fn" and toks[k + 1].kind == "ident":
            d, seen, j = 0, False, k
            while j < len(toks) and not (seen and d == 0):
                d += toks[j].text == "{"; d -= toks[j].text == "}"; seen |= d > 0; j += 1
            out[toks[k + 1].text] = tuple(v.strip_visibility(toks[k:j])); k = j
        k += 1
    return out
for n in ("topology", "attempt", "store_busy"):
    a = next(k for k, l in enumerate(src) if l.strip() == f"mod {n} {{")
    b = next(k for k in range(a + 1, len(src)) if src[k] == "}")
    kept = fns("\n".join(src[a:b + 1]), n + "1.rs"); moved = fns("\n".join(l[4:] for l in src[a + 1:b]), n + "2.rs")
    print(n, [f for f in kept if kept[f] != moved.get(f)])
PY
```

Today it prints the one topology name and the four `store_busy` names, with `attempt []`; after the edit
all three lists are empty, and `rustfmt --edition 2021 --check src/store/ladybug/tests.rs` is clean. This
supersedes the plan's F1: no `check-inline-dedent.py` ships, so that line needs amending elsewhere.

**Files.** `src/store/ladybug/tests.rs`. **Acceptance.** The command prints three empty lists, the
formatter check is clean, and in the governed lane the suites that run the whole module
(`lexical-generation`, `hygiene-repair`, `ingest-correctness`, `generation-retention`) pass. **Rollback.** Revert.

### 4.4 `module_path!` in test files only

**Today.** `module_path` is in `LOCATION_DEPENDENT_MACROS` (`verify-store-split.py:3987-3995`) and every
match in every scanned file is an `include_macro` violation (`:4609-4616`), over `src/store/ladybug.rs`
and every child (`:4528-4537`) — so `module_path!()` in `tests.rs` is a violation today, and 4.5 needs
one there.

**Required.** `module_path!` alone is allowed in `src/store/ladybug/tests.rs` and under
`src/store/ladybug/tests/`, and stays refused in every other file. `file`, `line`, `column` and
`include*` stay refused everywhere. `verify_m1_test_extraction.py` check S7 lists the same macros and its
batch contains `tests` (`:38-53`, `:751-792`); give it the same exemption and update its unit test.

**Red first.** Runs now: copy the module tree, add `module_path!()` to a production child and both
`module_path!()` and `include!("probe")` to `tests.rs`, then

```
python3 -I scripts/verify-store-split.py layout --root <copy> --enforce --config big.json
```

with `big.json` setting both line budgets to 1,000,000, so only the macro rule can fire. It exits 1
with three `include_macro` violations: the production child, `module_path!` and `include!` in
`tests.rs`. Afterwards only the first and third remain. `--only` cannot serve here: it applies the size
rule, not the macro one.

**Files.** `scripts/verify-store-split.py`, `scripts/test_verify_store_split.py`,
`scripts/verify_m1_test_extraction.py`, `scripts/test_verify_m1_test_extraction.py`.
**Acceptance.** That command shows exactly the two intended violations; `layout --root .` on the real
tree still reports 4 violations of the same rules; `python3 -I scripts/test_verify_store_split.py` green
(193 tests today). It must not alter the report for the current tree: the self-test pins the sha of
`2026-12-22-ladybug-m1-guard-delta.json`, which #999 and #1006 also edit. **Rollback.** Revert with 4.5.

### 4.5 Crash tests derive their own names

**Today.** `CRASH_TEST_NAME` (`tests.rs:23914-23915`) and `NON_CAS_CRASH_TEST_NAME` (`:24106-24107`)
spell out `store::ladybug::tests::<fn>` and go to `--exact` at `:24014` and `:24155`. They match today, so
both pass, and `grep` over `src/` finds no other hard-coded store test path. They rot when the tests
move: a child matching no test reaches no barrier, so the parent panics "the child exited before the
{phase} barrier".

**Required.** M5.1 nests both one module deeper, so in each parent test derive the name where the test is
written: `module_path!()`, crate prefix stripped, plus `stringify!(<that test's own name>)`. The macro
resolves in the file it is written in, so a move needs no edit. Before the first spawn, assert the
derived name appears in `<exe> --list`; printed names carry no crate prefix, which catches a bad one.

**Red first.** No check fails today: the constants are correct. The evidence is a scratch copy in the
governed lane with both tests wrapped in one extra `mod`, where the parent fails at the first barrier.
Negative control: keep the crate prefix and the new assertion fails.

**Files.** `src/store/ladybug/tests.rs` (two constants, two call sites, one assertion each).
**Acceptance.** Governed lane: both crash tests pass and the negative control fails;
`ingest-hardening` and `vector-store-split` still select them by the names they print.
**Rollback.** Revert, or revert with 4.4.

### 4.6 Marker filenames M5.1 will use

**Today.** The gate arms on `^docs/superpowers/plans/[^/]+-move-map\.json$` and requires the
`-move-delta.json` and `-move-visibility.json` siblings (`verify-store-move.py:80-83`, `:1197-1205`). The
plan's shape, `<date>-ladybug-m51-test-split-move-{map,delta,visibility}.json` and `m53-areas`, matches,
as does any other stem.

**The claimed problem does not reproduce on this checkout.** The gate accepts every stem the plan names;
the only name that would not arm it is revision 3's `…-ladybug-test-rename-map.json`, which is not a
`-move-map` file. So this is not a code fix: pin the three literal names in the gate self-test so a
later rename cannot unarm it, and state them in the M5.1 brief. The pin is green today, with no
evidential weight.

**Files.** `scripts/test_verify_store_move.py`, or none if the pin is dropped. **Acceptance.**
`python3 -I scripts/test_verify_store_move.py` green. **Rollback.** Revert, or drop.

### 4.7 Cut the large `impl LadybugStore` block in place

**Today.** The block at `src/store/ladybug.rs:505-2599` is 2,095 lines, the only `impl LadybugStore`
over 2,000 (the rest are 1,129, 1,109, 263, 166, 256, 725, 1,758). Nothing measures block spans: the
layout guard measures files, and reports the root at 12,771 lines against a 500-line budget in report
mode. M5.3 would put this block in an area file that then breaks 2,000 by construction.

**Required.** Two close-and-reopen points, in the shape the file uses between neighbouring blocks: a `}`
directly after the block's last method, the existing blank line, then `impl LadybugStore {` before the
next item's doc comment.

| Cut | Between                       | Block becomes        |
| --- | ----------------------------- | -------------------- |
| 1   | line 1178 `}` and doc at 1180 | 505-1179, 675 lines  |
| 2   | line 2015 `}` and doc at 2017 | 1181-2018, 838 lines |

The third block is 2020-2603, 584 lines. All three are one module, so visibility, `use` items,
attributes, `#[track_caller]` and cross-method calls are unaffected; no method moves, no token changes.

**Red first (I1).** Commit `scripts/check-impl-spans.py` and its self-test before the cut: it reports
every top-level `impl` span in `src/store/ladybug.rs` and exits 1 above 2,000 lines. Locally it exits 1
today, naming the 2,095-line block at 505; after the cut it exits 0 with 1,758 as the largest. It needs
no build lane, runs in the preflight, and gets one step in the existing store-split CI job.

**Cut, proved by the diff.** 4 added lines, 0 removed. Trial on a scratch copy of this checkout: the
formatter is clean (`rustfmt --edition 2021 --check --config skip_children=true`);
`layout --enforce-cycles` returns the same 4 violations and no cycle; the move gate, with the split
committed in a scratch repository, reports no failure from `_unmarked_moves` or `_reland_failures`; the
plan's 675 / 838 / 584 reproduce. Placement matters: `}` directly after the preceding method, then the
blank line, then the header passes `rustfmt --check`; the `}` after the blank line fails it.

**Files.** `scripts/check-impl-spans.py` (new), `scripts/test_check_impl_spans.py` (new),
`.github/workflows/ci.yml` (one step), `src/store/ladybug.rs`.
**Acceptance.** `python3 -I scripts/check-impl-spans.py` exits 0; `git diff --numstat --
src/store/ladybug.rs` shows `4 0`, and `git diff -U0` four one-line additions; the formatter
check is clean; governed lane: `cargo check --all-targets --locked` passes and the `--list` output is
identical to the base's. **Rollback.** Revert; four lines.

## 5. Order of the commits

| #   | Item                                | Why here                                                          |
| --- | ----------------------------------- | ----------------------------------------------------------------- |
| 1   | 4.4 guard exemption, then 4.5 names | Nothing may write `module_path!` until it lands, and 4.5 needs it |
| 2   | 4.3 de-indent stability             | Same file as 4.5, so both `tests.rs` commits are adjacent         |
| 3   | 4.2 spawn guard                     | One file, independent                                             |
| 4   | 4.1 `removals`, then 4.6 marker pin | Both in the move gate's self-test                                 |
| 5   | 4.7 span check, then 4.7 cut        | The check is red before the cut and green after it                |

## 6. Open PRs and the conflict surface

Checked with `gh` on 2026-12-25: all four open, with a 3-day window from that date, so `tests.rs` edits stay minimal.

| PR          | Shared files                                       | Where                                                                                 | Effect                                                                                                                 |
| ----------- | -------------------------------------------------- | ------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| #999, #1006 | `tests.rs`                                         | both insert 40 lines at 26816, in `mod store_busy`, before the first of the four      | none expected: our first edit is at 26928, outside their trailing context; leave the doc comments at 26924-26927 alone |
| #999, #1006 | `scripts/test_verify_store_split.py`, the M1 delta | the pinned sha constant at 40-42                                                      | none if we add fixtures in a new region and leave that delta alone                                                     |
| #1001       | `tests.rs`, `ladybug.rs`                           | 301 lines appended at end of file; one 7-line hunk at 1943, inside the block 4.7 cuts | none: 1943 is not a cut point, and a rebase either way is textual only                                                 |
| #985        | `tests.rs`                                         | 30851 and 35419                                                                       | none; outside every hunk of ours                                                                                       |

Items touching `tests.rs`: 4.3 and 4.5, inside single bodies and two constants — no reformatting, no moved
line, no edited comment. `ladybug.rs` only by 4.7.

## 7. Open questions

1. Does `scripts/check-impl-spans.py` stay root-only at 2,000 lines, as I1 says, or grow a config?
2. Does the marker pin in 4.6 ship, or does the M5.1 brief alone carry the three names?
3. The third self-spawning test, `store_limits_tests.rs:153-174`, hard-codes its name; its file is one of
   the nine siblings that stay put, so it needs the same treatment later, outside this PR.
4. Crate prefix: a literal, or `env!("CARGO_CRATE_NAME")`, which survives a rename? And does the `--list`
   preflight cost one more process per crash test?

## 8. Not verified

No compile, no test run, no `cargo`, no suite receipt. Formatter and de-indent runs used scratch copies
under `/tmp` with the host `rustfmt`, not the pinned toolchain's; the move-gate trial used a scratch repo.
