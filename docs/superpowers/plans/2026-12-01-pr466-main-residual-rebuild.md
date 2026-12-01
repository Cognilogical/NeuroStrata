# PR #466 Main-Based Residual Rebuild Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Update PR #466 on current `main`, remove behavior and tests already upstream, and retain only the approved lexical-search residuals with correct domain continuation and bounded paging.

**Architecture:** Preserve the existing branch and receipt ancestry by merging `origin/main`; do not rebase or force-push. Keep canonical archive encoding and predicate behavior in `main`. Retain parser hardening, the v4 automatic rebuild, in-house hydrated-payload backstops, fresh revalidation, and handler-owned frozen snapshots. Correct backend diagnostic offsets and ontology-expanded continuation domains without adding a new store interface.

**Tech Stack:** Rust, Tokio, Tantivy, serde_json, Cargo, Prettier, GitHub CLI.

**Spec:** `docs/superpowers/specs/2026-12-01-pr466-main-residual-rebuild-design.md`

**Approved base:** `d6fa73b1d2fa97cc84b697b85c4c01cca2d58c86`

**Pre-rebuild head to preserve in history:** `83304896cc9746edb8fe81ff2ed521d9cbd68655`

## Global Constraints

- Obtain owner confirmation immediately before every merge, commit, or push. Never rebase, reset, clean, stash, or force-push in this plan.
- Preserve unrelated modified `.codex/plugins/neurostrata.json` and `src/task/push_namespaces.rs`; exclude them and the older untracked remediation plan from every commit.
- Keep `main`'s `archived_flag`, integer Tantivy archive field, generic `get_many`, migration/quarantine behavior, and namespace validation unchanged.
- Keep PR #466 open and unmerged. Existing `fixed@` receipts must remain ancestors of the final head.
- Use TDD for each new correction: run the new test and capture its failure, make the minimal code change, then rerun it and its controls.
- Bound builds to two Cargo jobs and the approved rustc wrapper. Use disk-backed targets and temporary directories:

```bash
mkdir -p /var/tmp/ns-tmp /var/tmp/ns-pr466-target
export TMPDIR=/var/tmp/ns-tmp
export CARGO_TARGET_DIR=/var/tmp/ns-pr466-target
export CARGO_BUILD_JOBS=2
export RUSTC_WRAPPER=/home/kenton/.local/share/opencode/worktree/1ebe42/fix/build-memory-governance/scripts/rustc-memory-guard.sh
```

- Run every retained lexical test in the final serial suite. Do not exclude `store::ladybug::tests::lexical_search_marks_truncation_after_vetoed_prefix` or any other retained lexical regression.
- If a quality command fails, reproduce the same command on `origin/main` before classifying it as pre-existing. Never bypass a gate merely to publish.

---

### Task 1: Merge Current Main and Establish the Residual Baseline

**Files:**

- Review only: complete merge diff and conflict resolutions
- No intentional product edit in this task

**Interfaces:**

- Consumes: `origin/main` at the approved base and existing PR history
- Produces: a non-rewritten merge with existing receipts still ancestral

- [ ] **Step 1: Record pre-merge state**

```bash
git status --short
git stash list
git rev-parse HEAD origin/main
git merge-base --is-ancestor 83304896cc9746edb8fe81ff2ed521d9cbd68655 HEAD
git diff --name-status origin/main...HEAD
```

Require an empty stash list and exactly the seven existing lexical/docs files plus the committed design spec and this implementation plan in the PR delta. Record the unrelated modified and untracked files for exclusion.

- [ ] **Step 2: Merge after explicit owner approval**

```bash
git merge --no-ff origin/main -m "merge: reconcile PR466 residual lexical scope with main"
```

If Git reports that an unrelated working file would be overwritten, stop and ask the owner; do not stash or discard it automatically. Resolve only actual lexical/docs conflicts by preserving `main`'s newer behavior and the approved residual hunks. Assert no conflict markers remain.

- [ ] **Step 3: Prove integration and receipt ancestry**

```bash
git merge-base --is-ancestor 83304896cc9746edb8fe81ff2ed521d9cbd68655 HEAD
git diff --check origin/main...HEAD
cargo test --locked --bin neurostrata-mcp par10_ -- --test-threads=1
cargo test --locked --bin neurostrata-mcp par01_lexical -- --test-threads=1
```

The two focused suites are the upstream controls for parser, archive, rebuild, and ACL behavior that Task 2 prunes.

### Task 2: Remove Duplicate Main Behavior and Tests

**Files:**

- Modify: `src/lexical.rs`
- Modify: `src/store/ladybug.rs`
- Modify: `docs/extend/providers-and-ontologies.md`

**Interfaces:**

- Preserves: `pub(crate) fn archived_flag(&Value) -> bool`, `pub const INDEX_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "-tantivy-v4")`, `quote_tokenized_query`, bounded `search_with_active_generations`, and all residual store/server interfaces
- Removes: duplicate coverage only; no replacement archive predicate or store API

- [ ] **Step 1: Keep only residual production hunks in `src/lexical.rs`**

Retain the v4 suffix/rebuild test, odd-quote phrase handling, and this bounded fetch arithmetic:

```rust
const MAX_TANTIVY_FETCH_ROWS: usize = 65_536;
let fetch_limit = limit.max(1).saturating_mul(8).min(MAX_TANTIVY_FETCH_ROWS);
let top_docs = TopDocs::with_limit(fetch_limit).order_by_score();
```

Do not alter the body of `archived_flag` or either integer archive-field write path.

- [ ] **Step 2: Remove duplicate lexical fixtures/tests**

Remove `payload_with_archived` and these tests already covered by `archived_bool_and_int_both_excluded_from_{upsert,rebuild}_index`:

- `test_bool_archived_tombstone_excluded_via_rebuild`
- `test_bool_archived_tombstone_excluded_via_upsert`
- `test_int_archived_flag_still_excluded`

Remove `test_search_task_filter_applies_before_top_docs` and both `test_rebuild_scoped_*` tests; `par10_hidden_rows_cannot_starve_the_page` and `par10_rebuild_scoped_preserves_other_namespaces` already pin them.

Remove duplicate parser tests for path colons, trailing colon, unbalanced parenthesis, and qualified symbols; `par10_code_tokens_are_literal` covers them. Narrow the boolean-word test to its unique single-`OR` negative control. Keep the leading-plus optional-term control, unbalanced-quote non-broadening control, and plain-multiword result-set pin. Keep the unique generation-filter, future-`valid_to`, unsigned-archive, and v4 rebuild tests.

- [ ] **Step 3: Remove duplicate store tests**

Remove these tests already covered by `par01_lexical_acl_compatibility_matrix` and `lexical_owner_parity`/existing Tantivy retirement coverage:

- `lexical_search_enforces_acl_after_fresh_index_load`
- `lexical_search_enforces_object_form_visible_to_acl`
- `lexical_search_wildcard_and_mixed_visible_to_guards`
- `tantivy_lexical_hydration_excludes_retired_valid_to_rows`
- `tantivy_lexical_hydration_uses_metadata_owner_for_acl`

Retain corrupted-index backstops, in-house backfill/stale-domain/paging/revalidation tests, and `lexical_search_limit_fills_with_visible_results_past_restricted_top_hits`; these exercise residual behavior rather than upstream archive/ACL encoding.

- [ ] **Step 4: Restore unrelated documentation formatting**

Change `_single_` back to `*single*` in `docs/extend/providers-and-ontologies.md`. Retain only the lexical `get_many` and outcome paragraphs.

- [ ] **Step 5: Verify pruning and commit after approval**

```bash
cargo test --locked --bin neurostrata-mcp par10_ -- --test-threads=1
cargo test --locked --bin neurostrata-mcp archived_bool_and_int -- --test-threads=1
cargo test --locked --bin neurostrata-mcp par01_lexical -- --test-threads=1
cargo test --locked --bin neurostrata-mcp test_search_parser_hostile_unbalanced_quote -- --nocapture
cargo fmt --check
git diff --check origin/main...HEAD
```

Inspect the final lexical diff and confirm no `archived_flag` implementation delta. Stage exactly the three Task 2 files and commit as `refactor: remove lexical behavior already in main`.

### Task 3: TDD Examined-Candidate Offsets

**Files:**

- Modify: `src/store/ladybug.rs`

**Interfaces:**

- Changes private helper result from `(Vec<SearchResult>, HashSet<String>)` to `(Vec<SearchResult>, HashSet<String>, usize)`
- Produces: `LexicalSearchOutcome.next_offset` equal to the last examined rank position, including vetoed candidates

- [ ] **Step 1: Add RED regression `lexical_search_next_offset_counts_vetoed_candidates`**

Seed three archived rows whose doctored in-house index documents say `archived=false`, followed by two visible rows with the same query token. Call `search_lexical_paged(&store, "probe", "veto-offset-token", 0, 2, false, false, &[], "admin", 2)`.

Assert both visible IDs are returned and:

```rust
assert_eq!(
    outcome.next_offset, 5,
    "three examined vetoes plus two delivered candidates must advance the diagnostic cursor"
);
```

Run it before implementation:

```bash
cargo test --locked --bin neurostrata-mcp lexical_search_next_offset_counts_vetoed_candidates -- --nocapture
```

The current `offset + results.len()` implementation must fail with `2` instead of `5`.

- [ ] **Step 2: Track examined positions in hydration**

In `hydrate_lexical_hits`, count each ranked hit actually considered, including skip/duplicate/veto paths, and stop counting when the accepted page is full. Return that count as the third tuple item.

At each normal-search hydration call, update a saturating candidate cursor with the maximum `offset + examined_in_this_window`; widening revisits ranks and must not add them twice. In the stale-domain fallback, replace the cursor with `offset + fallback_examined`, because fallback is a different ranking. Return this cursor instead of `offset + results.len()`.

- [ ] **Step 3: Run GREEN and offset controls**

```bash
cargo test --locked --bin neurostrata-mcp lexical_search_next_offset_counts_vetoed_candidates -- --nocapture
cargo test --locked --bin neurostrata-mcp lexical_search_paged_offset_continues_below_consumed_prefix -- --nocapture
cargo test --locked --bin neurostrata-mcp lexical_domain_fallback_honors_continuation_offset -- --nocapture
cargo test --locked --bin neurostrata-mcp lexical_paged_offset_can_reach_past_scan_cap -- --nocapture
cargo test --locked --bin neurostrata-mcp tantivy_huge_offset_is_bounded -- --nocapture
```

- [ ] **Step 4: Commit after approval**

Run `cargo fmt --check` and `git diff --check`, stage only `src/store/ladybug.rs`, and commit as `fix: advance lexical offsets past examined vetoes`.

### Task 4: TDD Ontology-Expanded Continuation Domains

**Files:**

- Modify: `src/store/ladybug.rs`

**Interfaces:**

- Adds private async helper `expanded_lexical_domains(store, namespace, domains) -> Vec<String>`
- Consumes: existing `refresh_ontology`, `get_ontology`, `canonical_slug`, `expand_domain`, and `normalize_domain_slug`
- Preserves: `check_domain=false` fallback suppression

- [ ] **Step 1: Add RED parent-to-child continuation regression**

Add `lexical_snapshot_continuation_expands_parent_domain`. Seed a v2 registry with parent `auth` and child `tls`, then seed a normal lexical result whose stored payload has `domain: "tls"`. Call:

```rust
let kept = revalidate_lexical_snapshot_page(
    &store, "probe", vec![child_result], "admin",
    false, false, true, &["auth".to_string()], true,
).await.unwrap();
assert_eq!(kept.len(), 1, "parent continuation must retain its child-domain row");
```

Run the test and require the current raw-slug comparison to return zero rows.

- [ ] **Step 2: Add fallback-continuation control**

Add `lexical_snapshot_continuation_preserves_domain_fallback` with a row outside the requested domain and `check_domain=false`. Assert it remains visible; this control must pass before and after the correction.

- [ ] **Step 3: Share one expansion helper**

Extract the existing expansion block from `search_lexical_paged` without changing its semantics:

```rust
async fn expanded_lexical_domains(
    store: &LadybugStore,
    namespace: &str,
    domains: &[String],
) -> Vec<String>
```

Refresh/read the namespace ontology once, expand canonical slugs, normalize unknown slugs, and return the effective domain vector. Use it for initial in-house search and inside `revalidate_lexical_snapshot_page`; pass the expanded vector to `revalidate_lexical_results`. Keep `check_domain` unchanged so fallback pages never regain a domain veto.

- [ ] **Step 4: Run GREEN and domain controls**

```bash
cargo test --locked --bin neurostrata-mcp lexical_snapshot_continuation_expands_parent_domain -- --nocapture
cargo test --locked --bin neurostrata-mcp lexical_snapshot_continuation_preserves_domain_fallback -- --nocapture
cargo test --locked --bin neurostrata-mcp lexical_backstop_domain_index_corruption -- --nocapture
cargo test --locked --bin neurostrata-mcp lexical_search_retries_unfiltered_after_stale_domain_vetoes -- --nocapture
cargo test --locked --bin neurostrata-mcp lexical_search_domain_fallback_keeps_out_of_domain_hits -- --nocapture
```

- [ ] **Step 5: Commit after approval**

Run formatting/diff checks, stage only `src/store/ladybug.rs`, and commit as `fix: expand domains for lexical continuation`.

### Task 5: TDD the Universal Snapshot Bound and Correct Documentation

**Files:**

- Modify: `src/server.rs`
- Modify: `docs/features-api/mcp-and-http-api.md`
- Modify: `docs/extend/providers-and-ontologies.md`

**Interfaces:**

- Preserves: 1,024 rows, 120-second TTL, eight process-local snapshots, opaque token plus offset
- Produces: identical row bound for Ladybug and generic backends; precise freshness documentation

- [ ] **Step 1: Add RED generic snapshot-bound regression**

Construct 1,025 minimal `SearchResult` rows, store them through `lexical_store_snapshot`, and load the token. Assert `rows.len() == LEXICAL_SNAPSHOT_ROWS`, the first retained ID is unchanged, and the final retained ID is the original row 1,023.

Run the new `lexical_snapshot_storage_enforces_row_bound` test before implementation; current code retains 1,025 and must fail.

- [ ] **Step 2: Enforce the bound at both handler and storage seams**

Immediately after `let mut rows = outcome.results`, call:

```rust
rows.truncate(LEXICAL_SNAPSHOT_ROWS);
```

Also truncate the input inside `lexical_store_snapshot` before storing it. The handler truncation keeps first-page continuation/exhaustion calculations within the published bound; the storage truncation makes the cache invariant hold for every caller.

- [ ] **Step 3: Correct contract wording**

In `mcp-and-http-api.md`, state that Ladybug first pages and every continuation page are freshly re-read and checked. Do not claim an additional generic first-page re-read.

In `providers-and-ontologies.md`, describe `incomplete` as a bounded-scan/inability-to-complete signal rather than claiming it is set only by a full fetch. Describe `next_offset` as the examined-candidate diagnostic position; keep public continuation explicitly snapshot-based.

- [ ] **Step 4: Run GREEN, continuation controls, and documentation checks**

```bash
cargo test --locked --bin neurostrata-mcp lexical_snapshot_storage_enforces_row_bound -- --nocapture
cargo test --locked --bin neurostrata-mcp lexical_snapshot_revalidates_visibility_without_rewinding_the_cursor -- --nocapture
cargo test --locked --bin neurostrata-mcp generic_lexical_snapshot_revalidates_archived_rows -- --nocapture
cargo test --locked --bin neurostrata-mcp search_memory_schema_declares_lexical_continuation -- --nocapture
npx prettier --check docs/features-api/mcp-and-http-api.md docs/extend/providers-and-ontologies.md
cargo fmt --check
git diff --check
```

- [ ] **Step 5: Commit after approval**

Stage exactly the three Task 5 files and commit as `fix: bound generic lexical snapshots`.

### Task 6: Verify the Complete Residual Delta

**Files:**

- Review only: all PR changes against `origin/main`

**Interfaces:**

- Consumes: Tasks 1–5 commits
- Produces: reproducible verification evidence under `/tmp/opencode`, with no generated files committed

- [ ] **Step 1: Audit retained scope**

```bash
git diff --stat origin/main...HEAD
git diff --name-status origin/main...HEAD
git diff origin/main...HEAD -- src/lexical.rs src/fts/mod.rs src/traits.rs
git status --short
git stash list
```

Require only the approved source/docs/spec/plan files. Verify `archived_flag` has no implementation delta, v4 remains, the scan cap is 1,024, unrelated files are unstaged, and the stash list is empty.

- [ ] **Step 2: Run all focused lexical suites serially**

```bash
cargo test --locked --bin neurostrata-mcp lexical_ -- --test-threads=1
cargo test --locked --bin neurostrata-mcp tantivy_ -- --test-threads=1
cargo test --locked --bin neurostrata-mcp par10_ -- --test-threads=1
cargo test --locked --bin neurostrata-mcp par01_lexical -- --test-threads=1
```

Every retained test must run and pass; inspect counts rather than accepting a zero-test filter as success.

- [ ] **Step 3: Run formatting, Clippy, docs, and fixture gates**

```bash
cargo fmt --check
cargo clippy --locked --bin neurostrata-mcp --tests -- -D warnings
npm run format:check
bash scripts/test-staged-quality.sh
git diff --check origin/main...HEAD
```

Do not format unrelated legacy drift. Any failure requires a source fix or a reproduced `origin/main` baseline failure reported to the owner before publication.

- [ ] **Step 4: Run the complete serial binary suite**

```bash
cargo test --locked --bin neurostrata-mcp -- --test-threads=1 2>&1 | tee /tmp/opencode/pr466-residual-serial-tests.log
```

Require zero failures and no lexical exclusions. Preserve the log and record passed/failed/ignored counts. If the two older unrelated buffer-pool/store failures recur, reproduce each on `origin/main`, report exact evidence, and obtain an explicit owner decision rather than silently excluding them.

- [ ] **Step 5: Run independent source review**

Use the requesting-code-review skill. Give the reviewer the approved spec, real `origin/main`, complete diff, and test log. Require review of every retained/removed hunk, especially v4 rebuild necessity, examined-candidate offsets, parent-to-child continuation, fallback suppression, generic snapshot bounds, and receipt ancestry. Resolve every Critical/Important finding with TDD before publication.

### Task 7: Publish the Residual PR and Close the Tracked Work

**Files:**

- Modify remotely only: PR #466 title/body and Pratik review response

**Interfaces:**

- Consumes: reviewed final local HEAD and passing gates
- Produces: matching remote head, valid historical receipts, and completed NeuroStrata task `neurostrata-1r1f`

- [ ] **Step 1: Update PR scope text**

Change the title/body to describe only residual lexical hardening on current `main`: parser safety, v4 automatic rebuild, in-house visibility/domain backstops, fresh revalidation, and bounded continuation. State explicitly that canonical archived-tombstone behavior remains upstream and the PR stays unmerged for maintainer integration review.

- [ ] **Step 2: Push after explicit owner approval**

Immediately before pushing, obtain approval for:

```bash
git push origin HEAD:fix/lexical-archived-flag-backstop
```

Do not force-push. The normal pre-push task gate must pass; do not use `NEUROSTRATA_SKIP_GATE=1`.

- [ ] **Step 3: Verify remote head and receipt continuity**

```bash
git rev-parse HEAD
gh pr view 466 --json headRefOid,state,mergedAt,url
git merge-base --is-ancestor 83304896cc9746edb8fe81ff2ed521d9cbd68655 HEAD
bash scripts/gate-receipt.sh --pr 466
git status --short
git stash list
```

Require the remote head to equal local HEAD, PR state `OPEN`, no merge timestamp, all 29 threads resolved, and the receipt gate to pass. Reply to Pratik's top-level review with the final full SHA and a concise account of removed upstream duplicates, retained residuals, and verification. Do not post duplicate `fixed@` replies to already resolved threads.

- [ ] **Step 4: Extract memory and complete the task**

Record the main-based rebuild rule, examined-offset invariant, expanded-domain continuation invariant, universal snapshot bound, final SHA, and verification evidence using `neurostrata_add_memory` with `metadata.extracted_from=["neurostrata-1r1f"]`. Complete `neurostrata-1r1f` through `neurostrata_task_complete`; require the strict task gate and empty stash list. Leave unrelated working files untouched and PR #466 open.
