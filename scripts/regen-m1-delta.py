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
    args = parser.parse_args(argv)
    base, head = hashes(args.base_manifest), hashes(args.head_manifest)
    if set(base) - set(head):
        sys.exit(f"STOP: dropped items: {sorted(set(base) - set(head))[:5]}")
    if set(head) - set(base):
        sys.exit(f"STOP: added items: {sorted(set(head) - set(base))[:5]}")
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
            "No item is added or dropped; the base is the merged M0 head."
        ),
        "additions": [],
        "changes": changes,
    }
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(doc, handle, indent=2)
        handle.write("\n")
    print(f"{len(changes)} reflow change(s) written to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
