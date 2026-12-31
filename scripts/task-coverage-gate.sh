#!/bin/bash
# scripts/task-coverage-gate.sh
# Pre-push guard: scan changed .md files for work-item language without task IDs.
# Exits 1 if any untracked work items found; 0 otherwise.
# Skips (exit 0) if git is not available — gate never blocks a non-git project.
# Must run on stock macOS Bash 3.2: no associative arrays (see #320).

if [ "${BASH_VERSINFO[0]}" -lt 3 ] ||
   { [ "${BASH_VERSINFO[0]}" -eq 3 ] && [ "${BASH_VERSINFO[1]}" -lt 2 ]; }; then
    echo "task-coverage-gate: ERROR: Bash 3.2+ required" >&2
    exit 1
fi

command -v git >/dev/null 2>&1 || { echo "task-coverage-gate: no git — skipping"; exit 0; }

# Path lists come back unquoted, so a non-ASCII Markdown name still ends in .md
# and is scanned (task neurostrata-c40q).
# --literal-pathspecs: a file name such as `:notes.md` is a name, not
# pathspec magic.
# No colour: the scan reads raw `+` lines.
git() { command git -c core.quotePath=false -c color.ui=never -c color.diff=never --literal-pathspecs "$@"; }

ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" || exit 0
cd "$ROOT" || exit 0

# --rev SHA judges that commit instead of HEAD, and --ref REF names the local
# branch being pushed (its upstream stands in for @{u}): the pre-push hook
# passes each pushed ref, which need not be checked out (#1076). Any --rev,
# HEAD included, is a pushed commit: without --ref it has no @{u} fallback,
# as in `task gate --rev`.
TIP="HEAD"
REV_GIVEN=0
PUSHED_REF=""
while [ $# -gt 0 ]; do
    case "$1" in
        --rev) TIP="${2:-}"; REV_GIVEN=1; shift 2 || shift ;;
        --ref) PUSHED_REF="${2:-}"; shift 2 || shift ;;
        *) echo "task-coverage-gate: ERROR: unknown argument $1" >&2; exit 1 ;;
    esac
done
# An option-like value is never a commit name; refused before git sees it.
case "$TIP" in -*|"") echo "task-coverage-gate: ERROR: --rev $TIP does not name a commit" >&2; exit 1 ;; esac
if ! TIP_SHA=$(git rev-parse --verify --quiet "$TIP^{commit}" 2>/dev/null); then
    echo "task-coverage-gate: ERROR: --rev $TIP does not name a commit" >&2
    exit 1
fi
if [ "$REV_GIVEN" = 0 ]; then
    TIP_SHA="HEAD"
fi
UPSTREAM=""
case "$PUSHED_REF" in
    # git resolves <branch>@{u} by the short name only.
    refs/heads/?*) UPSTREAM="${PUSHED_REF#refs/heads/}@{u}" ;;
    "") [ "$TIP_SHA" = "HEAD" ] && UPSTREAM="@{u}" ;;
esac

# Determine diff range: the branch's own changes, from its merge-base with the
# default branch on origin (main, master or develop). Not @{u}..HEAD: after a
# merge of main that range holds main's own docs, and it misses the branch's
# earlier commits. Without a merge base, fall back to @{u}..HEAD, then the
# default branch's tree against HEAD (as before this range change; a shallow
# or unrelated history may have no merge base), then HEAD~1..HEAD, then (a
# first commit) the empty tree.
RANGE=""
for branch in main master develop; do
    if git rev-parse --verify --quiet "refs/remotes/origin/$branch" >/dev/null 2>&1; then
        base=$(git merge-base "refs/remotes/origin/$branch" "$TIP_SHA" 2>/dev/null) || base=""
        if [ -n "$base" ]; then
            RANGE="$base..$TIP_SHA"
            break
        fi
    fi
done
if [ -z "$RANGE" ]; then
    # A commit id, not the ref, resolved in one call: the ref can move or
    # vanish while the script runs.
    if [ -n "$UPSTREAM" ] && base=$(git rev-parse --verify --quiet "$UPSTREAM^{commit}" 2>/dev/null) && [ -n "$base" ]; then
        RANGE="$base..$TIP_SHA"
    fi
fi
if [ -z "$RANGE" ]; then
    for branch in main master develop; do
        if base=$(git rev-parse --verify --quiet "refs/remotes/origin/$branch^{commit}" 2>/dev/null) && [ -n "$base" ]; then
            RANGE="$base..$TIP_SHA"
            break
        fi
    done
fi
if [ -z "$RANGE" ]; then
    if git rev-parse --verify --quiet "$TIP_SHA~1" >/dev/null 2>&1; then
        RANGE="$TIP_SHA~1..$TIP_SHA"
    elif [ "$(git rev-parse --is-shallow-repository 2>/dev/null)" = "true" ]; then
        # A shallow boundary is not a first commit: the history needed to find
        # the branch's own changes is missing. Say so and scan an empty range;
        # the doc-manifest check below still runs (in the checkout run; with --rev,
        # `task gate --rev` checks the docs).
        echo "task-coverage-gate: history is shallow and has no baseline — Markdown and Lean checks skipped"
        RANGE="$TIP_SHA..$TIP_SHA"
    else
        # A first commit has no parent: judge it against the empty tree, and
        # say so, since every Markdown file then counts as added.
        echo "task-coverage-gate: first commit with no baseline — checking the whole tree"
        RANGE="$(git hash-object -t tree /dev/null)..$TIP_SHA"
    fi
fi

# Include renames so modified renames expose additions; R100 diffs have no added lines.
# NUL-delimited (-z) names are never quoted or split, and they stay whole in
# an indexed array, so an added, modified or renamed .md file outside
# docs/archive/ is scanned whatever its name.
CHANGED=()
while IFS= read -r -d '' file; do
    case "$file" in *.md) CHANGED[${#CHANGED[@]}]="$file" ;; esac
done < <(git diff -M -z --name-only --diff-filter=AMR "$RANGE")
# Parallel indexed arrays instead of `declare -A`: stock macOS Bash 3.2 has no
# associative arrays, and a rejected declaration used to skip the Markdown scan
# while still exiting 0 (#320).
RENAME_NEW=()
RENAME_OLD=()
while IFS= read -r -d '' _status && IFS= read -r -d '' old && IFS= read -r -d '' new; do
    RENAME_NEW[${#RENAME_NEW[@]}]="$new"
    RENAME_OLD[${#RENAME_OLD[@]}]="$old"
done < <(git diff -M -z --name-status --diff-filter=R "$RANGE")

COUNT=0
if [ "${#CHANGED[@]}" -gt 0 ]; then
for file in "${CHANGED[@]}"; do
    # Only inspect added lines (+...), never context (-) or unchanged text,
    # so the gate never blocks on legacy prose already in the repo.
    # Skip the archive directory — it contains historical records whose prose
    # is intentionally un-cited and should never trigger the gate.
    [[ "$file" =~ ^docs/archive/ ]] && { continue; }
    diff_paths=("$file")
    for i in "${!RENAME_NEW[@]}"; do
        if [ "${RENAME_NEW[$i]}" = "$file" ]; then
            # Destination-only pathspecs hide the old side and turn R100 into an add.
            diff_paths=("${RENAME_OLD[$i]}" "$file")
            break
        fi
    done
    while IFS= read -r line; do
        [ -n "$line" ] || continue
        if ! grep -qE '(ns|neurostrata)-[0-9a-zA-Z]{4,}' <<< "$line"; then
            echo "task-coverage-gate: untracked work item in $file: $line" >&2
            COUNT=$((COUNT + 1))
        fi
    done < <(git diff -M "$RANGE" -- "${diff_paths[@]}" | grep -E '^\+' | grep -vE '^\+\+\+' | grep -iE '(next move|todo:|todo :|fixme:|action item:|deferred:|open item|follow-up|remaining|next step|we should also|later we need to|still need to|must also fix|need to follow up)' || true)
done
else
    echo "task-coverage-gate: no markdown files changed — markdown check skipped"
fi

if [ "$COUNT" -gt 0 ]; then
    echo "task-coverage-gate: ERROR: $COUNT untracked work item(s) found in changed documentation." >&2
    echo "Each must reference a NeuroStrata task ID (ns-xxxx or neurostrata-xxxx)." >&2
    exit 1
fi

# Lean 4 Formal Verification Sync & Integrity Check: governed state-machine /
# gate / CRDT modules must keep proofs/NeuroStrata/*.lean and the parity test
# in step with src/formal_kernel.rs.
ALL_CHANGED=$(git diff --name-only "$RANGE" || true)
GOVERNED_ALT='src/task/machine\.rs|src/task/gate\.rs|src/task/mod\.rs|src/workflow/machine\.rs|src/synaptic_mesh/record\.rs|src/synaptic_mesh/frame\.rs|src/synaptic_mesh/import\.rs|src/synaptic_mesh/reactor\.rs|src/tools/procedure\.rs|src/retention/gate\.rs|src/kernel/mod\.rs'
GOVERNED_RE="^(${GOVERNED_ALT})$"
# The shell classifier is extracted from the same kernel and proven by the same
# Lean modules, so a change to either file opens this gate.
KERNEL_FILES='src/formal_kernel\.rs|src/formal_kernel_shell\.rs'
if echo "$ALL_CHANGED" | grep -qE "^(${KERNEL_FILES}|proofs/|${GOVERNED_ALT})"; then
    # 1. Standalone Aeneas/rustc check for the extracted kernel, when the extractor is present.
    if [ -f "$ROOT/proofs/scripts/extract-aeneas.sh" ]; then
        bash "$ROOT/proofs/scripts/extract-aeneas.sh" >/dev/null \
            || { echo "lean-formal-gate: ERROR: src/formal_kernel.rs failed standalone Aeneas/Kani/rustc check" >&2; exit 1; }
    fi
    # 2. Zero forbidden sorry/axiom anywhere in proofs/ (excluding .lake build cache) and no deleted proof modules.
    if [ -d "$ROOT/proofs" ] && grep -rnE --exclude-dir=.lake --include='*.lean' '\b(sorry|axiom)\b' "$ROOT/proofs/" >/dev/null 2>&1; then
        echo "lean-formal-gate: ERROR: forbidden sorry/axiom found in proofs/" >&2
        exit 1
    fi
    if git diff --diff-filter=D --name-only "$RANGE" | grep -qE '^(proofs/NeuroStrata/.*\.lean|tests/lean_parity_test\.rs|src/formal_kernel(_shell)?\.rs)$'; then
        echo "lean-formal-gate: ERROR: deleting formal kernel, Lean proof modules, or parity test suite is forbidden" >&2
        exit 1
    fi
    # 3. formal_kernel.rs changes must be accompanied by proofs/ and parity-test changes.
    if echo "$ALL_CHANGED" | grep -q '^src/formal_kernel\.rs$'; then
        if ! echo "$ALL_CHANGED" | grep -q '^proofs/' || ! echo "$ALL_CHANGED" | grep -q '^tests/lean_parity_test\.rs$'; then
            echo "lean-formal-gate: ERROR: src/formal_kernel.rs was modified without updating proofs/ and tests/lean_parity_test.rs" >&2
            exit 1
        fi
    fi
    # 4. Governed production modules changed without the kernel changing: advisory notice.
    if echo "$ALL_CHANGED" | grep -qE "$GOVERNED_RE" && ! echo "$ALL_CHANGED" | grep -q '^src/formal_kernel\.rs$'; then
        echo "lean-formal-gate: NOTICE: formally governed module(s) changed — verify whether new state-machine/gate/CRDT/invariant logic needs a Lean 4 proof in proofs/NeuroStrata/ and parity row in tests/lean_parity_test.rs."
    fi
fi

# Documentation Manifest & Surface-Diff Gate. With --rev the hook has already
# run `task gate --strict --rev`, which checks the docs against the pushed
# commit; this checkout-wide check would judge the wrong tree, so it is
# skipped there.
if [ -f "$ROOT/docs/manifest.json" ] && [ "$REV_GIVEN" = 0 ]; then
    if [ -x "$ROOT/target/release/neurostrata-mcp" ] && "$ROOT/target/release/neurostrata-mcp" doc-gate --help >/dev/null 2>&1; then
        "$ROOT/target/release/neurostrata-mcp" doc-gate --root "$ROOT" || exit 1
    elif [ -x "$ROOT/target/debug/neurostrata-mcp" ] && "$ROOT/target/debug/neurostrata-mcp" doc-gate --help >/dev/null 2>&1; then
        "$ROOT/target/debug/neurostrata-mcp" doc-gate --root "$ROOT" || exit 1
    elif command -v neurostrata-mcp >/dev/null 2>&1 && neurostrata-mcp doc-gate --help >/dev/null 2>&1; then
        neurostrata-mcp doc-gate --root "$ROOT" || exit 1
    else
        cargo test --quiet --bin neurostrata-mcp doc_gate::tests::doc_gate_passes_on_live_repository -- --exact || exit 1
    fi
fi

echo "task-coverage-gate: no untracked work items found"
exit 0
