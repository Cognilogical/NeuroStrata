# Store move gate hardening: two tracks, one lexer, and a compiler oracle behind an offline gate

Issue: Cognilogical/NeuroStrata#1033. Base commit: `c06725527a6608b9faed2c1859ad2436c630fdb9`.
Status: planning only. This document, the plan and the eval contract are the whole change; no code
is written by this change.

Sibling documents:

- `docs/superpowers/plans/2026-12-26-issue-1033-store-move-gate-hardening-plan.md` — the tasks.
- `docs/superpowers/plans/2026-12-26-issue-1033-eval-contract.json` — the frozen numbers, commands
  and thresholds the plan is checked against.

Every number below was measured on `c06725527` with `python3 -I`; no compiler, no `cargo`, no
`rustc` and no `rust-analyzer` ran. Where a command's output is quoted, the command is named beside
it and the output is what it printed.

## 1. Problem

The move gate is a Python token-stream model with no name resolution and no type graph. It compares
two whole trees textually and decides whether each moved item still resolves every name it reads.
Six review rounds on #1029 closed eleven escapes one case at a time and closed no class.

Thirty items are on the record: twenty-one confirmed, nine parked. They reduce to two failure
directions that matter and one that does not:

- **False passes** — a move that changes what a name resolves to, and the gate prints `OK`. `A1`,
  `A2`, `A6`, and the two closures `P1` and `P3` are exactly this, and all five are reachable by the
  next contributor: `src/store/ladybug.rs` is 933 lines holding 226 `use` lines and 39 `mod` lines
  (`grep -c '^use '`, `grep -c '^mod '`), and the split work still to come moves those `use` items into
  populated modules — the one condition under which these five fire.
- **False refusals** — a correct move the gate refuses. `B1` is this: the trait rule is
  receiver-blind, and a developer without the compiler layer gets the refusal.
- **Neither** — thirteen items change no verdict. They are maintenance cost, correctly recorded as
  such by the issue, and they are what makes a single 35-task plan wrong.

### 1.1 The 21 confirmed items

Site references are `c06725527`. Severity is the issue's own label series, which is a different
namespace from the parked-item identifiers `P1`–`P9` in section 1.2.

| Item | Defect                                                                                                           | Site                                                                                                                                         | Home                  |
| ---- | ---------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- | --------------------- |
| A1   | Source-module residents are never trait-scope compared                                                           | `verify-store-move.py:1111`, `:1133` → `verify-store-move-names.py:1322`                                                                     | T1.3                  |
| A2   | Inline-`mod` residents miss the same predicate                                                                   | `verify-store-move-names.py:1322`                                                                                                            | T1.3                  |
| A3   | Reference names keep the raw `r#` prefix                                                                         | `verify-store-move-names.py:872`                                                                                                             | T1.10, T2.10          |
| A4   | Binding names keep the raw `r#` prefix                                                                           | `verify-store-move-names.py:131`, `:994`                                                                                                     | T1.10, T2.10          |
| A5   | Trait-member names keep the raw `r#` prefix                                                                      | `verify-store-move-names.py:1252`, `:1260`                                                                                                   | T1.10, T2.10          |
| A6   | Glob chains deeper than two hops are invisible to `lookup`                                                       | `verify-store-move-names.py:1025`                                                                                                            | T1.3                  |
| A7   | `_bare()` exists but nothing forces its use                                                                      | `verify-store-move-names.py:78`                                                                                                              | T2.10                 |
| B1   | The trait rule is receiver-blind and refuses correct moves                                                       | `verify-store-move-names.py:1260`, `:1288`                                                                                                   | T1.6                  |
| B2   | Two independent Rust lexers disagree                                                                             | `verify-store-split.py:227`, `check-impl-spans.py:135`                                                                                       | T1.2                  |
| B3   | The test oracle is the scanner under test                                                                        | `test_verify_store_move.py:362`                                                                                                              | T1.5                  |
| C1   | Two functions at CC 138 and CC 58, and a 1,938-line gate                                                         | `verify-store-split.py:906`, `verify-store-move.py:1420`                                                                                     | T2.4, T2.5            |
| C2   | Three copies of one safety helper, two of another                                                                | `verify-store-move.py:200`, `:320`, `move-store-items.py:200`, `:407`, `verify-store-split.py:1714`                                          | T2.2                  |
| C3   | The gate/test boundary is a line-counter artifact                                                                | `verify-store-move.py:155-156`                                                                                                               | T2.1, T2.7, T2.8      |
| C4   | The mover loads the gate for one constant                                                                        | `move-store-items.py:192-197`                                                                                                                | T2.6                  |
| D1   | The scopes suite is one positive control against nine negatives                                                  | `test_verify_store_move_scopes.py:48`                                                                                                        | T1.9                  |
| D2   | No fixture is compilable Rust for trait resolution                                                               | `test_verify_store_move_scopes.py`                                                                                                           | T1.5                  |
| D3   | Seven copies of one module loader across six files                                                               | `test_verify_store_move.py:274`, `:1388`, `_scopes:16`, `_populated:18`, `_stacked:11`, `_read_positions:16`, `test_move_store_items.py:285` | T2.2                  |
| E1   | `scripts/test_gen_store_test_split.py` is run by no workflow                                                     | `.github/workflows/ci.yml` (no reference)                                                                                                    | T1.8                  |
| E2   | Two test files no workflow runs: `scripts/test_classify_ratchet_prs.py` and `scripts/test-rustc-memory-guard.sh` | `.github/workflows/ci.yml` (no reference)                                                                                                    | T1.8                  |
| E3   | Two area files sit about 100 lines under the 2,000-line module budget                                            | `verify-store-split.py:3717`; `generations.rs` 1,899, `action_batch.rs` 1,888                                                                | deferred, section 3.3 |
| F1   | `use self::*;` aborts the scan instead of failing a rule                                                         | `verify-store-split.py:1109`, `:1116`                                                                                                        | refused, section 3.3  |

### 1.2 The 9 parked items and their dispositions

Measured by the M0.1 census with a matched control per case. Nothing here is re-derived.

| Item | Disposition          | What the census measured                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | Home        |
| ---- | -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------- |
| P1   | partially confirmed  | A destination that already holds a non-store glob contributes no name to either comparison: `use std::io::*;` exits 0 where the same shape with `use super::other::*;` exits 1. The surviving mechanism is narrow: the opaque-glob net at `:1107` runs only `if before`, and `before` is empty for every method name by construction, so a moved body's `.write_all()` is never held against a destination the gate admits it cannot read. A second cap sits under it: `opaque_globs` (`:1038`) expands in-store globs only while `left > 1`, so a destination that reaches `use std::io::*;` through two in-store globs reports no opaque glob at all — measured: from `m0 → a → b → std::io`, `opaque_globs('…m0')` is `set()` while `opaque_globs('…a')` is `{'std::io'}`. `T1.4` closes this cap with the same visited-set walk `T1.3` gives `lookup`. | T1.4        |
| P2   | refuted              | Every `#[path = "…"]` attribute aborts the scan at `verify-store-split.py:1565-1570` before an item is parsed, so no redirection is ever followed. Control exit 0; no-op redirect, alternate redirect and nested redirect all exit 1 with `FAIL: unsupported #[path] attribute at <file>:1`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | section 3.3 |
| P3   | confirmed            | A tree-declared `macro_rules!` expands at the invocation site. `value.pick()` exits 1 where its twin `pick_it!(value)` exits 0; `limit()` exits 1 where `get_limit!()` exits 0.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | T1.4        |
| P4   | deferred to Layer 2a | Whether `rustc` accepts `use self::*;` is a language question. What is pinned is behaviour: the scan raises `malformed use declaration at <file>:<line>` and the CLI exits 1. The suite asserts a language claim no compiler has checked.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | T1.5        |
| P5   | refuted              | `verify-cfg-boundary.py:_walk_file_uses` reads tokens, so a `use` inside a `macro_rules!` body is still found: that form exits 1 at line 3, `include!` is refused at `:272`, and the one escaping form — a qualified path expression — cannot compile in a production build when the module is `#[cfg(test)]`-gated.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | section 3.3 |
| P6   | process item         | Of 34 rule labels the two gate modules emit, 30 are asserted by a suite and exactly one move-shape predicate has no fixture: `stale change` at `verify-store-move.py:1485`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | T1.9        |
| P7   | process item         | `2026-12-20-ladybug-eval-contract.json` carries `run_id`, `log_id`, `per_fixture` and `fixture` zero times each, so no RED or GREEN claim is addressable to a run.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | T2.9        |
| P8   | partially confirmed  | `verify-store-move.py:1878` guards `len(parents) != 1`, so a zero-parent root and a two-parent merge are one case; fed real `rev-list --parents` output it names a commit with 0 parents as a merge. Not reachable through the CLI outside artificial unrelated-history merges, and conservative in every path: exit 1 either way.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | T2.11       |
| P9   | refuted              | The wider `use super::*;` new-module case refuses: the parent's alias places the trait in the new module's scope, `_in_scope` follows the glob, `_trait_failures` names it, and a control differing only by the missing glob exits 0. Nested and inline widenings are refused earlier by the added-import rule.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | section 3.3 |

### 1.3 Structural cause

Each escape is a local case of one of three under-reads: a name compared in raw spelling, a scope
walked to a fixed depth, and a body read as tokens where a compiler reads resolved names. Patching a
case leaves its siblings, and every patch lands in a suite whose oracle is the same scanner.

The fixed depth is not hypothetical. Measured on the real `_Scope`: with `c` declaring
`trait First`, `b` holding `use super::c::*;`, `a` holding `use super::b::*;` and `m0` holding
`use super::a::*;`,

```text
m0 globs: ['store::ladybug::a']
lookup First in m0: set()
lookup First one hop from c's parent (b): {'store::ladybug::c::First'}
```

Three glob hops hide a declared trait from `lookup`, which recurses with `depth=2`
(`verify-store-move-names.py:1025`). That is `A6`, and it is a false pass.

The raw spelling is no more hypothetical. Measured on `verify-store-split.py inventory` over a
fixture holding `pub fn r#type()` and `pub r#match: u8`:

```text
inventory exit=0
items: ['fn:store::ladybug::r#type', 'struct:store::ladybug::S']
```

The spelling with the prefix becomes the item key. `src/` holds no raw identifier today, so the
class has no subject — which is why `A3`, `A4` and `A5` get a detection guard in Track 1 and the
representation change in Track 2, rather than the other way round.

## 2. The architecture decision — sixth sign-off item

The issue ranked five structural options and recommended one. The earlier revision of this design
treated the hybrid as already chosen and never compared it against them; that was the single
largest defect the adversarial review found, and it is what `ARCH-1` below fixes. The decision is
now an explicit sign-off line beside `Q2`, `Q4`, `Q7`, `Q8` and `Q10`.

### 2.1 The candidates, on the same evidence

| Candidate                                                                | Shape                                                                                                                                                       | What it buys                                                                                                                                                                           | Why not, or why                                                                                                                                                                                                                                                                                                                                                      |
| ------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Issue option A — retire hand-written name resolution for populated moves | Apply each destination slice and run `cargo check`. Retires `verify-store-move-names.py` (1,621 lines) and much of the rule set.                            | The gate stops guessing at names; a compiler answers.                                                                                                                                  | Compilation proves a move **compiles**, not that it **resolves the same target**. The `A1`/`B1`/`P1`/`P3` family is exactly a rebind that still compiles, so option A alone does not close the defects it was ranked to close. It also moves every local run behind a compiler, and a `cargo check` failure names no moved item, so a refusal loses its `file:line`. |
| Issue option C — a fail-closed stopgap, about 200 lines                  | Refuse any move into a base-populated module unless the caller set is provably unchanged.                                                                   | Sound, small, and it stops the one-defect-per-week pace.                                                                                                                               | It converts every populated move into a refusal. That is a false refusal by construction, and moving `use` items into populated modules is the split work still to come — the only job this gate has left. A stopgap that blocks the job it exists for is not a stopgap.                                                                                             |
| A small targeted fix                                                     | Patch the five reachable false passes and the one false refusal in place, with no new package and no compiler.                                              | Cheapest; closes `A1`, `A2`, `A6`, `P1`, `P3`.                                                                                                                                         | Leaves `B1` unaddressed: without a compiler the refusal has no exit, and the design's own boundary says a type-level question cannot be settled in Python. The historical rate — one escape per review round, closed case by case — resumes.                                                                                                                         |
| **The hybrid (chosen)**                                                  | Layer 1 offline stdlib Python, made sound by construction where it can be; Layer 2 pinned-toolchain compiler oracles for what Python cannot answer soundly. | Layer 1 keeps the local loop, the fail-closed default and the `file:line` refusal. Layer 2 is the only thing that can clear a Layer 1 refusal, so `B1` gets an exit instead of a wall. | It is the largest of the four, and it is the only one that closes both directions. Track 2 exists to keep its cost off the critical path.                                                                                                                                                                                                                            |

### 2.2 Why the hybrid, in one paragraph

The five false passes are text-shaped and the one false refusal is type-shaped. A Python gate can be
made sound for the first class by construction — one lexer, one closure, fail-closed where it cannot
read — and cannot be made sound for the second at any size, because "does this name still mean the
same trait member" is a resolved-name question. The hybrid is the only shape that answers each class
with the tool that can answer it, and the small targeted fix is its Layer 1, not its alternative.

### 2.3 What the hybrid does not claim

- Layer 1 does not stop being an approximation. `B1`'s receiver-blindness is cleared case by case by
  a Layer 2 receipt, not removed.
- The compiler layer is not free. It needs a pinned toolchain, and `rust-toolchain.toml` today pins
  `channel = "1.100.0"` with `components = ["rustfmt", "clippy"]` — no `rust-analyzer`. That is why
  the spike is the first task and why it has a written fallback (section 3.2).
- If the spike fails and the fallback is declined, Layer 1 still ships and `B1` stays a recorded
  residual. Track 1 is designed so that is a smaller change, not a broken one.

## 3. Two tracks

### 3.1 The split

**Track 1 — closes the false passes and the false refusals.** Ten tasks. It is the critical path and
it must be mergeable and useful on its own: after Track 1, no move can pass the gate falsely by any
of the five reachable shapes, and a correct move refused by the trait rule has a machine-verified way
to be cleared. Merging Track 1 and stopping is a supported outcome.

**Track 2 — refactoring, package split, complexity, modularisation and receipts.** Eleven tasks. It
never blocks Track 1: no Track 1 task imports anything Track 2 creates, and no Track 1 acceptance
criterion moves when Track 2 is dropped. Track 2 closes no verdict.

Twenty-one tasks in total, against the previous revision's thirty-five. The reduction is
consolidation, not deletion: every one of the thirty items keeps a home.

### 3.2 The spike, first

`T1.1` is the first task of the whole change and is a single command on the governed runner. Its
subject is `rustup toolchain install 1.100.0 --profile minimal --component rust-analyzer`, and its
result decides whether `T1.6` and `T1.7` are work or speculation.

**Stated fallback if it fails.** Install a separate channel inside the `store-move-oracle` job only —
never edit the repo-wide `rust-toolchain.toml` — and if the owner declines that, Layer 2b is dropped:
`T1.6` and `T1.7` are cancelled, `B1` becomes a recorded residual in section 9, `Q8` and `Q10` lose
their subject, and the `store-move-oracle` job is not created, so no aggregator edit happens and
`T1.5` (Layer 2a, which needs only `rustc`) still lands. The contract's
`milestones[0].spike` holds the same fallback, and `T1.6`'s first step is to read it.

### 3.3 The home of every item

25 items land in a task, 4 are refused with evidence, 1 is deferred with a reason.

| Home       | Items                                             |
| ---------- | ------------------------------------------------- |
| T1.2       | B2                                                |
| T1.3       | A1, A2, A6                                        |
| T1.4       | P1, P3                                            |
| T1.5       | B3, D2, P4                                        |
| T1.6       | B1                                                |
| T1.8       | E1, E2                                            |
| T1.9       | D1, P6                                            |
| T1.10      | A3, A4, A5 (guard; representation moves to T2.10) |
| T2.1       | C3 (owning half)                                  |
| T2.2       | C2, D3                                            |
| T2.4, T2.5 | C1                                                |
| T2.6       | C4                                                |
| T2.7, T2.8 | C3 (completing halves)                            |
| T2.9       | P7                                                |
| T2.10      | A7, and the retirement of T1.10's guard           |
| T2.11      | P8                                                |

**Refused, with the evidence that refuses them.** None of these is postponed. Nothing is left to do.

- **F1** — the close criterion is already met at `c06725527`. A fixture holding `use self::*;` gives
  `error: malformed use declaration at src/store/ladybug.rs:1`, exit 1 from
  `python3 -I scripts/verify-store-split.py inventory`; the move gate's `main` converts the same raise
  to `FAIL: <message>`. Tests assert the message at `test_verify_store_split.py:3517`, `:3716`,
  `:3919`, and the table at `:7111`. What remains open is the _language_ claim that those forms are
  invalid Rust, which no Python check can settle — that is `D2`, and it is `T1.5`.
- **P2** — `#[path]` aborts the scan before an item is parsed; three redirection shapes and a no-op
  redirection all exit 1, a control exits 0.
- **P5** — a `use` inside a `macro_rules!` body is still tokens, so the cfg-boundary gate catches it;
  `include!` is refused; the one escaping form cannot compile in a production build.
- **P9** — the wider `use super::*;` case refuses, with a control that differs only by the missing
  glob and exits 0.

**Deferred, with the reason.** **E3** — `generations.rs` is 1,899 lines and `action_batch.rs` 1,888
against `module_max_lines: 2000`, so 101 and 112 lines of headroom. The headroom is a budget fact,
not a defect, and #1036 has just moved every size limit; a task now would edit nothing. It is
re-measured when #1034 (Rust 2024 reformat) lands and the numbers are compared again at that point.
The deferral is recorded in the contract as `deferred_items.E3`.

## 4. Owner sign-off decisions

Six items, each changing what gets built rather than how it is written. Every item is a proposed
default: confirm or override. If one is overridden, the section named in it is the only place that
changes.

**ARCH-1 — the two-layer hybrid, against the alternatives in section 2.1.** _Proposed default_:
build Layer 1 as a fail-closed offline stdlib gate and Layer 2 as compiler oracles behind it, as
section 2.1's fourth row. _Rationale_: it is the only candidate that closes both the five reachable
false passes and the one false refusal; option A cannot see a rebind that compiles, option C creates
a false refusal where the work still to come is, and the small targeted fix is Layer 1 of the hybrid
rather than a rival to it. _If overridden to option A_: `T1.3`, `T1.4`, `T1.10` and `T2.10` are
cancelled, `verify-store-move-names.py` is retired for populated moves, and `A1`/`B1`/`P1`/`P3` are
recorded as closed-by-compilation with the rebind gap named in section 9. _If overridden to option
C_: `T1.3`, `T1.4` and `T1.6` collapse into one ~200-line task and Track 1 is three tasks.

**Q2 — what proves the 173 historical moves still resolve.** _Proposed default_:
`python3 -I scripts/verify-store-move.py ci --base-ref 2811fab6d` is the mandatory non-vacuous
compatibility receipt for `A1`, `A2`, `A6`, `P1` and `P3`, over the two move commits inside that
range (`b1d6e95f7`, `8627d62a5`; 20 + 153 = 173 moves). No `replay` subcommand is added.
_Rationale_: `run_ci` returns early only when the delta holds no store file, so early return is a
property of which base is named. Measured at `c06725527`: exit **0**, **14** `commit` lines, **12** ×
`no store slice in this change`, and both `OK (…)` lines —
`OK (3180 base items conserved, 20 moved, 26 added, 14 changed)` and
`OK (3206 base items conserved, 153 moved, 401 added, 102 changed)`. Those two lines are the frozen
part of the criterion; the commit-line count rises with the branch and is not frozen. `A1` and `A2`
_increase_ the resident set, so a receipt that cannot fail is not evidence.
_If overridden_: Track 1 ships without a compatibility receipt and section 9 records the gap.

**Q4 — the scope of the 2,500-line suite ceiling.** _Proposed default_: bind ≤ 2,500 lines to every
newly created test file and to every file produced by splitting
`test_verify_store_move_populated.py` (2,900 lines); put new hardening tests in a dedicated sibling
suite rather than growing `test_verify_store_move.py` (2,641 lines); and leave the two grandfathered
suites alone — `test_verify_store_split.py` (10,022 lines) and `test_verify_store_move.py` — because
after #1036 a size limit is a cap: `test_verify_store_split.py` has a 15,033-line row in
`source-size-baseline.tsv`, and `test_verify_store_move.py` has no row and sits under the 4,500-line
ceiling. Declare the split of `test_verify_store_split.py` out of scope.
_Rationale_: the literal reading pulls a 10,000-line split into this change — work no one has
budgeted and no one can prove behaviour-preserving. _If overridden toward the literal reading_:
Track 2 absorbs it as its own task before `C3` can close.

**Q7 — where the Layer 2 modules live.** _Proposed default_: `fixture_compile_oracle.py`,
`scip_decode.py` and `scip_oracle.py` live in **`scripts/store_oracle/`**, a sibling package of
`scripts/store_verify/`, so `scripts/store_verify/` stays 100% standard library and 100%
compiler-free by directory boundary, enforced by an AST test in `scripts/test_store_verify_layering.py` (added by `T2.1`, because the package does not exist before it) forbidding `subprocess`, `rustc`,
`cargo` and `rust-analyzer` inside it. _Rationale_: the previous revision's invariant ("Layer 1
imports no third-party module and never runs a compiler") was false of the directory it named, and
the AST guard would have scanned compiler-driving code. `scripts/store_verify/` does not exist yet,
so the shape is free. _If overridden_: the shape becomes `store_verify/layer2/` and the invariant is
restated per subpackage.

**Q8 — what identifies a tree when there is no git tree.** _Proposed default_: the receipt carries
tagged `base_tree` and `head_tree` strings — `"git:<40-hex>"` for a git commit or tree, or
`"digest:<64-hex>"` for a non-git fixture directory, the digest being SHA-256 over the sorted
`(relpath, sha256(bytes))` pairs of the scanned `.rs` files. Both are enforced by exact match and a
mismatch exits 2. _Rationale_: fixtures are written under `tempfile.mkdtemp()` and have no commit, so
a bare `"<40-hex>"` either made every fixture receipt exit 2 or forced an exemption — and exempting
fixture receipts removes exactly what exit 2 is for. _If overridden toward git-only identity_:
`T1.6`'s end-to-end receipt assertion is dropped and section 9 gains the residual.

**Q10 — which refusals a `--semantic-oracle` receipt may clear.** _Proposed default_: restrict
clearance to the labels the gate actually emits for name and trait resolution —
`{"trait import", "trait lost", "opaque scope", "macro expansion"}`. A receipt that tries to clear a
structural, conservation, delta-grammar, layout, size or commit-topology refusal —
`stale change`, `malformed use declaration`, `duplicate delta removal`, `oversize_module`,
`missing item`, `changed hash`, `visibility`, `merge commit` and their siblings — fails closed with
exit 2. _Rationale_: a DefId-equality receipt is evidence about name resolution and nothing else.
The previous list held five labels and included `trait scope`; **nothing emits `trait scope`** —
`grep -rn 'trait scope' scripts/` returns exactly one hit, a docstring at
`test_verify_store_move_scopes.py:193`. The emitters are `trait import`
(`verify-store-move-names.py:1351`, `:1380`) and `trait lost` (`:1357`); `opaque scope` and
`macro expansion` arrive with `T1.4`. An allowlisted label no rule can raise is dead vocabulary that
reads as coverage. _If overridden toward keeping `trait scope`_: one task adds the rule that emits it
and the frozen label count becomes 37 rather than 36. _If overridden toward every rule_: the
allowlist becomes documentation and `P1`'s and `P3`'s clearance paths lose their fail-closed
guarantee.

## 5. Target architecture

### 5.1 Layer 1: offline, stdlib, fail-closed

Layer 1 is the whole of `scripts/` today plus the closures Track 1 adds, sharing one lexer and one
item inventory. It runs under `python3 -I` with no third-party import and no compiler, so a developer
can run it on a machine with no Rust toolchain and a refusal is always attributable to a rule that
printed a `file:line`.

Where Layer 1 cannot read something, it refuses. `P1` and `P3` are the two cases; `T1.4` makes both
refuse instead of passing.

### 5.2 The token invariant, and the guard that buys time

A token carries both its spelling and its bare name, and only the bare name derives an identifier for
comparison, so the raw-identifier class becomes unrepresentable rather than patched at each site.
That is the right invariant and it is a five-script, eight-file migration: `A3`, `A4` and `A5` have
**zero subjects** in `src/` today, so the migration closes nothing now. Track 2 holds it (`T2.10`).

Track 1 buys the same class detected-on-arrival for a few lines: Layer 1 refuses a tree in which any
`src/store/**/*.rs` declares a raw identifier, naming the file, the line and the spelling. Measured at
`c06725527`, the gate accepts such a tree today and carries the prefix into the item key — the
transcript is in section 1.3.

### 5.3 One lexer

`verify-store-split.py:227` and `check-impl-spans.py:135` are independent `tokenize` implementations
that disagree about the same file. `T1.2` keeps one: `check-impl-spans.py` imports the split lexer's
`tokenize` through the same `_load` indirection the tree already uses for its sibling scripts, and its
own implementation and its `_scan_string`/`_scan_raw_string`/`_scan_char` helpers are deleted. The
span checker's output is AST-shaped and does not depend on the disagreement, so this changes no
verdict; what it removes is a second token model that the new closures would otherwise have to be
reasoned about twice.

### 5.4 Scope closure and residents (A1, A2, A6)

`_Scope.lookup` recurses with `depth=2`, so a three-hop glob chain is invisible (section 1.3). Track 1
replaces the depth counter with a visited-set walk: a glob is followed until no new module appears, at
which point the answer is complete because the module graph is finite. The same walk feeds the
resident comparison, so a resident in the source module, in the destination module and in a nested
inline `mod` are all compared — `A1` and `A2`, which today are compared for neither.

The closure is cycle-safe by construction: the visited set is the module set, so a cyclic module graph
terminates and terminates with the complete answer.

### 5.5 The two fail-closed closures (P1, P3)

**P1** — the opaque-glob net at `verify-store-move-names.py:1107` runs only `if before`, `before`
is empty for every method-call leaf name by construction (`targets('write_all')` returns nothing), so
a moved body's method call is never held against a destination the gate admits it cannot read. Track 1
widens the guard past that condition: a method-call leaf name whose destination module takes in a glob
the gate cannot read is refused with `opaque scope`, naming the glob. The net is reached through `opaque_globs`, whose own `depth=2` cap hides a glob that arrives two in-store hops away; the task removes that cap with the closure walk of §5.4, so one walk answers both questions.

**P3** — a tree-declared `macro_rules!` expands at the invocation site, and `_called_names` reads an
invocation as inert because it holds neither `?` nor `.name(`. Track 1 resolves an invocation whose
declaration is in the tree to the names its body calls, and refuses with `macro expansion` when the
destination module takes a matching resident or import. A macro declared outside the tree stays
unreadable and therefore fail-closed, which is the same rule.

Both labels are in `Q10`'s allowlist, so a Layer 2 receipt can clear them, and nothing else can clear
them without one.

### 5.6 Layer 2a: the fixture compilation oracle (D2, B3, P4)

`scripts/store_oracle/fixture_compile_oracle.py` parses every fixture with
`rustc --edition 2021 --emit=metadata -Zparse-only`-equivalent shallow compilation and reports a
structured outcome per fixture. It exists for three reasons:

- `D2` — no fixture in `test_verify_store_move_scopes.py` is compilable Rust for trait resolution, so
  the suite asserts resolution behaviour over text that no compiler would accept.
- `P4` — the suite asserts that `use self::*;` and its siblings are invalid Rust, with no oracle.
- `B3` — `test_verify_store_move.py:362` computes its expected inventory with
  `SPLIT._scan_root_with_tokens`, the scanner `verify()` itself uses. Until Layer 2a exists, Track 1
  states that limitation in the suite's own docstring, which is the form the issue accepted.

Layer 2a needs `rustc` only, so it lands whether or not the spike passes.

### 5.7 Layer 2b: the semantic oracle and the receipt (B1)

`scripts/store_oracle/scip_oracle.py` runs `rust-analyzer scip` over the base and head trees, decodes
the protobuf-encoded `index.scip` in `scip_decode.py` — a length-delimited field walker, since the
oracle package takes no third-party import — and compares the resolved definition of every name a
moved item reads. `verify-store-move.py` gains `--semantic-oracle <receipt>`. A Layer 1 refusal on an
allowlisted label (`Q10`) is cleared only by a receipt whose `base_tree` and `head_tree` match the
trees under test (`Q8`) and whose per-name definitions are equal.

That is `B1`'s exit: the receiver-blind trait rule still refuses, and a developer who can run the
oracle can now prove the refusal wrong instead of arguing with it. A developer who cannot run it still
gets the refusal, and section 9 says so.

### 5.8 CI wiring (E1, E2)

`ci.yml:838-849` runs seven suites then the gate. Two `scripts/test_*.py` suites and one
`scripts/test-*.sh` suite are run by no workflow at `c06725527`: measured with a predicate that strips
YAML comments and resolves `bash scripts/test-*.sh` wrappers, the uncovered set is exactly
`test_classify_ratchet_prs.py`, `test_gen_store_test_split.py` and `test-rustc-memory-guard.sh`. The
naive predicate — "the basename appears anywhere under `.github/workflows/`" — returns six over the
same subject set, because it cannot see the three suites one wrapper runs, and it is satisfied by a
comment: the string
`# python3 -I scripts/test_fake_suite.py is only in a comment` contains the basename.

Track 1 adds the three lines and, more importantly, adds `scripts/test_workflow_wiring.py`, which
asserts the class cannot recur. Its predicate is the measured one: read `run:` text, strip YAML
comments, resolve wrapper scripts, and require every `scripts/test_*.py` and every `scripts/test-*.sh`
to appear in a `run:` block. It names itself in its own wiring list — a predicate over
`scripts/test_*.py` that omits the file making the assertion reproduces the defect it closes.

## 6. The size ratchet after #1036

PR #1036 is **merged** as `c06725527`. It raised `CEILING` from 3,000 to 4,500
(`verify-source-size.py:41`), raised every baseline row by 50%, and retired rule 7 — the rule that made
a row equal to its file — with the rule 3 shrink reminder. Read from the file as it is now:

```text
  2. listed file grown past its row: fail (a row is a cap; a file may sit
  3. (retired: no reminder for a file under its row)
```

So the mechanics this change inherits are:

- **A row is a cap.** A file may sit anywhere at or under its row. There is no "lower the row to the
  file" step anywhere in either track, and no task may add one.
- **A shrink is not a failure.** `python3 -I scripts/verify-source-size.py --root . --baseline
docs/features-api/source-size-baseline.tsv` exits **0** printing
  `verify-source-size: OK (605 measured files, 35 baseline rows)`. The `ci` form adds only the
  raise check against a merge base.
- **The rows this change could touch already have enormous headroom**: `verify-store-split.py` is
  4,873 lines against a row of 7,309, and `test_verify_store_split.py` is 10,022 against 15,033. An
  extraction that shrinks a file needs no row edit; a new suite under 2,500 lines needs no new row,
  because the no-row failure fires only at `CEILING` (`:185-188`).
- **Consequence: this change makes no edit to `source-size-baseline.tsv`.** That is an acceptance
  criterion on every PR, and it is also why #1032's row deletion in that file cannot conflict.
- **A raise is still forbidden** (rule 6). Running the `ci` form against `c06725527^` fails on 35 rows,
  because #1036 itself raised them: that is the owner-approved exception, not a defect of the check.

## 7. Pull requests, order, merge gate and rollback

Eight PRs. Five are Track 1 or the documents that describe it; three are Track 2.

| PR   | Tasks                                    | Order | Merge gate                                                                                                                                                                                                       | Rollback                                                                                                                                              |
| ---- | ---------------------------------------- | ----- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| PR-1 | none — this spec, the plan, the contract | 1     | `python3 -m json.tool` on the contract exits 0; `prettier --check` clean on all three; `git status --porcelain` names only the three files. Touches no `.py` or `.rs`, so no gate can move.                      | Revert alone at any time. Nothing depends on it.                                                                                                      |
| PR-2 | T1.1                                     | 2     | The spike's two commands and their transcript recorded in the contract's `milestones[0].spike`, including the resolved `rust-analyzer` version or the failure text. Docs-only; no code.                          | Revert alone.                                                                                                                                         |
| PR-3 | T1.2, T1.3, T1.4, T1.10                  | 3     | Every edit is inside `scripts/`; the hardening suite green; the compatibility receipt exits 0 with both `OK` lines byte-identical; `git diff --name-only` names no `source-size-baseline.tsv` and no `.rs` file. | Revert the branch. Independently revertible while PR-4 has not landed.                                                                                |
| PR-4 | T1.5, T1.6, T1.7                         | 4     | Captures an oracle receipt on a store-touching delta, uploads it, and the `store-move-oracle` result reaches the aggregator as `success`. If the spike failed: T1.5 only, and the job is not created.            | Revert alone: it adds files and one job and edits no rule. That is why the aggregator edit is a **single commit at the end** of PR-4.                 |
| PR-5 | T1.8, T1.9                               | 5     | `scripts/test_workflow_wiring.py` red before the wiring and green after; every `scripts/test_*.py` and every `scripts/test-*.sh` present in a `run:` block; controls pass. Independent of PR-4.                  | Revert alone; the suites it wires stay wired through the wrapper.                                                                                     |
| PR-6 | T2.1, T2.2, T2.3, T2.11                  | 6     | Layering suite green; no duplicate loader and no duplicate strict-JSON helper remains, counted by AST; the compatibility receipt still exits 0.                                                                  | Revert the branch.                                                                                                                                    |
| PR-7 | T2.4, T2.5                               | 7     | Complexity checker green with the exemption file emptied monotonically: one row removed per commit, never re-added.                                                                                              | Revert the branch; the checker and the exemptions move together.                                                                                      |
| PR-8 | T2.6, T2.7, T2.8, T2.9, T2.10            | 8     | Mover imports only the four named modules; `verify-store-move-names.py` is a shim and present; the split suites green; the guard from T1.10 is removed only in the commit that lands `Token.name`.               | Revert the branch. T2.7 is the only irreversible-looking step, and it is safe because the file becomes a shim and three tests fail if it goes absent. |

Ordering against the two open PRs:

- **#1032 (draft, dependency upgrade)** touches `.github/workflows/ci.yml`, `nightly.yml`,
  `release.yml`, `Cargo.toml`, `Cargo.lock`, `docs/features-api/source-size-baseline.tsv` (it deletes
  the `src/store/wal_accounting.rs` row) and three `src/store/ladybug/*` files. It is the only
  collision that matters: PR-4 and PR-5 both edit `ci.yml`. Land #1032 first. If it has not landed,
  the `ci.yml` hunks are in different regions and merge textually, but the reviewer then has three
  workflow files in view instead of one, so our `ci.yml` PRs must be the only workflow change in
  their PR. Our change never edits the TSV (section 6), so its row deletion cannot conflict.
- **#1034 (draft, Rust 2024 reformat)** touches 313 files, mostly `src/store/**`, plus the
  `--edition 2021` string in `gen_store_test_split_write.py` and `move-store-items.py`. It no longer
  blocks on the size ratchet — measured on its head, `source-size-ratchet` **passes** in 34s, because
  #1036 raised the rows — and it still fails `staged-production` for reasons of its own; its
  `test (ubuntu, shard 2)` and `test (ubuntu, shard 3)` checks read `pending`, not failing, when last
  checked on 2026-12-26, and no check named bare `test (ubuntu)` exists in the run — refresh the check
  states at execution time. Nothing in this change depends on it, and it does
  not touch a Python file's semantics, so either order works. What it does invalidate is the two area
  file line counts in `E3`; that is why `E3` is a deferral with a re-measure, not a task.

## 8. Test strategy and risks

**Every task carries a behavioural RED.** The RED is a rule firing wrongly, never a missing file: a
fixture tree driven through the real CLI or the repo's own harness, an assertion on the message the
failure must print, and the measured `OK` line it prints instead. The one existence check allowed is
`test -e <path>`, which exits 1, and it is used only where the check is literally existence.

**`python3 -I` on a missing file exits 2, not 1.** Measured:
`can't open file '<abs>/scripts/definitely_not_here.py': [Errno 2] No such file or directory`. Any
planned RED that quotes exit 1 for an absent module is wrong, and none of them do.

**Accounting for #1036 in the acceptance criteria.** No task lowers a baseline row; no task's
acceptance is "the row equals the file"; and every PR asserts that `source-size-baseline.tsv` is not
in the diff.

**Risks, ranked by what they cost if they fire.**

| Risk                                                                                                                                        | Mitigation                                                                                                                                                                                                                                                                                      |
| ------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The `rust-analyzer` component is not installable on the pinned channel, so B1 has no exit.                                                  | `T1.1` runs first, before any code, with the fallback in section 3.2 written into the contract.                                                                                                                                                                                                 |
| The fixture counting predicate is written as a text scan and is satisfied by a comment.                                                     | `T1.8` states the predicate exactly: `run:` text, comments stripped, wrappers resolved, itself included. Measured baseline residue is 3 names.                                                                                                                                                  |
| A new rule refuses correct moves — the anti-goal.                                                                                           | Every closure ships with a passing control (`T1.9`), and the compatibility receipt over 173 historical moves is a merge gate on PR-3.                                                                                                                                                           |
| The oracle job makes unrelated PRs red.                                                                                                     | The job succeeds vacuously when the delta holds no store file; it never `skipped`, because `skipped` fails the aggregator. `timeout-minutes` is set explicitly — `grep -c 'timeout-minutes' ci.yml` is **1** today, and a hang and a `cancelled` result are the same failure to the aggregator. |
| Required checks are not enforced against an up-to-date base (`strict_required_status_checks_policy: false` in `scripts/main-ruleset.json`). | Each PR in the sequence is rebased on `main` and re-run before merge.                                                                                                                                                                                                                           |
| A reviewer writes a bare `**P1**:` badge in a PR comment, and `gate-receipt` reads a P1/P2 badge as a gating marker.                        | Reviewers use `VERDICT: HOLD` plus `REQUIRED:`; the plan's executor notice says so once.                                                                                                                                                                                                        |

## 9. What stays unproven

1. **`rust-analyzer` on `1.100.0` is unproven until `T1.1` runs.** `rust-toolchain.toml` pins the
   channel with `components = ["rustfmt", "clippy"]`, and nothing in this repository installs the
   component.
2. **Layer 1 does not stop being an approximation.** `B1`'s receiver-blindness is cleared case by
   case by a receipt, not removed.
3. **A developer without the oracle still gets the refusal.** That is `B1`'s residual after Track 1,
   and it is the honest statement of what Layer 2 is: an exit for those who can run it.
4. **`E3` is a deferral, not a closure.** The two area files are re-measured after #1034 lands.
5. **`A3`, `A4`, `A5` remain unrepresentable only by guard until `T2.10`.** Track 1 detects; it does
   not represent.
6. **No compiler ran for any number here.** Every Rust claim in this document is about Python
   behaviour over Rust text, which is the whole point of the two-layer split.
