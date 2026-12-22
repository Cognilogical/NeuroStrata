#!/usr/bin/env bash
# Staged quality runner: checks staged files for formatting and lint compliance.
# Called by the pre-commit hook. Exits 0 only when all relevant checks pass.
# Validates committed content in a temporary full-index checkout, so partially
# staged files are checked exactly as committed. Never writes project files or
# the Git index.
set -euo pipefail

PRODUCTION_ONLY=0
for arg in "$@"; do
    case "$arg" in
        --production-only) PRODUCTION_ONLY=1 ;;
        *) echo "error: unknown argument: $arg" >&2; exit 1 ;;
    esac
done

if ! ROOT="$(git rev-parse --show-toplevel 2>/dev/null)"; then
    echo "error: not inside a git repository" >&2
    exit 1
fi
cd "$ROOT"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLIPPY_FILTER="$SCRIPT_DIR/clippy-staged-diagnostics.mjs"

# S5 (ns-822): shared classification helper (parity with fixer).
# shellcheck source=scripts/staged-quality-common.sh
. "$SCRIPT_DIR/staged-quality-common.sh"

warn_staged_quality() {
    echo "warning: $*" >&2
}

# Prefer disk-backed /var/tmp over RAM-backed /tmp for transient workspaces
# when TMPDIR is unset; an explicit TMPDIR always wins.
staged_tmp_base() {
    if [ -n "${TMPDIR:-}" ]; then
        printf '%s' "$TMPDIR"
    elif [ -d /var/tmp ] && [ -w /var/tmp ]; then
        printf '/var/tmp'
    else
        printf '/tmp'
    fi
}

_mktemp_staged() {
    local template="$1" mode="${2:-file}"
    local out
    local -a flag=()
    if [ "$mode" = "dir" ]; then
        flag=(-d)
    fi
    if out=$(mktemp ${flag[@]+"${flag[@]}"} "$STAGED_TMP_BASE/$template" 2>/dev/null); then
        printf '%s\n' "$out"
        return 0
    fi
    if [ "$STAGED_TMP_BASE" != "/tmp" ] && [ -d /tmp ] && [ -w /tmp ]; then
        if out=$(mktemp ${flag[@]+"${flag[@]}"} "/tmp/$template" 2>/dev/null); then
            warn_staged_quality "mktemp failed under '$STAGED_TMP_BASE'; fell back to /tmp"
            printf '%s\n' "$out"
            return 0
        fi
    fi
    return 1
}

cleanup_stale_staged_workspaces() {
    local base now dir pid mtime age
    now=$(date +%s 2>/dev/null || echo 0)
    [ "$now" -gt 0 ] 2>/dev/null || return 0
    for base in "$@"; do
        [ -d "$base" ] || continue
        for dir in "$base"/staged-quality.*; do
            [ -e "$dir" ] || continue
            [ -d "$dir" ] || continue
            # ownership guard: only remove workspaces this script created (ns-842)
            if [ ! -f "$dir/owner" ] || [ "$(cat "$dir/owner" 2>/dev/null || echo '')" != "neurostrata-staged-quality" ]; then
                continue
            fi
            # liveness guard: skip if owner pid is alive (ns-842 P3-5)
            if [ -f "$dir/pid" ]; then
                pid=$(cat "$dir/pid" 2>/dev/null || echo '')
                case "$pid" in
                    ''|*[!0-9]*) pid='' ;;
                esac
                if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
                    continue
                fi
            fi
            # age guard: only remove old workspaces
            mtime=$(stat -c %Y "$dir" 2>/dev/null || stat -f %m "$dir" 2>/dev/null || echo 0)
            case "$mtime" in
                ''|*[!0-9]*) continue ;;
            esac
            age=$(( now - mtime ))
            if [ "$age" -lt 3600 ]; then
                continue
            fi
            rm -rf "$dir" 2>/dev/null || true
        done
    done
}

sha256_hex() {
    local input="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        printf '%s' "$input" | sha256sum | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        printf '%s' "$input" | shasum -a 256 | awk '{print $1}'
    else
        return 1
    fi
}

normalize_path_lexical() {
    local path="$1"
    case "$path" in
        /*) ;;
        *) return 1 ;;
    esac

    local remainder="${path#/}"
    local -a out=()
    local -a parts=()
    local part
    IFS='/' read -r -a parts <<< "$remainder"
    for part in "${parts[@]+"${parts[@]}"}"; do
        case "$part" in
            ''|.) ;;
            ..)
                if [ ${#out[@]} -gt 0 ]; then
                    unset 'out[${#out[@]}-1]'
                fi
                ;;
            *) out+=("$part") ;;
        esac
    done

    local normalized="/"
    if [ ${#out[@]} -gt 0 ]; then
        local joined=""
        for part in "${out[@]}"; do
            joined+="/$part"
        done
        normalized="$joined"
    fi
    printf '%s\n' "$normalized"
}

canonicalize_path_lexical() {
    local path="$1"
    if [ -d "$path" ]; then
        (cd "$path" && pwd -P)
        return 0
    fi
    local cur="$path"
    local suffix=""
    while :; do
        if [ -d "$cur" ]; then
            local canon
            canon=$(cd "$cur" && pwd -P)
            local resolved
            if [ -n "$suffix" ]; then
                resolved="${canon%/}/$suffix"
            else
                resolved="$canon"
            fi
            normalize_path_lexical "$resolved"
            return 0
        fi
        if [ "$cur" = "/" ] || [ "$cur" = "." ]; then
            break
        fi
        local base parent
        base=$(basename "$cur")
        parent=$(dirname "$cur")
        if [ "$parent" = "$cur" ]; then
            break
        fi
        if [ -n "$suffix" ]; then
            suffix="$base/$suffix"
        else
            suffix="$base"
        fi
        cur="$parent"
    done
    return 1
}

# Physically resolve a path by iterating canonicalize_path_lexical until
# stable. This exposes symlinks that appear after lexical '..' collapse in a
# nonexistent suffix (e.g. /outside/x/../link where x is absent and link is a
# symlink) so containment checks see the real destination.
physicalize_path() {
    local path="$1"
    local cur="$path"
    local i=0
    while [ "$i" -lt 20 ]; do
        i=$((i + 1))
        local phys
        if ! phys=$(canonicalize_path_lexical "$cur"); then
            return 1
        fi
        if [ -d "$phys" ]; then
            (cd "$phys" && pwd -P)
            return 0
        fi
        if [ "$phys" = "$cur" ]; then
            printf '%s\n' "$phys"
            return 0
        fi
        cur="$phys"
    done
    printf '%s\n' "$cur"
}

resolve_staged_quality_cache() {
    STAGED_CACHE_MODE="ephemeral"
    STAGED_CACHE_DIR=""
    STAGED_CACHE_KEY=""

    if [ "${NEUROSTRATA_STAGED_QUALITY_NO_CACHE:-}" = "1" ]; then
        return 0
    fi
    if ! command -v flock >/dev/null 2>&1; then
        warn_staged_quality "flock unavailable; staged-quality persistent cache disabled for this run, using ephemeral workspace"
        return 0
    fi

    local raw="${NEUROSTRATA_STAGED_QUALITY_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/neurostrata/staged-quality}"
    case "$raw" in
        /*) ;;
        *) raw="$ROOT/$raw" ;;
    esac

    local repo_real cache_real
    repo_real=$(cd "$ROOT" && pwd -P)
    if ! cache_real=$(physicalize_path "$raw"); then
        warn_staged_quality "cannot resolve staged-quality cache root '$raw'; falling back to ephemeral staged-quality workspace"
        return 0
    fi
    case "$cache_real" in
        "$repo_real"|"$repo_real"/*)
            warn_staged_quality "staged-quality cache root '$cache_real' is inside repository '$repo_real'; falling back to ephemeral staged-quality workspace"
            return 0
            ;;
    esac

    local mkdir_err
    if ! mkdir_err=$(mkdir -p "$cache_real" 2>&1); then
        warn_staged_quality "cannot create staged-quality cache root '$cache_real': ${mkdir_err:-unknown error}; falling back to ephemeral staged-quality workspace"
        return 0
    fi
    # Post-mkdir symlink-swap revalidation (P3-8 / V1): re-resolve and ensure
    # the created directory is the same path we checked and still outside repo.
    local cache_real_after
    if ! cache_real_after=$(cd "$cache_real" && pwd -P); then
        warn_staged_quality "cannot re-resolve staged-quality cache root '$cache_real' after mkdir; falling back to ephemeral staged-quality workspace"
        return 0
    fi
    case "$cache_real_after" in
        "$repo_real"|"$repo_real"/*)
            warn_staged_quality "staged-quality cache root '$cache_real' resolved inside repository after mkdir ('$cache_real_after'); falling back to ephemeral staged-quality workspace"
            return 0
            ;;
    esac
    if [ "$cache_real_after" != "$cache_real" ]; then
        # The path we created is not the lexical path we vetted (symlink swap).
        warn_staged_quality "staged-quality cache root '$cache_real' changed after mkdir (now '$cache_real_after'); falling back to ephemeral staged-quality workspace"
        return 0
    fi
    if [ ! -w "$cache_real" ]; then
        local ls_err
        ls_err=$(ls -ld "$cache_real" 2>&1 || true)
        warn_staged_quality "staged-quality cache root '$cache_real' is not writable (ls -ld: ${ls_err:-unavailable}); falling back to ephemeral staged-quality workspace"
        return 0
    fi

    local git_dir
    if ! git_dir=$(git rev-parse --absolute-git-dir 2>/dev/null); then
        if ! git_dir=$(git rev-parse --git-dir 2>/dev/null); then
            warn_staged_quality "cannot resolve git dir for staged-quality cache key; falling back to ephemeral staged-quality workspace"
            return 0
        fi
    fi
    case "$git_dir" in
        /*) ;;
        *) git_dir="$ROOT/$git_dir" ;;
    esac
    if [ -d "$git_dir" ]; then
        git_dir=$(cd "$git_dir" && pwd -P)
    else
        if ! git_dir=$(canonicalize_path_lexical "$git_dir"); then
            warn_staged_quality "cannot canonicalize git dir for staged-quality cache key; falling back to ephemeral staged-quality workspace"
            return 0
        fi
    fi

    local cache_key
    if ! cache_key=$(sha256_hex "$git_dir"); then
        warn_staged_quality "no SHA-256 tool available (need sha256sum or shasum); falling back to ephemeral staged-quality workspace"
        return 0
    fi

    STAGED_CACHE_MODE="cached"
    STAGED_CACHE_DIR="$cache_real"
    STAGED_CACHE_KEY="$cache_key"
}

# ── Staged paths (NUL-delimited; exclude .NeuroStrata/, deleted, unstaged-only) ─
STAGED_TMP_BASE="$(staged_tmp_base)"
cleanup_stale_staged_workspaces "$STAGED_TMP_BASE" /tmp /var/tmp
if ! STAGED_LIST="$(_mktemp_staged staged-quality-list.XXXXXX file)"; then
    echo "error: could not create staged-quality temp file" >&2
    exit 1
fi
# shellcheck disable=SC2154  # rc is assigned by the trap trigger ($?)
trap 'rc=$?; rm -f "$STAGED_LIST" "$STAGED_LIST.err"; exit "$rc"' EXIT
if ! git diff --cached --name-only --diff-filter=ACMRT -z >"$STAGED_LIST" 2>"$STAGED_LIST.err"; then
    echo "error: could not enumerate staged files" >&2
    cat "$STAGED_LIST.err" >&2 || true
    rm -f "$STAGED_LIST"
    exit 1
fi

StagedFiles=()
while IFS= read -r -d '' file; do
    case "$file" in
        .NeuroStrata/*|"") continue ;;
    esac
    StagedFiles+=("$file")
done < "$STAGED_LIST"

CHECK_ROOT="$ROOT"
STAGED_TMPDIR=""
STAGED_CACHE_MODE="ephemeral"
STAGED_CACHE_DIR=""
STAGED_CACHE_KEY=""
STAGED_CACHE_LOCK_FD=""
CLIPPY_TARGET_DIR=""
if [ ${#StagedFiles[@]} -gt 0 ]; then
    if ! STAGED_TMPDIR="$(_mktemp_staged staged-quality.XXXXXX dir)"; then
        echo "error: could not create staged-quality workspace" >&2
        exit 1
    fi
    printf '%s\n' "$$" > "$STAGED_TMPDIR/pid" 2>/dev/null || true
    printf '%s\n' "neurostrata-staged-quality" > "$STAGED_TMPDIR/owner" 2>/dev/null || true
    # shellcheck disable=SC2154  # rc is assigned inside the trap itself
    trap 'rc=$?; trap - EXIT; rm -f "$STAGED_LIST" "$STAGED_LIST.err"; rm -rf "$STAGED_TMPDIR"; exit "$rc"' EXIT

    resolve_staged_quality_cache
    if [ "$STAGED_CACHE_MODE" = "cached" ]; then
        STAGED_CACHE_WORKDIR="$STAGED_CACHE_DIR/$STAGED_CACHE_KEY"
        if ! mkdir -p "$STAGED_CACHE_WORKDIR" 2>/dev/null; then
            warn_staged_quality "cannot create staged-quality cache dir '$STAGED_CACHE_WORKDIR'; falling back to ephemeral staged-quality workspace"
            STAGED_CACHE_MODE="ephemeral"
        else
            if exec 9>"$STAGED_CACHE_WORKDIR/lock"; then
                if ! flock -x 9; then
                    warn_staged_quality "cannot lock staged-quality cache '$STAGED_CACHE_WORKDIR/lock'; falling back to ephemeral staged-quality workspace"
                    exec 9>&- 2>/dev/null || true
                    STAGED_CACHE_LOCK_FD=""
                    STAGED_CACHE_MODE="ephemeral"
                else
                    STAGED_CACHE_LOCK_FD="9"
                fi
            else
                warn_staged_quality "cannot open staged-quality cache lock '$STAGED_CACHE_WORKDIR/lock'; falling back to ephemeral staged-quality workspace"
                STAGED_CACHE_LOCK_FD=""
                STAGED_CACHE_MODE="ephemeral"
            fi
        fi
    fi

    if [ "$STAGED_CACHE_MODE" = "cached" ]; then
        CHECK_ROOT="$STAGED_CACHE_WORKDIR/tree"
        CLIPPY_TARGET_DIR="$STAGED_CACHE_WORKDIR/target"
        rm -rf "$CHECK_ROOT"
        if ! mkdir -p "$CHECK_ROOT" "$CLIPPY_TARGET_DIR"; then
            warn_staged_quality "cannot prepare staged-quality cache workspace '$STAGED_CACHE_WORKDIR'; falling back to ephemeral staged-quality workspace"
            if [ -n "${STAGED_CACHE_LOCK_FD:-}" ]; then
                exec 9>&- 2>/dev/null || true
                STAGED_CACHE_LOCK_FD=""
            fi
            CHECK_ROOT="$STAGED_TMPDIR/tree"
            CLIPPY_TARGET_DIR="$STAGED_TMPDIR/clippy-target"
            mkdir -p "$CHECK_ROOT" "$CLIPPY_TARGET_DIR"
            STAGED_CACHE_MODE="ephemeral"
        fi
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

# ── Classify files by type ──────────────────────────────────────────────────
RustFiles=()
ShellFiles=()
BashFiles=()
JsTsFiles=()
OtherFiles=()
ClippyStaged=()

for file in ${StagedFiles[@]+"${StagedFiles[@]}"}; do
    case "$file" in
        *.rs) RustFiles+=("$file"); ClippyStaged+=("$file") ;;
        *.sh) ShellFiles+=("$file"); BashFiles+=("$file") ;;
        *.js|*.jsx|*.ts|*.tsx|*.mjs|*.cjs) JsTsFiles+=("$file") ;;
        *.json|*.css|*.scss|*.html|*.md|*.yml|*.yaml) OtherFiles+=("$file") ;;
        */Cargo.toml|Cargo.toml) ClippyStaged+=("$file") ;;
        # Data/artifact formats with no dedicated linter here: never probe a
        # (possibly multi-megabyte, single-line) file for a shebang. This arm
        # sits below every explicit linter extension so their routing is intact.
        *)
            if sq_is_data_artifact_path "$file"; then
                :
            elif [ -f "$CHECK_ROOT/$file" ] && [ ! -L "$CHECK_ROOT/$file" ]; then
                # Bound the header read: the shebang lives in the first line,
                # and unbounded reads of huge single-line files are slow.
                # 1024 bytes covers long shebangs (P3-3/ns-842) while remaining bounded.
                first_line=""
                IFS= read -r -n 1024 first_line < "$CHECK_ROOT/$file" || true
                first_line="${first_line%%$'\n'*}"
                shebang_kind="$(classify_shebang "$first_line")"
                case "$shebang_kind" in
                    bash) ShellFiles+=("$file"); BashFiles+=("$file") ;;
                    sh) ShellFiles+=("$file") ;;
                esac
            fi
            ;;
    esac
done

# ── Tool resolution: local paths only ───────────────────────────────────────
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

# Only the all-targets pass requires every staged `.rs` file to appear in a
# Cargo dep-info set. Production targets omit test-only modules such as
# `#[cfg(test)]` helpers, so the production pass still filters diagnostics to
# staged files without rejecting staged files absent from production dep-info.
run_clippy_pass() {
    local label="$1"; shift
    local require_dep_info=0
    # Options must precede cargo args.
    while [ "${1:-}" = "--require-dep-info" ]; do
        require_dep_info=1
        shift
    done
    if [ "${#ClippyStaged[@]}" -eq 0 ]; then
        echo "error: run_clippy_pass requires at least one staged Rust or Cargo manifest file" >&2
        exit 1
    fi
    local -a cargo_args=("$@")
    local clippy_stderr="$STAGED_TMPDIR/${label}-stderr.log"
    local filter_stderr="$STAGED_TMPDIR/${label}-filter-stderr.log"
    local clippy_target_dir="$CLIPPY_TARGET_DIR"
    local -a filter_args=(--root "$CHECK_ROOT")
    mkdir -p "$clippy_target_dir"
    if [ "$require_dep_info" -eq 1 ]; then
        filter_args+=(--dep-info-root "$clippy_target_dir")
    fi
    filter_args+=(--staged "${ClippyStaged[@]}")
    local NODE
    NODE=$(resolve_tool node node_modules/.bin/node || true)
    if [ -z "$NODE" ]; then
        missing_tool node "install Node.js (https://nodejs.org)"
    fi
    set +e
    (cd "$CHECK_ROOT" && CARGO_TARGET_DIR="$clippy_target_dir" "$CARGO" clippy ${cargo_args[@]+"${cargo_args[@]}"}) 2>"$clippy_stderr" \
        | "$NODE" "$CLIPPY_FILTER" ${filter_args[@]+"${filter_args[@]}"} 2>"$filter_stderr"
    local statuses=("${PIPESTATUS[@]}")
    set -e
    local cargo_status=${statuses[0]:-0}
    local node_status=${statuses[1]:-0}
    if [ "$cargo_status" -ne 0 ]; then
        echo "error: cargo clippy failed (exit $cargo_status) [${cargo_args[*]}]" >&2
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

if [ "$PRODUCTION_ONLY" -eq 1 ]; then
    if [ ${#ClippyStaged[@]} -gt 0 ]; then
        CARGO=$(resolve_tool cargo node_modules/.bin/cargo || true)
        if [ -z "$CARGO" ]; then
            missing_tool cargo "install the Rust toolchain via https://rustup.rs"
        fi
        run_clippy_pass production --workspace --lib --bins --locked --message-format=json
    fi
    exit 0
fi

# ── Check 1: Rust formatting (edition per crate, S5/S6 ns-822) ───────────────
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
        (cd "$CHECK_ROOT" && "$RUSTFMT" --edition "$rust_edition" --config skip_children=true --check "$safe_rust_file") || {
            echo "error: rustfmt check failed: $rust_file" >&2
            exit 1
        }
    done
fi

# ── Check 2: Rust/Cargo Clippy ──────────────────────────────────────────────
if [ ${#ClippyStaged[@]} -gt 0 ]; then
    CARGO=$(resolve_tool cargo node_modules/.bin/cargo || true)
    if [ -z "$CARGO" ]; then
        missing_tool cargo "install the Rust toolchain via https://rustup.rs"
    fi
    run_clippy_pass all-targets --require-dep-info --workspace --all-targets --locked --message-format=json
    run_clippy_pass production --workspace --lib --bins --locked --message-format=json
fi

# ── Check 3: JavaScript/TypeScript formatting (Prettier) ─────────────────────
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
    (cd "$CHECK_ROOT" && "$ROOT/node_modules/.bin/prettier" --check -- "${SAFE_PRETTIER_FILES[@]}") || {
        echo "error: prettier check failed" >&2
        exit 1
    }
fi

# ── Check 4: Shell scripts ──────────────────────────────────────────────────
if [ ${#ShellFiles[@]} -gt 0 ]; then
    for file in ${BashFiles[@]+"${BashFiles[@]}"}; do
        bash -n "$CHECK_ROOT/$file" || {
            echo "error: bash syntax check failed for $file" >&2
            exit 1
        }
    done
    SHELLCHECK=$(resolve_tool shellcheck "$ROOT/node_modules/.bin/shellcheck" || true)
    if [ -z "$SHELLCHECK" ]; then
        missing_tool shellcheck "shellcheck --help for installation instructions"
    fi
    SAFE_SHELL_FILES=()
    for sf in "${ShellFiles[@]}"; do SAFE_SHELL_FILES+=("./${sf#./}"); done
    (cd "$CHECK_ROOT" && "$SHELLCHECK" -- "${SAFE_SHELL_FILES[@]}") || {
        echo "error: shellcheck failed" >&2
        exit 1
    }
fi

exit 0
