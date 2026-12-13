# PR #785 (`#746`): RDF Certification / SHACL Production Wiring

**Status:** implemented (design record)
**Date:** 2026-12-13
**Issue:** `#746` (`Refs #746`)
**PR:** `#785`
**Branch / base:** `issue-746-rdf-cert` off `origin/main` (`66ad15f6`)
**Worktree:** `<feature-worktree>`
**Target dir:** `<cargo-target-dir>`

## Purpose

Re-verify every open RDF certification / SHACL production-wiring finding in the
`#746` fix lane against current `origin/main` (`66ad15f6`, including `#782`'s
incremental `AuditGraph` + bounded work), fix only what is still real, and pin
each real fix with a discriminating test. No speculative widening.

## Non-goals

- No merge, no thread resolution, no fresh review panel request.
- No full workspace test suite.
- No change to `#782`'s incremental `AuditGraph` or bounded-work semantics.
- No marker-predicate change: the `#731` claim that `FIXED_METADATA_KEYS`
  omits marker predicates is not confirmed in current source.
- No `#656` F3/F5 code change: both are already satisfied.
- No `src/main.rs` change, so no CLI-reference doc-gate co-change.
- No stubs, `#[ignore]`, weakened assertions, or deferrals.

## Finding dispositions

### #707 P1-3 - custom W3C shape production gate (REAL, fixed)

`OntologyIndex::validate_strict_post_image` (`src/rdf/ontology.rs:1573`) is the
production write gate used by `src/rdf/action.rs:2546,3821,4045` and
`src/learning/hooks.rs:569`. Prior tests only exercised `shacl_validate()`
directly. A custom W3C shape must gate the strict post-image path itself.

Test: `validate_strict_post_image_gates_on_custom_w3c_shape`
(`src/rdf/ontology.rs:3260`) loads a `sh:targetClass ns:Rule` shape requiring
`ns:domain` and asserts `validate_strict_post_image` reports
`custom domain required`.

### #707 D-P2-1 - fabricated provenance placeholder (REAL, fixed)

`project_memory_payload_to_turtle` (`src/rdf/shacl.rs:486-509`) emitted the
fabricated literal `"structured-source"` whenever `source` was present but
unusable (null/blank/number/bool/array/empty object) or absent but
`has_source` misread. W3C `sh:minCount 1` on `ns:source` then passed for a
payload with no usable provenance.

Contract now:

- Unusable or missing `source` is omitted. W3C `minCount` fails closed, and
  the legacy `has_source` check rejects it too.
- A non-empty object `source` is real provenance and is preserved as its JSON
  serialization rather than replaced by a placeholder.
- An empty object is unusable and omitted.

Tests:

- `projection_does_not_fabricate_source_placeholder_for_unusable_source`:
  blank and missing sources emit neither the placeholder nor `ns:source`, and
  `validate_memory` rejects both.
- `projection_preserves_object_source_as_serialized_json`: a non-empty object
  source projects its actual `serde_json` serialization (asserted against the
  computed string, so key order is not assumed), never the placeholder, and
  validates without a `metadata.source` violation.
- Updated `rule_source_null_is_present_but_unusable`: null source emits no
  placeholder and is rejected.

### #731 - `stale_after` f64 silent drop (REAL, fixed)

The dedicated `stale_after` projection (`src/rdf/shacl.rs:462-476`) handled
string, i64, and u64 but silently dropped every `f64`. Now a finite `f64` is
projected as `xsd:decimal`, so the validator rejects it with the exact
provenance message instead of silently dropping it. Non-finite values emit no
triple; the shapes admit absence (`sh:minCount 0`), so omission is acceptance,
not rejection.

Tests:

- `projection_preserves_finite_stale_after_f64`: finite `1.5` projects as
  `"1.5"^^xsd:decimal`; `emit_f64` called directly with `NaN`, `INFINITY`, and
  `NEG_INFINITY` emits no triple (JSON turns non-finite into null, so the guard
  is only reachable by a direct call); a JSON null emits no triple.
- `finite_f64_stale_after_is_rejected_not_dropped`: the projected
  `xsd:decimal` produces the exact provenance rejection
  `stale_after must be an RFC3339 timestamp or a non-negative Unix epoch`. The
  rejecting oracle is that parser (`src/rdf/provenance.rs:444-453`), not
  `StaleAfterPropertyShape`: the shipped property shape
  (`src/schemas/shacl/memory-shapes.v1.ttl:196-204`) is not attached to a
  targeted node shape, so the engine never evaluates it.

The second half of `#731` (`FIXED_METADATA_KEYS` omits marker predicates at
`src/rdf/shacl.rs:135`) is not confirmed in current source: no marker predicate
has a dedicated projection, so adding one would be speculative. No change.

### #718 P1-1 residual - truncation guard (MOSTLY MOOT, test added)

`certified_closure_with_limit` (`src/rdf/ontology.rs:1918-1942`) fail-closes
through `closure_truncation_error`, which checks
`cert.truncated || cert.audit_work_budget_exhausted`; `#782` currently folds an
exhausted audit-work budget into `truncated`
(`src/rdf/reasoning.rs:3658-3660`), and the dual-flag check keeps the guard if
those signals are ever split. Added
`truncation_guard_fails_closed_on_each_explicit_flag`, which constructs
certificates directly (no inferred-cap path), drives each flag alone and both
together, and asserts the exact message
`OWL-RL materialization truncated: closure incomplete`; the all-clear
certificate returns `None`.

### #656 F3 - truncation signal (ALREADY FIXED / MOOT)

`MaterializationCertificate` exposes explicit `truncated` and
`audit_work_budget_exhausted` (`src/rdf/reasoning.rs:774-781`), populated across
the bounded phases (`src/rdf/reasoning.rs:3603-3725`). No `fuel_exhausted`
symbol remains. No change.

### #656 F5 - premise/conclusion binding (ALREADY SATISFIED)

`verify_step_schema` (`src/rdf/reasoning.rs:3082`) is an intentionally coarse
schema gate. The binding obligation is enforced by
`verify_persisted_certificate`: each step is re-derived with the deterministic
`audit_step` over base + inferred, requiring an exact rule and premise-set match
(`src/rdf/reasoning.rs:3334-3375`), and the disjointness set is re-derived. No
duplicate or contradicting change.

## Evidence

Focused tests, `cargo test --bin neurostrata-mcp <filter> -- --nocapture` under
the shared cargo/test locks with the memory guard and bounded build jobs:

| Filter                                                                 | Result             |
| ---------------------------------------------------------------------- | ------------------ |
| `projection_does_not_fabricate_source_placeholder_for_unusable_source` | 1 passed, 0 failed |
| `projection_preserves_object_source_as_serialized_json`                | 1 passed, 0 failed |
| `projection_preserves_finite_stale_after_f64`                          | 1 passed, 0 failed |
| `finite_f64_stale_after_is_rejected_not_dropped`                       | 1 passed, 0 failed |
| `stale_after_projection_matrix_is_explicit`                            | 1 passed, 0 failed |
| `validate_strict_post_image_gates_on_custom_w3c_shape`                 | 1 passed, 0 failed |
| `truncation_guard_fails_closed_on_each_explicit_flag`                  | 1 passed, 0 failed |
| `rule_source_null_is_present_but_unusable`                             | 1 passed, 0 failed |

Suites:

| Suite                 | Result                                    |
| --------------------- | ----------------------------------------- |
| `rdf::shacl::tests::` | 41 passed, 0 failed                       |
| `rdf::ontology::`     | 32 passed, 0 failed (14 are `plan_tests`) |

Formatting: `cargo fmt --all -- --check` clean.
