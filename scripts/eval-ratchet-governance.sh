#!/usr/bin/env bash
# Eval harness for the source-size-ratchet governance promotion
# (docs/superpowers/specs/2026-12-25-ratchet-governance-and-pr-remediation-design.md).
#
# Checks the dedicated `source-size-ratchet` CI job contract, the ruleset spec,
# and runs the full self-test suite. Exit 0 = all green, 1 = any failure.
#
# Usage:
#   bash scripts/eval-ratchet-governance.sh [--with-classifier]

set -euo pipefail

ROOT="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
cd "$ROOT"

WITH_CLASSIFIER=0
for arg in "$@"; do
  case "$arg" in
    --with-classifier) WITH_CLASSIFIER=1 ;;
    *) echo "error: unknown argument '$arg'" >&2; exit 2 ;;
  esac
done

# Auto-detect the classifier if it exists and --with-classifier was not passed.
if [ "$WITH_CLASSIFIER" -eq 0 ] && [ -f "$ROOT/scripts/classify-ratchet-prs.py" ]; then
  WITH_CLASSIFIER=1
fi

FAILURES=()

fail() {
  FAILURES+=("$1")
  echo "FAIL: $1" >&2
}

pass() {
  echo "ok: $1"
}

# Extract a step block from a job block by its exact `      - name: <step>` line.
extract_step() {
  local block="$1" step_name="$2"
  awk -v target="      - name: $step_name" '
    $0 == target {f=1; print; next}
    f && /^      - name:/ {exit}
    f {print}
  ' <<< "$block"
}

# Assert the exact `if:` guard line exists in a step block and precedes the run line.
# Use exact whole-line match (-x) so a substring or mid-line match fails.
assert_if_before_run() {
  local step_block="$1" if_line="$2" run_substr="$3" label="$4"
  if ! grep -qxF "$if_line" <<< "$step_block"; then
    fail "$label missing exact guard line: ${if_line#"${if_line%%[![:space:]]*}"}"
    return
  fi
  local if_line_no run_line_no
  if_line_no=$(grep -nxF "$if_line" <<< "$step_block" | head -1 | cut -d: -f1)
  run_line_no=$(grep -nF "$run_substr" <<< "$step_block" | head -1 | cut -d: -f1)
  if [ -z "$run_line_no" ]; then
    fail "$label missing run line containing: $run_substr"
    return
  fi
  if [ "$if_line_no" -ge "$run_line_no" ]; then
    fail "$label: if: guard must precede the run: line"
    return
  fi
  pass "$label: exact if: guard precedes run: line"
}

WORKFLOW="$ROOT/.github/workflows/ci.yml"
RULESET="$ROOT/scripts/main-ruleset.json"
ENFORCER="$ROOT/scripts/enforce-main-ruleset.sh"
BASE_REF="${MAIN_BASE_REF:-main}"

# ---------------------------------------------------------------------------
# 1. ci.yml: dedicated top-level source-size-ratchet job
# ---------------------------------------------------------------------------

if [ ! -f "$WORKFLOW" ]; then
  fail "ci.yml not found at $WORKFLOW"
else
  # Top-level job block: `  source-size-ratchet:` at 2-space indent under `jobs:`
  if ! grep -qE '^  source-size-ratchet:' "$WORKFLOW"; then
    fail "ci.yml: no top-level 'source-size-ratchet:' job found"
  else
    pass "ci.yml: top-level source-size-ratchet: job exists"
  fi

  # Job name must be exactly `source-size-ratchet` (becomes the ruleset context)
  if ! grep -qE '^    name: source-size-ratchet$' "$WORKFLOW"; then
    fail "ci.yml: source-size-ratchet job missing 'name: source-size-ratchet'"
  else
    pass "ci.yml: job name is source-size-ratchet"
  fi

  # Extract the source-size-ratchet job block; stop ONLY at the next top-level
  # job key (2-space-indented `key:`), never at a 2-space `#` comment inside
  # the job — such a comment must not truncate the block and hide bypass keys.
  # Comment lines are stripped later via ratchet_non_comment before key checks.
  ratchet_block=$(awk '/^  source-size-ratchet:/{found=1; print; next} found && /^  [a-zA-Z0-9_-]+:/{exit} found{print}' "$WORKFLOW")

  # Non-comment lines of the ratchet block (comment lines cannot carry keys).
  ratchet_non_comment=$(grep -vE '^[[:space:]]*#' <<< "$ratchet_block" || true)

  # fetch-depth: 0 in the new job's checkout
  if ! grep -q 'fetch-depth: 0' <<< "$ratchet_block"; then
    fail "ci.yml: source-size-ratchet job missing 'fetch-depth: 0'"
  else
    pass "ci.yml: fetch-depth: 0 present in source-size-ratchet job"
  fi

  # SHA-pinned checkout
  if ! grep -q 'actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1' <<< "$ratchet_block"; then
    fail "ci.yml: source-size-ratchet job missing SHA-pinned actions/checkout"
  else
    pass "ci.yml: SHA-pinned checkout in source-size-ratchet job"
  fi

  # Self-test step
  if ! grep -q 'python3 -I scripts/test_verify_source_size.py' <<< "$ratchet_block"; then
    fail "ci.yml: source-size-ratchet job missing self-test step"
  else
    pass "ci.yml: self-test step present"
  fi

  # Classifier self-test step: exact step name + exact anchored run line
  classifier_step=$(extract_step "$ratchet_block" "Source size ratchet classifier self-test")
  if [ -z "$classifier_step" ]; then
    fail "ci.yml: could not extract 'Source size ratchet classifier self-test' step"
  else
    if ! grep -qE '^        run: python3 -I scripts/classify-ratchet-prs\.py --self-test$' <<< "$classifier_step"; then
      fail "ci.yml: classifier self-test step missing exact anchored run line"
    else
      pass "ci.yml: classifier self-test step has exact anchored run line"
    fi
    if ! grep -qE '^        shell: bash$' <<< "$classifier_step"; then
      fail "ci.yml: classifier self-test step missing 'shell: bash'"
    else
      pass "ci.yml: classifier self-test step has shell: bash"
    fi
    if grep -qE '^[[:space:]]*(-[[:space:]]+)?["'\'']?if["'\'']?[[:space:]]*:' <<< "$classifier_step"; then
      fail "ci.yml: classifier self-test step must be unconditional (no if:)"
    else
      pass "ci.yml: classifier self-test step is unconditional (no if:)"
    fi
  fi

  # Each of the 4 run: lines in source-size-ratchet must match exactly,
  # anchored at end-of-line, so appending `|| true` or any other bypass
  # fails. See #1022.
  # shellcheck disable=SC2016  # literal YAML regex contains $BASE_REF
  run_line_checks=(
    '^        run: python3 -I scripts/test_verify_source_size\.py$'
    '^        run: python3 -I scripts/classify-ratchet-prs\.py --self-test$'
    '^        run: python3 -I scripts/verify-source-size\.py ci --root \. --baseline docs/features-api/source-size-baseline\.tsv --base-ref "origin/\$BASE_REF"$'
    '^        run: python3 -I scripts/verify-source-size\.py --root \. --baseline docs/features-api/source-size-baseline\.tsv$'
  )
  for pattern in "${run_line_checks[@]}"; do
    if ! grep -qE "$pattern" <<< "$ratchet_block"; then
      fail "ci.yml: source-size-ratchet job missing exact anchored run line: $pattern"
    else
      pass "ci.yml: anchored run line present: $pattern"
    fi
  done

  # PR ci check step: exact if: guard before run:, env BASE_REF, "origin/$BASE_REF"
  pr_check_step=$(extract_step "$ratchet_block" "Source size ratchet check")
  if [ -z "$pr_check_step" ]; then
    fail "ci.yml: could not extract 'Source size ratchet check' step"
  else
    assert_if_before_run "$pr_check_step" \
      "        if: github.event_name == 'pull_request'" \
      "verify-source-size.py ci" \
      "ci.yml: PR check step"

    # shellcheck disable=SC2016  # literal YAML text contains ${{ ... }}
    if ! grep -qF 'BASE_REF: ${{ github.event.pull_request.base.ref }}' <<< "$pr_check_step"; then
      fail "ci.yml: PR check step missing BASE_REF env var"
    else
      pass "ci.yml: PR check step has BASE_REF env var"
    fi

    # shellcheck disable=SC2016  # literal YAML text contains $BASE_REF
    if ! grep -qF -- '--base-ref "origin/$BASE_REF"' <<< "$pr_check_step"; then
      fail "ci.yml: PR check step must use --base-ref \"origin/\$BASE_REF\""
    else
      pass "ci.yml: PR check step uses --base-ref \"origin/\$BASE_REF\""
    fi

    if ! grep -qE '^        shell: bash$' <<< "$pr_check_step"; then
      fail "ci.yml: PR check step missing 'shell: bash'"
    else
      pass "ci.yml: PR check step has shell: bash"
    fi
  fi

  # Push no-base step: exact if: guard before run:, escaped-dot regex
  no_base_step=$(extract_step "$ratchet_block" "Source size ratchet check (no base)")
  if [ -z "$no_base_step" ]; then
    fail "ci.yml: could not extract 'Source size ratchet check (no base)' step"
  else
    assert_if_before_run "$no_base_step" \
      "        if: github.event_name != 'pull_request'" \
      "verify-source-size.py --root" \
      "ci.yml: no-base step"

    if ! grep -q 'verify-source-size.py --root \. --baseline docs/features-api/source-size-baseline\.tsv$' <<< "$no_base_step"; then
      fail "ci.yml: source-size-ratchet job missing push no-base check"
    else
      pass "ci.yml: push no-base check present"
    fi

    if ! grep -qE '^        shell: bash$' <<< "$no_base_step"; then
      fail "ci.yml: no-base step missing 'shell: bash'"
    else
      pass "ci.yml: no-base step has shell: bash"
    fi
  fi

  # Reject ANY continue-on-error key in the ratchet job — quoted, spaced, or
  # flow YAML included — so `"continue-on-error": true`,
  # `continue-on-error : true`, `{ name: x, continue-on-error: true }`, or
  # `continue-on-error: ${{ true }}` all fail. See #1022.
  if grep -qE "continue-on-error[\"']?[[:space:]]*:" <<< "$ratchet_block"; then
    fail "ci.yml: source-size-ratchet job must NOT have any continue-on-error key"
  else
    pass "ci.yml: no continue-on-error key in source-size-ratchet job"
  fi

  # Reject ANY defaults: key in the ratchet job (plain, quoted, spaced, flow
  # YAML, or dash-prefixed sequence-item) — a job-level `defaults: run:
  # shell: "true {0}"` would silently bypass every step's shell. See #1026.
  if grep -qE '(^[[:space:]]*-[[:space:]]+|^|[{,])[[:space:]]*["'\'']?defaults["'\'']?[[:space:]]*:' <<< "$ratchet_non_comment"; then
    fail "ci.yml: source-size-ratchet job must NOT have any defaults: key"
  else
    pass "ci.yml: no defaults: key in source-size-ratchet job"
  fi

  # Reject YAML indirection — explicit keys (`? key` / `: value`), anchors
  # (`&a`), aliases (`*a`), tags (`!str`), and merge keys (`<<:`). Must NOT
  # false-match `!=` in `github.event_name != 'pull_request'`.
  if grep -qE '(^[[:space:]]*(\?([[:space:]]|$)|:([[:space:]]|$)|<<[[:space:]]*:)|(^|[[:space:],{])([&*][A-Za-z0-9_-]+|![A-Za-z0-9_!<>-]+))' <<< "$ratchet_non_comment"; then
    fail "ci.yml: source-size-ratchet job must NOT contain YAML indirection (explicit keys, anchors, aliases, tags, or merge keys)"
  else
    pass "ci.yml: no YAML indirection in source-size-ratchet job"
  fi

  # The only if: key lines allowed are the two expected event guards. Any
  # extra if: (on the job, on Checkout, on a self-test step, a duplicate, or
  # a dash-prefixed sequence-item key) fails. See #1026.
  if_lines=$(grep -E '(^[[:space:]]*-[[:space:]]+|^|[{,])[[:space:]]*["'\'']?if["'\'']?[[:space:]]*:' <<< "$ratchet_non_comment" || true)
  expected_if_lines="        if: github.event_name == 'pull_request'
        if: github.event_name != 'pull_request'"
  if [ "$if_lines" != "$expected_if_lines" ]; then
    fail "ci.yml: source-size-ratchet job must have exactly the 2 expected if: guards; got: $(echo "$if_lines" | tr '\n' '|')"
  else
    pass "ci.yml: exactly the 2 expected if: guards present"
  fi

  # Every shell: key line must be exactly `        shell: bash` (4
  # occurrences). A `shell: "true {0}"` replacement, duplicate, quoted/flow
  # variant, or dash-prefixed sequence-item key fails. See #1026.
  shell_lines=$(grep -E '(^[[:space:]]*-[[:space:]]+|^|[{,])[[:space:]]*["'\'']?shell["'\'']?[[:space:]]*:' <<< "$ratchet_non_comment" || true)
  expected_shell_lines="        shell: bash
        shell: bash
        shell: bash
        shell: bash"
  if [ "$shell_lines" != "$expected_shell_lines" ]; then
    fail "ci.yml: source-size-ratchet job must have exactly 4 '        shell: bash' lines; got: $(echo "$shell_lines" | tr '\n' '|')"
  else
    pass "ci.yml: exactly 4 'shell: bash' lines present"
  fi

  # Enforce exactly the 4 expected run: key lines, in order. A duplicate
  # `run: true`, any extra/missing run: key, or a dash-prefixed
  # sequence-item key fails.
  run_key_lines=$(grep -E '(^[[:space:]]*-[[:space:]]+|^|[{,])[[:space:]]*["'\'']?run["'\'']?[[:space:]]*:' <<< "$ratchet_non_comment" || true)
  # shellcheck disable=SC2016  # literal YAML text contains $BASE_REF
  expected_run_key_lines='        run: python3 -I scripts/test_verify_source_size.py
        run: python3 -I scripts/classify-ratchet-prs.py --self-test
        run: python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref "origin/$BASE_REF"
        run: python3 -I scripts/verify-source-size.py --root . --baseline docs/features-api/source-size-baseline.tsv'
  if [ "$run_key_lines" != "$expected_run_key_lines" ]; then
    fail "ci.yml: source-size-ratchet job must have exactly the 4 expected run: lines; got: $(echo "$run_key_lines" | tr '\n' '|')"
  else
    pass "ci.yml: exactly the 4 expected run: lines present"
  fi

  # The self-test step must carry `shell: bash`, its exact anchored run:
  # line, and zero if: keys (it must be unconditional). See #1026.
  self_test_step=$(extract_step "$ratchet_block" "Source size ratchet self-test")
  if [ -z "$self_test_step" ]; then
    fail "ci.yml: could not extract 'Source size ratchet self-test' step"
  else
    if ! grep -qE '^        shell: bash$' <<< "$self_test_step"; then
      fail "ci.yml: self-test step missing 'shell: bash'"
    else
      pass "ci.yml: self-test step has shell: bash"
    fi
    if ! grep -qE '^        run: python3 -I scripts/test_verify_source_size\.py$' <<< "$self_test_step"; then
      fail "ci.yml: self-test step missing exact anchored run line"
    else
      pass "ci.yml: self-test step has exact anchored run line"
    fi
    if grep -qE '(^[[:space:]]*-[[:space:]]+|^|[{,])[[:space:]]*["'\'']?if["'\'']?[[:space:]]*:' <<< "$self_test_step"; then
      fail "ci.yml: self-test step must be unconditional (no if:)"
    else
      pass "ci.yml: self-test step is unconditional (no if:)"
    fi
  fi

  # Ratchet steps must NOT be inside the scripts: job
  scripts_block=$(awk '/^  scripts:/{found=1} found{print} found && /^  [a-z]/{if (!/scripts:/) exit}' "$WORKFLOW")
  if grep -q 'Source size ratchet' <<< "$scripts_block"; then
    fail "ci.yml: 'Source size ratchet' steps still present inside scripts: job (must be removed)"
  else
    pass "ci.yml: ratchet steps removed from scripts: job"
  fi

  # test: job needs source-size-ratchet — must be inside the needs: [...] list specifically
  test_block=$(awk '/^  test:/{found=1} found{print} found && /^  [a-z]/{if (!/test:/) exit}' "$WORKFLOW")
  needs_block=$(awk '/^    needs:/{f=1} f{print} f && /^      \]/{exit}' <<< "$test_block")
  if [ -z "$needs_block" ]; then
    fail "ci.yml: test: job has no extractable needs: [...] block"
  elif ! grep -q 'source-size-ratchet' <<< "$needs_block"; then
    fail "ci.yml: test: job needs: [...] list missing source-size-ratchet"
  else
    pass "ci.yml: test: job needs: [...] includes source-size-ratchet"
  fi

  # test: job env has SOURCE_SIZE_RATCHET
  if ! grep -qF "SOURCE_SIZE_RATCHET: \${{ needs['source-size-ratchet'].result }}" <<< "$test_block"; then
    fail "ci.yml: test: job missing SOURCE_SIZE_RATCHET env var"
  else
    pass "ci.yml: SOURCE_SIZE_RATCHET env var present in test: job"
  fi

  # test: job loop has the entry
  # shellcheck disable=SC2016  # literal YAML text contains $SOURCE_SIZE_RATCHET
  if ! grep -qF '"source-size-ratchet=$SOURCE_SIZE_RATCHET"' <<< "$test_block"; then
    fail "ci.yml: test: job verification loop missing source-size-ratchet entry"
  else
    pass "ci.yml: verification loop entry present in test: job"
  fi

  # Invariants: rust-cache count = 7 (per job), actions/cache count = 6 (per job), continue-on-error count = 1
  rust_cache_pin='Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0'
  rust_cache_count=$(grep -c "$rust_cache_pin" "$WORKFLOW" || true)
  if [ "$rust_cache_count" -ne 7 ]; then
    fail "ci.yml: expected 7 rust-cache pins, got $rust_cache_count"
  else
    pass "ci.yml: rust-cache pin count = 7"
  fi
  actual_rust_jobs=$(awk -v pat="$rust_cache_pin" '
    /^  [a-z][a-z0-9-]*:$/ { job = $1; sub(/:$/, "", job) }
    index($0, pat) { counts[job]++ }
    END { for (j in counts) print j ":" counts[j] }
  ' "$WORKFLOW" | LC_ALL=C sort)
  expected_rust_jobs=$(printf '%s\n' \
    'build-tests:1' \
    'build:1' \
    'capability-ledger-mutate:1' \
    'capability-ledger:1' \
    'macos-watcher:1' \
    'remediation-evals:1' \
    'test-report:1')
  if [ "$actual_rust_jobs" != "$expected_rust_jobs" ]; then
    fail "ci.yml: unexpected rust-cache placement: $actual_rust_jobs"
  else
    pass "ci.yml: rust-cache placement matches expected 7 jobs"
  fi

  actions_cache_pin='actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9'
  actions_cache_count=$(grep -c "$actions_cache_pin" "$WORKFLOW" || true)
  if [ "$actions_cache_count" -ne 6 ]; then
    fail "ci.yml: expected 6 actions/cache pins, got $actions_cache_count"
  else
    pass "ci.yml: actions/cache pin count = 6"
  fi
  actual_actions_jobs=$(awk -v pat="$actions_cache_pin" '
    /^  [a-z][a-z0-9-]*:$/ { job = $1; sub(/:$/, "", job) }
    index($0, pat) { counts[job]++ }
    END { for (j in counts) print j ":" counts[j] }
  ' "$WORKFLOW" | LC_ALL=C sort)
  expected_actions_jobs=$(printf '%s\n' \
    'formal:3' \
    'lean-parity:2' \
    'staged-production:1')
  if [ "$actual_actions_jobs" != "$expected_actions_jobs" ]; then
    fail "ci.yml: unexpected actions/cache placement: $actual_actions_jobs"
  else
    pass "ci.yml: actions/cache placement matches expected 3 jobs"
  fi

  coe_count=$(grep -c 'continue-on-error: true' "$WORKFLOW" || true)
  if [ "$coe_count" -ne 1 ]; then
    fail "ci.yml: expected exactly 1 continue-on-error: true, got $coe_count"
  else
    pass "ci.yml: continue-on-error: true count = 1"
  fi
fi

# ---------------------------------------------------------------------------
# 2. main-ruleset.json requires source-size-ratchet
# ---------------------------------------------------------------------------

if [ ! -f "$RULESET" ]; then
  fail "main-ruleset.json not found at $RULESET"
else
  if ! jq -e '.rules[] | select(.type == "required_status_checks") | .parameters.required_status_checks[] | select(.context == "source-size-ratchet")' "$RULESET" >/dev/null 2>&1; then
    fail "main-ruleset.json: required_status_checks missing 'source-size-ratchet' context"
  else
    pass "main-ruleset.json: requires source-size-ratchet"
  fi
fi

# ---------------------------------------------------------------------------
# 3. enforce-main-ruleset.sh --spec-check passes AND fails on temp copy without the context
# ---------------------------------------------------------------------------

if [ ! -f "$ENFORCER" ]; then
  fail "enforce-main-ruleset.sh not found at $ENFORCER"
else
  # spec-check must pass
  if bash "$ENFORCER" --spec-check >/dev/null 2>&1; then
    pass "enforce-main-ruleset.sh --spec-check passes"
  else
    fail "enforce-main-ruleset.sh --spec-check FAILS (expected pass)"
  fi

  # temp copy without source-size-ratchet must fail
  tmp_dir=$(mktemp -d)
  trap 'rm -rf "$tmp_dir"' EXIT
  jq '(.rules[] | select(.type == "required_status_checks") | .parameters.required_status_checks) |= map(select(.context != "source-size-ratchet"))' \
    "$RULESET" > "$tmp_dir/no-ratchet.json"
  if bash "$ENFORCER" --fixture "$tmp_dir/no-ratchet.json" >/dev/null 2>&1; then
    fail "enforce-main-ruleset.sh --fixture should FAIL on ruleset missing source-size-ratchet, but passed"
  else
    pass "enforce-main-ruleset.sh --fixture correctly rejects ruleset missing source-size-ratchet"
  fi
fi

# ---------------------------------------------------------------------------
# 4. Run the full self-test suite
# ---------------------------------------------------------------------------

echo "--- running self-test suite ---"

run_test() {
  local name="$1"; shift
  echo "--- $name ---"
  if "$@"; then
    pass "$name"
  else
    fail "$name (exit $?)"
  fi
}

run_test "test_verify_source_size.py" python3 -I scripts/test_verify_source_size.py
run_test "test-main-ruleset.sh" bash scripts/test-main-ruleset.sh
run_test "test-staged-quality.sh" bash scripts/test-staged-quality.sh
run_test "test-verify-store-split.sh" bash scripts/test-verify-store-split.sh
run_test "verify-source-size.py ci (live)" \
  python3 -I scripts/verify-source-size.py ci --root . --baseline docs/features-api/source-size-baseline.tsv --base-ref "origin/$BASE_REF"

# ---------------------------------------------------------------------------
# 5. Classifier (M3) — auto-detected or --with-classifier
# ---------------------------------------------------------------------------

if [ "$WITH_CLASSIFIER" -eq 1 ]; then
  if [ -f "$ROOT/scripts/classify-ratchet-prs.py" ]; then
    run_test "classify-ratchet-prs.py --self-test" \
      python3 -I scripts/classify-ratchet-prs.py --self-test
  else
    fail "--with-classifier passed but scripts/classify-ratchet-prs.py not found"
  fi
fi

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------

echo "==="
if [ "${#FAILURES[@]}" -gt 0 ]; then
  echo "eval-ratchet-governance: ${#FAILURES[@]} FAILURES"
  for f in "${FAILURES[@]}"; do
    echo "  - $f"
  done
  exit 1
fi
echo "eval-ratchet-governance: ALL CHECKS PASSED"
exit 0
