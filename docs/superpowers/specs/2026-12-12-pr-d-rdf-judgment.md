# PR D (`#746`): RDF/Judgment Hardening (#647/#707/#711/#718/#732)

**Status:** design (implementation-ready)  
**Date:** 2026-12-12  
**Task:** `neurostrata-rgns` (umbrella `neurostrata-x0mo`)  
**Branch / base:** `issue-746-pr-d` off `d3513cc5` (= official `origin/main`)  
**Worktree:** `<feature-worktree>`

## Purpose

Close the five PR-D findings from the `#746` triage (comment `7650708074`) with
fail-closed, test-pinned fixes: bounded+hashed calibration, charged/bounded
sameAs dedup work, custom-SHACL e2e dedup pinning, no tokenizer record/score
skew, truncated-closure propagation, and canonical taxonomy-id guards in the
commit arm.

## Non-goals

- No `src/main.rs` changes; no `formal_kernel.rs` / Lean / parity-row changes.
- No `src/server.rs` / `src/daemon.rs` behavior changes (no doc-gate co-change).
- No new features, refactors, or dependency changes beyond what the fixes need.
- No deferrals/stubs/`#[ignore]`/weakened assertions/skipped tests.

## Requirements (per finding)

### #647 P1-2 — Laya calibration trust boundary (`src/judgment/laya_onnx.rs`)

- **Bound magnitude:** reject any calibration weight/bias/temperature that is
  non-finite or out of bound. Add explicit constants:
  `MAX_CALIBRATION_ABS: f32 = 1_000.0` (each weight and bias, absolute value)
  and `MAX_CALIBRATION_TEMPERATURE: f32 = 100.0` upper bound (existing `> 0.0`
  finite check remains). Enforce in `parse_calibration` (via `load_calibration_from_bytes`).
- **Hash covers calibration data:** when `calibration.json` exists, read raw
  bytes and verify SHA-256 against manifest key `calibration_sha256` (hex,
  case-insensitive, same comparison as model hash). Missing `calibration_sha256`
  in a manifest for a bundle that contains `calibration.json` => load error
  (`"Manifest missing calibration_sha256 for calibration.json"`). Wrong hash =>
  `"Manifest SHA-256 mismatch for calibration.json"`. No calibration hash check
  when no calibration file exists.
- **No silent manifest override:** parse manifest temperature as explicit
  `Option<f32>`: key present => must parse to finite `> 0.0` and
  `<= MAX_CALIBRATION_TEMPERATURE` or load error; absent => `None`. Detect
  whether calibration explicitly declared `temperature`. If both sides
  explicitly declare temperature and they differ (`(a-b).abs() > f32::EPSILON`)
  => load error (`"Manifest/calibration temperature mismatch"`). Effective
  temperature precedence (no silent override): calibration-explicit >
  manifest-explicit > default `1.0`. `LayaOnnxProvider.temperature` uses this
  resolved value; remove the post-load calibration override block.

### #707 P1-2 — sameAs dedup scan work (`src/rdf/reasoning.rs`)

- `same_as_post_pass` dedup membership scans (`entry.1.iter().any(|v| v == &y)`
  around line 2615 and subject scan around 2673) are linear per insert and
  uncharged. Fix: charge one work unit per dedup comparison by calling
  `charge_same_as_work(work)?` for each element compared during the
  duplicate-existence check (bounded by group size, but now counted). Existing
  `max_group_values`/`max_pairs_per_property` bounds remain. In-budget outputs
  unchanged.

### #707 P1-3 — custom-shape e2e + AND-merge dedup (`src/rdf/shacl.rs`, `src/rdf/ontology.rs`)

- `merge_w3c_violations` keeps AND-merge dedup (field AND why) at
  `shacl.rs:360-367`; existing unit test
  `merge_w3c_violations_keeps_distinct_reasons_same_field` stays green.
- Add end-to-end test in `ontology.rs` wiring production validation through
  custom shapes with dedup reasons: load custom SHACL shape via
  `OntologyIndex::load_shacl_shapes`, call `OntologyIndex::shacl_validate`
  (production path) on a payload that triggers the custom-shape violation, and
  assert dedup/AND-merge contract is preserved through the real path
  (`ontology.rs:1538-1567`) — duplicate same-field+same-why collapsed, distinct
  same-field+different-why retained. Test name:
  `shacl_validate_custom_shape_e2e_dedups_same_field_different_reason`.

### #711 J1 — tokenizer record/score skew (`src/judgment/mod.rs`)

- `pair_feature_tokenizer()` (~366-377) falls back to shadow provider tokenizer
  when active has none. Fix: return only the active provider's tokenizer
  (`self.provider_set.active.as_ref().and_then(|p| p.pair_feature_tokenizer())`),
  no shadow fallback. Recording uses the same tokenizer choice as scoring
  (active) atomically; when there is no active tokenizer, return `None`.
  Update doc comment: "Tokenizer the active provider uses for pair features.
  Recording calls this so features match scoring. Returns None when active is
  absent or has no tokenizer (no shadow fallback; avoids record/score skew)."

### #718 P1-1 — truncated closure propagation (`src/rdf/ontology.rs`)

- `MaterializationCertificate.truncated` is set by reasoning but callers ignore
  it. Fix (fail closed): in `certified_closure` (~1911-1918), after
  materialization return error when `cert.truncated` is true:
  `Err(OntologyPlanError::Reasoning("OWL-RL materialization truncated: closure incomplete".to_string()))`.
  Both `plan_mutation_diff` call sites (`:2152-2153`) are protected by this
  single helper. No new error variant.

### #718 P1-2 — exhaustion e2e (`src/rdf/reasoning.rs`)

- Strengthen `same_as_global_work_budget_fails_closed_across_fixpoint_rounds`
  (currently calls `same_as_post_pass` directly, discards outputs) to an e2e
  materialize path: invoke `ReasoningAdapter::new().materialize_owl2_rl_with_proofs(&base, "test/ns", 500_000, ReasoningProfile::OwlRl)`
  on the same pathological graph and assert it fails closed with
  `ReasoningMaterializeError::InferredLimitExceeded` (no partial certificate
  returned). This exercises materialize→certify→fail-closed exhaustion.
  Keep `same_as_global_work_budget_allows_in_budget_graph` green.

### #732 A1 — canonical-id strictness in commit arm (`src/rdf/taxonomy.rs`)

- Planning side already filters real owners (`existing_real_row_ids`, ~4104-4111:
  thesis/concept + active + not foreign/restricted). Commit arm (~4721+) omits
  memory_type and foreign/restricted guard on existing canonical payload.
- Fix: in `Ok(Some((_existing_vector, existing_payload)))` (~4721), before
  branching on `existing_active`, reject (conflict, continue) when
  `is_foreign_or_restricted_row(&existing_payload)` OR when
  `existing_payload.memory_type != "thesis" && existing_payload.memory_type != "concept"`
  OR when `existing_payload.memory_type != payload.memory_type` (migrating row
  type mismatch). Emit deterministic detail:
  `"conflict {id}: canonical target {canonical_id} has incompatible type/ownership; refusing migration"`.
  This covers both active and inactive existing-canonical branches (defense in
  depth) with the same guard.

## Current evidence (HEAD `d3513cc5`)

- `src/judgment/laya_onnx.rs:97-159` loads calibration (finite/schema checks,
  no magnitude bounds, no hash); `:301-306` hashes `model.onnx` only; `:318`
  loads calibration without hash; `:357-361` calibration temperature overrides
  manifest.
- `src/rdf/reasoning.rs:2552-2563` global sameAs work cap/charge; `:2607,2668`
  charge per triple visited but dedup scans at `:2615,2673` are uncharged
  linear `iter().any`; `:773` `truncated` field; `:5473-5507` budget test calls
  post-pass directly and discards outputs.
- `src/rdf/shacl.rs:360-367` AND-merge dedup; `:1681-1699` distinct-reason unit
  test. `src/rdf/ontology.rs:1497-1567` production `shacl_validate` with custom
  W3C merge at `:1548-1567`; `:3146-3178` custom-shape unit test (no e2e dedup
  pin).
- `src/judgment/mod.rs:366-377` active→shadow tokenizer fallback.
- `src/rdf/ontology.rs:1911-1918` returns cert; `:2152-2153` ignore `truncated`.
- `src/rdf/taxonomy.rs:4104-4111` strict real-owner filter; `:4721-4760` commit
  arm uses existing canonical without type/foreign-restricted guard.

## Interfaces / data flow

- No public API/wire schema changes. `OntologyPlanError` unchanged.
- `LayaOnnxProvider::load` fails closed on new validation errors. Manifest key
  `calibration_sha256` is required when `calibration.json` exists.
- Reasoning post-pass output unchanged for in-budget inputs; over-budget work is
  charged more accurately (may fail closed earlier on adversarial dup scans —
  intended). `materialize_owl2_rl_with_proofs` behavior unchanged except callers
  now see truncation via ontology fail-closed.
- `pair_feature_tokenizer()` return value narrows (no shadow fallback).

## Errors / edge cases

- Calibration: NaN/Inf/out-of-range weight/bias/temp, wrong-typed explicit temp,
  manifest/calibration temp mismatch, missing/incorrect `calibration_sha256`,
  calibration present but hash undeclared => error (fail closed).
- sameAs dedup: charged comparisons can hit `MAX_SAME_AS_WORK_OPS` =>
  `InferredLimitExceeded` (existing fail-closed path).
- Truncation: `certified_closure` maps truncated cert to `OntologyPlanError::Reasoning`.
- Taxonomy commit: foreign/restricted/wrong-type/mismatched-type canonical
  target => conflict detail + continue (no mutation).

## Security / privacy

- Closes trust-boundary gaps (calibration integrity/magnitude) and DoS/work
  amplification (uncharged dedup scan). No new data exfiltration; no PII.

## Acceptance criteria

- Each finding has RED test(s) that fail on old behavior and GREEN after fix.
- Focused builds green (one cargo at a time, no `--all-targets`, no
  `scripts/check-staged-quality.sh`):
  `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=/var/tmp/ns-746d-target cargo test --bin neurostrata-mcp <filter> -- --nocapture`
- No `#[ignore]`, stubs, weakened assertions, skipped tests, deferrals.
- No `src/main.rs`, no formal_kernel/Lean changes.
- PRD: commits `--no-verify` + `Refs #746`; push `NEUROSTRATA_SKIP_GATE=1`;
  PR off `d3513cc5` targeting official `main`, no forks, owner merges;
  checker-free PASS, CI green, zero unresolved threads, gate-receipt at head.

## Addendum (issue #778): acknowledged breaking loader surfaces

Two loader surfaces changed shape rather than only tightening validation. This
is the deliberate acknowledgment the post-merge review asked for; both changes
are intended fail-closed posture, not accidents.

- `load_calibration_from_bytes` (over `parse_calibration`) now returns `Result<Option<CalibrationLoad>>`: every
  malformation (bad JSON, wrong-typed field, zero/negative temperature, wrong
  weight width, schema mismatch) is a hard error, never a silently
  uncalibrated bundle. A calibration file that was absent at the verified read
  is not re-read from disk afterwards; the bytes parsed are exactly the bytes
  whose hash was checked.
- Manifest `temperature` is validated: a non-numeric, non-finite or
  out-of-range value is an error instead of being coerced to `1.0`.

Blast radius: bundles that previously loaded uncalibrated (or at temperature
`1.0`) because of a malformed or mismatched calibration now refuse to load.
Operators must fix the bundle or remove the calibration file together with the
manifest `calibration_sha256`. No wire schema changed; the failure is an
`anyhow::Error` load error. A manifest that declares `calibration_sha256`
while `calibration.json` is absent also fails closed rather than silently
loading uncalibrated.

## Addendum (issue #778, 2026-12-19): acknowledged load strictness and fetchable-set decision

Two further loader scope changes are deliberate and no longer silent
(`neurostrata-aezm`, PR #823):

- `load()` is the single strict gate for malformed declarations: invalid
  identity/version, temperature, model or calibration hashes, and embedder
  identity are refused rather than degraded. Only an ORT session that cannot
  be opened degrades to `Unavailable`/`Degraded`, because explicit linear
  calibration may still score.
- `validate_fetched_bundle` calls `load()` and requires a load-usable result
  (`Ready`, or `Degraded` with calibration; non-stub models also need an
  inference session). The fetchable set therefore equals the loadable set: a
  bundle that passes the old lightweight identity/`embedder_id` check but
  cannot actually load is refused before the swap. The owner decided on
  2026-12-19 to keep this stricter load-equivalent fetch contract rather than
  revert to the lightweight check. Tests
  `fetch_validation_matches_loadable_set_for_embedder_identity` and
  `fetch_validation_rejects_fake_nonstub_model_before_swap` pin that contract,
  and `docs/features-api/cli-reference.md` documents it.
