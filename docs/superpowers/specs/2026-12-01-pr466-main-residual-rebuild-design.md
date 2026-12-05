# PR #466 Main-Based Residual Rebuild Design

## Purpose

PR #466 must retain only lexical-search improvements absent from current
`main`, as required by Pratik's superseded-PR review and the owner's directive.
The existing PR remains in place so its review history and valid `fixed@`
receipts remain attached to ancestors of the published head.

## Baseline And Integration

- Base the final comparison on `origin/main` commit
  `d6fa73b1d2fa97cc84b697b85c4c01cca2d58c86`.
- Merge current `origin/main` into the existing PR branch. Do not rebase or
  rebuild the branch: preserving the existing commits preserves receipt
  validation.
- Preserve unrelated working-tree changes and exclude them from every commit.
- Limit product changes to `src/lexical.rs`, `src/fts/mod.rs`, `src/traits.rs`,
  `src/store/ladybug.rs`, `src/server.rs`, and the two existing lexical API
  documentation files.

## Main Behavior To Preserve

- Keep `main`'s canonical boolean `archived_flag` predicate and its boolean,
  signed-integer, and unsigned-integer handling.
- Keep `main`'s integer Tantivy archive-field representation, Tantivy hydration
  visibility checks, generic `VectorStore::get_many`, and existing store
  interfaces except for the additive paging outcome described below.
- Do not port duplicate archive-predicate implementations, duplicate archive
  tests, migration/quarantine changes, namespace validation changes, or
  formatting-only documentation edits.

## Residual Improvements To Retain

1. **Parser and bounded candidate access**
   - Preserve odd-quote handling that rejects malformed query broadening.
   - Preserve capped, saturating Tantivy fetch arithmetic.
   - Retain unique hostile-parser result-set and negative-control tests.
2. **In-house hydrated visibility**
   - Re-derive each in-house hit from its stored payload and apply the complete
     visibility, lifecycle, conflict, registry, structural, ACL, and domain
     predicates.
   - Export the existing domain predicate within the crate for this backstop.
   - Preserve bounded backfill, corruption fixtures, stale-domain unfiltered
     retry, and domain-veto accounting.
3. **Fresh revalidation**
   - Re-read selected Ladybug rows after hydration and on continuation pages.
   - Revalidate generic continuation rows through existing `get_many` payloads.
   - Install fresh payloads in returned results and fail closed on store errors.
   - Compute continuation consumption before fresh filtering so revoked rows
     cannot rewind or repeat the cursor.
4. **Honest bounded paging**
   - Retain additive `LexicalSearchOutcome` completeness and diagnostic offset
     metadata, the 1,024-row frozen ranking, 120-second TTL, eight-snapshot
     process-local bound, argument-bound opaque tokens, and tokenless bounded
     exhaustion reporting.
   - Align the Ladybug scan cap with the public 1,024-row bound and truncate a
     generic backend's frozen ranking to the same bound.
   - Ensure backend diagnostic offsets describe examined candidates rather than
     returned-row counts.
5. **Index rebuild**
   - Retain the v4 index suffix and its pinning test. This is a genuine residual
     improvement identified by Pratik: opening the store automatically rebuilds
     persisted indexes whose dead rows otherwise occupy candidate windows until
     a manual or natural rebuild.
6. **Documentation**
   - Document continuation bounds, expiry, argument binding, fresh visibility,
     exhaustion, backend outcome semantics, and continuation `get_many` use.
   - State precisely that Ladybug first pages and all continuation pages are
     freshly revalidated; do not claim an extra generic first-page re-read.

## Required Correctness Corrections

- Share domain expansion semantics between initial in-house search and Ladybug
  continuation revalidation. A parent-domain request must continue to admit a
  row stored under an expanded child domain. Preserve suppression of domain
  revalidation when stale-domain fallback set `domain_filter_applied=false`.
- Add a parent-to-child continuation regression and a fallback-continuation
  control.
- Add or retain a regression proving that vetoed examined candidates cannot
  cause a repeated diagnostic offset.
- Preserve the two archival continuation regressions, including stable
  `offset=10` consumption and duplicate frozen-ID safety.

## Verification

- Run focused parser, visibility, paging, continuation, domain-expansion, and
  revalidation tests on the merged tree.
- Run scoped Clippy, Prettier, documentation, and diff checks without formatting
  unrelated legacy drift.
- Run the bounded serial binary suite with the rustc memory guard and isolated
  Git configuration. Report every exclusion and independently reproduce any
  excluded failure; do not hide a regression in retained lexical tests.
- Obtain an independent source review covering every retained and removed hunk,
  especially the v4 rebuild decision and child-domain continuation behavior.

## Publication

- Update the PR title/body to describe the residual-only scope and its relation
  to the archived-tombstone behavior already in `main`.
- Reply to Pratik's top-level review with the final head and the specific scope
  changes. Keep the PR open and unmerged until maintainer integration review.
- Confirm all 29 threads remain resolved, all existing `fixed@` targets remain
  ancestors of the final head, and `scripts/gate-receipt.sh --pr 466` passes.
- Preserve the pre-rebuild head `83304896cc9746edb8fe81ff2ed521d9cbd68655` in
  the review record and retain all test evidence outside generated targets.
