# PR #785 (`#746`) RDF Certification / SHACL Production Wiring Plan

**Goal:** Re-verify the open RDF certification / SHACL production-wiring
findings for `#746` against `origin/main` (`66ad15f6`, includes `#782`), fix
only the real ones, and pin each with a discriminating test.

**Architecture:** Four localized changes in two existing modules
(`src/rdf/shacl.rs`, `src/rdf/ontology.rs`); no new modules, APIs, or schemas.
`#656` F3/F5 need no code change.

**Tech Stack:** Rust, `cargo test --bin neurostrata-mcp <filter>`,
`cargo fmt --all -- --check`.

**Spec:** `docs/superpowers/specs/2026-12-13-pr-785-rdf-certification.md`

## Constraints

- Work only in `<feature-worktree>` on `issue-746-rdf-cert`, base
  `origin/main` (`66ad15f6`).
- One cargo at a time under the shared cargo/test locks:
  `CARGO_TARGET_DIR=<cargo-target-dir> CARGO_BUILD_JOBS=2` with the memory
  guard.
- No full workspace suite, no `--all-targets`.
- No `#[ignore]`, stubs, weakened assertions, or deferrals.
- No merge, no thread resolution, no fresh review panel request.
- Preserve `#782`'s incremental `AuditGraph` and bounded-work semantics.
- Commits carry `Refs #746`; the gate receipt is bound to the PR head.

## Task 1: #707 D-P2-1 - real provenance projection

**Files:** `src/rdf/shacl.rs` (`project_memory_payload_to_turtle`)

- [x] Step 1: RED - assert blank/missing source emits neither
      `structured-source` nor `ns:source`, and `validate_memory` rejects both.
- [x] Step 2: Implement - omit unusable/missing source (W3C `minCount` fails
      closed); preserve a non-empty object source as its `serde_json`
      serialization; omit an empty object.
- [x] Step 3: GREEN - `projection_does_not_fabricate_source_placeholder_for_unusable_source`
      and updated `rule_source_null_is_present_but_unusable`.
- [x] Step 4: Pin object preservation -
      `projection_preserves_object_source_as_serialized_json` asserts the actual
      serialized JSON (not a constant placeholder) and acceptance.

## Task 2: #731 - `stale_after` f64

**Files:** `src/rdf/shacl.rs` (`stale_after` projection, `emit_f64`)

- [x] Step 1: RED - finite `1.5` must project as `xsd:decimal`; non-finite must
      not project.
- [x] Step 2: Implement - project finite `f64` via `emit_f64`; non-finite is
      omitted by `emit_f64`'s `is_finite` guard (absence is admitted by
      `sh:minCount 0`, so this is omission, not rejection).
- [x] Step 3: GREEN - `projection_preserves_finite_stale_after_f64` exercises
      the guard by calling `emit_f64` directly with `NaN`, `INFINITY`, and
      `NEG_INFINITY` (JSON nulls non-finite values, so a JSON fixture cannot reach
      the guard), plus a null omission assertion.
- [x] Step 4: Pin the validation outcome -
      `finite_f64_stale_after_is_rejected_not_dropped` asserts the exact
      provenance message
      `stale_after must be an RFC3339 timestamp or a non-negative Unix epoch`.
      The rejecting oracle is the provenance parser
      (`src/rdf/provenance.rs:463-481`); `StaleAfterPropertyShape` is not attached
      to a targeted node shape, so no W3C-shape claim is made.
- [x] Step 5: Marker-predicate half of `#731` is not confirmed in source; no
      speculative change.

## Task 3: #707 P1-3 - production-wiring SHACL gate

**Files:** `src/rdf/ontology.rs` (tests)

- [x] Step 1: RED - production gate is `validate_strict_post_image`
      (`src/rdf/action.rs:2546,3821,4045`, `src/learning/hooks.rs:569`), but only
      `shacl_validate()` had custom-shape tests.
- [x] Step 2: GREEN - `validate_strict_post_image_gates_on_custom_w3c_shape`
      loads a `sh:targetClass ns:Rule` shape requiring `ns:domain` and asserts the
      strict post-image reports `custom domain required`.

## Task 4: #718 P1-1 residual - truncation guard

**Files:** `src/rdf/ontology.rs` (tests)

- [x] Step 1: Verify - `certified_closure_with_limit` fail-closes on
      `cert.truncated || cert.audit_work_budget_exhausted`
      (`src/rdf/ontology.rs:1925-1939`); `#782` sets `truncated` on audit-budget
      exhaustion (`src/rdf/reasoning.rs:3658-3660`).
- [x] Step 2: GREEN - `closure_truncation_error` checks both explicit flags;
      `truncation_guard_fails_closed_on_each_explicit_flag` constructs
      certificates directly (no inferred-cap path), drives `truncated` alone,
      `audit_work_budget_exhausted` alone, and both together, asserting the exact
      message `OWL-RL materialization truncated: closure incomplete`, and asserts
      the all-clear certificate returns `None`.

## Task 5: #656 F3/F5 - verify already satisfied

**Files:** none

- [x] Step 1: F3 - `MaterializationCertificate` exposes `truncated` and
      `audit_work_budget_exhausted` (`src/rdf/reasoning.rs:774-779`), populated
      across bounded phases (`3603-3725`); no `fuel_exhausted` symbol remains.
- [x] Step 2: F5 - `verify_step_schema` is a coarse schema gate by design;
      `verify_persisted_certificate` re-derives every step with `audit_step` and
      requires exact rule + premise-set match (`3334-3375`), plus disjointness
      re-derivation.
- [x] Step 3: No duplicate or contradicting change.

## Verification

- [x] `cargo fmt --all -- --check`
- [x] Focused: the 8 filters in the spec evidence table, each 1 passed.
- [x] `rdf::shacl::tests::` - 41 passed, 0 failed.
- [x] `rdf::ontology::plan_tests::` - 14 passed, 0 failed.
- [x] Docs diff check (`git diff --check`).
