#!/usr/bin/env bash
# Caps concurrent rustc compilations at two. Cargo's default parallel build
# launches enough rustc processes at once to exhaust the box's memory and trip
# the OOM killer; two live compilations is the measured sweet spot on CI.
set -euo pipefail

NEUROSTRATA_RUSTC_LOCK_DIR="${NEUROSTRATA_RUSTC_LOCK_DIR:-/var/tmp/neurostrata-rustc-$UID}"
SLOT1="$NEUROSTRATA_RUSTC_LOCK_DIR/slot-1"
SLOT2="$NEUROSTRATA_RUSTC_LOCK_DIR/slot-2"

SLOT_FD=""
CHILD_PID=""

die() {
    local msg="$1" code="${2:-1}"
    echo "ERROR: $msg" >&2
    exit "$code"
}

release_slot() {
    if [ -n "$SLOT_FD" ]; then
        exec {SLOT_FD}>&- 2>/dev/null || true
        SLOT_FD=""
    fi
}

# A signal means the build was cancelled. Kill the compiler's whole process
# group — a linker or other descendant must not outlive the slot — then exit,
# never returning to the acquisition loop or the launch below.
# shellcheck disable=SC2329  # invoked indirectly via trap
cleanup() {
    trap - INT TERM HUP
    if [ -n "$CHILD_PID" ]; then
        kill -TERM -- "-$CHILD_PID" 2>/dev/null || kill -TERM "$CHILD_PID" 2>/dev/null || true
        wait "$CHILD_PID" 2>/dev/null || true
    fi
    release_slot
    exit 128
}
trap cleanup INT TERM HUP

[ $# -eq 0 ] && die "no compiler command provided" 1

command -v flock >/dev/null 2>&1 || die "flock is required but unavailable; failing closed" 1

if [ -e "$NEUROSTRATA_RUSTC_LOCK_DIR" ] && [ ! -d "$NEUROSTRATA_RUSTC_LOCK_DIR" ]; then
    die "lock directory path exists but is not a directory: $NEUROSTRATA_RUSTC_LOCK_DIR" 1
fi
mkdir -p "$NEUROSTRATA_RUSTC_LOCK_DIR" || die "cannot create lock directory: $NEUROSTRATA_RUSTC_LOCK_DIR" 1
chmod 700 "$NEUROSTRATA_RUSTC_LOCK_DIR" || die "cannot set lock directory mode 0700: $NEUROSTRATA_RUSTC_LOCK_DIR" 1

if ! ( : >"$SLOT1" ) 2>/dev/null; then
    die "cannot write to slot file $SLOT1; failing closed" 1
fi
if ! ( : >"$SLOT2" ) 2>/dev/null; then
    die "cannot write to slot file $SLOT2; failing closed" 1
fi

while true; do
    for slot in "$SLOT1" "$SLOT2"; do
        if exec {fd}>"$slot"; then
            flock -n "$fd" && { SLOT_FD=$fd; break 2; }
            rc=$?
            exec {fd}>&- 2>/dev/null || true
            # flock exit 1 is contention; anything else is an operational
            # error (unsupported filesystem, bad descriptor) — fail closed.
            [ "$rc" -eq 1 ] || die "flock failed on $slot (exit $rc); failing closed" 1
        else
            die "cannot open slot file $slot; failing closed" 1
        fi
    done
    sleep 0.1
done

# The lock FD is inherited on purpose: the slot stays held for the compiler's
# full lifetime (including any linker it spawns), and if this wrapper is
# SIGKILLed the kernel releases it only when the compiler itself exits, so a
# killed build never leaves an uncounted compiler running.
setsid "$@" &
CHILD_PID=$!
set +e
wait "$CHILD_PID"
exit_code=$?
set -e
CHILD_PID=""

release_slot
exit "$exit_code"
