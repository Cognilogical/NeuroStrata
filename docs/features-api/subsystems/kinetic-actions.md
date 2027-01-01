# Kinetic Action Types & Bitemporal Revert Log

## 5-Stage Fail-Closed Gate

Every `neurostrata_action` mutation passes through a deterministic 5-stage fail-closed gate before any state change is committed:

1. **Trusted principal ReBAC** — resolve the caller principal; unauthenticated principals are rejected outright.
2. **Typed Parameters** — validate parameters against the `ActionTypeDefinition` with finite bounds; unbounded parameters fail. A memory-id parameter never resolves to a replaced row: one whose `superseded_by` is set (any value but null or a blank string, as the store reads it). A task parameter that names one fails as `target_not_found`, so a `TransitionTask` never writes a replaced task.
3. **Offline SPARQL ASK** — evaluate a `SparqlAsk` bound via `spareval::PreparedQuery::substitute_variable` (read-only; `SERVICE` forbidden).
4. **Digital Twin Preconditions** — enforce `TwinVarPrecondition` bounds over current twin state.
5. **Post-Image SHACL** — validate the staged post-image across all rows plus the `action_receipt` row, in a single atomic LadybugDB write turn with active-head CAS revalidation.

`validate` and `log` never write; `apply` commits all effects (`SupersedeMemory`, `UpsertMemory`, `SetTwinState`, `LinkEdge`, `TransitionTask`) plus a bitemporal `action_receipt` in one transaction. Every batch write is stripped of vault provenance keys (`vault_source`, `exact_edge_targets`) and the trusted vault-importer marker before staging, so caller-controlled `metadata_template` values cannot mint trusted provenance or bypass exact-target/AC4 checks; only the trusted vault importer boundary retains that provenance (task neurostrata-m9pc). `TransitionTask` only targets `open`, `in_progress`, or `blocked` and never bypasses Lock 2 (`neurostrata_task_complete`). It acquires the same per-task claim lock as the task handlers, so an action-driven transition cannot race a concurrent claim, update, or completion on that task. A status change runs the same holder check as `neurostrata_task_update` against the call's `session_id` (`ActionSecurityContext::session_id`): while another session holds a live claim on the task, it is refused. A note on the same status stays open to every session, as in `neurostrata_task_update`. The task's history entry is `by` the caller's principal (its session token, or `unknown` without a session, when the effective principal is `unknown` or the call's own session id; a blank `principal` argument is ignored, and a blank effective principal is refused before staging), names the action in `via` (`action:<slug>`), and carries the call's `session_token` when the call has a session, never the raw session id. An undo's task entry is written the same way, with the reverting call's principal and token, which may differ from the call that applied it. A task undo is a new step (#827): revert stages the inverse transition through the forward task engine (`stage_task_transition_at`) on the current task row, so later notes stay and no old claim/heartbeat is restored. Status-changing undo needs the holder session as `neurostrata_task_update` does; note undo is open to every session. Undo is refused if the task status changed since the action (or history no longer matches the action step), and the whole undo writes nothing on any refusal. A scenario does not touch tasks: staging a `TransitionTask`, a task or receipt row, or the retirement of one, is refused for every session, the holder's included, and leaves the overlay as it was. `commit` checks the whole overlay again before any write, so a row that became a task after staging is refused too.

## Atomic Apply & Revert Receipts

- **Atomic apply** — every effect plus the `action_receipt` commits in one database turn. `action_receipt` rows are structural and unconditionally private (`eligibility: "private"`), excluded from SynapticMesh import/export.
- **Bitemporal revert** — restores complete before-images in reverse order for non-task rows (resolving multi-step `SetTwinState` chains against staged revert state via `resolve_namespace_target_row_with_staged`, and verifying full `UpsertMemory` post-images via `fingerprint_live_row` and `ExpectedHead::RowFingerprint`, while normalizing legacy post-images with `canonicalize_topology` and `materialize_facets_bitemporal` using the newly appended/retracted commit timestamp). For task steps it stages a new inverse transition on the current task row (no before-image restore, no claim/heartbeat restore), with the same holder/Lock 2 checks as `neurostrata_task_update`; it refuses when task status/history changed since the action, or when the task was replaced since then (`ConflictWithNewerVersion`, also with `force: true`), and writes nothing on any refusal. It supersedes the active apply-receipt version with `reverted_at` + `reverted_by_receipt_id` and writes a separate revert receipt in the same transaction. A double revert is always refused (`AlreadyReverted`). A stale active head (`ConflictWithNewerVersion`) is refused unless `force: true` is invoked by an authenticated `admin` or `owner` on all affected targets.

`neurostrata_action` (MCP), `POST /action` (Daemon), and `neurostrata-mcp action <define|validate|apply|revert|log>` (CLI) share a single deterministic application service.

## Connector Target Binding

`ActionReceiptPayload` stamps `target_pointer_id` / `target_pool_id` inside the nested `metadata.action_receipt` when the action declares both the reserved `pointer_id` and `pool_id` parameters. Connector write-back binds only through that immutable payload (receipt-id equal, both identifiers equal); receipts written before the stamp remain bound through the same nested parameter pair. Editable top-level row metadata and unbound active receipts never authorize a write-back.

## Capability E Production Learning & Reflection Hooks

v1.19.0 wires deterministic trajectory mining and outcome-verified reflection into committed lifecycle points (`src/learning/hooks.rs`). Hooks never complete a task and never apply or revert an action, so they cannot recurse into the lifecycle that invoked them.

- **Post-action bounded trajectory evidence** — after a successful, un-reverted `apply` linked to a `done` task (and on task completion), the hook collects bounded `(trigger_context, tool_or_action_sequence, verification_gate)` evidence for the miner. Rejected/dry runs, reverted receipts, and tasks without a clean receipt chain plus an extracted memory contribute nothing.
- **Explicit exhaustive fallback** — trigger normalization accepts only governed values (`session-start`, `before-edit`, `after-mutation`, bounded `every-n-*`). Unknown or malformed contexts are rejected, never silently rewritten to `session-start`; an unavailable judge or a non-finite confidence fails closed (no candidate). Mined candidates are never auto-applied.
- **Failure reflection semantics** — a successful revert or a real failed-attempt exemplar decrements reliability on governing/motivating targets and stamps `stale_after`; the exemplar row id is evidence, never a reflection target. Revert hooks fire only after a successful commit, never on rejected or dry-validation paths.
- **ReBAC / privacy / SHACL** — every write goes through `LadybugStore::commit_action_batch` (single-writer turn, expected-head CAS, privacy-aware staged writes). Inert action-type candidates pass `ActionTypeDefinition::validate_definition` and `OntologyIndex::validate_strict_post_image` before any write; `learner_writable` adds a foreign-owner ACL check because ReBAC admin bypass cannot express it. Failures are collected in a report, never reported as reflection success.

No online training, no autonomous self-modification, and no unimplemented triggers: mined procedure and action-type candidates stay inert until defined and applied through the existing gated mechanisms.

## Row ID Generation Changes

`stage_action`, `revert_action`, and `define_action` no longer wrap IDs with `crate::domain::generated_id`. Twin rows now use the plain `twin-{id}-v{version}-{hash}` form; action-type rows use `action-type-{slug}-{uuid}`. Legacy pre-facet `delta.after_payload` metadata is normalized via `materialize_facets_bitemporal` before comparing `expected_after_fp`.

Implementation note: `ActionApplyOutcome::Applied` stores its receipt in a `Box<ActionReceiptPayload>` to keep the outcome enum compact; the `receipt()` accessor still returns `Option<&ActionReceiptPayload>`, and the validation/revert guards are explicit boolean conditionals with unchanged behavior.

## Concurrency Test Note

`concurrent_define_action_same_slug_rejects_duplicate_atomically` scopes the test-only write-queue wait budget (`TURN_WAIT`) to 5s so slow CI runners do not trip the 250ms production fail-fast default while the two defines contend on the write turn. Production queue-wait default/cap remain unchanged in `src/store/ladybug/limits.rs`.

## Fail-Closed Authorization & Twin Mutation Propagation

Action evaluation propagates `store.list` errors on `action_type` definition lookups as `ActionError::Storage` and fails closed with `action_type_inactive` when a targetless action has no active definition row in the store (preventing a stale cached definition from bypassing role checks). `stage_twin_mutation` returns `Result<_, TwinError>` and propagates `set_state` validation errors (such as non-finite numeric values) instead of returning a bumped-version payload with unapplied changes. `TwinSchema::from_metadata` fails closed on present-but-malformed `attributes`, `link_constraints`, or `reducers` fields, and `get_twin_state_with_reducers` propagates `store.list` and `store.list_edges` errors instead of computing reducers over empty edges.

Source of truth: `src/rdf/action.rs`.

## Verification Note — Rust Edition 2024

The workspace moved from Rust edition 2021 to edition 2024. `src/rdf/action.rs`
is reformatted and has nested `if`s merged into `let` chains and other lint fixes;
the 5-stage fail-closed gate, the receipt layout on `ActionApplyOutcome::Applied`,
the bitemporal revert log and the connector target binding above are unchanged.
