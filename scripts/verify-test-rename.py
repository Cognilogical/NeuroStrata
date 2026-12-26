#!/usr/bin/env python3
"""Verify a test rename: compare base and head test lists against a rename map.

Spec item 4.1 (E2) of
docs/superpowers/specs/2026-12-25-ladybug-m51-tooling-design.md.
Nothing compares a base list to a head list, so a rename that drops a test
is invisible; this check makes it visible.

    python3 -I scripts/verify-test-rename.py \
      --old-list OLD --new-list NEW \
      --old-ignored OLD_IGNORED --new-ignored NEW_IGNORED \
      --map MAP

The four lists are cargo `-- --list` captures: one `<full path>: test` line
per test, any other line (the count footer) ignored. The map is
`{"schema_version": 1, "base_commit": "<sha>", "renames": {"<old>": "<new>"}}`.

Exit 0    every rule holds; prints `names: <n> mapped, <m> ignored`.
Exit 1    a rule failed; one `error: <rule>: <detail>` line per problem.
Exit 2    unusable input: a missing or empty list, a name repeated inside
          one list, or a malformed map.

Rules: each old name has one entry (`unmapped:`); no entry names a test
absent from the old list (`stale map entry:`); no two olds share a target
(`duplicate:`); every target is in the new list (`dropped:`); every new name
is some target (`added:`); mapped old-ignored equals new-ignored
(`newly ignored:`, `no longer ignored:`).

Nothing is written: the tool reads five files and reports. Standard library
only; checks never run cargo.
"""

from __future__ import annotations

import argparse
import importlib.util
import sys
from pathlib import Path

TEST_SUFFIX = ": test"

SCRIPT_DIR = Path(__file__).resolve().parent


def _load_attrs():
    """The shared strict-JSON loader, imported by path (python3 -I scripts/..)."""
    module = sys.modules.get("store_rust_attrs")
    if module is not None:
        return module
    spec = importlib.util.spec_from_file_location(
        "store_rust_attrs", SCRIPT_DIR / "store_rust_attrs.py"
    )
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot import store_rust_attrs: {SCRIPT_DIR}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["store_rust_attrs"] = module
    spec.loader.exec_module(module)
    return module


class UnusableInput(Exception):
    """The input cannot be checked: exit 2."""


def load_list(path: str, *, allow_empty: bool) -> list[str]:
    """Parse a cargo `-- --list` capture into test names.

    Only lines ending in `: test` carry a name; the suffix is stripped and
    every other line (cargo's count footer) is ignored. The file must be
    valid UTF-8.
    """
    file = Path(path)
    if not file.is_file():
        raise UnusableInput(f"missing list: {path}")
    try:
        raw = file.read_bytes()
    except OSError as exc:
        raise UnusableInput(f"cannot read list {path}: {exc}") from exc
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise UnusableInput(f"list {path} is not valid UTF-8: {exc}") from exc

    names: list[str] = []
    for line in text.splitlines():
        if line.endswith(TEST_SUFFIX):
            names.append(line[: -len(TEST_SUFFIX)])

    if not names and not allow_empty:
        raise UnusableInput(f"empty list: {path}")

    seen: set[str] = set()
    for name in names:
        if name in seen:
            raise UnusableInput(f"repeated name in {path}: {name}")
        seen.add(name)
    return names


def load_map(path: str) -> dict[str, str]:
    """Load the rename map and return its `renames` object (strict JSON)."""
    file = Path(path)
    if not file.is_file():
        raise UnusableInput(f"missing map: {path}")
    attrs = _load_attrs()
    try:
        document = attrs.load_strict_json(file, "map")
    except attrs.StrictJsonError as exc:
        raise UnusableInput(str(exc)) from exc

    if not isinstance(document, dict) or "renames" not in document:
        raise UnusableInput(f"malformed map {path}: missing 'renames'")
    renames = document["renames"]
    if not isinstance(renames, dict):
        raise UnusableInput(f"malformed map {path}: 'renames' is not an object")
    for key, value in renames.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise UnusableInput(
                f"malformed map {path}: non-string entry {key!r}: {value!r}"
            )
    return renames


def verify(
    old_names: list[str],
    new_names: list[str],
    old_ignored: list[str],
    new_ignored: list[str],
    renames: dict[str, str],
) -> list[str]:
    """Apply every rule; return the list of `rule: detail` problems."""
    errors: list[str] = []
    old_set = set(old_names)
    new_set = set(new_names)

    # Each old name has one entry — runnable and ignored alike.
    seen_olds: set[str] = set()
    for name in list(old_names) + list(old_ignored):
        if name in seen_olds:
            continue
        seen_olds.add(name)
        if name not in renames:
            errors.append(f"unmapped: {name}")

    # No entry names a test absent from the old list.
    for key in sorted(renames):
        if key not in old_set:
            errors.append(f"stale map entry: {key}")

    # No two olds share a target.
    target_to_olds: dict[str, list[str]] = {}
    for old, new in renames.items():
        if old in old_set:
            target_to_olds.setdefault(new, []).append(old)
    for target in sorted(target_to_olds):
        olds = target_to_olds[target]
        if len(olds) > 1:
            errors.append(f"duplicate: {target} from {olds[0]} and {olds[1]}")

    # Every target is in the new list.
    for old in old_names:
        target = renames.get(old)
        if target is not None and target not in new_set:
            errors.append(f"dropped: {old} -> {target}")

    # Every new name is some target — runnable and ignored alike, so a
    # new-ignored name no entry targets is `added` even when it is absent
    # from the runnable list.
    targets = set(renames.values())
    seen_new: set[str] = set()
    for name in list(new_names) + list(new_ignored):
        if name in seen_new:
            continue
        seen_new.add(name)
        if name not in targets:
            errors.append(f"added: {name}")

    # Mapped old-ignored equals new-ignored.
    mapped_old_ignored = {
        renames[name] for name in old_ignored if name in renames
    }
    new_ignored_set = set(new_ignored)
    for name in sorted(new_ignored_set - mapped_old_ignored):
        errors.append(f"newly ignored: {name}")
    for name in sorted(mapped_old_ignored - new_ignored_set):
        errors.append(f"no longer ignored: {name}")

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify a test rename against a rename map."
    )
    parser.add_argument("--old-list", required=True)
    parser.add_argument("--new-list", required=True)
    parser.add_argument("--old-ignored", required=True)
    parser.add_argument("--new-ignored", required=True)
    parser.add_argument("--map", required=True)
    args = parser.parse_args(argv)

    try:
        old_names = load_list(args.old_list, allow_empty=False)
        new_names = load_list(args.new_list, allow_empty=False)
        old_ignored = load_list(args.old_ignored, allow_empty=True)
        new_ignored = load_list(args.new_ignored, allow_empty=True)
        renames = load_map(args.map)
    except UnusableInput as exc:
        print(f"error: unusable input: {exc}", file=sys.stderr)
        return 2

    errors = verify(old_names, new_names, old_ignored, new_ignored, renames)
    if errors:
        for error in sorted(errors):
            print(f"error: {error}")
        return 1

    mapped = sum(1 for name in old_names if name in renames)
    new_ignored_set = set(new_ignored)
    ignored = sum(
        1
        for name in old_ignored
        if name in renames and renames[name] in new_ignored_set
    )
    print(f"names: {mapped} mapped, {ignored} ignored")
    return 0


if __name__ == "__main__":
    sys.exit(main())
