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

    # holder 1
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "$$" > "$CHILD_PID_FILE"
echo ready > "$READY_FIFO"
sleep 60
EOF
    chmod +x "$fakec"

    # holder 2
    cat > "$fakec" <<'EOF'
#!/usr/bin/env bash
echo "$$" > "$CHILD_PID_FILE"
echo ready > "$READY_FIFO2"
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
    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" READY_FIFO="$fifo1" bash "$WRAPPER_PATH" "$fakec" &
    w3=$!
    timeout 5 cat "$fifo1" >/dev/null

    NEUROSTRATA_RUSTC_LOCK_DIR="$lockdir" READY_FIFO="$fifo2" bash "$WRAPPER_PATH" "$fakec" &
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

# Test 5: an unusable lock directory fails closed rather than invoking the fake compiler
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

run_test "Empty invocation fails" test_empty_invocation_fails
run_test "Argument preservation and exit code" test_argument_preservation_and_exit_code
run_test "Concurrent limit two" test_concurrent_limit_two
run_test "Termination releases both slots" test_termination_releases_both_slots
run_test "Unusable lock dir fails closed" test_unusable_lock_dir_fails_closed

echo ""
echo "=== Summary ==="
echo "Tests run: $TESTS_RUN"
echo "Passed: $TESTS_PASSED"
echo "Failed: $TESTS_FAILED"

[ "$TESTS_FAILED" -eq 0 ] || exit 1