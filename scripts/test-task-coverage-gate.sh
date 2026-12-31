#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GATE="$ROOT/scripts/task-coverage-gate.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/task-coverage-gate-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

new_repo() {
    local repo="$1"
    mkdir -p "$repo"
    git -C "$repo" init -q
    git -C "$repo" config user.email test@example.com
    git -C "$repo" config user.name test
    for i in $(seq 1 100); do
        printf 'legacy line %s\n' "$i"
    done > "$repo/old.md"
    git -C "$repo" add old.md
    git -C "$repo" commit -q -m baseline
    git -C "$repo" update-ref refs/remotes/origin/main HEAD
}

modified_rename="$TMP/modified-rename"
new_repo "$modified_rename"
git -C "$modified_rename" mv old.md new.md
printf 'TODO: added during rename without a task id\n' >> "$modified_rename/new.md"
git -C "$modified_rename" add new.md
git -C "$modified_rename" commit -q -m 'modified rename'
set +e
modified_output=$(cd "$modified_rename" && bash "$GATE" 2>&1)
modified_status=$?
set -e
if [ "$modified_status" -eq 0 ] || ! grep -q 'new.md.*TODO: added during rename' <<< "$modified_output"; then
    printf 'FAIL: modified rename must expose its added work item\n%s\n' "$modified_output" >&2
    exit 1
fi

pure_rename="$TMP/pure-rename"
new_repo "$pure_rename"
printf 'TODO: pre-existing legacy prose\n' >> "$pure_rename/old.md"
git -C "$pure_rename" add old.md
git -C "$pure_rename" commit -q -m 'legacy prose'
git -C "$pure_rename" update-ref refs/remotes/origin/main HEAD
git -C "$pure_rename" mv old.md new.md
git -C "$pure_rename" commit -q -m 'pure rename'
if ! (cd "$pure_rename" && bash "$GATE"); then
    echo 'FAIL: pure rename must not re-trigger on unchanged legacy prose' >&2
    exit 1
fi

# Bash 3.2 compatibility leg (#320). Stock macOS /bin/bash rejects `declare -A`
# and, without errexit, used to continue with an empty rename map and exit 0 —
# silently skipping the Markdown scan. Shadow `declare` in a child bash so an
# -A declaration aborts the gate; a regression then fails this test loudly.
bash32_gate() {
    (
        cd "$1"
        bash -c '
            declare() {
                case " $* " in
                    *" -A "*) echo "declare: -A: invalid option" >&2; exit 3 ;;
                esac
                builtin declare "$@"
            }
            gate=$1
            shift
            source "$gate"
        ' _ "$GATE"
    )
}

compat_repo="$TMP/bash32-compat"
new_repo "$compat_repo"
printf 'TODO: untracked under bash 3.2\n' >> "$compat_repo/old.md"
git -C "$compat_repo" add old.md
git -C "$compat_repo" commit -q -m 'bash 3.2 work item'
set +e
compat_output=$(bash32_gate "$compat_repo" 2>&1)
compat_status=$?
set -e
if [ "$compat_status" -ne 1 ] || ! grep -q 'old.md.*TODO: untracked under bash 3.2' <<< "$compat_output"; then
    printf 'FAIL: bash 3.2 emulation must still run the Markdown scan\n%s\n' "$compat_output" >&2
    exit 1
fi

compat_clean="$TMP/bash32-clean"
new_repo "$compat_clean"
if ! bash32_gate "$compat_clean"; then
    echo 'FAIL: bash 3.2 emulation must pass a clean tree' >&2
    exit 1
fi

# The fallback range holds for any of the usual default branch names. The work
# item sits one commit below HEAD, so a HEAD~1 fallback would miss it.
for branch in main master develop; do
    repo="$TMP/default-$branch"
    new_repo "$repo"
    git -C "$repo" update-ref -d refs/remotes/origin/main
    git -C "$repo" update-ref "refs/remotes/origin/$branch" HEAD
    printf 'TODO: added below the tip on %s\n' "$branch" >> "$repo/old.md"
    git -C "$repo" commit -q -am 'work item'
    git -C "$repo" commit -q --allow-empty -m 'tip'
    set +e
    branch_output=$(cd "$repo" && bash "$GATE" 2>&1)
    branch_status=$?
    set -e
    if [ "$branch_status" -eq 0 ] || ! grep -q "TODO: added below the tip on $branch" <<< "$branch_output"; then
        printf 'FAIL: origin/%s must bound the range\n%s\n' "$branch" "$branch_output" >&2
        exit 1
    fi
done

# The range is the branch's own changes from its merge-base with origin/main,
# not @{u}..HEAD. A branch already pushed (its upstream is set) that merges
# main must not be flagged for main's own docs.
tracked_branch() {
    local repo="$1"
    git -C "$repo" checkout -q -b feat
    printf 'Work for neurostrata-abcd.\n' > "$repo/feat.md"
    git -C "$repo" add feat.md
    git -C "$repo" commit -q -m 'branch work'
    git -C "$repo" update-ref refs/remotes/origin/feat HEAD
    git -C "$repo" remote add origin "$repo"
    git -C "$repo" branch -q --set-upstream-to=origin/feat
}

merged_repo="$TMP/merged-main"
new_repo "$merged_repo"
tracked_branch "$merged_repo"
git -C "$merged_repo" checkout -q -b upstream-main origin/main
printf 'TODO: a follow-up that main itself carries\n' > "$merged_repo/main-only.md"
git -C "$merged_repo" add main-only.md
git -C "$merged_repo" commit -q -m 'main moves on'
git -C "$merged_repo" update-ref refs/remotes/origin/main HEAD
git -C "$merged_repo" checkout -q feat
git -C "$merged_repo" merge -q --no-edit origin/main
if ! merged_output=$(cd "$merged_repo" && bash "$GATE" 2>&1); then
    printf 'FAIL: docs merged in from origin/main must not be flagged\n%s\n' "$merged_output" >&2
    exit 1
fi

# The other side: a work item the branch added before its last push is still
# the branch's own change, so it is still refused.
pushed_repo="$TMP/pushed-item"
new_repo "$pushed_repo"
tracked_branch "$pushed_repo"
printf 'TODO: untracked and already pushed\n' >> "$pushed_repo/feat.md"
git -C "$pushed_repo" commit -q -am 'pushed work item'
git -C "$pushed_repo" update-ref refs/remotes/origin/feat HEAD
git -C "$pushed_repo" commit -q --allow-empty -m 'next commit'
set +e
pushed_output=$(cd "$pushed_repo" && bash "$GATE" 2>&1)
pushed_status=$?
set -e
if [ "$pushed_status" -eq 0 ] || ! grep -q 'feat.md.*TODO: untracked and already pushed' <<< "$pushed_output"; then
    printf 'FAIL: a work item pushed earlier on the branch must still be refused\n%s\n' "$pushed_output" >&2
    exit 1
fi

# A local branch named origin/main must not stand in for the remote ref:
# at HEAD it would make the range empty and pass anything.
collide_repo="$TMP/collide"
new_repo "$collide_repo"
printf 'TODO: hidden behind a local origin/main\n' >> "$collide_repo/old.md"
git -C "$collide_repo" commit -q -am 'work item'
git -C "$collide_repo" branch origin/main HEAD
set +e
collide_output=$(cd "$collide_repo" && bash "$GATE" 2>&1)
collide_status=$?
set -e
if [ "$collide_status" -eq 0 ] || ! grep -q 'TODO: hidden behind a local origin/main' <<< "$collide_output"; then
    printf 'FAIL: a local origin/main branch must not hide the branch change\n%s\n' "$collide_output" >&2
    exit 1
fi

# A Markdown file with a non-ASCII name is still scanned. Under git's default
# core.quotePath the name comes back quoted ("caf\303\251.md"), which the .md
# filter used to drop (task neurostrata-c40q).
unicode_repo="$TMP/unicode-name"
new_repo "$unicode_repo"
git -C "$unicode_repo" config core.quotePath true
printf 'TODO: work item in a non-ASCII file name\n' > "$unicode_repo/café.md"
git -C "$unicode_repo" add -A
git -C "$unicode_repo" commit -q -m 'unicode name'
set +e
unicode_output=$(cd "$unicode_repo" && bash "$GATE" 2>&1)
unicode_status=$?
set -e
if [ "$unicode_status" -eq 0 ] || ! grep -q 'TODO: work item in a non-ASCII file name' <<< "$unicode_output"; then
    printf 'FAIL: a Markdown file with a non-ASCII name must be scanned\n%s\n' "$unicode_output" >&2
    exit 1
fi

# A Markdown name git would still quote (a `"` in it) is scanned too. Such a
# name cannot exist on Windows, so the case runs only where it can.
quoted_repo="$TMP/quoted-name"
new_repo "$quoted_repo"
if ( : > "$quoted_repo/a\"b.md" ) 2>/dev/null; then
    printf 'TODO: work item in a quoted file name\n' > "$quoted_repo/a\"b.md"
    git -C "$quoted_repo" add -A
    git -C "$quoted_repo" commit -q -m 'quoted name'
    set +e
    quoted_output=$(cd "$quoted_repo" && bash "$GATE" 2>&1)
    quoted_status=$?
    set -e
    if [ "$quoted_status" -eq 0 ] || ! grep -q 'TODO: work item in a quoted file name' <<< "$quoted_output"; then
        printf 'FAIL: a Markdown name git quotes must be scanned\n%s\n' "$quoted_output" >&2
        exit 1
    fi
fi

# A Markdown name with a newline, or one that looks like pathspec magic
# (`:notes.md`), is scanned as the file it names. Neither name can exist on
# Windows, so the cases run only where they can.
odd_index=0
for odd in $'a\nb.md' ':notes.md'; do
    odd_index=$((odd_index + 1))
    odd_repo="$TMP/odd-name-$odd_index"
    new_repo "$odd_repo"
    if ( : > "$odd_repo/$odd" ) 2>/dev/null; then
        printf 'TODO: work item in an odd file name\n' > "$odd_repo/$odd"
        git -C "$odd_repo" add -A
        git -C "$odd_repo" commit -q -m 'odd name'
        set +e
        odd_output=$(cd "$odd_repo" && bash "$GATE" 2>&1)
        odd_status=$?
        set -e
        if [ "$odd_status" -eq 0 ] || ! grep -q 'TODO: work item in an odd file name' <<< "$odd_output"; then
            printf 'FAIL: Markdown name %q must be scanned\n%s\n' "$odd" "$odd_output" >&2
            exit 1
        fi
    fi
done

# With no merge base (origin/main is an unrelated commit holding the same
# tree, as in a shallow or unrelated clone) and no upstream, the gate compares
# origin/main's tree with HEAD, so a work item two commits back is still found.
unrelated_repo="$TMP/unrelated-main"
new_repo "$unrelated_repo"
unrelated_tree=$(git -C "$unrelated_repo" rev-parse 'HEAD^{tree}')
unrelated_main=$(git -C "$unrelated_repo" commit-tree "$unrelated_tree" -m unrelated)
git -C "$unrelated_repo" update-ref refs/remotes/origin/main "$unrelated_main"
printf 'TODO: work item before the last commit\n' > "$unrelated_repo/notes.md"
git -C "$unrelated_repo" add notes.md
git -C "$unrelated_repo" commit -q -m 'work item'
git -C "$unrelated_repo" commit -q --allow-empty -m 'later'
set +e
unrelated_output=$(cd "$unrelated_repo" && bash "$GATE" 2>&1)
unrelated_status=$?
set -e
if [ "$unrelated_status" -eq 0 ] || ! grep -q 'TODO: work item before the last commit' <<< "$unrelated_output"; then
    printf 'FAIL: with no merge base, origin/main must be compared by tree\n%s\n' "$unrelated_output" >&2
    exit 1
fi

# A first commit with no remote or upstream is still scanned (against the
# empty tree), not passed because HEAD~1 does not exist.
first_repo="$TMP/first-commit"
mkdir -p "$first_repo"
git -C "$first_repo" init -q
git -C "$first_repo" config user.email test@example.com
git -C "$first_repo" config user.name test
printf 'TODO: work item in the first commit\n' > "$first_repo/notes.md"
git -C "$first_repo" add notes.md
git -C "$first_repo" commit -q -m 'first commit'
set +e
first_output=$(cd "$first_repo" && bash "$GATE" 2>&1)
first_status=$?
set -e
if [ "$first_status" -eq 0 ] || ! grep -q 'TODO: work item in the first commit' <<< "$first_output" \
    || ! grep -q 'checking the whole tree' <<< "$first_output"; then
    printf 'FAIL: a first commit must be scanned\n%s\n' "$first_output" >&2
    exit 1
fi

# Forced colours do not hide added lines from the scan.
color_repo="$TMP/forced-color"
new_repo "$color_repo"
git -C "$color_repo" config color.ui always
git -C "$color_repo" config color.diff always
printf 'TODO: work item under forced colour\n' >> "$color_repo/old.md"
git -C "$color_repo" commit -q -am 'coloured work item'
set +e
color_output=$(cd "$color_repo" && bash "$GATE" 2>&1)
color_status=$?
set -e
if [ "$color_status" -eq 0 ] || ! grep -q 'TODO: work item under forced colour' <<< "$color_output"; then
    printf 'FAIL: forced colour must not hide a work item\n%s\n' "$color_output" >&2
    exit 1
fi

# A depth-one clone with no baseline is not a first commit: the gate says the
# history is shallow instead of flagging inherited docs.
deep_repo="$TMP/deep-source"
mkdir -p "$deep_repo"
git -C "$deep_repo" init -q
git -C "$deep_repo" config user.email test@example.com
git -C "$deep_repo" config user.name test
printf 'TODO: inherited from long ago\n' > "$deep_repo/old-notes.md"
git -C "$deep_repo" add old-notes.md
git -C "$deep_repo" commit -q -m 'old'
printf 'x\n' > "$deep_repo/other.txt"
git -C "$deep_repo" add other.txt
git -C "$deep_repo" commit -q -m 'unrelated'
shallow_repo="$TMP/shallow-clone"
git clone -q --depth 1 "file://$deep_repo" "$shallow_repo"
git -C "$shallow_repo" remote remove origin
# The doc-manifest check must still run there: a stub doc gate that fails
# has to fail the push.
mkdir -p "$shallow_repo/docs" "$TMP/stub-bin"
printf '{}\n' > "$shallow_repo/docs/manifest.json"
cat > "$TMP/stub-bin/neurostrata-mcp" <<'STUB'
#!/usr/bin/env bash
[ "${2:-}" = "--help" ] && exit 0
echo "stub doc gate ran"
exit 1
STUB
chmod +x "$TMP/stub-bin/neurostrata-mcp"
if shallow_output=$(cd "$shallow_repo" && PATH="$TMP/stub-bin:$PATH" bash "$GATE" 2>&1) \
    || ! grep -q 'history is shallow' <<< "$shallow_output" \
    || ! grep -q 'stub doc gate ran' <<< "$shallow_output"; then
    printf 'FAIL: a shallow clone must be reported and still run the doc gate\n%s\n' "$shallow_output" >&2
    exit 1
fi

# The Lean gate opens on the shell classifier too. The pre-existing proof debt
# sits below origin/main, so only src/formal_kernel_shell.rs is in the range:
# without the classifier in the watch list the gate never looks and exits 0.
classifier_repo() {
    local repo="$1" proof="$2"
    new_repo "$repo"
    mkdir -p "$repo/proofs/NeuroStrata"
    printf 'theorem t : True := %s\n' "$proof" > "$repo/proofs/NeuroStrata/ShellExemption.lean"
    git -C "$repo" add -A
    git -C "$repo" commit -q -m 'legacy proof'
    git -C "$repo" update-ref refs/remotes/origin/main HEAD
    mkdir -p "$repo/src"
    printf 'pub fn classify() {}\n' > "$repo/src/formal_kernel_shell.rs"
    git -C "$repo" add -A
    git -C "$repo" commit -q -m 'classifier change only'
}

kernel_repo="$TMP/kernel-classifier"
classifier_repo "$kernel_repo" 'sorry'
set +e
kernel_output=$(cd "$kernel_repo" && bash "$GATE" 2>&1)
kernel_status=$?
set -e
if [ "$kernel_status" -eq 0 ] || ! grep -q 'forbidden sorry/axiom' <<< "$kernel_output"; then
    printf 'FAIL: a classifier-only change must open the Lean gate\n%s\n' "$kernel_output" >&2
    exit 1
fi

clean_kernel_repo="$TMP/kernel-classifier-clean"
classifier_repo "$clean_kernel_repo" 'trivial'
if ! (cd "$clean_kernel_repo" && bash "$GATE"); then
    echo 'FAIL: a classifier change with intact proofs must pass' >&2
    exit 1
fi

# --rev judges the given commit, not HEAD: `git push origin feat` from another
# branch (#1076). feat holds a work item; the checkout does not.
rev_repo="$TMP/pushed-rev"
new_repo "$rev_repo"
base_branch=$(git -C "$rev_repo" rev-parse --abbrev-ref HEAD)
git -C "$rev_repo" checkout -q -b feat
printf 'TODO: work item on the pushed branch\n' > "$rev_repo/feat.md"
git -C "$rev_repo" add feat.md
git -C "$rev_repo" commit -q -m 'feat work item'
feat_sha=$(git -C "$rev_repo" rev-parse HEAD)
git -C "$rev_repo" checkout -q "$base_branch"
if ! (cd "$rev_repo" && bash "$GATE" >/dev/null 2>&1); then
    echo 'FAIL: the checkout itself has no work item' >&2
    exit 1
fi
set +e
rev_output=$(cd "$rev_repo" && bash "$GATE" --rev "$feat_sha" --ref refs/heads/feat 2>&1)
rev_status=$?
set -e
if [ "$rev_status" -eq 0 ] || ! grep -q 'TODO: work item on the pushed branch' <<< "$rev_output"; then
    printf 'FAIL: --rev must judge the pushed commit\n%s\n' "$rev_output" >&2
    exit 1
fi
set +e
bad_output=$(cd "$rev_repo" && bash "$GATE" --rev not-a-commit 2>&1)
bad_status=$?
set -e
if [ "$bad_status" -eq 0 ] || ! grep -q 'does not name a commit' <<< "$bad_output"; then
    printf 'FAIL: an unknown --rev must block\n%s\n' "$bad_output" >&2
    exit 1
fi

# With no origin/main, --ref uses the pushed branch's own upstream: a work item
# pushed earlier is outside the range, a new one inside it is found.
up_repo="$TMP/pushed-upstream"
new_repo "$up_repo"
base_branch=$(git -C "$up_repo" rev-parse --abbrev-ref HEAD)
git -C "$up_repo" checkout -q -b feat
printf 'TODO: pushed earlier\n' > "$up_repo/early.md"
git -C "$up_repo" add early.md
git -C "$up_repo" commit -q -m early
git -C "$up_repo" update-ref refs/remotes/origin/feat HEAD
git -C "$up_repo" remote add origin "$up_repo"
git -C "$up_repo" branch -q --set-upstream-to=origin/feat
printf 'TODO: new on the branch\n' > "$up_repo/late.md"
git -C "$up_repo" add late.md
git -C "$up_repo" commit -q -m late
up_sha=$(git -C "$up_repo" rev-parse HEAD)
git -C "$up_repo" update-ref -d refs/remotes/origin/main
git -C "$up_repo" checkout -q "$base_branch"
set +e
up_output=$(cd "$up_repo" && bash "$GATE" --rev "$up_sha" --ref refs/heads/feat 2>&1)
up_status=$?
set -e
if [ "$up_status" -eq 0 ] || ! grep -q 'TODO: new on the branch' <<< "$up_output" || grep -q 'TODO: pushed earlier' <<< "$up_output"; then
    printf 'FAIL: --ref must bound the range by the branch upstream\n%s\n' "$up_output" >&2
    exit 1
fi

# Any --rev, HEAD included, skips the checkout-wide doc check: `task gate --rev`
# checks the docs. Only a run without --rev calls it.
doc_repo="$TMP/rev-doc-check"
new_repo "$doc_repo"
mkdir -p "$doc_repo/docs" "$doc_repo/target/release"
printf '{}\n' > "$doc_repo/docs/manifest.json"
git -C "$doc_repo" add docs/manifest.json
git -C "$doc_repo" commit -q -m manifest
cat > "$doc_repo/target/release/neurostrata-mcp" <<'STUB'
#!/usr/bin/env bash
[ "${2:-}" = "--help" ] && exit 0
echo ran >> "$(dirname "$0")/doc-gate-calls"
STUB
chmod +x "$doc_repo/target/release/neurostrata-mcp"
doc_calls="$doc_repo/target/release/doc-gate-calls"
for rev in HEAD "$(git -C "$doc_repo" rev-parse HEAD)"; do
    if ! rev_doc_output=$(cd "$doc_repo" && bash "$GATE" --rev "$rev" 2>&1) \
        || ! grep -q 'no untracked work items found' <<< "$rev_doc_output"; then
        printf 'FAIL: --rev %s must run to the end on a clean commit\n%s\n' "$rev" "$rev_doc_output" >&2
        exit 1
    fi
done
if [ -e "$doc_calls" ]; then
    echo 'FAIL: --rev HEAD and --rev <sha> must skip the checkout doc check' >&2
    exit 1
fi
if ! (cd "$doc_repo" && bash "$GATE" >/dev/null 2>&1); then
    echo 'FAIL: a clean checkout run must pass' >&2
    exit 1
fi
if [ ! -e "$doc_calls" ]; then
    echo 'FAIL: a run without --rev must call the checkout doc check' >&2
    exit 1
fi

echo 'task-coverage-gate tests passed'
