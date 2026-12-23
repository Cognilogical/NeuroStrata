# Ladybug Module Split M0 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [x]`) syntax for tracking.

**Goal:** Establish the frozen baseline and red-first mechanical verifier for the #858 module split before moving production code.

**Architecture:** Add a dependency-free Python verifier for Rust top-level item inventory and equivalence checks, with shell/Python fixture tests. Generate the baseline receipt from the clean main tree, then keep the verifier and report-only layout checks as the gate for later slices.

**Tech Stack:** Python 3 standard library, POSIX shell, Node/Python test tooling, Markdown spec and JSON baseline artifacts.

**Spec:** `docs/superpowers/specs/2026-12-20-ladybug-module-split-design.md`

## Global Constraints

- Mechanical moves only for this milestone; no production Rust files move here.
- No `include!`-based splitting and no dual `ladybug.rs`/`ladybug/mod.rs` layout.
- No weakened guards, no skipped tests, no `#[allow]`, no raw-Cargo fallback.
- Baselines are generated from the clean base and frozen; thresholds and expected names never change to make a slice pass.
- Every structural assertion must be mutation-proven with negative controls.
- Do not claim compile-time or context-burden gains without pre-registered measurement.

## Review Focus

- A Rust scanner that misses a brace or string literal can silently assign an item to the wrong chunk; fixtures must cover raw strings, comments, attributes, and nested braces.
- Relocation must be allowed while body changes, drops, duplicates, and unmapped renames must fail for the intended reason.
- Source-guarded files and comments must not be silently omitted by the manifest.
- A layout check that scans only the root file would let the root evade its budget; checks must scan root plus children.
- Baseline data must distinguish static discovery counts from authoritative test-run manifests.

---

### Task 1: Mechanical verifier core (TDD)

**Files:**

- Create: `scripts/verify-store-split.py`
- Create: `scripts/test_verify_store_split.py`
- Create: `scripts/test-verify-store-split.sh`

**Interfaces:**

- `python3 scripts/verify-store-split.py inventory --root <repo> --out <manifest.json>` scans `src/store/ladybug.rs` and `src/store/ladybug/**/*.rs` and writes a JSON manifest with schema and item entries.
- `python3 scripts/verify-store-split.py verify --base <manifest.json> --root <repo> [--move-map <map.json>]` exits 0 when every base item is present once with the same normalized token hash (or an approved map entry), and exits nonzero with human-readable reasons otherwise.
- Manifest entry fields: `kind`, `key`, `file`, `line`, `hash`, `tokens` count.
- Item keys are unique: free items use `<kind>:<name>`, macro calls use `<kind>:<name>`, impl blocks use `impl:<header>` plus their method names so multiple impls of the same type are distinct.

- [x] **Step 1: Write failing fixture tests in `scripts/test_verify_store_split.py`**

Include tests that:

1. `inventory` captures top-level `fn`, `struct`, `enum`, `const`, `static`, `mod`, `macro_rules!`, macro calls, and `impl` blocks, including attributes and doc comments.
2. The scanner ignores braces inside line/block comments, normal strings, raw strings, char literals, and nested functions/modules while finding item boundaries.
3. `verify` passes a pure relocation of an item between files.
4. `verify` fails when an item is dropped.
5. `verify` fails when an item body changes by one token.
6. `verify` fails when an item is renamed without a map entry.
7. `verify` fails when an item is duplicated.
8. `verify` fails on malformed manifests, missing roots, and duplicate item keys.
9. A move-map fixture allows one declared rename and fails if the map points at a missing or duplicate item.

- [x] **Step 2: Run the tests and verify RED**

Run: `python3 scripts/test_verify_store_split.py`
Expected: fails because `scripts/verify-store-split.py` does not exist yet.

- [x] **Step 3: Implement minimal `scripts/verify-store-split.py`**

Implement a comment/string-aware scanner that emits the manifest fields and a deterministic normalized token hash. Implement `inventory` and `verify`; keep errors explicit and exit nonzero on any mismatch.

- [x] **Step 4: Run the tests and verify GREEN**

Run: `python3 scripts/test_verify_store_split.py` and `bash scripts/test-verify-store-split.sh`
Expected: all fixture tests pass; no warnings.

- [x] **Step 5: Commit**

Commit the verifier and its tests on `refactor/issue-858-ladybug-split`.

### Task 2: Baseline receipt artifact

**Files:**

- Create: `docs/superpowers/plans/2026-12-20-ladybug-module-split-baseline.json`
- Generate after Task 1 using `inventory` plus static baseline commands.

- [x] **Step 1: Write a failing validation test in `scripts/test_verify_store_split.py` that asserts the baseline artifact has required keys and matches the inventory of the current main tree.**
- [x] **Step 2: Run the test and verify RED because the baseline artifact is missing.**
- [x] **Step 3: Generate the baseline artifact from the clean baseline tree, then run the test GREEN.**
- [x] **Step 4: Commit the artifact.**

### Task 3: Report-only layout and negative-control guards

**Files:**

- Modify: `scripts/verify-store-split.py` (add `layout` command; report-only until target files exist)
- Modify: `scripts/test_verify_store_split.py` and `scripts/test-verify-store-split.sh`

- [x] **Step 1: Add failing fixtures for oversize file, missing root, orphan file, symlink, `include!`, and empty tree.**
- [x] **Step 2: Run tests RED.**
- [x] **Step 3: Implement the report-only checks and deterministic JSON output.**
- [x] **Step 4: Run tests GREEN and commit.**

### Task 4: Retarget source-coupled guards before moves (TDD)

**Files:**

- Modify: `tests/raw_distance_contract.rs`
- Modify: `tests/recall_exact_identifier.rs`
- Modify: `tests/vocabulary/v8_decision_test.rs`
- Modify: `src/store/ladybug.rs` (`for_testing_uses_small_max_db_size`, `wal_recovery_arms_census_and_corrupted_rename`, and test helper functions)
- Modify: `docs/capabilities.json`
- Modify: `scripts/check-capability-ledger.mjs`
- Modify: `scripts/test-capability-ledger.mjs`

**Interfaces:**

- Rust source guards read `src/store/ladybug.rs` plus `src/store/ladybug/**/*.rs` through a module-tree reader; production-only guards exclude test modules declared under `#[cfg(test)]`.
- Capability ledger anchors may name a module directory; symbol lookup searches `.rs` files beneath it and must still fail when missing.

- [x] **Step 1: Write failing helper/negative-control fixtures** in the Rust guard tests for moved-module scans and mutations: stale vocabulary comment, second `Database::new` in another file, missing `.max_db_size(max_db_size)`, altered raw-distance contract, and missing trait override. Add failing JS tests for directory anchors in `scripts/test-capability-ledger.mjs`.
- [x] **Step 2: Run focused tests and verify RED.**
- [x] **Step 3: Implement module-tree readers and capability directory lookup; retarget all five source-coupled guards and `docs/capabilities.json`.**
- [x] **Step 4: Run focused Rust and Node tests GREEN, then record mutation proofs by temporarily mutating a copy/file and reverting it.**
- [x] **Step 5: Commit.**

### Task 5: Baseline test inventories and frozen evaluation contract

**Files:**

- Update: `docs/superpowers/plans/2026-12-20-ladybug-module-split-baseline.json`
- Create: `docs/superpowers/plans/2026-12-20-ladybug-eval-contract.json`
- Update: `docs/superpowers/specs/2026-12-20-ladybug-module-split-design.md` only if a verified command/path changes.

- [x] **Step 1: Capture authoritative `cargo test --locked --bin neurostrata-mcp -- --list` output hashes in the approved execution workflow using the authorized local direct Cargo test command and store their hashes, not inferred counts.**
- [x] **Step 2: Record per-shard/test timing where available and write `docs/superpowers/plans/2026-12-20-ladybug-eval-contract.json` with frozen thresholds and anti-gaming checks.**
- [x] **Step 3: Validate JSON schemas and run the baseline fixture tests.**
- [x] **Step 4: Commit.**

### Task 6: Milestone review panel and checkpoint

- [x] **Step 1: Run `git diff --check`, all new script tests, focused Rust tests, and repository-required checks that apply to changed files.**
- [x] **Step 2: Run a small independent review and verification panel over the M0 diff (Mistral plus OpenCode free models or fresh independent reviewers); record findings and resolve blockers.**
- [x] **Step 3: Record review and test evidence on #873/#874/#875; update milestone M0 when accepted.**

### Task 7: Verifier extraction equivalence, scanner accuracy, and M0 delta gate (TDD)

**Files:**

- Modify: `scripts/verify-store-split.py`
- Modify: `scripts/test_verify_store_split.py`
- Create: `docs/superpowers/plans/2026-12-20-ladybug-m0-guard-delta.json`
- Modify: `docs/superpowers/plans/2026-12-20-ladybug-eval-contract.json` and baseline if required for the delta contract.

- [x] **Step 1: Add failing fixtures for inline-module extraction (`#[cfg(test)] mod name { ... }` vs `#[cfg(test)] mod name;` + child file), const-generic body mutation (`fn f<const N: usize>() -> Foo<{N}> { ... }`), and M0 guard-delta approval.** Also cover module-attribute/cfg removal and real-body mutation cases.
- [x] **Step 2: Run Python tests and verify RED.**
- [x] **Step 3: Implement explicit module metadata equivalence, const-generic-aware body boundaries, and an explicit exact-hash M0 guard-delta approval mode; register the M0 guard instance delta and state the first-production-slice baseline policy (fresh manifest from merged M0 head).**
- [x] **Step 4: Run fixture tests GREEN, verify clean-base + approved M0 delta passes at M0 HEAD and an unrelated change fails; commit only allowed files.**

### Task 8: Source-guard comment/test isolation and capability symlink hardening (TDD)

**Files:**

- Modify: `tests/raw_distance_contract.rs`
- Modify: `tests/recall_exact_identifier.rs`
- Modify: `tests/vocabulary/v8_decision_test.rs`
- Modify: `src/store/ladybug.rs` (test helpers only)
- Modify: `scripts/check-capability-ledger.mjs`
- Modify: `scripts/test-capability-ledger.mjs`
- Modify: `docs/superpowers/plans/2026-12-20-ladybug-m0-guard-delta.json`
- Modify: `scripts/test_verify_store_split.py` (regenerate pinned M0 delta count/hash if scanned inline tests change)

- [x] **Step 1: Add failing negative controls proving comments or test modules cannot satisfy positive source contracts, symlinked module paths fail closed, and capability anchors never resolve `.rs.rs`; include moved-module positive fixtures.**
- [x] **Step 2: Run focused Node/Rust tests and verify RED.**
- [x] **Step 3: Use token/comment-aware production-only scanning for source guards, fail closed on symlinks and metadata errors (missing optional child dir allowed only when absent), and restrict capability sibling fallback to extensionless module-directory anchors with lstat symlink rejection.**
- [x] **Step 4: Regenerate the exact M0 guard delta and pinned test expectations for any added/changed inline test items; run focused tests GREEN and record mutation proofs; commit only allowed files.**

### Task 9: M0 re-verification panel and checkpoint

- [x] **Step 1: Run `git diff --check`, all M0 script tests, focused Rust source-guard tests, Node ledger tests, and applicable repository checks.**
- [x] **Step 2: Reorder unpushed M0 commits so the committed spec/plan comes before implementation commits and record owner-authorized direct Cargo evidence context.**
- [x] **Step 3: Run a small independent re-verification panel over the M0 diff, resolve any open blockers, and record evidence on #873/#874/#875.**
- [x] **Step 4: Update milestone M0 and prepare consolidated PRs per logical sub-issue group.**

### Task 10: M0 re-verification panel hardening (TDD)

**Files:**

- Modify: `scripts/verify-store-split.py`, `scripts/test_verify_store_split.py`
- Modify: `tests/raw_distance_contract.rs`, `tests/recall_exact_identifier.rs`, `src/store/ladybug.rs` (test helpers only)
- Modify: `scripts/check-capability-ledger.mjs`, `scripts/test-capability-ledger.mjs`
- Modify: `docs/superpowers/plans/2026-12-20-ladybug-m0-guard-delta.json`; baseline/eval contract if manifest representation changes.

- [x] **Step 1: Add failing fixtures for altered `use` imports, unsupported/foreign items (`extern` block fn mutation), `#[cfg(test)]` item macro invocations as production evidence, comment-only capability symbols (file and directory), and production string literals supplying inline guard needles.**
- [x] **Step 2: Run Python, Node, and focused Rust tests; verify RED.**
- [x] **Step 3: Make verifier hash or fail closed on imports and unknown/foreign items; skip full cfg(test)-annotated macro items; make capability Rust symbol lookup comment/string-aware; scope inline positive guard checks to tokenized non-literal production code.**
- [x] **Step 4: Regenerate clean-base manifest/M0 delta and pinned expectations; run all focused tests GREEN, record mutation proofs, commit only allowed files, then rerun the small verification panel.**
