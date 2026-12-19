# Production Caller and Persistence Control Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a fail-closed control that proves changed production Rust has no warnings, changed release-note feature bullets cite real capability ledger entries, and each cited capability has a real production witness plus a mutation that breaks it.

**Architecture:** Extend the existing staged-quality shell gate with an additive production-only Clippy pass (`--workspace --lib --bins`) reusing `scripts/clippy-staged-diagnostics.mjs`. Add a strict JSON capability ledger (`docs/capabilities.json` + `docs/capabilities.schema.json`) and a Node validator/runner (`scripts/check-capability-ledger.mjs`) that validates schema/anchors/citations, runs typed witnesses, and applies checked-in mutation patches in disposable worktrees. Wire the checks into staged-quality and CI as hard gates.

**Tech Stack:** Bash, Node.js (ESM, `node:test`), existing `cargo clippy`/`cargo test` toolchain, JSON Schema (repo-local JSON file; validator enforces rules in Node without new runtime deps), Git worktrees.

**Spec:** `docs/superpowers/specs/2026-12-15-production-caller-persistence-control-design.md`

## Global Constraints

- Changed production files have a zero-warning policy. There is no comparison baseline against `main`.
- The control must not introduce a baseline, allowlist, skip flag, warning suppression, or alternate path that can hide a regression.
- Release-note feature bullets bind to ledger entries with inline `[capability:<id>]` citations.
- Mutation patches are checked in, reviewed, and applied only in disposable worktrees.
- The control applies to changed Rust files and changed release-note bullets. Untouched historical claims are not retroactively blocked.
- Production-only compiler pass command: `cargo clippy --workspace --lib --bins --locked --message-format=json` (additive; existing `--all-targets` pass remains unchanged).
- `--production-only` mode runs only the production-only compiler pass against staged Rust/Cargo paths; all production warnings remain fatal.
- The ledger stores no commands, URLs, environment variables, or shell fragments.
- Commands are derived from typed ledger fields, never stored strings.
- Capability witness commands: Rust `cargo test --bin <target> <test> -- --exact`; Node `npm --prefix <target> test -- --test-name-pattern <test>`.
- Rust witness/mutation test runs use one test thread.
- The capability steps are hard gates. They do not use `continue-on-error`.
- All errors are deterministic, non-interactive, and printed to stderr with the capability ID and relevant file/line when available.
- There is no environment variable that disables the gate.
- Unknown ledger fields are rejected; `persistence` may be `null` only when the capability has no durable state; non-null `persistence` requires `reopen: true`.
- Mutation patch safety: reject patches outside `tests/capability-mutations/` and patches that modify tests, documentation, the ledger, or CI files.

## Review Focus

- A staged production Rust warning survives only when its primary span is outside staged paths (path normalization/`--production-only` root handling): expect the staged file's warning to fail the gate and an unstaged file's warning to be ignored.
- A release-note citation like `[capability:FOO]` or `[capability:missing]` in a changed bullet: expect hard fail with file/line and no partial pass.
- A mutation patch that touches `docs/`, `.github/`, a test file, or a path outside `tests/capability-mutations/`: expect hard fail before `git apply`.
- A mutated witness that exits nonzero because compilation failed (or missing test) but without the expected assertion text: expect hard fail, not discrimination pass.
- A persistence claim with `persistence: {"probe_test":"x","reopen":false}` or unknown fields: expect schema/semantic validation hard fail.

---

### Task 1: Add production-only Clippy mode to staged-quality gate

**Files:**

- Modify: `scripts/check-staged-quality.sh` (arg parsing near top; production-only pass after existing Clippy block; `--production-only` early-exit mode)
- Modify: `scripts/test-staged-quality.sh` (add production-only fixture helpers/tests; register with `run_test`)
- Test: `scripts/test-staged-quality.sh`

**Interfaces:**

- Consumes: existing staged-file discovery, `CHECK_ROOT` temp checkout, `CLIPPY_FILTER` (`scripts/clippy-staged-diagnostics.mjs`), `resolve_tool`/`missing_tool`.
- Produces: `scripts/check-staged-quality.sh --production-only` mode; production-only pass uses `cargo clippy --workspace --lib --bins --locked --message-format=json` and reuses the same staged-path filter/dep-info checks.

- [ ] **Step 1: Write the failing tests**

Add to `scripts/test-staged-quality.sh` before the `run_test` registrations:

```bash
test_production_only_clippy_pass_runs_additive_command() {
    local tmpdir repo bindir exit_code
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    printf 'pub fn demo() {}\n' > "$repo/src/lib.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/lib.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -Fq "cargo clippy --workspace --all-targets --locked --message-format=json" "$FAKE_TOOL_LOG" || { echo "existing all-targets pass missing" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -Fq "cargo clippy --workspace --lib --bins --locked --message-format=json" "$FAKE_TOOL_LOG" || { echo "production-only pass missing" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}

test_production_only_mode_skips_non_rust_checks() {
    local tmpdir repo bindir exit_code
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    printf 'pub fn demo() {}\n' > "$repo/src/lib.rs"
    printf '{"k":"v"}\n' > "$repo/config.json"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/lib.rs config.json

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" --production-only > "$tmpdir/out.log" 2>&1
    exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -Fq "cargo clippy --workspace --lib --bins --locked --message-format=json" "$FAKE_TOOL_LOG" || { echo "production-only pass missing" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    if grep -Fq "cargo clippy --workspace --all-targets --locked --message-format=json" "$FAKE_TOOL_LOG"; then
        echo "all-targets pass must not run in --production-only mode" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1;
    fi
    if grep -Fq "prettier --check" "$FAKE_TOOL_LOG"; then
        echo "prettier must not run in --production-only mode" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1;
    fi
    cd - >/dev/null
    rm -rf "$tmpdir"
}

test_production_only_mode_fails_staged_warning() {
    local tmpdir repo bindir exit_code
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG"
if [[ "$*" == *"clippy"* ]] && [[ "$*" == *"--message-format=json"* ]]; then
    mkdir -p "$CARGO_TARGET_DIR/debug/deps"
    {
        printf 'fake-target:'
        while IFS= read -r -d '' file; do
            file=${file#./}
            escaped=${file// /\\ }
            printf ' %s/%s' "$PWD" "$escaped"
        done < <(find . -type f -name '*.rs' -print0)
        printf '\n'
    } > "$CARGO_TARGET_DIR/debug/deps/fake.d"
    if [[ "$*" == *"--lib --bins"* ]]; then
        echo '{"reason":"compiler-message","message":{"spans":[{"file_name":"src/lib.rs","is_primary":true}],"message":"warning: function `dead` is never used","code":{"code":"dead_code"},"level":"warning","rendered":"warning: function `dead` is never used\n --> src/lib.rs:1:8\n"}}'
    fi
    exit 0
fi
exit 1
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src"
    printf 'pub fn dead() {}\n' > "$repo/src/lib.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/lib.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" --production-only > "$tmpdir/out.log" 2>&1
    exit_code=$?

    [ $exit_code -ne 0 ] || { echo "Expected nonzero exit for staged production warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -q "dead_code" "$tmpdir/out.log" || { echo "Expected dead_code diagnostic" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}
```

Register near the other run_test calls:

```bash
run_test "Production-only Clippy pass runs additive command" test_production_only_clippy_pass_runs_additive_command
run_test "Production-only mode skips non-rust checks" test_production_only_mode_skips_non_rust_checks
run_test "Production-only mode fails staged warning" test_production_only_mode_fails_staged_warning
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `bash scripts/test-staged-quality.sh 2>&1 | tail -40`
Expected: FAIL with `production-only pass missing` / `Expected exit 0...` for the new tests.

- [ ] **Step 3: Implement `--production-only` mode and additive production pass in `scripts/check-staged-quality.sh`**

Add argument parsing after `set -euo pipefail`:

```bash
PRODUCTION_ONLY=0
for arg in "$@"; do
    case "$arg" in
        --production-only) PRODUCTION_ONLY=1 ;;
        *) echo "error: unknown argument: $arg" >&2; exit 1 ;;
    esac
done
```

When `PRODUCTION_ONLY=1`, skip Checks 1,3,4,5 and the existing `--all-targets` Clippy block; run only a production-only Clippy block when `${#ClippyStaged[@]} -gt 0`. The production-only block uses the same temp checkout, tool resolution, dep-info, node filter, and fatal-status handling as the existing Clippy block, but:

- command: `(cd "$CHECK_ROOT" && CARGO_TARGET_DIR="$clippy_target_dir" "$CARGO" clippy --workspace --lib --bins --locked --message-format=json)`
- log names: `clippy-prod-stderr.log` / `filter-prod-stderr.log` / `clippy-prod-target`
- error label: `error: cargo clippy --lib --bins failed (exit $cargo_status)`

In normal mode (not `--production-only`), run the existing `--all-targets` block unchanged, then run the new production-only block (additive). Extract a small shell function `run_clippy_pass` or duplicate the block minimally; prefer a small function to keep the script readable:

```bash
run_clippy_pass() {
    local label="$1"; shift
    local -a cargo_args=("$@")
    local clippy_stderr="$tmpdir/${label}-stderr.log"
    local filter_stderr="$tmpdir/${label}-filter-stderr.log"
    local clippy_target_dir="$tmpdir/${label}-target"
    mkdir -p "$clippy_target_dir"
    local NODE
    NODE=$(resolve_tool node node_modules/.bin/node || true)
    if [ -z "$NODE" ]; then
        missing_tool node "install Node.js (https://nodejs.org)"
    fi
    set +e
    (cd "$CHECK_ROOT" && CARGO_TARGET_DIR="$clippy_target_dir" "$CARGO" clippy "${cargo_args[@]}") 2>"$clippy_stderr" \
        | "$NODE" "$CLIPPY_FILTER" --root "$CHECK_ROOT" --dep-info-root "$clippy_target_dir" --staged "${ClippyStaged[@]}" 2>"$filter_stderr"
    local statuses=("${PIPESTATUS[@]}")
    set -e
    local cargo_status=${statuses[0]:-0}
    local node_status=${statuses[1]:-0}
    if [ "$cargo_status" -ne 0 ]; then
        echo "error: cargo clippy ${cargo_args[*]} failed (exit $cargo_status)" >&2
        cat "$clippy_stderr" >&2 || true
        exit 1
    fi
    if [ "$node_status" -eq 2 ]; then
        echo "error: malformed Clippy NDJSON input" >&2
        cat "$filter_stderr" >&2 || true
        exit 1
    elif [ "$node_status" -ne 0 ]; then
        cat "$filter_stderr" >&2 || true
        exit 1
    fi
}
```

Use it for both passes:

- normal mode: `run_clippy_pass all-targets --workspace --all-targets --locked --message-format=json` then `run_clippy_pass production --workspace --lib --bins --locked --message-format=json`
- `--production-only`: only the production pass.

Do not add skip flags, baselines, or warning suppressions.

- [ ] **Step 4: Run tests to verify they pass**

Run: `bash scripts/test-staged-quality.sh 2>&1 | tail -20`
Expected: PASS, summary ends with `Failed: 0`.

- [ ] **Step 5: Commit**

```bash
git add scripts/check-staged-quality.sh scripts/test-staged-quality.sh
git commit -m "feat: add production-only clippy pass to staged quality gate"
```

### Task 2: Add standalone production-reachability fixture

**Files:**

- Create: `scripts/test-production-reachability.sh`
- Modify: `.github/workflows/ci.yml` (staged-quality job runs this script)
- Test: `scripts/test-production-reachability.sh`

**Interfaces:**

- Consumes: system `cargo`/`rustc` toolchain.
- Produces: executable self-test proving the production-only pass catches test-only reachability (`dead_code`) while `--all-targets` misses it.

- [ ] **Step 1: Write the failing test script**

Create `scripts/test-production-reachability.sh`:

```bash
#!/usr/bin/env bash
set -euo pipefail

tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/prod-reach.XXXXXX")
trap 'rm -rf "$tmpdir"' EXIT

cat > "$tmpdir/Cargo.toml" <<'TOML'
[package]
name = "prod-reach-fixture"
version = "0.1.0"
edition = "2021"
TOML
mkdir -p "$tmpdir/src"

# Case 1: pub fn called only from tests -> all-targets passes, lib+bins fails dead_code.
cat > "$tmpdir/src/lib.rs" <<'RS'
pub fn only_used_by_tests() -> &'static str { "fixture" }

#[cfg(test)]
mod tests {
    use super::only_used_by_tests;
    #[test]
    fn uses_it() { assert_eq!(only_used_by_tests(), "fixture"); }
}
RS

(cd "$tmpdir" && cargo clippy --workspace --all-targets --locked --message-format=short 2>"$tmpdir/all-targets.err") && all_targets_ok=1 || all_targets_ok=0
(cd "$tmpdir" && cargo clippy --workspace --lib --bins --locked --message-format=short 2>"$tmpdir/prod.err") && prod_ok=1 || prod_ok=0

[ "$all_targets_ok" -eq 1 ] || { echo "expected --all-targets to pass for test-only use" >&2; cat "$tmpdir/all-targets.err" >&2; exit 1; }
[ "$prod_ok" -eq 0 ] || { echo "expected --lib --bins to fail for test-only use" >&2; exit 1; }
grep -q "dead_code" "$tmpdir/prod.err" || { echo "expected dead_code warning" >&2; cat "$tmpdir/prod.err" >&2; exit 1; }

# Case 2: pub fn called from main -> both passes pass.
cat > "$tmpdir/src/lib.rs" <<'RS'
pub fn used_by_main() -> &'static str { "fixture" }
RS
cat > "$tmpdir/src/main.rs" <<'RS'
fn main() { println!("{}", prod_reach_fixture::used_by_main()); }
RS
(cd "$tmpdir" && cargo clippy --workspace --all-targets --locked --message-format=short >/dev/null 2>"$tmpdir/all2.err")
(cd "$tmpdir" && cargo clippy --workspace --lib --bins --locked --message-format=short >/dev/null 2>"$tmpdir/prod2.err")

# Case 3: #[cfg(test)] helper used only by tests does not fail production-only pass.
cat > "$tmpdir/src/lib.rs" <<'RS'
pub fn used_by_main() -> &'static str { helper() }
fn helper() -> &'static str { "ok" }

#[cfg(test)]
mod tests {
    #[test]
    fn helper_is_tested() { assert_eq!(super::helper(), "ok"); }
}
RS
cat > "$tmpdir/src/main.rs" <<'RS'
fn main() { println!("{}", prod_reach_fixture::used_by_main()); }
RS
(cd "$tmpdir" && cargo clippy --workspace --lib --bins --locked --message-format=short >/dev/null 2>"$tmpdir/prod3.err")

echo "ok"
```

Mark executable: `chmod +x scripts/test-production-reachability.sh`.

- [ ] **Step 2: Run test to verify it fails (or to confirm behavior before wiring)**

Run: `bash scripts/test-production-reachability.sh`
Expected: PASS (this is a characterization fixture; it should pass now because cargo behaves as specified). If cargo is unavailable in the environment, record the blocker and run in CI-capable environment. Do not weaken the fixture.

- [ ] **Step 3: Wire into CI staged-quality job**

In `.github/workflows/ci.yml` `staged-quality` job, add after `Clippy filter tests`:

```yaml
- name: Production reachability fixture
  shell: bash
  run: bash scripts/test-production-reachability.sh
```

- [ ] **Step 4: Run local verification for the script itself**

Run: `bash -n scripts/test-production-reachability.sh && shellcheck scripts/test-production-reachability.sh`
Expected: exit 0.

- [ ] **Step 5: Commit**

```bash
git add scripts/test-production-reachability.sh .github/workflows/ci.yml
git commit -m "test: add production reachability dead-code fixture"
```

### Task 3: Capability ledger schema and validator (validate)

**Files:**

- Create: `docs/capabilities.schema.json`
- Create: `docs/capabilities.json`
- Create: `scripts/check-capability-ledger.mjs`
- Create: `scripts/test-capability-ledger.mjs`
- Test: `scripts/test-capability-ledger.mjs`

**Interfaces:**

- Consumes: `git diff` (base/head), filesystem, `docs/capabilities.json`.
- Produces: `node scripts/check-capability-ledger.mjs validate --root <dir> [--base <sha>] [--head <ref>]` exits 0 on valid/no governed changes, nonzero with deterministic stderr diagnostics on any violation.

- [ ] **Step 1: Write the failing validator tests**

Create `scripts/test-capability-ledger.mjs` with `node:test` covering `validate`:

```js
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { spawnSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
const script = path.join(here, 'check-capability-ledger.mjs')

function run(args, cwd) {
  return spawnSync(process.execPath, [script, ...args], {
    cwd,
    encoding: 'utf8'
  })
}
function mkrepo() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'cap-ledger-'))
  const runGit = (...a) => spawnSync('git', a, { cwd: dir, encoding: 'utf8' })
  runGit('init', '-q')
  runGit('config', 'user.email', 't@test.com')
  runGit('config', 'user.name', 'Test')
  return { dir, runGit }
}
function writeJson(file, value) {
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, JSON.stringify(value, null, 2) + '\n')
}
function baseLedger() {
  return {
    schema_version: 1,
    capabilities: [
      {
        id: 'fixture-memory-roundtrip',
        claim: 'Fixture persists memory across reopen.',
        entrypoints: [{ kind: 'rust_fn', file: 'src/lib.rs', symbol: 'entry' }],
        write_path: [
          { kind: 'rust_fn', file: 'src/lib.rs', symbol: 'write_it' }
        ],
        read_path: [{ kind: 'rust_fn', file: 'src/lib.rs', symbol: 'read_it' }],
        witness: { runner: 'rust-bin', target: 'demo', test: 't::it_works' },
        persistence: { probe_test: 't::it_works', reopen: true },
        mutation: {
          patch: 'tests/capability-mutations/fixture-memory-roundtrip.patch',
          expected_failure: 'CAPABILITY_FIXTURE_SENTINEL'
        },
        docs: ['docs/capabilities-ledger.md']
      }
    ]
  }
}
function writeFixtureRepo(repo) {
  const { dir } = repo
  fs.mkdirSync(path.join(dir, 'src'), { recursive: true })
  fs.mkdirSync(path.join(dir, 'tests/capability-mutations'), {
    recursive: true
  })
  fs.mkdirSync(path.join(dir, 'docs'), { recursive: true })
  fs.writeFileSync(
    path.join(dir, 'src/lib.rs'),
    'pub fn entry() -> String { write_it(); read_it() }\npub fn write_it() {}\npub fn read_it() -> String { "ok".into() }\n#[cfg(test)] mod t { #[test] fn it_works() { super::entry(); } }\n'
  )
  fs.writeFileSync(path.join(dir, 'docs/capabilities-ledger.md'), '# x\n')
  fs.writeFileSync(
    path.join(dir, 'tests/capability-mutations/fixture-memory-roundtrip.patch'),
    'diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub fn entry() -> String { write_it(); read_it() }\n+pub fn entry() -> String { read_it() }\n'
  )
  writeJson(path.join(dir, 'docs/capabilities.json'), baseLedger())
  writeJson(path.join(dir, 'docs/capabilities.schema.json'), {
    $schema: 'https://json-schema.org/draft/2020-12/schema'
  })
  repo.runGit('add', '.')
  repo.runGit('commit', '-m', 'init')
}
```

Add tests (names/assertions exact):

- `valid ledger and citations pass`: repo with `CHANGELOG.md` containing `- Added thing [capability:fixture-memory-roundtrip]` committed in head diff; `validate --root . --base <base> --head HEAD` exits 0.
- `malformed JSON fails`: corrupt `docs/capabilities.json`; exits nonzero; stderr contains `malformed JSON` and `docs/capabilities.json`.
- `unknown fields fail`: add `"extra": true` to capability; exits nonzero; stderr contains `unknown field`.
- `duplicate IDs fail`: two entries same id; stderr contains `duplicate` and `fixture-memory-roundtrip`.
- `missing anchor file fails`: entrypoints file `src/nope.rs`; stderr contains `src/nope.rs`.
- `missing symbol fails`: symbol `missing_fn`; stderr contains `missing_fn`.
- `missing witness fails`: test name not present; stderr contains test name.
- `persistence entry without reopen true fails`: `reopen:false`; stderr contains `reopen`.
- `changed bullet without citation fails`: changed `CHANGELOG.md` adds `- Added thing` no citation; stderr contains `CHANGELOG.md` and line number.
- `unknown citation fails`: citation `[capability:nope]`; stderr contains `unknown capability ID` and `nope`.
- `mutation patch outside allowed dir fails`: patch path `tmp/x.patch`; stderr contains `tests/capability-mutations/`.
- `mutation patch that changes tests fails`: patch touches `src/lib.rs` test area or a `tests/` file path in diff; stderr contains `tests`.
- `mutation patch that does not apply fails`: invalid patch; stderr contains `git apply --check` or `does not apply`.
- `no governed changes returns explicit zero result`: no changed release bullets / valid ledger; exit 0 and stdout/stderr contains `governed changes: 0`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `node --test scripts/test-capability-ledger.mjs`
Expected: FAIL because `scripts/check-capability-ledger.mjs` does not exist.

- [ ] **Step 3: Implement schema and validator**

Create `docs/capabilities.schema.json` (Draft 2020-12) encoding the exact spec table: top-level `type:object`, `required:[schema_version,capabilities]`, `additionalProperties:false`, `schema_version` const 1, `capabilities` array of capability objects with required fields from spec 5.2, `additionalProperties:false` at every object level, anchor `kind` enum `["rust_fn","ts_fn","cli_command","mcp_tool","http_route"]`, witness runner enum `["rust-bin","node-test"]`, persistence is `object|null` (when object required `probe_test`,`reopen`; `reopen` const true), mutation required `patch`,`expected_failure`.

Create `docs/capabilities.json` as a valid empty initial registry (fixture capability added in Task 6):

```json
{
  "schema_version": 1,
  "capabilities": []
}
```

Create `scripts/check-capability-ledger.mjs` (ESM, no deps). Export pure functions for tests: `parseLedger`, `validateLedger`, `parseReleaseNoteDiff`, `validateReleaseNoteCitations`, `validateAnchor`, `validateMutationPatchText`. CLI `main()` only when direct-run (same realpath pattern as clippy filter). Subcommand `validate`:

- args: `--root <dir>` (default `.`), `--base <sha>` (optional), `--head <ref>` (default `HEAD`).
- resolve base: `--base` else `git rev-parse --abbrev-ref --symbolic-full-name @{upstream}` else `origin/main` when exists else `HEAD^`.
- load/parse JSON with clear `malformed JSON` error including file.
- enforce schema rules manually (no runtime dependency): required keys, no unknown fields, types, enums, non-empty strings, `id` regex `^[a-z0-9]+(?:-[a-z0-9]+)*$`, unique IDs, normalized repo-relative paths (reject absolute, `..`, backslashes), mutation patch path under `tests/capability-mutations/`, persistence null or object with reopen===true.
- anchor validation:
  - `rust_fn`: file exists and contains `fn <symbol>(` or `pub fn <symbol>(` / `pub(crate) async fn` etc. Use a simple regex `(^|\\n)\\s*(pub(\\([^)]*\\))?\\s+)?(async\\s+)?fn\\s+${escape(symbol)}\\s*[(<]`.
  - `ts_fn`: file exists and contains `function <symbol>` or `export function <symbol>` or `const <symbol> =`.
  - `cli_command`: search `src/main.rs` for the quoted string literal of command name.
  - `mcp_tool`/`http_route`: search `src/server.rs` (and `src/` fallback) for quoted symbol string.
- witness validation: `rust-bin` => `src/` contains `fn <test_name_leaf>()` or the full test path string appears; also ensure target is `neurostrata-mcp` or exists in Cargo manifests. `node-test` => target path exists.
- docs paths exist.
- mutation patch: file exists, path under `tests/capability-mutations/`, parse diff headers; reject if any touched file is under `tests/` except `tests/capability-mutations/`, or under `docs/`, or is `docs/capabilities.json`, or under `.github/`. Run `git apply --check --unsafe-paths`? No unsafe paths: reject unsafe paths and require repo-relative paths.
- release-note diff: `git diff --unified=0 <base> <head> -- CHANGELOG.md 'docs/releases/changelog/*.md'`; examine added lines (`+` but not `+++`) that are bullets (`/^\+\s*[-*]\s+/`); ignore unchanged. For each changed bullet require at least one `[capability:<id>]` token; validate token shape; ensure each id exists in ledger.
- report all errors to stderr as `capability-ledger: <file>:<line>: <message>` when line known, else `capability-ledger: <file>: <message>`. Exit 1 on any error.
- when no governed changes (no changed release-note bullets and no ledger errors), print `capability-ledger: governed changes: 0` to stdout and exit 0.

- [ ] **Step 4: Run tests to verify they pass**

Run: `node --test scripts/test-capability-ledger.mjs`
Expected: PASS for validate cases.

- [ ] **Step 5: Commit**

```bash
git add docs/capabilities.schema.json docs/capabilities.json scripts/check-capability-ledger.mjs scripts/test-capability-ledger.mjs
git commit -m "feat: add capability ledger schema and validator"
```

### Task 4: Capability witness runner

**Files:**

- Modify: `scripts/check-capability-ledger.mjs` (add `witness` subcommand)
- Modify: `scripts/test-capability-ledger.mjs` (add witness tests)
- Test: `scripts/test-capability-ledger.mjs`

**Interfaces:**

- Consumes: validated `docs/capabilities.json` entries.
- Produces: `node scripts/check-capability-ledger.mjs witness --root <dir>` runs every witness and every non-null `persistence.probe_test` (deduped by runner+target+test).

- [ ] **Step 1: Write the failing witness tests**

Add to `scripts/test-capability-ledger.mjs`:

```js
test('witness runs rust and node commands from typed fields', () => {
  const repo = mkrepo()
  writeFixtureRepo(repo)
  // fake cargo/npm that record args
  const bin = path.join(repo.dir, 'bin')
  fs.mkdirSync(bin)
  fs.writeFileSync(
    path.join(bin, 'cargo'),
    '#!/usr/bin/env bash\necho "$@" >> "$FAKE_LOG"\nexit 0\n'
  )
  fs.writeFileSync(
    path.join(bin, 'npm'),
    '#!/usr/bin/env bash\necho "$@" >> "$FAKE_LOG"\nexit 0\n'
  )
  fs.chmodSync(path.join(bin, 'cargo'), 0o755)
  fs.chmodSync(path.join(bin, 'npm'), 0o755)
  const log = path.join(repo.dir, 'fake.log')
  const res = spawnSync(process.execPath, [script, 'witness', '--root', '.'], {
    cwd: repo.dir,
    encoding: 'utf8',
    env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, FAKE_LOG: log }
  })
  assert.equal(res.status, 0, res.stderr)
  const logged = fs.readFileSync(log, 'utf8')
  assert.match(
    logged,
    /test --bin demo t::it_works -- --exact --test-threads=1/
  )
})
```

Add a failing-witness test: fake cargo exits 1 => command exits nonzero and stderr/stdout identifies capability ID and test name.

- [ ] **Step 2: Run tests to verify they fail**

Run: `node --test scripts/test-capability-ledger.mjs`
Expected: FAIL because `witness` subcommand is not implemented.

- [ ] **Step 3: Implement witness runner**

In `scripts/check-capability-ledger.mjs` add `runWitness(root, capability, kind, testName)`:

- builds command from typed fields only.
- Rust: `cargo`, args `['test','--bin', target, testName, '--', '--exact', '--test-threads=1']`.
- Node: `npm`, args `['--prefix', target, 'test', '--', '--test-name-pattern', testName]`.
- prints `capability-ledger: witness capability=<id> kind=<kind> test=<testName>` to stderr before run.
- spawns with inherited stdio capture, on failure prints stderr/stdout context and exits nonzero.

`witness` subcommand loads ledger, validates schema first (fail closed), then runs each capability witness and persistence probe (if non-null). Deduplicate identical runs.

- [ ] **Step 4: Run tests to verify they pass**

Run: `node --test scripts/test-capability-ledger.mjs`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add scripts/check-capability-ledger.mjs scripts/test-capability-ledger.mjs
git commit -m "feat: add capability witness runner"
```

### Task 5: Capability mutation runner

**Files:**

- Modify: `scripts/check-capability-ledger.mjs` (add `mutate` subcommand)
- Modify: `scripts/test-capability-ledger.mjs` (add mutation tests)
- Test: `scripts/test-capability-ledger.mjs`

**Interfaces:**

- Consumes: validated ledger, checked-in patch files under `tests/capability-mutations/`.
- Produces: `node scripts/check-capability-ledger.mjs mutate --root <dir>` applies each patch in a disposable detached worktree at `HEAD`, runs the witness, and requires nonzero exit plus both witness test name and `expected_failure` in output.

- [ ] **Step 1: Write the failing mutation tests**

Add tests:

- `mutated witness expected assertion failure passes the gate`: fake repo where patch changes `src/lib.rs` to break behavior, witness test fails with `CAPABILITY_FIXTURE_SENTINEL` in output => mutate exits 0.
- `mutated witness pass fails the gate`: patch applies but does not break witness (test still passes) => exits nonzero, stderr contains `unexpected pass`.
- `mutated witness compile failure fails the gate`: patch causes compile error, output lacks expected failure string => exits nonzero, stderr contains `expected failure`/`compile`.
- `mutation patch outside allowed dir fails`: (validate covers; mutate must also enforce) exits nonzero.
- `mutation patch that changes tests fails`: patch touches `tests/foo.rs` => exits nonzero.
- `mutation patch that does not apply fails`: bad patch => exits nonzero.

Use fake `cargo` in PATH for controlled outcomes where appropriate.

- [ ] **Step 2: Run tests to verify they fail**

Run: `node --test scripts/test-capability-ledger.mjs`
Expected: FAIL because `mutate` is not implemented.

- [ ] **Step 3: Implement mutation runner**

In `scripts/check-capability-ledger.mjs`:

```js
function assertSafePatch(patchPath, patchText, capabilityId) {
  /* rejects non-tests/capability-mutations path, non-regular file, .., absolute; parses diff --git headers; rejects touched paths matching tests/ (except tests/capability-mutations/), docs/, .github/, docs/capabilities.json, scripts/check-capability-ledger.mjs? no - only those listed by spec: tests, documentation, the ledger, or CI files */
}
```

Spec says "Reject patches that modify tests, documentation, the ledger, or CI files." Implement exactly:

- reject if any touched path starts with `tests/` (all tests) except not possible since patch itself is in tests/capability-mutations; simpler: reject `tests/` except none - but the patch file is inside `tests/capability-mutations/` and is not "modified by the patch", it's applied. The patch's touched files are what matters.
- reject touched paths starting with `docs/`
- reject `docs/capabilities.json` explicitly
- reject paths starting with `.github/`
- reject path outside `tests/capability-mutations/`

For each capability:

- create temp dir `fs.mkdtempSync(path.join(os.tmpdir(), 'cap-mutate-'))`
- `git worktree add --detach <tmp>/wt HEAD`
- try/finally remove with `git worktree remove --force <tmp>/wt` and rm temp dir; if cleanup fails, report fatal.
- verify patch is regular file under allowed dir.
- `git apply --check -- <patch>` in worktree (capture output). fail on nonzero.
- `git apply -- <patch>` in worktree.
- run witness command in worktree.
- require exit != 0.
- require output contains `expected_failure` and contains witness test name. If missing either, fail with explicit "compile/missing-test/unexpected failure mode" diagnostic.

- [ ] **Step 4: Run tests to verify they pass**

Run: `node --test scripts/test-capability-ledger.mjs`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add scripts/check-capability-ledger.mjs scripts/test-capability-ledger.mjs
git commit -m "feat: add capability mutation runner"
```

### Task 6: Fixture capability test, mutation patch, and fixture docs

**Files:**

- Modify: `src/server.rs` (add one `#[tokio::test]` in `mod tests`)
- Create: `tests/capability-mutations/fixture-memory-roundtrip.patch`
- Create: `docs/capabilities/README.md`
- Modify: `docs/capabilities.json` (add fixture capability entry)
- Test: `cargo test --bin neurostrata-mcp server::tests::capability_fixture_add_memory_survives_reopen -- --exact --test-threads=1`

**Interfaces:**

- Consumes: production handlers `handle_add_memory(arguments, emb, store, deduplication_checker, bus)` and `handle_search_memory(arguments, emb, store)`; `crate::store::ladybug::LadybugStore::for_testing`; `StubEmbedder`; `quiet_bus()`.
- Produces: real end-to-end fixture capability cited by `docs/capabilities.json` with a checked-in mutation patch that disconnects the production write.

- [ ] **Step 1: Write the failing fixture test**

Add to `src/server.rs` inside `mod tests`:

```rust
    #[tokio::test]
    async fn capability_fixture_add_memory_survives_reopen() {
        let dir = std::env::temp_dir().join(format!("ns-cap-fixture-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        let emb = Arc::new(StubEmbedder);
        let reply = handle_add_memory(
            serde_json::json!({
                "content": "CAPABILITY_FIXTURE_SENTINEL",
                "namespace": "probe",
                "user_id": "tester"
            }),
            emb.clone(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await;
        assert!(reply.contains("Memory ID:"), "{}", reply);
        drop(store);

        let reopened: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("reopen temp database"),
        );
        let search = handle_search_memory(
            serde_json::json!({"query": "CAPABILITY_FIXTURE_SENTINEL", "namespace": "probe", "limit": 5}),
            emb,
            reopened,
        )
        .await;
        assert!(
            search.contains("CAPABILITY_FIXTURE_SENTINEL"),
            "missing CAPABILITY_FIXTURE_SENTINEL in: {}",
            search
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
```

- [ ] **Step 2: Run test to verify it passes (green baseline before mutation)**

Run: `cargo test --bin neurostrata-mcp server::tests::capability_fixture_add_memory_survives_reopen -- --exact --test-threads=1`
Expected: PASS.

- [ ] **Step 3: Create the mutation patch**

Create `tests/capability-mutations/fixture-memory-roundtrip.patch` with this semantic change (regenerate hunk line numbers/context from current HEAD if needed; keep the same one-line replacement):

```diff
diff --git a/src/server.rs b/src/server.rs
--- a/src/server.rs
+++ b/src/server.rs
@@ -6100,7 +6100,7 @@ pub(crate) async fn embed_dedup_and_upsert(
     let new_id = uuid::Uuid::new_v4().to_string();
     let report = store
-        .upsert(namespace, &new_id, vector, payload.clone())
+        .upsert("__mutated__", &new_id, vector, payload.clone())
         .await
         .map_err(|e| {
             tracing::warn!("store.upsert failed in handle_add_memory for '{namespace}': {e}");
```

Verify patch applies to a disposable worktree and breaks the witness:

Run:
`tmp=$(mktemp -d) && git worktree add --detach "$tmp/wt" HEAD >/dev/null && (cd "$tmp/wt" && git apply --check ../..$(pwd | sed 's#.*##')/tests/capability-mutations/fixture-memory-roundtrip.patch) ; git worktree remove --force "$tmp/wt" >/dev/null 2>&1; rm -rf "$tmp"`

(Implementer should use an absolute patch path and confirm: `git apply --check` passes, witness fails with `CAPABILITY_FIXTURE_SENTINEL`, then clean up.)

- [ ] **Step 4: Create fixture documentation and add the real fixture ledger entry**

Create `docs/capabilities/README.md`:

```md
# Capability Ledger

This directory holds the machine-checked capability ledger used by
`scripts/check-capability-ledger.mjs`.

- `docs/capabilities.json` is the ledger (`schema_version: 1`).
- `docs/capabilities.schema.json` is the normative schema.
- Release-note feature bullets in `CHANGELOG.md` and
  `docs/releases/changelog/*.md` must cite capabilities with
  `[capability:<id>]`.
- Mutation patches live under `tests/capability-mutations/` and are applied only
  in disposable worktrees by the mutation runner.

No command strings, URLs, environment variables, or shell fragments are stored in
the ledger. Witness commands are derived from typed fields.
```

Update `docs/capabilities.json` to contain the fixture capability (the only initial entry):

```json
{
  "schema_version": 1,
  "capabilities": [
    {
      "id": "fixture-memory-roundtrip",
      "claim": "Adding a memory through the production add-memory handler persists it across store reopen and is observable through the production search-memory handler.",
      "entrypoints": [
        {
          "kind": "rust_fn",
          "file": "src/server.rs",
          "symbol": "handle_add_memory"
        },
        {
          "kind": "rust_fn",
          "file": "src/server.rs",
          "symbol": "handle_search_memory"
        }
      ],
      "write_path": [
        {
          "kind": "rust_fn",
          "file": "src/server.rs",
          "symbol": "embed_dedup_and_upsert"
        }
      ],
      "read_path": [
        {
          "kind": "rust_fn",
          "file": "src/server.rs",
          "symbol": "handle_search_memory"
        }
      ],
      "witness": {
        "runner": "rust-bin",
        "target": "neurostrata-mcp",
        "test": "server::tests::capability_fixture_add_memory_survives_reopen"
      },
      "persistence": {
        "probe_test": "server::tests::capability_fixture_add_memory_survives_reopen",
        "reopen": true
      },
      "mutation": {
        "patch": "tests/capability-mutations/fixture-memory-roundtrip.patch",
        "expected_failure": "CAPABILITY_FIXTURE_SENTINEL"
      },
      "docs": ["CONTRIBUTING.md", "docs/capabilities/README.md"]
    }
  ]
}
```

- [ ] **Step 5: Run witness/mutation locally for the fixture capability**

Run:

- `node scripts/check-capability-ledger.mjs validate --root .`
- `node scripts/check-capability-ledger.mjs witness --root .`
- `node scripts/check-capability-ledger.mjs mutate --root .`

Expected: all exit 0; mutate reports the fixture failed with `CAPABILITY_FIXTURE_SENTINEL` in the mutated worktree.

- [ ] **Step 6: Commit**

```bash
git add src/server.rs tests/capability-mutations/fixture-memory-roundtrip.patch docs/capabilities/README.md docs/capabilities.json
git commit -m "test: add fixture capability roundtrip witness and mutation"
```

### Task 7: CI wiring and contributor docs

**Files:**

- Modify: `.github/workflows/ci.yml`
- Modify: `CONTRIBUTING.md`
- Modify: `scripts/test-staged-quality.sh` (only if CI wiring test needs update; prefer not to touch unless required)
- Test: `node --test scripts/test-capability-ledger.mjs` and `bash scripts/test-production-reachability.sh`

**Interfaces:**

- Consumes: `scripts/check-staged-quality.sh --production-only`, `scripts/check-capability-ledger.mjs validate|witness|mutate`.
- Produces: hard CI gates in `staged-quality` and `test` (ubuntu) jobs.

- [ ] **Step 1: Write failing CI expectation checks (if adding to staged-quality test suite)**

If `scripts/test-staged-quality.sh` has a CI wiring test like `test_quality_suites_are_wired_into_ci`, extend it to assert the new required CI steps exist without `continue-on-error`:

- `bash scripts/test-production-reachability.sh`
- `node --test scripts/test-capability-ledger.mjs`

Add these strings to the loop in that test. Run `bash scripts/test-staged-quality.sh` expecting FAIL on the wiring test.

- [ ] **Step 2: Update `staged-quality` CI job**

In `.github/workflows/ci.yml` `staged-quality` job add steps after existing fixture tests:

```yaml
- name: Production reachability fixture
  shell: bash
  run: bash scripts/test-production-reachability.sh

- name: Capability ledger tests
  shell: bash
  run: node --test scripts/test-capability-ledger.mjs
```

(No `continue-on-error`.)

- [ ] **Step 3: Update Ubuntu `test` job with production-only staged check and capability gates**

In `.github/workflows/ci.yml` `test` job, add before or after existing script/eval checks (after checkout/toolchain/build-prereq steps, after `Install and run Kani...` is not required; place after `Test`/existing checks so build exists where needed? witness/mutate need cargo test so after build/test is fine, but keep deterministic):

Add steps:

```yaml
- name: Production-only staged check for changed Rust/Cargo files
  if: github.event_name == 'pull_request'
  shell: bash
  run: |
    set -euo pipefail
    base_sha="${{ github.event.pull_request.base.sha }}"
    git fetch --no-tags --depth=1 origin "$base_sha"
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    changed_file="$tmp/changed"
    git diff --name-only --diff-filter=ACMRT -z "$base_sha" HEAD -- '*.rs' 'Cargo.toml' '*/Cargo.toml' 'Cargo.lock' '*/Cargo.lock' > "$changed_file"
    if [ ! -s "$changed_file" ]; then
      echo "no changed Rust/Cargo files"
      exit 0
    fi
    orig="$PWD"
    cleanup() {
      cd "$orig"
      git worktree remove --force "$tmp/wt" >/dev/null 2>&1 || true
      rm -rf "$tmp"
    }
    trap cleanup EXIT
    git worktree add --detach "$tmp/wt" "$base_sha"
    while IFS= read -r -d '' file; do
      [ -n "$file" ] || continue
      [ -f "$file" ] || continue
      mkdir -p "$tmp/wt/$(dirname "$file")"
      cp -p "$file" "$tmp/wt/$file"
    done < "$changed_file"
    cp scripts/check-staged-quality.sh "$tmp/wt/scripts/check-staged-quality.sh"
    cp scripts/clippy-staged-diagnostics.mjs "$tmp/wt/scripts/clippy-staged-diagnostics.mjs"
    cd "$tmp/wt"
    while IFS= read -r -d '' file; do
      [ -n "$file" ] || continue
      [ -f "$file" ] && git add -- "$file"
    done < "$changed_file"
    echo "production-only gate files:"
    git diff --cached --name-only
    bash scripts/check-staged-quality.sh --production-only

- name: Capability ledger validate
  shell: bash
  run: node scripts/check-capability-ledger.mjs validate --root . --base "${{ github.event.pull_request.base.sha || 'HEAD^' }}" --head HEAD

- name: Capability witness
  shell: bash
  run: node scripts/check-capability-ledger.mjs witness --root .

- name: Capability mutation
  shell: bash
  run: node scripts/check-capability-ledger.mjs mutate --root .
```

No `continue-on-error`. Keep commands exact. The validate base uses PR base SHA when available; for push events the script's own base resolution applies when `--base` is omitted - but pass `HEAD^` only for push? Prefer: on pull_request pass base/head; on push pass no base and let script resolve. Implement with shell conditional:

```bash
if [ "${{ github.event_name }}" = "pull_request" ]; then
  node scripts/check-capability-ledger.mjs validate --root . --base "${{ github.event.pull_request.base.sha }}" --head HEAD
else
  node scripts/check-capability-ledger.mjs validate --root .
fi
```

- [ ] **Step 4: Update CONTRIBUTING.md**

Add a short section "Capability Ledger (Release Claims)" describing:

- changed release-note feature bullets in `CHANGELOG.md` / `docs/releases/changelog/*.md` must include `[capability:<id>]`
- add/update `docs/capabilities.json` entries (schema in `docs/capabilities.schema.json`)
- witness command is derived from typed fields (`cargo test --bin <target> <test> -- --exact --test-threads=1` / `npm --prefix <target> test -- --test-name-pattern <test>`)
- mutation patch lives under `tests/capability-mutations/` and must fail with `expected_failure`
- run locally:

```bash
node scripts/check-capability-ledger.mjs validate --root .
node scripts/check-capability-ledger.mjs witness --root .
node scripts/check-capability-ledger.mjs mutate --root .
```

Also mention `bash scripts/check-staged-quality.sh --production-only` for the production-only Clippy pass.

- [ ] **Step 5: Run verification**

Run: `bash -n scripts/check-staged-quality.sh && node --test scripts/test-capability-ledger.mjs && bash scripts/test-production-reachability.sh && bash scripts/test-staged-quality.sh`
Expected: all PASS.

- [ ] **Step 6: Commit**

```bash
git add .github/workflows/ci.yml CONTRIBUTING.md scripts/test-staged-quality.sh
git commit -m "ci: wire production caller and capability ledger gates"
```

### Task 8: Final verification and acceptance mapping

**Files:**

- No new files (verification only)

**Interfaces:**

- Consumes: all artifacts from Tasks 1-7.
- Produces: evidence that spec acceptance criteria are satisfied.

- [ ] **Step 1: Run focused script/fixture tests**

Run:

- `bash scripts/test-staged-quality.sh`
- `bash scripts/test-production-reachability.sh`
- `node --test scripts/test-clippy-staged-diagnostics.mjs`
- `node --test scripts/test-capability-ledger.mjs`
- `bash -n scripts/check-staged-quality.sh scripts/test-production-reachability.sh`

Expected: all PASS.

- [ ] **Step 2: Run capability ledger commands against the real repo**

Run:

- `node scripts/check-capability-ledger.mjs validate --root .`
- `node scripts/check-capability-ledger.mjs witness --root .`
- `node scripts/check-capability-ledger.mjs mutate --root .`

Expected: `validate` reports `governed changes: 0` (unless release notes changed in this branch) or passes citations; `witness` passes fixture; `mutate` passes (mutated witness fails with `CAPABILITY_FIXTURE_SENTINEL`).

- [ ] **Step 3: Confirm acceptance criteria mapping**

- Production-only pass catches test-only dead code: Task 2 fixture.
- Production-called API passes both passes: Task 2 fixture case 2.
- Changed release bullet without `[capability:<id>]` fails: Task 3 tests + validator.
- Citation to unknown ID fails: Task 3 tests.
- Ledger entry with missing symbol or test fails: Task 3 tests.
- Persistent capability witness reopens storage and observes persisted state: Task 6.
- Disconnecting production call makes witness fail with expected assertion: Task 6 mutation patch.
- Mutation that breaks compilation does not count as discrimination: Task 5.
- All fixture tests pass: Step 1.
- Existing staged-quality/script/Ubuntu test checks remain green: CI wiring preserves existing steps; no continue-on-error added.
- No suppression/baseline/allowlist/skip flag/continue-on-error introduced: enforced by diff review.

- [ ] **Step 4: Commit (only if Task 8 produced no code changes)**

No commit expected. If a verification gap is found, fix it in the owning task's files and rerun the relevant test before committing.
