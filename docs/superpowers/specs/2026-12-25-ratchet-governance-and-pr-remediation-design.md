# Ratchet governance and PR remediation

Status: M0–M3 merged and M2 live ruleset applied. M0 (#1022, `79b65d18`)
promoted the ratchet to a dedicated `source-size-ratchet` job; M1 (#1020,
`c49e42f1`) wired it into `test (ubuntu)`; M2 live ruleset `16846790` applied
and verified (`--live-check` ok); M3 (#1023, `138bb6e6`) added the PR
classifier and steward playbook. #956 merged at `69a69f56`. M5 (this change)
adds the classifier self-test CI step, hardens wiring tests against #1022 P3
bypasses, fixes the #1023 P3 stale-rename wave-order bug, and refreshes this
spec. Implements rule `c4ffb8ac` (a ruleset exit must be a measurable predicate
on the API), rule `17664af6` (CI trust is a property of configuration files, not
of a passing run), and rule `f821beb2` (governance first: ruleset hardening +
gate-receipt). Tracking tasks: `neurostrata-ac7l` (M0), `neurostrata-thym` (M1);
epic `neurostrata-u4jh`.

## 1. Verified live state (ground truth on `main` @ `69a69f56`, snapshot 2026-12-25)

- PR #1017 merged at `d04883be`; #1022 at `79b65d18`; #1023 at `138bb6e6`;
  #1020 at `c49e42f1`; #956 at `69a69f56`. `scripts/verify-source-size.py`,
  `scripts/test_verify_source_size.py`, `scripts/classify-ratchet-prs.py`,
  `scripts/test_classify_ratchet_prs.py`,
  `docs/features-api/source-size-baseline.tsv`, and
  `docs/superpowers/specs/2026-12-25-source-size-ratchet-design.md` all exist
  on `main`.
- `.github/workflows/ci.yml` runs the `Source size ratchet*` steps inside the
  dedicated top-level `source-size-ratchet` job (M0, #1022). The `test (ubuntu)`
  aggregator has `needs: [..., source-size-ratchet]` (M1, #1020).
- Ruleset `16846790` on `Cognilogical/NeuroStrata` requires `build (ubuntu-latest)`,
  `test (ubuntu)`, `gate-receipt`, and `source-size-ratchet` as status checks
  (M2 live apply, verified via `enforce-main-ruleset.sh --live-check`).

## 2. Dedicated `source-size-ratchet` CI job contract

The ratchet is promoted from three steps inside `scripts (ubuntu)` to its own
top-level job, giving ~15s isolated feedback and an explicit ruleset check
context. The contract:

- **Job id:** `source-size-ratchet` (top-level, sibling of `scripts`).
- **Job name:** `source-size-ratchet` (this exact string becomes the ruleset
  check context).
- **Checkout:** `actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1`
  with `fetch-depth: 0` (the merge base with the base ref must always exist).
- **Steps (exactly four, in order):**
  1. `Source size ratchet self-test` — `python3 -I scripts/test_verify_source_size.py`
  2. `Source size ratchet classifier self-test` — `python3 -I scripts/classify-ratchet-prs.py --self-test`
  3. `Source size ratchet check` (PR only, `if: github.event_name == 'pull_request'`)
     — passes `BASE_REF: ${{ github.event.pull_request.base.ref }}` via step `env:`, then
     `python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref "origin/$BASE_REF"`
  4. `Source size ratchet check (no base)` (non-PR, `if: github.event_name != 'pull_request'`)
     — `python3 -I scripts/verify-source-size.py --root . --baseline docs/features-api/source-size-baseline.tsv`
- **No `continue-on-error: true`** anywhere in the job. The ratchet is a hard gate.
- **Removed from `scripts:`** — the three `Source size ratchet*` steps are deleted
  from the `scripts (ubuntu)` job. They are not duplicated.
- **Wired into `test (ubuntu)`:** `source-size-ratchet` is added to `test.needs`,
  `SOURCE_SIZE_RATCHET: ${{ needs['source-size-ratchet'].result }}` is added to the
  verification step's `env:`, and `"source-size-ratchet=$SOURCE_SIZE_RATCHET"` is
  added to the result-check loop. This guarantees zero enforcement gap during the
  M2 ruleset cutover: `test (ubuntu)` fails if `source-size-ratchet` fails, even
  before the ruleset requires the new context directly.

### Invariants that must not change

- `Swatinem/rust-cache` pin count stays at 5.
- `actions/cache` pin count stays at 5.
- `continue-on-error: true` count stays at 1 (only on the `platform_tests` step
  in `test-report`).
- Store-split steps in `scripts:` are untouched.

## 3. Ruleset `16846790` contract

- **Spec file:** `scripts/main-ruleset.json` — add
  `{"context": "source-size-ratchet"}` to `required_status_checks`.
- **Enforcer:** `scripts/enforce-main-ruleset.sh` — add `"source-size-ratchet"`
  to the `for required_ctx in ...` loop so `--spec-check`, `--fixture`, and
  `--live-check` all validate its presence.
- **Self-test:** `scripts/test-main-ruleset.sh` — add a negative fixture
  `missing-source-size-ratchet-check` asserting that a ruleset missing the
  `source-size-ratchet` context is rejected.
- **M2 live `--apply` completed.** The live ruleset `16846790` was updated by
  the owner and verified via `enforce-main-ruleset.sh --live-check` (ok). The
  `test (ubuntu)` wiring (section 2) remains as defense-in-depth.

## 4. Classifier and Baseline Steward / `main`-red Recovery Playbook

- **Classifier:** `scripts/classify-ratchet-prs.py` (M3, separate change) will
  classify open PRs by ratchet impact (listed-growth, new-oversize, clean). Its
  contract is defined here so M0+M1 can land without it; the eval harness
  auto-detects its presence.
- **Baseline Steward recovery playbook** for a `main`-red state (the ratchet
  fails on `main` after a merge):
  1. **Revert the offending merge** — the fastest path to green. The revert PR
     removes the growth that tripped the ratchet.
  2. **Forward-fix shrink** — a follow-up PR shrinks the offending file below
     its baseline row and lowers the row in the same PR (rule 7).
  3. **Never raise a baseline row in a PR.** Rule 6 blocks it in `ci` mode; a
     raised row fails CI by design and lands only with maintainer approval
     (the layout document's sanctioned exception, judged by reviewers).

## 5. Path A extraction contract for the 7 listed-growth open PRs

PR table snapshot date: **2026-12-25** (against `main` @ `69a69f56`). This
table is a point-in-time snapshot and will go stale as PRs merge; re-run the
classifier for current state.

The following open PRs have listed-growth violations and need extraction or
shrink before they can merge cleanly under the dedicated job:

| PR | State | Notes |
|----|-------|-------|
| #956 | open, failing | 4 listed files with growth |
| #1005 | open | listed-growth |
| #1001 | open | listed-growth |
| #999 → #1006 | stacked | #999 grows listed files; #1006 stacks on it |
| #1008 | open | listed-growth |
| #950 | draft | unblocked by #1000 at `d0426e33` |

"Path A extraction" means: split the growth out of the listed file into a new
file (which starts under the ceiling), or shrink the listed file and lower its
baseline row in the same PR. The classifier (section 4) automates the
detection; the extraction itself is a per-PR human decision.

## 6. Eval harness contract

`scripts/eval-ratchet-governance.sh` is the executable spec. It is a manual,
re-runnable acceptance harness — it is NOT auto-invoked by CI. CI enforces the
contract through the dedicated `source-size-ratchet` job and the `test (ubuntu)`
`needs:` wiring (section 2); this script is run by hand (or by a reviewer) to
verify the full governance contract end-to-end, including the ruleset spec and
the live `verify-source-size.py ci` check against `origin/main`. It checks:

1. `.github/workflows/ci.yml` defines a top-level `source-size-ratchet:` job with
   `name: source-size-ratchet`, `fetch-depth: 0`, the self-test step, the PR `ci`
   check, the push no-base check, no `continue-on-error: true`, and the job is
   NOT duplicated inside `scripts:`.
2. `test:` job has `source-size-ratchet` in `needs:`, the `SOURCE_SIZE_RATCHET`
   env var, and the loop entry.
3. `scripts/main-ruleset.json` requires `source-size-ratchet`.
4. `scripts/enforce-main-ruleset.sh --spec-check` passes, and fails when
   `source-size-ratchet` is removed from a temp copy.
5. Runs the full self-test suite: `test_verify_source_size.py`,
   `test-main-ruleset.sh`, `test-staged-quality.sh`, `test-verify-store-split.sh`,
   and the live `verify-source-size.py ci` check against `origin/main`.
6. Supports `--with-classifier` (or auto-detects `scripts/classify-ratchet-prs.py`)
   so M0+M1 passes cleanly without M3 and M5 checks everything end-to-end.

## 7. Files allowed to change in this pull request

- `docs/superpowers/specs/2026-12-25-ratchet-governance-and-pr-remediation-design.md` (new, this document)
- `scripts/eval-ratchet-governance.sh` (new, eval harness)
- `.github/workflows/ci.yml` (new `source-size-ratchet` job; remove ratchet steps from `scripts:`; wire into `test:`)
- `scripts/main-ruleset.json` (add `source-size-ratchet` context)
- `scripts/enforce-main-ruleset.sh` (add to required-contexts loop)
- `scripts/test-main-ruleset.sh` (add negative fixture)
- `scripts/test_verify_source_size.py` (add workflow-wiring unit test)
- `docs/superpowers/specs/2026-12-25-source-size-ratchet-design.md` (update sections 2, 7, 9)

No other file changes.

## 8. Acceptance

1. `bash scripts/eval-ratchet-governance.sh` exits 0.
2. `python3 -I scripts/test_verify_source_size.py` — all fixtures pass, including
   the new `test_ci_workflow_has_dedicated_source_size_ratchet_job`.
3. `bash scripts/test-main-ruleset.sh` — all checks pass, including the new
   `missing-source-size-ratchet-check` negative fixture.
4. `bash scripts/enforce-main-ruleset.sh --spec-check` — passes.
5. `python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref origin/main` — passes.
6. `git diff --check` clean; `git stash list` empty.

## 9. Rollback

Revert the pull request. The dedicated job disappears, the ratchet steps
return to `scripts (ubuntu)` (from git history), the ruleset spec reverts, and
the `test (ubuntu)` wiring reverts. No data is migrated. The live ruleset
`16846790` was applied under M2 and is reverted separately by the owner.
