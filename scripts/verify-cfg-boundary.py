#!/usr/bin/env python3
"""Verify the cfg(test) boundary of the ladybug store (spec section 4.3).

Imports the tokenizer, module tree, item scan and test-file predicate from
verify-store-split.py by path; writes no second parser. Exit 0 pass, 1 a rule
failed or the input is unusable.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import sys
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
VERIFIER_PATH = SCRIPT_DIR / "verify-store-split.py"
PINNED_BASE = "675ca3eb"
ROOT_REL = "src/store/ladybug.rs"
ROOT_MODULE = "store::ladybug"
TESTS_MODULE = "store::ladybug::tests"

_verifier = None


def load_verifier():
    """Import verify-store-split.py from this script's directory."""
    global _verifier
    if _verifier is not None:
        return _verifier
    if not VERIFIER_PATH.is_file():
        raise FileNotFoundError(f"missing verifier: {VERIFIER_PATH}")
    spec = importlib.util.spec_from_file_location("verify_store_split", VERIFIER_PATH)
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot import verifier: {VERIFIER_PATH}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["verify_store_split"] = module
    spec.loader.exec_module(module)
    _verifier = module
    return module


class BoundaryError(Exception):
    """A deterministic, user-facing boundary failure."""


def _norm(verifier, text: str) -> str:
    return verifier._normalized_ident_text(text)


# ---------------------------------------------------------------------------
# Attribute parsing over item tokens
# ---------------------------------------------------------------------------


def _iter_attr_bodies(verifier, tokens):
    """Yield the token list inside each #[...] attribute in *tokens*."""
    i = 0
    n = len(tokens)
    while i < n:
        if (
            tokens[i].text == "#"
            and i + 1 < n
            and tokens[i + 1].text == "["
        ):
            close = verifier.match_delim(tokens, i + 1)
            yield tokens[i + 2 : close - 1]
            i = close
        else:
            i += 1


def _attr_path_idents(body) -> list[str]:
    """Idents forming the attribute path, e.g. ['tokio', 'test']."""
    idents: list[str] = []
    expect_ident = True
    for tok in body:
        if tok.kind == "ident":
            if expect_ident:
                idents.append(tok.text)
                expect_ident = False
        elif tok.text == "::":
            expect_ident = True
        else:
            break
    return idents


def _cfg_predicate_tokens(body):
    """Token list inside cfg(...) if *body* is a cfg attribute, else None."""
    if not body or body[0].kind != "ident" or body[0].text != "cfg":
        return None
    if len(body) < 2 or body[1].text != "(":
        return None
    # body[-1] is the closing ')'
    return body[2:-1]


def _predicate_mentions_test(verifier, pred_tokens) -> bool:
    """Whether the cfg predicate mentions the ident `test` at any depth."""
    for tok in pred_tokens:
        if tok.kind == "ident" and _norm(verifier, tok.text) == "test":
            return True
    return False


def _collapse_pred(pred_tokens) -> str:
    """Whitespace-collapsed predicate text."""
    return "".join(tok.text for tok in pred_tokens)


def _is_exact_cfg_test(body) -> bool:
    """Whether *body* is exactly cfg(test)."""
    pred = _cfg_predicate_tokens(body)
    if pred is None or len(pred) != 1:
        return False
    return pred[0].kind == "ident" and pred[0].text == "test"


def _is_test_attribute(body) -> bool:
    """Whether *body* is a #[test] / #[tokio::test]-style attribute."""
    if body and body[0].text == "::":
        body = body[1:]
    if not body:
        return False
    first = body[0]
    if first.kind != "ident":
        return False
    if first.text in ("cfg", "cfg_attr"):
        return False
    idents = _attr_path_idents(body)
    if not idents:
        return False
    return idents[-1] == "test"


# ---------------------------------------------------------------------------
# Site collection
# ---------------------------------------------------------------------------


def _collect_sites(verifier, items, tokens_by_key) -> list[dict]:
    """All (path, item, cfg) sites: items with a cfg predicate mentioning test."""
    sites: list[dict] = []
    for item in items:
        tokens = tokens_by_key[item["key"]]
        for body in _iter_attr_bodies(verifier, tokens):
            pred = _cfg_predicate_tokens(body)
            if pred is None:
                continue
            if not _predicate_mentions_test(verifier, pred):
                continue
            sites.append(
                {
                    "path": item["file"],
                    "item": item["key"],
                    "cfg": _collapse_pred(pred),
                }
            )
    sites.sort(key=lambda s: (s["path"], s["item"]))
    return sites


# ---------------------------------------------------------------------------
# Test-file and test-module determination
# ---------------------------------------------------------------------------


def _build_module_files(items) -> dict[str, set[str]]:
    """Map each module path to the set of files holding its items."""
    module_files: dict[str, set[str]] = {}
    for item in items:
        module_files.setdefault(item["module"], set()).add(item["file"])
    return module_files


def _root_test_modules(verifier, items, tokens_by_key) -> set[str]:
    """Module paths of root #[cfg(test)] mod declarations in ladybug.rs."""
    result: set[str] = set()
    for item in items:
        if item["kind"] != "mod" or item["file"] != ROOT_REL:
            continue
        tokens = tokens_by_key[item["key"]]
        for body in _iter_attr_bodies(verifier, tokens):
            # A wider gate such as any(test, ..) also builds in production.
            if not _is_exact_cfg_test(body):
                continue
            name = item["key"].rsplit("::", 1)[-1]
            result.add(f"{ROOT_MODULE}::{name}")
            break
    return result


def _test_file_set(verifier, items, tokens_by_key) -> set[str]:
    """Files that count as test files for the boundary rules."""
    test_files: set[str] = set()
    module_files = _build_module_files(items)
    # Files under tests.rs or tests/**.
    for item in items:
        if verifier._is_test_module_file(item["file"]):
            test_files.add(item["file"])
    # Files of root #[cfg(test)] modules.
    for mod_path in _root_test_modules(verifier, items, tokens_by_key):
        # An inline module's items sit in the root file, which stays production.
        test_files.update(module_files.get(mod_path, set()) - {ROOT_REL})
    return test_files


def _test_module_prefixes(verifier, items, tokens_by_key) -> list[str]:
    """Module path prefixes that name a test module."""
    prefixes = {TESTS_MODULE}
    prefixes.update(_root_test_modules(verifier, items, tokens_by_key))
    return sorted(prefixes)


def _module_is_test(module: str, prefixes: list[str]) -> bool:
    return any(module == p or module.startswith(p + "::") for p in prefixes)


# ---------------------------------------------------------------------------
# Hard rules
# ---------------------------------------------------------------------------


def _check_root_tests_mod(verifier, items, tokens_by_key) -> list[str]:
    """The root mod tests; must carry exactly one #[cfg(test)]."""
    errors: list[str] = []
    target_key = f"mod:{TESTS_MODULE}"
    found = False
    for item in items:
        if item["key"] != target_key or item["file"] != ROOT_REL:
            continue
        found = True
        tokens = tokens_by_key[item["key"]]
        count = sum(
            1
            for body in _iter_attr_bodies(verifier, tokens)
            if _is_exact_cfg_test(body)
        )
        if count != 1:
            errors.append(
                f"root test mod: {ROOT_REL} mod tests carries {count} "
                f"#[cfg(test)] attributes, expected exactly 1"
            )
    if not found:
        errors.append(f"root test mod: missing mod tests; in {ROOT_REL}")
    return errors


def _check_test_attributes(verifier, items, tokens_by_key, test_files) -> list[str]:
    """No #[test] / #[tokio::test] in a non-test file."""
    errors: list[str] = []
    for item in items:
        if item["file"] in test_files:
            continue
        tokens = tokens_by_key[item["key"]]
        for body in _iter_attr_bodies(verifier, tokens):
            if _is_test_attribute(body):
                errors.append(
                    f"test attribute in production file: {item['file']}:"
                    f"{item['line']}: {item['key']}"
                )
                break
    return errors


def _resolve_use_path(module: str, path: tuple[str, ...]) -> str | None:
    """Resolve a use path against *module*; None if unresolvable."""
    if not path:
        return None
    parts = list(path)
    head = parts[0]
    if head == "crate":
        return "::".join(parts[1:])
    if head == "self":
        return "::".join([module] + parts[1:]) if len(parts) > 1 else module
    if head == "super":
        current = module.split("::") if module else []
        idx = 0
        while idx < len(parts) and parts[idx] == "super":
            if not current:
                return None
            current.pop()
            idx += 1
        return "::".join(current + parts[idx:])
    # A bare ident path: relative to the current module.
    return "::".join([module] + parts)


def _check_use_imports(verifier, items, tokens_by_key, test_files, prefixes) -> list[str]:
    """No unconditional use in a non-test file names a test module."""
    errors: list[str] = []
    for item in items:
        if item["kind"] != "use" or item["file"] in test_files:
            continue
        tokens = tokens_by_key[item["key"]]
        # A use that is itself cfg(test)-gated is test code, not production.
        if any(_is_exact_cfg_test(body) for body in _iter_attr_bodies(verifier, tokens)):
            continue
        pairs = verifier._import_words(tokens)
        words = [word for word, _ in pairs]
        if "use" not in words:
            continue
        line = pairs[words.index("use")][1]
        try:
            leaves, _ = verifier._use_tree(words, words.index("use") + 1, ())
        except Exception:
            continue
        for path, _renamed in leaves:
            if not path or path[-1] == "*":
                path = path[:-1] if path and path[-1] == "*" else path
            resolved = _resolve_use_path(item["module"], tuple(path))
            if resolved is None:
                continue
            if _module_is_test(resolved, prefixes):
                shown = "::".join(path)
                errors.append(
                    f"test import in production file: {item['file']}:{line}: "
                    f"use {shown} names test module {resolved}"
                )
    return errors


def _check_sites_resolve(verifier, items, tokens_by_key, sites) -> list[str]:
    """Every site's key resolves: mod sites need their module present."""
    errors: list[str] = []
    module_files = _build_module_files(items)
    all_modules = set(module_files.keys())
    for site in sites:
        key = site["item"]
        if not key.startswith("mod:"):
            continue
        # The mod's own module path is parent :: name.
        mod_path = key[len("mod:") :]
        if mod_path not in all_modules:
            errors.append(
                f"unresolved site: {site['path']}: {key} has no module "
                f"file in the tree"
            )
    return errors


# ---------------------------------------------------------------------------
# Site file I/O
# ---------------------------------------------------------------------------


def _load_site_file(path_arg: str) -> dict:
    path = Path(path_arg)
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise BoundaryError(f"cannot read {path}: {exc}") from exc
    try:
        doc = json.loads(text)
    except json.JSONDecodeError as exc:
        raise BoundaryError(f"malformed JSON in {path}: {exc}") from exc
    if not isinstance(doc, dict):
        raise BoundaryError(f"malformed site file {path}: not a JSON object")
    if doc.get("schema_version") != 1:
        raise BoundaryError(
            f"malformed site file {path}: schema_version must be 1"
        )
    sites = doc.get("sites")
    if not isinstance(sites, list):
        raise BoundaryError(f"malformed site file {path}: missing sites list")
    for entry in sites:
        if not isinstance(entry, dict) or "path" not in entry or "item" not in entry:
            raise BoundaryError(
                f"malformed site file {path}: bad site entry {entry!r}"
            )
    return doc


def _site_pairs(doc: dict) -> list[tuple[str, str]]:
    return [(entry["path"], entry["item"]) for entry in doc["sites"]]


def _write_site_file(
    path_arg: str, sites: list[dict], changes: dict | None
) -> None:
    doc: dict = {
        "schema_version": 1,
        "pinned_base": PINNED_BASE,
        "sites": sites,
        "changes": changes
        if changes is not None
        else {"additions": [], "removals": []},
    }
    text = json.dumps(doc, indent=2) + "\n"
    Path(path_arg).write_text(text, encoding="utf-8")


# ---------------------------------------------------------------------------
# Delta checks
# ---------------------------------------------------------------------------


def _check_expect(sites: list[dict], expect_doc: dict) -> list[str]:
    """Current sites must equal the expect file's sites, in order."""
    errors: list[str] = []
    expected_pairs = _site_pairs(expect_doc)
    current_pairs = [(s["path"], s["item"]) for s in sites]

    if expected_pairs != sorted(expected_pairs):
        errors.append("unsorted: expect file sites are not in canonical order")
        return errors

    expected_set = set(expected_pairs)
    current_set = set(current_pairs)

    for pair in sorted(current_set - expected_set):
        errors.append(f"missing site: {pair[1]} (at {pair[0]})")
    for pair in sorted(expected_set - current_set):
        errors.append(f"unexpected site: {pair[1]} (at {pair[0]})")
    return errors


def _compute_changes(base_doc: dict, sites: list[dict]) -> dict:
    """The additions/removals from base_doc's sites to the current sites."""
    base_pairs = set(_site_pairs(base_doc))
    current_pairs = {(s["path"], s["item"]) for s in sites}
    additions = [
        {"path": p, "item": i} for p, i in sorted(current_pairs - base_pairs)
    ]
    removals = [
        {"path": p, "item": i} for p, i in sorted(base_pairs - current_pairs)
    ]
    return {"additions": additions, "removals": removals}


def _check_base(sites: list[dict], base_doc: dict) -> list[str]:
    """The base file's changes must describe the exact difference."""
    errors: list[str] = []
    expected_changes = _compute_changes(base_doc, sites)
    declared = base_doc.get("changes")
    if not isinstance(declared, dict):
        errors.append("changes: base file missing changes object")
        return errors
    decl_add = declared.get("additions")
    decl_rem = declared.get("removals")
    if not isinstance(decl_add, list) or not isinstance(decl_rem, list):
        errors.append("changes: base file changes must hold additions/removals lists")
        return errors
    decl_add_pairs = sorted(
        (e.get("path", ""), e.get("item", "")) for e in decl_add if isinstance(e, dict)
    )
    decl_rem_pairs = sorted(
        (e.get("path", ""), e.get("item", "")) for e in decl_rem if isinstance(e, dict)
    )
    exp_add_pairs = [(e["path"], e["item"]) for e in expected_changes["additions"]]
    exp_rem_pairs = [(e["path"], e["item"]) for e in expected_changes["removals"]]
    if decl_add_pairs != exp_add_pairs or decl_rem_pairs != exp_rem_pairs:
        errors.append(
            "changes: declared changes do not match the difference from base"
        )
    return errors


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------


def run(root_arg: str, out_arg: str | None, expect_arg: str | None, base_arg: str | None) -> int:
    verifier = load_verifier()
    try:
        items, tokens_by_key = verifier._scan_root_with_tokens(root_arg)
    except verifier.VerifierError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    sites = _collect_sites(verifier, items, tokens_by_key)
    test_files = _test_file_set(verifier, items, tokens_by_key)
    prefixes = _test_module_prefixes(verifier, items, tokens_by_key)

    errors: list[str] = []
    errors.extend(_check_root_tests_mod(verifier, items, tokens_by_key))
    errors.extend(_check_test_attributes(verifier, items, tokens_by_key, test_files))
    errors.extend(
        _check_use_imports(verifier, items, tokens_by_key, test_files, prefixes)
    )
    errors.extend(_check_sites_resolve(verifier, items, tokens_by_key, sites))

    expect_doc = None
    if expect_arg is not None:
        try:
            expect_doc = _load_site_file(expect_arg)
        except BoundaryError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1
        errors.extend(_check_expect(sites, expect_doc))

    base_doc = None
    if base_arg is not None:
        try:
            base_doc = _load_site_file(base_arg)
        except BoundaryError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1
        errors.extend(_check_base(sites, base_doc))

    if out_arg is not None:
        changes = _compute_changes(base_doc, sites) if base_doc is not None else None
        try:
            _write_site_file(out_arg, sites, changes)
        except OSError as exc:
            print(f"error: cannot write {out_arg}: {exc}", file=sys.stderr)
            return 1

    if errors:
        for message in errors:
            print(f"error: {message}", file=sys.stderr)
        return 1
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify the cfg(test) boundary of the ladybug store."
    )
    parser.add_argument("--root", required=True, help="repository root")
    parser.add_argument("--out", default=None, help="write the site file here")
    parser.add_argument("--expect", default=None, help="expected site file to match")
    parser.add_argument("--base", default=None, help="base site file for delta check")
    args = parser.parse_args(argv)
    try:
        return run(args.root, args.out, args.expect, args.base)
    except BoundaryError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    except FileNotFoundError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
