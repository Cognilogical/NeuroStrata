#!/usr/bin/env python3
"""Conservation gate for store production moves (Refs #877 #878 #879).

A green run proves: (1) every base item appears exactly once, at its mapped key,
with the same token hash, unless a `changes` entry names both hashes; (2) a
listed change differs only in visibility tokens; (3) the only new items are
`mod` and `use` items, each listed with its hash; (4) no current item is claimed
twice; (5) a moved item lands in a module that held no items at base; (6) every
move-map, addition and change entry is used; (7) every receiving module is
declared by a `mod` item in its parent; (8) a newly added destination `mod`
carries no attributes.

`verify-store-split.py` parses and hashes the items; this script never
re-implements that parser. Name, trait-method and macro resolution stay with
`rustc`, clippy, the tests and two reviewers who read every listed addition.

    verify-store-move.py --base <manifest|root> --root . \\
        --move-map <map.json> --delta <delta.json>
    verify-store-move.py ci --base-ref <ref> [--root .]

`ci` is opt-in by marker: a change that adds or modifies
`docs/superpowers/plans/*-move-map.json` (with its sibling `*-move-delta.json`)
verifies HEAD against the merge base with that map and delta. Any other change
prints `no store slice in this change` and exits 0.
"""
import argparse
import importlib.util
import json
import re
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

MARKER = re.compile(r"^docs/superpowers/plans/[^/]+-move-map\.json$")
STORE_MODULE = "store::ladybug"
ADDED_KINDS = ("mod", "use")
CHANGE_FIELDS = {"from_key", "to_key", "from_hash", "to_hash", "reason"}


class MoveError(Exception):
    pass


def _load_split():
    path = Path(__file__).resolve().with_name("verify-store-split.py")
    spec = importlib.util.spec_from_file_location("verify_store_split", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SPLIT = _load_split()


def _strict_object(pairs):
    seen = {}
    for key, value in pairs:
        if key in seen:
            raise MoveError(f"duplicate JSON key: {key}")
        seen[key] = value
    return seen


def _read_json(path, label):
    target = Path(path)
    if not target.is_file():
        raise MoveError(f"missing {label}: {target}")
    try:
        text = target.read_text(encoding="utf-8")
        return json.loads(
            text,
            object_pairs_hook=_strict_object,
            parse_constant=lambda value: (_ for _ in ()).throw(
                MoveError(f"non-JSON number in {label}: {value}")
            ),
        )
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise MoveError(f"cannot read {label} {target}: {exc}") from exc


def _is_hash(value):
    return isinstance(value, str) and len(value) == 64 and all(
        char in "0123456789abcdef" for char in value
    )


def load_move_map(path):
    doc = _read_json(path, "move-map")
    if not isinstance(doc, dict) or not isinstance(doc.get("renames"), dict):
        raise MoveError("malformed move-map: expected an object with a 'renames' object")
    renames = {}
    for old, new in doc["renames"].items():
        if not isinstance(old, str) or not isinstance(new, str) or not old or not new:
            raise MoveError("malformed move-map: renames must map non-empty strings")
        renames[old] = new
    return renames


def load_delta(path):
    doc = _read_json(path, "delta")
    if not isinstance(doc, dict):
        raise MoveError("malformed delta: top level must be a JSON object")
    for section in ("additions", "changes"):
        if not isinstance(doc.get(section), list):
            raise MoveError(f"malformed delta: {section} must be a list")
    additions, changes = {}, {}
    for index, entry in enumerate(doc["additions"]):
        if not isinstance(entry, dict) or set(entry) != {"key", "hash"}:
            raise MoveError(f"malformed delta addition {index}: expected key and hash")
        if not isinstance(entry["key"], str) or not entry["key"] or not _is_hash(entry["hash"]):
            raise MoveError(f"malformed delta addition {index}: invalid key or hash")
        additions[entry["key"]] = entry["hash"]
    for index, entry in enumerate(doc["changes"]):
        if not isinstance(entry, dict) or set(entry) != CHANGE_FIELDS:
            raise MoveError(f"malformed delta change {index}: expected {sorted(CHANGE_FIELDS)}")
        if not all(isinstance(entry[field], str) and entry[field] for field in CHANGE_FIELDS):
            raise MoveError(f"malformed delta change {index}: empty field")
        if not _is_hash(entry["from_hash"]) or not _is_hash(entry["to_hash"]):
            raise MoveError(f"malformed delta change {index}: invalid hash")
        changes[entry["from_key"]] = entry
    return additions, changes


def _scan(root):
    try:
        return SPLIT._scan_root_with_tokens(str(root))
    except SPLIT.VerifierError as exc:
        raise MoveError(str(exc)) from exc


def load_base(path):
    """Return (items, tokens) for a manifest file or a base source root."""
    if Path(path).is_dir():
        return _scan(path)
    raw = _read_json(path, "base manifest")
    if not isinstance(raw, dict) or not isinstance(raw.get("items"), list) or not raw["items"]:
        raise MoveError("malformed base manifest: expected a non-empty 'items' list")
    items, seen = [], set()
    for index, item in enumerate(raw["items"]):
        if not isinstance(item, dict) or not {"kind", "key", "hash"} <= set(item):
            raise MoveError(f"malformed base manifest item {index}: expected kind, key, hash")
        if item["key"] in seen:
            raise MoveError(f"duplicate key in base manifest: {item['key']}")
        seen.add(item["key"])
        item.setdefault("module", item["key"].split(":", 1)[-1].rsplit("::", 1)[0])
        items.append(item)
    return items, None


def strip_visibility(tokens):
    """Token texts with every `pub`/`pub(..)` group removed."""
    texts, index = [], 0
    while index < len(tokens):
        if tokens[index].text == "pub":
            index += 1
            if index < len(tokens) and tokens[index].text == "(":
                index = SPLIT.match_delim(tokens, index)
            continue
        texts.append(tokens[index].text)
        index += 1
    return texts


def _declaration_failures(dest, current, base_keys, tokens):
    """Rules 7 and 8: the receiving module is declared, without attributes."""
    failures, chain = [], dest
    while chain != STORE_MODULE and chain.startswith(STORE_MODULE + "::"):
        parent, _, leaf = chain.rpartition("::")
        key = f"mod:{parent}::{leaf}"
        item = current.get(key)
        if item is None or item["kind"] != "mod":
            failures.append(f"orphan module: {dest} is not declared by '{key}' in module {parent}")
            return failures
        if key not in base_keys and "#" in [token.text for token in tokens[key]]:
            failures.append(
                f"new module declaration {key} must carry no attributes "
                "(no #[cfg(..)], no #[path]) so moved code cannot be compiled out"
            )
        chain = parent
    if chain != STORE_MODULE:
        failures.append(f"module outside {STORE_MODULE}: {dest}")
    return failures


def verify(base_path, root, renames, additions, changes):
    base_items, base_tokens = load_base(base_path)
    current_items, current_tokens = _scan(root)
    base = {item["key"]: item for item in base_items}
    current = {item["key"]: item for item in current_items}
    if len(current) != len(current_items):
        raise MoveError("duplicate item key in the current tree")
    base_modules = {item["module"] for item in base_items}
    failures, claimed, used, destinations = [], {}, set(), set()

    for item in sorted(base_items, key=lambda entry: entry["key"]):
        old_key = item["key"]
        new_key = renames.get(old_key, old_key)
        change = changes.get(old_key)
        if change is not None:
            used.add(("changes", old_key))
            if change["to_key"] != new_key:
                failures.append(
                    f"change {old_key}: to_key {change['to_key']} does not match the "
                    f"move-map target {new_key}"
                )
                continue
        target = current.get(new_key)
        if target is None:
            failures.append(f"missing item: {new_key} (base item {old_key})")
            continue
        if new_key in claimed:
            failures.append(f"duplicate item: {new_key} is claimed by both {claimed[new_key]} and {old_key}")
            continue
        claimed[new_key] = old_key
        if new_key != old_key:
            used.add(("renames", old_key))
        if change is not None:
            if item["hash"] != change["from_hash"]:
                failures.append(f"change {old_key}: from_hash does not match the base manifest (base has {item['hash']})")
            elif target["hash"] != change["to_hash"]:
                failures.append(f"change {new_key}: to_hash does not match the current tree (tree has {target['hash']})")
            elif target["hash"] == item["hash"]:
                failures.append(f"stale change: {new_key} still has its base hash")
            elif base_tokens is None or not current_tokens.get(new_key):
                failures.append(
                    f"change {new_key}: cannot read the base tokens, so the visibility-only "
                    "rule is unprovable; pass the base source root as --base"
                )
            elif strip_visibility(base_tokens[old_key]) != strip_visibility(current_tokens[new_key]):
                failures.append(
                    f"change {new_key}: base and current items differ beyond visibility tokens"
                )
        elif target["hash"] != item["hash"]:
            failures.append(
                f"changed item: {new_key} hashes to {target['hash']}, the base item to "
                f"{item['hash']}, and the delta lists no change for it"
            )
        if target["module"] != item["module"]:
            destinations.add(target["module"])
            if target["module"] in base_modules:
                failures.append(
                    f"populated module: {new_key} moves into {target['module']}, which held "
                    "items in the base manifest"
                )

    for item in current_items:
        key = item["key"]
        if key in claimed:
            continue
        digest = additions.get(key)
        if digest is None:
            failures.append(
                f"unlisted item: {key} (kind {item['kind']}) is absent from the base "
                "manifest and is not a listed addition"
            )
            continue
        used.add(("additions", key))
        if digest != item["hash"]:
            failures.append(f"addition {key}: listed hash does not match the current tree (tree has {item['hash']})")
        elif item["kind"] not in ADDED_KINDS:
            failures.append(f"addition {key} has kind '{item['kind']}'; only 'mod' and 'use' items may be added")

    for old_key in sorted(renames):
        if ("renames", old_key) not in used:
            failures.append(f"unused move-map entry: {old_key} -> {renames[old_key]} (not a base item that moved)")
    for key in sorted(additions):
        if ("additions", key) not in used:
            failures.append(f"unused addition: {key} (not an added item in the tree)")
    for key in sorted(changes):
        if ("changes", key) not in used:
            failures.append(f"unused change: {key} (not a base item)")
    for dest in sorted(destinations):
        failures.extend(_declaration_failures(dest, current, set(base), current_tokens))

    if failures:
        for failure in failures:
            print(f"FAIL: {failure}", file=sys.stderr)
        return 1
    for key in sorted(key for kind, key in used if kind == "additions"):
        print(f"added: {key}")
    for key in sorted(changes):
        change = changes[key]
        print(f"change: {change['from_key']} -> {change['to_key']} ({change['reason']})")
    print(
        f"verify-store-move: OK ({len(base_items)} base items conserved, "
        f"{sum(1 for kind, _ in used if kind == 'renames')} moved, "
        f"{len(additions)} added, {len(changes)} changed)"
    )
    return 0


def _git(root, *args):
    return subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True, check=True)


def run_ci(base_ref, root):
    root = Path(root).resolve()
    merge_base = _git(root, "merge-base", base_ref, "HEAD").stdout.strip()
    if not merge_base:
        raise MoveError(f"no merge base between {base_ref} and HEAD")
    changed = _git(root, "diff", "--name-only", merge_base, "HEAD").stdout.split()
    markers = sorted(path for path in changed if MARKER.match(path) and (root / path).is_file())
    if not markers:
        print("no store slice in this change")
        return 0
    if len(markers) > 1:
        raise MoveError(f"more than one move-map marker in this change: {markers}")
    marker = markers[0]
    delta_rel = marker[: -len("-move-map.json")] + "-move-delta.json"
    if not (root / delta_rel).is_file():
        raise MoveError(f"move-map marker {marker} has no sibling {delta_rel}")
    with tempfile.TemporaryDirectory(prefix="store-move-base-") as tmp:
        archive = Path(tmp) / "base.tar"
        _git(root, "archive", "--format=tar", f"--output={archive}", merge_base)
        base_dir = Path(tmp) / "base"
        base_dir.mkdir()
        with tarfile.open(archive) as tar:
            tar.extractall(base_dir, filter="data")
        return verify(base_dir, root, load_move_map(root / marker), *load_delta(root / delta_rel))


def main(argv=None):
    parser = argparse.ArgumentParser(prog="verify-store-move.py", description=__doc__.splitlines()[0])
    parser.add_argument("mode", nargs="?", choices=["verify", "ci"], default="verify")
    parser.add_argument("--base", help="base manifest JSON or base source root")
    parser.add_argument("--root", default=".", help="tree to verify (default: .)")
    parser.add_argument("--move-map", dest="move_map", help="move-map JSON")
    parser.add_argument("--delta", help="delta JSON")
    parser.add_argument("--base-ref", dest="base_ref", help="ci mode: the ref to merge-base against")
    args = parser.parse_args(argv)
    try:
        if args.mode == "ci":
            if not args.base_ref:
                parser.error("ci mode needs --base-ref")
            return run_ci(args.base_ref, args.root)
        missing = [name for name in ("base", "move_map", "delta") if not getattr(args, name)]
        if missing:
            parser.error(f"missing --{' --'.join(missing)}")
        return verify(args.base, args.root, load_move_map(args.move_map), *load_delta(args.delta))
    except (MoveError, SPLIT.VerifierError, subprocess.CalledProcessError) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
