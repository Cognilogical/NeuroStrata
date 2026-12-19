# Ingest-watch panel remediation plan (#778)

Base: `origin/main`. Worktree: the `fix/issue-778-ingest-iwlx` checkout.
Branch: `fix/issue-778-ingest-iwlx`. Lane owns `src/ingest_watch.rs`.

## Step 0 - Verify before editing

For every finding in the #771/#772 tables, re-read the named lines on the
base and classify still-present / already fixed. Only still-present findings
enter the work list; the PR body records the disposition of each.

## Step 1 - RED tests first (per claim)

1. NF1 comparator legs: a direct test of the named comparator with a shared
   `Instant` for equal-length roots (recency leg) and equal instants
   (lexicographic leg), plus a length-dominates-recency case.
2. NF2 outside→outside: `From` outside must leave the pending map empty and
   the `To` outside must translate to `Create`, not `Rename`.
3. Unregistration race: `From` under a registered root, clear the root set,
   `To` under the same path must translate to `Create`.
4. Sentinel/registered `/`: the pure root lookup returns `Some("/")` when
   `/` is genuinely registered and `None` when the set is empty.
5. Missing-tail normalization: a path whose tail does not exist normalizes to
   the canonical existing prefix plus the tail, and a `.`-spelled variant
   agrees.
6. Watch/unwatch: watch a directory, unwatch through a `.`-spelled alias;
   then watch a subdirectory, delete it, unwatch it - the stored set and the
   alias map must both be empty afterwards.
7. Nested-rename root assertion: replace the tautological
   `containing_watched_root(&new, ...)` expectation with the concrete root
   per direction.

Each test is run against the base behavior first where feasible; tests that
only compile against the final signature are run immediately after the
minimal implementation and re-checked by reverting the specific leg.

## Step 2 - Minimal implementation

1. `normalize_watch_path`: longest-existing-prefix resolution.
2. `containing_watched_root_in`: pure, `Option` return, documented arms and
   deterministic tie-break; test-only lock wrapper.
3. `translate_native_event`: single snapshot; `Option` root; `From` inserts
   only registered roots with deterministic eviction; `To` exact key from the
   snapshot and fallback through the registered/overlap filter.
4. `enqueue_coalesced`: one snapshot for both rename sides; never record the
   sentinel in `dropped_roots`.
5. `NotifyEventSource`: canonical watch + alias map; alias-aware, deletion-
   tolerant unwatch.
6. `IngestWatchService::unregister`: deactivate before persist, restore the
   runtime on failure.
7. CHANGELOG: split the conflated `notify` bump line (R12).

## Step 3 - Verify

```
flock /var/tmp/ns-test.lock cargo test --bin neurostrata-mcp ingest_watch
flock /var/tmp/ns-test.lock cargo check
cargo fmt --check
git diff --check
```

No full-workspace test run. The strict task gate runs on push.

## Step 4 - Evidence and commit structure

Seven commits, in dependency order:

1. `932ef2eb` - docs only: this plan, the design spec, and the prettier
   normalization of `CHANGELOG.md`.
2. `1f5ac927` - the cohesive source+test commit for `src/ingest_watch.rs`,
   with the real pre-commit hooks enabled. A one-finding-per-commit split is
   not possible: single production hunks close several findings at once (the
   root-resolution hunk alone covers R21/R23/N1/P2-7/R4/R5/N2) and the new
   tests depend on the new helper APIs, so any finer split would produce
   non-compiling intermediate commits. The owner authorized this
   cohesive-commit exception.
3. `a257d2a5` - docs: point this plan at the real docs commit.
4. `2f11fa0f` - docs: keep machine paths out of the tracked lane plan.
5. `90f1df3b` - fix: restore pending scheduling when unregister rolls back.
6. `d8cb13a4` - fix: mark the restored runtime inactive when reactivation
   fails.
7. `41e15952` - docs: record the rollback fixes here and in the spec
   (task neurostrata-iwlx).

The fresh-panel P3 remediation round is staged on top of `41e15952`: it
strengthens the non-discriminating tests, reworks `unregister` so scheduling
is cleared only after the durable removal (the earlier round removed it first
and restored it on rollback), re-arms nested roots only after a successful
ancestor unwatch, and drops the unrelated prettier churn from `CHANGELOG.md`, leaving only the
R12 split and the #778 entry.

RED/GREEN evidence was gathered by reverting one production hunk at a time
(hunk-revert harness) and then by surgical mutations that keep the tree
compiling, each followed by the `ingest_watch` test filter and a restore. Every
finding with a behavioral oracle has an executed RED (mutation -> named test
fails) and GREEN (restored tree passes).

Four claims have no discriminating behavioral RED and are documented as such
rather than papered over with fault-injection hooks:

- P2-6 (one root snapshot per event) and N1 (no canonicalization under the
  root lock) are structural: there is no seam between the snapshot and the
  lock scope to observe from a test, so evidence is construction-level (the
  lock-taking wrapper is `#[cfg(test)]`, production snapshots first).
- R9 (canonical watch target) is a TOCTOU window between normalization and
  `watcher.watch`; deterministic reproduction needs a pause hook the source
  does not expose.
- R20 (lazy overflow resolution) changes ordering/performance only; the
  hunk-revert run stays green by design.

## Step 5 - Publish

DRAFT PR only, body with `Refs #778`, a disposition table (finding, verdict,
evidence), the test list and results, and the checker-free review result.
After green CI, one panel request comment at the head SHA.

## Step 6 - Follow-up review round (Codex P2s at 2d20cabe, task neurostrata-iwlx)

Two further P2 markers arrived after publication, each fixed as its own commit
in the same lane (real hooks, no bypass):

1. `90f1df3b` - restore pending scheduling when unregister rolls back
   (PRRT_kwDOSGVZFM7EL3SE). A failed unwatch already restored the runtime; it
   now also reinserts the debounce burst and retry deadline it had cleared.
   RED: `unregister_restores_pending_scheduling_when_unwatch_fails` failed on
   the old rollback.
2. `d8cb13a4` - mark the restored runtime inactive when reactivation fails
   (PRRT_kwDOSGVZFM7EL3SK). After a failed persist plus a failed re-arm, the
   restored runtime keeps `watch_active: false` so `status()` stays truthful
   and `ensure_runtime` retries activation. RED:
   `unregister_restores_runtime_inactive_when_reactivation_fails` failed with
   the flag fix reverted (panic at the `watch_active` assertion).

Both regressions run under `flock /var/tmp/ns-test.lock`; the
`unregister_restores` family is 3/3 green after the fixes.
