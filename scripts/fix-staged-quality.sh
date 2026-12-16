#!/usr/bin/env bash
# Staged auto-fixer: repairs safe formatting/lint issues in staged content.
# Opt-in companion to the read-only scripts/check-staged-quality.sh gate.
# Materializes the full index in a temporary non-VCS checkout, runs local
# fixers there, copies back and restages ONLY paths the user staged, then
# reruns the read-only gate. Never rewrites unstaged source.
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

classify_shebang() {
    local line="${1%$'\r'}"
    if [[ "$line" =~ ^#!/(bin|usr/bin)/bash([[:space:]]|$) ]]; then
        printf 'bash'
        return 0
    fi
    if [[ "$line" =~ ^#!/usr/bin/env[[:space:]]+(-S[[:space:]]+)?bash([[:space:]]|$) ]]; then
        printf 'bash'
        return 0
    fi
    if [[ "$line" =~ ^#!/(bin|usr/bin)/sh([[:space:]]|$) ]]; then
        printf 'sh'
        return 0
    fi
    if [[ "$line" =~ ^#!/usr/bin/env[[:space:]]+(-S[[:space:]]+)?sh([[:space:]]|$) ]]; then
        printf 'sh'
        return 0
    fi
    printf ''
}

# ── Staged paths (NUL-delimited; exclude .NeuroStrata/, deleted, empty) ──────
STAGED_LIST="$(mktemp "${TMPDIR:-/tmp}/fix-staged-list.XXXXXX")"
STAGED_ERR="$STAGED_LIST.err"
INDEX_LIST="$(mktemp "${TMPDIR:-/tmp}/fix-staged-index.XXXXXX")"
tmpdir=""
# shellcheck disable=SC2154  # rc is assigned inside the trap itself
trap 'rc=$?; trap - EXIT; rm -f "$STAGED_LIST" "$STAGED_ERR" "$INDEX_LIST"; if [ -n "$tmpdir" ]; then rm -rf "$tmpdir"; fi; exit "$rc"' EXIT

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

# ── Materialize the full index in an isolated, non-VCS tree ──────────────────
tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/fix-staged.XXXXXX")
CHECK_ROOT="$tmpdir/tree"
mkdir -p "$CHECK_ROOT"
if ! git checkout-index --all --prefix="$CHECK_ROOT/"; then
    echo "error: could not materialize staged content" >&2
    exit 1
fi

# ── Classify staged paths exactly as the read-only gate does ─────────────────
RustFiles=()
ShellFiles=()
BashFiles=()
JsTsFiles=()
JsTsStaged=()
OtherFiles=()
ClippyStaged=()

for file in "${StagedFiles[@]}"; do
    case "$file" in
        *.rs) RustFiles+=("$file"); ClippyStaged+=("$file") ;;
        *.sh) ShellFiles+=("$file"); BashFiles+=("$file") ;;
        *.js|*.jsx|*.ts|*.tsx|*.mjs|*.cjs) JsTsFiles+=("$file") ;;
        *.json|*.css|*.scss|*.html|*.md|*.yml|*.yaml) OtherFiles+=("$file") ;;
        */Cargo.toml|Cargo.toml) ClippyStaged+=("$file") ;;
        *)
            if [ -f "$CHECK_ROOT/$file" ] && [ ! -L "$CHECK_ROOT/$file" ]; then
                IFS= read -r first_line < "$CHECK_ROOT/$file" || true
                shebang_kind="$(classify_shebang "$first_line")"
                case "$shebang_kind" in
                    bash) ShellFiles+=("$file"); BashFiles+=("$file") ;;
                    sh) ShellFiles+=("$file") ;;
                esac
            fi
            ;;
    esac
done

for file in "${StagedFiles[@]}"; do
    case "$file" in
        web-ui/*.ts|web-ui/*.tsx) JsTsStaged+=("$file") ;;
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

# ── Fix 1: Rust formatting (no --check; edition from staged snapshot) ───────
EDITION=""
if [ -f "$CHECK_ROOT/Cargo.toml" ]; then
    EDITION="$(sed -n 's/^edition[[:space:]]*=[[:space:]]*"\([0-9][0-9]*\)".*/\1/p' "$CHECK_ROOT/Cargo.toml" 2>/dev/null | head -n 1 || true)"
fi
if [ -z "$EDITION" ]; then
    EDITION="2021"
fi

if [ ${#RustFiles[@]} -gt 0 ]; then
    RUSTFMT=$(resolve_tool rustfmt node_modules/.bin/rustfmt || true)
    if [ -z "$RUSTFMT" ]; then
        missing_tool rustfmt "rustup component add rustfmt"
    fi
    (cd "$CHECK_ROOT" && "$RUSTFMT" --edition "$EDITION" --config skip_children=true "${RustFiles[@]}") || {
        echo "error: rustfmt fix failed" >&2
        exit 1
    }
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
    (cd "$CHECK_ROOT" && "$ROOT/node_modules/.bin/prettier" --write "${PRETTIER_FILES[@]}") || {
        echo "error: prettier --write failed" >&2
        exit 1
    }
fi

# ── Fix 4: ESLint for Web UI TypeScript (web-ui-relative args) ───────────────
WEB_UI_FILES=()
for file in ${JsTsStaged[@]+"${JsTsStaged[@]}"}; do
    WEB_UI_FILES+=("${file#web-ui/}")
done

if [ ${#WEB_UI_FILES[@]} -gt 0 ]; then
    if [ ! -x "$ROOT/web-ui/node_modules/.bin/eslint" ]; then
        missing_tool eslint "npm --prefix web-ui ci"
    fi
    if [ -d "$ROOT/web-ui/node_modules" ] && [ ! -e "$CHECK_ROOT/web-ui/node_modules" ]; then
        ln -s "$ROOT/web-ui/node_modules" "$CHECK_ROOT/web-ui/node_modules"
    fi
    (cd "$CHECK_ROOT/web-ui" && "$ROOT/web-ui/node_modules/.bin/eslint" --fix "${WEB_UI_FILES[@]}") || {
        echo "error: eslint --fix failed" >&2
        exit 1
    }
fi

# ── Copy back and restage ONLY the paths the user staged ─────────────────────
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

rollback_copyback() {
    local last="$1" j dest probe k
    j=$last
    while [ "$j" -ge 0 ]; do
        dest="$ROOT/${StagedFiles[$j]}"
        if [ "${BackupExists[$j]}" = "1" ]; then
            atomic_copy "$BACKUP_ROOT/$j" "$dest" || true
        else
            rm -f "$dest" 2>/dev/null || true
        fi
        j=$((j - 1))
    done
    # CreatedDirs is shallow-to-deep; remove deepest first.
    j=${#CreatedDirs[@]}
    while [ "$j" -gt 0 ]; do
        j=$((j - 1))
        rmdir "${CreatedDirs[$j]}" 2>/dev/null || true
    done
}

CreatedDirs=()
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
            if ! mkdir -p "$destdir"; then
                echo "error: could not prepare destination directory for $file" >&2
                rollback_copyback "$idx"
                exit 1
            fi
            k=${#NewDirsHere[@]}
            while [ "$k" -gt 0 ]; do
                k=$((k - 1))
                CreatedDirs+=("${NewDirsHere[$k]}")
            done
        fi
        if ! atomic_copy "$src" "$dest"; then
            echo "error: copy-back failed for staged path: $file" >&2
            echo "  Rolled back copied paths; index and worktree are unchanged." >&2
            rollback_copyback "$idx"
            exit 1
        fi
    fi
    idx=$((idx + 1))
done
git add -- "${StagedFiles[@]}"

# ── Rerun the read-only gate; remaining diagnostics are manual repairs ───────
if ! bash "$GATE"; then
    echo "" >&2
    echo "error: staged quality gate still fails after auto-fix." >&2
    echo "  Fixes that could be applied are staged. Manual repair is required" >&2
    echo "  for the remaining diagnostics; repair by hand, then restage:" >&2
    echo "    git diff --cached" >&2
    echo "    cargo fmt / cargo clippy --fix, npm run format, npm --prefix web-ui run lint -- --fix" >&2
    echo "    git add -- <repaired paths>" >&2
    echo "    bash scripts/check-staged-quality.sh" >&2
    exit 1
fi

echo "staged quality fixes applied; gate passes."
exit 0
