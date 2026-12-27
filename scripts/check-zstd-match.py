#!/usr/bin/env python3
"""Fail when zstd-sys builds a different zstd than the one lbug bundles.

lbug's static library carries its own copy of zstd, and zstd-sys (pulled in
by the zstd crate, which tantivy and src/compression use) builds another.
On Windows MSVC keeps the first definition of each duplicated ZSTD_ symbol
(warning LNK4006) and takes the rest from zstd-sys, so two different zstd
versions end up mixed in one binary. Keeping both at the same zstd release
makes the duplicates identical code. This check fails when a lbug or zstd
bump breaks that, before a mixed binary ships. It also checks that every
LBUG_VERSION a workflow sets names the lbug in Cargo.lock, because that
variable picks the prebuilt engine archive the binary actually links.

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
# Block (`LBUG_VERSION: x`), flow (`{LBUG_VERSION: x}`) and quoted-key forms.
WORKFLOW_PIN = re.compile(r"""(?:^|[\s{,])['"]?LBUG_VERSION['"]?\s*:\s*['"]?([^'",}\s#]+)""")
RUN_ID = re.compile(r"""(?:^|[\s{,])['"]?LBUG_PRECOMPILED_RUN_ID['"]?\s*:""")


def crate_version(crate_dir: pathlib.Path) -> str | None:
    manifest = crate_dir / "Cargo.toml"
    if not manifest.is_file():
        return None
    m = PACKAGE_VERSION.search(manifest.read_text(encoding="utf-8"))
    return m.group(1) if m else None


def workflow_pins(root: pathlib.Path) -> list[tuple[str, str]]:
    """(file, version) for every LBUG_VERSION the workflows set.

    LBUG_VERSION picks the prebuilt engine archive, whose bundled zstd is what
    the binary links, so it must name the lbug crate in Cargo.lock."""
    pins = []
    for wf in sorted((root / ".github" / "workflows").glob("*.y*ml")):
        for line in wf.read_text(encoding="utf-8").splitlines():
            if line.lstrip().startswith("#"):
                continue
            for v in WORKFLOW_PIN.findall(line):
                pins.append((wf.name, v))
            if RUN_ID.search(line):
                pins.append((wf.name, "LBUG_PRECOMPILED_RUN_ID"))
    return pins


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
    pins = workflow_pins(args.root)
    if not pins:
        print("FAIL: no workflow sets LBUG_VERSION; unset, lbug downloads the newest engine")
        return 1
    stray = [f"{f} sets {v}" for f, v in pins if v != lbug_version]
    if stray:
        print(
            f"FAIL: LBUG_VERSION picks the prebuilt engine, but Cargo.lock has lbug {lbug_version}: "
            + "; ".join(stray)
        )
        return 1
    print(
        f"zstd-match: OK (lbug {lbug_version} and zstd-sys both use zstd {bundled}; "
        f"{len(pins)} workflow LBUG_VERSION pins match)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
