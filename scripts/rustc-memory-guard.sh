#!/usr/bin/env bash
# rustc-memory-guard.sh — cross-process flock semaphore for rustc compilations.
#
# Two numbered slot files (slot-1, slot-2) under $NEUROSTRATA_RUSTC_LOCK_DIR
# gate concurrent rustc invocations to max 2. Each caller:
#   1. validates arguments first (empty fails)
#   2. validates lock directory exists and is a directory; sets mode 0700
#   3. validates slot files are writable (fails closed if not)
#   4. acquires slot-1 then slot-2 non-blockingly (flock -n on dynamic FDs)
#   5. if both occupied, retries until a slot frees
#   6. executes "$@" (the compiler) with the acquired slot held
#   7. ensures compiler child does NOT inherit the lock FD (closed in subshell)
#   8. on abnormal termination: kill tracked compiler child, wait, release slot
#
# flock state — not file existence — defines ownership. Slot files persist.
# The wrapper fails closed on open errors, directory errors, or invalid args.
set -euo pipefail

# ---------------------------------------------------------------------------
# Configuration
# ---------------------------------------------------------------------------
NEUROSTRATA_RUSTC_LOCK_DIR="${NEUROSTRATA_RUSTC_LOCK_DIR:-/var/tmp/neurostrata-rustc-$UID}"
SLOT1="$NEUROSTRATA_RUSTC_LOCK_DIR/slot-1"
SLOT2="$NEUROSTRATA_RUSTC_LOCK_DIR/slot-2"

# Holds the acquired slot FD number (empty when none)
SLOT_FD=""

# Holds the compiler child PID (empty when none)
CHILD_PID=""

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
die() {
    local msg="$1" code="${2:-1}"
    echo "ERROR: $msg" >&2
    exit "$code"
}

# Release the acquired slot descriptor (flock releases on close).
release_slot() {
    if [ -n "$SLOT_FD" ]; then
        exec {SLOT_FD}>&- 2>/dev/null || true
        SLOT_FD=""
    fi
}

# Kill tracked compiler child, wait for it, release slot.
# shellcheck disable=SC2329  # invoked indirectly via trap
cleanup() {
    if [ -n "$CHILD_PID" ] && kill -0 "$CHILD_PID" 2>/dev/null; then
        kill -TERM "$CHILD_PID" 2>/dev/null || true
        wait "$CHILD_PID" 2>/dev/null || true
    fi
    release_slot
}

# Trap exits so abnormal wrapper termination never retains a descriptor and
# never leaves an uncounted compiler child running.
trap cleanup EXIT INT TERM HUP

# ---------------------------------------------------------------------------
# Argument validation: empty invocation fails (BEFORE lock directory)
# ---------------------------------------------------------------------------
if [ $# -eq 0 ]; then
    die "rustc-memory-guard.sh: no compiler command provided" 1
fi

# ---------------------------------------------------------------------------
# Require flock before acquiring slots; fail closed when unavailable.
# ---------------------------------------------------------------------------
command -v flock >/dev/null 2>&1 || die "flock is required but unavailable; failing closed" 1

# ---------------------------------------------------------------------------
# Validate lock directory (fail closed when unusable)
# ---------------------------------------------------------------------------
if [ -e "$NEUROSTRATA_RUSTC_LOCK_DIR" ] && [ ! -d "$NEUROSTRATA_RUSTC_LOCK_DIR" ]; then
    die "lock directory path exists but is not a directory: $NEUROSTRATA_RUSTC_LOCK_DIR" 1
fi

mkdir -p "$NEUROSTRATA_RUSTC_LOCK_DIR" || die "cannot create lock directory: $NEUROSTRATA_RUSTC_LOCK_DIR" 1
chmod 700 "$NEUROSTRATA_RUSTC_LOCK_DIR" || die "cannot set lock directory mode 0700: $NEUROSTRATA_RUSTC_LOCK_DIR" 1

# ---------------------------------------------------------------------------
# Validate slot files are writable (fail closed)
# ---------------------------------------------------------------------------
if ! ( : >"$SLOT1" ) 2>/dev/null; then
    die "cannot write to slot file $SLOT1; failing closed" 1
fi
if ! ( : >"$SLOT2" ) 2>/dev/null; then
    die "cannot write to slot file $SLOT2; failing closed" 1
fi

# ---------------------------------------------------------------------------
# Acquire a slot (blocking retry loop until one is free).
# Uses dynamic Bash file descriptors with flock -n for advisory locks.
# If a slot open fails, fail closed (return nonzero via die).
# If both slots are flock-busy, sleep briefly and retry.
# ---------------------------------------------------------------------------
while true; do
    if exec {fd}>"$SLOT1"; then
        if flock -n "$fd"; then
            SLOT_FD=$fd
            break
        fi
        exec {fd}>&- 2>/dev/null || true
    else
        die "cannot open slot file $SLOT1; failing closed" 1
    fi

    if exec {fd}>"$SLOT2"; then
        if flock -n "$fd"; then
            SLOT_FD=$fd
            break
        fi
        exec {fd}>&- 2>/dev/null || true
    else
        die "cannot open slot file $SLOT2; failing closed" 1
    fi

    sleep 0.1
done

# ---------------------------------------------------------------------------
# Execute the wrapped command — "$@" without eval preserves argument
# boundaries (spaces stay in one argument) and the compiler's exit status.
# Compiler child MUST NOT inherit the lock FD → close it in a subshell first.
# ---------------------------------------------------------------------------
(
    if [ -n "$SLOT_FD" ]; then
        exec {SLOT_FD}>&- 2>/dev/null || true
    fi
    exec "$@"
) &
CHILD_PID=$!

wait "$CHILD_PID"
exit_code=$?
CHILD_PID=""

release_slot
exit "$exit_code"
