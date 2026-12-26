# Source-file size ratchet

Status: draft for review. Implements the CI part of `docs/features-api/production-file-taxonomy-layout.md`
section 1 and section 6; tracking issue #1012 (files outside the store). Red-first plan entry:
`ns-858-program-plan/plan.md`, section "R. Layout rules and size ratchet".

## Amendment, 2026-12-26: limits are caps, raised by 50%

Rust 2024 formatting lengthens files. A repository maintainer approved raising the ceiling from 3,000 to 4,500
lines and every baseline row by 50% (rounded down). A row is now a cap: a listed file may sit
anywhere at or under it. Rules 3 and 7 are retired. Rules 1, 2, 4, 5, 6 and 8 are unchanged.
Sections 1, 7 and 8 below describe the change as first introduced.

## 1. Problem

The layout document sets 2,000 lines as the aim and 3,000 as the hard ceiling, but CI enforces
size budgets only for the store files that already have one. Nothing stops a change from adding a
new 5,000-line file or growing an oversize one. This adds a repository-wide ratchet: today's
oversize list becomes a committed baseline, new oversize files fail, and listed files may only
shrink.

## 2. Checker and baseline

- Checker: `scripts/verify-source-size.py`, Python standard library only, run in CI.
- Baseline: `docs/features-api/source-size-baseline.tsv`, one `path<TAB>lines` row per oversize
  file, sorted by path, `#` comments and blank lines allowed. Seeded from the layout document's
  section 6 list, re-measured at the commit this change lands on (39 files; `vector_store.rs`
  already dropped below the ceiling in #1011).
- Invocation:
  - check (PR, in the `source-size-ratchet` CI job): the step passes
    `BASE_REF: ${{ github.event.pull_request.base.ref }}` via `env:`, then runs
    `python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref "origin/$BASE_REF"`
  - check (local / manual): `python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref origin/main`
  - self-test: `python3 -I scripts/test_verify_source_size.py`
- CI job: dedicated top-level `source-size-ratchet` job in `.github/workflows/ci.yml`
  (promoted from `scripts (ubuntu)` steps; see
  `docs/superpowers/specs/2026-12-25-ratchet-governance-and-pr-remediation-design.md` section 2).
  The job uses `fetch-depth: 0` and a SHA-pinned `actions/checkout`, runs the self-test plus
  the PR `ci` check and the push no-base check, and is wired into `test (ubuntu)` `needs:`
  for zero-gap enforcement. The ruleset spec `scripts/main-ruleset.json` requires the
  `source-size-ratchet` check context.
- Exit codes: 0 pass, 1 size violation, 2 fail-closed error (usage, unreadable input, malformed
  baseline, git failure). Every violation line names the path and is sorted, so output is stable.

## 3. What counts

- **Source files:** tracked files with extensions `.rs`, `.py`, `.ts`, `.tsx`, `.js`, `.jsx`, `.mjs`, `.sh`,
  `.ps1`, compared without case, plus the extensionless hooks in `scripts/hooks/`. Everything else (`.json`,
  `.css`, lockfiles, datasets, markdown) is not measured.
- **Exemptions:** only the built bundles under `plugins/*/dist/`. Any other generated or vendored file must be
  listed in the baseline, which still forbids its growth.
- **Counting:** physical lines. A line is a run of bytes containing no newline byte; a final
  partial line without a trailing newline counts. Files are counted as bytes and never decoded, so
  encoding and locale cannot change a count. Tests and comments count, as the layout document says.
- **Symlinks:** never followed. A tracked symlink is skipped: git stores the link text, not the
  target's content, and the target is measured at its own real path if tracked, so a symlink
  cannot smuggle oversize content under another name.

## 4. Rules

For each measured file, with `B` its baseline size (absent means unlisted):

1. `B` absent and file has 4,500 or more lines: **fail** (new oversize file; list it or shrink it).
2. File has more lines than `B`: **fail** (a listed file may not grow).
3. Retired. A file with fewer lines than `B` passes with no reminder.
4. Baseline row whose path no longer exists as a tracked source file: **fail** (stale row; remove it).
5. Baseline rows, comments and sort order are validated on every run; see section 5.

`ci` mode adds, against the baseline at the merge base with `--base-ref`:

6. A row whose recorded size is higher than at the merge base: **fail**. A pull request cannot
   raise the baseline for a file it grows, and cannot pad a row to buy future headroom.
7. Retired. A listed file may be smaller than its row.
8. A row that is not in the merge-base baseline: **fail**, unless it takes over a removed row of at least
   the same size, and equals its file's current size. A "removed row" counts only when its path is no
   longer a measured source file (a rename or deletion); a row removed only because the file shrank
   below the ceiling does not count, because the file is still measured. Each such removed row covers
   one new row. So listing a new oversize file does not get around rule 1. A `--base-ref` with no merge
   base is a git failure (section 5).

What the check cannot enforce: rule 6 fails every raised row, including the layout document's
sanctioned exception — "a fix that cannot reasonably live elsewhere", declared in the pull request.
That exception is judged by reviewers, not by this check; such a pull request fails CI by design
and lands only with maintainer approval. Without `--base-ref` (no `ci` mode), a raised row is
invisible and rule 6 does not apply; CI always uses `ci` mode.

Renames: a rename of an oversize file looks like a stale row (old path) plus a new oversize file
(new path) and fails until the baseline is updated — old row removed, new row added with the
file's current size. The check cannot prove old and new are the same file, so it cannot by itself
stop a rename from carrying growth; `ci` mode still fails any raised row, and the pull request
must say the row moved. Reviewers enforce that a renamed row's size did not grow.

## 5. Fail-closed behaviour

A run that cannot establish the facts fails with exit 2 and never passes: `git` missing or not a
repository, a tracked source file unreadable or missing on disk, a baseline row with a wrong field
count, a non-integer, negative or zero size, a duplicate path, an absolute path or a path escaping
the root, an unsorted or malformed baseline, a missing baseline file. `--root` and `--baseline`
are required. The self-test file is itself an oversize-file candidate over time and must stay in
the baseline like any other source file if it grows past the ceiling.

## 6. Non-goals

- No 2,000-line "aim" enforcement, no store-specific budgets (those stay with
  `verify-store-split.py layout`), no ownership of the layout document's other rules.
- No pre-commit hook; CI only.
- No automatic baseline rewrite, no fixer, no ignore comments in source files.
- No judgement of which splits to make; #1012 tracks the files, each split is its own change.

## 7. Files allowed to change in this pull request

- `scripts/verify-source-size.py` (new, the checker)
- `scripts/test_verify_source_size.py` (new, self-test with fixtures in temporary directories)
- `docs/features-api/source-size-baseline.tsv` (new, seeded from the section 6 list)
- `docs/superpowers/specs/2026-12-25-source-size-ratchet-design.md` (this document)
- `.github/workflows/ci.yml` (dedicated top-level `source-size-ratchet` job; see the
  governance spec `2026-12-25-ratchet-governance-and-pr-remediation-design.md`)

No other file changes, including `scripts/verify-store-split.py` and its tests, which another
change is editing.

## 8. Acceptance

1. `python3 -I scripts/test_verify_source_size.py` — all fixtures pass.
2. `python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref origin/main` — passes on the merged tree.
3. Red evidence kept in the pull request body: before the checker existed, the self-test failed
   with "the gate is missing".

## 9. Rollback

Revert the pull request. The checker, its tests, the baseline file and the CI steps disappear
together; no data is migrated and no other file depends on them.

On a push there is no base to compare with, so CI runs the check without `ci` mode (rules 1-4).

### `main`-red recovery (Baseline Steward playbook)

If the ratchet fails on `main` after a merge (a listed file grew past its row, or a new
oversize file landed), the recovery is:

1. **Revert the offending merge** — the fastest path to green. The revert PR removes the
   growth that tripped the ratchet.
2. **Forward-fix shrink** — a follow-up PR shrinks the offending file below its baseline
   row and lowers the row in the same PR (rule 7).
3. **Never raise a baseline row in a PR.** Rule 6 blocks it in `ci` mode; a raised row
   fails CI by design and lands only with maintainer approval (the layout document's
   sanctioned exception, judged by reviewers, not by this check).

See `docs/superpowers/specs/2026-12-25-ratchet-governance-and-pr-remediation-design.md`
section 4 for the full playbook.
