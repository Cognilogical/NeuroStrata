# Source-Size Ratchet Steward Playbook

Operational guide for the source-size ratchet (`scripts/verify-source-size.py`,
`docs/features-api/source-size-baseline.tsv`). The ratchet is **governance first**:
it records the current debt and blocks new growth; it does not shrink files.

## 1. Single Baseline Steward lock

`docs/features-api/source-size-baseline.tsv` has exactly **one steward at a time**.

- **No parallel baseline edits.** Two PRs that both touch the baseline will
  conflict and risk re-introducing a raised row (rule 6 fails that by design).
- The steward merges baseline-lowering rows in a **serial queue** (one PR at a
  time), rebasing each candidate onto the latest `main` before merge.
- Any PR that shrinks a listed file **must** lower that file's baseline row to
  the new measured line count in the same PR (rule 7). Remove the row only once
  the file drops below 3,000 lines.
- Never hand-edit a row upward. A raised row is a ratchet regression and fails
  `verify-source-size.py ci` (rule 6).

## 2. Path A — topic extraction (default)

Path A is the normal way to shrink an over-ceiling file. Use the
`docs/features-api/production-file-taxonomy-layout.md` §4 rubric ("Rubric for a
new file") before creating/moving code:

1. **Decide**: place the concern in the owning area/topic (one concern per file;
   names are `snake_case` nouns; no `util/misc/part2/mod.rs`).
2. **Check**: satisfy rubric rows 1-8 (placement, one concern, name, size,
   dependencies/no cycles, narrow visibility + re-export, tests in matching area,
   taxonomy doc updated when adding an area).
3. **Move, then edit** (separate PRs per taxonomy §5): move is behaviour-neutral;
   state the proof (`verify-store-move.py` for whole items, or the specific
   extraction verifier). Run the full affected test area after shared moves.
4. **Lower the baseline row** in the same PR that makes the file smaller (or
   remove it when < 3,000). The CI ratchet requires the row to equal the measured
   size at HEAD.

Target: keep files below 2,000 lines; plan a split before 2,000; 3,000 is the
hard ceiling (rules 1-3 of the taxonomy).

## 3. Path B — owner-only raise-and-approve exception (spec §4)

Path B is the rare, owner-approved raise-and-approve exception. It applies when
an unavoidable delta in a listed file cannot reasonably be extracted in the
same PR (e.g. a correctness/security fix that must land in the over-ceiling
file and cannot be safely split out). The PR raises the baseline row, which
**fails Rule 6 in CI by design** (red until reviewed), documents the
justification and follow-up extraction issue, and lands only with explicit
maintainer/owner approval recorded in the PR. Never raise a row informally to
get a green check.

Requirements:
- The PR description states **why** the delta cannot be extracted in the same PR
  and names the follow-up extraction issue.
- A maintainer/owner explicitly approves the exception (recorded in the PR).
- The row raise is visible in CI as a Rule 6 failure — this is intentional and
  is the signal that the exception path is being used. Reviewers must confirm
  the approval is recorded before merging.
- Never raise a row outside this governed path. An informal row raise to make a
  PR green is a policy-violation, not an exception.

## 4. `main`-red recovery playbook

When `main` is red because a ratchet violation merged:

1. **Revert the offending merge (fastest, preferred).** Reverting restores the
   previous measured sizes / baseline rows; confirm with the ratchet CI gate.
   **Rule 6 nuance for reverts:** if the offending merge also lowered a baseline
   row, a plain `git revert` raises that row back up and trips Rule 6 in CI.
   Either keep the lowered row (if the file stayed below it after the revert)
   or land the revert with maintainer approval / a forward-fix shrink.
2. **Forward-fix shrink (only when revert is unsafe).** Land a minimal PR that
   shrinks the grown file back to <= its baseline row and/or restores the
   baseline row to its merge-base value. The forward fix must still satisfy rule 2
   (no listed-file growth) and rule 6 (no row raise).
3. **Never raise baseline rows in a PR.** Raising a row fails rule 6 by design.
   The baseline only moves **down** (or is removed when a file drops below the
   ceiling) in the same PR that shrinks the file.
4. After recovery, re-run the classifier (below) to re-plan merge waves.

## 5. Rule map (canonical: `scripts/verify-source-size.py`)

Rules 1–5 apply to every measured run; rules 6–8 apply in `ci` mode (and in the
classifier's rebased projection, see below).

- **Rule 1 (new oversize):** an unlisted measured source file at or over the
  3,000-line ceiling fails. List it in the baseline (only by governed process)
  or shrink it below the ceiling.
- **Rule 2 (listed growth):** a listed file whose measured size is above its
  baseline row fails. A listed file may not grow.
- **Rule 3 (shrink reminder):** a listed file that shrank below its row passes
  with a reminder to lower the row (or remove it once the file is under 3,000).
- **Rule 4 (stale row):** a baseline row whose path is no longer a tracked
  source file fails. Remove the row.
- **Rule 5 (measurement/parsing integrity):** malformed baseline, unreadable
  source, or git/read errors fail closed (exit 2). Symlinks are skipped; a
  gitlink/submodule at a measured path fails closed.
- **Rule 6 (row raise):** a row raised above its merge-base size fails.
- **Rule 7 (unlowered shrink):** a listed file smaller than its row fails; lower
  the row to the measured size in the same change (or remove it once below
  3,000).
- **Rule 8 (new row / rename):** a new row only moves an old one (a rename).
  Each removed row covers one new row no larger than itself. A row removed
  because its file shrank below the ceiling is not a rename (the file is still
  measured, so it does not free a slot).

**Rename procedure (rule 8):** remove the old row and add the new row at the
file's current measured size; the reviewer confirms no growth (new row size is
<= removed row size and equals the renamed file's current measured size).

## 6. Merge-wave classifier

`scripts/classify-ratchet-prs.py` classifies open PRs against the canonical
ratchet rules (reused from `scripts/verify-source-size.py` via importlib, no
rule drift) and emits a deterministic merge-wave order.

### Classifications and precedence

- **clean** — no violations/reminders that require action; touches no listed
  files, or shrinks a listed file and lowers its baseline row identically.
- **listed-growth** — grows one or more baseline files; reports exact per-file
  deltas and total net listed growth (computed against `ref_rows`).
- **unlowered-shrink** — shrinks a listed file without lowering its baseline row
  (rule 7).
- **new-oversize** — adds an unlisted measured source file >= 3,000 lines (rule 1).
- **policy-violation** — other ratchet violations (rules 4/6/8 or equivalent).

**Class precedence (reporting):** `new-oversize` > `policy-violation` >
`listed-growth` > `unlowered-shrink` > `clean`.

Wave ordering is deterministic: clean first, then listed-growth by smallest blast
radius (net listed growth, then file count), then others; stack edges are honored
so a base PR precedes a stacked PR (`depends_on` from commit-SHA containment or
ancestry). A PR whose head is already an ancestor of base is treated as landed
(no dependency edge). Equal head SHAs produce no dependency edge and the later PR
is marked `duplicate_of`.

### Rebased-state evaluation (stale PRs)

The classifier evaluates the **rebased state** (the PR's change projected onto
current base), not the stale head snapshot:

- Resolve `headRefOid` (head SHA) only; fail closed if absent/non-hex/non-string
  (no branch-name fallback).
- Compute `merge_base(base_sha, head)`. `needs_rebase` is true when
  `merge_base != base_sha`.
- **Up-to-date (`needs_rebase: false`):** measure `head`, rows at `head`
  (required), `ref_rows` at `merge_base` (matches `verify-source-size.py ci`).
- **Stale (`needs_rebase: true`):** for each measured file changed by the PR,
  apply the PR-authored delta onto the current base (`base + head - merge_base`);
  for unchanged/byte-identical files, use the base size (avoids double-counting).
  Rows take the head row where the PR edited the baseline (vs merge-base), else
  the base row; if head has no baseline file, rows = base rows. `ref_rows` are
  the base rows (required). **Linear row projection:** when the PR edited a
  baseline row for a file whose blobs differ between base and head, the row is
  projected linearly as `base + head - merge_base` (matching the measured
  projection) rather than copied verbatim from the head — this prevents false
  policy-violations when both main and the PR independently shrink the same
  file. Byte-identical files (same blob on base and head) keep the head row
  directly (no double-subtraction).
- `approximate` lists changed files whose base also changed since merge-base
  (projection is approximate for those files).
- **Pre-ratchet rebase-projection note:** rules 6–8 apply as they would after
  rebase (the projection is evaluated against current base rows/ref rows).
- **Stale base path rule (#1023 + #1026):** when a stale PR edits a
  measured file that existed at the merge base but can no longer be verified
  against current base, the rebased projection is untrustworthy. Two cases
  are flagged as `stale base path` policy violations and the PR is classified
  `policy-violation` — never `clean`:

  1. **Absent on base** (#1023): the file existed at the merge base but
     is no longer present on base (moved, renamed, or deleted by `main`).
  2. **Merge-base baseline row removed on base** (#1026): the file still
     exists on base and at the PR head, but its merge-base baseline row was
     removed on base (because `main` split the file or shrank it below the
     ceiling) and the PR's blob differs from base's blob. The ratchet has no
     reference size to check the PR's delta against. Such a PR is classified
     `new-oversize` or `policy-violation` — never `clean` — since `new-oversize`
     takes precedence when the projected file is >= 3,000 lines with no row.

  Controls that stay `clean`: a stale PR that also deletes the file, or that
  leaves a deleted-on-main file untouched; a stale PR whose edit is
  byte-identical to base's version of the file; a stale PR that edits a file
  which was never in the merge-base baseline (non-baseline file); a stale PR
  that edits a non-measured file (e.g. `.md`).

The report emits `needs_rebase`, `merge_base`, `base_sha`, `approximate`, and
`duplicate_of` in JSON and surfaces `needs_rebase`/`duplicate_of` in markdown.
Exit `0` means a valid report was emitted; it is **not** a merge gate.

### Offline / deterministic (no network, no checkout mutation)

```sh
python3 -I scripts/classify-ratchet-prs.py \
  --root . \
  --baseline docs/features-api/source-size-baseline.tsv \
  --base-ref origin/main \
  --prs-json prs.json \
  --format markdown
```

`prs.json` is a JSON list (or `{"prs":[...]}`) of PR objects with at least
`number` and `head_sha` (or `headRefOid`) resolvable in the local repo;
`commits` (SHA list) enables stack detection. The command reads PR trees via
`git ls-tree`/`git show`/`git cat-file --batch` — no checkout.

### Live GitHub mode

```sh
python3 -I scripts/classify-ratchet-prs.py \
  --repo Cognilogical/NeuroStrata \
  --baseline docs/features-api/source-size-baseline.tsv \
  --base-ref origin/main \
  --format markdown
```

Uses `gh pr list` / `gh pr view --json ...` (limit 1000; fail-closed on
truncation) to gather open PRs. Fetches each PR head only to
`refs/ratchet/pr/<n>` (never by branch name) and verifies the fetched SHA
matches `headRefOid`. Pins the base to `refs/ratchet/base` (never mutates
`refs/remotes/origin/<base>`) and fails closed if the local pinned base does
not match the live base tip from
`gh api repos/<owner>/<name>/git/ref/heads/<base>`. Fails closed (exit 2) on
missing/malformed data.

**Single-base-branch constraint:** live mode fails closed with exit 2
(`mixed PR base branches`) if any open PR targets a base branch other than the
pinned `--base-ref` branch (e.g. a stacked PR whose GitHub base is another
feature branch). Use `--prs-json` when classifying non-`main`-targeted stacks.

### Exit codes

- `0` — valid report emitted (json or markdown). **This is a report, not a merge gate.**
- `2` — fail-closed error (invalid baseline, missing repo/ref, malformed PR JSON,
  missing gh, unreadable git object, truncation, ref mismatch). No report is
  trusted on exit 2.

## 7. Steward checklist (per merge wave)

1. Run the classifier (live mode) and capture the markdown report.
2. Merge **clean** PRs first (serial, rebase each onto current `main`).
3. For **listed-growth** PRs, require the author to shrink or split (Path A)
   until net listed growth is 0, or apply Path B owner exception (the PR raises
   the row; red by design until owner approval is recorded; see §3).
4. For **unlowered-shrink** PRs, require the baseline row be lowered in the same
   PR (set the row to the file's measured line count at the rebased PR head, or
   remove it once below 3,000 lines).
5. For **new-oversize** PRs, require split below ceiling or an explicit baseline
   entry only as part of the ratchet's governed baseline (never a fresh row above
   ceiling without steward plan).
6. Re-run `python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref origin/main`
   before pushing/merging.
7. Re-run the classifier after each landed wave; stack edges (`depends_on`) are
   re-evaluated from current heads.

## 8. Test command

```sh
python3 -I scripts/test_classify_ratchet_prs.py
python3 -I scripts/classify-ratchet-prs.py --self-test
```
