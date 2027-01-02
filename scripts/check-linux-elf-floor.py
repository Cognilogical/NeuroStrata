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

NEEDS_HEADER_RE = re.compile(
    r"^Version needs section '\.gnu\.version_r' contains ([0-9]+) (?:entry|entries):\s*$"
)
SECTION_HEADER_PREFIXES = (
    "Version ",
    "Dynamic section",
)
ADDR_RE = re.compile(
    r"^\s+Addr:\s+0x[0-9a-fA-F]+\s+Offset:\s+0x[0-9a-fA-F]+"
    r"\s+Link:\s+[0-9]+\s+\(\.dynstr\)\s*$"
)
FILE_RE = re.compile(
    r"^\s+(?:0x)?[0-9a-fA-F]+:\s+Version:\s+[0-9]+\s+File:\s+(\S+)\s+Cnt:\s+([0-9]+)\s*$"
)
NAME_RE = re.compile(
    r"^\s+0x[0-9a-fA-F]+:\s+Name:\s+(\S+)\s+Flags:\s+\S+(?:\s+\S+)*?"
    r"\s+Version:\s+[0-9]+\s*$"
)
FAMILY_PREFIXES = ("GLIBC_", "GLIBCXX_", "CXXABI_")
NUMERIC_NAME = re.compile(r"^(GLIBC|GLIBCXX|CXXABI)_(\d+(?:\.\d+)+)$")
# Other libraries use their own schemes (GCC_3.0, OPENSSL_1_1_0). A name that
# is not well formed, or that hides a governed family, still fails closed.
OTHER_LIBRARY_NAME = re.compile(r"^(?!.*(?:GLIBC|CXXABI))[A-Za-z][A-Za-z0-9_.]*$")
# Non-numeric version names permitted only with evidence they exist on every
# supported floor image. Starts empty; extend deliberately with test evidence.
NON_NUMERIC_ALLOWLIST = frozenset()


class FailClosed(Exception):
    """The check cannot establish the facts; exit 2, never pass."""


def parse_version(text):
    if not re.fullmatch(r"[0-9]+(?:\.[0-9]+)+", text):
        raise FailClosed(f"invalid version ceiling: {text}")
    return tuple(int(part) for part in text.split("."))


def format_version(parts):
    return ".".join(str(part) for part in parts)


def parse_version_info(text):
    """Parse GNU readelf --version-info needs entries and return maxima."""
    saw_needs = False
    in_needs = False
    expected_files = 0
    files_seen = 0
    saw_addr = False
    current_file = None
    expected_aux = 0
    aux_seen = 0
    entries = []

    def finish_file():
        nonlocal current_file, expected_aux, aux_seen
        if current_file is not None and aux_seen != expected_aux:
            raise FailClosed(
                f"readelf File {current_file} declared Cnt: {expected_aux} "
                f"but had {aux_seen} Name entries"
            )
        current_file = None
        expected_aux = 0
        aux_seen = 0

    def finish_section():
        nonlocal in_needs, files_seen, saw_addr
        finish_file()
        if not saw_addr:
            raise FailClosed("no Addr line in Version needs section")
        if files_seen != expected_files:
            raise FailClosed(
                f"Version needs section declared {expected_files} entries "
                f"but found {files_seen} File entries"
            )
        if expected_files == 0:
            raise FailClosed("empty Version needs section '.gnu.version_r'")
        in_needs = False
        files_seen = 0
        saw_addr = False

    for raw in text.splitlines():
        line = raw.rstrip("\r\n")
        header = NEEDS_HEADER_RE.match(line)
        if header:
            if in_needs:
                finish_section()
            saw_needs = True
            in_needs = True
            expected_files = int(header.group(1))
            files_seen = 0
            saw_addr = False
            current_file = None
            expected_aux = 0
            aux_seen = 0
            continue
        if not in_needs:
            continue
        if line.strip() == "":
            continue
        if line.startswith(SECTION_HEADER_PREFIXES):
            finish_section()
            continue
        if line.startswith(" Addr:"):
            if saw_addr or files_seen:
                raise FailClosed(f"duplicate or misplaced Addr line: {line!r}")
            if not ADDR_RE.match(line):
                raise FailClosed(f"malformed Addr line: {line!r}")
            saw_addr = True
            continue
        file_match = FILE_RE.match(line)
        if file_match:
            finish_file()
            files_seen += 1
            current_file = file_match.group(1)
            expected_aux = int(file_match.group(2))
            aux_seen = 0
            continue
        name_match = NAME_RE.match(line)
        if name_match:
            if current_file is None:
                raise FailClosed("Name line outside a File block")
            aux_seen += 1
            if aux_seen > expected_aux:
                raise FailClosed(
                    f"File {current_file} has more Name entries than Cnt: {expected_aux}"
                )
            entries.append(name_match.group(1))
            continue
        raise FailClosed(f"unexpected line in Version needs section: {line!r}")

    if in_needs:
        finish_section()
    if not saw_needs:
        raise FailClosed("no Version needs section '.gnu.version_r'")
    if not entries:
        raise FailClosed("empty Version needs section '.gnu.version_r'")

    maxima = {}
    for name in entries:
        if not name.startswith(FAMILY_PREFIXES):
            if OTHER_LIBRARY_NAME.match(name):
                continue
            raise FailClosed(f"unrecognised version name: {name}")
        match = NUMERIC_NAME.match(name)
        if not match:
            if name in NON_NUMERIC_ALLOWLIST:
                continue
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
            env=env,
        )
    except FileNotFoundError:
        raise FailClosed("readelf not found")
    except OSError as exc:
        raise FailClosed(f"readelf could not run: {exc}")
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", "replace").strip()
        out = proc.stdout.decode("utf-8", "replace").strip()
        detail = err or out or f"exit {proc.returncode}"
        raise FailClosed(f"readelf failed: {detail}")
    warning = proc.stderr.decode("utf-8", "replace").strip()
    if warning:
        raise FailClosed(f"readelf warning: {warning}")
    try:
        stdout = proc.stdout.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise FailClosed(f"readelf output is not UTF-8: {exc}")
    return parse_version_info(stdout)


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
