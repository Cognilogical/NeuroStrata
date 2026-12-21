# Accepted limitations

These are deliberate, documented trade-offs. They are not defects waiting to
be fixed; a change here needs a design decision and a test that replaces the
one named below.

## `hit_count` is bookkeeping, not a verdict

`guard` increments a rule's persisted `hit_count` when the rule fires. The
increment is one store write turn, so concurrent firings serialize and no
update is lost (`concurrent_hit_counts_are_not_lost`).

- A failed increment is reported through `tracing::warn!` and does not change
  the verdict: this binary installs a global tracing subscriber on stderr
  (`init_tracing`, the same wiring described below for the RSS knob), so the
  warning is emitted to stderr — it is not persisted anywhere else. The
  guard's job is the pass/reject decision, and a bookkeeping write failure
  must not turn a pass into a rejection (or vice versa).
- The count answers "how often did this rule fire", not "how often did this
  rule decide the outcome". Several rules can fire on one action; the first
  deterministic reject decides.
- Reading `hit_count` is a snapshot. Two readers can see counts taken at
  different turns; the store does not offer a read barrier across calls.

## `approximate: true` on a memory-growth line

`procmem` wraps one tool call and logs the resident-set delta when the process
grew past `NEUROSTRATA_RSS_LOG_MB`. Calls run concurrently, so a delta can
include allocation from a neighboring call that began inside the window. When
`in_flight > 1` the line says `"approximate": true`; the figure is still the
process delta, but the attribution to that call is not exact.

- **P3-5 / X4 — began-before & background growth (`neurostrata-igg4`):** A call
  whose delta includes growth from a neighbour that began before the window
  and finished before this call began is emitted with `"approximate": false`:
  the epoch check catches only calls that began inside the window, so that
  growth is misattributed to the logged call while the line claims exactness.
  Background growth — periodic checkpoints, background tasks, or allocator
  page retention — is captured by `"kind": "sample"` and `"kind": "sampler"`
  time-series rows rather than a single `"kind": "call"` row.
- **P3-7 / X6b — `Drop` synchronous I/O waiver (`neurostrata-igg4`):**
  Accepted as a deliberate waiver. The sampler offloads periodic log writes
  to `tokio::task::spawn_blocking`, while `CallGuard::drop` performs its
  single-line append synchronously. This is accepted because `Drop` cannot
  await: the append is a single line under `LOG_LOCK` and happens only for
  calls that crossed `NEUROSTRATA_RSS_LOG_MB` with profiling enabled, and
  moving it off `Drop` would lose the crossing call's row when the process
  exits.
- **P3-11 / N1 — `calls_since_last` & direct HTTP surface (`neurostrata-igg4`):**
  `CallGuard` wraps both MCP `tools/call` invocations and authenticated direct
  HTTP routes (`http:<path>`, excluding `/health` and `/mcp`, which guards at
  the tool layer), so `calls_since_last` counts MCP tool calls plus direct HTTP
  requests.
- **P3-12 / N2 — `process.role` on daemon-down fallback (`neurostrata-igg4`):**
  `storage_status` includes `process.role` (`"daemon"` when served by the
  running daemon, `"cli"` when the CLI computes status in-process because the
  daemon is down) so operators never mistake the short-lived CLI process's RSS
  for the daemon's.
- **P3-13 / N3 — detached-ingest attribution geometry (`neurostrata-igg4`):**
  Detached `/ingest` jobs spawn background work that outlives the initial
  HTTP/MCP request guard; memory growth during the detached run appears in
  `"kind": "sample"` / `"kind": "sampler"` rows and any overlapping call's
  `"approximate": true` window rather than on the initial enqueue call.
- A call that began before the window is not attributable to the logged call.
- On platforms that report peak only (`rss_mb: null`), the per-call log cannot
  fire; `storage_status` exposes `rss_available` so a caller can tell.
- A mistyped `NEUROSTRATA_RSS_LOG_MB` is reported (once per bad value) and falls
  back to the default; `0` disables the per-call log (the sampler still runs).
  The report goes directly to stderr via `eprintln!`: this binary also
  installs a global `tracing` subscriber on stderr (`init_tracing`), so a
  `tracing::warn!` would reach stderr as well, but this path reports
  directly so the warning is visible regardless of subscriber state.

## Search results can be incomplete

A search that reaches its fetch budget reports `incomplete: true` rather than
pretending the page is exhaustive. Raise the limit or narrow the query; the
flag is the contract, not an error.

## Branch protection is a repository setting

The remediation train requires 5/5 checks, a same-head review, zero unresolved
threads, and a `gate-receipt` before merge. Those gates are enforced by the
scripts and by the people merging; `main` protection itself lives in the
repository settings, and the code cannot assert it.

## Generation scoping differs between relink and classification (F0160)

Owner decision: relink stays source-scoped while classification stays
namespace-wide pinned. Generation numbers are per source (`ns::gen::path`), so
applying one source's active generation set namespace-wide would bind a
declaration to another source's row. `relink_edges` therefore constructs
`KnownIds::active` over the requested source's rows (`GenerationScope::SourceActive`),
while `diagnostic::classify` constructs `KnownIds::pinned_settled` over the
namespace's active generations (`GenerationScope::NamespacePinned`). Both share
the `KnownIds::for_scope` construction point, which keeps the policy split
explicit. The cross-source disagreement test
`relink_source_scope_and_classification_namespace_pin_disagree_across_sources`
pins the chosen policy: namespace-wide pinned resolution and classification
report the other source's active row as materialized, while src-a's real
`relink_edges` creates no `GOVERNS` edge into src-b's row.

## Write queue wait is global and fail-fast (F0568)

Owner decision: the short queue-wait bound applies to every admitted write
(ordinary, recovery, and migration), not only migrations.
`write_with_deadline_admitted` waits at most `write_queue_wait_budget()` for
the writer turn and returns `StoreBusy` promptly instead of consuming the
caller's execution budget while queued. The execution deadline starts fresh
after turn acquisition (`queued_write_execution_budget_starts_after_turn_acquired`).
The default is 250 ms; `NEUROSTRATA_WRITE_QUEUE_WAIT_MS` overrides it
(malformed, zero or negative values fall back to the default, and values are
capped at 60 s). Tests:
`long_budget_admitted_write_queue_wait_uses_the_global_bound`,
`migration_write_queue_wait_times_out_promptly_while_turn_held`, and
`write_queue_wait_parses_every_shape`.

## One-turn legacy migration lengthens the longest writer-turn hold (F0583)

Owner decision: keep the one-turn migration as an accepted trade.
`load_legacy_aliases` runs `migrate_null_namespaces` and
`migrate_legacy_id_aliases` inside one `write_with_deadline_migration` writer
turn so a concurrent upsert cannot observe recovered namespaces with a stale
alias ledger. Splitting the legs would need ledger invalidation to preserve
that no-stale-observation guarantee. The cost is that the longest continuous
writer-turn hold covers both legs when both are heavy; the held-turn watcher
logs long turns after 2 s. The measurement test
`one_turn_migration_holds_writer_turn_for_both_heavy_legs` seeds 250 legacy
rows, asserts one migration turn and both legs' effects, and records the
measured writer-turn hold.
