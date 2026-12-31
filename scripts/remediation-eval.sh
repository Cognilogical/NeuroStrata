#!/usr/bin/env bash
# Run one registered remediation eval suite and emit JSON evidence.
# Usage: scripts/remediation-eval.sh <suite> [--json <path>]
#        scripts/remediation-eval.sh --suite <suite> [--receipt <path>]
#        scripts/remediation-eval.sh --check-names
#
# `--check-names` runs no tests. For every suite it lists what each of the
# suite's own commands would run, and fails when an expected name is absent or
# ignored, when a command selects nothing runnable, or a suite expects nothing.
#
# `--suite` and `--receipt` are aliases for the positional suite and `--json`
# output path; `--receipt` names the same JSON evidence file.
#
# Refuses tracked dirty trees unless EVAL_ALLOW_DIRTY=1. The runner requires
# every expected test to print `test <name> ... ok` and requires zero ignored
# tests, so a renamed test or a zero-match filter cannot pass silently.
#
# Same-path reruns: an in-checkout --json path that already holds a receipt
# is accepted only when the receipt carries the schema marker this script
# writes ("schema": "remediation-eval-receipt"). Receipts written before the
# marker existed are refused like any other existing file; delete such a
# pre-marker receipt once and rerun -- the new run writes a marked receipt
# and later reruns to the same path work. The refusal prints this note when
# it recognizes the legacy shape.
set -euo pipefail

suite=""
out=""
check_names=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --check-names)
      check_names=1
      shift
      ;;
    --suite)
      suite=${2:?--suite needs a suite name}
      shift 2
      ;;
    --json | --receipt)
      out=${2:?$1 needs a path}
      shift 2
      ;;
    -*)
      echo "unknown option: $1" >&2
      exit 2
      ;;
    *)
      suite=$1
      shift
      ;;
  esac
done
[ "$check_names" = 1 ] || [ -n "$suite" ] || {
  echo "usage: remediation-eval.sh <suite> [--json <path>] | --suite <suite> [--receipt <path>]" >&2
  exit 2
}

# GNU `realpath -m` resolves nonexistent paths; stock macOS does not ship it.
# Resolve existing ancestors with pwd -P and follow final symlinks by hand so
# protected-path checks and output operations see the same canonical target.
abspath() {
  local path=$1 parent base target tries=0
  if command -v realpath >/dev/null 2>&1; then
    if realpath -m -- "$path" >/dev/null 2>&1; then
      realpath -m -- "$path"
      return 0
    fi
    if [ -e "$path" ] && realpath "$path" >/dev/null 2>&1; then
      realpath "$path"
      return 0
    fi
  fi
  parent=$(dirname "$path")
  base=$(basename "$path")
  if [ -d "$parent" ]; then
    path="$(cd "$parent" && pwd -P)/$base"
  else
    case $path in /*) ;; *) path="$PWD/$path" ;; esac
  fi
  while [ -L "$path" ]; do
    tries=$((tries + 1))
    if [ "$tries" -gt 40 ]; then
      echo "symlink loop while resolving $path" >&2
      return 1
    fi
    target=$(readlink "$path")
    case $target in
      /*) path=$target ;;
      *) path="$(dirname "$path")/$target" ;;
    esac
    parent=$(dirname "$path")
    base=$(basename "$path")
    if [ -d "$parent" ]; then
      path="$(cd "$parent" && pwd -P)/$base"
    fi
  done
  printf '%s\n' "$path"
}

root=$(git rev-parse --show-toplevel)
root_abs=$(abspath "$root")
registry=${EVAL_REGISTRY:-$root/eval/registry.json}
registry_abs=$(abspath "$registry")
[ -f "$registry_abs" ] || { echo "registry not found: $registry" >&2; exit 2; }

# A linked worktree keeps its metadata outside $root/.git.
git_dir=$(git -C "$root" rev-parse --absolute-git-dir 2>/dev/null || git -C "$root" rev-parse --git-dir)
case $git_dir in
  /*) git_dir_abs=$(abspath "$git_dir") ;;
  *) git_dir_abs=$(abspath "$root/$git_dir") ;;
esac

# The shared common directory of a linked worktree holds the main
# worktree's HEAD, config, refs and objects; protect it as well.
common_dir=$(git -C "$root" rev-parse --git-common-dir 2>/dev/null || true)
common_dir_abs=""
if [ -n "$common_dir" ]; then
  case $common_dir in
    /*) common_dir_abs=$(abspath "$common_dir") ;;
    *) common_dir_abs=$(abspath "$root/$common_dir") ;;
  esac
fi

lock_timeout=${REMEDIATION_EVAL_LOCK_TIMEOUT:-30}
case $lock_timeout in
  ''|*[!0-9]*) echo "invalid lock timeout: $lock_timeout" >&2; exit 2 ;;
esac

run_id="$(date -u +%Y%m%dT%H%M%SZ)-$$-$RANDOM"
commit=$(git -C "$root" rev-parse HEAD)
reg_snapshot=$(mktemp)
cp -f "$registry_abs" "$reg_snapshot"
log=""
tmp_out=""
lock_fd=""
lock_dir=""
lock_owned=0
exe_cache=""
cleanup() {
  [ -z "$log" ] || rm -f -- "$log"
  [ -z "$tmp_out" ] || rm -f -- "$tmp_out"
  [ -z "$exe_cache" ] || rm -f -- "$exe_cache"
  rm -f -- "$reg_snapshot"
  [ -z "$lock_fd" ] || { exec {lock_fd}>&- 2>/dev/null || true; }
  if [ "$lock_owned" = 1 ] && [ -n "$lock_dir" ]; then
    rm -f -- "$lock_dir/owner" 2>/dev/null || true
    rmdir "$lock_dir" 2>/dev/null || true
  fi
}
trap cleanup EXIT
trap 'exit 2' TERM

resolve_test_executable() {
  local kind=$1 target=$2 cache_key cached json_out exe
  cache_key="${kind}:${target}"
  if [ -n "$exe_cache" ] && [ -f "$exe_cache" ]; then
    cached=$(awk -F '\t' -v k="$cache_key" '$1 == k { print $2; exit }' "$exe_cache")
    if [ -n "$cached" ]; then
      printf '%s\n' "$cached"
      return 0
    fi
  fi
  if ! json_out=$(cd "$root" && cargo test --locked --no-run --message-format=json "--$kind" "$target"); then
    echo "listing build failed for: --$kind $target" >&2
    return 1
  fi
  exe=$(printf '%s\n' "$json_out" | jq -r --arg t "$target" --arg k "$kind" \
    'select(.reason == "compiler-artifact" and .executable != null and .target.name == $t and ((.target.kind | type) == "array") and ((.target.kind | index($k)) != null)) | .executable' | tail -n 1)
  if [ -z "$exe" ]; then
    echo "no executable found for: --$kind $target" >&2
    return 1
  fi
  if [ -n "$exe_cache" ]; then
    printf '%s\t%s\n' "$cache_key" "$exe" >> "$exe_cache"
  fi
  printf '%s\n' "$exe"
}

# Names one registry command would run (second argument empty) or has marked
# ignored (`--ignored`), from libtest's own listing under the command's filters.
# Simple `cargo test --locked (--bin|--test) <target> ...` commands reuse a
# single compiled binary per (kind, target) during check_all_names.
listed_names() {
  local cmd=$1 extra=$2 sep=" --" output bs="\\"
  if [ -n "$exe_cache" ]; then
    case "$cmd" in
      *';'*|*'&'*|*'|'*|*'$'*|*'`'*|*'('*|*')'*|*'<'*|*'>'*|*'*'*|*'?'*|*"'"*|*'"'*|*"$bs"*) ;;
      *)
        local -a parts=() filters=() post_dash=()
        local idx=3 seen_dash=0 kind="" target="" exe="" tok
        read -r -a parts <<< "$cmd"
        if [ "${#parts[@]}" -ge 5 ] \
          && [ "${parts[0]}" = "cargo" ] \
          && [ "${parts[1]}" = "test" ] \
          && [ "${parts[2]}" = "--locked" ]; then
          while [ "$idx" -lt "${#parts[@]}" ]; do
            tok=${parts[$idx]}
            if [ "$seen_dash" -eq 1 ]; then
              post_dash+=("$tok")
            elif [ "$tok" = "--" ]; then
              seen_dash=1
            elif [ "$tok" = "--bin" ] || [ "$tok" = "--test" ]; then
              if [ -n "$kind" ] || [ $((idx + 1)) -ge "${#parts[@]}" ]; then
                kind=""
                break
              fi
              kind=${tok#--}
              idx=$((idx + 1))
              target=${parts[$idx]}
              case "$target" in
                ''|-*) kind=""; break ;;
              esac
            elif [[ "$tok" == -* ]]; then
              kind=""
              break
            else
              filters+=("$tok")
            fi
            idx=$((idx + 1))
          done
          if [ -n "$kind" ] && [ -n "$target" ]; then
            if ! exe=$(resolve_test_executable "$kind" "$target"); then
              return 1
            fi
            local -a list_args=()
            [ "${#filters[@]}" -eq 0 ] || list_args+=("${filters[@]}")
            [ "${#post_dash[@]}" -eq 0 ] || list_args+=("${post_dash[@]}")
            list_args+=(--list)
            [ -z "$extra" ] || list_args+=("$extra")
            if ! output=$(cd "$root" && "$exe" "${list_args[@]}"); then
              echo "listing failed for: $cmd" >&2
              return 1
            fi
            sed -n 's/: test$//p' <<<"$output" | LC_ALL=C sort -u
            return 0
          fi
        fi
        ;;
    esac
  fi
  case " $cmd " in *" -- "*) sep="" ;; esac
  if ! output=$(cd "$root" && bash -c "$cmd$sep --list $extra"); then
    echo "listing failed for: $cmd" >&2
    return 1
  fi
  sed -n 's/: test$//p' <<<"$output" | LC_ALL=C sort -u
}

check_all_names() {
  local bad=0 name cmd all ignored runnable union
  exe_cache=$(mktemp)
  # Every read below is a process substitution, whose failure is not seen: a
  # registry of the wrong shape would be checked as if it named nothing.
  if ! jq -e '(.suites | type) == "object" and (.suites | length) > 0
      and all(.suites[];
        (.commands | type) == "array" and (.commands | length) > 0
        and (.tests | type) == "array"
        and all(.commands[], .tests[]; type == "string"))' "$reg_snapshot" >/dev/null; then
    rm -f -- "$exe_cache"
    exe_cache=""
    echo "check-names: the registry has no suites, or a suite without command and test name lists" >&2
    return 1
  fi
  while IFS= read -r name; do
    if [ "$(jq -r --arg s "$name" '.suites[$s].tests | length' "$reg_snapshot")" -eq 0 ]; then
      echo "$name: suite has no expected tests" >&2
      bad=1
    fi
    union=""
    while IFS= read -r cmd; do
      if ! all=$(listed_names "$cmd" "") || ! ignored=$(listed_names "$cmd" --ignored); then
        bad=1
        continue
      fi
      runnable=$(LC_ALL=C comm -23 <(printf '%s\n' "$all") <(printf '%s\n' "$ignored") | sed '/^$/d')
      if [ -z "$runnable" ]; then
        echo "$name: command selects no runnable test: $cmd" >&2
        bad=1
      fi
      union+="$runnable"$'\n'
    done < <(jq -r --arg s "$name" '.suites[$s].commands[]' "$reg_snapshot")
    while IFS= read -r cmd; do
      if ! grep -Fxq -- "$cmd" <<<"$union"; then
        echo "$name: expected test is absent or ignored: $cmd" >&2
        bad=1
      fi
    done < <(jq -r --arg s "$name" '.suites[$s].tests[]' "$reg_snapshot")
  done < <(jq -r '.suites | keys[]' "$reg_snapshot")
  rm -f -- "$exe_cache"
  exe_cache=""
  [ "$bad" -eq 0 ] || return 1
  echo "check-names: every expected test is listed and not ignored"
}

if [ "$check_names" = 1 ]; then
  [ -z "$suite$out" ] || { echo "--check-names takes no suite or output path" >&2; exit 2; }
  check_all_names || exit 1
  exit 0
fi

secure_lock_root() {
  local dir=$1 uid owner mode
  if [ -L "$dir" ]; then
    echo "refusing symlink lock directory: $dir" >&2
    exit 2
  fi
  if [ ! -d "$dir" ]; then
    (umask 077; mkdir -p "$dir") || exit 2
  fi
  uid=$(id -u)
  owner=$(stat -c %u "$dir" 2>/dev/null || stat -f %u "$dir" 2>/dev/null || printf '%s' "$uid")
  if [ "$owner" != "$uid" ]; then
    echo "refusing lock directory owned by another user: $dir" >&2
    exit 2
  fi
  chmod 700 "$dir" 2>/dev/null || true
  mode=$(stat -c %a "$dir" 2>/dev/null || stat -f %Lp "$dir" 2>/dev/null || printf 700)
  case $mode in
    700|0700) ;;
    *) echo "refusing insecure lock directory mode $mode: $dir" >&2; exit 2 ;;
  esac
}

if [ -n "$out" ]; then
  mkdir -p "$(dirname "$out")"
  # Reject symlinked output paths before resolution so a symlink inside an
  # untrusted checkout cannot redirect lock/removal to an arbitrary target.
  if [ -L "$out" ]; then
    echo "refusing --json path that is a symlink: $out" >&2
    exit 2
  fi
  out_abs=$(abspath "$out")
  script_abs=$(abspath "$root/scripts/remediation-eval.sh")
  reject_output() {
    echo "refusing --json path that names a protected repository input: $out ($1)" >&2
    exit 2
  }
  case "$out_abs" in
    "$registry_abs") reject_output "active registry" ;;
    "$script_abs") reject_output "evaluator script" ;;
    "$root_abs"|"$root_abs/.git"|"$root_abs/.git"/*) reject_output "repository metadata" ;;
    "$git_dir_abs"|"$git_dir_abs"/*) reject_output "worktree git directory" ;;
  esac
  if [ -n "$common_dir_abs" ]; then
    case "$out_abs" in
      "$common_dir_abs"|"$common_dir_abs"/*) reject_output "worktree common git directory" ;;
    esac
  fi
  if [ -d "$out_abs" ]; then
    reject_output "directory"
  fi
  case "$out_abs" in
    "$root_abs"|"$root_abs"/*)
      relative_out=${out_abs#"$root_abs"/}
      if git -C "$root" ls-files --error-unmatch -- "$relative_out" >/dev/null 2>&1; then
        reject_output "tracked repository file"
      fi
      if [ -e "$out_abs" ]; then
        # #491: allow rerunning to the same untracked in-checkout path when it
        # already holds a remediation-eval receipt this script wrote on a
        # previous run. Tracked files are always rejected above so a post-lock
        # removal can never dirty the git worktree.
        own_receipt=0
        if [ -f "$out_abs" ] && [ ! -L "$out_abs" ]; then
          if jq -e '(.run_id|type=="string") and (.suite|type=="string") and (.verdict|type=="string") and (.commit|type=="string") and (.expected|type=="array") and (.passed|type=="number") and (.failed|type=="number") and (.ignored|type=="number") and (.thresholds|type=="object") and (.schema=="remediation-eval-receipt")' "$out_abs" >/dev/null 2>&1; then
            own_receipt=1
          elif jq -e '(.run_id|type=="string") and (.suite|type=="string") and ((.verdict=="PASS") or (.verdict=="FAIL")) and (.commit|type=="string") and (.expected|type=="array") and (.passed|type=="number") and (.failed|type=="number") and (.ignored|type=="number") and (.thresholds|type=="object") and (has("schema")|not)' "$out_abs" >/dev/null 2>&1; then
            # F4: the file is a receipt written before the schema marker
            # existed (the nine legacy fields, no marker). It stays refused
            # -- the marker is what tells an own receipt from a look-alike
            # -- but name the one-time manual step instead of refusing with
            # no explanation.
            echo "note: $out looks like a pre-marker receipt written before receipts carried the schema marker; delete it once and rerun -- the new run writes a marked receipt and later reruns to the same path work" >&2
          fi
        fi
        if [ "$own_receipt" -ne 1 ]; then
          reject_output "tracked or existing repository file"
        fi
      fi
      ;;
  esac

  lock_root=${REMEDIATION_EVAL_LOCK_DIR:-${TMPDIR:-/tmp}/remediation-eval-locks}
  secure_lock_root "$lock_root"
  lock_key=$(printf '%s' "$out_abs" | cksum | awk '{print $1}')
  if command -v flock >/dev/null 2>&1; then
    lock_file="$lock_root/$lock_key.lock"
    if [ -L "$lock_file" ]; then
      echo "refusing symlink lock file: $lock_file" >&2
      exit 2
    fi
    if [ ! -e "$lock_file" ]; then
      (set -o noclobber; : > "$lock_file") 2>/dev/null || true
    fi
    if [ -L "$lock_file" ]; then
      echo "refusing symlink lock file: $lock_file" >&2
      exit 2
    fi
    exec {lock_fd}<>"$lock_file"
    if grep -q -- '-w' <<<"$(flock --help 2>&1)"; then
      flock -w "$lock_timeout" "$lock_fd" || { echo "timed out acquiring output lock" >&2; exit 2; }
    else
      watchdog=0
      (sleep "$lock_timeout"; kill -TERM $$ 2>/dev/null) & watchdog=$!
      flock -x "$lock_fd" || { kill "$watchdog" 2>/dev/null || true; echo "timed out acquiring output lock" >&2; exit 2; }
      kill "$watchdog" 2>/dev/null || true
    fi
  else
    lock_dir="$lock_root/$lock_key.lock.d"
    owner_file="$lock_dir/owner"
    max_tries=$((lock_timeout * 20))
    tries=0
    until mkdir "$lock_dir" 2>/dev/null; do
      tries=$((tries + 1))
      reclaim=0
      modified=0
      if [ -f "$owner_file" ]; then
        owner_pid=$(cat "$owner_file" 2>/dev/null || true)
        if [ -z "$owner_pid" ] || ! kill -0 "$owner_pid" 2>/dev/null; then
          reclaim=1
        fi
      else
        # A crash between mkdir and owner write leaves no pid; reclaim only
        # after the lock's own timeout has elapsed.
        modified=$(stat -c %Y "$lock_dir" 2>/dev/null || stat -f %m "$lock_dir" 2>/dev/null || printf 0)
        now=$(date +%s)
        if [ "$((now - modified))" -gt "$lock_timeout" ]; then
          reclaim=1
        fi
      fi
      if [ "$reclaim" = 1 ]; then
        # Destruction must be claimed, not merely decided: atomically
        # rename the stale state aside, re-verify it, and only then
        # destroy it. A contender that loses the claim destroys nothing.
        if [ -f "$owner_file" ]; then
          claim_file="$owner_file.claim.$$"
          if mv -- "$owner_file" "$claim_file" 2>/dev/null; then
            claimed_pid=$(cat "$claim_file" 2>/dev/null || true)
            if [ -n "$claimed_pid" ] && kill -0 "$claimed_pid" 2>/dev/null; then
              # The claimed file belongs to a fresh live owner who
              # acquired after our inspection; put it back untouched.
              mv -- "$claim_file" "$owner_file" 2>/dev/null || true
            else
              rm -f -- "$claim_file" 2>/dev/null || true
              rmdir "$lock_dir" 2>/dev/null || true
            fi
          fi
        else
          trash_dir="$lock_dir.reclaim.$$"
          if mv -- "$lock_dir" "$trash_dir" 2>/dev/null; then
            trash_modified=$(stat -c %Y "$trash_dir" 2>/dev/null || stat -f %m "$trash_dir" 2>/dev/null || printf 0)
            if [ ! -e "$trash_dir/owner" ] && [ "$trash_modified" = "$modified" ]; then
              rm -f -- "$trash_dir"/owner.claim.* 2>/dev/null || true
              rmdir "$trash_dir" 2>/dev/null || true
            elif [ ! -e "$lock_dir" ]; then
              # State changed under the rename; restore it if the lock
              # path is still free, otherwise leave the trashed copy
              # rather than destroy unverified state.
              mv -- "$trash_dir" "$lock_dir" 2>/dev/null || true
            fi
          fi
        fi
      fi
      if [ "$tries" -gt "$max_tries" ]; then
        echo "timed out acquiring output lock: $lock_dir" >&2
        exit 2
      fi
      sleep 0.05
    done
    printf '%s\n' "$$" > "$owner_file"
    lock_owned=1
  fi

  printf 'run_id=%s\n' "$run_id"
fi

if [ "${EVAL_ALLOW_DIRTY:-0}" != "1" ]; then
  if ! git -C "$root" diff --quiet || ! git -C "$root" diff --cached --quiet; then
    echo "refusing to run on a tracked dirty tree (set EVAL_ALLOW_DIRTY=1 for local TDD)" >&2
    exit 3
  fi
fi

# #491: remove a pre-existing output only after the lock is held and the
# dirty-tree preflight has passed, so a dirty-tree exit does not delete a
# tracked receipt before evaluation starts. The guard above has already
# accepted this path; publication replaces it atomically on success, and a
# later suite/evaluation failure leaves no stale PASS receipt behind.
if [ -n "${out_abs:-}" ] && [ -e "$out_abs" ]; then
  rm -f -- "$out_abs"
fi

entry=$(jq -c --arg s "$suite" '.suites[$s] // empty' "$reg_snapshot")
[ -n "$entry" ] || { echo "unknown suite: $suite" >&2; exit 2; }

commands=()
while IFS= read -r line; do commands+=("$line"); done < <(jq -r --arg s "$suite" '.suites[$s].commands[]' "$reg_snapshot")
expected=()
while IFS= read -r line; do expected+=("$line"); done < <(jq -r --arg s "$suite" '.suites[$s].tests[]' "$reg_snapshot")
[ "${#expected[@]}" -gt 0 ] || { echo "suite has no expected tests: $suite" >&2; exit 2; }

log=$(mktemp)
passed=0
failed=0
ignored=0
export TRACKED_UPGRADES_COMMIT="$commit"
for cmd in "${commands[@]}"; do
  set +e
  output=$(cd "$root" && bash -c "$cmd" 2>&1)
  status=$?
  set -e
  printf '%s\n' "$output" >> "$log"
  summary=$(grep -E '^test result:' <<<"$output" | tail -1 || true)
  if [ -z "$summary" ]; then
    echo "no test summary for: $cmd" >&2
    echo "$output" >&2
    exit 1
  fi
  p=$(sed -nE 's/.* ([0-9]+) passed.*/\1/p' <<<"$summary" | tail -1)
  f=$(sed -nE 's/.* ([0-9]+) failed.*/\1/p' <<<"$summary" | tail -1)
  i=$(sed -nE 's/.* ([0-9]+) ignored.*/\1/p' <<<"$summary" | tail -1)
  passed=$((passed + ${p:-0}))
  failed=$((failed + ${f:-0}))
  ignored=$((ignored + ${i:-0}))
  if [ "$status" -ne 0 ]; then
    echo "command failed: $cmd" >&2
    exit 1
  fi
done

# Every command and the gate must have observed the same committed revision.
final_commit=$(git -C "$root" rev-parse HEAD)
if [ "$final_commit" != "$commit" ]; then
  echo "HEAD moved during the run ($commit -> $final_commit); verdict discarded" >&2
  exit 1
fi

# Cargo compiles tracked inputs from the worktree, so a tree that became
# dirty during the run invalidates the verdict just as a moved HEAD does.
if [ "${EVAL_ALLOW_DIRTY:-0}" != "1" ]; then
  if ! git -C "$root" diff --quiet || ! git -C "$root" diff --cached --quiet; then
    echo "tracked tree became dirty during the run; verdict discarded" >&2
    exit 1
  fi
fi

# Native engine output can land between a test's name and its `ok`, which then
# arrives on a line of its own. A name still waiting when the next `test ` line
# starts did not report `ok`, and an ignored or failed result never counts.
reported_ok() {
  awk -v head="test $1 ... " '
    pending && $0 == "ok" { found = 1 }
    pending && ($0 == "ok" || /^test /) { pending = 0 }
    (at = index($0, head)) {
      rest = substr($0, at + length(head))
      if (rest ~ /^ok/) found = 1
      else pending = (rest !~ /^(ignored|FAILED)/)
    }
    END { exit !found }
  ' "$log"
}

for name in "${expected[@]}"; do
  if ! reported_ok "$name"; then
    echo "expected test did not pass: $name" >&2
    exit 1
  fi
done

threshold_ignored=$(jq -r --arg s "$suite" '.suites[$s].thresholds.ignored // 0' "$reg_snapshot")
if [ "$ignored" -ne "$threshold_ignored" ]; then
  echo "ignored count $ignored != required $threshold_ignored" >&2
  exit 1
fi
if [ "$failed" -ne 0 ]; then
  echo "failed count $failed != 0" >&2
  exit 1
fi

result=$(jq -n \
  --arg suite "$suite" \
  --arg commit "$commit" \
  --arg run_id "$run_id" \
  --argjson passed "$passed" \
  --argjson failed "$failed" \
  --argjson ignored "$ignored" \
  --argjson expected "$(printf '%s\n' "${expected[@]}" | jq -R . | jq -s .)" \
  --argjson thresholds "$(jq -c --arg s "$suite" '.suites[$s].thresholds' "$reg_snapshot")" \
  '{suite:$suite, commit:$commit, run_id:$run_id, passed:$passed, failed:$failed, ignored:$ignored, expected:$expected, thresholds:$thresholds, schema:"remediation-eval-receipt", verdict:(if $failed==0 and $ignored==0 then "PASS" else "FAIL" end)}')

if [ -n "$out" ]; then
  mkdir -p "$(dirname "$out_abs")"
  tmp_out=$(mktemp "$(dirname "$out_abs")/.$(basename "$out_abs").XXXXXX")
  printf '%s\n' "$result" > "$tmp_out"
  mv -f -- "$tmp_out" "$out_abs"
  tmp_out=""
  printf '%s\n' "$result"
  echo "wrote $out" >&2
else
  printf '%s\n' "$result"
fi
