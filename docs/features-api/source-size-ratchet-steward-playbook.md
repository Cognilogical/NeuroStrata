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

## 3. Path B — owner-only exception

Path B is rare and **owner-approved only**.

Allowed only when an unavoidable delta cannot reasonably live elsewhere (e.g. a
correctness/security fix that must land in the over-ceiling file and cannot be
extracted safely in the same change).

Requirements:
- The PR description states **why** the delta cannot live elsewhere and names the
  follow-up extraction issue.
- A maintainer/owner explicitly approves the exception.
- The file must **not** grow past its existing baseline row. Rule 2 still holds:
  a listed file may not grow. If the fix would grow it, extract/split first.
- The PR is **red by design** only when an owner-approved, audited exception is
  recorded; never "just raise the baseline". Baseline rows are never raised in a
  PR (rule 6) and never hand-raised to make a PR green.

## 4. `main`-red recovery playbook

When `main` is red because a ratchet violation merged:

1. **Revert the offending merge (fastest, preferred).** Reverting restores the
   previous measured sizes / baseline rows; confirm with the ratchet CI gate.
2. **Forward-fix shrink (only when revert is unsafe).** Land a minimal PR that
   shrinks the grown file back to <= its baseline row and/or restores the
   baseline row to its merge-base value. The forward fix must still satisfy rule 2
   (no listed-file growth) and rule 6 (no row raise).
3. **Never raise baseline rows in a PR.** Raising a row fails rule 6 by design.
   The baseline only moves **down** (or is removed when a file drops below the
   ceiling) in the same PR that shrinks the file.
4. After recovery, re-run the classifier (below) to re-plan merge waves.

## 5. Merge-wave classifier

`scripts/classify-ratchet-prs.py` classifies open PRs against the canonical
ratchet rules (reused from `scripts/verify-source-size.py` via importlib, no
rule drift) and emits a deterministic merge-wave order.

Classifications:
- **clean** — touches no listed files, or shrinks a listed file and lowers its
  baseline row identically.
- **listed-growth** — grows one or more baseline files; reports exact per-file
  deltas and total net listed growth.
- **unlowered-shrink** — shrinks a listed file without lowering its baseline row
  (rule 7).
- **new-oversize** — adds an unlisted measured source file >= 3,000 lines (rule 1).

Wave ordering is deterministic: clean first, then listed-growth by smallest blast
radius (net listed growth, then file count), then others; stack edges are honored
so a base PR precedes a stacked PR (`depends_on` from commit-SHA containment).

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
`number` and `head_sha` or `head_ref` resolvable in the local repo; `commits`
(SHA list) enables stack detection. The command reads PR trees via
`git ls-tree`/`git show` — no checkout.

### Live GitHub mode

```sh
python3 -I scripts/classify-ratchet-prs.py \
  --repo Cognilogical/NeuroStrata \
  --baseline docs/features-api/source-size-baseline.tsv \
  --base-ref origin/main \
  --format markdown
```

Uses `gh pr list` / `gh pr view --json commits,...` to gather open PRs, ensures
head commits are available locally (`git fetch origin pull/<n>/head` when
needed), then classifies. Fails closed (exit 2) on missing/malformed data.

### Exit codes

- `0` — valid report emitted (json or markdown).
- `2` — fail-closed error (invalid baseline, missing repo/ref, malformed PR JSON,
  missing gh, unreadable git object). No report is trusted on exit 2.

## 6. Steward checklist (per merge wave)

1. Run the classifier (live mode) and capture the markdown report.
2. Merge **clean** PRs first (serial, rebase each onto current `main`).
3. For **listed-growth** PRs, require the author to shrink or split (Path A)
   until net listed growth is 0, or apply Path B owner exception (no row raise).
4. For **unlowered-shrink** PRs, require the baseline row be lowered in the same
   PR.
5. For **new-oversize** PRs, require split below ceiling or an explicit baseline
   entry only as part of the ratchet's governed baseline (never a fresh row above
   ceiling without steward plan).
6. Re-run `python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref origin/main`
   before pushing/merging.
7. Re-run the classifier after each landed wave; stack edges (`depends_on`) are
   re-evaluated from current heads.
