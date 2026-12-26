# Ratchet governance and PR remediation

Status: M0–M5 merged and M2 live ruleset applied. PR #1022 (`79b65d18`) landed
BOTH M0 (dedicated `source-size-ratchet` job, spec, eval harness) AND M1
(`test (ubuntu)` `needs:` wiring + ruleset `16846790` spec/enforcer/tests).
M2 applied live ruleset `16846790` (`--live-check` ok). M3 (PR #1023,
`138bb6e6`) added the classifier + steward playbook. M4 Wave 1 (PR #956,
`69a69f56`) merged. M5 (PR #1026, `18a063a4`) merged on `main`: wires the
unconditional classifier `--self-test` step, hardens `continue-on-error` key
rejection and classifier `if:` enforcement, and adds `stale_moved_paths`
detection. This follow-up branch
(`ci/harden-ratchet-wiring-and-split-detection`) adds `shell: bash` enforcement
across all 4 run steps, `defaults:` and YAML indirection rejection, exact
2-`if:` / 4-`shell:` / 4-`run:` invariants (including flow-YAML and
dash-prefixed keys and non-truncating job extraction), `stale_removed_row_paths`
split detection, and the §5 batch-2 snapshot clarification. Implements rule
`c4ffb8ac` (a ruleset exit must be a measurable predicate on the API), rule
`17664af6` (CI trust is a property of configuration files, not of a passing
run), and rule `f821beb2` (governance first: ruleset hardening + gate-receipt).
Tracking tasks: `neurostrata-ac7l` (M0), `neurostrata-thym` (M1); epic
`neurostrata-u4jh`.

## 1. Verified live state (ground truth on `main` @ `69a69f56`, snapshot 2026-12-25)

- PR #1017 merged at `d04883be`; #1022 at `79b65d18` (M0+M1); #1023 at
  `138bb6e6` (M3); #956 at `69a69f56` (M4 Wave 1). `scripts/verify-source-size.py`,
  `scripts/test_verify_source_size.py`, `scripts/classify-ratchet-prs.py`,
  `scripts/test_classify_ratchet_prs.py`,
  `docs/features-api/source-size-baseline.tsv`, and
  `docs/superpowers/specs/2026-12-25-source-size-ratchet-design.md` all exist
  on `main`.
- `.github/workflows/ci.yml` runs the `Source size ratchet*` steps inside the
  dedicated top-level `source-size-ratchet` job (M0, #1022). The `test (ubuntu)`
  aggregator has `needs: [..., source-size-ratchet]` (M1, #1022).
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
- **No `continue-on-error` key anywhere in the job (quoted, spaced, or flow YAML
  included).** The ratchet is a hard gate. The classifier self-test step is
  unconditional (no `if:` guard).
- **Every run step uses `shell: bash`** — exactly 4 `shell: bash` lines, one per
  run step. No `shell: "true {0}"` replacement, duplicate, or quoted/flow variant.
- **No `defaults:` key on the job** (plain, quoted, spaced, or flow YAML) — a
  job-level `defaults: run: shell:` would silently bypass every step's shell.
- **Only the 2 expected `if:` guards** — `if: github.event_name == 'pull_request'`
  on the PR check step and `if: github.event_name != 'pull_request'` on the
  no-base check step. No `if:` on the job, on Checkout, or on either self-test
  step.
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

- **Classifier:** `scripts/classify-ratchet-prs.py` (merged in M3, #1023)
  classifies open PRs by ratchet impact (listed-growth, new-oversize, clean).
  The eval harness auto-detects its presence.
- **Baseline Steward recovery playbook** for a `main`-red state (the ratchet
  fails on `main` after a merge):
  1. **Revert the offending merge** — the fastest path to green. The revert PR
     removes the growth that tripped the ratchet.
  2. **Forward-fix shrink** — a follow-up PR shrinks the offending file below
     its baseline row and lowers the row in the same PR (rule 7).
  3. **Never raise a baseline row in a PR.** Rule 6 blocks it in `ci` mode; a
     raised row fails CI by design and lands only with maintainer approval
     (the layout document's sanctioned exception, judged by reviewers).

## 5. Historical remediation record (as of `main` @ `69a69f56`)

Snapshot date: **2026-12-25**. This is a historical record, not live state —
run `scripts/classify-ratchet-prs.py` for current PR classifications.

- **M4 Wave 1 (merged on `main`):** PR #956 merged at `69a69f56`, remediating its 4 listed files with growth.
- **Batch 2 (remediated on their PR branches, not yet merged as of `69a69f56`):** PRs #999, #1001, #1005, #1008, #1006, and #950 were remediated on their branches to zero net listed growth (via Path A extraction or shrink-and-lower).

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
   `name: source-size-ratchet`, `fetch-depth: 0`, the self-test step, the
   unconditional classifier `--self-test` step (no `if:`), the PR `ci` check,
   the push no-base check, no `continue-on-error` key anywhere (quoted, spaced,
   or flow YAML included), no `defaults:` key, exactly 4 `shell: bash` lines
   (one per run step), exactly the 2 expected `if:` guards, and the job is NOT
   duplicated inside `scripts:`. The `ratchet_block` extraction stops ONLY at
   the next top-level job header (not on 2-space `#` comments), while comment
   lines are stripped before key checks.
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

## 7. File scope

### M0+M1 (PR #1022, `79b65d18`) — already merged

- `docs/superpowers/specs/2026-12-25-ratchet-governance-and-pr-remediation-design.md` (new, this document)
- `scripts/eval-ratchet-governance.sh` (new, eval harness)
- `.github/workflows/ci.yml` (new `source-size-ratchet` job; remove ratchet steps from `scripts:`; wire into `test:`)
- `scripts/main-ruleset.json` (add `source-size-ratchet` context)
- `scripts/enforce-main-ruleset.sh` (add to required-contexts loop)
- `scripts/test-main-ruleset.sh` (add negative fixture)
- `scripts/test_verify_source_size.py` (add workflow-wiring unit test)
- `docs/superpowers/specs/2026-12-25-source-size-ratchet-design.md` (update sections 2, 7, 9)

### M5 (PR #1026, `18a063a4`, merged on `main`) — 7 files

- `.github/workflows/ci.yml` (added the unconditional classifier `--self-test` step with `shell: bash`)
- `scripts/eval-ratchet-governance.sh` (classifier self-test step checks: exact run line, `shell: bash`, no `if:`; hardened `continue-on-error` key rejection via unanchored grep catching quoted/spaced/flow-YAML forms; dropped `| head -60` truncation from `ratchet_block` and `test:` block extraction)
- `scripts/test_verify_source_size.py` (shared production assertion helpers `_assert_no_continue_on_error_key` and `_assert_classifier_step_valid`; `_mutant_text` helper; mutant-regression test `test_ci_workflow_rejects_continue_on_error_and_if_mutants` wiring mutant rejection through the same production assertions)
- `scripts/classify-ratchet-prs.py` (stale-rename wave-order fix: `stale_moved_paths` detection for measured files present at merge base but moved, renamed, or deleted on base)
- `scripts/test_classify_ratchet_prs.py` (stale-rename tests with controls: edited-renamed, deleted-renamed, untouched-deleted, brand-new-file, non-measured-renamed)
- `docs/features-api/source-size-ratchet-steward-playbook.md` (stale base path rule for absent-on-base files + controls)
- `docs/superpowers/specs/2026-12-25-ratchet-governance-and-pr-remediation-design.md` (this refresh)

### Follow-up branch (`ci/harden-ratchet-wiring-and-split-detection`) — 6 files

Static-audit hardenings and split-removed-row detection closing the #1026
follow-up findings:

- `scripts/test_verify_source_size.py` (`_extract_job_block` non-truncation: stops only at the next top-level job key, never at a 2-space `#` comment; `_non_comment_lines` comment-stripping helper; `_replace_in_step` and `_remove_line_in_step` mutant-construction helpers; `_assert_no_defaults_key` rejecting any `defaults:` key; `_assert_no_yaml_indirection` rejecting explicit keys, anchors, aliases, tags, and merge keys; `_assert_only_expected_if_keys` enforcing exactly the 2 expected `if:` guards; `_assert_all_run_steps_use_bash_shell` enforcing exact 4 `shell: bash` / 4 `run:` lines; flow-YAML mid-line key and dash-prefixed sequence-item key detection via `re.search`; mutant-regression tests `test_ci_workflow_rejects_shell_defaults_and_if_mutants`, `test_ci_workflow_rejects_yaml_indirection_flow_key_and_duplicate_run_mutants`, and `test_ci_workflow_rejects_inner_comment_truncation_mutants`)
- `scripts/eval-ratchet-governance.sh` (non-truncating `awk` job-block extraction stopping only at the next top-level job key; bash mirrors for `defaults:` rejection, YAML indirection rejection, exact `if:`/`shell:`/`run:` key invariants, and dash-prefixed sequence-item key detection; `grep -qxF`/`grep -nxF` whole-line exactness in `assert_if_before_run`)
- `scripts/classify-ratchet-prs.py` (split-removed-row detection: `stale_removed_row_paths` for files whose merge-base baseline row was removed on base with differing blobs)
- `scripts/test_classify_ratchet_prs.py` (`_run_single_pr` helper; isolated per-subtest repo directories eliminating fixture leak; split-removed-row tests with controls, including a test case pinning pre-existing `new-oversize` precedence when projected size >= 3000 lines with no baseline row)
- `docs/features-api/source-size-ratchet-steward-playbook.md` (§6 removed-row classification wording updated)
- `docs/superpowers/specs/2026-12-25-ratchet-governance-and-pr-remediation-design.md` (Status, §5, §6, and §7 synced to ground truth)

No other file changes.

## 8. Acceptance

1. `bash scripts/eval-ratchet-governance.sh` exits 0.
2. `/bin/bash scripts/eval-ratchet-governance.sh --with-classifier` exits 0.
3. `python3 -I scripts/test_verify_source_size.py` — all fixtures pass, including
   `test_ci_workflow_has_dedicated_source_size_ratchet_job`,
   `test_ci_workflow_rejects_continue_on_error_and_if_mutants`, and
   `test_ci_workflow_rejects_shell_defaults_and_if_mutants`.
4. `python3 -I scripts/classify-ratchet-prs.py --self-test` — passes.
5. `python3 -I scripts/test_classify_ratchet_prs.py` — all fixtures pass, including
   `test_stale_pr_removed_row_on_base_reports_stale_base_path`.
6. `bash scripts/test-main-ruleset.sh` — all checks pass, including the new
   `missing-source-size-ratchet-check` negative fixture.
7. `bash scripts/enforce-main-ruleset.sh --spec-check` — passes.
8. `python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref origin/main` — passes.
9. `shellcheck scripts/eval-ratchet-governance.sh` — clean.
10. `git diff --check` clean; `git stash list` empty.

## 9. Rollback

Revert the pull request. The dedicated job disappears, the ratchet steps
return to `scripts (ubuntu)` (from git history), the ruleset spec reverts, and
the `test (ubuntu)` wiring reverts. No data is migrated. The live ruleset
`16846790` was applied under M2 and is reverted separately by the owner.
