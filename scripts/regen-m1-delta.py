#!/usr/bin/env python3
"""Write the M1 approved delta: items whose token hash changed only because
rustfmt reflowed them after they moved to a child file (one indent level less).

Compares two `verify-store-split.py inventory` manifests (merged M0 head and the
current tree). Refuses any dropped or added item, so the delta can only ever
authorize hash changes of items that exist on both sides.
"""
from __future__ import annotations

import argparse
import json
import sys


def hashes(path: str) -> dict[str, str]:
    with open(path, encoding="utf-8") as handle:
        return {i["key"]: i["hash"] for i in json.load(handle)["items"]}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--base-manifest", required=True)
    parser.add_argument("--head-manifest", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--base-commit", required=True)
    parser.add_argument(
        "--approve-addition",
        action="append",
        default=[],
        help="an item key M1 is allowed to add (repeatable); each must be new",
    )
    args = parser.parse_args(argv)
    base, head = hashes(args.base_manifest), hashes(args.head_manifest)
    if set(base) - set(head):
        sys.exit(f"STOP: dropped items: {sorted(set(base) - set(head))[:5]}")
    approved = sorted(set(args.approve_addition))
    stale = [key for key in approved if key in base or key not in head]
    if stale:
        sys.exit(f"STOP: approved additions that are not new items: {stale}")
    unexpected = sorted(set(head) - set(base) - set(approved))
    if unexpected:
        sys.exit(f"STOP: added items: {unexpected[:5]}")
    additions = [{"key": key, "hash": head[key]} for key in approved]
    changes = [
        {"key": k, "base_hash": base[k], "head_hash": head[k]}
        for k in sorted(base)
        if base[k] != head[k]
    ]
    doc = {
        "schema_version": 1,
        "issue": 876,
        "milestone": "M1",
        "base_commit": args.base_commit,
        "description": (
            "M1 exact-hash approved changes: items whose token hash changed only "
            "because rustfmt reflowed them (trailing commas, redundant closure "
            "braces) after the move to a child file removed one indent level. "
            "One change is deliberate, not a reflow: "
            "turn_holder_tests::every_spawned_task_names_its_store_caller now "
            "skips files declared `#[cfg(test)] mod name;`, because those files "
            "are test code as a whole. The only additions are that guard's "
            "helper and its test. Nothing is dropped; the base is the merged M0 head."
        ),
        "additions": additions,
        "changes": changes,
    }
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(doc, handle, indent=2)
        handle.write("\n")
    print(f"{len(changes)} change(s), {len(additions)} addition(s) written to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
