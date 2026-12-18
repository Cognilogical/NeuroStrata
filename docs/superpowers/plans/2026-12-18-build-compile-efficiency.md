# Build/compile efficiency Implementation Plan

> **For agentic workers:** REQUIRED: use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make staged-quality Clippy warm after the first run, make rustc slot cap configurable without changing the default safety bound, and add pinned CI caches for Rust/Lean/Kani.

**Architecture:** Keep the existing shell scripts/workflow structure. Add a small cache-mode resolver to `scripts/check-staged-quality.sh` that selects either the current ephemeral temp workspace or a per-worktree persistent cache (stable `tree/` + `target/`) guarded by `flock`; keep logs ephemeral. Generalize `scripts/rustc-memory-guard.sh` from two hardcoded slots to a validated N-slot loop (default 2). Add pinned `rust-cache`/`actions/cache` steps to `ci.yml` only, with keys scoped to invalidation inputs.

**Tech Stack:** Bash, Node.js test runner (`node --test`), GitHub Actions YAML, existing fake-tool shell test harnesses.

**Spec:** `docs/superpowers/specs/2026-12-18-build-compile-efficiency-design.md`

## Constraints / guardrails

- Do not weaken checks, exit codes, staged-vs-worktree semantics, or safety defaults.
- No new `#[allow]`, no stubs, no deferrals/TODOs.
- No `--no-verify`. No PR publication before implementation/docs/tests/local verification/independent review are 100% complete.
- Formal Verification Guard: no state-machine/gate/ACL/CRDT/invariant logic changes; `formal_kernel`/proofs/parity unaffected (N/A). Do not touch `proofs/` or runtime invariants.
- Use `TMPDIR=/var/tmp/ns-tmp` for shell tests; `flock /var/tmp/ns-test.lock` only for cargo commands (no cargo commands required by this plan except optional local smoke; shell tests need no cargo compile).
- Subagents: fast targeted tests + `cargo check` only if needed; no full-workspace `cargo test`; no sleep polling.

## File map

| File                                 | Responsibility                                                                                                                                  |
| ------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `scripts/check-staged-quality.sh`    | Cache config/validation, per-worktree key, flock-guarded persistent `tree/`+`target/`, ephemeral logs/trap behavior.                            |
| `scripts/test-staged-quality.sh`     | TDD coverage for cache reuse, staged exactness, deletion/partial-stage, no writes, fallback/no-cache, concurrency safety, CI wiring assertions. |
| `scripts/rustc-memory-guard.sh`      | Validated `NEUROSTRATA_RUSTC_SLOTS` parsing and dynamic slot acquisition.                                                                       |
| `scripts/test-rustc-memory-guard.sh` | TDD coverage for default 2, slots=3, invalid fail-closed, existing invariants.                                                                  |
| `.github/workflows/ci.yml`           | Pinned rust-cache + Lean/Kani actions/cache steps; no gate changes.                                                                             |
| `docs/features-api/ops/building.md`  | Accurate CI cache behavior, staged-quality cache ops, rustc slots/jobs guidance, Docker volume note.                                            |

---

### Task 1: Staged-quality cache key/resolution (TDD)

**Files:**

- Modify: `scripts/test-staged-quality.sh`
- Modify: `scripts/check-staged-quality.sh`

- [ ] **Step 1: Write failing tests for cache mode selection**

Add tests near the end of `scripts/test-staged-quality.sh` (before summary) and register them with `run_test`:

```bash
test_cache_reuses_stable_paths_and_exact_staged_content() {
    local tmpdir repo bindir cache_root
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    cache_root="$tmpdir/cache"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    # Fake cargo records pwd and CARGO_TARGET_DIR and leaves a marker in target.
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG"
echo "PWD=$(pwd)" >> "$FAKE_TOOL_LOG"
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
if [[ "$*" == *"clippy"* ]] && [[ "$*" == *"--message-format=json"* ]]; then
    mkdir -p "$CARGO_TARGET_DIR/debug/deps"
    echo "marker" > "$CARGO_TARGET_DIR/cache-marker.txt"
    echo '{"reason":"compiler-message","message":{"spans":[{"file_name":"src/unstaged.rs","is_primary":true}],"message":"warning: unused variable","code":{"code":"unused_variables"},"level":"warning","rendered":"warning: unused variable: `y`\n --> src/unstaged.rs:1:10\n"}}'
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo/src"
    printf 'fn main() { let x = 1; }\n' > "$repo/src/main.rs"
    printf 'fn gone() {}\n' > "$repo/src/gone.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs src/gone.rs

    local index_before worktree_before
    index_before=$(git diff --cached --binary | sha256sum | cut -d' ' -f1)
    worktree_before=$(git ls-files -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)

    PATH="$bindir:$PATH" XDG_CACHE_HOME="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out1.log" 2>&1 || {
        echo "first run failed" >&2; cat "$tmpdir/out1.log" >&2; return 1; }

    local first_pwd first_target
    first_pwd=$(grep '^PWD=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    first_target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    [ -n "$first_pwd" ] || { echo "missing pwd" >&2; return 1; }
    [ -n "$first_target" ] || { echo "missing target" >&2; return 1; }
    [ -f "$first_target/cache-marker.txt" ] || { echo "cache marker missing" >&2; return 1; }
    case "$first_pwd" in "$cache_root"/*) ;; *) echo "CHECK_ROOT not under cache: $first_pwd" >&2; return 1 ;; esac
    case "$first_target" in "$cache_root"/*) ;; *) echo "target not under cache: $first_target" >&2; return 1 ;; esac

    # Partial stage: stage v2 but leave worktree v3; stage deletion of gone.rs.
    printf 'fn main() { let staged = 2; }\n' > "$repo/src/main.rs"
    git add src/main.rs
    printf 'fn main() { let worktree = 3; }\n' > "$repo/src/main.rs"
    git rm -q src/gone.rs
    printf 'fn gone() { let worktree_only = 1; }\n' > "$repo/src/gone.rs"

    : > "$FAKE_TOOL_LOG"
    # Fake rustfmt records content it sees.
    cat > "$bindir/rustfmt" <<'RUSTFMT_EOF'
#!/usr/bin/env bash
echo "rustfmt $*" >> "$FAKE_TOOL_LOG"
for arg in "$@"; do
    case "$arg" in --edition|2021|--config|skip_children=true|--check) ;; *)
        echo "FILE:$arg" >> "$FAKE_TOOL_LOG"
        echo "CONTENT:$(cat "$arg")" >> "$FAKE_TOOL_LOG"
        ;;
    esac
done
exit 0
RUSTFMT_EOF
    chmod +x "$bindir/rustfmt"

    PATH="$bindir:$PATH" XDG_CACHE_HOME="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out2.log" 2>&1 || {
        echo "second run failed" >&2; cat "$tmpdir/out2.log" >&2; return 1; }

    local second_pwd second_target
    second_pwd=$(grep '^PWD=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    second_target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    [ "$first_pwd" = "$second_pwd" ] || { echo "CHECK_ROOT changed: $first_pwd vs $second_pwd" >&2; return 1; }
    [ "$first_target" = "$second_target" ] || { echo "target changed: $first_target vs $second_target" >&2; return 1; }
    [ -f "$second_target/cache-marker.txt" ] || { echo "cache marker lost" >&2; return 1; }
    grep -q 'CONTENT:fn main() { let staged = 2; }' "$FAKE_TOOL_LOG" || { echo "staged content not checked" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    ! grep -q 'worktree = 3' "$FAKE_TOOL_LOG" || { echo "worktree content leaked" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    ! grep -q 'FILE:src/gone.rs' "$FAKE_TOOL_LOG" || { echo "deleted staged file checked" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }

    # index/worktree unchanged by checker (compare current staged+worktree to pre-second-run state?)
    # The test staged a deletion and modified worktree intentionally; assert index is exactly what we staged.
    git diff --cached --name-only | grep -qx 'src/main.rs' || { echo "index changed unexpectedly" >&2; return 1; }
    ! git diff --cached --name-only | grep -qx 'src/gone.rs' || { echo "deleted file still staged" >&2; return 1; }
    grep -q 'let worktree = 3' "$repo/src/main.rs" || { echo "worktree overwritten" >&2; return 1; }
    grep -q 'worktree_only' "$repo/src/gone.rs" || { echo "worktree deleted file overwritten" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}
```

Add small focused tests also for `NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1` (target not under cache root) and cache-inside-repo fallback (cache root under `$repo` => warning + ephemeral path used, command succeeds).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cd /var/tmp/opencode/ns-build-efficiency && TMPDIR=/var/tmp/ns-tmp bash scripts/test-staged-quality.sh 2>&1 | tail -40`
Expected: FAIL on new cache tests (current script ignores cache env vars / uses temp dirs).

- [ ] **Step 3: Implement cache mode in `scripts/check-staged-quality.sh`**

Insert helper functions after `classify_shebang()`:

```bash
warn() { echo "warning: $*" >&2; }

sha256_hex() {
    local input="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s' "$input" | sha256sum | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        printf '%s' "$input" | shasum -a 256 | awk '{print $1}'
    else
        printf '%s' "$input" | cksum | awk '{print $1}'
    fi
}

canonical_dir() {
    local path="$1"
    if [ -d "$path" ]; then
        (cd "$path" && pwd -P)
        return 0
    fi
    local parent base
    parent=$(dirname "$path")
    base=$(basename "$path")
    if [ -d "$parent" ]; then
        printf '%s/%s\n' "$(cd "$parent" && pwd -P)" "$base"
        return 0
    fi
    return 1
}

resolve_staged_quality_cache() {
    STAGED_CACHE_MODE="ephemeral"
    STAGED_CACHE_DIR=""
    STAGED_CACHE_KEY=""

    if [ "${NEUROSTRATA_STAGED_QUALITY_NO_CACHE:-}" = "1" ]; then
        return 0
    fi
    if ! command -v flock >/dev/null 2>&1; then
        warn "flock unavailable; staged-quality persistent cache disabled for this run, using ephemeral workspace"
        return 0
    fi

    local raw="${NEUROSTRATA_STAGED_QUALITY_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/neurostrata/staged-quality}"
    case "$raw" in
        /*) ;;
        *) raw="$ROOT/$raw" ;;
    esac

    local repo_real cache_real
    repo_real=$(cd "$ROOT" && pwd -P)
    if ! cache_real=$(canonical_dir "$raw"); then
        warn "cannot resolve staged-quality cache root '$raw'; falling back to ephemeral staged-quality workspace"
        return 0
    fi
    case "$cache_real" in
        "$repo_real"|"$repo_real"/*)
            warn "staged-quality cache root '$cache_real' is inside repository '$repo_real'; falling back to ephemeral staged-quality workspace"
            return 0
            ;;
    esac

    if ! mkdir -p "$raw" 2>/dev/null; then
        warn "cannot create staged-quality cache root '$raw'; falling back to ephemeral staged-quality workspace"
        return 0
    fi
    if [ ! -w "$raw" ]; then
        warn "staged-quality cache root '$raw' is not writable; falling back to ephemeral staged-quality workspace"
        return 0
    fi

    local git_dir
    if ! git_dir=$(git rev-parse --absolute-git-dir 2>/dev/null); then
        git_dir=$(git rev-parse --git-dir 2>/dev/null) || {
            warn "cannot resolve git dir for staged-quality cache key; falling back to ephemeral staged-quality workspace"
            return 0
        }
    fi
    case "$git_dir" in
        /*) ;;
        *) git_dir="$ROOT/$git_dir" ;;
    esac
    git_dir=$(cd "$git_dir" && pwd -P)

    STAGED_CACHE_MODE="cached"
    STAGED_CACHE_DIR="$raw"
    STAGED_CACHE_KEY=$(sha256_hex "$git_dir")
}
```

Replace the staged-materialization block (current `if [ ${#StagedFiles[@]} -gt 0 ]; then ... checkout-index ... fi`) with:

```bash
CHECK_ROOT="$ROOT"
CLIPPY_TARGET_DIR=""
STAGED_TMPDIR=""
if [ ${#StagedFiles[@]} -gt 0 ]; then
    STAGED_TMPDIR=$(mktemp -d "${TMPDIR:-/tmp}/staged-quality.XXXXXX")
    # shellcheck disable=SC2154
    trap 'rc=$?; trap - EXIT; rm -f "$STAGED_LIST"; rm -rf "$STAGED_TMPDIR"; exit "$rc"' EXIT

    resolve_staged_quality_cache
    if [ "$STAGED_CACHE_MODE" = "cached" ]; then
        STAGED_CACHE_WORKDIR="$STAGED_CACHE_DIR/$STAGED_CACHE_KEY"
        if ! mkdir -p "$STAGED_CACHE_WORKDIR" 2>/dev/null; then
            warn "cannot create staged-quality cache dir '$STAGED_CACHE_WORKDIR'; falling back to ephemeral staged-quality workspace"
            STAGED_CACHE_MODE="ephemeral"
        else
            if exec {STAGED_CACHE_LOCK_FD}>"$STAGED_CACHE_WORKDIR/lock"; then
                if ! flock -x "$STAGED_CACHE_LOCK_FD"; then
                    warn "cannot lock staged-quality cache '$STAGED_CACHE_WORKDIR/lock'; falling back to ephemeral staged-quality workspace"
                    exec {STAGED_CACHE_LOCK_FD}>&- 2>/dev/null || true
                    STAGED_CACHE_MODE="ephemeral"
                fi
            else
                warn "cannot open staged-quality cache lock '$STAGED_CACHE_WORKDIR/lock'; falling back to ephemeral staged-quality workspace"
                STAGED_CACHE_MODE="ephemeral"
            fi
        fi
    fi

    if [ "$STAGED_CACHE_MODE" = "cached" ]; then
        CHECK_ROOT="$STAGED_CACHE_WORKDIR/tree"
        CLIPPY_TARGET_DIR="$STAGED_CACHE_WORKDIR/target"
        rm -rf "$CHECK_ROOT"
        mkdir -p "$CHECK_ROOT" "$CLIPPY_TARGET_DIR"
    else
        CHECK_ROOT="$STAGED_TMPDIR/tree"
        CLIPPY_TARGET_DIR="$STAGED_TMPDIR/clippy-target"
        mkdir -p "$CHECK_ROOT" "$CLIPPY_TARGET_DIR"
    fi

    if ! git checkout-index --all --prefix="$CHECK_ROOT/"; then
        echo "error: could not materialize staged content" >&2
        exit 1
    fi
fi
```

Update clippy block to use `STAGED_TMPDIR` for logs and `CLIPPY_TARGET_DIR` for
target:

```bash
    clippy_stderr="$STAGED_TMPDIR/clippy-stderr.log"
    filter_stderr="$STAGED_TMPDIR/filter-stderr.log"
    clippy_target_dir="$CLIPPY_TARGET_DIR"
    mkdir -p "$clippy_target_dir"
```

(Keep the rest of the block identical.)

- [ ] **Step 4: Run tests to verify pass**

Run: `cd /var/tmp/opencode/ns-build-efficiency && TMPDIR=/var/tmp/ns-tmp bash scripts/test-staged-quality.sh 2>&1 | tail -40`
Expected: PASS, all existing tests plus new cache tests green.

- [ ] **Step 5: Run shell syntax/lint checks**

Run: `cd /var/tmp/opencode/ns-build-efficiency && bash -n scripts/check-staged-quality.sh && bash -n scripts/test-staged-quality.sh && shellcheck -x scripts/check-staged-quality.sh scripts/test-staged-quality.sh`
Expected: exit 0.

- [ ] **Step 6: Commit**

```bash
git add scripts/check-staged-quality.sh scripts/test-staged-quality.sh
git commit -m "perf: cache staged clippy workspace per worktree"
```

(Use witty Bill Murray-style message per golden rule at actual commit time; keep
scope honest.)

### Task 2: Staged-quality cache safety/concurrency tests

**Files:**

- Modify: `scripts/test-staged-quality.sh`

- [ ] **Step 1: Write failing/coverage tests for fallback and concurrency**

Add:

- `test_cache_inside_repo_falls_back` — set
  `NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$repo/.cache-staged-quality"`, run with
  fake tools; expect exit 0, warning mentions "inside repository" and "fallback",
  and no cache dir used as CARGO_TARGET_DIR (target path is under temp/staged tmp,
  not under `$repo/.cache-staged-quality`).
- `test_cache_disabled_by_env_uses_ephemeral` —
  `NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1` with XDG_CACHE_HOME set; expect exit 0
  and target not under XDG cache.
- `test_cache_concurrent_same_worktree_serializes` — two background runs with fake
  cargo sleeping 0.5s and appending START/END timestamps to a shared log; both
  must exit 0, same cache target, max active count 1.

For the concurrency test, fake cargo:

```bash
cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG.$$"
if [[ "$*" == *"clippy"* ]] && [[ "$*" == *"--message-format=json"* ]]; then
    mkdir -p "$CARGO_TARGET_DIR/debug/deps"
    echo "START $$" >> "$CONC_LOG"
    sleep 0.5
    echo "END $$" >> "$CONC_LOG"
fi
exit 0
CARGO_EOF
```

Assert max overlap 1 with the same awk pattern used by rustc guard tests.

- [ ] **Step 2: Run targeted test(s) first**

Run: `cd /var/tmp/opencode/ns-build-efficiency && TMPDIR=/var/tmp/ns-tmp bash scripts/test-staged-quality.sh 2>&1 | tail -40`
Expected: new tests fail before implementation adjustments (if any), then pass after.

- [ ] **Step 3: Adjust implementation only if needed**

Make only minimal fixes required for the new safety tests (e.g. canonicalization
edge case). Do not weaken existing assertions.

- [ ] **Step 4: Run full staged-quality suite**

Run: `cd /var/tmp/opencode/ns-build-efficiency && TMPDIR=/var/tmp/ns-tmp bash scripts/test-staged-quality.sh`
Expected: all tests pass.

- [ ] **Step 5: Commit**

```bash
git add scripts/check-staged-quality.sh scripts/test-staged-quality.sh
git commit -m "test: pin staged clippy cache safety edges"
```

### Task 3: Configurable rustc slots (TDD)

**Files:**

- Modify: `scripts/test-rustc-memory-guard.sh`
- Modify: `scripts/rustc-memory-guard.sh`

- [ ] **Step 1: Write failing tests**

Add tests:

```bash
test_configured_slots_three_allows_three() {
    local tmpdir lockdir fakec active_log max_active current line pid1 pid2 pid3 pid4
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    active_log="$tmpdir/active.log"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<EOF
#!/usr/bin/env bash
echo "\$\$ START" >> "$active_log"
sleep 2
echo "\$\$ END" >> "$active_log"
exit 0
EOF
    chmod +x "$fakec"
    NEUROSTRATA_RUSTC_SLOTS=3 NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" & pid1=$!
    NEUROSTRATA_RUSTC_SLOTS=3 NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" & pid2=$!
    NEUROSTRATA_RUSTC_SLOTS=3 NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" & pid3=$!
    NEUROSTRATA_RUSTC_SLOTS=3 NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" & pid4=$!
    wait "$pid1" "$pid2" "$pid3" "$pid4"
    max_active=0; current=0
    while IFS= read -r line; do
        if [[ "$line" == *" START" ]]; then current=$((current + 1)); [ "$current" -gt "$max_active" ] && max_active=$current
        elif [[ "$line" == *" END" ]]; then current=$((current - 1)); fi
    done < "$active_log"
    [ "$max_active" -eq 3 ] || { echo "Expected max active 3, got $max_active"; cat "$active_log"; rm -rf "$tmpdir"; return 1; }
    rm -rf "$tmpdir"
    return 0
}

test_invalid_slots_fail_closed() {
    local tmpdir lockdir fakec out exit_code bad
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "fake compiler invoked" >&2
exit 0
EOF
    chmod +x "$fakec"
    for bad in 0 -1 abc 1.5 17 ""; do
        set +e
        out=$(NEUROSTRATA_RUSTC_SLOTS="$bad" NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" 2>&1)
        exit_code=$?
        set -e
        [ "$exit_code" -ne 0 ] || { echo "Expected nonzero for invalid slots '$bad'"; echo "$out"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" != *"fake compiler invoked"* ]] || { echo "compiler invoked for invalid slots '$bad'"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" == *"NEUROSTRATA_RUSTC_SLOTS"* ]] || { echo "diagnostic missing var name for '$bad': $out"; rm -rf "$tmpdir"; return 1; }
    done
    rm -rf "$tmpdir"
    return 0
}
```

Register with `run_test` names:

- `"Configured slots allow three"`
- `"Invalid slots fail closed"`

- [ ] **Step 2: Run to confirm failure**

Run: `cd /var/tmp/opencode/ns-build-efficiency && TMPDIR=/var/tmp/ns-tmp bash scripts/test-rustc-memory-guard.sh 2>&1 | tail -40`
Expected: new tests fail (slots env ignored / no validation).

- [ ] **Step 3: Implement dynamic slots**

In `scripts/rustc-memory-guard.sh`:

- Parse slots before lock creation:

```bash
SLOTS_RAW="${NEUROSTRATA_RUSTC_SLOTS-}"
if [ -z "${SLOTS_RAW+x}" ] || [ -z "$SLOTS_RAW" ] && [ "${NEUROSTRATA_RUSTC_SLOTS+x}" != "x" ]; then
    SLOTS=2
elif [ "${NEUROSTRATA_RUSTC_SLOTS+x}" = "x" ] && [ -z "$SLOTS_RAW" ]; then
    die "NEUROSTRATA_RUSTC_SLOTS is set but empty; expected integer 1..=16" 1
elif [[ ! "$SLOTS_RAW" =~ ^[0-9]+$ ]]; then
    die "NEUROSTRATA_RUSTC_SLOTS='$SLOTS_RAW' is invalid; expected integer 1..=16" 1
elif [ "$SLOTS_RAW" -lt 1 ] || [ "$SLOTS_RAW" -gt 16 ]; then
    die "NEUROSTRATA_RUSTC_SLOTS='$SLOTS_RAW' is out of range; expected integer 1..=16" 1
else
    SLOTS="$SLOTS_RAW"
fi
```

(Use a simple, readable form equivalent to this logic; preserve fail-closed.)

- Replace slot paths with a function/loop:
  - preflight: for each `slot-$i`, ensure creatable/writable.
  - acquisition: iterate `slot-1..slot-N` trying `flock -n`.

Keep existing trap/cleanup/reap/exit behavior unchanged.

- [ ] **Step 4: Run tests**

Run: `cd /var/tmp/opencode/ns-build-efficiency && TMPDIR=/var/tmp/ns-tmp bash scripts/test-rustc-memory-guard.sh`
Expected: all 11 tests pass (9 existing + 2 new).

- [ ] **Step 5: Shell lint**

Run: `cd /var/tmp/opencode/ns-build-efficiency && bash -n scripts/rustc-memory-guard.sh && shellcheck -x scripts/rustc-memory-guard.sh`
Expected: exit 0.

- [ ] **Step 6: Commit**

```bash
git add scripts/rustc-memory-guard.sh scripts/test-rustc-memory-guard.sh
git commit -m "perf: make rustc semaphore slots configurable"
```

### Task 4: CI rust-cache/Lean/Kani caches (TDD via shell assertions)

**Files:**

- Modify: `scripts/test-staged-quality.sh` (or the existing CI-wiring test if more appropriate; prefer extending existing `test_quality_suites_are_wired_into_ci` only if scope fits, otherwise add a focused new test)
- Modify: `.github/workflows/ci.yml`

- [ ] **Step 1: Add failing CI wiring assertions**

Add a focused test `test_ci_caches_are_pinned_and_scoped` in
`scripts/test-staged-quality.sh` that reads `.github/workflows/ci.yml` and
asserts:

- `Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0` appears 3 times
  (build/test/test-report) or at least once per those job sections by name.
- `actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9` appears for elan,
  `.lake`, and kani paths.
- `~/.elan` key includes `proofs/lean-toolchain`.
- `proofs/.lake` key includes `proofs/lakefile.lean` and `proofs/lean-toolchain`.
- Kani cache key includes `0.68.0`.
- no `continue-on-error` added by diff context? (at least assert the new cache
  steps do not contain `continue-on-error`).
- Existing `continue-on-error: true` remains only for report-only test step
  (`platform_tests`).

Use simple `grep`/`awk`/`python3 -c 'import yaml'` not required; prefer shell/grep
checks. If python3 is unavailable, grep-only is acceptable.

Register the test.

- [ ] **Step 2: Run to confirm failure**

Run: `cd /var/tmp/opencode/ns-build-efficiency && TMPDIR=/var/tmp/ns-tmp bash scripts/test-staged-quality.sh 2>&1 | tail -40`
Expected: FAIL because cache steps/pins not present.

- [ ] **Step 3: Edit `.github/workflows/ci.yml`**

Add rust-cache to `build` after wrapper-disable step:

```yaml
- name: Cache Rust dependencies
  uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2.9.3
```

Add rust-cache to `test` before Lean install:

```yaml
- name: Cache Rust dependencies
  uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2.9.3
```

Add Lean/Kani caches before existing install steps:

```yaml
- name: Cache Lean toolchain
  id: cache-elan
  uses: actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0
  with:
    path: ~/.elan
    key: ${{ runner.os }}-elan-${{ hashFiles('proofs/lean-toolchain') }}

- name: Cache Lean build outputs
  uses: actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0
  with:
    path: proofs/.lake
    key: ${{ runner.os }}-lake-${{ hashFiles('proofs/lean-toolchain', 'proofs/lakefile.lean', 'proofs/lake-manifest.json', 'proofs/**/*.lean') }}
    restore-keys: |
      ${{ runner.os }}-lake-${{ hashFiles('proofs/lean-toolchain', 'proofs/lakefile.lean', 'proofs/lake-manifest.json') }}-

- name: Cache Kani
  uses: actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9 # v6.1.0
  with:
    path: |
      ~/.kani
      ~/.cargo/bin/kani
    key: ${{ runner.os }}-kani-0.68.0-${{ hashFiles('proofs/scripts/extract-aeneas.sh', 'scripts/kani-mutation-check.sh') }}
```

Add rust-cache to `test-report` before the report-only test step:

```yaml
- name: Cache Rust dependencies
  uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2.9.3
```

Do not touch jobs `plugins`, `web-ui`, `scripts`, `staged-quality`.

- [ ] **Step 4: Run tests and YAML sanity**

Run: `cd /var/tmp/opencode/ns-build-efficiency && TMPDIR=/var/tmp/ns-tmp bash scripts/test-staged-quality.sh 2>&1 | tail -40`
Expected: PASS.

Run: `cd /var/tmp/opencode/ns-build-efficiency && python3 -c "import yaml, pathlib; yaml.safe_load(pathlib.Path('.github/workflows/ci.yml').read_text()); print('yaml-ok')"`
Expected: `yaml-ok`.

- [ ] **Step 5: Commit**

```bash
git add .github/workflows/ci.yml scripts/test-staged-quality.sh
git commit -m "ci: cache rust lean and kani dependencies"
```

### Task 5: Docs

**Files:**

- Modify: `docs/features-api/ops/building.md`

- [ ] **Step 1: Update building docs**

Edit `docs/features-api/ops/building.md`:

- In "Bounded compiler concurrency", keep default-2 invariant and add
  `NEUROSTRATA_RUSTC_SLOTS` (default 2, integer `1..=16`, fail-closed validation,
  memory-risk warning). Explain `CARGO_BUILD_JOBS` can be raised independently to
  parallelize C++/build-script work while the wrapper still caps live `rustc`
  processes; give example:

```bash
NEUROSTRATA_RUSTC_SLOTS=4 CARGO_BUILD_JOBS=8 cargo build --release --locked
```

Include warning that raising either value increases peak memory and OOM risk.

- Add "Staged-quality cache" subsection: default
  `${XDG_CACHE_HOME:-$HOME/.cache}/neurostrata/staged-quality/<git-dir-hash>/`,
  per-worktree key from git dir, `tree/` recreated from staged index each run,
  `target/` reused for clippy deps/build scripts, logs remain ephemeral, no
  project/index writes, cache-inside-repo rejected, missing flock/no-cache/unusable
  cache falls back to ephemeral mode with warning. Cleanup:

```bash
rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/neurostrata/staged-quality"
```

- Replace CI paragraph's "every run cold — nothing is cached between them" with
  accurate text: CI pins `Swatinem/rust-cache` (Rust dependency artifacts) for
  `build`, `test`, and `test-report`, and pins `actions/cache` for `~/.elan`,
  `proofs/.lake`, and Kani install artifacts in `test`; caches are key-invalidated
  and subject to GitHub Actions' 10 GiB per-repo cache eviction/LRU. Keep observed
  cold timings as cold-run reference.
- Add Docker note: `Dockerfile.build` runtime workflow already uses named `/target`
  and `/cargo` volumes and bind-mounts source; cargo-chef/BuildKit layer caching
  does not apply to that workflow.

- [ ] **Step 2: Format/lint docs**

Run: `cd /var/tmp/opencode/ns-build-efficiency && npx prettier --check docs/features-api/ops/building.md docs/superpowers/specs/2026-12-18-build-compile-efficiency-design.md docs/superpowers/plans/2026-12-18-build-compile-efficiency.md`
Expected: PASS (or run `npx prettier --write ...` then re-check).

- [ ] **Step 3: Commit**

```bash
git add docs/features-api/ops/building.md
git commit -m "docs: document staged clippy cache and ci caches"
```

### Task 6: Full local verification and evidence

**Files:**

- No code changes expected; record evidence in commit/PR notes.

- [ ] **Step 1: Run targeted script suites**

Run:

```bash
cd /var/tmp/opencode/ns-build-efficiency
TMPDIR=/var/tmp/ns-tmp bash scripts/test-staged-quality.sh
TMPDIR=/var/tmp/ns-tmp bash scripts/test-rustc-memory-guard.sh
node --test scripts/test-clippy-staged-diagnostics.mjs
bash -n scripts/check-staged-quality.sh scripts/rustc-memory-guard.sh scripts/test-staged-quality.sh scripts/test-rustc-memory-guard.sh
shellcheck -x scripts/check-staged-quality.sh scripts/rustc-memory-guard.sh scripts/test-staged-quality.sh scripts/test-rustc-memory-guard.sh
```

Expected: all pass.

- [ ] **Step 2: Validate workflow YAML**

Run: `cd /var/tmp/opencode/ns-build-efficiency && python3 -c "import yaml,pathlib; yaml.safe_load(pathlib.Path('.github/workflows/ci.yml').read_text()); print('yaml-ok')"`
Expected: `yaml-ok`.

- [ ] **Step 3: Benchmark evidence (fixture proof required)**

Required evidence: staged-quality test proves warm second run reuses same stable
`CHECK_ROOT` and `CARGO_TARGET_DIR` and sees updated staged content. Capture the
passing test output lines in the final handoff.

Optional (if feasible, record but do not block on environment variance): run a real
staged clippy twice on this worktree with cache enabled and record wall-clock:

```bash
cd /var/tmp/opencode/ns-build-efficiency
export NEUROSTRATA_RUSTC_LOCK_DIR=/var/tmp/neurostrata-rustc-hooks-$(id -u)
export CARGO_BUILD_JOBS=4
# run a harmless staged-quality check twice; record timings
/usr/bin/time -p bash scripts/check-staged-quality.sh   # first (may be cold/warm depending state)
/usr/bin/time -p bash scripts/check-staged-quality.sh   # second should reuse cache
```

If not feasible/too slow on this host, record "not run" with reason; fixture proof
remains the acceptance evidence.

- [ ] **Step 4: Real pre-commit hook commit (no --no-verify)**

Make a small real commit on the branch (or the final docs commit) with the real
hook active. Do not use `--no-verify`.

```bash
cd /var/tmp/opencode/ns-build-efficiency
export NEUROSTRATA_RUSTC_LOCK_DIR=/var/tmp/neurostrata-rustc-hooks-$(id -u)
export CARGO_BUILD_JOBS=4
git commit -m "<witty bill murray message>"
```

Expected: pre-commit hook runs `scripts/check-staged-quality.sh`, passes, commit
created.

- [ ] **Step 5: Independent review before any push/PR**

Run independent review (subagent/reviewer) against the final diff with the spec as
rubric. Resolve all findings. Only after 100% complete: push/PR per owner flow.

## Verification matrix

| Requirement                                         | Proof                                                                                  |
| --------------------------------------------------- | -------------------------------------------------------------------------------------- |
| Warm staged clippy reuses stable tree+target        | `test_cache_reuses_stable_paths_and_exact_staged_content`                              |
| Exact staged content incl. partial stage + deletion | same test inspects staged content and deleted-file absence                             |
| No project/index writes                             | existing hash tests + new cache test worktree/index assertions                         |
| Cache-inside-repo rejected/fallback                 | `test_cache_inside_repo_falls_back`                                                    |
| No-cache env fallback                               | `test_cache_disabled_by_env_uses_ephemeral`                                            |
| Same-worktree concurrency safe                      | `test_cache_concurrent_same_worktree_serializes`                                       |
| Flock unavailable falls back                        | code path + explicit warning (Linux CI exercises flock path; macOS fallback by design) |
| Rustc default cap 2 unchanged                       | existing `test_concurrent_limit_two` / config test                                     |
| Slots=3 allows 3                                    | `test_configured_slots_three_allows_three`                                             |
| Invalid slots fail closed                           | `test_invalid_slots_fail_closed`                                                       |
| CI rust-cache pinned in 3 Rust jobs                 | `test_ci_caches_are_pinned_and_scoped`                                                 |
| Lean/Kani caches pinned in test job                 | same test                                                                              |
| No continue-on-error added                          | same test / diff inspection                                                            |
| YAML valid                                          | `python3 -c ... yaml.safe_load ...`                                                    |
| Docs accurate                                       | prettier check + review against spec                                                   |

## Notes for implementer

- `scripts/check-staged-quality.sh` currently traps twice; preserve trap semantics.
- `clippy-staged-diagnostics.mjs` needs no code change; it already accepts
  `--root` and `--dep-info-root`.
- Do not delete persistent cache on any failure path.
- Keep all action pins as full SHAs.
- Do not touch `formal_kernel`/proofs; no runtime invariants changed.
