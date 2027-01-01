#!/usr/bin/env python3
"""Slot lock for the rustc memory guard when flock or setsid is unavailable.

``scripts/rustc-memory-guard.sh`` caps concurrent rustc processes with the
util-linux ``flock`` and ``setsid`` commands. Those commands are not part of
macOS, and a standalone Homebrew flock can exist without setsid, so the wrapper
hands off to this helper whenever either command is missing instead of failing
closed or taking an unsafe shell path (issue: local builds and the macOS CI legs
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
CANCEL_SIGNALS = (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)


def die(message: str, code: int = 1) -> "None":
    sys.stderr.write("ERROR: %s\n" % message)
    raise SystemExit(code)


def slot_count() -> int:
    raw = os.environ.get("NEUROSTRATA_RUSTC_SLOTS", "2")
    if not raw.isdigit() or not 1 <= int(raw) <= 16:
        die("NEUROSTRATA_RUSTC_SLOTS=%r is invalid; expected integer 1..=16" % raw)
    return int(raw)


def lock_dir() -> str:
    # An empty value counts as unset, matching the shell wrapper's default.
    return (
        os.environ.get("NEUROSTRATA_RUSTC_LOCK_DIR")
        or "/var/tmp/neurostrata-rustc-%d" % os.getuid()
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


def exec_compiler(argv: list, handled: list, mask: set) -> "None":
    """Become the compiler; runs in the forked child with cancellation blocked."""
    try:
        os.setpgid(0, 0)
    except OSError:
        pass
    # CPython ignores SIGPIPE and SIGXFSZ, and ignored signals survive exec.
    # Dispositions go back before the mask: a signal already pending must meet
    # the default action, not this helper's handler.
    for sig in handled + [signal.SIGPIPE, signal.SIGXFSZ]:
        signal.signal(sig, signal.SIG_DFL)
    signal.pthread_sigmask(signal.SIG_SETMASK, mask)
    try:
        os.execvp(argv[0], argv)
    except OSError as exc:
        # The codes setsid gives on the flock path.
        missing = isinstance(exc, FileNotFoundError)
        die("cannot exec %s: %s" % (argv[0], exc.strerror), 127 if missing else 126)


def main(argv: list) -> int:
    child = None
    # A signal the caller ignores (nohup) stays ignored here and in the compiler.
    handled = [s for s in CANCEL_SIGNALS if signal.getsignal(s) != signal.SIG_IGN]

    def cancel(signum, _frame):
        if child is None:
            os._exit(128 + signum)
        # Forward before restoring the defaults, or a second signal could end
        # this process with the compiler never told.
        try:
            os.killpg(child, signum)
        except OSError:
            # The child has not made its group yet, so it has no descendants.
            try:
                os.kill(child, signum)
            except OSError:
                pass
        for sig in handled:
            signal.signal(sig, signal.SIG_DFL)

    for sig in handled:
        signal.signal(sig, cancel)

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

    # Blocked across the fork so a signal is only handled once the child is known.
    mask = signal.pthread_sigmask(signal.SIG_BLOCK, CANCEL_SIGNALS)
    pid = os.fork()
    if pid == 0:
        exec_compiler(argv, handled, mask)
    child = pid
    signal.pthread_sigmask(signal.SIG_SETMASK, mask)

    while True:
        try:
            _, status = os.waitpid(child, 0)
        except InterruptedError:
            continue
        break
    # The pid is free for reuse from here on; never signal it again.
    signal.pthread_sigmask(signal.SIG_BLOCK, CANCEL_SIGNALS)

    os.close(held)
    if os.WIFSIGNALED(status):
        return 128 + os.WTERMSIG(status)
    return os.WEXITSTATUS(status)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
