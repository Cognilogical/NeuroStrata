#!/usr/bin/env python3
"""Fail when zstd-sys builds a different zstd than the one lbug bundles.

lbug's static library carries its own copy of zstd, and zstd-sys (pulled in
by the zstd crate, which tantivy and src/compression use) builds another.
On Windows MSVC keeps the first definition of each duplicated ZSTD_ symbol
(warning LNK4006) and takes the rest from zstd-sys, so two different zstd
versions end up mixed in one binary. Keeping both at the same zstd release
makes the duplicates the same zstd release (not the same build: see building.md). This check fails when a lbug or zstd
bump breaks that, before a mixed binary ships. LBUG_VERSION picks the prebuilt
engine archive the binary actually links, so it also checks the one pin every
build uses: .cargo/config.toml's forced [env] LBUG_VERSION, which must name the
lbug in Cargo.lock. Workflows and build scripts may not name LBUG_VERSION, the
lbug variables that pick another archive or source tree (OTHER_ARCHIVE below),
or ZSTD_SYS_USE_PKG_CONFIG, and the config may not set those either; zstd-sys
may not be built with a feature that skips its vendored zstd.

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

# After comments are removed: a plain decimal, then nothing. `7+1` is not a version.
DEFINE = re.compile(
    r"^\s*#\s*define\s+ZSTD_VERSION_(MAJOR|MINOR|RELEASE)\s+(\d+)\s*$", re.M
)
UNREADABLE = "unreadable"


def header_version(header: pathlib.Path) -> str | None:
    if not header.is_file():
        return None
    text = header.read_text(encoding="utf-8", errors="replace")
    # Comments removed first, so a commented-out define is not read and a
    # comment cannot hide the rest of a line.
    # One pass, so whichever comment starts first wins, as in C.
    text = re.sub(r"/\*.*?\*/|//[^\n]*", " ", text, flags=re.S)
    found = DEFINE.findall(text)
    parts = dict(found)
    if len(found) != len(parts):
        return UNREADABLE  # a define given twice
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
# lbug variables that make it link an archive or build a source tree other than
# the release LBUG_VERSION names. A plain source build (LBUG_BUILD_FROM_SOURCE)
# compiles the crate's own lbug-src, whose zstd this check reads, so it is allowed.
OTHER_ARCHIVE = (
    "LBUG_PRECOMPILED_RUN_ID",
    "LBUG_LIBRARY_DIR",
    "LBUG_SOURCE_DIR",
    "LBUG_GITHUB_REPOSITORY",
)
# .cargo/config.toml is the one place these are set, so the workflows and build
# scripts may not name them at all, in any case, comments included: env names
# are case-insensitive on Windows, and YAML, shell, PowerShell and Cargo each
# have several ways to set one, so no syntax is parsed.
# ZSTD_SYS_USE_PKG_CONFIG makes zstd-sys link a system zstd instead of the
# vendored one this check reads.
OTHER_ZSTD = ("ZSTD_SYS_USE_PKG_CONFIG",)
MENTION = re.compile(
    # No word boundaries: `\nZSTD_SYS_USE_PKG_CONFIG=1` in a printf string must count.
    "(" + "|".join(("LBUG_VERSION",) + OTHER_ARCHIVE + OTHER_ZSTD) + ")", re.IGNORECASE
)
# zstd-sys features that skip the vendored zstd.
NON_VENDORED_FEATURES = {"pkg-config", "rust-backend"}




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
    keys = {}
    for k in env:
        keys.setdefault(k.upper(), []).append(k)
    for name in OTHER_ARCHIVE + OTHER_ZSTD:
        if name in keys:
            what = "another engine archive" if name in OTHER_ARCHIVE else "a system zstd"
            return None, f".cargo/config.toml sets {keys[name][0]}, which links {what}"
    if keys.get("LBUG_VERSION", ["LBUG_VERSION"]) != ["LBUG_VERSION"]:
        return None, ".cargo/config.toml must set LBUG_VERSION once, under that exact name"
    entry = env.get("LBUG_VERSION")
    if not isinstance(entry, dict) or not entry.get("force") or not isinstance(entry.get("value"), str):
        return None, (
            ".cargo/config.toml must pin the engine for every build: "
            '[env] LBUG_VERSION = { value = "<lbug version>", force = true }'
        )
    return entry["value"], None


def pinned_files(root: pathlib.Path) -> list[pathlib.Path]:
    """Files that run builds: the workflows and the repo's build scripts."""
    files = sorted((root / ".github" / "workflows").glob("*.y*ml"))
    files += [p for p in (root / "scripts" / "build.sh", root / "scripts" / "build.ps1") if p.is_file()]
    return files


def mentions(root: pathlib.Path) -> list[str]:
    """Each place a workflow or build script names an engine variable."""
    hits = []
    for f in pinned_files(root):
        for n, line in enumerate(f.read_text(encoding="utf-8").splitlines(), 1):
            for name in MENTION.findall(line):
                hits.append(f"{f.name}:{n} names {name}")
    return hits


def zstd_sys_zstd(zstd_sys_dir: pathlib.Path) -> str | None:
    return header_version(zstd_sys_dir / "zstd" / "lib" / "zstd.h")


# Resolved for Windows, the platform where the two zstd copies meet, so a
# target-specific feature there is the one that counts.
CARGO_METADATA = [
    "cargo", "metadata", "--format-version", "1", "--locked",
    "--filter-platform", "x86_64-pc-windows-msvc",
]


def zstd_sys_features(meta: dict) -> set[str]:
    """zstd-sys's resolved features in `cargo metadata` output."""
    ids = {p["id"] for p in meta["packages"] if p["name"] == "zstd-sys"}
    features: set[str] = set()
    for node in (meta.get("resolve") or {}).get("nodes", []):
        if node["id"] in ids:
            features.update(node.get("features", []))
    return features


def from_metadata(root: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path, set[str]]:
    out = subprocess.run(
        CARGO_METADATA,
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    meta = json.loads(out)
    ids = {}
    dirs: dict[str, list[pathlib.Path]] = {}
    for pkg in meta["packages"]:
        if pkg["name"] == "zstd-sys":
            ids[pkg["id"]] = pkg["name"]
        if pkg["name"] in ("lbug", "zstd-sys"):
            dirs.setdefault(pkg["name"], []).append(pathlib.Path(pkg["manifest_path"]).parent)
    for name in ("lbug", "zstd-sys"):
        if len(dirs.get(name, [])) != 1:
            sys.exit(f"FAIL: expected exactly one {name} in Cargo.lock, found {len(dirs.get(name, []))}")
    return dirs["lbug"][0], dirs["zstd-sys"][0], zstd_sys_features(meta)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--root", default=".", type=pathlib.Path)
    ap.add_argument("--lbug-dir", type=pathlib.Path)
    ap.add_argument("--zstd-sys-dir", type=pathlib.Path)
    ap.add_argument("--zstd-sys-features", help="comma-separated; overrides cargo metadata (for tests)")
    args = ap.parse_args()

    if (args.lbug_dir is None) != (args.zstd_sys_dir is None):
        ap.error("--lbug-dir and --zstd-sys-dir go together")
    features: set[str] = set()
    if args.lbug_dir is None:
        lbug_dir, zstd_sys_dir, features = from_metadata(args.root)
    else:
        lbug_dir, zstd_sys_dir = args.lbug_dir, args.zstd_sys_dir
    if args.zstd_sys_features is not None:
        features = set(filter(None, args.zstd_sys_features.split(",")))
    # pkg-config only applies without `vendored` (zstd-sys build.rs).
    skipped = sorted(f for f in features & NON_VENDORED_FEATURES if not (f == "pkg-config" and "vendored" in features))
    if skipped:
        print(f"FAIL: zstd-sys is built with {', '.join(skipped)}, which skips the vendored zstd this check reads")
        return 1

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
    named = mentions(args.root)
    if named:
        print(
            f"FAIL: .cargo/config.toml is the one place the engine is chosen (lbug {pin}); "
            "workflows and build scripts must not set lbug's engine variables: " + "; ".join(named)
        )
        return 1
    print(f"zstd-match: OK (lbug {lbug_version}, engine pinned in .cargo/config.toml; zstd {bundled} on both sides)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
