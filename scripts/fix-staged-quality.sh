#!/usr/bin/env bash
# Staged auto-fixer: repairs safe formatting/lint issues in staged content.
# Opt-in companion to the read-only scripts/check-staged-quality.sh gate.
# Materializes the full index in a temporary non-VCS checkout, runs local
# fixers there, copies back and restages ONLY paths the user staged, then
# reruns the read-only gate. Never rewrites unstaged source.
# Note (S11, ns-822): Clippy --fix compiles staged code and executes its build
# scripts / proc macros as part of that compilation.
set -euo pipefail

if ! ROOT="$(git rev-parse --show-toplevel 2>/dev/null)"; then
    echo "error: not inside a git repository" >&2
    exit 1
fi
cd "$ROOT"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GATE="$SCRIPT_DIR/check-staged-quality.sh"
if [ ! -f "$GATE" ]; then
    echo "error: quality gate not found: $GATE" >&2
    exit 1
fi

# S5 (ns-822): shared classification helper (parity with gate).
# shellcheck source=scripts/staged-quality-common.sh
. "$SCRIPT_DIR/staged-quality-common.sh"

# S2 (ns-822): capture destination identity before tool execution and revalidate
# before copy-back to avoid stale-check TOCTOU.
dest_identity() {
    local path="$1"
    if [ -L "$path" ]; then
        local target
        target=$(readlink -- "$path" 2>/dev/null || readlink "$path" 2>/dev/null || printf '?')
        printf 'L:%s' "$target"
    elif [ -e "$path" ]; then
        if stat -c '%d:%i:%f:%s:%Y' "$path" >/dev/null 2>&1; then
            stat -c 'F:%d:%i:%f:%s:%Y' -- "$path"
        else
            stat -f 'F:%d:%i:%p:%z:%m' -- "$path" 2>/dev/null || printf 'F:?'
        fi
    else
        printf 'N'
    fi
}

check_symlinked_parents() {
    local file destdir probe
    for file in "${StagedFiles[@]}"; do
        destdir="$(dirname "$ROOT/$file")"
        probe="$destdir"
        while [ "$probe" != "$ROOT" ] && [ "$probe" != "/" ] && [ "$probe" != "." ] && [ -n "$probe" ]; do
            if [ -L "$probe" ]; then
                echo "error: symlinked parent directory in staged path: $probe" >&2
                echo "  Refusing to copy back through a symlinked parent (S10, ns-822)." >&2
                exit 1
            fi
            probe="$(dirname "$probe")"
        done
    done
}

capture_validation_state() {
    : > "$STAGED_STATE_FILE"
    : > "$DEST_STATE_FILE"
    local file
    if ! git ls-files --stage -z -- "${StagedFiles[@]}" >"$STAGED_STATE_FILE"; then
        echo "error: could not capture staged index state" >&2
        exit 1
    fi
    for file in "${StagedFiles[@]}"; do
        printf '%s\t%s\0' "$file" "$(dest_identity "$ROOT/$file")" >> "$DEST_STATE_FILE"
    done
}

verify_validation_state() {
    local phase="$1" file expected current state_tmp
    # Re-run partial-stage check (S2, ns-822).
    for file in "${StagedFiles[@]}"; do
        if ! git diff --quiet -- "$file"; then
            echo "error: staged path changed during $phase: $file" >&2
            echo "  Refusing to copy back over drifted worktree/index state." >&2
            exit 1
        fi
    done
    # Re-run index-mode/stage check (S2/S8, ns-822).
    state_tmp="$STAGED_STATE_FILE.now"
    if ! git ls-files --stage -z -- "${StagedFiles[@]}" >"$state_tmp"; then
        echo "error: could not revalidate staged index state" >&2
        exit 1
    fi
    if ! cmp -s "$STAGED_STATE_FILE" "$state_tmp"; then
        echo "error: staged index state changed during $phase" >&2
        echo "  Refusing to copy back over drifted index state." >&2
        rm -f "$state_tmp"
        exit 1
    fi
    rm -f "$state_tmp"
    # Refuse unmerged entries that appeared mid-run (S2/S8, ns-822).
    if git ls-files -u -- "${StagedFiles[@]}" | grep -q .; then
        echo "error: unmerged index entries detected during $phase" >&2
        exit 1
    fi
    # Destination identity check (S2, ns-822).
    while IFS=$'\t' read -r -d '' file expected; do
        [ -n "$file" ] || continue
        current=$(dest_identity "$ROOT/$file")
        if [ "$current" != "$expected" ]; then
            echo "error: destination identity changed during $phase: $file" >&2
            echo "  Refusing to copy back over drifted destination." >&2
            exit 1
        fi
    done < "$DEST_STATE_FILE"
    check_symlinked_parents
}

# ── Staged paths (NUL-delimited; exclude .NeuroStrata/, deleted, empty) ──────
STAGED_LIST="$(mktemp "${TMPDIR:-/tmp}/fix-staged-list.XXXXXX")"
STAGED_ERR="$STAGED_LIST.err"
INDEX_LIST="$(mktemp "${TMPDIR:-/tmp}/fix-staged-index.XXXXXX")"
STAGED_STATE_FILE="$(mktemp "${TMPDIR:-/tmp}/fix-staged-state.XXXXXX")"
DEST_STATE_FILE="$(mktemp "${TMPDIR:-/tmp}/fix-staged-dest.XXXXXX")"
tmpdir=""
copy_phase_active=0
copied_count=0
rollback_claimed=0
# shellcheck disable=SC2154,SC2329  # rc is assigned inside the trap; trap invokes this indirectly
cleanup_tmp() {
    rc=$?
    trap - EXIT INT TERM HUP
    if [ "$copy_phase_active" = "1" ] && [ "$rollback_claimed" = "0" ]; then
        rollback_copyback "$((copied_count - 1))" >/dev/null 2>&1 || true
    fi
    rm -f "$STAGED_LIST" "$STAGED_ERR" "$INDEX_LIST" "$STAGED_STATE_FILE" "$DEST_STATE_FILE"
    if [ -n "$tmpdir" ]; then rm -rf "$tmpdir"; fi
    exit "$rc"
}
trap cleanup_tmp EXIT INT TERM HUP

if ! git diff --cached --name-only --diff-filter=ACMRT -z >"$STAGED_LIST" 2>"$STAGED_ERR"; then
    echo "error: could not enumerate staged files" >&2
    cat "$STAGED_ERR" >&2 || true
    exit 1
fi

StagedFiles=()
while IFS= read -r -d '' file; do
    case "$file" in
        .NeuroStrata/*|"") continue ;;
    esac
    StagedFiles+=("$file")
done < "$STAGED_LIST"

# ── Refuse unmerged / intent-to-add index states (S8, ns-822) ───────────────
if git ls-files -u -- | grep -q .; then
    echo "error: unmerged index entries detected" >&2
    echo "  Resolve conflicts before running the staged fixer." >&2
    exit 1
fi
# Intent-to-add entries (`git add -N`) are not fully staged content.
if git status --porcelain --untracked-files=no -- | grep -q '^ A '; then
    echo "error: intent-to-add index entries detected" >&2
    echo "  Stage the file content (git add -- <path>) or remove the intent-to-add" >&2
    echo "  entry before running the staged fixer." >&2
    exit 1
fi

if [ ${#StagedFiles[@]} -eq 0 ]; then
    echo "no staged paths to fix (successful no-op)"
    exit 0
fi

# ── Refuse partially staged paths before touching anything ──────────────────
for file in "${StagedFiles[@]}"; do
    if ! git diff --quiet -- "$file"; then
        echo "error: staged path has unstaged worktree changes: $file" >&2
        echo "  Partial staging is refused: this fixer must never rewrite work" >&2
        echo "  the user has not staged. Stage or discard the remaining changes" >&2
        echo "  (git add -- \"$file\" / git restore -- \"$file\"), then rerun." >&2
        exit 1
    fi
done

# ── Refuse staged symlinks before any checkout or tool mutation ─────────────
# A copy-back would dereference the link and rewrite its target, so symlink
# paths are rejected up front. Enumerate index entries NUL-safe; mode 120000
# is Git's symlink entry.
if ! git ls-files --stage -z >"$INDEX_LIST"; then
    echo "error: could not inspect staged index entries" >&2
    exit 1
fi
SymlinkStaged=()
while IFS= read -r -d '' entry; do
    case "${entry%% *}" in
        120000) SymlinkStaged+=("${entry#*$'\t'}") ;;
    esac
done < "$INDEX_LIST"

for file in "${StagedFiles[@]}"; do
    for sym in ${SymlinkStaged[@]+"${SymlinkStaged[@]}"}; do
        if [ "$file" = "$sym" ]; then
            echo "error: staged symlink refused: $file" >&2
            echo "  Symlinked staged paths are refused before any copy-back:" >&2
            echo "  dereferencing would rewrite the link target. Replace the" >&2
            echo "  symlink with a regular file or unstage it, then rerun." >&2
            exit 1
        fi
    done
done

# Capture state after initial checks (S2, ns-822).
capture_validation_state
check_symlinked_parents

# ── Materialize the full index in an isolated, non-VCS tree ──────────────────
tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/fix-staged.XXXXXX")
CHECK_ROOT="$tmpdir/tree"
mkdir -p "$CHECK_ROOT"
if ! git checkout-index --all --prefix="$CHECK_ROOT/"; then
    echo "error: could not materialize staged content" >&2
    exit 1
fi

# Refuse/neutralise non-staged symlinks in materialized temp tree (S10, ns-822).
while IFS= read -r -d '' sym; do
    rel=${sym#"$CHECK_ROOT/"}
    echo "error: symlink found in materialized staged tree: $rel" >&2
    echo "  Refusing to run fixers over a tree containing symlink aliases." >&2
    exit 1
done < <(find "$CHECK_ROOT" -type l -print0)

# ── Classify staged paths exactly as the read-only gate does ─────────────────
RustFiles=()
JsTsFiles=()
OtherFiles=()
ClippyStaged=()

for file in "${StagedFiles[@]}"; do
    case "$file" in
        *.rs) RustFiles+=("$file"); ClippyStaged+=("$file") ;;
        *.js|*.jsx|*.ts|*.tsx|*.mjs|*.cjs) JsTsFiles+=("$file") ;;
        *.json|*.css|*.scss|*.html|*.md|*.yml|*.yaml) OtherFiles+=("$file") ;;
        */Cargo.toml|Cargo.toml) ClippyStaged+=("$file") ;;
        # S5 (ns-822): data/artifact paths are never probed for shebangs in the
        # fixer, matching the gate's skip arm.
        *.map|*.lock|*.toml|*.png|*.jpg|*.jpeg|*.gif|*.webp|*.ico|*.woff|*.woff2|*.ttf|*.wasm|*.rlib|*.rmeta|*.d|dist/*|*/dist/*) ;;
        *)
            # Shell scripts are checked by the gate, not auto-fixed; skip.
            ;;
    esac
done

# ── Tool resolution: local paths only, same guidance as the gate ────────────
resolve_tool() {
    local name="$1" candidate resolved; shift
    for candidate in "$@"; do
        case "$candidate" in
            /*) resolved="$candidate" ;;
            *) resolved="$ROOT/$candidate" ;;
        esac
        if [ -x "$resolved" ]; then
            printf '%s' "$resolved"
            return 0
        fi
    done
    if resolved=$(command -v "$name" 2>/dev/null); then
        case "$resolved" in
            /*) printf '%s' "$resolved" ;;
            *) printf '%s/%s' "$ROOT" "$resolved" ;;
        esac
        return 0
    fi
    printf ''
    return 1
}

missing_tool() {
    local name="$1"
    local setup_hint="$2"
    echo "error: required tool '$name' not found — install it locally:" >&2
    echo "  $setup_hint" >&2
    exit 1
}

# ── Fix 1: Rust formatting (no --check; edition per crate) (S5/S6, ns-822) ──
edition_for_rust_file() {
    local file="$1" dir toml ed
    dir="$(dirname "$CHECK_ROOT/$file")"
    while [ "$dir" != "$CHECK_ROOT" ] && [ "$dir" != "/" ] && [ "$dir" != "." ]; do
        toml="$dir/Cargo.toml"
        if [ -f "$toml" ]; then
            ed="$(sed -n 's/^edition[[:space:]]*=[[:space:]]*"\([0-9][0-9]*\)".*/\1/p' "$toml" 2>/dev/null | head -n 1 || true)"
            if [ -n "$ed" ]; then printf '%s' "$ed"; return 0; fi
        fi
        dir="$(dirname "$dir")"
    done
    toml="$CHECK_ROOT/Cargo.toml"
    if [ -f "$toml" ]; then
        ed="$(sed -n 's/^edition[[:space:]]*=[[:space:]]*"\([0-9][0-9]*\)".*/\1/p' "$toml" 2>/dev/null | head -n 1 || true)"
        if [ -n "$ed" ]; then printf '%s' "$ed"; return 0; fi
    fi
    printf '2021'
}

if [ ${#RustFiles[@]} -gt 0 ]; then
    RUSTFMT=$(resolve_tool rustfmt node_modules/.bin/rustfmt || true)
    if [ -z "$RUSTFMT" ]; then
        missing_tool rustfmt "rustup component add rustfmt"
    fi
    for rust_file in "${RustFiles[@]}"; do
        rust_edition="$(edition_for_rust_file "$rust_file")"
        # S6 (ns-822): protect leading-dash filenames.
        safe_rust_file="./$rust_file"
        (cd "$CHECK_ROOT" && "$RUSTFMT" --edition "$rust_edition" --config skip_children=true "$safe_rust_file") || {
            echo "error: rustfmt fix failed: $rust_file" >&2
            exit 1
        }
    done
fi

# ── Fix 2: Clippy (isolated non-VCS checkout needs --allow-no-vcs) ───────────
if [ ${#ClippyStaged[@]} -gt 0 ]; then
    CARGO=$(resolve_tool cargo node_modules/.bin/cargo || true)
    if [ -z "$CARGO" ]; then
        missing_tool cargo "install the Rust toolchain via https://rustup.rs"
    fi
    clippy_target_dir="$tmpdir/clippy-target"
    mkdir -p "$clippy_target_dir"
    (cd "$CHECK_ROOT" && CARGO_TARGET_DIR="$clippy_target_dir" "$CARGO" clippy --fix --workspace --all-targets --locked --allow-dirty --allow-staged --allow-no-vcs) || {
        echo "error: cargo clippy --fix failed" >&2
        exit 1
    }
fi

# ── Fix 3: JavaScript/TypeScript + other Prettier formats ───────────────────
PRETTIER_FILES=()
for file in ${JsTsFiles[@]+"${JsTsFiles[@]}"} ${OtherFiles[@]+"${OtherFiles[@]}"}; do
    case "$file" in
        dist/*|*/dist/*) continue ;;
        *) PRETTIER_FILES+=("$file") ;;
    esac
done

if [ ${#PRETTIER_FILES[@]} -gt 0 ]; then
    if [ ! -x "$ROOT/node_modules/.bin/prettier" ]; then
        missing_tool prettier "npm ci"
    fi
    # S6 (ns-822): protect leading-dash filenames.
    SAFE_PRETTIER_FILES=()
    for pf in "${PRETTIER_FILES[@]}"; do SAFE_PRETTIER_FILES+=("./$pf"); done
    (cd "$CHECK_ROOT" && "$ROOT/node_modules/.bin/prettier" --write -- "${SAFE_PRETTIER_FILES[@]}") || {
        echo "error: prettier --write failed" >&2
        exit 1
    }
fi

# ── Copy back and restage ONLY the paths the user staged ─────────────────────
# Revalidate before any worktree mutation (S2, ns-822).
verify_validation_state "fixer tool execution"

# Back up every staged destination before the first worktree mutation so a
# failed copy can restore the exact prior worktree. -P never dereferences a
# symlink, and staged symlinks were refused above.
BACKUP_ROOT="$tmpdir/backup"
mkdir -p "$BACKUP_ROOT"

# Replace the destination inode instead of truncating it in place. An unstaged
# hard-link sibling must retain its original bytes when a staged path changes.
atomic_copy() {
    local src="$1" dest="$2" tmp
    tmp="$(mktemp "$(dirname "$dest")/.$(basename "$dest").fix-staged.XXXXXX")" || return 1
    if ! cp -pP "$src" "$tmp"; then
        rm -f "$tmp"
        return 1
    fi
    if ! mv -f "$tmp" "$dest"; then
        rm -f "$tmp"
        return 1
    fi
}

file_unchanged() {
    local src="$1" dest="$2" sm dm
    [ -L "$src" ] && return 1
    [ -L "$dest" ] && return 1
    [ -f "$dest" ] || return 1
    cmp -s "$src" "$dest" || return 1
    if stat -c '%a' "$src" >/dev/null 2>&1; then
        sm=$(stat -c '%a' "$src"); dm=$(stat -c '%a' "$dest")
    else
        sm=$(stat -f '%Lp' "$src"); dm=$(stat -f '%Lp' "$dest")
    fi
    [ "$sm" = "$dm" ]
}

BackupExists=()
idx=0
for file in "${StagedFiles[@]}"; do
    dest="$ROOT/$file"
    if [ -e "$dest" ] || [ -L "$dest" ]; then
        if ! cp -pP "$dest" "$BACKUP_ROOT/$idx"; then
            echo "error: could not back up staged destination: $file" >&2
            exit 1
        fi
        BackupExists[idx]=1
    else
        BackupExists[idx]=0
    fi
    idx=$((idx + 1))
done

CreatedDirs=()
CopiedFiles=()
copy_phase_active=1
copied_count=0
rollback_claimed=0

rollback_copyback() {
    local last="$1" j dest rc=0
    j=$last
    while [ "$j" -ge 0 ]; do
        dest="$ROOT/${StagedFiles[$j]}"
        if [ "${BackupExists[$j]-0}" = "1" ]; then
            if ! atomic_copy "$BACKUP_ROOT/$j" "$dest"; then
                echo "error: rollback restore failed for: ${StagedFiles[$j]}" >&2
                rc=1
            else
                if ! cmp -s "$BACKUP_ROOT/$j" "$dest"; then
                    echo "error: rollback verification failed for: ${StagedFiles[$j]}" >&2
                    rc=1
                fi
            fi
        else
            if [ -e "$dest" ] || [ -L "$dest" ]; then
                if ! rm -f -- "$dest"; then
                    echo "error: rollback could not remove created path: ${StagedFiles[$j]}" >&2
                    rc=1
                fi
            fi
        fi
        j=$((j - 1))
    done
    # CreatedDirs is shallow-to-deep; remove deepest first.
    j=${#CreatedDirs[@]}
    while [ "$j" -gt 0 ]; do
        j=$((j - 1))
        if ! rmdir -- "${CreatedDirs[$j]}" 2>/dev/null; then
            # best-effort: dir may not be empty if user created files mid-run; ignore
            :
        fi
    done
    return "$rc"
}

idx=0
for file in "${StagedFiles[@]}"; do
    src="$CHECK_ROOT/$file"
    if [ -f "$src" ] || [ -L "$src" ]; then
        dest="$ROOT/$file"
        destdir="$(dirname "$dest")"
        if [ ! -d "$destdir" ]; then
            NewDirsHere=()
            probe="$destdir"
            while [ "$probe" != "$ROOT" ] && [ "$probe" != "/" ] && [ -n "$probe" ] && [ ! -d "$probe" ]; do
                NewDirsHere+=("$probe")
                probe="$(dirname "$probe")"
            done
            if ! mkdir -p -- "$destdir"; then
                echo "error: could not prepare destination directory for $file" >&2
                rollback_claimed=1
                if rollback_copyback "$((copied_count - 1))"; then
                    echo "  Rolled back copied paths; index and worktree restored from backups." >&2
                else
                    echo "  Rollback encountered errors; worktree may be partially modified." >&2
                fi
                exit 1
            fi
            k=${#NewDirsHere[@]}
            while [ "$k" -gt 0 ]; do
                k=$((k - 1))
                CreatedDirs+=("${NewDirsHere[$k]}")
            done
        fi
        # S6 (ns-822): skip unchanged files to avoid unnecessary inode/mtime churn.
        if file_unchanged "$src" "$dest"; then
            CopiedFiles+=("$file")
            idx=$((idx + 1))
            continue
        fi
        if ! atomic_copy "$src" "$dest"; then
            echo "error: copy-back failed for staged path: $file" >&2
            rollback_claimed=1
            if rollback_copyback "$((copied_count - 1))"; then
                echo "  Rolled back copied paths; index and worktree restored from backups." >&2
            else
                echo "  Rollback encountered errors; worktree may be partially modified." >&2
            fi
            exit 1
        fi
        CopiedFiles+=("$file")
        copied_count=$((idx + 1))
    else
        # S4 (ns-822): missing temp-checkout source is fatal; do not restage a
        # path whose fixed content never existed.
        echo "error: missing materialized source for staged path: $file" >&2
        rollback_claimed=1
        if rollback_copyback "$((copied_count - 1))"; then
            echo "  Rolled back copied paths; index and worktree restored from backups." >&2
        else
            echo "  Rollback encountered errors; worktree may be partially modified." >&2
        fi
        exit 1
    fi
    idx=$((idx + 1))
done

# S4 (ns-822): restage only paths that were copied/verified.
if [ ${#CopiedFiles[@]} -gt 0 ]; then
    if ! git add -- "${CopiedFiles[@]}"; then
        echo "error: git add failed after copy-back" >&2
        rollback_claimed=1
        if rollback_copyback "$((copied_count - 1))"; then
            echo "  Rolled back copied paths; index and worktree restored from backups." >&2
        else
            echo "  Rollback encountered errors; worktree may be partially modified." >&2
        fi
        exit 1
    fi
fi
copy_phase_active=0

# ── Rerun the read-only gate; remaining diagnostics are manual repairs ───────
if ! bash "$GATE"; then
    echo "" >&2
    echo "error: staged quality gate still fails after auto-fix." >&2
    echo "  Fixes that could be applied are staged. Manual repair is required" >&2
    echo "  for the remaining diagnostics; repair by hand, then restage:" >&2
    echo "    git diff --cached" >&2
    echo "    cargo fmt / cargo clippy --fix, npm run format" >&2
    echo "    git add -- <repaired paths>" >&2
    echo "    bash scripts/check-staged-quality.sh" >&2
    exit 1
fi

echo "staged quality fixes applied; gate passes."
exit 0
