#!/usr/bin/env bash
# Integration fixtures for scripts/fix-staged-quality.sh (Task 2).
#
# RED by design until the fixer lands: the first test asserts the script exists,
# and every behavioural test requires the fixer to invoke local tools in fix
# mode, copy back staged paths only, and rerun the read-only quality gate.
#
# Fake tools log every invocation to $FAKE_TOOL_LOG and change their behaviour
# on check mode (--check / --message-format=json) versus fix mode (--write /
# --fix). No real formatter or linter is required.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FIXER_PATH="$REPO_ROOT/scripts/fix-staged-quality.sh"
ORIGINAL_CWD="$PWD"

# ── fake local tools ─────────────────────────────────────────────────────────
# Each wrapper is invoked from the staged snapshot (CHECK_ROOT). Paths are
# NUL-safe at the caller; here they arrive as properly quoted "$@" entries.
setup_fake_tools() {
    local bindir="$1"
    local repo="$2"
    mkdir -p "$bindir" "$repo/node_modules/.bin"

    cat > "$bindir/rustfmt" <<'RUSTFMT_EOF'
#!/usr/bin/env bash
echo "rustfmt $*" >> "$FAKE_TOOL_LOG"
mode=fix
files=()
for arg in "$@"; do
    case "$arg" in
        --check) mode=check ;;
        --edition|--config) ;;
        skip_children=true|2021|2024) ;;
        -*) ;;
        *) files+=("$arg") ;;
    esac
done
if [ "$mode" = check ]; then
    for file in "${files[@]}"; do
        if [ -f "$file" ] && grep -q 'FIXME_RUSTFMT' "$file"; then
            echo "unformatted staged Rust: $file" >&2
            exit 1
        fi
        if [ -f "$file" ] && grep -q 'FIXME_UNFIXABLE' "$file"; then
            echo "unfixable staged Rust: $file" >&2
            exit 1
        fi
    done
    exit 0
fi
# A deliberate fixer failure must abort before any copy-back.
for file in "${files[@]}"; do
    if [ -f "$file" ] && grep -q 'FIXME_FMT_FAIL' "$file"; then
        echo "fake rustfmt fix failure: $file" >&2
        exit 1
    fi
done
for file in "${files[@]}"; do
    if [ -f "$file" ]; then
        sed 's/FIXME_RUSTFMT/FIXED_RUSTFMT/g' "$file" > "$file.fake.tmp" || exit 1
        mv "$file.fake.tmp" "$file"
    fi
done
# Simulate an external mutation of a staged worktree path mid-run (S2).
if [ -n "${FAKE_MUTATE_WORKTREE_FILE:-}" ] && [ -n "${FAKE_MUTATE_WORKTREE_CONTENT:-}" ]; then
    printf '%s\n' "$FAKE_MUTATE_WORKTREE_CONTENT" > "$FAKE_MUTATE_WORKTREE_FILE"
fi
# Simulate a vanished temp-checkout source (S4).
if [ -n "${FAKE_DELETE_CHECKOUT_BASENAME:-}" ]; then
    for file in "${files[@]}"; do
        case "$file" in
            *"$FAKE_DELETE_CHECKOUT_BASENAME") rm -f "$file" ;;
        esac
    done
fi
# Simulate a real copy-back failure by making a destination dir non-writable
# after the fixer tools have run (S7 real failing copy).
if [ -n "${FAKE_CHMOD_DIR_AFTER_FIX:-}" ]; then
    chmod 0555 "$FAKE_CHMOD_DIR_AFTER_FIX" || exit 1
fi
exit 0
RUSTFMT_EOF
    chmod +x "$bindir/rustfmt"

    cat > "$bindir/cargo" <<'CARGO_EOF'
#!/usr/bin/env bash
echo "cargo $*" >> "$FAKE_TOOL_LOG"
if [[ "$*" == *clippy* ]]; then
    if [[ "$*" == *--fix* ]]; then
        # Simulate Clippy touching a staged path and a path that is not in the
        # index. Only the staged path may survive the fixer's copy-back.
        if [ -n "${FAKE_CLIPPY_STAGED:-}" ] && [ -f "$FAKE_CLIPPY_STAGED" ]; then
            printf '\n// clippy-fixed\n' >> "$FAKE_CLIPPY_STAGED"
        fi
        if [ -n "${FAKE_CLIPPY_EXTRA:-}" ]; then
            printf 'fn clippy_only() {}\n' > "$FAKE_CLIPPY_EXTRA"
        fi
        if [ -n "${FAKE_CLIPPY_FAIL:-}" ]; then
            echo "fake clippy fix failure" >&2
            exit 1
        fi
        exit 0
    fi
    if [[ "$*" == *--message-format=json* ]]; then
        if [ -z "${CARGO_TARGET_DIR:-}" ]; then
            echo "fake cargo: CARGO_TARGET_DIR required" >&2
            exit 1
        fi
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
        exit 0
    fi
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

    # Copy wrapper for the rollback fixture. It delegates to the real cp but
    # fails on the copy-back of a chosen staged file (source under the index
    # snapshot's .../tree/), leaving backup and rollback copies untouched.
    # It can also fail restores from backup (S3 residual coverage).
    cat > "$bindir/cp" <<'CP_EOF'
#!/usr/bin/env bash
echo "cp $*" >> "$FAKE_TOOL_LOG"
fail=0
if [ -n "${FAKE_CP_FAIL_BASENAME:-}" ]; then
    for arg in "$@"; do
        case "$arg" in
            *tree/*)
                case "$arg" in
                    *"$FAKE_CP_FAIL_BASENAME"*) fail=1 ;;
                esac
                ;;
        esac
    done
fi
# Restore failures: trigger when copying FROM a backup source matching the
# basename (not when backing up TO the backup dir).
if [ -n "${FAKE_CP_FAIL_RESTORE_BASENAME:-}" ]; then
    src_arg=""
    for arg in "$@"; do
        case "$arg" in -*) ;; *) if [ -z "$src_arg" ]; then src_arg="$arg"; fi ;; esac
    done
    case "$src_arg" in
        *backup/*"$FAKE_CP_FAIL_RESTORE_BASENAME"*) fail=1 ;;
    esac
fi
if [ "$fail" -eq 1 ]; then
    echo "fake cp failure: $*" >&2
    exit 1
fi
exec /bin/cp "$@"
CP_EOF
    chmod +x "$bindir/cp"

    local real_git
    real_git=$(command -v git)
    cat > "$bindir/git" <<GIT_EOF
#!/usr/bin/env bash
# Do not log to FAKE_TOOL_LOG by default; existing fixtures assert that log is
# empty when no formatter/linter ran. Log only intercepted failures.
if [ "\${FAKE_GIT_ADD_FAIL:-}" = "1" ]; then
    for arg in "\$@"; do
        if [ "\$arg" = "add" ]; then
            echo "git \$*" >> "\$FAKE_TOOL_LOG"
            echo "fake git add failure" >&2
            exit 1
        fi
    done
fi
exec "$real_git" "\$@"
GIT_EOF
    chmod +x "$bindir/git"

    cat > "$repo/node_modules/.bin/prettier" <<'PRETTIER_EOF'
#!/usr/bin/env bash
echo "prettier $*" >> "$FAKE_TOOL_LOG"
mode=check
files=()
for arg in "$@"; do
    case "$arg" in
        --write) mode=fix ;;
        --check) mode=check ;;
        -*) ;;
        *) files+=("$arg") ;;
    esac
done
if [ "$mode" = check ]; then
    for file in "${files[@]}"; do
        if [ -f "$file" ] && grep -q 'FIXME_PRETTIER' "$file"; then
            echo "unformatted staged JSON: $file" >&2
            exit 1
        fi
    done
    exit 0
fi
for file in "${files[@]}"; do
    if [ -f "$file" ]; then
        sed 's/FIXME_PRETTIER/FIXED_PRETTIER/g' "$file" > "$file.fake.tmp" || exit 1
        mv "$file.fake.tmp" "$file"
    fi
done
exit 0
PRETTIER_EOF
    chmod +x "$repo/node_modules/.bin/prettier"

}

# ── fixture helpers ──────────────────────────────────────────────────────────
new_repo() {
    T_TMPDIR=$(mktemp -d)
    T_REPO="$T_TMPDIR/repo"
    T_BINDIR="$T_TMPDIR/bin"
    export FAKE_TOOL_LOG="$T_TMPDIR/tool.log"
    setup_fake_tools "$T_BINDIR" "$T_REPO"
    mkdir -p "$T_REPO"
    cd "$T_REPO"
    git init -q
    git config user.email "test@test.com"
    git config user.name "Test"
}

cleanup_repo() {
    cd "$ORIGINAL_CWD" || true
    rm -rf "$T_TMPDIR"
}

# Index hash plus a full worktree-tree hash (catches untracked copy-back).
snapshot_hashes() {
    local idx tree
    idx=$(git diff --cached --binary | sha256sum | cut -d' ' -f1)
    tree=$(find . -path ./.git -prune -o -type f -exec sha256sum {} + | LC_ALL=C sort | sha256sum | cut -d' ' -f1)
    printf '%s\n%s\n' "$idx" "$tree"
}

run_fixer() {
    local rc=0
    PATH="$T_BINDIR:$PATH" bash "$FIXER_PATH" > "$T_TMPDIR/out.log" 2>&1 || rc=$?
    FIXER_EXIT=$rc
}

# Build a PATH containing only fixture-controlled wrappers plus ordinary system
# utilities, with every executable named prettier removed. This keeps the
# missing-prettier fixture honest on hosts that have a global prettier: a fixer
# that resolves prettier through PATH cannot silently find a fallback tool.
setup_isolated_path() {
    local iso="$T_TMPDIR/isolated-bin"
    local old_ifs="$IFS"
    local dir cmd base
    mkdir -p "$iso"
    IFS=:
    for dir in $PATH; do
        [ -d "$dir" ] || continue
        for cmd in "$dir"/*; do
            [ -x "$cmd" ] || continue
            base=${cmd##*/}
            [ "$base" = prettier ] && continue
            [ -e "$iso/$base" ] || ln -s "$cmd" "$iso/$base" 2>/dev/null || true
        done
    done
    IFS="$old_ifs"
    for cmd in "$T_BINDIR"/*; do
        [ -e "$cmd" ] || continue
        base=${cmd##*/}
        ln -sf "$cmd" "$iso/$base"
    done
    printf '%s\n' "$iso"
}

run_fixer_isolated() {
    local iso rc=0
    iso=$(setup_isolated_path)
    PATH="$iso" bash "$FIXER_PATH" > "$T_TMPDIR/out.log" 2>&1 || rc=$?
    FIXER_EXIT=$rc
}

# Log predicates use substring matching, never token positions: fake-tool
# lines join "$*" with spaces, so a filename such as "a file.ts" is not one
# token and $2/$3 parsing would silently misclassify it.
#
# log_match <tool> <reject-or-empty> <need> [need ...]
# Require one line for <tool> holding every <need> substring and no <reject>.
# Needs go one-per-line through a temp file so a spaced filename stays single.
log_match() {
    local tool="$1" reject="$2" rc=0
    shift 2
    [ -f "$FAKE_TOOL_LOG" ] || return 1
    local needs_file="$T_TMPDIR/needs.$$"
    printf '%s\n' "$@" > "$needs_file"
    awk -v tool="$tool " -v reject="$reject" -v needs_file="$needs_file" '
        BEGIN {
            while ((getline req < needs_file) > 0) need[++n] = req
            close(needs_file)
        }
        index($0, tool) == 1 {
            if (reject != "" && index($0, reject) > 0) next
            ok = 1
            for (i = 1; i <= n; i++)
                if (need[i] != "" && index($0, need[i]) == 0) { ok = 0; break }
            if (ok) found = 1
        }
        END { exit(found ? 0 : 1) }
    ' "$FAKE_TOOL_LOG" || rc=$?
    rm -f "$needs_file"
    return "$rc"
}

log_has_flag() {
    local tool="$1" flag="$2" rc=0
    [ -f "$FAKE_TOOL_LOG" ] || return 1
    awk -v tool="$tool " -v flag="$flag" '
        index($0, tool) == 1 && index($0, flag) > 0 { found = 1 }
        END { exit(found ? 0 : 1) }
    ' "$FAKE_TOOL_LOG" || rc=$?
    return "$rc"
}

# A check-mode line for <tool> must follow its fix-mode line.
# <check_marker> marks check mode; <fix_marker> marks fix mode. An empty
# <fix_marker> makes any line without <check_marker> a fix line; an empty
# <check_marker> makes any line without <fix_marker> a check line. Fix wins
# when both markers share a line (some clippy fixers also log json format).
ordering_after_fix() {
    local tool="$1" check_marker="$2" fix_marker="$3" rc=0
    [ -f "$FAKE_TOOL_LOG" ] || return 1
    awk -v tool="$tool " -v check_marker="$check_marker" -v fix_marker="$fix_marker" '
        index($0, tool) == 1 {
            if (fix_marker != "" && index($0, fix_marker) > 0) fix = NR
            else if (check_marker != "" && index($0, check_marker) > 0) check = NR
            else if (fix_marker == "") fix = NR
            else check = NR
        }
        END { exit(fix > 0 && check > fix ? 0 : 1) }
    ' "$FAKE_TOOL_LOG" || rc=$?
    return "$rc"
}

TESTS_RUN=0
TESTS_PASSED=0
TESTS_FAILED=0

fail() { echo "FAIL: $1" >&2; TESTS_FAILED=$((TESTS_FAILED + 1)); }
pass() { echo "PASS: $1"; TESTS_PASSED=$((TESTS_PASSED + 1)); }
run_test() { local name="$1"; shift; TESTS_RUN=$((TESTS_RUN + 1)); echo "--- Test: $name ---"; if "$@"; then pass "$name"; else fail "$name"; fi; }

# ── tests ────────────────────────────────────────────────────────────────────
test_fixer_present() {
    if [ ! -f "$FIXER_PATH" ]; then
        echo "fixer absent: $FIXER_PATH (Task 2 has not landed)" >&2
        return 1
    fi
    return 0
}

test_fix_modes_and_final_gate() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn main() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/main.rs"
    printf '{"key":"FIXME_PRETTIER"}\n' > "$T_REPO/config.json"
    git add -- src/main.rs config.json

    local rust_before json_before
    rust_before=$(git show :src/main.rs | sha256sum | cut -d' ' -f1)
    json_before=$(git show :config.json | sha256sum | cut -d' ' -f1)

    run_fixer
    if [ "$FIXER_EXIT" -ne 0 ]; then
        echo "fixer exited $FIXER_EXIT" >&2
        cat "$T_TMPDIR/out.log" >&2
        cleanup_repo
        return 1
    fi

    log_match rustfmt "--check" src/main.rs || {
        echo "rustfmt fix mode did not run on the staged Rust file" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    log_match prettier "--check" --write config.json || {
        echo "prettier --write did not run on the staged JSON file" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    log_has_flag rustfmt --check || {
        echo "final gate did not rerun rustfmt in check mode" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    log_has_flag cargo --message-format=json || {
        echo "final gate did not rerun the Clippy check" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    ordering_after_fix rustfmt "--check" "" || {
        echo "final rustfmt check did not run after its fix invocation" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    ordering_after_fix prettier "--check" --write || {
        echo "final prettier check did not run after its fix invocation" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    ordering_after_fix cargo --message-format=json --fix || {
        echo "final clippy check did not run after its fix invocation" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    log_match cargo "" clippy --fix --allow-no-vcs || {
        echo "cargo clippy --fix --allow-no-vcs did not run" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }

    [ "$(git show :src/main.rs | sha256sum | cut -d' ' -f1)" != "$rust_before" ] || {
        echo "staged Rust bytes did not change" >&2; cleanup_repo; return 1;
    }
    [ "$(git show :config.json | sha256sum | cut -d' ' -f1)" != "$json_before" ] || {
        echo "staged JSON bytes did not change" >&2; cleanup_repo; return 1;
    }
    grep -q 'FIXED_RUSTFMT' "$T_REPO/src/main.rs" || {
        echo "Rust fix was not copied back to the worktree" >&2; cleanup_repo; return 1;
    }
    grep -q 'FIXED_PRETTIER' "$T_REPO/config.json" || {
        echo "JSON fix was not copied back to the worktree" >&2; cleanup_repo; return 1;
    }
    cleanup_repo
}

test_clippy_copies_only_staged_paths() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn main() {}\n' > "$T_REPO/src/main.rs"
    printf 'fn untouched() {}\n' > "$T_REPO/src/unstaged.rs"
    git add -- src/main.rs
    local unstaged_before
    unstaged_before=$(sha256sum < "$T_REPO/src/unstaged.rs" | cut -d' ' -f1)

    export FAKE_CLIPPY_STAGED="src/main.rs"
    export FAKE_CLIPPY_EXTRA="src/clippy_only.rs"
    run_fixer
    unset FAKE_CLIPPY_STAGED FAKE_CLIPPY_EXTRA

    if [ "$FIXER_EXIT" -ne 0 ]; then
        echo "fixer exited $FIXER_EXIT" >&2
        cat "$T_TMPDIR/out.log" >&2
        cleanup_repo
        return 1
    fi
    log_match cargo "" clippy --fix --allow-no-vcs || {
        echo "cargo clippy --fix --allow-no-vcs did not run" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    grep -q 'clippy-fixed' "$T_REPO/src/main.rs" || {
        echo "Clippy fix for the staged file was not copied back" >&2
        cleanup_repo; return 1;
    }
    grep -q 'clippy-fixed' < <(git show :src/main.rs) || {
        echo "Clippy fix for the staged file was not restaged" >&2
        cleanup_repo; return 1;
    }
    if [ -e "$T_REPO/src/clippy_only.rs" ]; then
        echo "Unstaged Clippy output was copied back into the worktree" >&2
        cleanup_repo; return 1;
    fi
    if git ls-files --error-unmatch src/clippy_only.rs >/dev/null 2>&1; then
        echo "Unstaged Clippy output was restaged" >&2
        cleanup_repo; return 1;
    fi
    [ "$(sha256sum < "$T_REPO/src/unstaged.rs" | cut -d' ' -f1)" = "$unstaged_before" ] || {
        echo "Unstaged source file was modified" >&2
        cleanup_repo; return 1;
    }
    cleanup_repo
}

test_partial_stage_refused() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn main() {}\n' > "$T_REPO/src/main.rs"
    git add -- src/main.rs
    printf 'fn main() { let unstaged = 1; }\n' > "$T_REPO/src/main.rs"

    local before after
    before=$(snapshot_hashes)
    run_fixer
    after=$(snapshot_hashes)

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Partially staged path was accepted" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1;
    }
    grep -Eqi 'partial|unstaged' "$T_TMPDIR/out.log" || {
        echo "Missing partial-stage refusal diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1;
    }
    [ "$before" = "$after" ] || {
        echo "Index or worktree changed on partial-stage refusal" >&2
        cleanup_repo; return 1;
    }
    [ ! -s "$FAKE_TOOL_LOG" ] || {
        echo "Tools ran before partial-stage refusal" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    cleanup_repo
}

test_empty_stage_is_noop() {
    new_repo
    printf '# nothing staged\n' > "$T_REPO/README.md"
    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Empty stage should be a successful no-op (exit $FIXER_EXIT)" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1;
    }
    [ ! -s "$FAKE_TOOL_LOG" ] || {
        echo "Tools ran with an empty index" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    cleanup_repo
}

test_missing_tool_fails_before_copyback() {
    new_repo
    rm -f "$T_REPO/node_modules/.bin/prettier" "$T_BINDIR/prettier"
    printf '{"key":"FIXME_PRETTIER"}\n' > "$T_REPO/config.json"
    git add -- config.json

    local before after
    before=$(snapshot_hashes)
    # Isolated PATH hides any globally installed prettier, so this fixture
    # fails on the absent local tool rather than on host tool availability.
    run_fixer_isolated
    after=$(snapshot_hashes)

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Missing local prettier was accepted" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1;
    }
    grep -q 'required tool' "$T_TMPDIR/out.log" || {
        echo "Missing-tool diagnostic missing" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1;
    }
    grep -q 'prettier' "$T_TMPDIR/out.log" || {
        echo "Diagnostic does not name prettier" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1;
    }
    grep -q 'npm ci' "$T_TMPDIR/out.log" || {
        echo "Missing prettier setup hint missing" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1;
    }
    [ "$before" = "$after" ] || {
        echo "Index or worktree changed when the tool was missing" >&2
        cleanup_repo; return 1;
    }
    cleanup_repo
}

test_formatter_failure_leaves_tree_unchanged() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn main() { /* FIXME_FMT_FAIL */ }\n' > "$T_REPO/src/main.rs"
    git add -- src/main.rs

    local before after
    before=$(snapshot_hashes)
    run_fixer
    after=$(snapshot_hashes)

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Formatter failure was swallowed" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1;
    }
    log_match rustfmt "--check" src/main.rs || {
        echo "Failing formatter was never invoked" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1;
    }
    [ "$before" = "$after" ] || {
        echo "Index or worktree changed on formatter failure" >&2
        cleanup_repo; return 1;
    }
    cleanup_repo
}

test_final_gate_failure_keeps_applied_fixes() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn main() { /* FIXME_RUSTFMT FIXME_UNFIXABLE */ }\n' > "$T_REPO/src/main.rs"
    git add -- src/main.rs

    run_fixer
    if [ "$FIXER_EXIT" -eq 0 ]; then
        echo "Final gate failure was swallowed" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    fi
    grep -Eqi 'manual repair|manually repair' "$T_TMPDIR/out.log" || {
        echo "Missing manual-repair guidance" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' "$T_REPO/src/main.rs" || {
        echo "Applied fix missing from worktree" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' < <(git show :src/main.rs) || {
        echo "Applied fix was not left staged" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXME_UNFIXABLE' "$T_REPO/src/main.rs" || {
        echo "Unfixable marker changed unexpectedly" >&2; cleanup_repo; return 1
    }
    log_has_flag rustfmt --check || {
        echo "Final rustfmt check did not run" >&2; cleanup_repo; return 1
    }
    ordering_after_fix rustfmt "--check" "" || {
        echo "Final gate check did not follow fix" >&2; cleanup_repo; return 1
    }
    cleanup_repo
}

test_staged_symlink_refused() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn main() {}\n' > "$T_REPO/src/real.rs"
    ln -s real.rs "$T_REPO/src/link.rs"
    git add -- src/real.rs src/link.rs

    local before after
    before=$(snapshot_hashes)
    run_fixer
    after=$(snapshot_hashes)

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Staged symlink was accepted" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -Eqi 'symlink' "$T_TMPDIR/out.log" || {
        echo "Missing symlink refusal diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ "$before" = "$after" ] || {
        echo "Index/worktree changed on symlink refusal" >&2; cleanup_repo; return 1
    }
    [ -L "$T_REPO/src/link.rs" ] || {
        echo "Staged symlink was dereferenced" >&2; cleanup_repo; return 1
    }
    [ ! -s "$FAKE_TOOL_LOG" ] || {
        echo "Tools ran before symlink refusal" >&2; cleanup_repo; return 1
    }
    cleanup_repo
}

test_copy_back_preserves_unstaged_hardlinks() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn one() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/one.rs"
    git add -- src/one.rs
    ln "$T_REPO/src/one.rs" "$T_REPO/src/unstaged.rs"

    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Fixer rejected hard-link fixture"
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' "$T_REPO/src/one.rs" || {
        echo "Staged hard-link destination was not fixed"
        cleanup_repo; return 1
    }
    grep -q 'FIXME_RUSTFMT' "$T_REPO/src/unstaged.rs" || {
        echo "Copy-back mutated an unstaged hard-link sibling"
        cleanup_repo; return 1
    }
    [ ! -e "$T_REPO/src/unstaged.rs" ] || [ ! -L "$T_REPO/src/unstaged.rs" ] || {
        echo "Hard-link sibling unexpectedly became a symlink"
        cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' < <(git show :src/one.rs) || {
        echo "Fixed hard-link destination was not staged"
        cleanup_repo; return 1
    }
    cleanup_repo
}

test_copy_failure_rolls_back() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn one() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/one.rs"
    printf 'fn two() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/two.rs"
    git add -- src/one.rs src/two.rs

    local before after
    before=$(snapshot_hashes)
    export FAKE_CP_FAIL_BASENAME="two.rs"
    run_fixer
    unset FAKE_CP_FAIL_BASENAME
    after=$(snapshot_hashes)

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Copy-back failure was swallowed" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    log_match cp "" 'tree/src/two.rs' || {
        echo "Failing copy-back was not attempted" >&2
        cat "$FAKE_TOOL_LOG" >&2; cleanup_repo; return 1
    }
    if grep -q 'FIXED_RUSTFMT' "$T_REPO/src/one.rs"; then
        echo "First staged file was not rolled back" >&2; cleanup_repo; return 1
    fi
    [ "$before" = "$after" ] || {
        echo "Index/worktree changed after copy-back failure" >&2; cleanup_repo; return 1
    }
    cleanup_repo
}

# S2 (ns-822): stale-check TOCTOU - revalidate before copy-back.
test_midrun_worktree_mutation_aborts_without_overwrite() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn main() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/main.rs"
    git add -- src/main.rs
    local before_idx
    before_idx=$(git diff --cached --binary | sha256sum | cut -d' ' -f1)

    export FAKE_MUTATE_WORKTREE_FILE="$T_REPO/src/main.rs"
    export FAKE_MUTATE_WORKTREE_CONTENT='fn main() { /* MIDRUN_USER_EDIT */ }'
    run_fixer
    unset FAKE_MUTATE_WORKTREE_FILE FAKE_MUTATE_WORKTREE_CONTENT

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Mid-run worktree mutation was not detected" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -Eqi 'drift|changed|stale|unstaged|partial|refus' "$T_TMPDIR/out.log" || {
        echo "Missing drift diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ "$(git diff --cached --binary | sha256sum | cut -d' ' -f1)" = "$before_idx" ] || {
        echo "Index changed after mid-run mutation" >&2
        cleanup_repo; return 1
    }
    grep -q 'MIDRUN_USER_EDIT' "$T_REPO/src/main.rs" || {
        echo "Fixer overwrote the mid-run worktree mutation" >&2
        cleanup_repo; return 1
    }
    if grep -q 'FIXED_RUSTFMT' "$T_REPO/src/main.rs"; then
        echo "Fixer copy-back ran despite drift" >&2
        cleanup_repo; return 1
    fi
    cleanup_repo
}

# S3 (ns-822): git add failure must trigger rollback, not leave mutated tree.
test_git_add_failure_rolls_back_worktree() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn one() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/one.rs"
    printf 'fn two() {}\n' > "$T_REPO/src/two.rs"
    git add -- src/one.rs src/two.rs
    local before
    before=$(snapshot_hashes)

    export FAKE_GIT_ADD_FAIL=1
    run_fixer
    unset FAKE_GIT_ADD_FAIL

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "git add failure was swallowed" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    if grep -q 'FIXED_RUSTFMT' "$T_REPO/src/one.rs"; then
        echo "Worktree was not rolled back after git add failure" >&2
        cleanup_repo; return 1
    fi
    [ "$(snapshot_hashes)" = "$before" ] || {
        echo "Index/worktree changed after git add failure" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S3 (ns-822): restore failure must be reported, not claimed unchanged.
test_restore_failure_is_reported() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn one() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/one.rs"
    printf 'fn two() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/two.rs"
    git add -- src/one.rs src/two.rs

    export FAKE_CP_FAIL_BASENAME="two.rs"
    # Restore failure when rolling back backup/0 (one.rs). Source arg is backup/0.
    export FAKE_CP_FAIL_RESTORE_BASENAME="0"
    run_fixer
    unset FAKE_CP_FAIL_BASENAME FAKE_CP_FAIL_RESTORE_BASENAME

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Restore failure was swallowed" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    if grep -q 'Rolled back copied paths; index and worktree are unchanged.' "$T_TMPDIR/out.log"; then
        echo "Script claimed unchanged despite restore failure" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    fi
    grep -Eqi 'rollback|restore|failed|manual' "$T_TMPDIR/out.log" || {
        echo "Missing restore-failure diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    cleanup_repo
}

# S4 (ns-822): missing temp-checkout source must fail and not restage.
test_missing_temp_checkout_source_fails_without_restage() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn main() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/main.rs"
    git add -- src/main.rs
    local before
    before=$(snapshot_hashes)

    export FAKE_DELETE_CHECKOUT_BASENAME="main.rs"
    run_fixer
    unset FAKE_DELETE_CHECKOUT_BASENAME

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Missing temp source was swallowed" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -Eqi 'missing|source|checkout' "$T_TMPDIR/out.log" || {
        echo "Missing missing-source diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ "$(snapshot_hashes)" = "$before" ] || {
        echo "Index/worktree changed after missing source" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S6 (ns-822): leading-dash filename fixed correctly.
test_leading_dash_filename_fixed() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn dash() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/-bad.rs"
    git add -- "$T_REPO/src/-bad.rs"
    local before
    before=$(git show -- :src/-bad.rs | sha256sum | cut -d' ' -f1)

    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Fixer failed on leading-dash filename" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ "$(git show :src/-bad.rs | sha256sum | cut -d' ' -f1)" != "$before" ] || {
        echo "Leading-dash staged file was not fixed" >&2
        cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' "$T_REPO/src/-bad.rs" || {
        echo "Leading-dash fix not copied back" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S6 (ns-822): unchanged clean files keep inode/mtime.
test_clean_files_not_rewritten() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn clean() {}\n' > "$T_REPO/src/clean.rs"
    git add -- src/clean.rs
    local inode_before mtime_before
    inode_before=$(stat -c '%i' "$T_REPO/src/clean.rs" 2>/dev/null || stat -f '%i' "$T_REPO/src/clean.rs")
    mtime_before=$(stat -c '%y' "$T_REPO/src/clean.rs" 2>/dev/null || stat -f '%m' "$T_REPO/src/clean.rs")

    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Fixer failed on clean file" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    local inode_after mtime_after
    inode_after=$(stat -c '%i' "$T_REPO/src/clean.rs" 2>/dev/null || stat -f '%i' "$T_REPO/src/clean.rs")
    mtime_after=$(stat -c '%y' "$T_REPO/src/clean.rs" 2>/dev/null || stat -f '%m' "$T_REPO/src/clean.rs")
    [ "$inode_before" = "$inode_after" ] || {
        echo "Clean file inode changed (rewritten unnecessarily)" >&2
        cleanup_repo; return 1
    }
    [ "$mtime_before" = "$mtime_after" ] || {
        echo "Clean file mtime changed (rewritten unnecessarily)" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S8 (ns-822): unmerged entries refused.
test_unmerged_entries_refused() {
    new_repo
    printf 'base\n' > "$T_REPO/f.txt"
    git add -- f.txt
    git commit -qm base
    # Branch from the commit: the initial branch name is the machine's choice.
    local base
    base=$(git rev-parse HEAD)
    git checkout -qb b1
    printf 'b1\n' > "$T_REPO/f.txt"
    git commit -qam b1
    git checkout -qb b2 "$base"
    printf 'b2\n' > "$T_REPO/f.txt"
    git commit -qam b2
    git merge b1 >/dev/null 2>&1 || true
    # leave unmerged

    local before
    before=$(git ls-files -u | sha256sum | cut -d' ' -f1)
    run_fixer
    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Unmerged entries were accepted" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -Eqi 'unmerged|conflict' "$T_TMPDIR/out.log" || {
        echo "Missing unmerged-entry diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ "$(git ls-files -u | sha256sum | cut -d' ' -f1)" = "$before" ] || {
        echo "Unmerged state changed" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S8 (ns-822): intent-to-add entries refused.
test_intent_to_add_refused() {
    new_repo
    printf 'fn main() {}\n' > "$T_REPO/src.rs"
    git add -N -- src.rs
    local before
    before=$(snapshot_hashes)
    run_fixer
    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Intent-to-add entry was accepted" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -Eqi 'intent.to.add|unmerged|refused' "$T_TMPDIR/out.log" || {
        echo "Missing intent-to-add diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ "$(snapshot_hashes)" = "$before" ] || {
        echo "Index/worktree changed on intent-to-add refusal" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S10 (ns-822): symlinked parent directory must not be written through.
test_symlinked_parent_dir_not_followed() {
    new_repo
    mkdir -p "$T_REPO/src" "$T_TMPDIR/outside"
    printf 'fn main() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/main.rs"
    git add -- src/main.rs
    # Replace src with a symlink to outside dir containing a same-named file.
    rm -rf "$T_REPO/src"
    ln -s "$T_TMPDIR/outside" "$T_REPO/src"
    printf 'fn main() { /* FIXME_RUSTFMT */ }\n' > "$T_TMPDIR/outside/main.rs"

    local outside_before
    outside_before=$(sha256sum < "$T_TMPDIR/outside/main.rs" | cut -d' ' -f1)
    run_fixer
    local outside_after
    outside_after=$(sha256sum < "$T_TMPDIR/outside/main.rs" | cut -d' ' -f1)

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Symlinked parent dir was accepted" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ "$outside_before" = "$outside_after" ] || {
        echo "Copy-back wrote through symlinked parent dir to outside target" >&2
        cleanup_repo; return 1
    }
    grep -Eqi 'symlink|parent|refus|drift' "$T_TMPDIR/out.log" || {
        echo "Missing symlinked-parent diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    cleanup_repo
}

# S10 (ns-822): non-staged symlink in full index materialized tree is refused.
test_non_staged_symlink_in_index_refused() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'target\n' > "$T_REPO/real.txt"
    ln -s real.txt "$T_REPO/link.txt"
    printf 'fn main() {}\n' > "$T_REPO/src/main.rs"
    git add -- real.txt link.txt src/main.rs
    git commit -qm base
    # stage only main.rs change; link.txt remains in index as symlink but not staged
    printf 'fn main() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/main.rs"
    git add -- src/main.rs

    local before
    before=$(snapshot_hashes)
    run_fixer
    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Non-staged symlink in materialized tree was accepted" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -Eqi 'symlink' "$T_TMPDIR/out.log" || {
        echo "Missing symlink diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ "$(snapshot_hashes)" = "$before" ] || {
        echo "Index/worktree changed despite symlink refusal" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S7 (ns-822): outside-repo hardlink sibling preserved on copy-back.
test_copy_back_preserves_outside_repo_hardlink() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn one() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/one.rs"
    git add -- src/one.rs
    ln "$T_REPO/src/one.rs" "$T_TMPDIR/outside-hardlink.rs"

    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Fixer failed with outside hardlink sibling" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' "$T_REPO/src/one.rs" || {
        echo "Staged file was not fixed" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXME_RUSTFMT' "$T_TMPDIR/outside-hardlink.rs" || {
        echo "Outside-repo hardlink sibling was mutated" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S7 (ns-822): staged whitespace filename is handled.
test_whitespace_filename_fixed() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn ws() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/a b.rs"
    git add -- "$T_REPO/src/a b.rs"
    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Fixer failed on whitespace filename" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' "$T_REPO/src/a b.rs" || {
        echo "Whitespace filename not fixed" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S7 (ns-822): Cargo.toml-only staged change is handled.
test_cargo_toml_only_staged() {
    new_repo
    cat > "$T_REPO/Cargo.toml" <<'TOML'
[package]
name = "demo"
version = "0.1.0"
edition = "2021"
TOML
    mkdir -p "$T_REPO/src"
    printf 'fn main() {}\n' > "$T_REPO/src/main.rs"
    git add -- Cargo.toml src/main.rs
    git commit -qm base
    printf '\n# comment\n' >> "$T_REPO/Cargo.toml"
    git add -- Cargo.toml
    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Fixer failed on Cargo.toml-only stage" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    cleanup_repo
}


# S7 (ns-822): hardlink sibling preserved through forced rollback.
test_hardlink_forced_rollback_preserves_sibling() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn one() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/one.rs"
    git add -- src/one.rs
    ln "$T_REPO/src/one.rs" "$T_REPO/src/unstaged.rs"
    local sib_inode before
    sib_inode=$(stat -c '%i' "$T_REPO/src/unstaged.rs" 2>/dev/null || stat -f '%i' "$T_REPO/src/unstaged.rs")
    before=$(snapshot_hashes)

    export FAKE_GIT_ADD_FAIL=1
    run_fixer
    unset FAKE_GIT_ADD_FAIL

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "git add failure was swallowed with hardlink sibling" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXME_RUSTFMT' "$T_REPO/src/one.rs" || {
        echo "Staged hardlink destination was not rolled back" >&2
        cleanup_repo; return 1
    }
    grep -q 'FIXME_RUSTFMT' "$T_REPO/src/unstaged.rs" || {
        echo "Hardlink sibling was mutated during forced rollback" >&2
        cleanup_repo; return 1
    }
    local sib_inode_after
    sib_inode_after=$(stat -c '%i' "$T_REPO/src/unstaged.rs" 2>/dev/null || stat -f '%i' "$T_REPO/src/unstaged.rs")
    [ "$sib_inode" = "$sib_inode_after" ] || {
        echo "Hardlink sibling inode changed during rollback" >&2
        cleanup_repo; return 1
    }
    [ "$(snapshot_hashes)" = "$before" ] || {
        echo "Index/worktree changed after hardlink rollback" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S7 (ns-822): newline in staged filename is handled. Use a Prettier-routed
# file because rustc's dep-info format cannot represent newline paths.
test_newline_filename_fixed() {
    new_repo
    mkdir -p "$T_REPO/src"
    local f=$'src/line\nbreak.json'
    printf '{"note": "FIXME_PRETTIER"}\n' > "$T_REPO/$f"
    git add -- "$f"
    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Fixer failed on newline filename" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -q 'FIXED_PRETTIER' "$T_REPO/$f" || {
        echo "Newline filename not fixed in worktree" >&2
        cleanup_repo; return 1
    }
    grep -q 'FIXED_PRETTIER' < <(git show ":$f") || {
        echo "Newline filename not restaged" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S7 (ns-822): staged rename is handled.
test_rename_staged_file_fixed() {
    new_repo
    mkdir -p "$T_REPO/src"
    printf 'fn renamed() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/old.rs"
    git add -- src/old.rs
    git mv src/old.rs src/new.rs
    run_fixer
    [ "$FIXER_EXIT" -eq 0 ] || {
        echo "Fixer failed on staged rename" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    [ ! -e "$T_REPO/src/old.rs" ] || {
        echo "Old path reappeared after rename fix" >&2
        cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' "$T_REPO/src/new.rs" || {
        echo "Renamed path not fixed in worktree" >&2
        cleanup_repo; return 1
    }
    grep -q 'FIXED_RUSTFMT' < <(git show :src/new.rs) || {
        echo "Renamed path not restaged" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}

# S7 (ns-822): real failing copy (non-writable destination dir) rolls back.
test_real_copy_failure_rolls_back() {
    new_repo
    mkdir -p "$T_REPO/src" "$T_REPO/zlocked"
    printf 'fn one() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/src/one.rs"
    printf 'fn two() { /* FIXME_RUSTFMT */ }\n' > "$T_REPO/zlocked/two.rs"
    git add -- src/one.rs zlocked/two.rs
    local before
    before=$(snapshot_hashes)

    export FAKE_CHMOD_DIR_AFTER_FIX="$T_REPO/zlocked"
    run_fixer
    unset FAKE_CHMOD_DIR_AFTER_FIX
    chmod 0755 "$T_REPO/zlocked" 2>/dev/null || true

    [ "$FIXER_EXIT" -ne 0 ] || {
        echo "Real copy-back failure was swallowed" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    grep -Eqi 'copy-back failed|copy.*failed' "$T_TMPDIR/out.log" || {
        echo "Missing real copy-back failure diagnostic" >&2
        cat "$T_TMPDIR/out.log" >&2; cleanup_repo; return 1
    }
    if grep -q 'FIXED_RUSTFMT' "$T_REPO/src/one.rs"; then
        echo "Earlier staged file was not rolled back after real copy failure" >&2
        cleanup_repo; return 1
    fi
    grep -q 'FIXME_RUSTFMT' "$T_REPO/zlocked/two.rs" || {
        echo "Uncopyable staged file changed on real failure" >&2
        cleanup_repo; return 1
    }
    [ "$(snapshot_hashes)" = "$before" ] || {
        echo "Index/worktree changed after real copy failure" >&2
        cleanup_repo; return 1
    }
    cleanup_repo
}


run_test "Fixer script present" test_fixer_present
run_test "Fix modes run and final gate reruns" test_fix_modes_and_final_gate
run_test "Clippy copy-back is staged-path only" test_clippy_copies_only_staged_paths
run_test "Partially staged path refused before mutation" test_partial_stage_refused
run_test "Empty stage is a no-op" test_empty_stage_is_noop
run_test "Missing tool fails before copy-back" test_missing_tool_fails_before_copyback
run_test "Formatter failure leaves tree unchanged" test_formatter_failure_leaves_tree_unchanged
run_test "Final gate failure keeps applied fixes staged" test_final_gate_failure_keeps_applied_fixes
run_test "Staged symlink refused before mutation" test_staged_symlink_refused
run_test "Copy-back preserves unstaged hard links" test_copy_back_preserves_unstaged_hardlinks
run_test "Copy-back failure rolls back worktree" test_copy_failure_rolls_back
run_test "Mid-run worktree mutation aborts without overwrite (S2 ns-822)" test_midrun_worktree_mutation_aborts_without_overwrite
run_test "Git add failure rolls back worktree (S3 ns-822)" test_git_add_failure_rolls_back_worktree
run_test "Restore failure is reported (S3 ns-822)" test_restore_failure_is_reported
run_test "Missing temp-checkout source fails without restage (S4 ns-822)" test_missing_temp_checkout_source_fails_without_restage
run_test "Leading-dash filename fixed correctly (S6 ns-822)" test_leading_dash_filename_fixed
run_test "Clean files are not rewritten (S6 ns-822)" test_clean_files_not_rewritten
run_test "Unmerged entries refused (S8 ns-822)" test_unmerged_entries_refused
run_test "Intent-to-add entries refused (S8 ns-822)" test_intent_to_add_refused
run_test "Symlinked parent dir not followed (S10 ns-822)" test_symlinked_parent_dir_not_followed
run_test "Non-staged symlink in materialized tree refused (S10 ns-822)" test_non_staged_symlink_in_index_refused
run_test "Outside-repo hardlink sibling preserved (S7 ns-822)" test_copy_back_preserves_outside_repo_hardlink
run_test "Whitespace filename fixed (S7 ns-822)" test_whitespace_filename_fixed
run_test "Cargo.toml-only staged change handled (S7 ns-822)" test_cargo_toml_only_staged
run_test "Hardlink forced rollback preserves sibling (S7 ns-822)" test_hardlink_forced_rollback_preserves_sibling
run_test "Newline filename fixed (S7 ns-822)" test_newline_filename_fixed
run_test "Staged rename fixed (S7 ns-822)" test_rename_staged_file_fixed
run_test "Real failing copy rolls back (S7 ns-822)" test_real_copy_failure_rolls_back

echo ""
echo "=== Summary ==="
echo "Tests run: $TESTS_RUN"
echo "Passed: $TESTS_PASSED"
echo "Failed: $TESTS_FAILED"

[ $TESTS_FAILED -eq 0 ] || exit 1
