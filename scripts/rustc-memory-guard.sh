#!/usr/bin/env bash
# Caps concurrent rustc compilations. Cargo's default parallel build
# launches enough rustc processes at once to exhaust the box's memory and trip
# the OOM killer; two live compilations is the measured sweet spot on CI.
# The cap is configurable (NEUROSTRATA_RUSTC_SLOTS, default 2) for larger hosts.
set -euo pipefail

NEUROSTRATA_RUSTC_LOCK_DIR="${NEUROSTRATA_RUSTC_LOCK_DIR:-/var/tmp/neurostrata-rustc-$UID}"

SLOT_FD=""
CHILD_PID=""

die() {
    local msg="$1" code="${2:-1}"
    echo "ERROR: $msg" >&2
    exit "$code"
}

# Validate slot count before touching the lock directory or invoking the compiler.
if [ "${NEUROSTRATA_RUSTC_SLOTS+x}" = "x" ]; then
    _slots_raw="$NEUROSTRATA_RUSTC_SLOTS"
    if [ -z "$_slots_raw" ]; then
        die "NEUROSTRATA_RUSTC_SLOTS='' is invalid (empty); expected integer 1..=16" 1
    fi
    if ! [[ "$_slots_raw" =~ ^[0-9]+$ ]]; then
        die "NEUROSTRATA_RUSTC_SLOTS='$_slots_raw' is invalid; expected integer 1..=16" 1
    fi
    _slots_norm=$(printf '%s
' "$_slots_raw" | sed 's/^0*//')
    if [ -z "$_slots_norm" ]; then
        _slots_norm="0"
    fi
    if [ "${#_slots_norm}" -gt 2 ] || [ "$_slots_norm" -lt 1 ] || [ "$_slots_norm" -gt 16 ]; then
        die "NEUROSTRATA_RUSTC_SLOTS='$_slots_raw' is out of range; expected integer 1..=16" 1
    fi
    SLOTS="$_slots_norm"
else
    SLOTS=2
fi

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

# `flock` and `setsid` ship together with util-linux and are not part of macOS,
# where this wrapper still has to work: without them, a local macOS build and
# both macOS CI legs had to blank RUSTC_WRAPPER to compile anything, which
# silently dropped the cap. A standalone Homebrew flock can exist without
# setsid, so both commands must be present before taking the shell path. The
# helper below takes the same slot files with the same BSD lock through Python's
# fcntl and starts the compiler in its own process group, so the cap on this
# host is identical. It is not a cap across hosts: a VM sharing the directory
# can keep its own locks. Without python3 there is no way to hold the cap, so
# keep failing closed.
if ! command -v flock >/dev/null 2>&1 || ! command -v setsid >/dev/null 2>&1; then
    command -v python3 >/dev/null 2>&1 || die "flock or setsid is unavailable and python3 is missing; cannot cap compiler concurrency; failing closed" 1
    # The helper sits beside this file, which may have been started by bare name
    # or through a symlink. Older macOS readlink lacks -f, so follow links by hand.
    self="${BASH_SOURCE[0]}"
    hops=0
    while [ -L "$self" ]; do
        [ "$hops" -lt 40 ] || die "too many symlinks resolving ${BASH_SOURCE[0]}; failing closed" 1
        hops=$((hops + 1))
        target=$(readlink "$self") || die "cannot resolve symlink $self; failing closed" 1
        case "$target" in
            /*) self="$target" ;;
            *) case "$self" in */*) self="${self%/*}/$target" ;; *) self="$target" ;; esac ;;
        esac
    done
    case "$self" in */*) self_dir="${self%/*}" ;; *) self_dir="." ;; esac
    exec python3 "$self_dir/rustc_memory_guard_lock.py" "$@"
fi

if [ -e "$NEUROSTRATA_RUSTC_LOCK_DIR" ] && [ ! -d "$NEUROSTRATA_RUSTC_LOCK_DIR" ]; then
    die "lock directory path exists but is not a directory: $NEUROSTRATA_RUSTC_LOCK_DIR" 1
fi
mkdir -p "$NEUROSTRATA_RUSTC_LOCK_DIR" || die "cannot create lock directory: $NEUROSTRATA_RUSTC_LOCK_DIR" 1
chmod 700 "$NEUROSTRATA_RUSTC_LOCK_DIR" || die "cannot set lock directory mode 0700: $NEUROSTRATA_RUSTC_LOCK_DIR" 1

i=1
while [ "$i" -le "$SLOTS" ]; do
    slot="$NEUROSTRATA_RUSTC_LOCK_DIR/slot-$i"
    if ! ( : >"$slot" ) 2>/dev/null; then
        die "cannot write to slot file $slot; failing closed" 1
    fi
    i=$((i + 1))
done

while true; do
    i=1
    while [ "$i" -le "$SLOTS" ]; do
        slot="$NEUROSTRATA_RUSTC_LOCK_DIR/slot-$i"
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
        i=$((i + 1))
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
