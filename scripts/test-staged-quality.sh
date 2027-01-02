#!/usr/bin/env bash
# Integration tests for scripts/check-staged-quality.sh
# Verifies staged routing, argument boundaries, filtering, missing-tool diagnostics,
# failure propagation, and unchanged file/index hashes.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT_PATH="$REPO_ROOT/scripts/check-staged-quality.sh"
HOOK_SCRIPT_PATH="$REPO_ROOT/scripts/hooks/pre-commit"

# Keep default fixture runs out of the real user cache. Tests that exercise
# cache resolution set their own NEUROSTRATA_STAGED_QUALITY_CACHE_DIR or
# XDG_CACHE_HOME (with the suite override cleared) for their invocation.
SUITE_TMP=$(mktemp -d "${TMPDIR:-/tmp}/staged-quality-tests.XXXXXX")
trap 'rm -rf "$SUITE_TMP"' EXIT
export NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$SUITE_TMP/staged-quality-cache"

# Write a single-line source map (~500 KB, no trailing newline) to exercise
# the routing loop's large-file fast path.
write_large_source_map() {
    local path="$1" size="${2:-500000}"
    mkdir -p "$(dirname "$path")"
    {
        printf '{"version":3,"sources":["demo.ts"],"names":[],"mappings":"'
        head -c "$size" /dev/zero | tr '\0' 'A'
        printf '"}'
    } > "$path"
}

# Create fake tool wrappers that log invocations to FAKE_TOOL_LOG
setup_fake_tools() {
    local bindir="$1"
    mkdir -p "$bindir"

    cat > "$bindir/rustfmt" <<'RUSTFMT_EOF'
#!/usr/bin/env bash
echo "rustfmt $*" >> "$FAKE_TOOL_LOG"
for arg in "$@"; do
    case "$arg" in
        --edition|2021|2024|2018|2015|--config|skip_children=true|--check) ;;
        *) echo "  file: $arg" >> "$FAKE_TOOL_LOG" ;;
    esac
done
exit 0
RUSTFMT_EOF
    chmod +x "$bindir/rustfmt"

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
    echo '{"reason":"compiler-message","message":{"spans":[{"file_name":"src/unstaged.rs","is_primary":true}],"message":"warning: unused variable","code":{"code":"unused_variables"},"level":"warning","rendered":"warning: unused variable: `y`\n --> src/unstaged.rs:1:10\n"}}'
    exit 0
fi
echo "cargo: unknown subcommand" >&2
exit 1
CARGO_EOF
    chmod +x "$bindir/cargo"

    cat > "$bindir/shellcheck" <<'SH_EOF'
#!/usr/bin/env bash
echo "shellcheck $*" >> "$FAKE_TOOL_LOG"
exit 0
SH_EOF
    chmod +x "$bindir/shellcheck"

    cat > "$bindir/prettier" <<'PRETTIER_EOF'
#!/usr/bin/env bash
echo "prettier $*" >> "$FAKE_TOOL_LOG"
exit 0
PRETTIER_EOF
    chmod +x "$bindir/prettier"

    # Local-only Prettier resolution: the quality script resolves
    # node_modules/.bin/prettier relative to the repo.  bindir is always
    # $tmpdir/bin, so repo is $tmpdir/repo.
    local repo_dir
    repo_dir="$(dirname "$bindir")/repo"
    mkdir -p "$repo_dir/node_modules/.bin"
    cp "$bindir/prettier" "$repo_dir/node_modules/.bin/prettier"
}

# Test helper: run script in temp repo
run_test_repo() {
    local setup_fn="$1"; shift
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"

    "$setup_fn" "$repo"

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    echo "EXIT:$exit_code"
    cat "$tmpdir/out.log"
    cat "$FAKE_TOOL_LOG" 2>/dev/null || true

    cd - >/dev/null
    rm -rf "$tmpdir"
    return $exit_code
}

TESTS_RUN=0
TESTS_PASSED=0
TESTS_FAILED=0

fail() { echo "FAIL: $1" >&2; TESTS_FAILED=$((TESTS_FAILED + 1)); }
pass() { echo "PASS: $1"; TESTS_PASSED=$((TESTS_PASSED + 1)); }
run_test() { local name="$1"; shift; TESTS_RUN=$((TESTS_RUN + 1)); echo "--- Test: $name ---"; if "$@"; then pass "$name"; else fail "$name"; fi; }

# Test 1: Staged routing table
test_staged_routing() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    echo 'fn main() {}' > "$repo/src/main.rs"
    echo '{"key": "value"}' > "$repo/config.json"

    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs config.json

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    grep -Eq "rustfmt --edition 2021 --config skip_children=true --check (\./)?src/main.rs" "$FAKE_TOOL_LOG" || {
        echo "rustfmt not called correctly" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1;
    }
    grep -q "cargo clippy --workspace --all-targets --locked --message-format=json" "$FAKE_TOOL_LOG" || {
        echo "cargo clippy not called correctly" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1;
    }
    grep -Eq "prettier --check( --)? (\./)?config.json" "$FAKE_TOOL_LOG" || {
        echo "prettier not called for JSON" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1;
    }
    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 2: Whitespace-safe arguments (spaces)
test_whitespace_safe_args() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"

    touch "src/a b.rs"
    touch 'src/c d.rs'
    touch 'src/e f.rs'
    git add "src/a b.rs" "src/c d.rs" "src/e f.rs"

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    local count
    count=$(grep -c "  file: " "$FAKE_TOOL_LOG" 2>/dev/null || true); count=$(printf '%s' "$count" | tr -d '[:space:]'); [ -n "$count" ] || count=0
    [ "$count" -eq 3 ] || { echo "Expected 3 rustfmt file args, got $count" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 3: Deleted and internal files excluded
test_deleted_and_internal_filtering() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    echo 'fn main() {}' > "$repo/src/lib.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/lib.rs
    git commit -q -m "initial"

    git rm src/lib.rs >/dev/null
    mkdir -p "$repo/.NeuroStrata" "$repo/src"
    echo 'internal' > "$repo/.NeuroStrata/state.json"
    git add .NeuroStrata/state.json

    echo 'fn foo() {}' > "$repo/src/new.rs"
    git add src/new.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    local count
    count=$(grep -c "file: .*new.rs" "$FAKE_TOOL_LOG" 2>/dev/null || true); count=$(printf '%s' "$count" | tr -d '[:space:]'); [ -n "$count" ] || count=0
    [ "$count" -eq 1 ] || { echo "Expected 1 call for new.rs, got $count" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    ! grep -q "file: .*lib.rs" "$FAKE_TOOL_LOG" || { echo "rustfmt called for deleted file" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    ! grep -q ".NeuroStrata" "$FAKE_TOOL_LOG" || { echo "tools called for .NeuroStrata/" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 4: Missing cargo tool -> nonzero exit with diagnostic
test_missing_tool_diagnostic() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    mkdir -p "$bindir"
    cat > "$bindir/rustfmt" <<'RF_EOF'
#!/usr/bin/env bash
echo "rustfmt $*" >> "$FAKE_TOOL_LOG"
exit 0
RF_EOF
    chmod +x "$bindir/rustfmt"

    mkdir -p "$repo/src"
    echo 'fn main() {}' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -ne 0 ] || { echo "Expected nonzero exit when cargo missing" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    grep -qi "cargo" "$tmpdir/out.log" || { echo "Missing tool diagnostic should mention cargo" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 5: Tool failure propagates
test_tool_failure_propagates() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    cat > "$bindir/rustfmt" <<'RF_EOF'
#!/usr/bin/env bash
echo "rustfmt $*" >> "$FAKE_TOOL_LOG"
exit 1
RF_EOF
    chmod +x "$bindir/rustfmt"

    mkdir -p "$repo/src"
    echo 'fn main() {}' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -ne 0 ] || { echo "Expected nonzero exit when rustfmt fails" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 6: Unchanged file/index hashes
test_unchanged_hashes() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    echo 'fn main() {}' > "$repo/src/main.rs"
    echo '{"key": "value"}' > "$repo/config.json"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs config.json

    local index_before worktree_before index_after worktree_after
    index_before=$(git diff --cached --binary | sha256sum | cut -d' ' -f1)
    worktree_before=$(git ls-files -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    index_after=$(git diff --cached --binary | sha256sum | cut -d' ' -f1)
    worktree_after=$(git ls-files -z | xargs -0 sha256sum | sha256sum | cut -d' ' -f1)

    [ $exit_code -eq 0 ] || { echo "Expected exit 0" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    [ "$index_before" = "$index_after" ] || { echo "Index hash changed!" >&2; return 1; }
    [ "$worktree_before" = "$worktree_after" ] || { echo "Worktree hash changed!" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 7: No generated bundle formatting (dist/ excluded)
test_no_generated_bundle() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo"
    echo 'console.log("hi")' > "$repo/app.js"
    mkdir -p "$repo/dist"
    echo '/* bundled */' > "$repo/dist/bundle.js"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add app.js dist/bundle.js

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    grep -Eq "prettier --check( --)? (\./)?app.js" "$FAKE_TOOL_LOG" || { echo "prettier not called for app.js" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    ! grep -q "dist/bundle.js" "$FAKE_TOOL_LOG" || { echo "prettier called for dist/bundle.js" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 8: Clippy staged vs unrelated diagnostics
test_clippy_staged_vs_unrelated() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    mkdir -p "$bindir"
    cat > "$bindir/rustfmt" <<'RF_EOF'
#!/usr/bin/env bash
echo "rustfmt $*" >> "$FAKE_TOOL_LOG"
exit 0
RF_EOF
    chmod +x "$bindir/rustfmt"

    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG"
if [[ "$*" == *"clippy"* ]] && [[ "$*" == *"--message-format=json"* ]]; then
    echo '{"reason":"compiler-message","message":{"spans":[{"file_name":"src/staged.rs","is_primary":true}],"message":"warning: unused variable: `x`","code":{"code":"unused_variables"},"level":"warning","rendered":"warning: unused variable: `x`\n --> src/staged.rs:1:10\n"}}'
    exit 0
fi
exit 1
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo/src"
    echo 'fn main() {}' > "$repo/src/staged.rs"
    echo 'fn other() {}' > "$repo/src/unstaged.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/staged.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -ne 0 ] || { echo "Expected nonzero exit for staged clippy warning" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    grep -q "unused variable" "$tmpdir/out.log" || { echo "Staged diagnostic not printed" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 9: Clippy does NOT run when only non-Rust files are staged
test_clippy_skipped_without_rust_or_cargo() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo"
    echo '{"key":"value"}' > "$repo/config.json"
    echo '# hi' > "$repo/README.md"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add config.json README.md

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    ! grep -q "cargo clippy" "$FAKE_TOOL_LOG" 2>/dev/null || { echo "cargo clippy ran without staged Rust/Cargo files" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 10: Cargo.toml alone triggers clippy
test_clippy_runs_for_cargo_manifest() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo"
    echo '[package]' > "$repo/Cargo.toml"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add Cargo.toml

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    grep -q "cargo clippy --workspace --all-targets --locked --message-format=json" "$FAKE_TOOL_LOG" || { echo "cargo clippy not triggered by staged Cargo.toml" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }
    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 11: cargo emits no stdout and exits 1 -> runner fails due to cargo status
test_cargo_exit1_no_stdout() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    mkdir -p "$bindir"
    cat > "$bindir/rustfmt" <<'RF_EOF'
#!/usr/bin/env bash
echo "rustfmt $*" >> "$FAKE_TOOL_LOG"
exit 0
RF_EOF
    chmod +x "$bindir/rustfmt"

    # cargo clippy: no stdout at all, exit 1 (warning-level error)
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG"
if [[ "$*" == *"clippy"* ]] && [[ "$*" == *"--message-format=json"* ]]; then
    echo "error: could not compile due to 1 warning" >&2
    exit 1
fi
exit 1
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo/src"
    echo 'fn main() {}' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -ne 0 ] || { echo "Expected nonzero exit for cargo exit 1 with no stdout" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    grep -q "cargo clippy failed (exit 1)" "$tmpdir/out.log" || { echo "Expected cargo clippy failure diagnostic" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    # exact fake invocation preserved
    grep -q "cargo clippy --workspace --all-targets --locked --message-format=json" "$FAKE_TOOL_LOG" || { echo "cargo clippy invocation changed" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 12: PATH prettier exists but local node_modules/.bin/prettier absent -> fail with npm ci, PATH never runs
test_local_prettier_mandatory() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    mkdir -p "$bindir"
    cat > "$bindir/prettier" <<'P_EOF'
#!/usr/bin/env bash
echo "PATH_PRETTIER_EXECUTED $*" >> "$FAKE_TOOL_LOG"
exit 0
P_EOF
    chmod +x "$bindir/prettier"

    mkdir -p "$repo"
    echo '{"key":"value"}' > "$repo/config.json"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add config.json

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -ne 0 ] || { echo "Expected nonzero exit when local prettier missing" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    grep -q "required tool 'prettier' not found" "$tmpdir/out.log" || { echo "Missing prettier setup diagnostic" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    grep -Fxq "  npm ci" "$tmpdir/out.log" || { echo "Setup hint must be exactly 'npm ci'" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    ! grep -q "PATH_PRETTIER_EXECUTED" "$FAKE_TOOL_LOG" 2>/dev/null || { echo "PATH prettier executed despite local-only requirement" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 7: quality failure propagates nonzero and ledger unchanged on failure
# (delegation from pre-commit hook into project's check-staged-quality.sh)
test_pre_commit_hook_delegation_quality_failure_propagates_nonzero_ledger_unchanged() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    mkdir -p "$bindir"

    # A fake check-staged-quality.sh that fails with exit 1 and does NOT touch ledger
    cat > "$bindir/check-staged-quality.sh" <<'EOF'
#!/usr/bin/env bash
exit 1
EOF
    chmod +x "$bindir/check-staged-quality.sh"

    # Use a fake rustfmt to avoid real tool dependency
    cat > "$bindir/rustfmt" <<'RF_EOF'
#!/usr/bin/env bash
exit 0
RF_EOF
    chmod +x "$bindir/rustfmt"

    mkdir -p "$repo/src"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    echo 'fn main() {}' > "$repo/src/main.rs"
    git add "$repo/src/main.rs"

    # Set PATH so that our fake check-staged-quality.sh is not used by SCRIPT_PATH.
    # The pre-commit hook delegates by running "$ROOT/scripts/check-staged-quality.sh"
    # which is the repository's real script, not PATH.
    # So we will copy our fake script into the repo's scripts/ to replace it.
    mkdir -p "$repo/scripts"
    cp "$bindir/check-staged-quality.sh" "$repo/scripts/check-staged-quality.sh"
    chmod +x "$repo/scripts/check-staged-quality.sh"

    # Also install the pre-commit hook from the repository to the .git/hooks
    mkdir -p "$repo/.git/hooks"
    # Use the current working directory's scripts/hooks/pre-commit (the one we edited)
    HOOK_SRC="$HOOK_SCRIPT_PATH"
    if [ -f "$HOOK_SRC" ]; then
        cp "$HOOK_SRC" "$repo/.git/hooks/pre-commit"
        chmod +x "$repo/.git/hooks/pre-commit"
    else
        echo "warning: pre-commit hook source not found at $HOOK_SRC" >&2
    fi

    # Run the pre-commit hook
    PATH="$bindir:$PATH" bash "$repo/.git/hooks/pre-commit" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    # Expect nonzero exit (failure)
    if [ $exit_code -eq 0 ]; then
        echo "pre-commit delegation failure should exit nonzero" >&2
        cat "$tmpdir/out.log"
        rm -rf "$tmpdir"
        return 1
    fi

    # Expect ledger unchanged (if any). We expect no .NeuroStrata/session_queries.json
    # because the hook should exit before writing.
    local ledger="$repo/.NeuroStrata/session_queries.json"
    if [ -f "$ledger" ]; then
        echo "pre-commit delegation with quality failure should not write ledger" >&2
        cat "$ledger"
        rm -rf "$tmpdir"
        return 1
    fi

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 8: successful quality preserves existing graph-ledger writes/warnings
test_pre_commit_hook_delegation_quality_success_preserves_ledger() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    mkdir -p "$bindir"

    # A fake check-staged-quality.sh that succeeds and does not change ledger
    cat > "$bindir/check-staged-quality.sh" <<'EOF'
#!/usr/bin/env bash
# Successful, no ledger writes (only reads or writes that preserve existing)
exit 0
EOF
    chmod +x "$bindir/check-staged-quality.sh"

    cat > "$bindir/rustfmt" <<'RF_EOF'
#!/usr/bin/env bash
exit 0
RF_EOF
    chmod +x "$bindir/rustfmt"

    mkdir -p "$repo/src"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    echo 'fn main() {}' > "$repo/src/main.rs"
    git add "$repo/src/main.rs"

    # Copy fake quality script into repo's scripts/
    mkdir -p "$repo/scripts"
    cp "$bindir/check-staged-quality.sh" "$repo/scripts/check-staged-quality.sh"
    chmod +x "$repo/scripts/check-staged-quality.sh"

    # Create an existing ledger entry
    mkdir -p "$repo/.NeuroStrata"
    local ledger="$repo/.NeuroStrata/session_queries.json"
    cat > "$ledger" <<'LEDGER'
{
  "namespace": "testproj",
  "queries": [
    {
      "ts": 1234567890,
      "tool": "pre-commit",
      "query": "src/main.rs",
      "domains": ["src/main.rs"],
      "returned_ids": ["some-id"],
      "governed_prefixes": ["src/main.rs"]
    }
  ]
}
LEDGER

    # Install the pre-commit hook
    mkdir -p "$repo/.git/hooks"
    HOOK_SRC="$HOOK_SCRIPT_PATH"
    if [ -f "$HOOK_SRC" ]; then
        cp "$HOOK_SRC" "$repo/.git/hooks/pre-commit"
        chmod +x "$repo/.git/hooks/pre-commit"
    fi

    # Run the hook
    PATH="$bindir:$PATH" bash "$repo/.git/hooks/pre-commit" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    # Expect success exit
    if [ $exit_code -ne 0 ]; then
        echo "pre-commit delegation with successful quality should exit 0, got $exit_code" >&2
        cat "$tmpdir/out.log"
        rm -rf "$tmpdir"
        return 1
    fi

    # Expect ledger unchanged (same content)
    local ledger_content
    ledger_content=$(cat "$ledger")
    if ! echo "$ledger_content" | jq -e '.queries | length == 1' >/dev/null 2>&1; then
        echo "ledger should retain exactly one entry after successful quality" >&2
        rm -rf "$tmpdir"
        return 1
    fi

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test 9: absent quality script warns honestly and writes no fabricated ledger row
test_pre_commit_hook_delegation_absent_quality_script() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    mkdir -p "$bindir"

    cat > "$bindir/rustfmt" <<'RF_EOF'
#!/usr/bin/env bash
exit 0
RF_EOF
    chmod +x "$bindir/rustfmt"

    mkdir -p "$repo/src"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    echo 'fn main() {}' > "$repo/src/main.rs"
    git add "$repo/src/main.rs"

    # Do NOT copy any check-staged-quality.sh into repo's scripts/
    # The pre-commit hook's generic path: "scripts/check-staged-quality.sh" will be missing.

    # Install the pre-commit hook
    mkdir -p "$repo/.git/hooks"
    HOOK_SRC="$HOOK_SCRIPT_PATH"
    if [ -f "$HOOK_SRC" ]; then
        cp "$HOOK_SRC" "$repo/.git/hooks/pre-commit"
        chmod +x "$repo/.git/hooks/pre-commit"
    fi

    # Run the hook
    PATH="$bindir:$PATH" bash "$repo/.git/hooks/pre-commit" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    # Expect success exit because there is nothing to fail (no quality script)
    if [ $exit_code -ne 0 ]; then
        echo "pre-commit delegation with no quality script should exit 0, got $exit_code" >&2
        cat "$tmpdir/out.log"
        rm -rf "$tmpdir"
        return 1
    fi

    # Spec §6 R6.1: the hook must not fabricate `tool:"pre-commit"` rows for
    # staged files with no real graph lookup. It may create an empty ledger and
    # emit an honest warning — nothing more.
    local ledger="$repo/.NeuroStrata/session_queries.json"
    if [ ! -f "$ledger" ]; then
        echo "pre-commit delegation without quality script should still create ledger" >&2
        rm -rf "$tmpdir"
        return 1
    fi

    local queries_count
    queries_count=$(jq -r '.queries | length' "$ledger")
    if [ "$queries_count" -ne 0 ]; then
        echo "hook must not fabricate ledger rows (found $queries_count)" >&2
        cat "$ledger" >&2
        rm -rf "$tmpdir"
        return 1
    fi
    if jq -e '.queries[] | select(.tool == "pre-commit")' "$ledger" >/dev/null 2>&1; then
        echo "hook wrote a synthetic tool:pre-commit row" >&2
        rm -rf "$tmpdir"
        return 1
    fi
    if ! grep -q "no recorded NeuroStrata graph/memory lookup" "$tmpdir/out.log"; then
        echo "hook should emit an honest missing-lookup warning" >&2
        cat "$tmpdir/out.log" >&2
        rm -rf "$tmpdir"
        return 1
    fi

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Tests 18-19: tools consume staged blobs, never divergent worktree content
setup_partial_staging_repo() {
    local repo="$1"
    local bindir="$2"
    setup_fake_tools "$bindir"
    cat > "$bindir/rustfmt" <<'RF_EOF'
#!/usr/bin/env bash
echo "rustfmt $*" >> "$FAKE_TOOL_LOG"
for file; do
    if [ -f "$file" ] && grep -q 'let x=1' "$file"; then
        echo "unformatted staged Rust" >&2
        exit 1
    fi
done
exit 0
RF_EOF
    chmod +x "$bindir/rustfmt"
    mkdir -p "$repo/src"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
}

test_bad_staged_rust_fails_despite_formatted_worktree() {
    local tmpdir repo bindir exit_code
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_partial_staging_repo "$repo" "$bindir"
    printf 'fn main(){let x=1;}\n' > src/main.rs
    git add src/main.rs
    printf 'fn main() {\n    let x = 1;\n}\n' > src/main.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?
    [ $exit_code -ne 0 ] || { echo "Bad staged blob passed behind formatted worktree" >&2; cd - >/dev/null; return 1; }
    grep -q "unformatted staged Rust" "$tmpdir/out.log" || { echo "Rustfmt did not read staged blob" >&2; cd - >/dev/null; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}

test_good_staged_rust_passes_despite_bad_worktree() {
    local tmpdir repo bindir exit_code
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_partial_staging_repo "$repo" "$bindir"
    printf 'fn main() {\n    let x = 1;\n}\n' > src/main.rs
    git add src/main.rs
    printf 'fn main(){let x=1;}\n' > src/main.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?
    [ $exit_code -eq 0 ] || { echo "Good staged blob rejected due to worktree content" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}

# Test 20: extensionless staged Bash hooks are syntax-checked and shellchecked
test_extensionless_bash_hook_is_checked() {
    local tmpdir repo bindir exit_code
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/shellcheck" <<'SC_EOF'
#!/usr/bin/env bash
echo "shellcheck $*" >> "$FAKE_TOOL_LOG"
for file; do
    if [ -f "$file" ] && grep -q 'echo $unquoted' "$file"; then
        echo "SC2086: quote staged hook expansion" >&2
        exit 1
    fi
done
exit 0
SC_EOF
    chmod +x "$bindir/shellcheck"
    mkdir -p "$repo/hooks"
    # shellcheck disable=SC2016  # fixture intentionally contains an unquoted expansion
    printf '#!/usr/bin/env bash\necho $unquoted\n' > "$repo/hooks/pre-commit"
    chmod +x "$repo/hooks/pre-commit"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add hooks/pre-commit

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?
    [ $exit_code -ne 0 ] || { echo "Extensionless Bash hook skipped ShellCheck" >&2; cd - >/dev/null; return 1; }
    grep -q "hooks/pre-commit" "$FAKE_TOOL_LOG" || { echo "Hook was not passed to ShellCheck" >&2; cd - >/dev/null; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}

# Direct /usr/bin interpreter paths must stay in the ShellCheck scan (#330).
test_direct_usr_bin_shebang_is_checked() {
    local shebang tmpdir repo bindir exit_code
    for shebang in '#!/usr/bin/bash' '#!/usr/bin/sh'; do
        tmpdir=$(mktemp -d)
        repo="$tmpdir/repo"
        bindir="$tmpdir/bin"
        export FAKE_TOOL_LOG="$tmpdir/tool.log"
        setup_fake_tools "$bindir"
        cat > "$bindir/shellcheck" <<'SC_EOF'
#!/usr/bin/env bash
echo "shellcheck $*" >> "$FAKE_TOOL_LOG"
for file; do
    if [ -f "$file" ] && grep -q 'echo $unquoted' "$file"; then
        echo "SC2086: quote staged hook expansion" >&2
        exit 1
    fi
done
exit 0
SC_EOF
        chmod +x "$bindir/shellcheck"
        mkdir -p "$repo/hooks"
        # shellcheck disable=SC2016  # fixture intentionally contains an unquoted expansion
        printf '%s\necho $unquoted\n' "$shebang" > "$repo/hooks/pre-commit"
        chmod +x "$repo/hooks/pre-commit"
        cd "$repo"
        git init -q
        git config user.email "test@test.com"
        git config user.name "Test"
        git add hooks/pre-commit
        PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
        exit_code=$?
        [ "$exit_code" -ne 0 ] || {
            echo "Direct /usr/bin shebang skipped ShellCheck: $shebang" >&2
            cd - >/dev/null
            rm -rf "$tmpdir"
            return 1
        }
        grep -q "hooks/pre-commit" "$FAKE_TOOL_LOG" || {
            echo "Hook was not passed to ShellCheck: $shebang" >&2
            cd - >/dev/null
            rm -rf "$tmpdir"
            return 1
        }
        cd - >/dev/null
        rm -rf "$tmpdir"
    done
}
# Test 23: the shell gate lints the release-reference scripts themselves (#338)
test_release_reference_scripts_pass_shell_gate() {
    local tmpdir repo bindir exit_code real_shellcheck
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    real_shellcheck=$(command -v shellcheck || true)
    if [ -z "$real_shellcheck" ]; then
        echo "shellcheck is required by the staged-quality gate but was not found" >&2
        rm -rf "$tmpdir"
        return 1
    fi
    # A fake exit 0 would hide real findings; delegate to the real binary so
    # this exercises the gate's own invocation, and log it so the test proves
    # both files were linted rather than skipped.
    cat > "$bindir/shellcheck" <<SC_EOF
#!/usr/bin/env bash
echo "shellcheck \$*" >> "\$FAKE_TOOL_LOG"
exec "$real_shellcheck" "\$@"
SC_EOF
    chmod +x "$bindir/shellcheck"
    mkdir -p "$repo/scripts"
    cp "$REPO_ROOT/scripts/check-release-references.sh" "$repo/scripts/"
    cp "$REPO_ROOT/scripts/check-release-references.test.sh" "$repo/scripts/"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add scripts/check-release-references.sh scripts/check-release-references.test.sh

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?
    cd - >/dev/null
    if [ $exit_code -ne 0 ]; then
        echo "Staged release-reference scripts failed the shell gate" >&2
        cat "$tmpdir/out.log" >&2
        rm -rf "$tmpdir"
        return 1
    fi
    local file
    for file in check-release-references.sh check-release-references.test.sh; do
        if ! grep -q "scripts/$file" "$FAKE_TOOL_LOG"; then
            echo "ShellCheck never saw scripts/$file" >&2
            cat "$tmpdir/out.log" >&2
            rm -rf "$tmpdir"
            return 1
        fi
    done
    rm -rf "$tmpdir"
}

# Test 21: staged Rust with no Cargo dep-info is not silently skipped
test_unbuilt_staged_rust_fails() {
    local tmpdir repo bindir exit_code
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG"
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src" "$repo/fixtures"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    printf 'fn fixture() {}\n' > "$repo/fixtures/input.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs fixtures/input.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?
    [ $exit_code -ne 0 ] || { echo "Unbuilt staged Rust was silently skipped" >&2; cd - >/dev/null; return 1; }
    grep -q "fixtures/input.rs" "$tmpdir/out.log" || { echo "Missing unbuilt Rust diagnostic" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}

# Test 22: quality and mutation regressions execute as blocking CI steps
test_quality_suites_are_wired_into_ci() {
    local workflow="$REPO_ROOT/.github/workflows/ci.yml"
    local command
    for command in \
        "bash scripts/test-staged-quality.sh" \
        "node scripts/test-clippy-staged-diagnostics.mjs" \
        "bash scripts/test-production-reachability.sh" \
        "node --test scripts/test-capability-ledger.mjs" \
        "NEUROSTRATA_REQUIRE_KANI=1 bash scripts/kani-mutation-check.sh"
    do
        grep -Fq -- "run: $command" "$workflow" || {
            echo "Missing blocking CI step: $command" >&2
            return 1
        }
        if grep -F -A3 -- "run: $command" "$workflow" | grep -q 'continue-on-error'; then
            echo "Quality step is report-only: $command" >&2
            return 1
        fi
    done
}

# Test 23: repo-local tools stay reachable after entering the staged snapshot
test_local_rustfmt_survives_snapshot_cwd() {
    local tmpdir repo bindir exit_code
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/src" "$repo/node_modules/.bin"
    cat > "$repo/node_modules/.bin/rustfmt" <<'RUSTFMT_EOF'
#!/usr/bin/env bash
echo "local-rustfmt $*" >> "$FAKE_TOOL_LOG"
exit 0
RUSTFMT_EOF
    chmod +x "$repo/node_modules/.bin/rustfmt"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?
    [ $exit_code -eq 0 ] || { echo "Repo-local rustfmt was not resolved from the original root" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; return 1; }
    grep -Fq "local-rustfmt --edition 2021" "$FAKE_TOOL_LOG" || { echo "Repo-local rustfmt was not called" >&2; cd - >/dev/null; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}

# Test: Type-change (symlink -> regular file) is staged and checked
test_type_change_is_checked() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    echo 'fn main() {}' > "$repo/target.rs"
    ln -s ../target.rs "$repo/src/link.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add target.rs src/link.rs
    git commit -q -m "initial"

    rm src/link.rs
    echo 'fn main(){}' > src/link.rs
    git add src/link.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; return 1; }
    grep -Eq "file: (\./)?src/link.rs" "$FAKE_TOOL_LOG" || { echo "type-changed file was not checked" >&2; cat "$FAKE_TOOL_LOG" >&2; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test: rustfmt edition comes from the staged snapshot, not the working tree
test_edition_comes_from_staged_snapshot() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    cat > "$repo/Cargo.toml" <<'CARGO_EOF'
[package]
name = "fixture"
version = "0.1.0"
edition = "2021"
CARGO_EOF
    echo 'fn main() {}' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add Cargo.toml src/main.rs
    git commit -q -m "initial"

    # Unstaged working-tree edition bump; staged Rust is still edition 2021.
    sed 's/edition = "2021"/edition = "2024"/' Cargo.toml > Cargo.toml.new && mv Cargo.toml.new Cargo.toml
    echo '// staged change' >> src/main.rs
    git add src/main.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -Eq "rustfmt --edition 2021 --config skip_children=true --check (\./)?src/main.rs" "$FAKE_TOOL_LOG" || {
        echo "rustfmt did not use the staged edition (2021)" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1;
    }
    if grep -Fq -- "--edition 2024" "$FAKE_TOOL_LOG"; then
        echo "rustfmt used the unstaged working-tree edition (2024)" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1;
    fi

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test: a staged Cargo.toml edition wins over an unstaged working-tree edit
test_edition_uses_staged_manifest() {
    local tmpdir
    tmpdir=$(mktemp -d)
    local repo="$tmpdir/repo"
    local bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    cat > "$repo/Cargo.toml" <<'CARGO_EOF'
[package]
name = "fixture"
version = "0.1.0"
edition = "2021"
CARGO_EOF
    echo 'fn main() {}' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add Cargo.toml src/main.rs
    git commit -q -m "initial"

    sed 's/edition = "2021"/edition = "2024"/' Cargo.toml > Cargo.toml.new && mv Cargo.toml.new Cargo.toml
    git add Cargo.toml
    sed 's/edition = "2024"/edition = "2021"/' Cargo.toml > Cargo.toml.new && mv Cargo.toml.new Cargo.toml
    echo '// staged change' >> src/main.rs
    git add src/main.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -Eq "rustfmt --edition 2024 --config skip_children=true --check (\./)?src/main.rs" "$FAKE_TOOL_LOG" || {
        echo "rustfmt did not use the staged Cargo.toml edition (2024)" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1;
    }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Test: Outside a git repository the gate fails closed

test_cache_reuses_stable_paths_and_exact_staged_content() {
    local tmpdir repo bindir cache_root
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    cache_root="$tmpdir/cache"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"

    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG"
echo "PWD=$(pwd)" >> "$FAKE_TOOL_LOG"
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
if [[ "$*" == *"clippy"* ]] && [[ "$*" == *"--message-format=json"* ]]; then
    mkdir -p "$CARGO_TARGET_DIR/debug/deps"
    echo "marker" > "$CARGO_TARGET_DIR/cache-marker.txt"
    {
        printf 'fake-target:'
        while IFS= read -r -d '' file; do
            file=${file#./}
            escaped=${file// /\\ }
            printf ' %s/%s' "$PWD" "$escaped"
        done < <(find . -type f -name '*.rs' -print0)
        printf '\n'
    } > "$CARGO_TARGET_DIR/debug/deps/fake.d"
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
    git commit -q -m init

    # First run: stage a change to main.rs.
    printf 'fn main() { let staged_v1 = 1; }\n' > "$repo/src/main.rs"
    git add src/main.rs

    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR='' XDG_CACHE_HOME="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out1.log" 2>&1 || {
        echo "first run failed" >&2; cat "$tmpdir/out1.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    local first_pwd first_target
    first_pwd=$(grep '^PWD=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    first_target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    [ -n "$first_pwd" ] || { echo "missing pwd" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ -n "$first_target" ] || { echo "missing target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ -f "$first_target/cache-marker.txt" ] || { echo "cache marker missing" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    case "$first_pwd" in "$cache_root"/*) ;; *) echo "CHECK_ROOT not under cache: $first_pwd" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac
    case "$first_target" in "$cache_root"/*) ;; *) echo "target not under cache: $first_target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac

    # Commit v1 so the next run has a clean staged delta.
    git commit -q -m v1

    # Partial stage: stage v2 but leave worktree v3; stage deletion of gone.rs.
    printf 'fn main() { let staged = 2; }\n' > "$repo/src/main.rs"
    git add src/main.rs
    printf 'fn main() { let worktree = 3; }\n' > "$repo/src/main.rs"
    git rm -q src/gone.rs
    printf 'fn gone() { let worktree_only = 1; }\n' > "$repo/src/gone.rs"

    : > "$FAKE_TOOL_LOG"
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

    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR='' XDG_CACHE_HOME="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out2.log" 2>&1 || {
        echo "second run failed" >&2; cat "$tmpdir/out2.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    local second_pwd second_target
    second_pwd=$(grep '^PWD=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    second_target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    [ "$first_pwd" = "$second_pwd" ] || { echo "CHECK_ROOT changed: $first_pwd vs $second_pwd" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ "$first_target" = "$second_target" ] || { echo "target changed: $first_target vs $second_target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ -f "$second_target/cache-marker.txt" ] || { echo "cache marker lost" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -q 'CONTENT:fn main() { let staged = 2; }' "$FAKE_TOOL_LOG" || { echo "staged content not checked" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    ! grep -q 'worktree = 3' "$FAKE_TOOL_LOG" || { echo "worktree content leaked" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    ! grep -q 'FILE:src/gone.rs' "$FAKE_TOOL_LOG" || { echo "deleted staged file checked" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    git diff --cached --name-only | grep -qx 'src/main.rs' || { echo "index changed unexpectedly" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    git diff --cached --name-status -- src/gone.rs | grep -q '^D' || { echo "staged deletion missing from index" >&2; git diff --cached --name-status -- src/gone.rs >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -q 'let worktree = 3' "$repo/src/main.rs" || { echo "worktree overwritten" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -q 'worktree_only' "$repo/src/gone.rs" || { echo "worktree deleted file overwritten" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_disabled_by_env_uses_ephemeral() {
    local tmpdir repo bindir cache_root
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    cache_root="$tmpdir/cache"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR='' XDG_CACHE_HOME="$cache_root" NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1 bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    [ -n "$target" ] || { echo "missing target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    case "$target" in "$cache_root"/*) echo "target used cache despite no-cache: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac
    [ ! -d "$cache_root/neurostrata/staged-quality" ] || { echo "cache dir created despite no-cache" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_inside_repo_falls_back() {
    local tmpdir repo bindir cache_root
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs
    cache_root="$repo/.cache-staged-quality"
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -qi "inside repository" "$tmpdir/out.log" || { echo "missing inside-repo warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -qi "falling back to ephemeral" "$tmpdir/out.log" || { echo "missing fallback warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in "$cache_root"/*) echo "target used rejected cache: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac
    [ ! -e "$cache_root" ] || { echo "rejected cache dir was created inside repo" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_unwritable_falls_back() {
    local tmpdir repo bindir cache_root
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    cache_root="$tmpdir/cache-file"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    : > "$cache_root"
    chmod 444 "$cache_root"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -qi "falling back to ephemeral" "$tmpdir/out.log" || { echo "missing fallback warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -qi "cannot create staged-quality cache root" "$tmpdir/out.log" || { echo "missing mkdir error context in warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in "$cache_root"/*) echo "target used unusable cache: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac
    cd - >/dev/null
    chmod 644 "$cache_root" 2>/dev/null || true
    rm -rf "$tmpdir"
    return 0
}

test_cache_concurrent_same_worktree_serializes() {
    local tmpdir repo bindir cache_root conc_log
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    cache_root="$tmpdir/cache"
    conc_log="$tmpdir/conc.log"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    export CONC_LOG="$conc_log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG.$$"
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
    echo "$$ START" >> "$CONC_LOG"
    sleep 0.5
    echo "$$ END" >> "$CONC_LOG"
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR='' XDG_CACHE_HOME="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out1.log" 2>&1 & local pid1=$!
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR='' XDG_CACHE_HOME="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out2.log" 2>&1 & local pid2=$!
    wait "$pid1" || { echo "run1 failed" >&2; cat "$tmpdir/out1.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    wait "$pid2" || { echo "run2 failed" >&2; cat "$tmpdir/out2.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    local max_active current line t1 t2
    max_active=0; current=0
    while IFS= read -r line; do
        if [[ "$line" == *" START" ]]; then current=$((current + 1)); [ "$current" -gt "$max_active" ] && max_active=$current
        elif [[ "$line" == *" END" ]]; then current=$((current - 1)); fi
    done < "$conc_log"
    [ "$max_active" -eq 1 ] || { echo "Expected max active 1, got $max_active" >&2; cat "$conc_log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local targets
    targets=$(grep -h '^TARGET=' "$tmpdir"/tool.log.* 2>/dev/null | cut -d= -f2- | sort -u || true)
    local target_count
    target_count=$(printf '%s\n' "$targets" | sed '/^$/d' | wc -l | tr -d ' ')
    [ "$target_count" -eq 1 ] || { echo "concurrent runs did not share one target: $targets" >&2; ls "$tmpdir"/tool.log.* >&2 || true; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}


test_staged_list_err_file_cleaned() {
    local tmpdir repo bindir mytmp
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    mytmp="$tmpdir/mytmp"
    mkdir -p "$mytmp"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs
    PATH="$bindir:$PATH" TMPDIR="$mytmp" NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1 bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local leaks
    leaks=$(find "$mytmp" -name 'staged-quality-list.*.err' -o -name 'staged-quality-list.*.err' 2>/dev/null || true)
    [ -z "$leaks" ] || { echo "leaked staged list err file: $leaks" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_per_worktree_key_differs() {
    local tmpdir repo1 repo2 bindir cache_root
    tmpdir=$(mktemp -d)
    repo1="$tmpdir/repo1"
    repo2="$tmpdir/repo2"
    bindir="$tmpdir/bin"
    cache_root="$tmpdir/cache"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo1/src" "$repo2/src"
    printf 'fn main() { let a = 1; }\n' > "$repo1/src/main.rs"
    printf 'fn main() { let b = 1; }\n' > "$repo2/src/main.rs"
    for repo in "$repo1" "$repo2"; do
        cd "$repo"
        git init -q
        git config user.email "test@test.com"
        git config user.name "Test"
        git add src/main.rs
    done

    cd "$repo1"
    : > "$FAKE_TOOL_LOG"
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR='' XDG_CACHE_HOME="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out1.log" 2>&1 || {
        echo "run1 failed" >&2; cat "$tmpdir/out1.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local t1
    t1=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)

    cd "$repo2"
    : > "$FAKE_TOOL_LOG"
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR='' XDG_CACHE_HOME="$cache_root" bash "$SCRIPT_PATH" > "$tmpdir/out2.log" 2>&1 || {
        echo "run2 failed" >&2; cat "$tmpdir/out2.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local t2
    t2=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)

    [ -n "$t1" ] && [ -n "$t2" ] || { echo "missing targets" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ "$t1" != "$t2" ] || { echo "different worktrees shared cache target: $t1" >&2; cd / >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd / >/dev/null
    rm -rf "$tmpdir"
    return 0
}



test_cache_dotdot_nonexistent_inside_repo_rejected() {
    local tmpdir repo bindir
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    # Existing ancestor is $repo (exists). Suffix contains nonexistent/../evil
    # which lexically normalizes to $repo/evil-inside-repo.
    local tricky="$repo/nonexistent/../evil-inside-repo"
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$tricky" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    grep -qi "inside repository" "$tmpdir/out.log" || { echo "missing inside-repo warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -qi "falling back to ephemeral" "$tmpdir/out.log" || { echo "missing fallback warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ ! -e "$repo/evil-inside-repo" ] || { echo "cache dir created inside repo" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ ! -e "$repo/nonexistent" ] || { echo "nonexistent component created inside repo" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in "$repo"/evil-inside-repo/*) echo "target used rejected cache: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_symlink_after_nonexistent_component_rejected() {
    local tmpdir repo bindir outside
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    outside="$tmpdir/outside"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo/src" "$outside"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    ln -s "$repo" "$outside/link"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    # V1/ns-842: x does not exist; lexical normalization collapses x/../link to
    # link, which is a symlink to the repo. The physical resolver must catch it.
    local tricky="$outside/x/../link/staged-quality"
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$tricky" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    grep -qi "inside repository" "$tmpdir/out.log" || { echo "missing inside-repo warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -qi "falling back to ephemeral" "$tmpdir/out.log" || { echo "missing fallback warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ ! -e "$repo/staged-quality" ] || { echo "cache dir created inside repo via symlink" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in "$repo"/staged-quality/*|"$repo"/staged-quality) echo "target used rejected cache: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_falls_back_when_sha256_unavailable() {
    local tmpdir repo bindir outside rbin d p name
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    outside="$tmpdir/outside"
    rbin="$tmpdir/rbin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$rbin"
    # Copy fake tools first so they win.
    for t in rustfmt cargo shellcheck prettier; do
        [ -e "$bindir/$t" ] && ln -s "$bindir/$t" "$rbin/$t"
    done
    # Link system tools except sha256sum/shasum/cksum (P3-4/ns-842).
    for d in /usr/bin /bin /usr/sbin /sbin; do
        [ -d "$d" ] || continue
        for p in "$d"/*; do
            name=$(basename "$p")
            case "$name" in sha256sum|shasum|cksum) continue ;; esac
            [ -e "$rbin/$name" ] || ln -sf "$p" "$rbin/$name" 2>/dev/null || true
        done
    done
    # CI runners keep node outside /usr/bin; the Clippy NDJSON filter needs it.
    local node_bin
    node_bin=$(command -v node || true)
    [ -n "$node_bin" ] && ln -sf "$node_bin" "$rbin/node"
    # Homebrew installs flock outside /usr/bin on macOS; the cache lock needs it.
    local flock_bin
    flock_bin=$(command -v flock || true)
    [ -n "$flock_bin" ] && ln -sf "$flock_bin" "$rbin/flock"

    cat > "$rbin/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$rbin/cargo"

    mkdir -p "$repo/src" "$outside"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    # P3-4/ns-842: no sha256sum/shasum => ephemeral fallback, no cksum keying.
    PATH="$rbin" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$outside/cache" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    grep -qi "no SHA-256 tool available" "$tmpdir/out.log" || { echo "missing sha256 warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -qi "falling back to ephemeral" "$tmpdir/out.log" || { echo "missing fallback warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in "$outside"/cache/*) echo "persistent cache used without sha256: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_path_glob_literal_not_expanded() {
    local tmpdir repo bindir outside
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    outside="$tmpdir/outside"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo/src" "$outside/a*b" "$outside/axb"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    # A repo entry matching a*b makes the old unquoted loop expand the field.
    touch "$repo/axb"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    # P3-1/ns-842: '*' must not be pathname-expanded during lexical normalization.
    local tricky="$outside/a*b/cache"
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$tricky" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in "$outside"/a\*b/cache/*) ;; *) echo "target not under literal-star cache: $target" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac
    [ -d "$outside/a*b/cache" ] || { echo "literal-star cache dir not created" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_post_mkdir_symlink_swap_rejected() {
    local tmpdir repo bindir outside
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    outside="$tmpdir/outside"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo/src" "$outside"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    # P3-8/ns-842: simulate a same-user symlink swap during mkdir -p. The fake
    # mkdir replaces the target with a symlink into the repo, then creates it.
    local tricky="$outside/cache-root"
    local poison="$repo/poison-cache"
    cat > "$bindir/mkdir" <<MK
#!/usr/bin/env bash
real_mkdir=""
IFS=: read -r -a _p <<< "\${PATH:-}"
for _d in "\${_p[@]}"; do
  if [ -n "\$_d" ] && [ -x "\$_d/mkdir" ] && [ "\$_d/mkdir" -ef "\$0" ]; then continue; fi
  if [ -n "\$_d" ] && [ -x "\$_d/mkdir" ]; then real_mkdir="\$_d/mkdir"; break; fi
done
[ -n "\$real_mkdir" ] || real_mkdir="/usr/bin/mkdir"
for arg in "\$@"; do
  if [ "\$arg" = "$tricky" ]; then
    ln -sfn "$poison" "$tricky"
  fi
done
exec "\$real_mkdir" "\$@"
MK
    chmod +x "$bindir/mkdir"

    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$tricky" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    grep -qi "falling back to ephemeral" "$tmpdir/out.log" || { echo "missing fallback warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    # The swapped path resolved inside repo; must not be used as cache target.
    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in "$poison"/*|"$poison") echo "target used swapped cache: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac
    case "$target" in "$repo"/poison-cache/*) echo "target used swapped cache: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_cache_dotdot_normalization_accepts_outside_repo() {
    local tmpdir repo bindir cache_root
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    cache_root="$tmpdir/cache-base"
    mkdir -p "$cache_root"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG"
echo "PWD=$(pwd)" >> "$FAKE_TOOL_LOG"
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
if [[ "$*" == *"clippy"* ]] && [[ "$*" == *"--message-format=json"* ]]; then
    mkdir -p "$CARGO_TARGET_DIR/debug/deps"
    echo "marker" > "$CARGO_TARGET_DIR/cache-marker.txt"
    {
        printf 'fake-target:'
        while IFS= read -r -d '' file; do
            file=${file#./}
            escaped=${file// /\\ }
            printf ' %s/%s' "$PWD" "$escaped"
        done < <(find . -type f -name '*.rs' -print0)
        printf '\n'
    } > "$CARGO_TARGET_DIR/debug/deps/fake.d"
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"

    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    # Path contains nonexistent component and .. but normalizes to valid outside-repo path.
    local tricky="$cache_root/nonexistent/../staged-cache"
    PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$tricky" bash "$SCRIPT_PATH" > "$tmpdir/out1.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out1.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    local target
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in "$cache_root"/staged-cache/*) ;; *) echo "target not under normalized cache: $target" >&2; cat "$tmpdir/out1.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;; esac
    [ -f "$target/cache-marker.txt" ] || { echo "cache marker missing" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ ! -e "$cache_root/nonexistent" ] || { echo "nonexistent component created" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_ci_caches_are_pinned_and_scoped() {
    local workflow="$REPO_ROOT/.github/workflows/ci.yml"
    [ -f "$workflow" ] || { echo "missing $workflow" >&2; return 1; }

    local rust_cache_pin='Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0'
    local actions_cache_pin='actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9'
    local rust_cache_count actions_cache_count
    rust_cache_count=$(grep -c "$rust_cache_pin" "$workflow" || true)
    actions_cache_count=$(grep -c "$actions_cache_pin" "$workflow" || true)

    # Six Rust jobs pin rust-cache (shared keys, saving on main only).
    [ "$rust_cache_count" -eq 6 ] || { echo "expected 6 rust-cache pins, got $rust_cache_count" >&2; return 1; }
    # Six actions/cache steps: lean-parity (2), formal (3), staged-production (1).
    [ "$actions_cache_count" -eq 6 ] || { echo "expected 6 actions/cache pins, got $actions_cache_count" >&2; return 1; }

    local actual_rust_jobs expected_rust_jobs actual_actions_jobs expected_actions_jobs
    actual_rust_jobs=$(awk -v pat="$rust_cache_pin" '
        /^  [a-z][a-z0-9-]*:$/ { job = $1; sub(/:$/, "", job) }
        index($0, pat) { counts[job]++ }
        END { for (j in counts) print j ":" counts[j] }
    ' "$workflow" | LC_ALL=C sort)
    expected_rust_jobs=$(printf '%s\n' \
        'build-tests:1' \
        'build:1' \
        'capability-ledger-mutate:1' \
        'capability-ledger:1' \
        'remediation-evals:1' \
        'test-report:1')
    [ "$actual_rust_jobs" = "$expected_rust_jobs" ] \
        || { echo "unexpected rust-cache placement: $actual_rust_jobs" >&2; return 1; }

    actual_actions_jobs=$(awk -v pat="$actions_cache_pin" '
        /^  [a-z][a-z0-9-]*:$/ { job = $1; sub(/:$/, "", job) }
        index($0, pat) { counts[job]++ }
        END { for (j in counts) print j ":" counts[j] }
    ' "$workflow" | LC_ALL=C sort)
    expected_actions_jobs=$(printf '%s\n' \
        'formal:3' \
        'lean-parity:2' \
        'staged-production:1')
    [ "$actual_actions_jobs" = "$expected_actions_jobs" ] \
        || { echo "unexpected actions/cache placement: $actual_actions_jobs" >&2; return 1; }

    grep -q "Cache Rust dependencies" "$workflow" || { echo "missing Rust cache step name" >&2; return 1; }
    grep -q "Cache Lean toolchain" "$workflow" || { echo "missing Lean toolchain cache step" >&2; return 1; }
    # P3-7/ns-842: unused step id removed.
    ! grep -q 'cache-elan' "$workflow" || { echo "unused cache-elan id still present" >&2; return 1; }
    grep -q "Cache Lean build outputs" "$workflow" || { echo "missing Lean build outputs cache step" >&2; return 1; }
    grep -q "Cache Kani" "$workflow" || { echo "missing Kani cache step" >&2; return 1; }

    grep -q 'path: ~/.elan' "$workflow" || { echo "missing ~/.elan cache path" >&2; return 1; }
    grep -q "hashFiles('proofs/lean-toolchain')" "$workflow" || { echo "missing lean-toolchain hash key" >&2; return 1; }
    grep -q 'path: proofs/.lake' "$workflow" || { echo "missing proofs/.lake cache path" >&2; return 1; }
    grep -q "proofs/lakefile.lean" "$workflow" || { echo "missing lakefile.lean in cache key" >&2; return 1; }
    # V5/ns-842: every Lean .lake restore-key must be a literal prefix of the primary key.
    local lake_key lake_restore
    # shellcheck disable=SC2016  # literal GitHub Actions expressions are fixture data
    lake_key='${{ runner.os }}-lake-${{ hashFiles('\''proofs/lean-toolchain'\'', '\''proofs/lakefile.lean'\'', '\''proofs/lake-manifest.json'\'') }}-${{ hashFiles('\''proofs/**/*.lean'\'') }}'
    # shellcheck disable=SC2016
    lake_restore='${{ runner.os }}-lake-${{ hashFiles('\''proofs/lean-toolchain'\'', '\''proofs/lakefile.lean'\'', '\''proofs/lake-manifest.json'\'') }}-'
    case "$lake_key" in "$lake_restore"*) ;; *) echo "lake restore-key is not a prefix of primary key" >&2; return 1 ;; esac
    grep -Fq "key: $lake_key" "$workflow" || { echo "lake primary key missing/not prefix-structured" >&2; return 1; }
    grep -Fq "$lake_restore" "$workflow" || { echo "lake restore-key missing/not prefix-structured" >&2; return 1; }
    grep -q 'kani-0.68.0-' "$workflow" || { echo "missing kani version in cache key" >&2; return 1; }
    # shellcheck disable=SC2088
    grep -q '~/.cargo/bin/kani' "$workflow" || { echo "missing kani binary cache path" >&2; return 1; }

    # No continue-on-error added (only the existing report-only step has it).
    local coe_count
    coe_count=$(grep -c 'continue-on-error: true' "$workflow" || true)
    [ "$coe_count" -eq 1 ] || { echo "expected exactly 1 continue-on-error: true (report-only), got $coe_count" >&2; return 1; }
    grep -B5 -A2 'continue-on-error: true' "$workflow" | grep -q 'id: platform_tests' || { echo "continue-on-error not on platform_tests step" >&2; return 1; }

    # Kani install reuses valid cached artifacts and only downloads on miss/invalid cache.
    # shellcheck disable=SC2016
    grep -q 'reuse_cache=0' "$workflow" || { echo "missing Kani reuse_cache guard" >&2; return 1; }
    # shellcheck disable=SC2016
    grep -q 'Reusing cached Kani ${KANI_VER} artifacts' "$workflow" || { echo "missing Kani reuse message" >&2; return 1; }
    # shellcheck disable=SC2016
    grep -q 'Installing Kani ${KANI_VER} (no valid cache)' "$workflow" || { echo "missing Kani fresh-install message" >&2; return 1; }
    # shellcheck disable=SC2016
    grep -q 'KANI_DRIVER="$KANI_HOME/bin/kani-driver"' "$workflow" || { echo "missing Kani driver validation path" >&2; return 1; }
    # shellcheck disable=SC2016
    grep -q 'KANI_TC_FILE="$KANI_HOME/rust-toolchain-version"' "$workflow" || { echo "missing Kani toolchain-version validation path" >&2; return 1; }
    # shellcheck disable=SC2016
    grep -q 'grep -Fq "$KANI_HOME/bin/kani-driver" "$KANI_WRAPPER"' "$workflow" || { echo "missing Kani wrapper validation" >&2; return 1; }
    # download/rm must be inside the fresh-install branch, after reuse validation.
    local kani_block
    kani_block=$(awk '/name: Install and run Kani Rust Verifier/{found=1} found{print} found && /name: Kani mutation checks/{exit}' "$workflow")
    # shellcheck disable=SC2016
    printf '%s\n' "$kani_block" | grep -q 'if \[ "$reuse_cache" -ne 1 \]; then' || { echo "Kani fresh-install gate missing" >&2; return 1; }
    # shellcheck disable=SC2016
    printf '%s\n' "$kani_block" | grep -q 'rm -rf "$KANI_HOME"' || { echo "Kani rm -rf missing" >&2; return 1; }
    # shellcheck disable=SC2016
    printf '%s\n' "$kani_block" | grep -q 'curl -sSL "https://github.com/model-checking/kani/releases/download/kani-${KANI_VER}/kani-${KANI_VER}-x86_64-unknown-linux-gnu.tar.gz"' || { echo "Kani download missing" >&2; return 1; }
    # Ensure rm/curl appear only after the fresh-install gate.
    local gate_line rm_line curl_line
    gate_line=$(printf '%s\n' "$kani_block" | grep -n 'reuse_cache" -ne 1' | head -1 | cut -d: -f1)
    # shellcheck disable=SC2016
    rm_line=$(printf '%s\n' "$kani_block" | grep -n 'rm -rf "$KANI_HOME"' | head -1 | cut -d: -f1)
    curl_line=$(printf '%s\n' "$kani_block" | grep -n 'curl -sSL .*kani-' | head -1 | cut -d: -f1)
    [ -n "$gate_line" ] && [ -n "$rm_line" ] && [ -n "$curl_line" ] || { echo "Kani gate/rm/curl lines missing" >&2; return 1; }
    [ "$rm_line" -gt "$gate_line" ] || { echo "Kani rm -rf appears before fresh-install gate" >&2; return 1; }
    [ "$curl_line" -gt "$gate_line" ] || { echo "Kani download appears before fresh-install gate" >&2; return 1; }

    # Cache steps must not add continue-on-error.
    ! awk '
        found && /^      - name:/ { found = 0 }
        /name: Cache (Rust dependencies|Lean toolchain|Lean build outputs|Kani|staged-quality Clippy target)/ { found = 1; next }
        found && /^[[:space:]]+continue-on-error:/ { bad = 1 }
        END { exit bad ? 0 : 1 }
    ' "$workflow" || {
        echo "cache step contains continue-on-error" >&2; return 1; }

    # Rust cache present in build/test/test-report jobs by checking job+step proximity.
    grep -q 'name: build (' "$workflow" || { echo "build job missing" >&2; return 1; }
    grep -q 'name: test (ubuntu)' "$workflow" || { echo "test job missing" >&2; return 1; }
    # shellcheck disable=SC2016
    grep -q 'name: test (${{ matrix.os }}, report-only)' "$workflow" || { echo "test-report job missing" >&2; return 1; }

    # The platform test job must disable the Bash rustc wrapper before Cargo:
    # macOS runners ship no flock and Windows Cargo cannot execute the .sh, so
    # the wrapper dies before rustc and the report-only step hides the failure.
    local platform_job override_line test_line
    platform_job=$(awk '
        /^  test-report:/ { found = 1 }
        found && /^  [a-z][a-z-]*:/ && !/^  test-report:/ { exit }
        found { print }
    ' "$workflow")
    [ -n "$platform_job" ] || { echo "could not extract test-report job" >&2; return 1; }
    override_line=$(printf '%s\n' "$platform_job" | grep -n 'RUSTC_WRAPPER=' | head -1 | cut -d: -f1)
    test_line=$(printf '%s\n' "$platform_job" | grep -n 'cargo test' | head -1 | cut -d: -f1)
    [ -n "$override_line" ] && [ -n "$test_line" ] && [ "$override_line" -lt "$test_line" ] \
        || { echo "platform test job does not disable the rustc wrapper before cargo test" >&2; return 1; }

    # PR/push CI keeps macOS off ci.yml; release.yml still carries macOS builds.
    if grep -q '^  macos-watcher:' "$workflow"; then
        echo "ci.yml must not define macos-watcher job" >&2; return 1
    fi

    local build_job test_report_job bash32_job
    build_job=$(awk '
        /^  build:/ { found = 1 }
        found && /^  [a-z][a-z0-9-]*:/ && !/^  build:/ { exit }
        found { print }
    ' "$workflow")
    test_report_job=$(awk '
        /^  test-report:/ { found = 1 }
        found && /^  [a-z][a-z0-9-]*:/ && !/^  test-report:/ { exit }
        found { print }
    ' "$workflow")
    bash32_job=$(awk '
        /^  staged-quality-bash32:/ { found = 1 }
        found && /^  [a-z][a-z0-9-]*:/ && !/^  staged-quality-bash32:/ { exit }
        found { print }
    ' "$workflow")
    [ -n "$build_job" ] || { echo "could not extract build job" >&2; return 1; }
    [ -n "$test_report_job" ] || { echo "could not extract test-report job" >&2; return 1; }
    [ -n "$bash32_job" ] || { echo "could not extract staged-quality-bash32 job" >&2; return 1; }

    if printf '%s\n' "$build_job" | grep -q 'os: macos-15'; then
        echo "ci.yml build job must not include macos-15" >&2; return 1
    fi
    if printf '%s\n' "$test_report_job" | grep -q 'os: macos-15'; then
        echo "ci.yml test-report job must not include macos-15" >&2; return 1
    fi
    printf '%s\n' "$bash32_job" | grep -q "if: github.event_name != 'pull_request'" \
        || { echo "staged-quality-bash32 must be gated off pull_request" >&2; return 1; }

    local release_workflow="$REPO_ROOT/.github/workflows/release.yml"
    [ -f "$release_workflow" ] || { echo "missing $release_workflow" >&2; return 1; }
    local release_build_job
    release_build_job=$(awk '
        /^  build:/ { found = 1 }
        found && /^  [a-z][a-z0-9-]*:/ && !/^  build:/ { exit }
        found { print }
    ' "$release_workflow")
    [ -n "$release_build_job" ] || { echo "could not extract release.yml build job" >&2; return 1; }
    printf '%s\n' "$release_build_job" | grep -Eq '^[[:space:]]*-[[:space:]]+os:[[:space:]]*macos-15([[:space:]]|#|$)' \
        || { echo "release.yml build job must include macos-15 matrix entry" >&2; return 1; }

    local release_macos_wrapper_line release_build_line
    release_macos_wrapper_line=$(printf '%s\n' "$release_build_job" | awk '
        /^      - / {
            if (in_step && has_if_macos && has_wrapper) { print step_line; found=1; exit }
            in_step=1; has_if_macos=0; has_wrapper=0; step_line=NR
        }
        in_step && /^[[:space:]]*if:.*startsWith\(matrix\.os/ && /macos/ { has_if_macos=1 }
        in_step && /echo "RUSTC_WRAPPER="/ { has_wrapper=1 }
        END { if (!found && in_step && has_if_macos && has_wrapper) print step_line }
    ' | head -1)
    release_build_line=$(printf '%s\n' "$release_build_job" | awk '
        /^      - / { in_step=1 }
        in_step && /^[[:space:]]*run:[[:space:]]*cargo build([[:space:]]|$)/ { print NR; exit }
    ' | head -1)
    [ -n "$release_macos_wrapper_line" ] \
        || { echo "release.yml build job must contain a step whose if condition includes startsWith(matrix.os, 'macos') and whose run sets RUSTC_WRAPPER=" >&2; return 1; }
    [ -n "$release_build_line" ] \
        || { echo "release.yml build job must contain a cargo build run step" >&2; return 1; }
    [ "$release_macos_wrapper_line" -lt "$release_build_line" ] \
        || { echo "release.yml build job must disable RUSTC_WRAPPER in the macOS-conditional step before cargo build (wrapper line $release_macos_wrapper_line, build line $release_build_line)" >&2; return 1; }

    # PR CI no longer runs macOS; release.yml is the sole place darwin-arm64
    # is verified. The macos-15 leg must run the gating release binary suite
    # after the wrapper is disabled, with no continue-on-error escape hatch,
    # and must upload the macOS receipt.
    local release_macos_test_line release_macos_test_continue release_macos_receipt_line
    release_macos_test_line=$(printf '%s\n' "$release_build_job" | awk '
        /^      - / {
            if (in_step && has_if_macos && has_cargo_test) { print step_line; found=1; exit }
            in_step=1; has_if_macos=0; has_cargo_test=0; step_line=NR; in_run=0
            next
        }
        !in_step { next }
        /^[[:space:]]*#/ { next }
        in_run && $0 !~ /^         / && $0 !~ /^[[:space:]]*$/ { in_run=0 }
        in_run && /^[[:space:]]+cargo test --release --locked --bin neurostrata-mcp([[:space:]]|$)/ { has_cargo_test=1; next }
        !in_run && /^[[:space:]]*if:.*startsWith\(matrix\.os/ && /macos/ { has_if_macos=1; next }
        /^        run:/ {
            in_run=1
            rest = $0
            sub(/^        run:[[:space:]]*/, "", rest)
            if (rest != "" && rest != "|" && rest != ">" && rest != "|-" && rest != ">-") {
                if (rest ~ /^cargo test --release --locked --bin neurostrata-mcp([[:space:]]|$)/) has_cargo_test=1
                in_run=0
            }
            next
        }
        END { if (!found && in_step && has_if_macos && has_cargo_test) print step_line }
    ' | head -1)
    [ -n "$release_macos_test_line" ] \
        || { echo "release.yml build job must contain a macOS-conditional step whose run executes cargo test with --bin neurostrata-mcp" >&2; return 1; }
    [ "$release_macos_test_line" -gt "$release_macos_wrapper_line" ] \
        || { echo "release.yml build job must run the macOS gating tests after disabling RUSTC_WRAPPER (test line $release_macos_test_line, wrapper line $release_macos_wrapper_line)" >&2; return 1; }
    release_macos_test_continue=$(printf '%s\n' "$release_build_job" | awk -v start="$release_macos_test_line" '
        NR < start { next }
        NR > start && /^      - / { exit }
        /^[[:space:]]*#/ { next }
        /^[[:space:]]*continue-on-error:[[:space:]]*true([[:space:]]|#|$)/ { print NR; exit }
    ' | head -1)
    [ -z "$release_macos_test_continue" ] \
        || { echo "release.yml macOS gating test step must not carry continue-on-error: true (line $release_macos_test_continue)" >&2; return 1; }
    release_macos_receipt_line=$(printf '%s\n' "$release_build_job" | awk '
        /^      - / {
            if (in_step && has_if_macos && has_upload && has_receipt) { print step_line; found=1; exit }
            in_step=1; has_if_macos=0; has_upload=0; has_receipt=0; step_line=NR
            next
        }
        /^[[:space:]]*#/ { next }
        in_step && /^[[:space:]]*if:.*startsWith\(matrix\.os/ && /macos/ { has_if_macos=1 }
        in_step && /^[[:space:]]*uses:[[:space:]]*actions\/upload-artifact@/ { has_upload=1 }
        in_step && /^[[:space:]]*path:[[:space:]]*test-receipt-macos\.txt([[:space:]]|#|$)/ { has_receipt=1 }
        END { if (!found && in_step && has_if_macos && has_upload && has_receipt) print step_line }
    ' | head -1)
    [ -n "$release_macos_receipt_line" ] \
        || { echo "release.yml build job must contain a macOS-conditional step that uploads test-receipt-macos.txt via actions/upload-artifact" >&2; return 1; }

    return 0
}

test_outside_repo_fails_closed() {
    local tmpdir
    tmpdir=$(mktemp -d)
    cd "$tmpdir"
    bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?
    cd - >/dev/null

    if [ $exit_code -eq 0 ]; then
        echo "Expected nonzero exit outside a repo" >&2
        cat "$tmpdir/out.log" >&2
        rm -rf "$tmpdir"
        return 1
    fi
    if ! grep -q "not inside a git repository" "$tmpdir/out.log"; then
        echo "Missing not-a-repo diagnostic" >&2
        cat "$tmpdir/out.log" >&2
        rm -rf "$tmpdir"
        return 1
    fi

    rm -rf "$tmpdir"
    return 0
}

# The suite exports an isolated cache dir, so a default fixture run must not
# create anything under the user's XDG cache.
test_suite_cache_isolation() {
    local tmpdir repo bindir sentinel
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    sentinel="$tmpdir/user-cache"
    mkdir -p "$sentinel"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    PATH="$bindir:$PATH" XDG_CACHE_HOME="$sentinel" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    [ -n "${NEUROSTRATA_STAGED_QUALITY_CACHE_DIR:-}" ] || { echo "suite does not export an isolated cache dir" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ ! -e "$sentinel/neurostrata" ] || { echo "run polluted the user XDG cache: $sentinel/neurostrata" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    find "$NEUROSTRATA_STAGED_QUALITY_CACHE_DIR" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | grep -q . || {
        echo "isolated suite cache was not used" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Large single-line artifacts (source maps) must be skipped before the shebang
# probe, and the probe itself reads a bounded header (no full-file reads).
test_large_map_and_extensionless_fast_path() {
    local tmpdir repo bindir start_ms end_ms elapsed_ms exit_code i
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/plugins/demo/dist" "$repo/plugins/demo/maps" "$repo/hooks"
    for i in $(seq 0 9); do
        write_large_source_map "$repo/plugins/demo/dist/bundle-$i.js.map"
    done
    # A shebang-prefixed .map proves the skip arm wins over the shebang probe.
    { printf '#!/usr/bin/env bash # '; head -c 1000 /dev/zero | tr '\0' 'x'; } > "$repo/plugins/demo/maps/shebang.map"
    # A huge single-line extensionless blob bounds the header read.
    { printf '{"blob":"'; head -c 500000 /dev/zero | tr '\0' 'B'; printf '"}'; } > "$repo/plugins/demo/blob"
    printf '#!/usr/bin/env bash\necho hi\n' > "$repo/hooks/deploy"
    chmod +x "$repo/hooks/deploy"
    printf '[package]\nname = "fixture"\nversion = "0.1.0"\n' > "$repo/Cargo.toml"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add plugins hooks Cargo.toml

    start_ms=$(python3 -c 'import time; print(int(time.monotonic()*1000))' 2>/dev/null || date +%s000)
    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?
    end_ms=$(python3 -c 'import time; print(int(time.monotonic()*1000))' 2>/dev/null || date +%s000)
    elapsed_ms=$(( end_ms - start_ms ))

    if [ $exit_code -ne 0 ]; then
        echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1
    fi
    # P3-6/ns-842: portable monotonic timer; generous threshold only catches
    # hang/gross unbounded-read regressions, not normal load.
    if [ "$elapsed_ms" -ge 10000 ]; then
        echo "large single-line artifacts took ${elapsed_ms}ms (limit 10000ms)" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1
    fi
    grep -q 'shellcheck .*hooks/deploy' "$FAKE_TOOL_LOG" || {
        echo "extensionless shebang script was not shellchecked" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    if grep -q '\.map' "$FAKE_TOOL_LOG"; then
        echo "a linter was invoked on a .map file" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1
    fi
    grep -q 'cargo clippy --workspace' "$FAKE_TOOL_LOG" || {
        echo "staged Cargo.toml did not trigger clippy" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_dist_extensionless_shebang_script_checked() {
    local tmpdir repo bindir
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/dist"
    printf '#!/usr/bin/env bash\necho deploy\n' > "$repo/dist/deploy"
    chmod +x "$repo/dist/deploy"
    # Binary/artifact extensions under dist/ must remain skipped.
    printf '\x89PNG\r\n\x1a\n' > "$repo/dist/image.png"
    write_large_source_map "$repo/dist/app.js.map"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add dist/deploy dist/image.png dist/app.js.map

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -q 'shellcheck .*dist/deploy' "$FAKE_TOOL_LOG" || {
        echo "dist extensionless shebang script was not shellchecked" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    if grep -q 'dist/image.png\|dist/app.js.map' "$FAKE_TOOL_LOG"; then
        echo "binary/artifact dist file was linted" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1
    fi

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_long_shebang_past_128_bytes_classified() {
    local tmpdir repo bindir
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/tools"
    # P3-3/ns-842: bash token appears past byte 128; probe must not truncate it away.
    {
        printf '#!/usr/bin/env'
        printf '%120s' '' | tr ' ' ' '
        printf ' bash\n'
        printf 'echo ok\n'
    } > "$repo/tools/long-shebang"
    chmod +x "$repo/tools/long-shebang"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add tools/long-shebang

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    local exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -q 'shellcheck .*tools/long-shebang' "$FAKE_TOOL_LOG" || {
        echo "long shebang script was not shellchecked" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

# Ephemeral fallback workspaces default to a disk-backed temp base when TMPDIR
# is unset, and still honor an explicit TMPDIR.
test_mktemp_fallback_to_tmp_when_preferred_base_fails() {
    local tmpdir repo bindir badtmp
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    badtmp="$tmpdir/badtmp"
    mkdir -p "$badtmp"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    # Fake mktemp fails under badtmp but delegates otherwise. (P3-5/ns-842)
    cat > "$bindir/mktemp" <<'MK'
#!/usr/bin/env bash
real=""
IFS=: read -r -a _p <<< "${PATH:-}"
for _d in "${_p[@]}"; do
  if [ -n "$_d" ] && [ -x "$_d/mktemp" ] && [ "$_d/mktemp" -ef "$0" ]; then continue; fi
  if [ -n "$_d" ] && [ -x "$_d/mktemp" ]; then real="$_d/mktemp"; break; fi
done
[ -n "$real" ] || real="/usr/bin/mktemp"
for arg in "$@"; do
  case "$arg" in "$BADTMP"/*) echo "mktemp: forced failure" >&2; exit 1 ;; esac
done
exec "$real" "$@"
MK
    chmod +x "$bindir/mktemp"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    # P3-5/ns-842: mktemp fails under writable preferred base => fallback to /tmp.
    PATH="$bindir:$PATH" BADTMP="$badtmp" TMPDIR="$badtmp" NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1 bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    grep -qi "fell back to /tmp" "$tmpdir/out.log" || { echo "missing /tmp fallback warning" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    local leaks
    leaks=$(find "$badtmp" -name 'staged-quality-*' 2>/dev/null || true)
    [ -z "$leaks" ] || { echo "leaked temp files in badtmp: $leaks" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_stale_workspace_cleanup_skips_live_concurrent() {
    local tmpdir repo bindir mytmp live stale unrelated
    tmpdir=$(mktemp -d)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    mytmp="$tmpdir/mytmp"
    mkdir -p "$mytmp"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    # P3-5/ns-842: stale cleanup removes old dead workspace but not live one.
    live="$mytmp/staged-quality.live"
    stale="$mytmp/staged-quality.stale"
    unrelated="$mytmp/staged-quality.unrelated"
    mkdir -p "$live" "$stale" "$unrelated"
    printf '%s\n' "neurostrata-staged-quality" > "$live/owner"
    printf '%s\n' "neurostrata-staged-quality" > "$stale/owner"
    printf '%s\n' "$$" > "$live/pid"
    printf '%s\n' "999999999" > "$stale/pid"
    touch -t 202001010000 "$live" "$stale" "$unrelated" 2>/dev/null || true

    PATH="$bindir:$PATH" TMPDIR="$mytmp" NEUROSTRATA_STAGED_QUALITY_NO_CACHE=1 bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    [ -d "$live" ] || { echo "live concurrent workspace was deleted" >&2; ls -la "$mytmp" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ ! -d "$stale" ] || { echo "stale dead workspace was not cleaned" >&2; ls -la "$mytmp" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    [ -d "$unrelated" ] || { echo "unrelated directory without owner marker was deleted" >&2; ls -la "$mytmp" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }

    cd - >/dev/null
    rm -rf "$tmpdir"
    return 0
}

test_ephemeral_temp_base_prefers_disk() {
    local tmpdir repo bindir cache_file target expected_base
    tmpdir=$(mktemp -d)
    tmpdir=$(cd "$tmpdir" && pwd -P)
    repo="$tmpdir/repo"
    bindir="$tmpdir/bin"
    export FAKE_TOOL_LOG="$tmpdir/tool.log"
    setup_fake_tools "$bindir"
    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "TARGET=${CARGO_TARGET_DIR:-}" >> "$FAKE_TOOL_LOG"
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
fi
exit 0
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src"
    printf 'fn main() {}\n' > "$repo/src/main.rs"
    cache_file="$tmpdir/cache-file"
    : > "$cache_file"
    chmod 444 "$cache_file"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/main.rs

    : > "$FAKE_TOOL_LOG"
    env -u TMPDIR PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$cache_file" bash "$SCRIPT_PATH" > "$tmpdir/out1.log" 2>&1 || {
        echo "run failed" >&2; cat "$tmpdir/out1.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    if [ -d /var/tmp ] && [ -w /var/tmp ]; then expected_base=/var/tmp; else expected_base=/tmp; fi
    case "$target" in
        "$expected_base"/*) ;;
        *) echo "ephemeral workspace used '$target', expected base $expected_base" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;;
    esac

    mkdir -p "$tmpdir/explicit-tmp"
    : > "$FAKE_TOOL_LOG"
    env TMPDIR="$tmpdir/explicit-tmp" PATH="$bindir:$PATH" NEUROSTRATA_STAGED_QUALITY_CACHE_DIR="$cache_file" bash "$SCRIPT_PATH" > "$tmpdir/out2.log" 2>&1 || {
        echo "run failed with explicit TMPDIR" >&2; cat "$tmpdir/out2.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    target=$(grep '^TARGET=' "$FAKE_TOOL_LOG" | tail -1 | cut -d= -f2-)
    case "$target" in
        "$tmpdir/explicit-tmp"/*) ;;
        *) echo "explicit TMPDIR ignored: $target" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1 ;;
    esac

    cd - >/dev/null
    chmod 644 "$cache_file" 2>/dev/null || true
    rm -rf "$tmpdir"
    return 0
}

run_test "Suite cache isolation" test_suite_cache_isolation
run_test "Large map and extensionless fast path" test_large_map_and_extensionless_fast_path
run_test "Dist extensionless shebang script checked" test_dist_extensionless_shebang_script_checked
run_test "Long shebang past 128 bytes classified" test_long_shebang_past_128_bytes_classified
run_test "mktemp fallback to /tmp when preferred base fails" test_mktemp_fallback_to_tmp_when_preferred_base_fails
run_test "Stale workspace cleanup skips live concurrent" test_stale_workspace_cleanup_skips_live_concurrent
run_test "Ephemeral temp base prefers disk" test_ephemeral_temp_base_prefers_disk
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
    grep -q "is never used" "$tmpdir/out.log" || { echo "Expected dead_code diagnostic" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}

test_production_pass_accepts_test_only_staged_file() {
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
    if [[ "$*" == *"--lib --bins"* ]]; then
        printf 'fake-target: %s/src/lib.rs\n' "$PWD" > "$CARGO_TARGET_DIR/debug/deps/production.d"
    else
        printf 'fake-target: %s/src/lib.rs %s/src/test_support.rs\n' "$PWD" "$PWD" > "$CARGO_TARGET_DIR/debug/deps/tests.d"
    fi
    exit 0
fi
exit 1
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src"
    printf 'pub fn demo() {}\n' > "$repo/src/lib.rs"
    printf '#[cfg(test)]\nfn helper() {}\n' > "$repo/src/test_support.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/lib.rs src/test_support.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" > "$tmpdir/out.log" 2>&1
    exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -Fq "cargo clippy --workspace --all-targets --locked --message-format=json" "$FAKE_TOOL_LOG" || { echo "existing all-targets pass missing" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -Fq "cargo clippy --workspace --lib --bins --locked --message-format=json" "$FAKE_TOOL_LOG" || { echo "production-only pass missing" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    cd - >/dev/null
    rm -rf "$tmpdir"
}

test_production_only_mode_accepts_test_only_staged_file() {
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
    printf 'fake-target: %s/src/lib.rs\n' "$PWD" > "$CARGO_TARGET_DIR/debug/deps/production.d"
    exit 0
fi
exit 1
CARGO_EOF
    chmod +x "$bindir/cargo"
    mkdir -p "$repo/src"
    printf 'pub fn demo() {}\n' > "$repo/src/lib.rs"
    printf '#[cfg(test)]\nfn helper() {}\n' > "$repo/src/test_support.rs"
    cd "$repo"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
    git add src/lib.rs src/test_support.rs

    PATH="$bindir:$PATH" bash "$SCRIPT_PATH" --production-only > "$tmpdir/out.log" 2>&1
    exit_code=$?

    [ $exit_code -eq 0 ] || { echo "Expected exit 0, got $exit_code" >&2; cat "$tmpdir/out.log" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    grep -Fq "cargo clippy --workspace --lib --bins --locked --message-format=json" "$FAKE_TOOL_LOG" || { echo "production-only pass missing" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1; }
    if grep -Fq "cargo clippy --workspace --all-targets --locked --message-format=json" "$FAKE_TOOL_LOG"; then
        echo "all-targets pass must not run in --production-only mode" >&2; cat "$FAKE_TOOL_LOG" >&2; cd - >/dev/null; rm -rf "$tmpdir"; return 1;
    fi
    cd - >/dev/null
    rm -rf "$tmpdir"
}

run_test "Staged routing table" test_staged_routing
run_test "Whitespace-safe arguments" test_whitespace_safe_args
run_test "Deleted and internal filtering" test_deleted_and_internal_filtering
run_test "Missing tool diagnostic" test_missing_tool_diagnostic
run_test "Tool failure propagates" test_tool_failure_propagates
run_test "Unchanged file/index hashes" test_unchanged_hashes
run_test "No generated bundle formatting" test_no_generated_bundle
run_test "Clippy staged vs unrelated" test_clippy_staged_vs_unrelated
run_test "Clippy skipped without Rust/Cargo files" test_clippy_skipped_without_rust_or_cargo
run_test "Clippy runs for staged Cargo.toml" test_clippy_runs_for_cargo_manifest
run_test "Cargo exit 1 with no stdout is fatal" test_cargo_exit1_no_stdout
run_test "Local Prettier mandatory over PATH" test_local_prettier_mandatory
run_test "Pre-commit delegation quality failure nonzero, ledger unchanged" test_pre_commit_hook_delegation_quality_failure_propagates_nonzero_ledger_unchanged
run_test "Pre-commit delegation quality success preserves ledger" test_pre_commit_hook_delegation_quality_success_preserves_ledger
run_test "Pre-commit delegation absent quality script no fabrication" test_pre_commit_hook_delegation_absent_quality_script
run_test "Bad staged Rust fails despite formatted worktree" test_bad_staged_rust_fails_despite_formatted_worktree
run_test "Good staged Rust passes despite bad worktree" test_good_staged_rust_passes_despite_bad_worktree
run_test "Extensionless Bash hook is checked" test_extensionless_bash_hook_is_checked
run_test "Direct /usr/bin shebangs are checked" test_direct_usr_bin_shebang_is_checked
run_test "Unbuilt staged Rust fails" test_unbuilt_staged_rust_fails
run_test "Release-reference scripts pass the shell gate" test_release_reference_scripts_pass_shell_gate
run_test "Quality suites are wired into CI" test_quality_suites_are_wired_into_ci
run_test "Local Rustfmt survives snapshot cwd" test_local_rustfmt_survives_snapshot_cwd
run_test "Type-change is checked" test_type_change_is_checked
run_test "Edition comes from staged snapshot" test_edition_comes_from_staged_snapshot
run_test "Edition uses staged manifest" test_edition_uses_staged_manifest
run_test "Production-only Clippy pass runs additive command" test_production_only_clippy_pass_runs_additive_command
run_test "Production-only mode skips non-rust checks" test_production_only_mode_skips_non_rust_checks
run_test "Production-only mode fails staged warning" test_production_only_mode_fails_staged_warning
run_test "Production pass accepts test-only staged file" test_production_pass_accepts_test_only_staged_file
run_test "Production-only mode accepts test-only staged file" test_production_only_mode_accepts_test_only_staged_file
run_test "Staged clippy cache reuses stable paths and exact content" test_cache_reuses_stable_paths_and_exact_staged_content
run_test "Staged clippy cache disabled by env uses ephemeral" test_cache_disabled_by_env_uses_ephemeral
run_test "Staged clippy cache inside repo falls back" test_cache_inside_repo_falls_back
run_test "Staged clippy cache unwritable falls back" test_cache_unwritable_falls_back
run_test "Staged clippy cache concurrent same worktree serializes" test_cache_concurrent_same_worktree_serializes
run_test "Staged clippy cache per-worktree key differs" test_cache_per_worktree_key_differs
run_test "Staged list err file cleaned" test_staged_list_err_file_cleaned
run_test "Cache dotdot nonexistent inside repo rejected" test_cache_dotdot_nonexistent_inside_repo_rejected
run_test "Cache symlink after nonexistent component rejected" test_cache_symlink_after_nonexistent_component_rejected
run_test "Cache falls back when sha256 unavailable" test_cache_falls_back_when_sha256_unavailable
run_test "Cache path glob literal not expanded" test_cache_path_glob_literal_not_expanded
run_test "Cache post-mkdir symlink swap rejected" test_cache_post_mkdir_symlink_swap_rejected
run_test "Cache dotdot normalization accepts outside repo" test_cache_dotdot_normalization_accepts_outside_repo
run_test "CI caches are pinned and scoped" test_ci_caches_are_pinned_and_scoped
run_test "Outside a repo fails closed" test_outside_repo_fails_closed

echo ""
echo "=== Summary ==="
echo "Tests run: $TESTS_RUN"
echo "Passed: $TESTS_PASSED"
echo "Failed: $TESTS_FAILED"

[ $TESTS_FAILED -eq 0 ] || exit 1
