# Issue #778 RDF/Judgment PR #769 Residuals Implementation Plan

> **For agentic workers:** execute task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the surviving PR #769 P2 findings (F-P2-1..F-P2-10, F-P2-12) on current main without weakening any fail-closed behaviour.
**Architecture:** Small, surgical changes in `src/judgment/laya_onnx.rs`, `src/rdf/reasoning.rs`, `src/rdf/ontology.rs`, `src/rdf/taxonomy.rs`, and one addendum to the shipped PR-D spec. Each task starts with a discriminating failing test.
**Tech Stack:** Rust, cargo, oxrdf/ontobug/reasonable 0.5.0-a2, Laya ONNX loader.
**Status:** complete pending fresh panel (all tasks below landed; targeted tests under the serialized cargo lock)
**Base SHA:** `2ae335b8c5616536d6a3e5036838ece0d7af97dd` (origin/main merge-base)
**Scope note:** Source/docs/tests only in this lane. Panel P2 fixes land as bounded fail-closed preflight (reverse reachability from functional targets with a hard closure cap).

**Spec:** `docs/superpowers/specs/2026-12-14-issue-778-rdf-pr769-residuals-design.md`

## Global Constraints

- Work only in the issue lane worktree on `fix/issue-778-rdf-hss4`.
- Serialize cargo/rustc with `flock /var/tmp/ns-test.lock`; focused tests and `cargo check` only. Never full-workspace `cargo test`.
- No stubs, deferrals, ignored tests, weakened assertions, timing-race oracles or `sleep` polling.
- No merges, no forks, no unrelated lanes; the residual branch `c6625507` is read-only.

## Review Focus

- A calibration file swapped or deleted between the hash read and the parse must never be parsed unverified or silently downgrade the bundle.
- A functional / inverse-functional group grown by reasoning (sub-property route) at the preflight boundary must be counted or explicitly scoped out.
- The truncation fail-closed branch must stay reachable from the real consumer, not only from a synthetic certificate.
- Taxonomy guard clauses must each fail alone when regressed.
- SHACL dedup must be provable by an exact duplicate, not by a fixture that cannot produce one.

---

### Task 1: Loader check/use binding and fixture honesty (F-P2-2, F-P2-4)

**Files:**

- Modify: `src/judgment/laya_onnx.rs`
- Test: same file (`mod tests`)

**Interfaces:**

- Produces: `fn load_calibration_from_bytes(bytes: Option<&[u8]>) -> Result<Option<CalibrationLoad>>` (private), used by `load()`.

- [x] **Step 1: Write the failing tests.** In `mod tests`, add:
  - `load_calibration_from_bytes_parses_the_verified_buffer_not_disk`: write `calibration.json` on disk containing weights `[9.0;6]`; call `load_calibration_from_bytes(Some(&serde_json::to_vec(&json!({"weights":[1.0;6],"bias":0.0})).unwrap()))`; assert the parsed weights are `1.0`, not `9.0`.
  - `load_calibration_from_bytes_absence_is_not_repaired_from_disk`: with a valid `calibration.json` on disk, `load_calibration_from_bytes(None)` returns `Ok(None)`.
  - Remove the auto-injection block from `test_bundle`; give the four calibration-positive call sites an explicit `calibration_sha256` via a small `manifest_with_calibration(manifest, &cal)` helper; keep `load_rejects_missing_calibration_sha256` as the omission pin.
- [x] **Step 2: Run to verify RED.** `flock /var/tmp/ns-test.lock cargo test --bin neurostrata-mcp judgment::laya_onnx::tests::load_calibration_from_bytes`
      Expected: compile error (function absent), then wrong-buffer / disk-repair assertion failures.
- [x] **Step 3: Implement.** Parse from verified bytes only: `parse_calibration(bytes: &[u8]) -> Result<CalibrationLoad>` (serde_json::from_slice) and production `load_calibration_from_bytes(bytes: Option<&[u8]>) -> Result<Option<CalibrationLoad>>` (returns `None` only for pre-hash absence; never re-opens disk). In `load()`, parse the already-verified buffer via `load_calibration_from_bytes(calibration_bytes.as_deref())`; do not add a disk-reading wrapper.
- [x] **Step 4: Run to verify GREEN.** Same command plus `...::tests::calibrated` and `...::tests::load_rejects_missing_calibration_sha256`.
- [x] **Step 5: Commit** (`fix(judgment): bind calibration hash to parsed bytes (#778)`).

### Task 2: Acknowledge breaking loader surfaces (F-P2-10)

**Files:**

- Modify: `docs/superpowers/specs/2026-12-12-pr-d-rdf-judgment.md`

- [x] **Step 1:** Append an addendum: `load_calibration_from_bytes` now returns `Result<Option<...>>` and every malformation is a hard error; manifest `temperature` is validated (non-numeric / non-finite / out-of-range is an error, no 1.0 coercion). State that this is intended fail-closed posture and the blast radius (bundles that previously served uncalibrated / at temperature 1.0 now refuse to load).
- [x] **Step 2:** Verify the addendum is present: `grep -n "issue #778" docs/superpowers/specs/2026-12-12-pr-d-rdf-judgment.md`.
- [x] **Step 3: Commit.**

### Task 3: Truncation consumer test (F-P2-3)

**Files:**

- Modify: `src/rdf/ontology.rs`
- Test: same file

**Interfaces:**

- Produces: `fn plan_mutation_diff_with_closure_limit(&self, request, input, max_inferred_triples: usize)`; the public `plan_mutation_diff` delegates with `50_000`.

- [x] **Step 1: RED test** `plan_mutation_diff_rejects_truncated_closure`: symmetric property, 120 edges, limit `32`; assert `Err(OntologyPlanError::Reasoning("OWL-RL materialization truncated: closure incomplete"))`.
- [x] **Step 2:** Run it: `flock /var/tmp/ns-test.lock cargo test --bin neurostrata-mcp rdf::ontology::tests::plan_mutation_diff_rejects_truncated_closure` → compile error (seam absent).
- [x] **Step 3:** Add the seam; `plan_mutation_diff` delegates with `50_000` (behaviour unchanged).
- [x] **Step 4:** Re-run → PASS. Confirm the #785 test still passes.
- [x] **Step 5: Commit.**

### Task 4: Preflight scope, count arithmetic and boundary tests (F-P2-1, F-P2-5, F-P2-7)

**Files:**

- Modify: `src/rdf/reasoning.rs`, `src/rdf/ontology.rs` (comments only for F-P2-5)

- [x] **Step 1: RED tests** in `src/rdf/reasoning.rs`:
  - `preflight_counts_subproperty_values_under_the_functional_property`: `q` functional, `p rdfs:subPropertyOf q`, `x p a`, `x p b`, cap `2` → `Err(InferredLimitExceeded)`.
  - `preflight_counts_inverse_functional_groups`: inverse-functional `p`, `x p y`, `z p y`, cap `2` → `Err`.
  - `preflight_accepts_exactly_at_the_cap`: one group of `n` with `cap == n*n` → `Ok`; `cap == n*n - 1` → `Err`.
  - `functional_pair_count_saturates`: `functional_pair_count(usize::MAX) == usize::MAX`.
  - `preflight_counts_multi_hop_and_cyclic_subproperty_chains`: multi-hop + equivalentProperty cycle stays bounded and counts all entailed values.
  - `preflight_rejects_large_closure_index_without_huge_fixture`: many targets sharing one chain exceed the closure-entry cap (tied to `MAX_BASE_TRIPLES`) and fail closed without a huge fixture.
- [x] **Step 2:** Run → RED (sub-property case returns Ok; helper absent).
- [x] **Step 3: Implement:** build reverse subPropertyOf/equivalentProperty adjacency from base triples, then perform reverse reachability only from functional/inverse-functional target predicates (no all-pairs closure). Index predicate→target entailments for direct predicate lookup during the base scan. Enforce a hard closure-entry cap tied to the existing pre-allocation contract (`MAX_BASE_TRIPLES`) and fail closed (`ClosureLimitExceeded`) on truncation. Extract `fn functional_pair_count(n: usize) -> usize` with `saturating_mul`. Preserve subPropertyOf/equivalentProperty/cycle semantics.
- [x] **Step 4:** Correct the `~12.5M` comments in `src/rdf/reasoning.rs` and `src/rdf/ontology.rs` to `25,000,000 (5,000^2; the bundled reasoner emits every ordered pair including reflexive ones)`.
- [x] **Step 5:** Run the four tests + the three existing preflight tests → PASS.
- [x] **Step 6: Commit.**

### Task 5: Work-budget test isolation (F-P2-6, F-P2-12)

**Files:**

- Modify: `src/rdf/reasoning.rs` (tests only)

- [x] **Step 1: RED test edits:**
  - `same_as_dedup_scan_charges_work_budget`: equal-row-count control (four rows, distinct subjects, so no dedup comparison and no pair generation) against four duplicate rows (no pair generation); the measured work delta is exactly the dedup charges and must equal `rows - 1`; then pin the exact total: seeding `MAX_SAME_AS_WORK_OPS - duplicate_work` passes with `work == MAX`, one more fails with `actual == MAX + 1`.
  - `same_as_global_work_budget_fails_closed_across_fixpoint_rounds`: before the e2e call, run `same_as_post_pass` once on the same graph with `work = 0` and assert `Ok` with `0 < work <= MAX_SAME_AS_WORK_OPS` (the deleted first-pass invariant); keep the e2e fail-closed assertion; comment why the fixture stays under the 50k base cap.
- [x] **Step 2:** Run both → RED on current main for the dedup attribution (the pair charge alone trips the budget; removing dedup charging keeps it green) and for the missing first-pass invariant (assertion absent).
- [x] **Step 3:** Prove the dedup test discriminates by temporarily disabling the dedup `charge_same_as_work` calls, observing failure, then restoring.
- [x] **Step 4:** Re-run → PASS.
- [x] **Step 5: Commit.**

### Task 6: Taxonomy guard clauses (F-P2-8)

**Files:**

- Modify: `src/rdf/taxonomy.rs` (tests only)

- [x] **Step 1: RED tests:**
  - `migrate_legacy_taxonomy_ids_rejects_type_mismatch_canonical_target`: canonical row `memory_type = "concept"` (valid type) with a concept-shaped metadata; legacy payload `thesis`; assert conflict with the incompatible-type message and legacy untouched. (Removing clause 3 alone would migrate.)
  - `migrate_legacy_taxonomy_ids_reports_inactive_canonical_target`: canonical `thesis` row with `valid_to: 1` (inactive); assert the `exists but is inactive; refusing to retire active legacy row` detail and no migration.
- [x] **Step 2:** Run → clause-3 test currently cannot discriminate? Verify: with clause 3 absent the row would migrate; run against a temporary removal to confirm RED, then restore.
- [x] **Step 3:** Re-run with the guard intact → PASS.
- [x] **Step 4: Commit.**

### Task 7: SHACL duplicate fixture (F-P2-9)

**Files:**

- Modify: `src/rdf/ontology.rs` (tests only)

- [x] **Step 1:** Add a third `sh:property` with the same path and the same message as the first, so the raw validation emits an exact duplicate. Change the no-duplicate loop into an exact assertion: `domain_reasons.iter().filter(|r| *r == "custom domain required").count() == 1`.
- [x] **Step 2:** Run → RED only if dedup is removed; verify by temporarily removing the dedup check in `shacl_validate`, observing count 2, restoring.
- [x] **Step 3:** Re-run → PASS.
- [x] **Step 4: Commit.**

### Task 8: Verification and pre-publication

- [x] `cargo fmt --all -- --check` (or `cargo fmt` then diff-check).
- [x] `flock /var/tmp/ns-test.lock cargo test --bin neurostrata-mcp rdf::reasoning`, `rdf::ontology`, `rdf::taxonomy`, `judgment::laya_onnx` (focused modules).
- [x] `flock /var/tmp/ns-test.lock cargo check`.
- [x] Strict task gate for this worktree; independent pre-publication checker; require PASS.
- [x] Open one grouped DRAFT PR to `Cognilogical/NeuroStrata` main with `Refs #778`, the disposition table, tests and checker result; never `Closes #672`.
