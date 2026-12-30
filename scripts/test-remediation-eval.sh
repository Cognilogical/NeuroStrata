#!/usr/bin/env bash
# Self-test for scripts/remediation-eval.sh: passing suites clear, renamed or
# zero-match expectations fail, and output/lock paths cannot corrupt inputs.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
tmp=$(mktemp -d)
trap '[ -n "${KEEP_TMP:-}" ] || rm -rf "$tmp"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

# Build a restricted PATH that omits one command. This exercises the macOS
# fallbacks on Linux without adding test-only switches to the runner.
tool_dir() {
  local dir=$1 skip=$2 command target
  mkdir -p "$dir"
  for command in bash git jq cksum awk sed grep tail head date mktemp cp mv \
    mkdir rm rmdir stat id chmod cat sleep dirname basename pwd ls env \
    readlink true; do
    [ "$command" = "$skip" ] && continue
    target=$(command -v "$command" 2>/dev/null) || continue
    ln -sf "$target" "$dir/$command"
  done
}

# BEGIN name-check cases (no cargo work)
# --check-names lists each registry command's own tests instead of running
# them. The fake commands print a listing, or the ignored listing when asked.
fake_list="$tmp/fake-list.sh"
cat > "$fake_list" <<'SH'
#!/usr/bin/env bash
set -eu
listed=$1 ignored=$2
shift 2
case " $* " in
  *" --list "*) ;;
  *) exit 9 ;;
esac
file=$listed
case " $* " in *" --ignored "*) file=$ignored ;; esac
[ ! -f "$file" ] || cat "$file"
SH
printf 'm::a: test\nm::b: test\n\n2 tests, 0 benchmarks\n' > "$tmp/names.listed"
printf 'm::b: test\n\n1 test, 0 benchmarks\n' > "$tmp/names.ignored"
: > "$tmp/names.empty"
# name_registry <file> <suite json>
name_registry() {
  jq -n --argjson s "$2" '{version:1, suites:{case:$s}}' > "$1"
}
check_names() {
  EVAL_REGISTRY="$1" bash "$root/scripts/remediation-eval.sh" --check-names >"$tmp/names.out" 2>&1
}
names_case() {
  local label=$1 want=$2 listed=$3 ignored=$4 tests=$5 status=0
  name_registry "$tmp/names-$label.json" "$(jq -n --arg c "bash $fake_list $listed $ignored -- --test-threads=1" \
    --argjson t "$tests" '{commands:[$c], tests:$t, thresholds:{ignored:0}}')"
  check_names "$tmp/names-$label.json" || status=$?
  [ "$status" -eq "$want" ] || fail "check-names $label: exit $status, want $want: $(cat "$tmp/names.out")"
}
names_case present 0 "$tmp/names.listed" "$tmp/names.empty" '["m::a","m::b"]'
names_case absent 1 "$tmp/names.listed" "$tmp/names.empty" '["m::a","m::gone"]'
grep -q 'm::gone' "$tmp/names.out" || fail "check-names did not name the missing test"
names_case ignored 1 "$tmp/names.listed" "$tmp/names.ignored" '["m::a","m::b"]'
names_case nothing-listed 1 "$tmp/names.empty" "$tmp/names.empty" '["m::a"]'
names_case only-ignored 1 "$tmp/names.ignored" "$tmp/names.ignored" '["m::a"]'
names_case no-names 1 "$tmp/names.listed" "$tmp/names.empty" '[]'
name_registry "$tmp/names-failing.json" '{"commands":["false -- --test-threads=1"],"tests":["m::a"]}'
check_names "$tmp/names-failing.json" && fail "check-names passed a command that failed"
# A registry the gate cannot read must fail, not check nothing.
bad_registry() {
  printf '%s' "$2" > "$tmp/names-bad-$1.json"
  check_names "$tmp/names-bad-$1.json" && fail "check-names passed the $1 registry"
  return 0
}
bad_registry not-json '{not json'
bad_registry no-suites '{"version":1,"suites":{}}'
bad_registry missing-suites '{"version":1}'
bad_registry string-tests "$(jq -n --arg c "bash $fake_list $tmp/names.listed $tmp/names.empty -- -q" \
  '{version:1,suites:{case:{commands:[$c],tests:"m::a"}}}')"
bad_registry no-commands '{"version":1,"suites":{"case":{"commands":[],"tests":[]}}}'
printf 'n::c: test\n' > "$tmp/names.second"
name_registry "$tmp/names-two.json" "$(jq -n \
  --arg a "bash $fake_list $tmp/names.listed $tmp/names.empty -- --test-threads=1" \
  --arg b "bash $fake_list $tmp/names.second $tmp/names.empty" \
  '{commands:[$a,$b], tests:["m::a","n::c"]}')"
check_names "$tmp/names-two.json" || fail "check-names did not take the union of a suite's commands: $(cat "$tmp/names.out")"
# END name-check cases

# BEGIN split-ok cases (no cargo work)
# Native engine output can land between a test's name and its `ok`, which
# then arrives on a line of its own. Each fixture command prints such a log.
split_suite() {
  local suite=$1
  shift
  local script='printf "%s\n"' line
  for line in "$@"; do script+=" '$line'"; done
  script+=" 'test result: ok. 1 passed; 0 failed; 0 ignored;'"
  jq -n --arg s "$suite" --arg c "$script" \
    '{version:1, suites:{($s):{commands:[$c], tests:["m::split"], thresholds:{ignored:0}}}}' \
    > "$tmp/split-$suite.json"
}
run_split() {
  EVAL_REGISTRY="$tmp/split-$1.json" EVAL_ALLOW_DIRTY=1 \
    bash "$root/scripts/remediation-eval.sh" "$1" >/dev/null 2>&1
}
split_suite split-ok 'test m::split ... Warning: one' 'Warning: two' 'ok'
run_split split-ok || fail "an ok split from its test name by engine output was missed"
split_suite next-test-ok 'test m::split ... Warning: one' 'test m::other ... ok' 'ok'
run_split next-test-ok && fail "another test's ok was credited to a split name"
split_suite never-ok 'test m::split ... Warning: one' 'Warning: ok'
run_split never-ok && fail "a split name with no ok line passed"
split_suite ignored 'test m::split ... ignored' 'ok'
run_split ignored && fail "an ignored test was credited with a later ok"
# END split-ok cases

cat > "$tmp/registry.json" <<'JSON'
{
  "version": 1,
  "suites": {
    "self-pass": {
      "commands": ["cargo test --locked --bin neurostrata-mcp budget_verified_ok -- --test-threads=1"],
      "tests": ["retention::gate::tests::budget_verified_ok"],
      "thresholds": {"ignored": 0}
    },
    "self-wrong-name": {
      "commands": ["cargo test --locked --bin neurostrata-mcp budget_verified_ok -- --test-threads=1"],
      "tests": ["retention::gate::tests::not_a_real_test"],
      "thresholds": {"ignored": 0}
    },
    "self-zero-match": {
      "commands": ["cargo test --locked --bin neurostrata-mcp zzz_no_such_test -- --test-threads=1"],
      "tests": ["zzz_no_such_test"],
      "thresholds": {"ignored": 0}
    }
  }
}
JSON

EVAL_REGISTRY="$tmp/registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" --suite self-pass --receipt "$tmp/pass.json" >/dev/null
jq -e '.verdict == "PASS" and .failed == 0 and .ignored == 0' "$tmp/pass.json" >/dev/null

if EVAL_REGISTRY="$tmp/registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" self-wrong-name >/dev/null 2>&1; then
  fail "a renamed expectation passed"
fi
if EVAL_REGISTRY="$tmp/registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" self-zero-match >/dev/null 2>&1; then
  fail "a zero-match filter passed"
fi

EVAL_REGISTRY="$tmp/registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" self-pass --json "$tmp/stale.json" >/dev/null
jq -e '.verdict == "PASS"' "$tmp/stale.json" >/dev/null
if EVAL_REGISTRY="$tmp/registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" self-wrong-name --json "$tmp/stale.json" >/dev/null 2>&1; then
  fail "a renamed expectation passed with an output path"
fi
[ ! -e "$tmp/stale.json" ] || fail "a failed rerun left stale PASS evidence"

# Lightweight registry for path/lock regressions (no cargo work).
cat > "$tmp/path-registry.json" <<'JSON'
{
  "version": 1,
  "suites": {
    "quick-pass": {
      "commands": ["printf 'test t1 ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n'"],
      "tests": ["t1"],
      "thresholds": {"ignored": 0}
    },
    "quick-fail": {
      "commands": ["printf 'test t1 ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n'"],
      "tests": ["no_such_test"],
      "thresholds": {"ignored": 0}
    },
    "slow-pass": {
      "commands": ["sleep 3; printf 'test t1 ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n'"],
      "tests": ["t1"],
      "thresholds": {"ignored": 0}
    }
  }
}
JSON

# --json must not delete the registry used by the same run.
cp -f "$tmp/path-registry.json" "$tmp/protected-registry.json"
if EVAL_REGISTRY="$tmp/protected-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$tmp/protected-registry.json" >/dev/null 2>&1; then
  fail "--json colliding with the registry was accepted"
fi
jq -e . "$tmp/protected-registry.json" >/dev/null || fail "evaluation deleted its registry"

# Any existing repository input is protected, not just the named paths.
if EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$root/Cargo.toml" >/dev/null 2>&1; then
  fail "--json naming a repository input was accepted"
fi
[ -f "$root/Cargo.toml" ] || fail "evaluation deleted a repository input"

# A linked worktree's metadata lives outside the checkout's .git directory.
git clone -q --no-hardlinks "$root" "$tmp/clone" || fail "cannot clone fixture"
git -C "$tmp/clone" worktree add -q --detach "$tmp/linked" || fail "cannot add linked worktree"
external_git=$(git -C "$tmp/linked" rev-parse --absolute-git-dir)
cp -f "$external_git/HEAD" "$tmp/head.before"
if (cd "$tmp/linked" && EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$external_git/HEAD" >/dev/null 2>&1); then
  fail "--json naming the external git directory was accepted"
fi
cmp -s "$external_git/HEAD" "$tmp/head.before" || fail "external git metadata was modified"

# Raw --json symlinks are rejected before resolver fallback (review 4838325033).
tool_dir "$tmp/no-realpath" realpath
ln -s "$tmp/path-registry.json" "$tmp/registry-link.json"
printf '{"keep":true}\n' > "$tmp/symlink-target.json"
ln -s "$tmp/symlink-target.json" "$tmp/output-link.json"
if PATH="$tmp/no-realpath" EVAL_REGISTRY="$tmp/registry-link.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$tmp/output-link.json" >"$tmp/sym.out" 2>/dev/null; then
  fail "symlink --json output was accepted"
fi
jq -e '.keep == true' "$tmp/symlink-target.json" >/dev/null || fail "symlink output target was modified"
ln -s "$tmp/path-registry.json" "$tmp/output-registry-link.json"
if PATH="$tmp/no-realpath" EVAL_REGISTRY="$tmp/registry-link.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$tmp/output-registry-link.json" >/dev/null 2>&1; then
  fail "a symlink to the active registry was accepted as output"
fi
jq -e . "$tmp/path-registry.json" >/dev/null || fail "registry alias was deleted"

# A predictable lock name must not truncate a symlink target.
lock_key() { printf '%s' "$1" | cksum | awk '{print $1}'; }
evil_locks="$tmp/evil-locks"
mkdir -p "$evil_locks"
printf 'victim content\n' > "$tmp/lock-victim.txt"
ln -s "$tmp/lock-victim.txt" "$evil_locks/$(lock_key "$tmp/lockout.json").lock"
if EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_DIR="$evil_locks" \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$tmp/lockout.json" >/dev/null 2>&1; then
  fail "a symlink lock was accepted"
fi
[ "$(cat "$tmp/lock-victim.txt")" = "victim content" ] || fail "symlink lock truncated its target"

# flock wait must be bounded even when a holder stalls.
flock_locks="$tmp/flock-locks"
mkdir -p "$flock_locks"
flock -x "$flock_locks/$(lock_key "$tmp/flockout.json").lock" -c 'sleep 20' 2>/dev/null &
holder=$!
sleep 0.3
started=$(date +%s)
if REMEDIATION_EVAL_LOCK_TIMEOUT=2 EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_DIR="$flock_locks" \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$tmp/flockout.json" >/dev/null 2>&1; then
  fail "a contender acquired a held flock lock"
fi
[ "$(( $(date +%s) - started ))" -le 10 ] || fail "flock wait was not bounded"
kill "$holder" 2>/dev/null || true
wait "$holder" 2>/dev/null || true

# The mkdir fallback must reclaim a lock left by a dead owner.
tool_dir "$tmp/no-flock" flock
stale_locks="$tmp/stale-locks"
mkdir -p "$stale_locks"
stale_dir="$stale_locks/$(lock_key "$tmp/staleout.json").lock.d"
mkdir -p "$stale_dir"
printf '99999999\n' > "$stale_dir/owner"
PATH="$tmp/no-flock" EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_DIR="$stale_locks" \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$tmp/staleout.json" >/dev/null 2>&1 \
  || fail "stale mkdir lock was not reclaimed"
jq -e '.verdict == "PASS"' "$tmp/staleout.json" >/dev/null || fail "stale-lock run did not publish a verdict"
[ ! -d "$stale_dir" ] || fail "owned lock directory was not released"

# A timed-out contender must not remove the owner's mkdir lock.
shared_locks="$tmp/shared-locks"
mkdir -p "$shared_locks"
PATH="$tmp/no-flock" EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_DIR="$shared_locks" \
  bash "$root/scripts/remediation-eval.sh" slow-pass --json "$tmp/shared.json" >"$tmp/owner.out" 2>/dev/null &
owner_pid=$!
contender_dir="$shared_locks/$(lock_key "$tmp/shared.json").lock.d"
waited=0
until [ -d "$contender_dir" ]; do
  waited=$((waited + 1))
  [ "$waited" -gt 50 ] && fail "owner never acquired the mkdir lock"
  sleep 0.1
done
PATH="$tmp/no-flock" EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_TIMEOUT=1 REMEDIATION_EVAL_LOCK_DIR="$shared_locks" \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$tmp/shared.json" >"$tmp/contender.out" 2>/dev/null &
contender_pid=$!
sleep 0.3
kill -TERM "$contender_pid" 2>/dev/null || true
wait "$contender_pid" 2>/dev/null || true
[ -d "$contender_dir" ] || fail "a contender removed the owner's lock"
wait "$owner_pid" || fail "owner run failed"
[ ! -d "$contender_dir" ] || fail "owner did not release its lock"

# Concurrent runs on one output path must not publish another run's verdict.
EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_DIR="$shared_locks" \
  bash "$root/scripts/remediation-eval.sh" quick-fail --json "$tmp/race.json" >"$tmp/fail.out" 2>/dev/null &
fail_pid=$!
EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_DIR="$shared_locks" \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$tmp/race.json" >"$tmp/pass.out" 2>/dev/null &
pass_pid=$!
if wait "$fail_pid"; then fail "concurrent renamed expectation passed"; fi
wait "$pass_pid" || fail "concurrent passing run failed"
fail_id=$(sed -n 's/^run_id=//p' "$tmp/fail.out" | head -1)
pass_id=$(sed -n 's/^run_id=//p' "$tmp/pass.out" | head -1)
[ -n "$fail_id" ] || fail "failing run did not emit a run id"
[ -n "$pass_id" ] || fail "passing run did not emit a run id"
grep -q '"verdict":"PASS"' "$tmp/fail.out" && fail "the failing run published a PASS verdict"
if [ -e "$tmp/race.json" ]; then
  jq -e --arg pass "$pass_id" --arg fail "$fail_id" \
    '.verdict == "PASS" and .run_id == $pass and .run_id != $fail' "$tmp/race.json" >/dev/null \
    || fail "a stale or foreign verdict was left at the shared output path"
fi

# One run observes one revision: the gate reads the commit the runner pinned.
jq -n --arg cmd 'test "$TRACKED_UPGRADES_COMMIT" = "$(git rev-parse HEAD)" && printf "test revision ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n"' \
  '{version:1,suites:{revision:{commands:[$cmd],tests:["revision"],thresholds:{ignored:0}}}}' \
  > "$tmp/revision-registry.json"
EVAL_REGISTRY="$tmp/revision-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" revision >/dev/null 2>&1 \
  || fail "the gate was not pinned to the runner's revision"

# A HEAD change during the run invalidates the verdict.
jq -n --arg cmd 'git -c core.hooksPath=/dev/null -c user.name=t -c user.email=t@t commit -q --allow-empty -m moved && printf "test revision ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n"' \
  '{version:1,suites:{moving:{commands:[$cmd],tests:["revision"],thresholds:{ignored:0}}}}' \
  > "$tmp/moving-registry.json"
if (cd "$tmp/clone" && EVAL_REGISTRY="$tmp/moving-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" moving >/dev/null 2>&1); then
  fail "a run that changed HEAD still published a verdict"
fi

# F1: a linked worktree's shared common git directory is protected too, not
# just the per-worktree git directory. Fresh fixture, built last so that
# corrupting its common HEAD cannot pollute earlier fixtures.
git clone -q --no-hardlinks "$root" "$tmp/f1-clone" || fail "cannot clone F1 fixture"
git -C "$tmp/f1-clone" worktree add -q --detach "$tmp/f1-linked" || fail "cannot add F1 linked worktree"
f1_common=$(git -C "$tmp/f1-linked" rev-parse --git-common-dir)
case $f1_common in
  /*) ;;
  *) f1_common="$tmp/f1-linked/$f1_common" ;;
esac
cp -f "$f1_common/HEAD" "$tmp/f1-head.before"
f1_status=0
(cd "$tmp/f1-linked" && EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$f1_common/HEAD" >/dev/null 2>&1) || f1_status=$?
[ "$f1_status" -eq 2 ] || fail "F1: --json naming the common git directory was not refused (exit $f1_status)"
cmp -s "$f1_common/HEAD" "$tmp/f1-head.before" || fail "F1: common git HEAD was modified"

# F2: a tracked edit made during the run must discard the verdict, even
# though HEAD never moves. Dedicated fixture repo with a clean tree.
f2_repo="$tmp/f2-repo"
mkdir -p "$f2_repo"
git -C "$f2_repo" init -q
printf 'tracked\n' > "$f2_repo/tracked.txt"
git -C "$f2_repo" add tracked.txt
git -C "$f2_repo" -c user.name=t -c user.email=t@t commit -q -m init
cat > "$tmp/f2-registry.json" <<'JSON'
{
  "version": 1,
  "suites": {
    "clean-pass": {
      "commands": ["printf 'test t1 ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n'"],
      "tests": ["t1"],
      "thresholds": {"ignored": 0}
    },
    "dirtying-pass": {
      "commands": ["printf 'dirty\\n' >> tracked.txt && printf 'test t1 ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n'"],
      "tests": ["t1"],
      "thresholds": {"ignored": 0}
    }
  }
}
JSON
# Positive control: the same fixture runs a clean suite successfully with
# no EVAL_ALLOW_DIRTY, so the only variable below is the mid-run edit.
(cd "$f2_repo" && EVAL_REGISTRY="$tmp/f2-registry.json" \
  bash "$root/scripts/remediation-eval.sh" clean-pass --json "$tmp/f2-clean.json" >/dev/null 2>&1) \
  || fail "F2: clean fixture run failed"
jq -e '.verdict == "PASS"' "$tmp/f2-clean.json" >/dev/null || fail "F2: clean fixture run did not publish a PASS verdict"
f2_status=0
(cd "$f2_repo" && EVAL_REGISTRY="$tmp/f2-registry.json" \
  bash "$root/scripts/remediation-eval.sh" dirtying-pass --json "$tmp/f2-dirty.json" >/dev/null 2>&1) || f2_status=$?
[ "$f2_status" -eq 1 ] || fail "F2: a mid-run tracked edit did not discard the verdict (exit $f2_status)"
[ ! -e "$tmp/f2-dirty.json" ] || fail "F2: a verdict file was published despite the mid-run edit"

# F3: two contenders reclaiming the same stale mkdir lock must not both
# acquire it. Contender B's rm sleeps 1s when removing exactly the lock
# owner file, parking B inside the reclaim window; A starts 0.2s later on
# a normal no-flock PATH. The suite records entry/exit in a marker file.
tool_dir "$tmp/f3-a" flock
tool_dir "$tmp/f3-b" flock
f3_locks="$tmp/f3-locks"
mkdir -p "$f3_locks"
f3_out="$tmp/f3-race.json"
f3_stale_dir="$f3_locks/$(lock_key "$f3_out").lock.d"
mkdir -p "$f3_stale_dir"
printf '99999999\n' > "$f3_stale_dir/owner"
f3_real_rm=$(command -v rm)
rm -f "$tmp/f3-b/rm"
cat > "$tmp/f3-b/rm" <<EOF
#!/usr/bin/env bash
for arg in "\$@"; do
  if [ "\$arg" = "$f3_stale_dir/owner" ]; then sleep 1; fi
done
exec $f3_real_rm "\$@"
EOF
chmod +x "$tmp/f3-b/rm"
f3_cmd="printf 'enter\\n' >> \"$tmp/f3-marker.txt\"; sleep 2; printf 'exit\\n' >> \"$tmp/f3-marker.txt\"; printf 'test t1 ... ok\\ntest result: ok. 1 passed; 0 failed; 0 ignored\\n'"
jq -n --arg cmd "$f3_cmd" \
  '{version:1,suites:{"marker-pass":{commands:[$cmd],tests:["t1"],thresholds:{ignored:0}}}}' \
  > "$tmp/f3-registry.json"
: > "$tmp/f3-marker.txt"
PATH="$tmp/f3-b" EVAL_REGISTRY="$tmp/f3-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_DIR="$f3_locks" \
  bash "$root/scripts/remediation-eval.sh" marker-pass --json "$f3_out" >"$tmp/f3-b.out" 2>/dev/null &
f3_b_pid=$!
sleep 0.2
PATH="$tmp/f3-a" EVAL_REGISTRY="$tmp/f3-registry.json" EVAL_ALLOW_DIRTY=1 \
  REMEDIATION_EVAL_LOCK_DIR="$f3_locks" \
  bash "$root/scripts/remediation-eval.sh" marker-pass --json "$f3_out" >"$tmp/f3-a.out" 2>/dev/null &
f3_a_pid=$!
f3_b_status=0; wait "$f3_b_pid" || f3_b_status=$?
f3_a_status=0; wait "$f3_a_pid" || f3_a_status=$?
[ "$f3_b_status" -eq 0 ] || fail "F3: contender B failed (exit $f3_b_status)"
[ "$f3_a_status" -eq 0 ] || fail "F3: contender A failed (exit $f3_a_status)"
printf 'enter\nexit\nenter\nexit\n' > "$tmp/f3-marker.expected"
cmp -s "$tmp/f3-marker.txt" "$tmp/f3-marker.expected" \
  || fail "F3: contenders were not serialized (marker: $(tr '\n' ',' < "$tmp/f3-marker.txt"))"
f3_a_id=$(sed -n 's/^run_id=//p' "$tmp/f3-a.out" | head -1)
f3_b_id=$(sed -n 's/^run_id=//p' "$tmp/f3-b.out" | head -1)
jq -e --arg a "$f3_a_id" --arg b "$f3_b_id" \
  '.verdict == "PASS" and (.run_id == $a or .run_id == $b)' "$f3_out" >/dev/null \
  || fail "F3: published verdict is not one coherent run"

# R1: a file with the field types but missing the schema marker inside the
# repository root is NOT recognized as a valid receipt, so reruns to that path
# are rejected and the original file is preserved.
r1_dir=$(mktemp -d "$root/.r1-test.XXXXXX")
r1_out="$r1_dir/r1-fake.json"
printf '{"run_id":"r1","suite":"x","verdict":"PASS","commit":"abc","expected":[],"passed":1,"failed":0,"ignored":0,"thresholds":{}}\n' > "$r1_out"
if EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$r1_out" >/dev/null 2>&1; then
  fail "R1: file without schema marker was accepted as own receipt"
fi
[ -f "$r1_out" ] || fail "R1: original file was deleted"
# Content unchanged: still has no schema marker
jq -e '.schema == "remediation-eval-receipt"' "$r1_out" >/dev/null \
  && fail "R1: file was overwritten despite missing schema marker"
rm -rf "$r1_dir"

# R2: a failed rerun removes the prior receipt (#491: the post-lock removal
# means no stale PASS evidence survives a run that failed). Write a valid
# receipt with schema marker inside the repo root, then fail a rerun
# targeting it. The prior receipt must be gone afterwards.
r2_dir=$(mktemp -d "$root/.r2-test.XXXXXX")
r2_out="$r2_dir/r2-valid.json"
printf '{"run_id":"r2-orig","suite":"x","verdict":"PASS","commit":"abc","expected":[],"passed":1,"failed":0,"ignored":0,"thresholds":{},"schema":"remediation-eval-receipt"}\n' > "$r2_out"
if EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-fail --json "$r2_out" >/dev/null 2>&1; then
  fail "R2: failing rerun unexpectedly passed"
fi
[ ! -e "$r2_out" ] || fail "R2: prior receipt survived a failed rerun (stale PASS evidence)"
rm -rf "$r2_dir"

# R3: overlapping prefetch dedup - shared ownership tracked separately from
# delivered snippets. This is exercised via the TypeScript plugin; here we
# verify the CLI emits the schema marker in its receipts.
r3_out="$tmp/r3.json"
EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$r3_out" >/dev/null
jq -e '.schema == "remediation-eval-receipt"' "$r3_out" >/dev/null \
  || fail "R3: CLI receipt missing schema marker"

# R4: a pre-marker (legacy) receipt -- the nine fields the pre-marker writer
# emitted, no schema marker -- is refused, but the refusal names the one-time
# manual step; after deleting it, consecutive reruns to the same path succeed
# (F4: #491's own reproduction must not fail once per existing receipt with
# no explanation).
r4_dir=$(mktemp -d "$root/.r4-test.XXXXXX")
r4_out="$r4_dir/r4-legacy.json"
printf '{"suite":"quick-pass","commit":"abc","run_id":"legacy-1","passed":1,"failed":0,"ignored":0,"expected":["t1"],"thresholds":{"ignored":0},"verdict":"PASS"}\n' > "$r4_out"
if EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$r4_out" >/dev/null 2>"$tmp/r4.err"; then
  fail "R4: pre-marker receipt was accepted"
fi
case "$(cat "$tmp/r4.err")" in
  *"pre-marker receipt"*) ;;
  *) fail "R4: refusal did not name the pre-marker step: $(cat "$tmp/r4.err")" ;;
esac
[ -f "$r4_out" ] || fail "R4: refused legacy receipt was deleted"
rm -f -- "$r4_out"
EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$r4_out" >/dev/null \
  || fail "R4: first run after deleting the legacy receipt failed"
EVAL_REGISTRY="$tmp/path-registry.json" EVAL_ALLOW_DIRTY=1 \
  bash "$root/scripts/remediation-eval.sh" quick-pass --json "$r4_out" >/dev/null \
  || fail "R4: second consecutive run to the same path failed"
rm -rf "$r4_dir"

# R5: a tracked file that carries the schema marker and all receipt fields is
# STILL rejected before any post-lock deletion, so a rerun can never delete a
# tracked file or dirty the worktree.
printf '{"run_id":"r5-tracked","suite":"x","verdict":"PASS","commit":"abc","expected":[],"passed":1,"failed":0,"ignored":0,"thresholds":{},"schema":"remediation-eval-receipt"}\n' > "$f2_repo/tracked-receipt.json"
git -C "$f2_repo" add tracked-receipt.json
git -C "$f2_repo" -c user.name=t -c user.email=t@t commit -q -m "add tracked receipt"
r5_status=0
(cd "$f2_repo" && EVAL_REGISTRY="$tmp/f2-registry.json" \
  bash "$root/scripts/remediation-eval.sh" clean-pass --json "$f2_repo/tracked-receipt.json" >/dev/null 2>&1) || r5_status=$?
[ "$r5_status" -eq 2 ] || fail "R5: tracked receipt file was not refused (exit $r5_status)"
[ -f "$f2_repo/tracked-receipt.json" ] || fail "R5: tracked receipt file was deleted"

# libtest must apply filters, --exact and --skip to --list, or --check-names
# would credit a test its command never runs.
list_case() {
  local label=$1 want=$2 args=$3 status=0
  name_registry "$tmp/real-$label.json" "$(jq -n --arg c "cargo test --locked --bin neurostrata-mcp $args" \
    '{commands:[$c], tests:["retention::gate::tests::budget_verified_ok"]}')"
  check_names "$tmp/real-$label.json" || status=$?
  [ "$status" -eq "$want" ] || fail "check-names real $label: exit $status, want $want: $(cat "$tmp/names.out")"
}
list_case filter 0 'budget_verified_ok -- --test-threads=1'
list_case mistyped 1 'budget_verified_okk -- --test-threads=1'
list_case exact 0 'retention::gate::tests::budget_verified_ok -- --exact --test-threads=1'
list_case exact-partial 1 'budget_verified_ok -- --exact --test-threads=1'
list_case skipped 1 'budget_verified -- --skip budget_verified_ok --test-threads=1'

# --check-names must resolve each (kind, target) executable once via cargo
# --no-run --message-format=json and pass filters/--exact/--skip straight to it.
fake_cargo_dir="$tmp/fake-cargo"
mkdir -p "$fake_cargo_dir"
fake_exe="$tmp/fake-test-bin.sh"
cat > "$fake_exe" <<'SH'
#!/usr/bin/env bash
set -eu
exact=0
ignored=0
skip=""
filters=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    --list|--test-threads=*) shift ;;
    --exact) exact=1; shift ;;
    --ignored) ignored=1; shift ;;
    --skip) skip=${2:-}; shift 2 ;;
    *) filters+=("$1"); shift ;;
  esac
done
[ "$ignored" -eq 0 ] && all=("m::alpha" "m::beta") || all=()
for t in ${all[@]+"${all[@]}"}; do
  [ -n "$skip" ] && [[ "$t" == *"$skip"* ]] && continue
  keep=1
  if [ "${#filters[@]}" -gt 0 ]; then
    keep=0
    for f in "${filters[@]}"; do
      if [ "$exact" -eq 1 ]; then
        [ "$t" = "$f" ] && keep=1
      else
        [[ "$t" == *"$f"* ]] && keep=1
      fi
    done
  fi
  [ "$keep" -eq 1 ] && printf '%s: test\n' "$t"
done
printf '\n0 tests, 0 benchmarks\n'
SH
chmod +x "$fake_exe"
cat > "$fake_cargo_dir/cargo" <<SH
#!/usr/bin/env bash
set -eu
printf '%s\n' "\$*" >> "$tmp/fake-cargo.log"
kind=""
target=""
prev=""
for tok in "\$@"; do
  if [ "\$prev" = "--bin" ]; then kind="bin"; target=\$tok
  elif [ "\$prev" = "--test" ]; then kind="test"; target=\$tok
  fi
  prev=\$tok
done
if [ "\$target" = "missing_bin" ]; then
  echo "error: no bin target named missing_bin" >&2
  exit 101
fi
if [ "\$target" = "no_exe_bin" ]; then
  printf '{"reason":"compiler-artifact","target":{"name":"other","kind":["bin"]},"executable":"/nope"}\n'
  exit 0
fi
printf '{"reason":"compiler-artifact","target":{"name":"%s","kind":["%s"]},"executable":"%s"}\n' "\$target" "\$kind" "$fake_exe"
SH
chmod +x "$fake_cargo_dir/cargo"
: > "$tmp/fake-cargo.log"
jq -n '{version:1,suites:{
  s1:{commands:["cargo test --locked --bin demo m::alpha -- --exact --test-threads=1","cargo test --locked --bin demo m:: -- --skip m::alpha --test-threads=1"],tests:["m::alpha","m::beta"]},
  s2:{commands:["cargo test --locked --bin demo m::beta -- --test-threads=1"],tests:["m::beta"]}
}}' > "$tmp/cache-registry.json"
PATH="$fake_cargo_dir:$PATH" EVAL_REGISTRY="$tmp/cache-registry.json" \
  bash "$root/scripts/remediation-eval.sh" --check-names >"$tmp/cache.out" 2>&1 \
  || fail "cached check-names failed: $(cat "$tmp/cache.out")"
cargo_calls=$(wc -l < "$tmp/fake-cargo.log" | tr -d ' ')
[ "$cargo_calls" -eq 1 ] || fail "cached check-names invoked cargo $cargo_calls times, want 1: $(cat "$tmp/fake-cargo.log")"

jq -n '{version:1,suites:{bad:{commands:["cargo test --locked --bin missing_bin"],tests:["m::alpha"]}}}' > "$tmp/cache-missing.json"
if PATH="$fake_cargo_dir:$PATH" EVAL_REGISTRY="$tmp/cache-missing.json" \
  bash "$root/scripts/remediation-eval.sh" --check-names >"$tmp/cache-missing.out" 2>&1; then
  fail "cached check-names passed when cargo failed for missing_bin"
fi
jq -n '{version:1,suites:{bad:{commands:["cargo test --locked --bin no_exe_bin"],tests:["m::alpha"]}}}' > "$tmp/cache-noexe.json"
if PATH="$fake_cargo_dir:$PATH" EVAL_REGISTRY="$tmp/cache-noexe.json" \
  bash "$root/scripts/remediation-eval.sh" --check-names >"$tmp/cache-noexe.out" 2>&1; then
  fail "cached check-names passed when no matching executable was emitted"
fi

echo "remediation-eval self-test: PASS"
