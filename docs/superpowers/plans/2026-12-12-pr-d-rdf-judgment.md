# PR D (`#746`) RDF/Judgment Hardening Implementation Plan

> **For agentic workers:** REQUIRED: use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix #647/#707/#711/#718/#732 (calibration trust boundary, sameAs dedup work charging, custom-SHACL e2e dedup, tokenizer record/score skew, truncated-closure fail-closed, taxonomy canonical-id commit guards) with TDD RED/GREEN.

**Architecture:** Six localized fail-closed fixes in existing modules; no new modules/APIs/schemas. Group by file to avoid conflicts: `laya_onnx.rs` (#647), `reasoning.rs` (#707 P1-2 + #718 P1-2), `ontology.rs`+`shacl.rs` (#707 P1-3 + #718 P1-1), `judgment/mod.rs` (#711), `taxonomy.rs` (#732).

**Tech Stack:** Rust, cargo test (`--bin neurostrata-mcp`), existing test harnesses in each module.

**Spec:** `docs/superpowers/specs/2026-12-12-pr-d-rdf-judgment.md`

## Constraints / gates (pin)

- Work ONLY in `<feature-worktree>` on `issue-746-pr-d`, base/HEAD `d3513cc5` (= official `origin/main`).
- One cargo at a time: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp <filter> -- --nocapture`
- No `--all-targets`, no `scripts/check-staged-quality.sh`.
- No `#[ignore]`, no stubs, no weakened assertions, no skipped tests, no deferrals.
- No `src/main.rs`; no `formal_kernel.rs` / Lean / parity-row changes.
- No `src/server.rs` / `src/daemon.rs` behavior changes (no doc-gate co-change).
- Commits `--no-verify` + `Refs #746`. Push `NEUROSTRATA_SKIP_GATE=1`. PR off `d3513cc5` targeting official `main`, no forks, owner merges. Checker-free PASS, CI green, zero unresolved threads, gate-receipt at head.
- If any finding proves too large for one PR: split into two child PR tasks (tracked, no deferral). Current assessment: all six fit one PR.

---

### Task 1: #647 calibration bounds + hash + no silent temp override

**Files:**
- Modify: `src/judgment/laya_onnx.rs` (constants near top, `load_calibration` ~97-159, `load()` ~240-375)
- Test: `src/judgment/laya_onnx.rs` `mod tests`

- [ ] **Step 1: Write failing tests (RED)**

Add tests in `src/judgment/laya_onnx.rs` tests module (use existing bundle-fixture helpers in that module; follow existing test style):

```rust
#[test]
fn load_calibration_rejects_out_of_range_weight() {
    // calibration with weight 1001.0 (>|MAX_CALIBRATION_ABS|) => rejected
}
#[test]
fn load_calibration_rejects_out_of_range_bias() {
    // bias -1001.0 => rejected
}
#[test]
fn load_calibration_rejects_out_of_range_temperature() {
    // temperature 101.0 => rejected; 0.0 already rejected
}
#[test]
fn load_rejects_calibration_without_manifest_hash() {
    // bundle has calibration.json but manifest lacks calibration_sha256 => Err
}
#[test]
fn load_rejects_calibration_hash_mismatch() {
    // manifest calibration_sha256 wrong => Err("Manifest SHA-256 mismatch for calibration.json")
}
#[test]
fn load_rejects_manifest_calibration_temperature_mismatch() {
    // manifest temperature=1.0, calibration temperature=2.0 => Err("Manifest/calibration temperature mismatch")
}
#[test]
fn load_accepts_consistent_manifest_and_calibration_temperature() {
    // both declare 1.5 => Ok, effective temperature 1.5
}
```

Concrete fixtures: build a minimal bundle dir (tempdir) with `manifest.json`, `model.onnx` (stub bytes ok for stub path) and `calibration.json`; compute real sha256 for positive cases.

- [ ] **Step 2: Run RED**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp laya_onnx::tests::load_calibration_rejects_out_of_range -- --nocapture`
Expected: FAIL (out-of-range currently accepted / hash not checked).

- [ ] **Step 3: Implement (GREEN)**

In `src/judgment/laya_onnx.rs`:
- Add constants: `pub const MAX_CALIBRATION_ABS: f32 = 1_000.0;` and `pub const MAX_CALIBRATION_TEMPERATURE: f32 = 100.0;`
- In `load_calibration`: after parsing each weight, reject if `!f.is_finite() || f.abs() > MAX_CALIBRATION_ABS`; reject bias if `!bias.is_finite() || bias.abs() > MAX_CALIBRATION_ABS`; reject temperature when `!f.is_finite() || f <= 0.0 || f > MAX_CALIBRATION_TEMPERATURE`. Return an extra signal for "temperature explicitly present" (e.g. `Option<LinearCalibration>` becomes `Option<(LinearCalibration, bool)>` or carry an `explicit_temperature: bool` field) so load() can detect manifest/calibration mismatch.
- In `load()`: parse manifest temperature as explicit `Option<f32>` (present => valid finite >0 and <= MAX_CALIBRATION_TEMPERATURE else `Err(anyhow!("Manifest temperature invalid"))`; absent => None). Before loading calibration, if `calibration.json` exists read its bytes and require manifest `calibration_sha256`; verify sha256 match (hex, case-insensitive) else error. Pass calibration bytes/path through loader as needed.
- Replace temperature override block (`357-361`) with consistency resolution: if calibration present and calibration explicitly set temperature and manifest explicitly set temperature and differ by `> f32::EPSILON` => `Err(anyhow!("Manifest/calibration temperature mismatch"))`; effective = calibration explicit temp else manifest explicit temp else default 1.0.
- Keep stub/real inference behavior unchanged.

- [ ] **Step 4: Run GREEN**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp laya_onnx -- --nocapture`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
cd <feature-worktree>
git add src/judgment/laya_onnx.rs
git commit --no-verify -m "fix(judgment): bound+hash laya calibration and reject temp override (Refs #746)"
```

---

### Task 2: #707 P1-2 charge sameAs dedup scans

**Files:**
- Modify: `src/rdf/reasoning.rs` (`same_as_post_pass` ~2607-2620 and ~2667-2678)
- Test: `src/rdf/reasoning.rs` tests

- [ ] **Step 1: Write failing test (RED)**

Add a focused test proving dedup-scan work is charged. Construct a graph where one subject maps to many duplicate object values (or many values causing linear dedup scans) such that with the old code the shared work counter stays under budget but with per-comparison charging it exceeds budget / is observably higher. Concrete approach: build values list with repeated duplicates forcing many `iter().any` comparisons; run `same_as_post_pass` with a tight `work` counter near `MAX_SAME_AS_WORK_OPS` and assert `InferredLimitExceeded`. Name:
`same_as_dedup_scan_charges_work_budget`.

- [ ] **Step 2: Run RED**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp reasoning::tests::same_as_dedup_scan_charges_work_budget -- --nocapture`
Expected: FAIL (currently uncharged).

- [ ] **Step 3: Implement (GREEN)**

In `same_as_post_pass`, replace uncharged dedup checks with charged loops:

```rust
let mut seen = false;
for v in &entry.1 {
    charge_same_as_work(work)?;
    if v == &y { seen = true; break; }
}
if !seen { entry.1.push(y); }
```

Apply to both object-dedup (~2615) and subject-dedup (~2673). Keep semantics identical.

- [ ] **Step 4: Run GREEN**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp reasoning::tests::same_as -- --nocapture`
Expected: PASS (including existing same_as tests).

- [ ] **Step 5: Commit**

```bash
cd <feature-worktree>
git add src/rdf/reasoning.rs
git commit --no-verify -m "fix(rdf): charge sameAs dedup scan work against global budget (Refs #746)"
```

---

### Task 3: #718 P1-2 exhaustion e2e (reasoning materialize path)

**Files:**
- Modify: `src/rdf/reasoning.rs` tests (`same_as_global_work_budget_fails_closed_across_fixpoint_rounds` ~5473-5507)

- [ ] **Step 1: Write/adjust failing e2e assertion (RED)**

Replace the body of `same_as_global_work_budget_fails_closed_across_fixpoint_rounds` with a materialize-path e2e:
- keep the same pathological base graph construction.
- call `ReasoningAdapter::new().materialize_owl2_rl_with_proofs(&base, "test/ns", 500_000, ReasoningProfile::OwlRl)`.
- assert `Err(ReasoningMaterializeError::InferredLimitExceeded { max, actual })` with `max == MAX_SAME_AS_WORK_OPS` and `actual > MAX_SAME_AS_WORK_OPS`.
- no partial certificate is returned (the `Err` proves it). Comment notes this is the e2e materialize→certify fail-closed exhaustion path.

- [ ] **Step 2: Run RED/GREEN check**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp reasoning::tests::same_as_global_work_budget_fails_closed_across_fixpoint_rounds -- --nocapture`
Expected: PASS after the change (this is an e2e strengthening over an already-failing-closed condition; confirm it passes green and exercises materialize path). If it fails because materialize behaves differently, adjust the fixture/bound to force exhaustion through materialize (keep fail-closed assertion).

- [ ] **Step 3: Commit**

```bash
cd <feature-worktree>
git add src/rdf/reasoning.rs
git commit --no-verify -m "test(rdf): make sameAs exhaustion e2e go through materialize/certify (Refs #746)"
```

(If Task 2 and 3 touch the same test area, squash into one commit to keep history clean; both are in `reasoning.rs`.)

---

### Task 4: #718 P1-1 truncated closure propagation (fail closed)

**Files:**
- Modify: `src/rdf/ontology.rs` (`certified_closure` ~1911-1918)
- Test: `src/rdf/ontology.rs` tests

- [ ] **Step 1: Write failing test (RED)**

Add test `plan_mutation_diff_fails_closed_on_truncated_closure` in `ontology.rs` tests:
- construct a plan input/base that forces truncation (use a small `max_inferred_triples` path by calling the lower-level helper if exposed, or construct via a base that yields a truncated cert through `certified_closure` by temporarily using a tiny budget). Since `certified_closure` hardcodes 50_000, instead test the helper directly by making it accept/trigger truncation: add a focused unit test around `certified_closure` behavior by building a graph that triggers post-pass truncation and asserting `certified_closure` returns `Err(OntologyPlanError::Reasoning(...truncated...))`.
- Name: `certified_closure_rejects_truncated_materialization`.

- [ ] **Step 2: Run RED**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp ontology::tests::certified_closure_rejects_truncated_materialization -- --nocapture`
Expected: FAIL (currently returns Ok).

- [ ] **Step 3: Implement (GREEN)**

In `certified_closure` (`ontology.rs:1911-1918`):

```rust
fn certified_closure(
    triples: &[oxrdf::Triple],
    namespace: &str,
) -> Result<MaterializationCertificate, OntologyPlanError> {
    let cert = ReasoningAdapter::new()
        .materialize_owl2_rl_with_proofs(triples, namespace, 50_000, ReasoningProfile::OwlRl)
        .map_err(|e| OntologyPlanError::Reasoning(e.to_string()))?;
    if cert.truncated {
        return Err(OntologyPlanError::Reasoning(
            "OWL-RL materialization truncated: closure incomplete".to_string(),
        ));
    }
    Ok(cert)
}
```

- [ ] **Step 4: Run GREEN**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp ontology::tests -- --nocapture`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
cd <feature-worktree>
git add src/rdf/ontology.rs
git commit --no-verify -m "fix(rdf): fail closed when certified closure is truncated (Refs #746)"
```

---

### Task 5: #707 P1-3 custom-shape e2e + AND-merge dedup pin

**Files:**
- Modify/Test: `src/rdf/ontology.rs` tests (and no code change expected in `shacl.rs`; `merge_w3c_violations` already AND-merges)
- Confirm: `src/rdf/shacl.rs:360-367` unchanged, existing test `merge_w3c_violations_keeps_distinct_reasons_same_field` green

- [ ] **Step 1: Write failing/strengthening e2e test (RED or pin)**

Add `shacl_validate_custom_shape_e2e_dedups_same_field_different_reason` in `ontology.rs` tests:
- Build `OntologyIndex` with a custom shape that produces a known violation for a payload missing a required property (reuse the existing custom-shape pattern from `shacl_validate_runs_w3c_for_custom_shapes`).
- Also load/arrange so the same field+same why would be seen twice if dedup were OR-based? Concretely: craft a case where hardcoded/W3C merge produces same field with different reasons and assert both retained; and assert a duplicated same field+same why is not doubled. Since the production path merges W3C results, the most direct e2e is: validate a payload that triggers custom W3C violation AND confirm result contains that violation once; then add a second custom shape yielding same field different message and confirm both present. Use `idx.shacl_validate(&payload)` (production path).
- Assert: distinct reasons same field both present; no exact duplicate (field+why) doubled.

- [ ] **Step 2: Run test**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp ontology::tests::shacl_validate_custom_shape_e2e_dedups_same_field_different_reason -- --nocapture`
Expected: PASS if existing AND-merge already holds through the path (this is a pin); if it exposes a gap, fix dedup in `ontology.rs` `shacl_validate` custom-W3C merge block (~1548-1567) to use AND (field AND why) — it already does; only change if test proves otherwise.

- [ ] **Step 3: Confirm shacl unit test**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp shacl::tests::merge_w3c_violations_keeps_distinct_reasons_same_field -- --nocapture`
Expected: PASS.

- [ ] **Step 4: Commit**

```bash
cd <feature-worktree>
git add src/rdf/ontology.rs
git commit --no-verify -m "test(rdf): pin custom-shape e2e AND-merge dedup through shacl_validate (Refs #746)"
```

---

### Task 6: #711 tokenizer record/score skew

**Files:**
- Modify: `src/judgment/mod.rs` (`pair_feature_tokenizer` ~366-377)
- Test: `src/judgment/mod.rs` tests

- [ ] **Step 1: Write failing test (RED)**

Add test `pair_feature_tokenizer_does_not_fallback_to_shadow`:
- build a `JudgmentEngine`/provider set with active provider that returns `None` tokenizer and shadow provider that returns `Some(tokenizer)` (use existing test doubles in `mod.rs` tests; add a small fake provider implementing `pair_feature_tokenizer()` if needed).
- assert `engine.pair_feature_tokenizer().is_none()` (no shadow fallback).
- Add companion `pair_feature_tokenizer_uses_active_when_present` asserting active tokenizer is returned.

- [ ] **Step 2: Run RED**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp judgment::tests::pair_feature_tokenizer_does_not_fallback_to_shadow -- --nocapture`
Expected: FAIL (current code returns shadow tokenizer).

- [ ] **Step 3: Implement (GREEN)**

Change `pair_feature_tokenizer()` to:

```rust
/// Tokenizer the active provider uses for pair features. Recording calls this
/// so features match scoring. Returns None when active is absent or has no
/// tokenizer (no shadow fallback; avoids record/score skew).
pub fn pair_feature_tokenizer(&self) -> Option<Arc<tokenizers::Tokenizer>> {
    self.provider_set
        .active
        .as_ref()
        .and_then(|p| p.pair_feature_tokenizer())
}
```

- [ ] **Step 4: Run GREEN**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp judgment -- --nocapture`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
cd <feature-worktree>
git add src/judgment/mod.rs
git commit --no-verify -m "fix(judgment): remove shadow tokenizer fallback to prevent record/score skew (Refs #746)"
```

---

### Task 7: #732 canonical-id strictness in taxonomy commit arm

**Files:**
- Modify: `src/rdf/taxonomy.rs` commit arm (~4720-4765)
- Test: `src/rdf/taxonomy.rs` tests

- [ ] **Step 1: Write failing test (RED)**

Add test `migrate_legacy_taxonomy_ids_rejects_foreign_or_wrong_type_canonical_target`:
- set up store rows where a legacy concept/thesis row would migrate to a canonical id that already exists but is foreign/restricted OR has wrong memory_type (e.g. a `fact`) OR mismatched taxonomy type.
- run migration commit path; assert conflict is reported and no mutation retires/overwrites wrongly.
Name can be split into two tests if clearer: `_rejects_foreign_canonical_target` and `_rejects_wrong_type_canonical_target`.

- [ ] **Step 2: Run RED**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp taxonomy::tests::migrate_legacy_taxonomy_ids_rejects -- --nocapture`
Expected: FAIL (current code accepts active canonical without type/foreign guard).

- [ ] **Step 3: Implement (GREEN)**

In commit arm, inside `Ok(Some((_existing_vector, existing_payload)))` before `let existing_active = ...` / before branching:

```rust
if is_foreign_or_restricted_row(&existing_payload)
    || (existing_payload.memory_type != "thesis"
        && existing_payload.memory_type != "concept")
    || existing_payload.memory_type != payload.memory_type
{
    report.conflicts += 1;
    report.details.push(format!(
        "conflict {id}: canonical target {canonical_id} has incompatible type/ownership; refusing migration"
    ));
    continue;
}
```

This applies to both active and inactive existing-canonical branches (defense in depth).

- [ ] **Step 4: Run GREEN**

Run: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp taxonomy::tests -- --nocapture`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
cd <feature-worktree>
git add src/rdf/taxonomy.rs
git commit --no-verify -m "fix(taxonomy): guard canonical migration commit arm by type/ownership (Refs #746)"
```

---

### Task 8: Full focused verification + PR hygiene

**Files:**
- No code changes (verification only)

- [ ] **Step 1: Run focused suites (one cargo at a time)**

```bash
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp laya_onnx -- --nocapture
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp judgment -- --nocapture
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp reasoning::tests -- --nocapture
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp ontology::tests -- --nocapture
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp shacl::tests -- --nocapture
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp taxonomy::tests -- --nocapture
```

Expected: all PASS.

- [ ] **Step 2: Confirm no banned patterns**

Check diff for `#[ignore]`, `TODO`, `FIXME`, stubs, weakened assertions.

- [ ] **Step 3: Push + PR**

```bash
cd <feature-worktree>
git push -u origin issue-746-pr-d  # with NEUROSTRATA_SKIP_GATE=1 per spec instruction
```

Create PR off `d3513cc5` targeting official `main` (no forks). Body includes `Refs #746` and finding-to-fix mapping. Checker-free PASS, CI green, zero unresolved threads, gate-receipt at head. Owner merges.

## Finding-to-change map

| Finding | File(s) | Test(s) |
|---|---|---|
| #647 P1-2 | `src/judgment/laya_onnx.rs` | `load_calibration_rejects_out_of_range_*`, `load_rejects_calibration_without_manifest_hash`, `load_rejects_calibration_hash_mismatch`, `load_rejects_manifest_calibration_temperature_mismatch`, `load_accepts_consistent_manifest_and_calibration_temperature` |
| #707 P1-2 | `src/rdf/reasoning.rs` | `same_as_dedup_scan_charges_work_budget` |
| #707 P1-3 | `src/rdf/ontology.rs` (+ `shacl.rs` pin) | `shacl_validate_custom_shape_e2e_dedups_same_field_different_reason`, existing `merge_w3c_violations_keeps_distinct_reasons_same_field` |
| #711 J1 | `src/judgment/mod.rs` | `pair_feature_tokenizer_does_not_fallback_to_shadow`, `pair_feature_tokenizer_uses_active_when_present` |
| #718 P1-1 | `src/rdf/ontology.rs` | `certified_closure_rejects_truncated_materialization` |
| #718 P1-2 | `src/rdf/reasoning.rs` | strengthened `same_as_global_work_budget_fails_closed_across_fixpoint_rounds` (materialize e2e) |
| #732 A1 | `src/rdf/taxonomy.rs` | `migrate_legacy_taxonomy_ids_rejects_foreign_canonical_target`, `migrate_legacy_taxonomy_ids_rejects_wrong_type_canonical_target` |
