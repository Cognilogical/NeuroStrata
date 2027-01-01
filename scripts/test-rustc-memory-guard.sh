#!/usr/bin/env bash
# Tests for scripts/rustc-memory-guard.sh
# Verifies the semaphore wrapper limits concurrent rustc processes to 2.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WRAPPER_PATH="$REPO_ROOT/scripts/rustc-memory-guard.sh"

TESTS_RUN=0; TESTS_PASSED=0; TESTS_FAILED=0

fail() { echo "FAIL: $1" >&2; TESTS_FAILED=$((TESTS_FAILED + 1)); }
pass() { echo "PASS: $1"; TESTS_PASSED=$((TESTS_PASSED + 1)); }
run_test() { local name="$1"; shift; TESTS_RUN=$((TESTS_RUN + 1)); echo "--- Test: $name ---"; if "$@"; then pass "$name"; else fail "$name"; fi; }

# Test 1: empty invocation fails and creates no compiler marker
test_empty_invocation_fails() {
    local tmpdir lockdir fakec out exit_code
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "fake compiler invoked" >&2
exit 0
EOF
    chmod +x "$fakec"
    set +e
    out=$(NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" 2>&1)
    exit_code=$?
    set -e
    [ "$exit_code" -ne 0 ] || { echo "Expected nonzero exit for empty invocation, got $exit_code"; echo "$out"; rm -rf "$tmpdir"; return 1; }
    if [ -e "$lockdir/slot-1" ] || [ -e "$lockdir/slot-2" ]; then
        echo "Lock file created on empty invocation"; rm -rf "$tmpdir"; return 1
    fi
    rm -rf "$tmpdir"
    return 0
}

# Test 2: one argument containing spaces arrives as one argument, and fake exit 42 becomes wrapper exit 42
test_argument_preservation_and_exit_code() {
    local tmpdir lockdir fakec log out exit_code args count
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    log="$tmpdir/invocations.log"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "$1" >> "$FAKE_LOG"
exit 42
EOF
    chmod +x "$fakec"
    set +e
    FAKE_LOG="$log" NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" "single argument with spaces" >/dev/null 2>&1
    exit_code=$?
    set -e
    [ "$exit_code" -eq 42 ] || { echo "Expected exit 42, got $exit_code"; rm -rf "$tmpdir"; return 1; }
    args=$(cat "$log")
    [[ "$args" == *"single argument with spaces"* ]] || { echo "Argument with spaces not preserved: $args"; rm -rf "$tmpdir"; return 1; }
    count=$(wc -l < "$log")
    [ "$count" -eq 1 ] || { echo "Expected 1 invocation, got $count"; cat "$log"; rm -rf "$tmpdir"; return 1; }
    rm -rf "$tmpdir"
    return 0
}

# Test 3: three concurrent 2-second fake compilations report maximum active count 2
test_concurrent_limit_two() {
    local tmpdir lockdir fakec active_log max_active current line pid1 pid2 pid3 start_count end_count
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    active_log="$tmpdir/active.log"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<EOF
#!/usr/bin/env bash
echo "\$\$ START" >> "$active_log"
sleep 2
echo "\$\$ END" >> "$active_log"
exit 0
EOF
    chmod +x "$fakec"
    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" &
    pid1=$!
    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" &
    pid2=$!
    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" &
    pid3=$!

    wait "$pid1" "$pid2" "$pid3"

    start_count=$(grep -c 'START' "$active_log")
    end_count=$(grep -c 'END' "$active_log")
    max_active=0
    current=0
    while IFS= read -r line; do
        if [[ "$line" == *" START" ]]; then
            current=$((current + 1))
            [ "$current" -gt "$max_active" ] && max_active=$current
        elif [[ "$line" == *" END" ]]; then
            current=$((current - 1))
        fi
    done < "$active_log"

    [ "$start_count" -eq 3 ] || { echo "Expected 3 START lines, got $start_count"; cat "$active_log"; rm -rf "$tmpdir"; return 1; }
    [ "$end_count" -eq 3 ] || { echo "Expected 3 END lines, got $end_count"; cat "$active_log"; rm -rf "$tmpdir"; return 1; }
    [ "$max_active" -eq 2 ] || { echo "Expected max active 2, got $max_active"; cat "$active_log"; rm -rf "$tmpdir"; return 1; }
    rm -rf "$tmpdir"
    return 0
}

# Test 4: terminate both wrappers holding slots; prove both slots reacquire cleanly
test_termination_releases_both_slots() {
    local tmpdir lockdir fifo1 fifo2 w1 w2 w3 w4
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    fifo1="$tmpdir/ready1"; fifo2="$tmpdir/ready2"
    mkfifo "$fifo1" "$fifo2"
    fakec="$tmpdir/fake-rustc"

    # one generic fake compiler: readiness via READY_FIFO, child pid via CHILD_PID_FILE
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "$$" > "$CHILD_PID_FILE"
echo ready > "$READY_FIFO"
sleep 60
EOF
    chmod +x "$fakec"

    # holder 1
    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" READY_FIFO="$fifo1" CHILD_PID_FILE="$tmpdir/child1.pid" bash "$WRAPPER_PATH" "$fakec" &
    w1=$!

    # holder 2
    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" READY_FIFO="$fifo2" CHILD_PID_FILE="$tmpdir/child2.pid" bash "$WRAPPER_PATH" "$fakec" &
    w2=$!

    # wait for readiness
    timeout 10 cat "$fifo1" >/dev/null
    timeout 10 cat "$fifo2" >/dev/null

    # kill both wrappers
    kill -TERM "$w1" "$w2" 2>/dev/null || true
    wait "$w1" "$w2" 2>/dev/null || true

    # verify children stopped
    if kill -0 "$(cat "$tmpdir/child1.pid")" 2>/dev/null; then
        echo "Child 1 still running"
        rm -rf "$tmpdir"
        return 1
    fi
    if kill -0 "$(cat "$tmpdir/child2.pid")" 2>/dev/null; then
        echo "Child 2 still running"
        rm -rf "$tmpdir"
        return 1
    fi

    # reacquire both slots with bounded timeout
    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" READY_FIFO="$fifo1" CHILD_PID_FILE="$tmpdir/child3.pid" bash "$WRAPPER_PATH" "$fakec" &
    w3=$!
    timeout 5 cat "$fifo1" >/dev/null

    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" READY_FIFO="$fifo2" CHILD_PID_FILE="$tmpdir/child4.pid" bash "$WRAPPER_PATH" "$fakec" &
    w4=$!
    timeout 5 cat "$fifo2" >/dev/null

    # terminate temporary holders cleanly
    kill -TERM "$w3" "$w4" 2>/dev/null || true
    wait "$w3" 2>/dev/null || true
    wait "$w4" 2>/dev/null || true

    # clean up
    rm -rf "$tmpdir"
    return 0
}

# Test 5: missing flock fails closed instead of looping or invoking the fake compiler
test_missing_flock_and_python_fails_closed() {
    local tmpdir lockdir fakec out exit_code timeout_bin
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "fake compiler invoked" >&2
exit 0
EOF
    chmod +x "$fakec"
    timeout_bin="$(command -v timeout)"
    set +e
    out=$(PATH="" "$timeout_bin" 10 /bin/bash "$WRAPPER_PATH" "$fakec" 2>&1)
    exit_code=$?
    set -e
    [ "$exit_code" -ne 0 ] || { echo "Expected nonzero exit when flock/setsid and python3 are missing, got $exit_code"; echo "$out"; rm -rf "$tmpdir"; return 1; }
    [ "$exit_code" -ne 124 ] || { echo "Wrapper looped on missing flock/setsid until timeout (124)"; rm -rf "$tmpdir"; return 1; }
    [[ "$out" == *"flock or setsid is unavailable and python3 is missing"* ]] || { echo "Diagnostic did not name both missing tools: $out"; rm -rf "$tmpdir"; return 1; }
    [[ "$out" != *"fake compiler invoked"* ]] || { echo "Fake compiler was invoked despite missing flock"; rm -rf "$tmpdir"; return 1; }
    rm -rf "$tmpdir"
    return 0
}

# Test 6: an unusable lock directory fails closed rather than invoking the fake compiler
test_unusable_lock_dir_fails_closed() {
    local tmpdir lockdir fakec out exit_code
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    echo "not a dir" > "$lockdir"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "fake compiler invoked" >&2
exit 0
EOF
    chmod +x "$fakec"

    set +e
    out=$(NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" 2>&1)
    exit_code=$?
    set -e
    [ "$exit_code" -ne 0 ] || { echo "Expected nonzero exit for unusable lock dir, got $exit_code"; echo "$out"; rm -rf "$tmpdir"; return 1; }
    [[ "$out" != *"fake compiler invoked"* ]] || { echo "Fake compiler was invoked despite bad lock dir"; rm -rf "$tmpdir"; return 1; }
    rm -rf "$tmpdir"
    return 0
}

# Test 7: the committed Cargo config enables the two-job bound and semaphore
# wrapper for every checkout (stable Cargo has no `cargo config get`; assert the
# committed text directly, plus the config-relative wrapper path).
test_cargo_config_sets_two_jobs_and_wrapper() {
    local config="$REPO_ROOT/.cargo/config.toml"
    local build_section wrapper
    [ -f "$config" ] || { echo "Missing $config"; return 1; }

    # Extract the [build] table (lines up to the next [table] header).
    build_section=$(awk '
        /^[[:space:]]*\[build\][[:space:]]*$/ { in_build = 1; next }
        /^[[:space:]]*\[/ { in_build = 0; next }
        in_build { print }
    ' "$config")
    [ -n "$build_section" ] || { echo "No [build] table in $config"; return 1; }

    printf '%s\n' "$build_section" | grep -Eq '^[[:space:]]*jobs[[:space:]]*=[[:space:]]*2[[:space:]]*(#.*)?$' \
        || { echo "build.jobs is not 2 in $config"; return 1; }
    printf '%s\n' "$build_section" | grep -Eq '^[[:space:]]*rustc-wrapper[[:space:]]*=[[:space:]]*"scripts/rustc-memory-guard.sh"[[:space:]]*(#.*)?$' \
        || { echo "build.rustc-wrapper is not scripts/rustc-memory-guard.sh in $config"; return 1; }

    # Cargo resolves config-relative paths against the parent of .cargo/, which
    # is the repository root, so the wrapper must exist and be executable there.
    wrapper="$REPO_ROOT/scripts/rustc-memory-guard.sh"
    [ -x "$wrapper" ] || { echo "Wrapper is not executable at $wrapper"; return 1; }

    return 0
}

# Parse workflow step blocks (any indentation) and verify that every step containing
# RUSTC_WRAPPER= either carries the exact non-Linux matrix condition or runs inside
# a job whose literal runs-on: is macos-* or windows-*. Require at least one valid
# step per workflow.
validate_wrapper_step() {
    local block="$1" job_runs_on="$2"
    if [[ "$block" == *"if: startsWith(matrix.os, 'windows') || startsWith(matrix.os, 'macos')"* ]]; then
        return 0
    fi
    if [[ "$job_runs_on" =~ ^(macos|windows)-[A-Za-z0-9._-]+$ ]]; then
        return 0
    fi
    echo "ERROR: step with RUSTC_WRAPPER missing non-Linux condition (runs-on: ${job_runs_on:-<unset>})" >&2
    return 1
}

check_workflow_steps() {
    local workflow="$1"
    local block="" in_block=0 found=0 job_runs_on="" line raw_runs
    while IFS= read -r line || [[ -n "$line" ]]; do
        if [[ "$line" =~ ^\ \ [a-zA-Z0-9_-]+:[[:space:]]*$ ]]; then
            if (( in_block )) && [[ "$block" == *"RUSTC_WRAPPER="* ]]; then
                validate_wrapper_step "$block" "$job_runs_on" || return 1
                found=1
            fi
            in_block=0
            block=""
            job_runs_on=""
            continue
        fi
        if (( ! in_block )) && [[ "$line" =~ ^[[:space:]]{4}runs-on:[[:space:]]*(.+)$ ]]; then
            raw_runs="${BASH_REMATCH[1]}"
            raw_runs="${raw_runs%%#*}"
            raw_runs="${raw_runs#"${raw_runs%%[![:space:]]*}"}"
            raw_runs="${raw_runs%"${raw_runs##*[![:space:]]}"}"
            raw_runs="${raw_runs#\'}"
            raw_runs="${raw_runs%\'}"
            raw_runs="${raw_runs#\"}"
            raw_runs="${raw_runs%\"}"
            job_runs_on="$raw_runs"
            continue
        fi
        if [[ "$line" =~ ^[[:space:]]*-[[:space:]]+name: ]]; then
            if (( in_block )) && [[ "$block" == *"RUSTC_WRAPPER="* ]]; then
                validate_wrapper_step "$block" "$job_runs_on" || return 1
                found=1
            fi
            in_block=1
            block="$line"
        elif (( in_block )); then
            block+=$'\n'"$line"
        fi
    done < "$workflow"

    if (( in_block )) && [[ "$block" == *"RUSTC_WRAPPER="* ]]; then
        validate_wrapper_step "$block" "$job_runs_on" || return 1
        found=1
    fi

    if (( ! found )); then
        echo "ERROR: no step with both RUSTC_WRAPPER= and non-Linux condition" >&2
        return 1
    fi

    return 0
}

# Test 8: Windows override step present in all 3 matrix workflows, and build.ps1 overrides the wrapper
test_windows_override_in_workflows_and_buildps1() {
    local workflow file line_override line_build buildps1
    local workflows=(ci.yml nightly.yml release.yml)
    for file in "${workflows[@]}"; do
        workflow="$REPO_ROOT/.github/workflows/$file"
        [ -f "$workflow" ] || { echo "Missing $workflow"; return 1; }
        check_workflow_steps "$workflow" || { echo "$file failed step check"; return 1; }

        line_override=$(grep -n 'RUSTC_WRAPPER=' "$workflow" | head -1 | cut -d: -f1)
        line_build=$(grep -n 'cargo build' "$workflow" | head -1 | cut -d: -f1)
        [ -n "$line_override" ] && [ -n "$line_build" ] || { echo "$file missing override or build line"; return 1; }
        [ "$line_override" -lt "$line_build" ] || { echo "$file: RUSTC_WRAPPER= not before cargo build"; return 1; }
    done

    # Negative proof: separated step and condition must be rejected.
    local tmp_wf
    tmp_wf=$(mktemp -p /var/tmp ns-wrapper-wf.XXXXXX.yml)
    cat > "$tmp_wf" <<'EOF'
- name: Set wrapper
  run: echo "RUSTC_WRAPPER=foo" >> $GITHUB_ENV
- name: Windows only
  if: startsWith(matrix.os, 'windows')
  run: echo windows
EOF
    if check_workflow_steps "$tmp_wf"; then
        rm -f "$tmp_wf"
        echo "Negative proof failed: parser accepted separated steps" >&2
        return 1
    fi

    # Negative proof: ubuntu-latest job with unconditioned RUSTC_WRAPPER= must be rejected.
    cat > "$tmp_wf" <<'EOF'
jobs:
  linux-bad:
    runs-on: ubuntu-latest
    steps:
      - name: Set wrapper
        run: echo "RUSTC_WRAPPER=" >> "$GITHUB_ENV"
EOF
    if check_workflow_steps "$tmp_wf"; then
        rm -f "$tmp_wf"
        echo "Negative proof failed: parser accepted ubuntu-latest unconditioned RUSTC_WRAPPER=" >&2
        return 1
    fi

    # Negative proof: matrix job with unconditioned RUSTC_WRAPPER= must be rejected.
    cat > "$tmp_wf" <<'EOF'
jobs:
  matrix-bad:
    runs-on: ${{ matrix.os }}
    steps:
      - name: Set wrapper
        run: echo "RUSTC_WRAPPER=" >> "$GITHUB_ENV"
EOF
    if check_workflow_steps "$tmp_wf"; then
        rm -f "$tmp_wf"
        echo "Negative proof failed: parser accepted matrix unconditioned RUSTC_WRAPPER=" >&2
        return 1
    fi

    # Positive proof: dedicated macos-15 job may disable RUSTC_WRAPPER= without a matrix if.
    cat > "$tmp_wf" <<'EOF'
jobs:
  macos-watcher:
    runs-on: macos-15
    steps:
      - name: Set wrapper
        run: echo "RUSTC_WRAPPER=" >> "$GITHUB_ENV"
EOF
    if ! check_workflow_steps "$tmp_wf"; then
        rm -f "$tmp_wf"
        echo "Positive proof failed: parser rejected macos-15 RUSTC_WRAPPER=" >&2
        return 1
    fi
    rm -f "$tmp_wf"

    buildps1="$REPO_ROOT/scripts/build.ps1"
    [ -f "$buildps1" ] || { echo "Missing $buildps1"; return 1; }
    # An empty $env:RUSTC_WRAPPER is deleted in Windows PowerShell 5.1, so the
    # cargo call itself must override the config wrapper.
    grep -q "& \$cargo --config \"build.rustc-wrapper=''\" @cargoArgList" "$buildps1" \
        || { echo "build.ps1: cargo call does not override build.rustc-wrapper"; return 1; }
    grep -q 'Remove-Item Env:RUSTC_WRAPPER' "$buildps1" \
        || { echo "build.ps1: an inherited RUSTC_WRAPPER outranks --config"; return 1; }
    if grep -q "\$env:RUSTC_WRAPPER = ''" "$buildps1"; then
        echo "build.ps1: an empty \$env:RUSTC_WRAPPER does not survive in PowerShell 5.1"; return 1
    fi

    return 0
}

# Test: configured slots=3 allows three concurrent rustc processes
test_configured_slots_three_allows_three() {
    local tmpdir lockdir fakec active_log max_active current line pid1 pid2 pid3 pid4
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    active_log="$tmpdir/active.log"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<EOF
#!/usr/bin/env bash
echo "\$\$ START" >> "$active_log"
sleep 2
echo "\$\$ END" >> "$active_log"
exit 0
EOF
    chmod +x "$fakec"
    NEUROSTRATA_RUSTC_SLOTS=3 NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" & pid1=$!
    NEUROSTRATA_RUSTC_SLOTS=3 NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" & pid2=$!
    NEUROSTRATA_RUSTC_SLOTS=3 NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" & pid3=$!
    NEUROSTRATA_RUSTC_SLOTS=3 NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" & pid4=$!
    wait "$pid1" "$pid2" "$pid3" "$pid4"
    max_active=0; current=0
    while IFS= read -r line; do
        if [[ "$line" == *" START" ]]; then current=$((current + 1)); [ "$current" -gt "$max_active" ] && max_active=$current
        elif [[ "$line" == *" END" ]]; then current=$((current - 1)); fi
    done < "$active_log"
    [ "$max_active" -eq 3 ] || { echo "Expected max active 3, got $max_active"; cat "$active_log"; rm -rf "$tmpdir"; return 1; }
    rm -rf "$tmpdir"
    return 0
}

# Test: invalid slots fail closed before invoking compiler or touching lock dir
test_invalid_slots_fail_closed() {
    local tmpdir lockdir fakec out exit_code bad
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "fake compiler invoked" >&2
exit 0
EOF
    chmod +x "$fakec"
    for bad in 0 -1 abc 1.5 17 999999999999999999999999999 ""; do
        rm -rf "$lockdir"
        set +e
        out=$(NEUROSTRATA_RUSTC_SLOTS="$bad" NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" bash "$WRAPPER_PATH" "$fakec" 2>&1)
        exit_code=$?
        set -e
        [ "$exit_code" -ne 0 ] || { echo "Expected nonzero for invalid slots '$bad'"; echo "$out"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" != *"fake compiler invoked"* ]] || { echo "compiler invoked for invalid slots '$bad'"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" == *"NEUROSTRATA_RUSTC_SLOTS"* ]] || { echo "diagnostic missing var name for '$bad': $out"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" == *"$bad"* ]] || { echo "diagnostic missing bad value for '$bad': $out"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" == *"1..=16"* ]] || { echo "diagnostic missing range for '$bad': $out"; rm -rf "$tmpdir"; return 1; }
        [ ! -e "$lockdir" ] || { echo "lock dir touched for invalid slots '$bad'"; rm -rf "$tmpdir"; return 1; }
    done
    rm -rf "$tmpdir"
    return 0
}

# Test 9: terminating the wrapper also reaps the compiler's descendants, so a
# linker or other child cannot outlive the slot and keep consuming memory.
test_termination_reaps_descendants() {
    local tmpdir lockdir fakec wrapper child_pid desc_pid i
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    mkdir -p "$lockdir"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
sleep 60 &
echo "$!" > "$DESC_PID_FILE"
echo "$$" > "$CHILD_PID_FILE"
echo ready > "$READY_FIFO"
wait
EOF
    chmod +x "$fakec"
    mkfifo "$tmpdir/ready"

    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" READY_FIFO="$tmpdir/ready" CHILD_PID_FILE="$tmpdir/child.pid" DESC_PID_FILE="$tmpdir/desc.pid" bash "$WRAPPER_PATH" "$fakec" &
    wrapper=$!
    timeout 10 cat "$tmpdir/ready" >/dev/null

    kill -TERM "$wrapper" 2>/dev/null || true
    wait "$wrapper" 2>/dev/null || true

    child_pid=$(cat "$tmpdir/child.pid")
    desc_pid=$(cat "$tmpdir/desc.pid")
    if kill -0 "$child_pid" 2>/dev/null; then
        echo "Compiler still running after wrapper termination"; rm -rf "$tmpdir"; return 1
    fi
    i=0
    while kill -0 "$desc_pid" 2>/dev/null && [ "$i" -lt 20 ]; do
        sleep 0.1
        i=$((i + 1))
    done
    if kill -0 "$desc_pid" 2>/dev/null; then
        echo "Compiler descendant still running after wrapper termination"; rm -rf "$tmpdir"; return 1
    fi
    rm -rf "$tmpdir"
    return 0
}

run_test "Empty invocation fails" test_empty_invocation_fails
run_test "Configured slots allow three" test_configured_slots_three_allows_three
run_test "Invalid slots fail closed" test_invalid_slots_fail_closed
run_test "Argument preservation and exit code" test_argument_preservation_and_exit_code
run_test "Concurrent limit two" test_concurrent_limit_two
run_test "Termination releases both slots" test_termination_releases_both_slots
run_test "Termination reaps descendants" test_termination_reaps_descendants

# Test 12: without the flock binary, the python3 fallback still runs the
# compiler under the same cap -- this is the macOS shape, where util-linux
# flock does not exist and RUSTC_WRAPPER used to be blanked instead.
test_missing_flock_uses_python_fallback() {
    local tmpdir lockdir fakec out exit_code bin tool path
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    bin="$tmpdir/bin"
    mkdir -p "$lockdir" "$bin"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "fake compiler invoked" >&2
exit 0
EOF
    chmod +x "$fakec"
    # A PATH holding python3 but no flock, which is exactly what macOS has.
    for tool in bash env python3; do
        path=$(command -v "$tool" 2>/dev/null) && ln -sf "$path" "$bin/$tool"
    done
    if [ ! -e "$bin/python3" ]; then
        echo "SKIP: python3 unavailable on this host"
        rm -rf "$tmpdir"
        return 0
    fi
    set +e
    out=$(PATH="$bin" NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" /bin/bash "$WRAPPER_PATH" "$fakec" 2>&1)
    exit_code=$?
    set -e
    rm -rf "$tmpdir"
    [ "$exit_code" -eq 0 ] || { echo "fallback exited $exit_code: $out"; return 1; }
    [[ "$out" == *"fake compiler invoked"* ]] || { echo "fallback never ran the compiler: $out"; return 1; }
    return 0
}

# Test 12b: a host can have a standalone flock binary but no setsid command (the
# macOS shape when Homebrew flock is installed). The wrapper must not take the
# flock path without setsid; it must hand off to the python3 helper instead.
test_flock_without_setsid_uses_python_fallback() {
    local tmpdir lockdir fakec out exit_code bin tool path
    tmpdir=$(mktemp -d -p /var/tmp)
    lockdir="$tmpdir/locks"
    bin="$tmpdir/bin"
    mkdir -p "$lockdir" "$bin"
    fakec="$tmpdir/fake-rustc"
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "fake compiler invoked" >&2
exit 0
EOF
    chmod +x "$fakec"
    for tool in bash env python3 mkdir chmod sleep readlink; do
        path=$(command -v "$tool" 2>/dev/null) && ln -sf "$path" "$bin/$tool"
    done
    cat > "$bin/flock" <<'EOF'
#!/usr/bin/env bash
echo "flock path must not be used without setsid" >&2
exit 99
EOF
    chmod +x "$bin/flock"
    if [ ! -e "$bin/python3" ]; then
        echo "SKIP: python3 unavailable on this host"
        rm -rf "$tmpdir"
        return 0
    fi
    set +e
    out=$(PATH="$bin" NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" "$bin/bash" "$WRAPPER_PATH" "$fakec" 2>&1)
    exit_code=$?
    set -e
    rm -rf "$tmpdir"
    [ "$exit_code" -eq 0 ] || { echo "fallback exited $exit_code: $out"; return 1; }
    [[ "$out" == *"fake compiler invoked"* ]] || { echo "fallback never ran the compiler: $out"; return 1; }
    [[ "$out" != *"flock path must not be used"* ]] || { echo "flock path was taken without setsid: $out"; return 1; }
    return 0
}

# Runs the wrapper the way macOS does, with python3 but no flock on PATH, using a
# single slot. The Python in $2 runs inside the helper at startup, so a test can
# force one syscall failure or land a signal in one exact window; the prelude
# undoes ignored signals inherited from however this suite was started.
# Callers check python3 exists first.
run_fallback() {
    local work="$1" patch="$2" tool timeout_bin
    shift 2
    timeout_bin="$(command -v timeout)"
    mkdir -p "$work/bin" "$work/inject" "$work/locks"
    for tool in bash env python3 readlink sed; do
        ln -sf "$(command -v "$tool")" "$work/bin/$tool"
    done
    {
        echo 'import errno, fcntl, os, signal, time'
        echo 'signal.signal(signal.SIGINT, signal.default_int_handler)'
        echo 'signal.signal(signal.SIGTERM, signal.SIG_DFL)'
        echo 'signal.signal(signal.SIGHUP, signal.SIG_DFL)'
        printf '%s\n' "$patch"
    } > "$work/inject/sitecustomize.py"
    PATH="$work/bin" PYTHONPATH="$work/inject" PYTHONDONTWRITEBYTECODE=1 \
        NEUROSTRATA_RUSTC_SLOTS="${FALLBACK_SLOTS:-1}" NEUROSTRATA_RUSTC_LOCK_DIR="$work/locks" \
        "$timeout_bin" 20 /bin/bash "$WRAPPER_PATH" "$@"
}

# Test 13: an operational lock error fails closed. Retrying it like contention
# hangs Cargo with no diagnostic; EACCES is not a contention code for flock(2).
test_fallback_lock_error_fails_closed() {
    local tmpdir out rc code
    command -v python3 >/dev/null 2>&1 || { echo "SKIP: python3 unavailable on this host"; return 0; }
    tmpdir=$(mktemp -d -p /var/tmp)
    printf '#!/bin/sh\necho compiler-ran\n' > "$tmpdir/fake-rustc"
    chmod +x "$tmpdir/fake-rustc"
    for code in ENOLCK EOPNOTSUPP EACCES; do
        rc=0
        out=$(run_fallback "$tmpdir" "
polls = []
def sleep(_seconds):
    polls.append(1)
    if len(polls) == 3:
        os.write(2, b'retried like contention\\n')
        os._exit(99)
time.sleep = sleep
def flock(_fd, _op):
    raise OSError(errno.$code, os.strerror(errno.$code))
fcntl.flock = flock" "$tmpdir/fake-rustc" 2>&1) || rc=$?
        [ "$rc" -eq 1 ] || { echo "$code: expected exit 1, got $rc: $out"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" == *"ERROR: "*"$tmpdir/locks/slot-1"*"failing closed"* ]] || { echo "$code: diagnostic does not name the slot: $out"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" != *"compiler-ran"* ]] || { echo "$code: compiler ran without a slot"; rm -rf "$tmpdir"; return 1; }
    done
    rm -rf "$tmpdir"
    return 0
}

# Succeeds when no live process, compiler or not, still holds the slot.
slot_is_free() {
    python3 -c 'import fcntl, sys
try:
    fcntl.flock(open(sys.argv[1], "a"), fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit(1)' "$1"
}

# Test 14: a cancellation landing during startup must stop the build and leave
# no compiler behind on the slot. The three windows are: right after the fork,
# before the child has its own process group, and while still waiting for a slot.
test_fallback_cancellation_during_startup() {
    local tmpdir out rc name signum window patch
    command -v python3 >/dev/null 2>&1 || { echo "SKIP: python3 unavailable on this host"; return 0; }
    tmpdir=$(mktemp -d -p /var/tmp)
    printf '#!/bin/sh\n/bin/sleep 3\necho compiler-finished\n' > "$tmpdir/fake-rustc"
    chmod +x "$tmpdir/fake-rustc"
    for window in after-fork before-group waiting; do
        case "$window" in
            after-fork) patch='
real_fork = os.fork
def fork():
    pid = real_fork()
    if pid:
        os.kill(os.getpid(), SIG)
    return pid
os.fork = fork' ;;
            before-group) patch='
real_setpgid, real_waitpid = os.setpgid, os.waitpid
def setpgid(pid, group):
    time.sleep(0.5)
    real_setpgid(pid, group)
def waitpid(pid, options):
    os.kill(os.getpid(), SIG)
    return real_waitpid(pid, options)
os.setpgid, os.waitpid = setpgid, waitpid' ;;
            waiting) patch='
def flock(_fd, _op):
    raise BlockingIOError(errno.EWOULDBLOCK, "busy")
fcntl.flock = flock
time.sleep = lambda _seconds: os.kill(os.getpid(), SIG)' ;;
        esac
        for name in TERM INT HUP; do
            signum=$(kill -l "$name")
            rc=0
            # A file, not $(...): an orphan holding the pipe would block here
            # until it exited and hide itself.
            run_fallback "$tmpdir" "SIG = signal.SIG$name$patch" "$tmpdir/fake-rustc" >"$tmpdir/out" 2>&1 || rc=$?
            out=$(cat "$tmpdir/out")
            slot_is_free "$tmpdir/locks/slot-1" || { echo "$window/$name: orphaned compiler still holds the slot (exit $rc)"; rm -rf "$tmpdir"; return 1; }
            [ "$rc" -eq $((128 + signum)) ] || { echo "$window/$name: expected exit $((128 + signum)), got $rc: $out"; rm -rf "$tmpdir"; return 1; }
            [[ "$out" != *"compiler-finished"* ]] || { echo "$window/$name: signal was dropped and the build ran on"; rm -rf "$tmpdir"; return 1; }
            [[ "$out" != *"Traceback"* ]] || { echo "$window/$name: traceback: $out"; rm -rf "$tmpdir"; return 1; }
        done
    done
    rm -rf "$tmpdir"
    return 0
}

# Test 15: the compiler starts with the signal dispositions it would have had
# without the helper. CPython ignores SIGPIPE and SIGXFSZ, and an ignored signal
# survives exec; a caller's own ignored SIGHUP (nohup) must survive too.
test_fallback_compiler_signal_dispositions() {
    local tmpdir out rc
    command -v python3 >/dev/null 2>&1 || { echo "SKIP: python3 unavailable on this host"; return 0; }
    tmpdir=$(mktemp -d -p /var/tmp)
    cat > "$tmpdir/fake-rustc" <<'EOF'
#!/usr/bin/env bash
PATH=/usr/bin:/bin
set -o pipefail
yes 2>/dev/null | head -1 >/dev/null
echo "pipe=$?"
(ulimit -c 0; ulimit -f 1; exec head -c 100000 /dev/zero >"$0.big") 2>/dev/null
echo "xfsz=$?"
kill -HUP $$
echo "survived-hup"
EOF
    chmod +x "$tmpdir/fake-rustc"
    rc=0
    out=$(run_fallback "$tmpdir" "
signal.signal(signal.SIGHUP, signal.SIG_IGN)
real_waitpid = os.waitpid
def waitpid(pid, options):
    os.kill(os.getpid(), signal.SIGHUP)
    return real_waitpid(pid, options)
os.waitpid = waitpid" "$tmpdir/fake-rustc" 2>&1) || rc=$?
    rm -rf "$tmpdir"
    [[ "$out" == *"pipe=141"* ]] || { echo "compiler does not get the default SIGPIPE: $out"; return 1; }
    [[ "$out" == *"xfsz=$((128 + $(kill -l XFSZ)))"* ]] || { echo "compiler does not get the default SIGXFSZ: $out"; return 1; }
    [[ "$rc" -eq 0 && "$out" == *"survived-hup"* ]] || { echo "an ignored SIGHUP did not stay ignored (exit $rc): $out"; return 1; }
    return 0
}

# Test 16: run directly, the helper treats an empty lock directory as unset, the
# way the shell's ${VAR:-default} does. It only asks for the path: the default
# directory is the host's live one, so taking a slot there could stall a build.
test_fallback_empty_lock_dir_uses_default() {
    local helper_dir="$REPO_ROOT/scripts" default actual value
    command -v python3 >/dev/null 2>&1 || { echo "SKIP: python3 unavailable on this host"; return 0; }
    default="/var/tmp/neurostrata-rustc-$(id -u)"
    for value in "" "/var/tmp/custom-locks"; do
        actual=$(NEUROSTRATA_RUSTC_LOCK_DIR="$value" PYTHONPATH="$helper_dir" PYTHONDONTWRITEBYTECODE=1 \
            python3 -c 'import rustc_memory_guard_lock as g; print(g.lock_dir())') || return 1
        [ "$actual" = "${value:-$default}" ] || { echo "lock dir '$value': expected '${value:-$default}', got '$actual'"; return 1; }
    done
    return 0
}

# Test 17: a compiler that cannot be started is reported with the exit code the
# flock path returns through setsid: 127 when missing, 126 for anything else.
test_fallback_exec_failure_diagnostic() {
    local tmpdir out rc target expected
    command -v python3 >/dev/null 2>&1 || { echo "SKIP: python3 unavailable on this host"; return 0; }
    tmpdir=$(mktemp -d -p /var/tmp)
    echo "not a program" > "$tmpdir/plain"
    chmod 644 "$tmpdir/plain"
    for target in "$tmpdir/missing:127" "$tmpdir/plain:126" "$tmpdir/plain/child:126"; do
        expected="${target##*:}"
        target="${target%:*}"
        rc=0
        out=$(run_fallback "$tmpdir" "" "$target" 2>&1) || rc=$?
        [[ "$out" != *"Traceback"* ]] || { echo "$target: traceback (exit $rc): $out"; rm -rf "$tmpdir"; return 1; }
        [[ "$out" == *"ERROR: cannot exec $target: "* ]] || { echo "$target: no diagnostic: $out"; rm -rf "$tmpdir"; return 1; }
        [ "$rc" -eq "$expected" ] || { echo "$target: expected exit $expected, got $rc"; rm -rf "$tmpdir"; return 1; }
        slot_is_free "$tmpdir/locks/slot-1" || { echo "$target: slot still held"; rm -rf "$tmpdir"; return 1; }
    done
    rm -rf "$tmpdir"
    return 0
}

# Test 18: the build guide keeps the wrapper on for local macOS builds. The old
# recipe blanked it, which drops the cap now that the python3 fallback exists.
# The CI jobs still clear it, and the guide must keep saying so.
test_build_guide_keeps_wrapper_on_macos() {
    local guide text
    guide="$REPO_ROOT/docs/features-api/ops/building.md"
    [ -f "$guide" ] || { echo "Missing $guide"; return 1; }
    # Joined so a phrase still matches when the paragraph is rewrapped.
    text=$(tr '\n' ' ' < "$guide")
    [[ "$text" != *"export RUSTC_WRAPPER="* ]] || { echo "guide tells a Unix shell to blank RUSTC_WRAPPER"; return 1; }
    [[ "$text" != *"on Windows or macOS must disable the wrapper"* ]] || { echo "guide tells macOS users to disable the wrapper"; return 1; }
    [[ "$text" == *"without \`flock\` or \`setsid\`, such as macOS, the wrapper takes the same lock through \`python3\`"* ]] || { echo "guide does not describe the python3 fallback"; return 1; }
    [[ "$text" == *"The CI jobs clear \`RUSTC_WRAPPER\`"* ]] || { echo "guide lost the CI override"; return 1; }
    return 0
}

# Runs four overlapping compilers through the fallback with two slots and prints
# "<started> <most running at once>". $1 is a run_fallback patch.
fallback_peak() {
    local patch="$1" tmpdir line pids="" pid i current=0 peak=0 started=0
    tmpdir=$(mktemp -d -p /var/tmp)
    cat > "$tmpdir/fake-rustc" <<EOF
#!/bin/sh
echo START >> "$tmpdir/active.log"
/bin/sleep 1
echo END >> "$tmpdir/active.log"
EOF
    chmod +x "$tmpdir/fake-rustc"
    : > "$tmpdir/active.log"
    for i in 1 2 3 4; do
        # One work directory each, but one lock directory for all of them.
        mkdir -p "$tmpdir/$i" "$tmpdir/locks"
        ln -s "$tmpdir/locks" "$tmpdir/$i/locks"
        FALLBACK_SLOTS=2 run_fallback "$tmpdir/$i" "$patch" "$tmpdir/fake-rustc" >&2 &
        pids="$pids $!"
    done
    for pid in $pids; do wait "$pid" || true; done
    while IFS= read -r line; do
        if [ "$line" = START ]; then
            started=$((started + 1)); current=$((current + 1))
            [ "$current" -le "$peak" ] || peak=$current
        else
            current=$((current - 1))
        fi
    done < "$tmpdir/active.log"
    rm -rf "$tmpdir"
    echo "$started $peak"
}

# Test 19: the fallback holds the cap under concurrency. On Linux the ordinary
# concurrency tests take the flock path, so only this one covers it there. The
# second run stubs the lock out and must break the cap; otherwise the compilers
# never overlapped and the first run proved nothing.
test_fallback_enforces_cap() {
    local started peak
    command -v python3 >/dev/null 2>&1 || { echo "SKIP: python3 unavailable on this host"; return 0; }
    read -r started peak <<< "$(fallback_peak "")"
    [ "$started" -eq 4 ] || { echo "Expected 4 compilers to run, got $started"; return 1; }
    [ "$peak" -le 2 ] || { echo "Expected at most 2 compilers at once, got $peak"; return 1; }
    read -r started peak <<< "$(fallback_peak "fcntl.flock = lambda _fd, _op: None")"
    [ "$peak" -gt 2 ] || { echo "A helper that never locks passed the cap check (peak $peak)"; return 1; }
    return 0
}

# Test 20: the wrapper finds the helper beside its real file when it is started by
# bare name from its own directory, or through a symlink elsewhere.
test_fallback_locates_helper() {
    local tmpdir dir name out rc
    command -v python3 >/dev/null 2>&1 || { echo "SKIP: python3 unavailable on this host"; return 0; }
    tmpdir=$(mktemp -d -p /var/tmp)
    printf '#!/bin/sh\necho compiler-ran\n' > "$tmpdir/fake-rustc"
    chmod +x "$tmpdir/fake-rustc"
    mkdir -p "$tmpdir/links/deep"
    ln -s "$WRAPPER_PATH" "$tmpdir/links/absolute"
    # Two hops, both relative to the directory of the link, not the caller's.
    ln -s ../absolute "$tmpdir/links/deep/relative"
    while read -r dir name; do
        rc=0
        out=$(cd "$dir" && WRAPPER_PATH="$name" run_fallback "$tmpdir" "" "$tmpdir/fake-rustc" 2>&1) || rc=$?
        [[ "$rc" -eq 0 && "$out" == "compiler-ran" ]] || { echo "bash $name in $dir: exit $rc: $out"; rm -rf "$tmpdir"; return 1; }
    done <<EOF
$REPO_ROOT/scripts rustc-memory-guard.sh
/ $tmpdir/links/absolute
$tmpdir/links/deep relative
/ $tmpdir/links/deep/relative
EOF
    rm -rf "$tmpdir"
    return 0
}

run_test "No flock and no python3 fails closed" test_missing_flock_and_python_fails_closed
run_test "No flock uses the python3 fallback" test_missing_flock_uses_python_fallback
run_test "Flock without setsid uses the python3 fallback" test_flock_without_setsid_uses_python_fallback
run_test "Fallback lock error fails closed" test_fallback_lock_error_fails_closed
run_test "Fallback cancellation during startup" test_fallback_cancellation_during_startup
run_test "Fallback compiler signal dispositions" test_fallback_compiler_signal_dispositions
run_test "Fallback empty lock dir uses the default" test_fallback_empty_lock_dir_uses_default
run_test "Fallback exec failure diagnostic" test_fallback_exec_failure_diagnostic
run_test "Fallback enforces the cap" test_fallback_enforces_cap
run_test "Fallback locates its helper" test_fallback_locates_helper
run_test "Unusable lock dir fails closed" test_unusable_lock_dir_fails_closed
run_test "Cargo config sets two jobs and semaphore wrapper" test_cargo_config_sets_two_jobs_and_wrapper
run_test "Build guide keeps the wrapper on macOS" test_build_guide_keeps_wrapper_on_macos
run_test "Windows override in workflows and build.ps1" test_windows_override_in_workflows_and_buildps1

echo ""
echo "=== Summary ==="
echo "Tests run: $TESTS_RUN"
echo "Passed: $TESTS_PASSED"
echo "Failed: $TESTS_FAILED"

[ "$TESTS_FAILED" -eq 0 ] || exit 1
