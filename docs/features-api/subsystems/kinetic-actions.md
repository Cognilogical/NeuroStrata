# Kinetic Action Types & Bitemporal Revert Log

## 5-Stage Fail-Closed Gate

Every `neurostrata_action` mutation passes through a deterministic 5-stage fail-closed gate before any state change is committed:

1. **Trusted principal ReBAC** — resolve the caller principal; unauthenticated principals are rejected outright.
2. **Typed Parameters** — validate parameters against the `ActionTypeDefinition` with finite bounds; unbounded parameters fail.
3. **Offline SPARQL ASK** — evaluate a `SparqlAsk` bound via `spareval::PreparedQuery::substitute_variable` (read-only; `SERVICE` forbidden).
4. **Digital Twin Preconditions** — enforce `TwinVarPrecondition` bounds over current twin state.
5. **Post-Image SHACL** — validate the staged post-image across all rows plus the `action_receipt` row, in a single atomic LadybugDB write turn with active-head CAS revalidation.

Only `validate` never writes; `apply` commits all effects (`SupersedeMemory`, `UpsertMemory`, `SetTwinState`, `LinkEdge`, `TransitionTask`) plus a bitemporal `action_receipt` in one transaction. `TransitionTask` only targets `open`, `in_progress`, or `blocked` and never bypasses Lock 2 (`neurostrata_task_complete`). It acquires the same per-task claim lock as the task handlers, so an action-driven transition cannot race a concurrent claim, update, or completion on that task. A status change runs the same holder check as `neurostrata_task_update` against the call's `session_id` (`ActionSecurityContext::session_id`), and so does its revert, with or without `force`: while another session holds a live claim on the task, a change beyond a note is refused. A revert restores the task's before-image except who holds it: the claim and its `assignee`, `session_id`, `branch` and `worktree` fields stay as they are now. It never gives a claim back or takes one away, except that moving an in-progress task back to open releases the claim, as any transition does. Taking out the history entries the action itself added counts as a note; taking out notes added since needs the holder. A scenario commit does not touch tasks: a commit that would write, create or retire a task row is refused for every session, the holder's included, since a staged row could otherwise move a claim, its clocks or the task's status past the checks the task tools run. A task action can be tried in a scenario (`apply_action` runs the holder check when it stages) and is applied for real with `neurostrata_action`; notes go through `neurostrata_task_update`. One rule (`claim::needs_holder`) decides for the action and the revert: any change other than notes added to the history, `updated_at` or the claim's heartbeat time needs the holder, and the old `session_id`, `assignee`, `branch` and `worktree` fields are compared as stored. Known limit: a revert restores the before-image's `updated_at`, the clock a claim held only through the old fields (no claim object) is judged by, so undoing an older action can make such a claim read as stale; keeping the current value would break the version check that lets actions be undone newest-first.

## Atomic Apply & Revert Receipts

- **Atomic apply** — every effect plus the `action_receipt` commits in one database turn. `action_receipt` rows are structural and unconditionally private (`eligibility: "private"`), excluded from SynapticMesh import/export.
- **Bitemporal revert** — restores complete before-images in reverse order (a `TransitionTask` before-image except who holds the task: the claim and its `assignee`, `session_id`, `branch` and `worktree` stay as they are now) (resolving multi-step `SetTwinState` chains against staged revert state via `resolve_namespace_target_row_with_staged`, `TransitionTask` chains against the before-image staged by the newer delta while the persisted row anchors the `ExpectedHead::ActiveRow` CAS, and verifying full `UpsertMemory` post-images via `fingerprint_live_row` and `ExpectedHead::RowFingerprint`, while normalizing legacy post-images with `canonicalize_topology` and `materialize_facets_bitemporal` using the newly appended/retracted commit timestamp), supersedes the active apply-receipt version with `reverted_at` + `reverted_by_receipt_id`, and writes a separate revert receipt in the same transaction. A double revert is always refused (`AlreadyReverted`). A stale active head (`ConflictWithNewerVersion`) is refused unless `force: true` is invoked by an authenticated `admin` or `owner` on all affected targets.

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

Source of truth: `src/rdf/action.rs`.
