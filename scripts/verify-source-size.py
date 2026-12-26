#!/usr/bin/env python3
"""Source-file size ratchet (docs/superpowers/specs/2026-12-25-source-size-ratchet-design.md).

Measures every tracked hand-written source file — extensions .rs .py .ts .tsx
.js .jsx .mjs .sh .ps1 in any case, plus scripts/hooks/*, excluding the built
plugins/*/dist/ bundles, never following symlinks — counting physical lines as bytes (a final partial line
without a trailing newline counts), and ratchets them against a committed
baseline of path<TAB>lines rows sorted by path:

  1. unlisted file at or over the 3,000-line ceiling: fail
  2. listed file grown past its row: fail
  3. listed file shrunk below its row: pass, with a reminder to lower the row
  4. row whose path is no longer a tracked source file: fail (stale row)

`ci` mode adds, against the baseline at the merge base of --base-ref and HEAD:

  6. row raised above its merge-base size: fail
  7. listed file smaller than its row: fail (lower the row in the same change)
  8. new row that differs from its file, or does not take over a removed row of
     at least its size: fail

A merge base with no baseline file is the pull request that introduces the
ratchet, so that run is judged by rules 1-5 alone. No resolvable merge base
fails closed.

Usage:
    verify-source-size.py --root DIR --baseline FILE
    verify-source-size.py ci --root DIR --baseline FILE --base-ref REF

Exit codes: 0 pass, 1 size violation, 2 fail-closed error (usage, unreadable
input, malformed baseline, git failure). Violation lines name the path and are
sorted, so output is stable.
"""
import argparse
import re
import subprocess
import sys
from pathlib import Path, PurePosixPath

CEILING = 3000
SOURCE_SUFFIXES = frozenset(
    {".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".sh", ".ps1"}
)
SIZE_RE = re.compile(r"[0-9]+")


class FailClosed(Exception):
    """The run cannot establish the facts; exit 2, never pass."""


def git(root, *args):
    """Run git in *root*, returning stdout bytes; fail closed on any error."""
    try:
        proc = subprocess.run(["git", "-C", str(root), *args], capture_output=True)
    except FileNotFoundError:
        raise FailClosed("git not found")
    if proc.returncode != 0:
        error = proc.stderr.decode("utf-8", "replace").strip()
        raise FailClosed(f"git {' '.join(args)} failed: {error}")
    return proc.stdout


def is_measured(rel):
    """Whether a tracked repo-relative path is a measured source file."""
    path = PurePosixPath(rel)
    parts = path.parts
    if len(parts) > 3 and parts[0] == "plugins" and parts[2] == "dist":
        return False  # built plugin bundles
    if parts[:2] == ("scripts", "hooks") and not path.suffix:
        return True  # extensionless shell hooks
    return path.suffix.lower() in SOURCE_SUFFIXES


def count_lines(data):
    """Physical lines in *data* (bytes): newline runs, plus a final partial line."""
    if not data:
        return 0
    lines = data.count(b"\n")
    if not data.endswith(b"\n"):
        lines += 1
    return lines


def measure(root):
    """{repo-relative path: line count} for every measured file in *root*."""
    root = Path(root)
    listing = git(root, "ls-files", "-z")
    measured = {}
    for rel in listing.decode("utf-8", "surrogateescape").split("\0"):
        if not rel or not is_measured(rel):
            continue
        full = root / rel
        if full.is_symlink():
            continue  # never followed; the target is measured at its own path
        if not full.exists():
            raise FailClosed(f"tracked source file missing on disk: {rel}")
        try:
            data = full.read_bytes()
        except OSError as exc:
            raise FailClosed(f"cannot read tracked source file {rel}: {exc}")
        measured[rel] = count_lines(data)
    return measured


def parse_baseline(text, label):
    """Validate baseline text, returning {path: size}; fail closed if malformed."""
    entries = {}
    previous = None
    for lineno, line in enumerate(text.split("\n"), 1):
        line = line.rstrip("\r")
        if not line or line.startswith("#"):
            continue
        fields = line.split("\t")
        if len(fields) != 2:
            raise FailClosed(
                f"{label}: line {lineno}: expected path<TAB>lines, got {len(fields)} fields"
            )
        path, size_text = fields
        if (
            not path
            or path.startswith("/")
            or any(part == ".." for part in PurePosixPath(path).parts)
        ):
            raise FailClosed(f"{label}: line {lineno}: invalid path {path!r}")
        if not SIZE_RE.fullmatch(size_text):
            raise FailClosed(f"{label}: line {lineno}: non-integer size {size_text!r}")
        size = int(size_text)
        if size <= 0:
            raise FailClosed(f"{label}: line {lineno}: size must be positive, got {size}")
        if path in entries:
            raise FailClosed(f"{label}: line {lineno}: duplicate path {path}")
        if previous is not None and path <= previous:
            raise FailClosed(
                f"{label}: line {lineno}: rows not sorted by path ({path!r} after {previous!r})"
            )
        entries[path] = size
        previous = path
    return entries


def load_baseline(path):
    """Read and validate the baseline file at *path* (the working tree copy)."""
    target = Path(path)
    if not target.is_file():
        raise FailClosed(f"baseline file not found: {path}")
    try:
        text = target.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise FailClosed(f"cannot read baseline {path}: {exc}")
    return parse_baseline(text, str(path))


def load_base_baseline(root, baseline_rel, base_ref):
    """Baseline at the merge base of *base_ref* and HEAD.

    None when the merge base has no baseline file (the pull request that
    introduces the ratchet). An unresolvable merge base fails closed.
    """
    merge_base = git(root, "merge-base", base_ref, "HEAD").decode().strip()
    if not git(root, "ls-tree", merge_base, "--", baseline_rel).strip():
        return None
    raw = git(root, "show", f"{merge_base}:{baseline_rel}")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise FailClosed(f"baseline at {merge_base} is not UTF-8: {exc}")
    return parse_baseline(text, f"baseline at merge base {merge_base}")


def evaluate(measured, baseline, base_baseline):
    """Apply the rules; return (violations, reminders) as sorted (path, text)."""
    violations = []
    # Rule 4: a row whose path is no longer a tracked source file is stale.
    for path in baseline:
        if path not in measured:
            violations.append(
                (path, f"stale baseline row: {path} is no longer a tracked source "
                       "file; remove the row")
            )
    # Rules 1 and 2: new oversize files and growth fail.
    for path, lines in measured.items():
        size = baseline.get(path)
        if size is None:
            if lines >= CEILING:
                violations.append(
                    (path, f"new oversize file: {path} has {lines} lines (ceiling "
                           f"{CEILING}) and no baseline row; list it or shrink it")
                )
        elif lines > size:
            violations.append(
                (path, f"{path} grew to {lines} lines, above its baseline row of "
                       f"{size}; a listed file may not grow")
            )
    if base_baseline is not None:
        # Rule 6: a row raised above its merge-base size fails.
        for path, size in baseline.items():
            base_size = base_baseline.get(path)
            if base_size is not None and size > base_size:
                violations.append(
                    (path, f"baseline row for {path} raised from {base_size} to "
                           f"{size} since the merge base; a pull request cannot "
                           "raise the baseline")
                )
        # Rule 7: a listed file sits exactly at its row, so a shrink cannot
        # leave headroom behind.
        for path, lines in measured.items():
            size = baseline.get(path)
            if size is not None and lines < size:
                violations.append(
                    (path, f"{path} shrank to {lines} lines but its baseline row "
                           f"is {size}; lower the row to {lines}, or remove it "
                           f"once the file is under {CEILING}")
                )
        # Rule 8: a new row only moves an old one (a rename); each removed
        # row covers one new row no larger than itself. A row removed because
        # its file shrank below the ceiling is not a rename: the file is still
        # measured, so it does not free a slot for an unrelated new file.
        freed = sorted(
            size
            for path, size in base_baseline.items()
            if path not in baseline and path not in measured
        )
        added = sorted(
            ((size, path) for path, size in baseline.items() if path not in base_baseline),
            reverse=True,
        )
        for size, path in added:
            if measured.get(path) == size and freed and freed[-1] >= size:
                freed.pop()
            else:
                violations.append(
                    (path, f"new baseline row for {path} ({size} lines) does not "
                           "replace a removed row of at least that size; shrink "
                           "the file instead")
                )
    # Rule 3: shrink passes with a reminder, unless rule 7 already failed it.
    failing = {path for path, _ in violations}
    reminders = [
        (path, f"{path} shrank to {lines} lines (baseline {baseline[path]}); lower "
               f"the entry to {lines}, or remove the row once the file is under "
               f"{CEILING} lines")
        for path, lines in measured.items()
        if path in baseline and lines < baseline[path] and path not in failing
    ]
    violations.sort(key=lambda item: item[0])
    reminders.sort(key=lambda item: item[0])
    return violations, reminders


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="verify-source-size.py", description=__doc__.splitlines()[0]
    )
    parser.add_argument("mode", nargs="?", choices=["ci"], default=None)
    parser.add_argument("--root", required=True, help="repository root to measure")
    parser.add_argument("--baseline", required=True, help="baseline TSV file")
    parser.add_argument("--base-ref", dest="base_ref", help="ci mode: ref to merge-base against")
    args = parser.parse_args(argv)
    if args.mode == "ci" and not args.base_ref:
        parser.error("ci mode needs --base-ref")
    if args.mode != "ci" and args.base_ref:
        parser.error("--base-ref requires ci mode")
    try:
        root = Path(args.root).resolve()
        baseline_path = Path(args.baseline).resolve()
        measured = measure(root)
        baseline = load_baseline(baseline_path)
        base_baseline = None
        if args.mode == "ci":
            try:
                baseline_rel = baseline_path.relative_to(root).as_posix()
            except ValueError:
                raise FailClosed(
                    f"--baseline {baseline_path} is outside --root {root}; ci mode "
                    "cannot read it at the merge base"
                )
            base_baseline = load_base_baseline(root, baseline_rel, args.base_ref)
        violations, reminders = evaluate(measured, baseline, base_baseline)
    except FailClosed as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2
    for _, text in reminders:
        print(f"reminder: {text}")
    if violations:
        for _, text in violations:
            print(f"FAIL: {text}", file=sys.stderr)
        return 1
    print(
        f"verify-source-size: OK ({len(measured)} measured files, "
        f"{len(baseline)} baseline rows)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
