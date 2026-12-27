#!/usr/bin/env python3
"""Fail when zstd-sys builds a different zstd than the one lbug bundles.

lbug's static library carries its own copy of zstd, and zstd-sys (pulled in
by the zstd crate, which tantivy and src/compression use) builds another.
On Windows MSVC keeps the first definition of each duplicated ZSTD_ symbol
(warning LNK4006) and takes the rest from zstd-sys, so two different zstd
versions end up mixed in one binary. Keeping both at the same zstd release
makes the duplicates identical code. This check fails when a lbug or zstd
bump breaks that, before a mixed binary ships. LBUG_VERSION picks the prebuilt
engine archive the binary actually links, so it also checks the one pin every
build uses: .cargo/config.toml's forced [env] LBUG_VERSION, which must name the
lbug in Cargo.lock. No workflow or build script may set a second LBUG_VERSION,
and neither they nor the config may set the lbug variables that pick another
archive or source tree (OTHER_ARCHIVE below).

Usage:
  check-zstd-match.py                      # resolve both crates via cargo metadata
  check-zstd-match.py --lbug-dir D --zstd-sys-dir D   # explicit crate sources
"""

import argparse
import json
import pathlib
import re
import subprocess
import sys
import tomllib

DEFINE = re.compile(r"^\s*#\s*define\s+ZSTD_VERSION_(MAJOR|MINOR|RELEASE)\s+(\d+)", re.M)
UNREADABLE = "unreadable"


def header_version(header: pathlib.Path) -> str | None:
    if not header.is_file():
        return None
    parts = dict(DEFINE.findall(header.read_text(encoding="utf-8", errors="replace")))
    if {"MAJOR", "MINOR", "RELEASE"} <= parts.keys():
        return f"{parts['MAJOR']}.{parts['MINOR']}.{parts['RELEASE']}"
    # Present but without the three defines: never treat it as absent.
    return UNREADABLE


def lbug_zstd(lbug_dir: pathlib.Path) -> tuple[str | None, str | None]:
    """(version, problem): the zstd lbug bundles, from versions.txt and zstd.h.

    Both are read when both exist, and must agree."""
    third_party = lbug_dir / "lbug-src" / "third_party"
    listed = None
    versions = third_party / "versions.txt"
    if versions.is_file():
        for line in versions.read_text(encoding="utf-8").splitlines():
            key, _, value = line.strip().partition("=")
            if key.strip() == "zstd" and value.strip():
                listed = value.strip()
    header = header_version(third_party / "zstd" / "include" / "zstd.h")
    if header == UNREADABLE:
        return None, "lbug's zstd.h has no ZSTD_VERSION defines this check can read"
    if listed and header and listed != header:
        return None, f"lbug's versions.txt says zstd {listed} but its zstd.h says {header}"
    return listed or header, None


PACKAGE_VERSION = re.compile(r'^\[package\][^\[]*?^version\s*=\s*"([^"]+)"', re.M | re.S)
# An assignment, not a mention: `KEY:` in YAML or `KEY =` in TOML.
# lbug variables that make it link an archive or build a source tree other than
# the release LBUG_VERSION names. A plain source build (LBUG_BUILD_FROM_SOURCE)
# compiles the crate's own lbug-src, whose zstd this check reads, so it is allowed.
OTHER_ARCHIVE = (
    "LBUG_PRECOMPILED_RUN_ID",
    "LBUG_LIBRARY_DIR",
    "LBUG_SOURCE_DIR",
    "LBUG_GITHUB_REPOSITORY",
)
# Assignments in YAML (`KEY:`), shell (`KEY=`), PowerShell (`$env:KEY =`) and
# workflow expressions; a word boundary, not a list of prefixes.
RUN_ID = re.compile(
    r"""\b(""" + "|".join(OTHER_ARCHIVE) + r""")\b['"]?\s*(?:[:]|=(?!=))""", re.IGNORECASE
)


def code_part(line: str) -> str:
    """The line without a trailing comment: `#` at the start or after
    whitespace, outside quotes (YAML, shell and PowerShell agree on that)."""
    quote = None
    for i, c in enumerate(line):
        if quote:
            if c == quote:
                quote = None
        elif c in "'\"":
            quote = c
        elif c == "#" and (i == 0 or line[i - 1].isspace()):
            return line[:i]
    return line


def crate_version(crate_dir: pathlib.Path) -> str | None:
    manifest = crate_dir / "Cargo.toml"
    if not manifest.is_file():
        return None
    m = PACKAGE_VERSION.search(manifest.read_text(encoding="utf-8"))
    return m.group(1) if m else None


def cargo_config_pin(root: pathlib.Path) -> tuple[str | None, str | None]:
    """(version, problem) for the forced [env] LBUG_VERSION in .cargo/config.toml."""
    config = root / ".cargo" / "config.toml"
    if not config.is_file():
        return None, f"{config} is missing"
    env = tomllib.loads(config.read_text(encoding="utf-8")).get("env", {})
    for name in OTHER_ARCHIVE:
        if name in env:
            return None, f".cargo/config.toml sets {name}, which links another engine archive"
    entry = env.get("LBUG_VERSION")
    if not isinstance(entry, dict) or not entry.get("force") or not isinstance(entry.get("value"), str):
        return None, (
            ".cargo/config.toml must pin the engine for every build: "
            '[env] LBUG_VERSION = { value = "<lbug version>", force = true }'
        )
    return entry["value"], None


# A second LBUG_VERSION value: YAML `KEY: v`, shell `KEY=v`, PowerShell `$env:KEY = 'v'`.
# Windows environment names are case-insensitive; `env.` covers `--config env.KEY=...`.
SECOND_PIN = re.compile(
    r"""\bLBUG_VERSION\b['"]?\s*(?:[:]|=(?!=))\s*['"]?([^'",}\s#]+)""", re.IGNORECASE
)


def pinned_files(root: pathlib.Path) -> list[pathlib.Path]:
    """Files that run builds: the workflows and the repo's build scripts."""
    files = sorted((root / ".github" / "workflows").glob("*.y*ml"))
    files += [p for p in (root / "scripts" / "build.sh", root / "scripts" / "build.ps1") if p.is_file()]
    return files


def second_pins(root: pathlib.Path, pin: str) -> list[str]:
    """Any LBUG_VERSION set outside .cargo/config.toml with another value."""
    hits = []
    for f in pinned_files(root):
        for line in f.read_text(encoding="utf-8").splitlines():
            for v in SECOND_PIN.findall(code_part(line)):
                if v.upper() != pin.upper():
                    hits.append(f"{f.name} sets {v}")
    return hits


def run_id_workflows(root: pathlib.Path) -> list[str]:
    hits = []
    for wf in pinned_files(root):
        for line in wf.read_text(encoding="utf-8").splitlines():
            m = RUN_ID.search(code_part(line))
            if m:
                hits.append(f"{m.group(1)} in {wf.name}")
    return hits


def zstd_sys_zstd(zstd_sys_dir: pathlib.Path) -> str | None:
    return header_version(zstd_sys_dir / "zstd" / "lib" / "zstd.h")


def from_metadata(root: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path]:
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    dirs: dict[str, list[pathlib.Path]] = {}
    for pkg in json.loads(out)["packages"]:
        if pkg["name"] in ("lbug", "zstd-sys"):
            dirs.setdefault(pkg["name"], []).append(pathlib.Path(pkg["manifest_path"]).parent)
    for name in ("lbug", "zstd-sys"):
        if len(dirs.get(name, [])) != 1:
            sys.exit(f"FAIL: expected exactly one {name} in Cargo.lock, found {len(dirs.get(name, []))}")
    return dirs["lbug"][0], dirs["zstd-sys"][0]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--root", default=".", type=pathlib.Path)
    ap.add_argument("--lbug-dir", type=pathlib.Path)
    ap.add_argument("--zstd-sys-dir", type=pathlib.Path)
    args = ap.parse_args()

    if (args.lbug_dir is None) != (args.zstd_sys_dir is None):
        ap.error("--lbug-dir and --zstd-sys-dir go together")
    if args.lbug_dir is None:
        lbug_dir, zstd_sys_dir = from_metadata(args.root)
    else:
        lbug_dir, zstd_sys_dir = args.lbug_dir, args.zstd_sys_dir

    bundled, problem = lbug_zstd(lbug_dir)
    built = zstd_sys_zstd(zstd_sys_dir)
    if built == UNREADABLE:
        built = None
    if problem:
        print(f"FAIL: {problem}")
        return 1
    if bundled is None:
        print(f"FAIL: cannot read the zstd version lbug bundles under {lbug_dir}")
        return 1
    if built is None:
        print(f"FAIL: cannot read the zstd version zstd-sys builds under {zstd_sys_dir}")
        return 1
    if bundled != built:
        print(
            f"FAIL: lbug bundles zstd {bundled} but zstd-sys builds zstd {built}; "
            "on Windows the binary would mix both. Pick the zstd-sys release "
            f"<v>+zstd.{bundled}, a zstd-safe whose zstd-sys requirement allows it, and a zstd "
            "whose zstd-safe requirement allows that, then pin all three, top down: "
            "cargo update -p zstd --precise <a>; cargo update -p zstd-safe --precise <b>; "
            f"cargo update -p zstd-sys --precise <v>+zstd.{bundled}"
        )
        return 1
    lbug_version = crate_version(lbug_dir)
    if lbug_version is None:
        print(f"FAIL: cannot read the lbug crate version under {lbug_dir}")
        return 1
    pin, problem = cargo_config_pin(args.root)
    if problem:
        print(f"FAIL: {problem}")
        return 1
    if pin != lbug_version:
        print(
            f"FAIL: .cargo/config.toml pins the engine to lbug {pin}, but Cargo.lock has lbug "
            f"{lbug_version}; move LBUG_VERSION with the lbug crate"
        )
        return 1
    seconds = second_pins(args.root, pin)
    if seconds:
        print(
            f"FAIL: .cargo/config.toml is the one engine pin (lbug {pin}); a second value "
            "elsewhere would disagree with it: " + "; ".join(seconds)
        )
        return 1
    run_ids = run_id_workflows(args.root)
    if run_ids:
        print(f"FAIL: these link another engine archive than LBUG_VERSION names: {', '.join(run_ids)}")
        return 1
    print(f"zstd-match: OK (lbug {lbug_version}, engine pinned in .cargo/config.toml; zstd {bundled} on both sides)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
