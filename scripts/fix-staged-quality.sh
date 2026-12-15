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
tmpdir=""
# shellcheck disable=SC2154  # rc is assigned inside the trap itself
trap 'rc=$?; trap - EXIT; rm -f "$STAGED_LIST" "$STAGED_ERR"; if [ -n "$tmpdir" ]; then rm -rf "$tmpdir"; fi; exit "$rc"' EXIT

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
for file in "${StagedFiles[@]}"; do
    if [ -f "$CHECK_ROOT/$file" ]; then
        mkdir -p "$(dirname "$ROOT/$file")"
        cp -p "$CHECK_ROOT/$file" "$ROOT/$file"
    fi
done
git add -- "${StagedFiles[@]}"

# ── Rerun the read-only gate; remaining diagnostics are manual repairs ───────
if ! bash "$GATE"; then
    echo "" >&2
    echo "error: staged quality gate still fails after auto-fix." >&2
    echo "  Fixes that could be applied are staged. Repair the remaining" >&2
    echo "  diagnostics by hand, then restage and verify:" >&2
    echo "    git diff --cached" >&2
    echo "    cargo fmt / cargo clippy --fix, npm run format, npm --prefix web-ui run lint -- --fix" >&2
    echo "    git add -- <repaired paths>" >&2
    echo "    bash scripts/check-staged-quality.sh" >&2
    exit 1
fi

echo "staged quality fixes applied; gate passes."
exit 0
