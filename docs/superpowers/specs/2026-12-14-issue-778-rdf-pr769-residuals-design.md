# Issue #778 RDF/Judgment Lane: PR #769 Residual Remediation

**Status:** implementation-ready
**Task:** `neurostrata-hss4`
**Branch / base:** `fix/issue-778-rdf-hss4` off `311a095714c0df1b9eb6f563e665de683be25c9a` (origin/main)
**Evidence:** issue #778, batch-5 part 3 of 3 (the PR #769 table), re-verified first-hand on current main on 2026-12-14.

## Summary

PR #769 shipped six fixes across the RDF reasoning, ontology and Laya ONNX
loader surfaces. The post-merge panel re-verified its findings against main;
this lane closes the still-surviving P2 rows (F-P2-1..F-P2-10, F-P2-12) with
the smallest honest change per row: real code where a defect is reproducible,
tests where the fix exists but is unpinned, and corrected claims where the code
is deliberately narrower than its prose.

The sibling residual branch `c6625507` (`ns-746-pr-d-residuals-onnx-anchor`)
owns the ONNX _model-hash_ anchor and structural graph validation work. This
lane does not touch those surfaces; it owns the calibration hash/parse binding
and the RDF/judgment test residuals.

## Finding disposition (verified against 311a0957)

| Finding                                                                                                                 | State on main                                                                                                                                | Remediation in this lane                                                                                                                                                                                                                                                         |
| ----------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| F-P2-1 preflight bound scoped to base-declared groups while the claim reads general                                     | Present: `preflight_functional_cross_product` reads only literal base axioms and base triples                                                | Extend the preflight over the base `rdfs:subPropertyOf` / `owl:equivalentProperty` closure (a derived route it can see statically) and narrow the doc comment to exactly what is counted; sameAs-merging and further derived typing stay outside the bound and are named as such |
| F-P2-2 calibration hash/parse double read; deletion between reads silently downgrades                                   | Present: hash reads one buffer, `load_calibration` re-reads the path                                                                         | Parse the already-verified buffer; the parser never re-opens the path. A `Some(bytes)` verified buffer wins over disk, and `None` means no calibration even if a file appears later                                                                                              |
| F-P2-3 truncation fail-closed branch unreachable by its own test; no `plan_mutation_diff` truncation test               | Partially fixed by #785: `certified_closure_with_limit_rejects_truncated_closure_with_exact_message` now drives a flag-truncated certificate | Add the consumer-level test through `plan_mutation_diff` via a bounded closure-limit seam                                                                                                                                                                                        |
| F-P2-4 `test_bundle` auto-injects `calibration_sha256`, masking producer omissions                                      | Present                                                                                                                                      | Remove the implicit injection; every calibration-positive fixture declares its hash explicitly (and a missing-hash rejection stays tested)                                                                                                                                       |
| F-P2-5 three-way inconsistent pair count (~12.5M vs n²)                                                                 | Present in two test comments                                                                                                                 | `reasonable` 0.5.0's prp-fp join emits every ordered pair including reflexive ones, so n² is exact; correct both comments to 25,000,000 for n=5,000 and keep the boundary conservative-but-exact                                                                                 |
| F-P2-6 dedup-charging test does not isolate dedup charging; `actual` assertion dropped                                  | Present                                                                                                                                      | Fixture with one unique value and duplicate rows only (no pair-generation charge), plus the `actual > max` assertion                                                                                                                                                             |
| F-P2-7 inverse-functional preflight branch and at-cap/overflow boundaries untested                                      | Present                                                                                                                                      | Inverse-functional preflight test, exactly-at-cap acceptance test, and a saturating-arithmetic test through an extracted pure helper                                                                                                                                             |
| F-P2-8 taxonomy guard clause 3 never isolated; inactive-canonical branch untested                                       | Present                                                                                                                                      | Two tests: canonical `concept` (valid type) against a `thesis` payload isolates clause 3; an inactive canonical row drives the inactive refusal message                                                                                                                          |
| F-P2-9 SHACL "dedup" fixture never produces a duplicate                                                                 | Present                                                                                                                                      | A third property constraint with an identical path and message makes the fixture emit an exact duplicate; the test asserts exactly one survives                                                                                                                                  |
| F-P2-10 unacknowledged breaking loader surfaces (`load_calibration` Option→Result; manifest temperature coercion→error) | Present                                                                                                                                      | Acknowledgment addendum on the shipped PR-D spec (behaviour is intended fail-closed; the finding is the silence)                                                                                                                                                                 |
| F-P2-12 "strengthened" work-budget test lost its first-pass invariant                                                   | Present                                                                                                                                      | Restore the first-pass `Ok` plus `0 < work <= MAX` assertion next to the e2e fail-closed assertion                                                                                                                                                                               |

## Non-goals

- No source edits to #760/#762 or any unrelated lane.
- No ONNX model-hash anchor or structural-validation changes (owned by `c6625507`).
- No full-workspace test run; focused tests and `cargo check` only.
- No behaviour weakening: every change is fail-closed or test-strengthening.
