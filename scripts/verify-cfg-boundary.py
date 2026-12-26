#!/usr/bin/env python3
"""Verify the cfg(test) boundary of the ladybug store (spec section 4.3).

Imports the tokenizer, module tree, item scan and test-file predicate from
verify-store-split.py by path; the attribute spellings come from the shared
store_rust_attrs.py, also by path; writes no second parser. Exit 0 pass,
1 a rule failed or the input is unusable in the host's sense, 2 a site file is
not valid UTF-8 or repeats an object key.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import sys
from collections import Counter
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
VERIFIER_PATH = SCRIPT_DIR / "verify-store-split.py"
ATTRS_PATH = SCRIPT_DIR / "store_rust_attrs.py"
PINNED_BASE = "675ca3eb"
ROOT_REL = "src/store/ladybug.rs"
CHILD_DIR_REL = "src/store/ladybug"
ROOT_MODULE = "store::ladybug"
TESTS_MODULE = "store::ladybug::tests"

_verifier = None
_attrs = None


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


def load_attrs():
    """Import the shared store_rust_attrs.py, registered before exec_module."""
    global _attrs
    if _attrs is not None:
        return _attrs
    if not ATTRS_PATH.is_file():
        raise FileNotFoundError(f"missing shared attribute module: {ATTRS_PATH}")
    spec = importlib.util.spec_from_file_location("store_rust_attrs", ATTRS_PATH)
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot import store_rust_attrs: {ATTRS_PATH}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["store_rust_attrs"] = module
    spec.loader.exec_module(module)
    _attrs = module
    return module


class BoundaryError(Exception):
    """A deterministic, user-facing boundary failure (exit 1)."""


class UnusableSiteInput(Exception):
    """A site file is not valid UTF-8 or repeats an object key (exit 2)."""


def _norm(verifier, text: str) -> str:
    return load_attrs().norm_ident(text)


# ---------------------------------------------------------------------------
# Attribute parsing over item tokens (shared spellings in store_rust_attrs)
# ---------------------------------------------------------------------------


def _iter_attr_bodies(verifier, tokens):
    """Yield the token list inside each #[...] attribute in *tokens*."""
    yield from load_attrs().iter_attr_bodies(tokens)


def _attr_path_idents(body) -> list[str]:
    """Idents forming the attribute path, e.g. ['tokio', 'test']."""
    return load_attrs().attr_path_idents(body)


def _cfg_predicate_tokens(body):
    """Token list inside cfg(...) if *body* is a cfg attribute, else None."""
    return load_attrs().cfg_predicate_tokens(body)


def _predicate_mentions_test(verifier, pred_tokens) -> bool:
    """Whether the cfg predicate mentions the ident `test` at any depth."""
    return load_attrs().predicate_mentions_test(pred_tokens)


def _collapse_pred(pred_tokens) -> str:
    """Whitespace-collapsed predicate text, raw identifiers normalized."""
    return load_attrs().collapse_pred(pred_tokens)


def _is_exact_cfg_test(body) -> bool:
    """Whether *body* is exactly cfg(test) — `cfg(test,)` included."""
    return load_attrs().is_exact_cfg_test(body)


def _is_test_attribute(body) -> bool:
    """Whether *body* is a #[test] / #[tokio::test]-style attribute."""
    return load_attrs().is_test_attribute(body)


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


def _cfg_test_modules(verifier, items, tokens_by_key) -> dict[str, str]:
    """Map each #[cfg(test)] mod declaration's full module path to the file
    that declares it, at ANY depth under src/store/ladybug/ (not just root
    scope of ladybug.rs).

    A mod nested inside another module DOES count: its full module path
    (parent :: name) is the key, so only the file(s) holding that exact
    module's items are exempted — never an unrelated production file that
    happens to share the leaf name. A wider gate such as any(test, ..)
    also builds in production and does not count.
    """
    result: dict[str, str] = {}
    for item in items:
        if item["kind"] != "mod":
            continue
        if item["file"] != ROOT_REL and not item["file"].startswith(
            CHILD_DIR_REL + "/"
        ):
            continue
        tokens = tokens_by_key[item["key"]]
        for body in _iter_attr_bodies(verifier, tokens):
            if not _is_exact_cfg_test(body):
                continue
            name = _norm(verifier, item["key"].rsplit("::", 1)[-1])
            result[f"{item['module']}::{name}"] = item["file"]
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
    # Files of #[cfg(test)] modules at any depth. An inline module's items
    # sit in the declaring file, which stays production.
    for mod_path, declaring_file in _cfg_test_modules(
        verifier, items, tokens_by_key
    ).items():
        test_files.update(module_files.get(mod_path, set()) - {declaring_file})
    return test_files


def _test_module_prefixes(verifier, items, tokens_by_key) -> list[str]:
    """Module path prefixes that name a test module."""
    prefixes = {TESTS_MODULE}
    prefixes.update(_cfg_test_modules(verifier, items, tokens_by_key).keys())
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


def _store_rs_files(root_arg) -> list[Path]:
    """ladybug.rs plus every .rs under src/store/ladybug/."""
    root = Path(root_arg)
    files = [root / ROOT_REL]
    child = root / CHILD_DIR_REL
    if child.is_dir():
        files.extend(sorted(child.rglob("*.rs")))
    return [path for path in files if path.is_file()]


def _check_no_include_macros(verifier, root_arg) -> list[str]:
    """`include!` hides source from the scanners: refuse it in the store tree."""
    attrs = load_attrs()
    errors: list[str] = []
    root = Path(root_arg)
    for path in _store_rs_files(root_arg):
        rel = path.relative_to(root).as_posix()
        try:
            tokens = verifier.tokenize(path.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, verifier.VerifierError):
            continue  # the item scan reports unreadable files itself
        for line in attrs.find_include_macro_lines(tokens):
            errors.append(f"unsupported include! macro at {rel}:{line}")
    return errors


def _resolve_use_path(module: str, path: tuple[str, ...]) -> str | None:
    """Resolve a use path against *module*; None if unresolvable.

    Leading `self` is the current module, each `super` pops one segment,
    `crate` resets to the root, and a bare ident path is relative to the
    current module. A trailing `self` or `*` segment is dropped.
    """
    attrs = load_attrs()
    parts = [attrs.norm_ident(part) for part in path]
    if parts and parts[-1] in ("self", "*"):
        parts = parts[:-1]
    if not parts:
        return None
    if parts[0] == "crate":
        current: list[str] = []
        rest = parts[1:]
    else:
        current = module.split("::") if module else []
        rest = parts
    for part in rest:
        if part == "super":
            if not current:
                return None
            current.pop()
        elif part == "self":
            continue
        elif part == "crate":
            current = []
        else:
            current.append(part)
    return "::".join(current)


def _shown_use_path(path: tuple[str, ...]) -> str:
    """The use path as written, without a trailing `::self` or `::*`."""
    attrs = load_attrs()
    parts = [attrs.norm_ident(part) for part in path]
    if parts and parts[-1] in ("self", "*"):
        parts = parts[:-1]
    return "::".join(parts)


_ANGLE_TERMINATORS = {
    ";", "{", "}", ")", "]", "=>", "||",
}
_ANGLE_KEYWORD_TERMINATORS = {
    "let", "return", "use", "pub", "mod", "struct", "enum", "trait",
    "match", "if", "else", "while", "for", "loop",
}
_DOUBLE_REF_TYPE_PRECEDERS = {
    "<", ",", ":", "=", "(", "[", "->", "&", "&&", "+",
    "mut", "const", "dyn", "impl",
}


def _is_generic_angle_open(verifier, tokens, idx: int) -> bool:
    """Whether the `<` at *idx* opens a generic parameter list.

    Scans forward from the `<`, skipping balanced `(...)` and `[...]` groups
    via `match_delim`, tracking nested `<` vs `>`/`>=`/`>>=`. Returns True
    only if a matching closer is reached before any statement, expression or
    match-arm terminator — so a comparison like `a < b` is not mistaken for
    a generic open.
    """
    depth = 1
    j = idx + 1
    n = len(tokens)
    while j < n:
        text = tokens[j].text
        if text == "<":
            depth += 1
            j += 1
        elif text == ">":
            depth -= 1
            if depth <= 0:
                return True
            j += 1
        elif text == ">=":
            depth -= 1
            if depth <= 0:
                return True
            j += 1
        elif text == ">>=":
            depth -= 2
            if depth <= 0:
                return True
            j += 1
        elif text == "&&":
            # `&&` is a double-reference type only in type-prefix position
            # (after `<`, `,`, `:`, `=`, `(`, `[`, `->`, `&`, `&&`, `+`,
            # `mut`, `const`, `dyn`, `impl`, or a lifetime like `'static`);
            # anywhere else it is a boolean operator and terminates the scan.
            if not (
                j > 0
                and (
                    tokens[j - 1].text in _DOUBLE_REF_TYPE_PRECEDERS
                    or (
                        j >= 2
                        and tokens[j - 2].text == "'"
                        and tokens[j - 1].kind == "ident"
                    )
                )
            ):
                return False
            j += 1
        elif text in ("(", "["):
            try:
                j = verifier.match_delim(tokens, j)
            except Exception:
                return False
        elif text in _ANGLE_TERMINATORS:
            return False
        elif tokens[j].kind == "ident" and text in _ANGLE_KEYWORD_TERMINATORS:
            # `for<'a>` (HRTB) and `use<'a>` (precise capture) are valid
            # inside generic angle brackets; only bare `for` / `use`
            # keywords terminate the scan.
            if (
                text in ("for", "use")
                and j + 1 < n
                and tokens[j + 1].text == "<"
            ):
                j += 1
            else:
                return False
        else:
            j += 1
    return False


def _walk_file_uses(verifier, rel: str, base_module: list[str], tokens, prefixes) -> list[str]:
    """Every `use` in the file — module level and inside any block — that
    names a test module, unless the use or an enclosing item is gated exactly
    cfg(test). Checks `use` imports only, not qualified path expressions.

    Angle depth and where-clause state are scoped per delimiter frame:
    `delim_stack` holds the open `(` `[` `{`, and `angle_stack` /
    `where_stack` hold one entry per frame plus one outer entry (invariant:
    `len(angle_stack) == len(where_stack) == len(delim_stack) + 1`). Each
    pending attribute records `(body, delim_depth, angle_depth)` at the moment
    it was read. A `<` increments the top angle depth only when a lookahead
    confirms a matching generic closer before any statement terminator, so
    comparison operators never skew scoping. `>`, `>=` and `>>=` close angle
    depth; `;` and `{`/`}` reset it. A `,` inside a generic group or a
    non-where delimiter group drops attributes at that exact scope, while a
    `,` in a where clause at any brace depth preserves them.
    """
    errors: list[str] = []
    frames: list[list] = []  # [gate_exact_cfg_test, mod_name_or_None]
    # Each entry is (attr_body, delim_depth, angle_depth) at read time.
    pending: list[tuple[list, int, int]] = []
    pending_mod: str | None = None
    modstack = list(base_module)
    delim_stack: list[str] = []  # opening ( [ {
    angle_stack: list[int] = [0]
    where_stack: list[bool] = [False]
    i = 0
    n = len(tokens)

    while i < n:
        tok = tokens[i]
        if tok.text == "#" and i + 1 < n and tokens[i + 1].text == "[":
            close = verifier.match_delim(tokens, i + 1)
            pending.append(
                (tokens[i + 2 : close - 1], len(delim_stack), angle_stack[-1])
            )
            i = close
            continue
        if tok.text == "(":
            delim_stack.append("(")
            angle_stack.append(0)
            where_stack.append(False)
            i += 1
            continue
        if tok.text == "[":
            delim_stack.append("[")
            angle_stack.append(0)
            where_stack.append(False)
            i += 1
            continue
        if tok.text == "<":
            if _is_generic_angle_open(verifier, tokens, i):
                angle_stack[-1] += 1
            i += 1
            continue
        if tok.text == ">":
            if angle_stack[-1] > 0:
                angle_stack[-1] -= 1
                pending = [
                    (body, pdd, pad)
                    for body, pdd, pad in pending
                    if not (pdd == len(delim_stack) and pad > angle_stack[-1])
                ]
            i += 1
            continue
        if tok.text == ">=":
            if angle_stack[-1] > 0:
                angle_stack[-1] -= 1
                pending = [
                    (body, pdd, pad)
                    for body, pdd, pad in pending
                    if not (pdd == len(delim_stack) and pad > angle_stack[-1])
                ]
            i += 1
            continue
        if tok.text == ">>=":
            if angle_stack[-1] > 0:
                angle_stack[-1] = max(0, angle_stack[-1] - 2)
                pending = [
                    (body, pdd, pad)
                    for body, pdd, pad in pending
                    if not (pdd == len(delim_stack) and pad > angle_stack[-1])
                ]
            i += 1
            continue
        if tok.text == ")":
            if delim_stack and delim_stack[-1] == "(":
                delim_stack.pop()
                angle_stack.pop()
                where_stack.pop()
                pending = [
                    (body, pdd, pad)
                    for body, pdd, pad in pending
                    if pdd <= len(delim_stack)
                ]
            i += 1
            continue
        if tok.text == "]":
            if delim_stack and delim_stack[-1] == "[":
                delim_stack.pop()
                angle_stack.pop()
                where_stack.pop()
                pending = [
                    (body, pdd, pad)
                    for body, pdd, pad in pending
                    if pdd <= len(delim_stack)
                ]
            i += 1
            continue
        if tok.text == "where":
            where_stack[-1] = True
            i += 1
            continue
        if tok.text == "{":
            dd = len(delim_stack)
            # Only an attribute at this exact delimiter depth with no angle
            # depth gates the block being opened; attributes inside a
            # parameter list or generic group sit deeper and do not leak out.
            gate = any(
                _is_exact_cfg_test(body)
                for body, pdd, pad in pending
                if pdd == dd and pad == 0
            )
            angle_stack[-1] = 0
            where_stack[-1] = False
            frames.append([gate, pending_mod])
            if pending_mod is not None:
                modstack.append(pending_mod)
            delim_stack.append("{")
            angle_stack.append(0)
            where_stack.append(False)
            pending = []
            pending_mod = None
            i += 1
            continue
        if tok.text == "}":
            if delim_stack and delim_stack[-1] == "{":
                delim_stack.pop()
                angle_stack.pop()
                where_stack.pop()
            if frames:
                _gate, name = frames.pop()
                if name is not None and modstack and modstack[-1] == name:
                    modstack.pop()
            angle_stack[-1] = 0
            where_stack[-1] = False
            pending = []
            pending_mod = None
            i += 1
            continue
        if tok.text == ",":
            if angle_stack[-1] > 0:
                # Inside a generic parameter list: a `,` separates generic
                # parameters and drops attributes at this exact scope.
                pending = [
                    (body, pdd, pad)
                    for body, pdd, pad in pending
                    if not (pdd == len(delim_stack) and pad == angle_stack[-1])
                ]
            elif delim_stack and not where_stack[-1]:
                # Inside a delimiter group outside a where clause: a `,`
                # separates parameters, fields or elements at this depth.
                pending = [
                    (body, pdd, pad)
                    for body, pdd, pad in pending
                    if not (pdd == len(delim_stack) and pad == 0)
                ]
            # Otherwise the `,` separates where-clause predicates or tops a
            # use tree; it does not end an item-level attribute's scope.
            i += 1
            continue
        if (
            tok.text == "mod"
            and i + 1 < n
            and tokens[i + 1].kind == "ident"
        ):
            name = _norm(verifier, tokens[i + 1].text)
            j = i + 2
            while j < n and (tokens[j].text == "#" or tokens[j].kind == "doc"):
                if tokens[j].text == "#" and j + 1 < n and tokens[j + 1].text == "[":
                    j = verifier.match_delim(tokens, j + 1)
                else:
                    j += 1
            if j < n and tokens[j].text == "{":
                pending_mod = name
                i = j  # the `{` branch pushes the frame
                continue
            i += 2
            continue
        # `use<..>` is a capture bound on a return type, not an import.
        if tok.text == "use" and i + 1 < n and tokens[i + 1].text != "<":
            exempt = any(
                _is_exact_cfg_test(body)
                for body, pdd, pad in pending
                if pdd == len(delim_stack) and pad == 0
            ) or any(frame[0] for frame in frames)
            j = i + 1
            while j < n and tokens[j].text != ";":
                j += 1
            pairs = verifier._import_words(tokens[i : j + 1])
            words = [word for word, _line in pairs]
            if "use" in words:
                try:
                    leaves, _ = verifier._use_tree(words, words.index("use") + 1, ())
                except Exception:
                    if not exempt:
                        errors.append(
                            f"unparseable use in production file: {rel}:{tok.line}"
                        )
                    leaves = []
                module = "::".join(modstack)
                for path, _renamed in leaves:
                    resolved = _resolve_use_path(module, tuple(path))
                    if (
                        resolved is not None
                        and not exempt
                        and _module_is_test(resolved, prefixes)
                    ):
                        errors.append(
                            f"test import in production file: {rel}:{tok.line}: "
                            f"use {_shown_use_path(tuple(path))} names test module "
                            f"{resolved}"
                        )
            pending = []
            angle_stack[-1] = 0
            where_stack[-1] = False
            i = j + 1
            continue
        if tok.text == ";":
            pending = [
                (body, pdd, pad)
                for body, pdd, pad in pending
                if pdd != len(delim_stack)
            ]
            angle_stack[-1] = 0
            where_stack[-1] = False
            i += 1
            continue
        i += 1
    return errors


def _check_use_imports(verifier, root_arg, test_files, prefixes) -> list[str]:
    """No use in a non-test file names a test module — module level or inside
    a fn body, const block or other block."""
    errors: list[str] = []
    root = Path(root_arg)
    for path in _store_rs_files(root_arg):
        rel = path.relative_to(root).as_posix()
        if rel in test_files:
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as exc:
            errors.append(f"cannot read {rel}: {exc}")
            continue
        tokens = verifier.tokenize(text)
        base_module = verifier.module_path_for_file(root, path)
        errors.extend(_walk_file_uses(verifier, rel, base_module, tokens, prefixes))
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
    attrs = load_attrs()
    try:
        doc = attrs.load_strict_json(path_arg, "site file")
    except attrs.StrictJsonError as exc:
        if exc.kind in ("encoding", "duplicate"):
            raise UnusableSiteInput(str(exc)) from exc
        raise BoundaryError(str(exc)) from exc
    if not isinstance(doc, dict):
        raise BoundaryError(f"malformed site file {path_arg}: not a JSON object")
    if doc.get("schema_version") != 1:
        raise BoundaryError(
            f"malformed site file {path_arg}: schema_version must be 1"
        )
    sites = doc.get("sites")
    if not isinstance(sites, list):
        raise BoundaryError(f"malformed site file {path_arg}: missing sites list")
    for entry in sites:
        if not isinstance(entry, dict) or "path" not in entry or "item" not in entry:
            raise BoundaryError(
                f"malformed site file {path_arg}: bad site entry {entry!r}"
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
    """Current sites must equal the expect file's sites, in order, and a site
    present on both sides must carry the same cfg text."""
    errors: list[str] = []
    expected_pairs = _site_pairs(expect_doc)
    current_pairs = [(s["path"], s["item"]) for s in sites]

    if expected_pairs != sorted(expected_pairs):
        errors.append("unsorted: expect file sites are not in canonical order")
        return errors

    # Several items share one key (`impl` blocks with the same methods, a
    # `cfg(test)`/`cfg(not(test))` twin), so sites are counted, not collected.
    expected_count = Counter(expected_pairs)
    current_count = Counter(current_pairs)

    for pair in sorted((current_count - expected_count).elements()):
        errors.append(f"missing site: {pair[1]} (at {pair[0]})")
    for pair in sorted((expected_count - current_count).elements()):
        errors.append(f"unexpected site: {pair[1]} (at {pair[0]})")

    current_cfg = _cfg_by_pair(sites)
    for pair, texts in _cfg_by_pair(expect_doc["sites"]).items():
        if expected_count[pair] != current_count[pair]:
            continue
        if texts != current_cfg[pair]:
            errors.append(f"cfg changed: {pair[1]} (at {pair[0]})")
    return errors


def _cfg_by_pair(sites: list[dict]) -> dict[tuple[str, str], list[str]]:
    """The cfg texts of each key, order ignored; an entry may omit its text."""
    texts: dict[tuple[str, str], list[str]] = {}
    for entry in sites:
        if "cfg" in entry:
            texts.setdefault((entry["path"], entry["item"]), []).append(entry["cfg"])
    return {pair: sorted(values) for pair, values in texts.items()}


def _compute_changes(base_doc: dict, sites: list[dict]) -> dict:
    """The additions/removals from base_doc's sites to the current sites."""
    base_count = Counter(_site_pairs(base_doc))
    current_count = Counter((s["path"], s["item"]) for s in sites)
    additions = [
        {"path": p, "item": i}
        for p, i in sorted((current_count - base_count).elements())
    ]
    removals = [
        {"path": p, "item": i}
        for p, i in sorted((base_count - current_count).elements())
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
    errors.extend(_check_use_imports(verifier, root_arg, test_files, prefixes))
    errors.extend(_check_sites_resolve(verifier, items, tokens_by_key, sites))
    errors.extend(_check_no_include_macros(verifier, root_arg))

    expect_doc = None
    if expect_arg is not None:
        try:
            expect_doc = _load_site_file(expect_arg)
        except UnusableSiteInput as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 2
        except BoundaryError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1
        errors.extend(_check_expect(sites, expect_doc))

    base_doc = None
    if base_arg is not None:
        try:
            base_doc = _load_site_file(base_arg)
        except UnusableSiteInput as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 2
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
    except UnusableSiteInput as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    except FileNotFoundError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
