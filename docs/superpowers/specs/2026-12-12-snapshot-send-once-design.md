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
- A subagent (`agent_id`) is stateless (gets everything, records nothing)
  because lifecycle reports name no agent; `/clear`, `/compact` and startup
  reset the reported-session scope through the existing epoch mechanism.
- The public helper in `src/context/delivered.rs` is reusable by the later
  #743 parts without further ledger changes.

Non-goals:

- Changing the Golden Rules section, the task header, the stale warnings, the
  communities section or the conflict warnings. All are computed from the
  unfiltered list and stay byte-identical for a given namespace state. Shipped
  deviation: the domain strap is still built from that list, but delivered ids
  (shown and omitted) are excluded from it per §3.2 step 3, so its output is not
  byte-identical; community summaries remain its candidates. The body also
  resends a delivered row whose text or deprecation/boundary banner changed, or
  whose later copy has new content.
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

/// Random access to ranked rows, so a caller can plan without cloning every
/// row's content up front.
pub trait DeliveryItems {
    fn len(&self) -> usize;
    fn item(&self, index: usize) -> DeliveryItem;
}

/// `show` and `omitted` are indices into the planned items: two rows can
/// share an id, so an index names the exact row the planner chose.
pub struct OnceOnlyPlan {
    pub show: Vec<usize>,
    pub omitted: Vec<usize>,
    pub keys: Vec<String>,
}

pub fn plan_once<S: DeliveryItems + ?Sized>(
    ledger: &DeliveredLedger,
    scope: Option<&SessionScope>,
    items: &S,
    limit: usize,
) -> OnceOnlyPlan;
```

Rules:

1. `items` arrive in the caller's display order; the helper never re-sorts.
2. A scoped plan reads every row. Skip a row when `delivery_key(id, content)`
   is delivered for `scope` in the current epoch and name its id once in
   `omitted` (never when `show` already carries that id).
3. Skip duplicate ids within the same call (a row shown once per reply), but
   check the delivery key first: an edited second copy of a delivered id is a
   new delivery.
4. Fill `show` up to `limit`. Rows past the limit are not shown; a delivered row
   past the limit is still named in `omitted`, while an undelivered one is
   neither shown nor omitted.
5. `keys` holds `delivery_key` for each shown row, in `show` order.
6. `scope: None` is stateless: `show` is the first `limit` unique ids, `omitted`
   and `keys` are empty. The ledger is never read or written.
7. The helper does not write to the ledger. The caller records the shown keys
   only after it has built the reply, using
   `ledger.record_with_generation(scope, epoch, generation, request, pending, &plan.keys)`.
   It returns `RecordOutcome::StaleEpoch` when the epoch changed,
   `RecordOutcome::StaleGeneration` when a wildcard recovery landed after
   planning began, and `RecordOutcome::GivenUp` when the request was already
   given up; on any non-`Recorded` refusal the caller restores the left-out
   keys so the next reply can resend them. This keeps planning testable and
   prevents a later reply-construction failure from consuming a delivery.

### 3.2 Snapshot wiring (`src/server.rs`)

- Add a new entry point `get_snapshot_with_delivery(arguments, store,
delivered)` that takes the daemon's `DeliveredLedger`. Keep
  `handle_get_snapshot(arguments, store)` as a stateless compatibility wrapper
  that delegates with a fresh default ledger: the arguments still resolve
  normally, but a fresh ledger holds nothing, so nothing is left out, the reply
  is unchanged, and its marks are discarded. The dispatcher
  (`src/server.rs:1772`) passes `state.delivered` to the new entry point; the
  ~20 existing direct tests keep calling the wrapper unchanged.
- Add optional `agent_id` to the `neurostrata_get_snapshot` input schema. A
  non-string `agent_id` is refused, like every other typed argument.
- Resolve `session_id` with the existing `crate::task::caller_session_id`
  helper (`:7314`). A call with a present `agent_id` is stateless (lifecycle
  reports name no agent, so a subagent's compaction cannot be tracked); a call
  with no non-empty session id is also stateless. Otherwise build
  `SessionScope::new(namespace, session_id, None)`.
- For a scoped call, call `delivered.begin_epoch(scope, EpochStart::Resume)`
  exactly as `file_touch` does (`:3278`), so the first snapshot opens an epoch
  and lifecycle events continue to own resets.

Move the community-summary removal (currently at `:8047`) to just after the
`access_count` sort (`:7629`), before the domain strap is built; the strap is
still given those community rows as candidates (it filters and sorts them
itself), so community summaries remain strap candidates; its output is not
byte-identical, because delivered ids are excluded from it (§3.2 step 3). Then:

1. Feed `plan_once` a lazy `DeliveryItems` source over the remaining rows (task `neurostrata-3z1r`): `id`
   and the same decorated content the body shows (`decorate_content`), computed
   per row examined rather than cloned into a parallel list.
2. Call `plan_once(ledger, scope.as_ref(), &source, 5)`.
3. Build the strap exclusions from the ids at `plan.show` and `plan.omitted`
   indices, so a backfilled row cannot appear in both the body and the strap.
   A delivered row omitted from the body also stays out of the strap, which is
   what a once-per-context reply wants.
4. Render the body from `plan.show` indices (first occurrence per id), not by
   id membership: two store rows sharing an id must not both render just
   because one was planned.
5. Append a text section to `parts` before `body` when `plan.omitted` is
   non-empty: `### Already delivered (N): id, id, ...` with ids in the original
   rank order, capped at 50 ids and 2,000 bytes and ending with
   `… (+K more; neurostrata_get_memory <id> reads one whole)` when capped. When
   `plan.show` is empty and `plan.omitted` is not, the body says every active
   memory is already delivered instead of `No active memories found`.
6. After the reply string is complete (including migration notice and root
   hint), call
   `ledger.record_with_generation(scope, epoch, generation, request, pending, &plan.keys)`
   for scoped calls; if it returns `RecordOutcome::StaleEpoch`,
   `RecordOutcome::StaleGeneration`, or `RecordOutcome::GivenUp`
   (non-`Recorded`), restore the left-out keys so the next reply can resend
   them.

Golden Rules are collected at `:7515` from the pre-truncation list and rendered
from `golden_rules`, not from `all_memories`, so they remain visible even when
one of their rows is omitted from the top-five body. The `Already delivered`
line refers only to body rows.

### 3.3 Failure handling

- Missing, blank or non-string `session_id`: stateless, exactly today's reply.
- A present `agent_id` (subagent): stateless, gets everything, records nothing
  (lifecycle reports name no agent). A non-string `agent_id` is an error
  instead: accepting it would silently widen the scope to the main session.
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
  within a call shown once; a delivered row ranked past the fill point is named
  without being shown;
- a later copy of a delivered id with new content is a new delivery, and a
  changed-content duplicate is still shown once;
- `delivery_key` stability across equal content and change across edits;
- separate scopes for session id, agent id and namespace;
- `mark_delivered` + `begin_epoch(Clear|Compact|Resume)` behavior;
- stateless plan ignores and does not write the ledger;
- a non-string `agent_id` is refused.

`src/server.rs` integration tests, all using a store with at least six ranked
rows and no weakened assertions:

- first scoped snapshot shows the original top five and no
  `Already delivered` line;
- second scoped snapshot shows the sixth row, omits the first five and names
  all five in `Already delivered`;
- a delivered row ranked past the fill point is named and stays out of the
  domain strap;
- a fully delivered context says every active memory is already delivered
  instead of `No active memories found`;
- community summaries remain domain-strap candidates even though the body
  drops them;
- the `Already delivered` line is bounded and ends with how many more ids
  exist;
- a different session id sees the original top five;
- a subagent (`agent_id`) is stateless and sees the original top five while its parent does not;
- after `EpochStart::Clear` the original top five return;
- a Golden Rule row omitted from the body still appears exactly once, in the
  Golden Rules section;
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
- Backfill surfaces the next unseen rows; omitted ids are named, and the
  `Already delivered` line is bounded and says how many more.
- A fully delivered context says so instead of `No active memories found`.
- Golden Rules, task header, warnings and communities are unchanged;
  community summaries remain strap candidates. Shipped deviation: the domain
  strap excludes delivered ids, so it is not unchanged.
- Subagent and sibling-session contexts are independent; epochs reset them.
- Stateless callers see today's reply (the wrapper passes a fresh ledger),
  except that a duplicate id is shown once.
- Tests above pass with assertions intact; no stub, TODO, ignored test or
  skipped verification is introduced.
- Checker PASS, all required CI checks green, doc and tool description agree
  with the implementation.
