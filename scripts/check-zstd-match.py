#!/usr/bin/env python3
"""Fail when zstd-sys builds a different zstd than the one lbug bundles.

lbug's static library carries its own copy of zstd, and zstd-sys (pulled in
by the zstd crate, which tantivy and src/compression use) builds another.
On Windows MSVC keeps the first definition of each duplicated ZSTD_ symbol
(warning LNK4006) and takes the rest from zstd-sys, so two different zstd
versions end up mixed in one binary. Keeping both at the same zstd release
makes the duplicates identical code. This check fails when a lbug or zstd
bump breaks that, before a mixed binary ships.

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

DEFINE = re.compile(r"^#define\s+ZSTD_VERSION_(MAJOR|MINOR|RELEASE)\s+(\d+)", re.M)


def header_version(header: pathlib.Path) -> str | None:
    if not header.is_file():
        return None
    parts = dict(DEFINE.findall(header.read_text(encoding="utf-8", errors="replace")))
    if {"MAJOR", "MINOR", "RELEASE"} <= parts.keys():
        return f"{parts['MAJOR']}.{parts['MINOR']}.{parts['RELEASE']}"
    return None


def lbug_zstd(lbug_dir: pathlib.Path) -> str | None:
    third_party = lbug_dir / "lbug-src" / "third_party"
    versions = third_party / "versions.txt"
    if versions.is_file():
        for line in versions.read_text(encoding="utf-8").splitlines():
            key, _, value = line.strip().partition("=")
            if key.strip() == "zstd" and value.strip():
                return value.strip()
    return header_version(third_party / "zstd" / "include" / "zstd.h")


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

    bundled = lbug_zstd(lbug_dir)
    built = zstd_sys_zstd(zstd_sys_dir)
    if bundled is None:
        print(f"FAIL: cannot read the zstd version lbug bundles under {lbug_dir}")
        return 1
    if built is None:
        print(f"FAIL: cannot read the zstd version zstd-sys builds under {zstd_sys_dir}")
        return 1
    if bundled != built:
        print(
            f"FAIL: lbug bundles zstd {bundled} but zstd-sys builds zstd {built}; "
            "on Windows the binary would mix both. Pin zstd / zstd-safe / zstd-sys in "
            f"Cargo.lock to the releases that build zstd {bundled} "
            "(cargo update -p zstd-sys --precise <version>+zstd." + bundled + ")."
        )
        return 1
    print(f"zstd-match: OK (lbug and zstd-sys both use zstd {bundled})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
