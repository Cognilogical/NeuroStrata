#!/usr/bin/env python3
"""Check Linux ELF GLIBC/GLIBCXX/CXXABI requirements against release ceilings.

Used by Linux publishing builds before packaging. Exit codes:
  0 pass, 1 requirement exceeds ceiling, 2 fail-closed error.
"""
import argparse
import os
import re
import subprocess
import sys
from pathlib import Path

DEFAULT_MAX_GLIBC = "2.39"
DEFAULT_MAX_GLIBCXX = "3.4.31"
DEFAULT_MAX_CXXABI = "1.3.15"

NEEDS_HEADER_PREFIX = "Version needs section '.gnu.version_r'"
SECTION_HEADER_PREFIX = "Version "
FAMILY_PREFIXES = ("GLIBC_", "GLIBCXX_", "CXXABI_")
NUMERIC_NAME = re.compile(r"^(GLIBC|GLIBCXX|CXXABI)_(\d+(?:\.\d+)+)$")
NAME_RE = re.compile(r"\bName:\s*(\S+)")


class FailClosed(Exception):
    """The check cannot establish the facts; exit 2, never pass."""


def parse_version(text):
    if not re.fullmatch(r"\d+(?:\.\d+)+", text):
        raise FailClosed(f"invalid version ceiling: {text}")
    return tuple(int(part) for part in text.split("."))


def format_version(parts):
    return ".".join(str(part) for part in parts)


def parse_version_info(text):
    """Return max numeric requirements by family from .gnu.version_r Name lines."""
    in_needs = False
    saw_needs = False
    entries = []
    for raw in text.splitlines():
        line = raw.rstrip("\r\n")
        if line.startswith(NEEDS_HEADER_PREFIX):
            in_needs = True
            saw_needs = True
            continue
        if in_needs and line.startswith(SECTION_HEADER_PREFIX):
            in_needs = False
            continue
        if not in_needs:
            continue
        match = NAME_RE.search(line)
        if match:
            entries.append(match.group(1))
    if not saw_needs:
        raise FailClosed("no Version needs section '.gnu.version_r'")
    if not entries:
        raise FailClosed("empty Version needs section '.gnu.version_r'")
    maxima = {}
    for name in entries:
        if not name.startswith(FAMILY_PREFIXES):
            continue
        match = NUMERIC_NAME.match(name)
        if not match:
            raise FailClosed(f"unrecognised non-numeric version name: {name}")
        family, version = match.groups()
        parts = tuple(int(part) for part in version.split("."))
        if family not in maxima or parts > maxima[family]:
            maxima[family] = parts
    if "GLIBC" not in maxima:
        raise FailClosed("no numeric GLIBC_ requirement")
    return {family: format_version(parts) for family, parts in maxima.items()}


def read_version_info(binary):
    target = Path(binary)
    if not target.is_file():
        raise FailClosed(f"binary not found: {binary}")
    env = os.environ.copy()
    env["LC_ALL"] = "C"
    try:
        proc = subprocess.run(
            ["readelf", "--version-info", str(target)],
            capture_output=True,
            text=True,
            env=env,
        )
    except FileNotFoundError:
        raise FailClosed("readelf not found")
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise FailClosed(f"readelf failed: {detail or f'exit {proc.returncode}'}")
    return parse_version_info(proc.stdout)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", required=True, help="ELF binary to inspect")
    parser.add_argument("--max-glibc", default=DEFAULT_MAX_GLIBC)
    parser.add_argument("--max-glibcxx", default=DEFAULT_MAX_GLIBCXX)
    parser.add_argument("--max-cxxabi", default=DEFAULT_MAX_CXXABI)
    args = parser.parse_args(argv)
    try:
        ceilings = {
            "GLIBC": parse_version(args.max_glibc),
            "GLIBCXX": parse_version(args.max_glibcxx),
            "CXXABI": parse_version(args.max_cxxabi),
        }
        maxima = read_version_info(args.binary)
    except FailClosed as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 2

    violations = []
    for family in ("GLIBC", "GLIBCXX", "CXXABI"):
        version = maxima.get(family)
        if version is None:
            continue
        parts = tuple(int(part) for part in version.split("."))
        ceiling = ceilings[family]
        if parts > ceiling:
            violations.append(
                f"FAIL: {args.binary}: {family}_{version} exceeds ceiling "
                f"{family} {format_version(ceiling)}"
            )
    if violations:
        for line in violations:
            print(line, file=sys.stderr)
        return 1
    print(
        "linux ELF floor OK: "
        f"binary={args.binary} "
        f"GLIBC={maxima.get('GLIBC', 'none')} "
        f"GLIBCXX={maxima.get('GLIBCXX', 'none')} "
        f"CXXABI={maxima.get('CXXABI', 'none')}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
