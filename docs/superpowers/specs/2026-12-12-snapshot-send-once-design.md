# Send-once delivery for `get_snapshot` frequent memories (#743 part 2)

## 1. Problem

Issue #743 records that several NeuroStrata replies resend lines the agent
already holds. In seven real sessions (338 tool calls), `get_snapshot` replies
were 37,475 tokens and 13% repeated. The snapshot's top five rows — the
frequently used memories, ordered by `access_count` — are rebuilt from scratch
on every call.

Current anchors on `main`:

- `src/server.rs:7629` sorts all memories by `access_count` (ties by id).
- `src/server.rs:8047` drops community summaries, then truncates to five rows.
- `src/server.rs:8314` joins the sections into the plain-text reply.
- `src/context/delivered.rs:36-55` defines `SessionScope` and `delivery_key`;
  `:266-423` defines the in-memory `DeliveredLedger` with epochs.
- `src/server.rs:3216-3477` already uses that ledger for `file_touch`: it
  suppresses whole rows the session has seen and reports `already_delivered`.

No other snapshot surface uses the ledger. The same helper must later serve
`task_claim`/`task_create`, `task_get`, the Golden Rules hooks and the plugins
(#743 parts 3–7); those are separate issues and are not part of this change.

## 2. Goals and non-goals

Goals:

- A context that already received a snapshot row does not receive it again
  while that context lasts.
- The five slots are backfilled from the next most-accessed unseen rows, so
  the snapshot stays useful.
- Omitted ids are named, so the agent can fetch one with
  `neurostrata_get_memory` when it needs it.
- Subagents get their own delivery scope; `/clear`, `/compact` and startup
  reset it through the existing epoch mechanism.
- The public helper in `src/context/delivered.rs` is reusable by the later
  #743 parts without further ledger changes.

Non-goals:

- Changing the Golden Rules section, the domain strap, the task header, the
  stale warnings, the communities section or the conflict warnings. All are
  computed from the unfiltered list and stay byte-identical for a given
  namespace state.
- Hooking the plugins or the `file_touch` request/settle protocol into the
  snapshot. Snapshots are plain reads: no `request_id`, no `pending`, no
  `forget_request`.
- Any change to what `neurostrata_get_memory` returns.

## 3. Design

### 3.1 Shared helper (`src/context/delivered.rs`)

Add a pure, read-only planner that the snapshot and later parts call:

```rust
pub struct DeliveryItem {
    pub id: String,
    pub content: String,
}

pub struct OnceOnlyPlan<'a> {
    pub show: Vec<&'a DeliveryItem>,
    pub omitted: Vec<&'a DeliveryItem>,
    pub keys: Vec<String>,
}

pub fn plan_once<'a>(
    ledger: &DeliveredLedger,
    scope: Option<&SessionScope>,
    items: &'a [DeliveryItem],
    limit: usize,
) -> OnceOnlyPlan<'a>;
```

Rules:

1. `items` arrive in the caller's display order; the helper never re-sorts.
2. Skip a row when `delivery_key(id, content)` is delivered for `scope` in the
   current epoch; add it to `omitted`.
3. Skip duplicate ids within the same call (a row shown once per reply).
4. Fill `show` up to `limit`; rows past the limit are neither shown nor
   omitted. `omitted` contains only rows withheld because they were delivered.
5. `keys` holds `delivery_key` for each shown row, in `show` order.
6. `scope: None` is stateless: `show` is the first `limit` rows, `omitted` and
   `keys` are empty. The ledger is never read or written.
7. The helper does not write to the ledger. The caller marks the shown keys
   only after it has built the reply, using `ledger.mark_delivered(scope,
&plan.keys)`. This keeps planning testable and prevents a later reply
   construction failure from consuming a delivery.

### 3.2 Snapshot wiring (`src/server.rs`)

- Add a new entry point `get_snapshot_with_delivery(arguments, store,
delivered)` that takes the daemon's `DeliveredLedger`. Keep
  `handle_get_snapshot(arguments, store)` as a stateless compatibility wrapper
  that delegates with a fresh default ledger and no scope. The dispatcher
  (`src/server.rs:1772`) passes `state.delivered` to the new entry point; the
  ~20 existing direct tests keep calling the wrapper unchanged.
- Add optional `agent_id` to the `neurostrata_get_snapshot` input schema, with
  wording matching `file_touch`: a subagent has its own context.
- Resolve `session_id` with the existing `crate::task::caller_session_id`
  helper (`:7314`). Build `SessionScope::new(namespace, session_id, agent_id)`
  only for a non-empty session id; otherwise the call is stateless.
- For a scoped call, call `delivered.begin_epoch(scope, EpochStart::Resume)`
  exactly as `file_touch` does (`:3278`), so the first snapshot opens an epoch
  and lifecycle events continue to own resets.

Move the community-summary removal (currently at `:8047`) to just after the
`access_count` sort (`:7629`), before the domain strap is built. Then:

1. Build `DeliveryItem` values from the remaining rows' `id` and
   `payload.content`.
2. Call `plan_once(ledger, scope.as_ref(), &items, 5)`.
3. Replace `top5_ids` (`:7631`) with the ids of `plan.show` for
   `select_domain_strap` de-duplication, so a backfilled row cannot appear in
   both the body and the strap. A delivered row omitted from the body also
   stays out of the strap, which is what a once-per-context reply wants.
4. Replace `all_memories.truncate(5)` (`:8047`) with a retain of the ids in
   `plan.show`, preserving the original sort order.
5. Append a text section to `parts` before `body` when `plan.omitted` is
   non-empty: `### Already delivered (N): id, id, ...` with ids in the original
   rank order.
6. After the reply string is complete (including migration notice and root
   hint), call `ledger.mark_delivered(scope, &plan.keys)` for scoped calls.

Golden Rules are collected at `:7515` from the pre-truncation list and rendered
from `golden_rules`, not from `all_memories`, so they remain visible even when
one of their rows is omitted from the top-five body. The `Already delivered`
line refers only to body rows.

### 3.3 Failure handling

- Missing, blank or non-string `session_id`: stateless, exactly today's reply.
- Empty, missing or failed store lookups: unchanged fail-soft behavior; no
  keys are marked.
- Serialization failure: unchanged `Internal serialization error`; no keys
  are marked because marking follows successful assembly.
- Ledger is memory-only; a daemon restart resends a context, which is safe and
  matches `src/context/delivered.rs:1-3`.

### 3.4 Lifecycle reach

`Resume` keeps the context and its delivered set. It revives only the
reporting principal's main and subagent scopes. If a client sends its principal
header on only one route, the other route stays ended after an `end` and safely
receives its delivered memories again until that route also reports `resume`.
`Startup`, `Clear`, `Compact` and `End` reach the same scopes, among those the
ledger already holds for that namespace and session id: a named report also
reaches the base principal, and a base report (no header, or a header naming
the base principal) reaches every named principal. Each reach includes that
principal's subagent scopes; two different named principals remain isolated.
A `Startup` whose reason is `resume`, or names no known reason, is a `Resume`.
Characterization tests pin the reach of `Startup`, `Clear` and `Compact`. For
`End` they pin a base report's reach to every named principal and a named
report's epoch advance, and a named-principal-stays-ended test pins the Resume
exception.

`End` advances every reached scope's epoch while preserving its delivered set
and request bookkeeping. `Resume` keeps that advanced epoch. A reply leased
before `End` is therefore stale after `End` -> `Resume`: the snapshot replans
without a scope, re-sends its rows, and records nothing, while file-touch
suppression follows the preserved set once `Resume` revives the scope.

## 4. Testing

`src/context/delivered.rs` unit tests:

- order preserved; backfill; `omitted` names only delivered rows; duplicate ids
  within a call shown once;
- `delivery_key` stability across equal content and change across edits;
- separate scopes for session id, agent id and namespace;
- `mark_delivered` + `begin_epoch(Clear|Compact|Resume)` behavior;
- stateless plan ignores and does not write the ledger.

`src/server.rs` integration tests, all using a store with at least six ranked
rows and no weakened assertions:

- first scoped snapshot shows the original top five and no
  `Already delivered` line;
- second scoped snapshot shows the sixth row, omits the first five and names
  all five in `Already delivered`;
- a different session id sees the original top five;
- a subagent (`agent_id`) sees the original top five while its parent does not;
- after `EpochStart::Clear` the original top five return;
- a Golden Rule row omitted from the body still appears in the Golden Rules
  section;
- a backfilled row tagged with a domain appears once: in the body, not in the
  domain strap;
- the stateless compatibility wrapper returns the unchanged top five across
  repeated calls and never creates `already_delivered` output;
- no row appears in both the body and the `Already delivered` line.

Docs: `docs/features-api/mcp-and-http-api.md` gains a short paragraph under
`get_snapshot` describing `session_id`, `agent_id`, the once-per-context body
and the `Already delivered` line. The tool description in `src/server.rs`
gains one matching sentence.

Commands: constrained `cargo fmt --check` and targeted `cargo test` for the
`delivered` and snapshot modules (`CARGO_BUILD_JOBS=1`, `TMPDIR=/var/tmp`,
disk-backed `CARGO_TARGET_DIR`, one cargo at a time). Independent
`checker-free` PASS on the PR head, then full CI green.

## 5. Acceptance criteria

- Second and later `get_snapshot` calls in one context repeat no top-five row.
- Backfill surfaces the next unseen rows; omitted ids are named.
- Golden Rules, strap, task header, warnings and communities are unchanged.
- Subagent and sibling-session contexts are independent; epochs reset them.
- Stateless callers see byte-identical replies to today's behavior.
- Tests above pass with assertions intact; no stub, TODO, ignored test or
  skipped verification is introduced.
- Checker PASS, all required CI checks green, doc and tool description agree
  with the implementation.
