# Store Import Rule Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the token-based name resolver in PR #972 with a short list of allowed import forms, then merge #972.

**Architecture:** A production module below `store::ladybug` names another one through a module-level `use` that goes through the root. Other routes written in ladybug's own files are refused with file and line, so the only thing resolved is the chain of explicit `use self::` re-exports. A cycle search runs over the resulting edges. This guards module imports; it is not Rust name resolution and does not prove the modules independent.

**Tech Stack:** Python 3, `unittest`, the token scanner in `scripts/verify-store-split.py`.

**Spec:** [M3 plan](2026-12-23-ladybug-m3-identity-migration-plan.md), §1 rule 3 and §5 V1 item 6.

## Global Constraints

- No local Rust build, no tool install, no new dependency, no CI job change, no change under `src/`.
- Keep the flag `--enforce-cycles` and the rule name `module_cycle`; CI and the M3 plan call them.
- Keep `_is_test_only` and `_cfg_predicate`; `verify-store-move.py` calls the former. That script does not change.
- A check that cannot run fails ("the cycle check could not run").
- No allowlist and no per-file exception.

## Analysis

Measured on `646133ff` with a throwaway prototype of the rule below (about 140 lines, against about 385 for the resolver and its helpers).

| Question                                        | Result                                                                                                                                                                                                              |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Does the real tree pass?                        | 0 refusals, 0 cycles                                                                                                                                                                                                |
| Is the pass non-vacuous?                        | 3 edges: `limits → wal_probe`, `wal_recovery → limits`, `wal_recovery → wal_probe`                                                                                                                                  |
| Does anything the resolver rejects get through? | No, over the 51 trees of `ModuleCycleTests`: 34 rejected by both, 3 accepted by both, 1 errors in both, 13 newly refused                                                                                            |
| Bypasses found in review                        | The resolver misses all four tried: a root macro that expands into a sibling, a raw-identifier module, a `::<crate>::store::ladybug` path, a re-export in an unrelated module. The new rule refuses the first three |

The 34 shared rejections are mostly refusals of a form, not cycle detections. The corpus shows the new rule is no looser on those trees, nothing more.

Rejected alternatives: merging the resolver as it is (misses the four bypasses and keeps producing review findings); `cargo-modules` 0.28.0 (no edges from function bodies); a written rule for deferring findings (wrong about the code); deleting the check (V1 item 6 asks for it).

## The rule

Scope: production modules below `store::ladybug` at any depth, plus two checks on the root file. Allowed rows are tested first.

| Form                                                                                                                              | Verdict                       |
| --------------------------------------------------------------------------------------------------------------------------------- | ----------------------------- |
| `use super::Name;` / `use super::{A, B};`, module directly below the root                                                         | allowed                       |
| `use crate::store::ladybug::Name;` or braced, any depth                                                                           | allowed                       |
| `use self::child::Name;` or braced, any visibility, `child` declared here                                                         | allowed, an edge to the owner |
| `Kind::Variant` after either root prefix, `Kind` not a module                                                                     | allowed, resolved on `Kind`   |
| `pub(crate)`, `pub(self)`, `pub(super)`, `pub(in …)` clauses                                                                      | ignored                       |
| `super` two or more levels down, or `super::super` anywhere                                                                       | refused                       |
| `super::`, `self::`, `store::ladybug` (any prefix) or a path starting `<production child>::`, outside a module-level `use`        | refused                       |
| a `use` of a declared child without `self::`                                                                                      | refused                       |
| glob or `as` in a `use` that starts `super` or `self` or reaches `ladybug`                                                        | refused                       |
| importing a module or a path through one (`use super::turn;`, `use super::turn::X;`)                                              | refused                       |
| `use` whose target is `crate` or `crate::store` itself (alias, `*`, `{self}`); any other `use` holding both `store` and `ladybug` | refused                       |
| `store::X` (use or expression) where the root binds `X` from a child                                                              | refused                       |
| `extern crate` in a body (at top level the scanner already fails), `macro_use`, `macro_export`                                    | refused                       |

Root file:

- A production `use` names a child only as `use self::<child>::Name`, never a child module itself, with no `as` and no glob. No root `use` may mention `ladybug` or start from a name taken from a child.
- A `macro_rules!` body may not contain `super::`, `self::`, `store::ladybug`, `<production child>::`, or a name the root binds from a production child.
- `macro_use` and `macro_export` attributes on any item are refused.

A `use` inside a body may name nothing under `ladybug`, however its braces are written. One built from `$crate` or a macro variable is refused, since its path is not known here.

A `use self::child::` re-export, in any module, names exactly one item (no `Kind::Variant`). A child may not re-export a name it imported through the root (no `pub` on such a `use`).

**Owner.** Start at the root's `use self::` bindings for the name and follow child bindings through every re-export, carrying a set: a name bound twice (different `cfg`) has every owner, at any level. A name the root does not bind is a root item and gives no edge.

**Spelling.** Strip `r#` from every identifier before comparing.

**Test code.** A module or whole item for which `_is_test_only` is true is skipped. A `#[cfg(test)]` statement or method inside a production item is not skipped, so a refused path there is refused; write the import as a module-level `#[cfg(test)] use`.

**Messages.** Refusals read `import refused: <file>:<line>: <reason>`; cycles keep `import cycle between child modules: …`. Both are `module_cycle` violations, one each.

**Not seen** (nor by the resolver): methods and trait impls, including a root type's methods defined in a sibling's `impl` block; root `type` aliases and wrapper functions; macros, re-exports and wrappers written outside `store/ladybug`.

## Review Focus

- `pub(in crate::store::ladybug)` on a function, struct, field and method: allowed (M3b needs it).
- A raw-identifier module and import: treated as the plain name.
- One name bound twice, at the root and at an intermediate `migration.rs`: every owner.
- A tree with two refusals and a cycle: all three reported.
- `super::` inside comments, doc comments and strings: not reported.

---

### Task 1: The new rule

**Files:**

- Modify: `scripts/verify-store-split.py` (from `_CYCLE_ROOT`, line 4183, to the end of `find_module_cycles`; its call in `scan_layout`)
- Test: `scripts/test_verify_store_split.py`

**Interfaces:**

- Produces: `find_import_edges(root_arg: str) -> tuple[list[str], dict[str, set[str]]]` (refusal messages, edges between full module paths) and `find_cycles(edges) -> list[list[str]]` (sorted groups of two or more, relative to `ladybug`). `scan_layout` calls each once inside its existing `try`. `find_module_cycles`, `_use_leaves`, `_without_test_parts` and `_CYCLE_DEF_KINDS` are deleted.

- [ ] **Step 1: Write the failing tests** in `class ImportRuleTests`, one per table row, owner rule and Review Focus line. Cycle tests use only allowed forms; each refusal tree contains exactly one refused form and asserts its reason.

```python
class ImportRuleTests(unittest.TestCase):
    setUp, tearDown, tree, cycles = (
        ModuleCycleTests.setUp, ModuleCycleTests.tearDown,
        ModuleCycleTests.tree, ModuleCycleTests.cycles,
    )

    def refused(self, needle: str) -> None:
        messages = self.cycles(1)
        self.assertEqual(len(messages), 1, messages)
        self.assertIn("import refused", messages[0])
        self.assertIn(needle, messages[0])

    def test_child_path_in_parent_is_refused(self) -> None:
        self.tree("mod a;\n", a="mod x;\npub fn f() { x::g() }\n",
                  a__x="pub fn g() {}\n")
        self.refused("a.rs:2")

    def test_visibility_clause_is_not_a_path(self) -> None:
        self.tree("mod a;\n", a="pub(in crate::store::ladybug) struct S {\n"
                  "    pub(in crate::store::ladybug) x: u8,\n}\n")
        self.assertEqual(self.cycles(0), [])

    def test_name_bound_twice_follows_every_owner(self) -> None:
        self.tree(
            "mod a;\nmod b;\nmod c;\nuse self::a::fa;\n"
            "#[cfg(unix)]\nuse self::b::g;\n#[cfg(not(unix))]\nuse self::c::g;\n",
            a="use super::g;\npub(super) fn fa() { g() }\n",
            b="use super::fa;\npub(super) fn g() { fa() }\n",
            c="pub(super) fn g() {}\n",
        )
        self.assertIn("a, b", self.cycles(1)[0])
```

Allowed rows each get a passing tree, including the lines the move tool writes: `use self::migration::X;` in the root, `pub(super) use self::catalog::X;` in `migration.rs`, `use crate::store::ladybug::X;` in `migration/catalog.rs`. Cycle cases: two children through root re-exports; `identity` ↔ `migration::catalog`; `migration` ↔ `migration::catalog`. Bindings point only at child modules, so owner resolution cannot loop.

- [ ] **Step 2: Run** `python3 -m unittest scripts.test_verify_store_split.ImportRuleTests -v`. Expected: refusal tests fail on their assertions. Owner and allowed-form tests may already pass; they are regression tests.
- [ ] **Step 3: Implement** the two functions and the `scan_layout` call. The scanner gives `::` as one token and keeps `r#`.
- [ ] **Step 4: Rewrite `ModuleCycleTests` as the corpus.** Keep every source tree. Trees the resolver rejected assert `cycles(1)` is non-empty. These eight tests now refuse and are renamed `..._is_refused`: `both_branches_of_a_test_gated_if_are_ignored`, `cfg_test_modules_and_items_are_ignored`, `cfg_that_requires_test_is_ignored`, `local_named_like_a_sibling_is_not_a_reference`, `locally_defined_name_shadows_a_glob_import`, `method_name_is_not_a_reference`, `self_referring_reexport_terminates`, `test_gated_parts_of_a_production_item_are_ignored`. What three of them used to protect (test modules, test items and locals are not references) moves into `ImportRuleTests` in allowed forms.
- [ ] **Step 5: Add the real-tree test:** `find_import_edges(REPO)` returns no refusal, `find_cycles` returns `[]`, and `store::ladybug::wal_probe` is in the edges of `store::ladybug::wal_recovery`.
- [ ] **Step 6: Compare with the old resolver once** and keep the output for the PR:

```bash
git show 646133ff:scripts/verify-store-split.py > "$TMPDIR/old_split.py"
```

Load it with `importlib`, patch `ModuleCycleTests.cycles` to record, for each tree, `bool(old.find_module_cycles(root))` and whether the new functions report any refusal or cycle, and run the class. Expected: no tree where the old one is true and the new one false.

- [ ] **Step 7: Run**

```bash
python3 -m unittest scripts.test_verify_store_split scripts.test_verify_store_move
python3 scripts/verify-store-split.py layout --root . --enforce-cycles
git diff --check
```

Expected: all pass; no `module_cycle` violation (the size-budget violations are pre-existing and do not decide the exit code). If the real tree is refused, stop and tell the owner.

- [ ] **Step 8: Commit** `fix(ci): allow one import form between store modules instead of resolving names`

### Task 2: Records and merge

**Files:** Modify the M3 plan §5 V1 items 4 and 6; the #972 description; issue #973.

- [ ] **Step 1:** M3 plan, item 4: after the `use super::*;` exception add "This exception serves test modules; the layout rule refuses the glob in a production module." Item 6: add "Only `use` through the root or `use self::child::` is accepted; other routes written in `store/ladybug` are refused. Methods, root wrappers and code outside that directory are not checked."
- [ ] **Step 2:** #972 description: the rule, what is not seen, line counts, the Step 6 output.
- [ ] **Step 3:** Commit, push, comment on #973 that its shapes are refused (close it after the merge), and ask for an independent review of that head.
- [ ] **Step 4: Merge only when, at one head:** required checks are green; an independent review of that head has been read, including review summaries; no thread is unresolved; the owner says to merge. A finding inside the rule's stated scope is fixed with a failing test first; one under "Not seen" goes to the owner.

## Test Plan

- Behaviour: one test per table row, owner rule and Review Focus line.
- Regression: every old source tree kept.
- Real tree: passes with a known edge present.
- CI: `scripts (ubuntu)` runs both suites and the gate, and `test (ubuntu)` blocks on it.

## Acceptance Criteria

1. `python3 -m unittest scripts.test_verify_store_split scripts.test_verify_store_move` exits 0.
2. `python3 scripts/verify-store-split.py layout --root . --enforce-cycles` exits 0.
3. The Task 1 Step 6 comparison lists no old-rejects, new-accepts tree.
4. `! grep -q '_use_leaves\|_without_test_parts\|find_module_cycles' scripts/verify-store-split.py` succeeds.
5. `git diff --stat cognilogical/main...HEAD -- src` is empty.

## Risks

- A later slice may need a refused form. The gate names file and line, and the import is rewritten through the root. Widening the rule is an owner decision with its own tests.
- Two children cannot both export the same name to the root without `as`; rename one.
- A moved body with a `#[cfg(test)]` block that uses a refused path would be refused, and the move gate forbids editing bodies. No root item M3 moves has one today; a later one is an owner decision.
- If M4 or M5 move methods away from their types, module imports stop describing the dependencies and this check needs revisiting.
