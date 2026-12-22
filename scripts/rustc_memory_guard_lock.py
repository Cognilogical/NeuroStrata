#!/usr/bin/env python3
"""Slot lock for the rustc memory guard on platforms without the flock binary.

``scripts/rustc-memory-guard.sh`` caps concurrent rustc processes with the
util-linux ``flock`` command. That command does not exist on macOS, so the
wrapper could only fail closed there (issue: local builds and the macOS CI legs
both had to blank ``RUSTC_WRAPPER`` to compile anything).

This helper takes the *same* slot files with the *same* BSD lock through
``fcntl.flock`` -- the syscall the ``flock`` command is a thin wrapper around --
so both share one cap on a host. The cap does not reach further: a VM sharing the
directory over virtiofs was seen to keep its own locks.

The shell script only validates the slot count before handing off. This helper
repeats that check, so invoking it directly cannot bypass the cap, and prepares
the lock directory and slot files itself.

The compiler is forked into its own process group so that a terminated build
takes its descendants (linkers, helpers) with it, which is the property the
shell wrapper gets from ``setsid``.
"""
import fcntl
import os
import signal
import sys
import time

POLL_SECONDS = 0.1


def die(message: str, code: int = 1) -> "None":
    sys.stderr.write("ERROR: %s\n" % message)
    raise SystemExit(code)


def slot_count() -> int:
    raw = os.environ.get("NEUROSTRATA_RUSTC_SLOTS", "2")
    if not raw.isdigit() or not 1 <= int(raw) <= 16:
        die("NEUROSTRATA_RUSTC_SLOTS=%r is invalid; expected integer 1..=16" % raw)
    return int(raw)


def lock_dir() -> str:
    return os.environ.get(
        "NEUROSTRATA_RUSTC_LOCK_DIR", "/var/tmp/neurostrata-rustc-%d" % os.getuid()
    )


def acquire(slots: int, directory: str) -> int:
    """Return a descriptor holding one slot, waiting until one is free."""
    while True:
        for index in range(1, slots + 1):
            path = os.path.join(directory, "slot-%d" % index)
            try:
                fd = os.open(path, os.O_WRONLY | os.O_CREAT, 0o600)
            except OSError as exc:
                die("cannot open slot file %s: %s; failing closed" % (path, exc))
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                os.close(fd)
                continue
            except OSError as exc:
                # Not contention (unsupported filesystem, no locks left), so
                # waiting would hang the build without a reason.
                die("flock failed on %s: %s; failing closed" % (path, exc))
            # Inherited on purpose: the slot stays held for the compiler's whole
            # lifetime, and a SIGKILLed wrapper releases it only when the
            # compiler itself exits.
            os.set_inheritable(fd, True)
            return fd
        time.sleep(POLL_SECONDS)


def main(argv: list) -> int:
    if not argv:
        die("no compiler command provided")
    slots = slot_count()
    directory = lock_dir()
    if os.path.exists(directory) and not os.path.isdir(directory):
        die("lock directory path exists but is not a directory: %s" % directory)
    try:
        os.makedirs(directory, mode=0o700, exist_ok=True)
        os.chmod(directory, 0o700)
    except OSError as exc:
        die("cannot prepare lock directory %s: %s; failing closed" % (directory, exc))

    held = acquire(slots, directory)

    child = os.fork()
    if child == 0:
        try:
            os.setpgid(0, 0)
        except OSError:
            pass
        os.execvp(argv[0], argv)
        die("cannot exec %s" % argv[0])  # only reached when exec fails

    # Forward a terminating signal to the compiler's whole group, matching the
    # shell wrapper, then stop forwarding so the default action applies next.
    def forward(signum, _frame):
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(sig, signal.SIG_DFL)
        try:
            os.killpg(child, signum)
        except OSError:
            pass

    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, forward)

    while True:
        try:
            _, status = os.waitpid(child, 0)
        except InterruptedError:
            continue
        break

    os.close(held)
    if os.WIFSIGNALED(status):
        return 128 + os.WTERMSIG(status)
    return os.WEXITSTATUS(status)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
