#!/usr/bin/env python3
"""Shared Rust attribute spellings and strict JSON loading for the store tools.

`verify-cfg-boundary.py`, `verify-store-index.py` and `gen-store-test-split.py`
once carried three drifting copies of the attribute readers below. This module
is the one copy: raw identifiers (`r#test`, `r#cfg`) normalize to their plain
spelling, and `cfg(test,)` counts as exactly `cfg(test)`.

The scripts run as `python3 -I scripts/x.py`, so none of them can import a
sibling by name: each loads this module by path with importlib and registers it
in `sys.modules` under `store_rust_attrs` before `exec_module`. The shared Rust
parser (`verify-store-split.py`) is loaded the same way, under
`verify_store_split`; `load_parser()` reuses an already-registered copy, so a
script that imported the parser first shares it.

Nothing here runs cargo or writes a file.
"""
from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
PARSER_MODULE_NAME = "verify_store_split"
PARSER_FILENAME = "verify-store-split.py"


def load_parser():
    """The shared Rust parser, imported by path and registered in sys.modules."""
    module = sys.modules.get(PARSER_MODULE_NAME)
    if module is not None:
        return module
    path = SCRIPT_DIR / PARSER_FILENAME
    spec = importlib.util.spec_from_file_location(PARSER_MODULE_NAME, path)
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot import {PARSER_FILENAME}: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[PARSER_MODULE_NAME] = module
    spec.loader.exec_module(module)
    return module


def load_tool(module_name: str, filename: str):
    """Load a sibling script by path, registered in sys.modules before exec."""
    module = sys.modules.get(module_name)
    if module is not None:
        return module
    path = SCRIPT_DIR / filename
    spec = importlib.util.spec_from_file_location(module_name, path)
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot import {filename}: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module
    spec.loader.exec_module(module)
    return module


# ---------------------------------------------------------------------------
# Identifier and attribute spellings
# ---------------------------------------------------------------------------


def norm_ident(text: str) -> str:
    """`r#test` and `test` are the same identifier."""
    return text[2:] if text.startswith("r#") else text


def iter_attr_bodies(tokens):
    """Yield the token list inside each `#[...]` attribute in *tokens*."""
    verifier = load_parser()
    i = 0
    n = len(tokens)
    while i < n:
        if tokens[i].text == "#" and i + 1 < n and tokens[i + 1].text == "[":
            close = verifier.match_delim(tokens, i + 1)
            yield tokens[i + 2 : close - 1]
            i = close
        else:
            i += 1


def attr_path_idents(body) -> list[str]:
    """Normalized idents forming the attribute path, e.g. ['tokio', 'test']."""
    idents: list[str] = []
    expect_ident = True
    for tok in body:
        if tok.kind == "ident":
            if expect_ident:
                idents.append(norm_ident(tok.text))
                expect_ident = False
        elif tok.text == "::":
            expect_ident = True
        else:
            break
    return idents


def cfg_predicate_tokens(body):
    """Token list inside cfg(...) if *body* is a cfg attribute, else None."""
    if not body or body[0].kind != "ident" or norm_ident(body[0].text) != "cfg":
        return None
    if len(body) < 2 or body[1].text != "(":
        return None
    # body[-1] is the closing ')'
    return body[2:-1]


def predicate_mentions_test(pred_tokens) -> bool:
    """Whether the cfg predicate mentions the ident `test` at any depth."""
    return any(
        tok.kind == "ident" and norm_ident(tok.text) == "test" for tok in pred_tokens
    )


def collapse_pred(pred_tokens) -> str:
    """Whitespace-collapsed predicate text, raw identifiers normalized."""
    return "".join(
        norm_ident(tok.text) if tok.kind == "ident" else tok.text
        for tok in pred_tokens
    )


def is_exact_cfg_test(body) -> bool:
    """Whether *body* is exactly cfg(test) — `cfg(test,)` included."""
    pred = cfg_predicate_tokens(body)
    if pred is None:
        return False
    texts = [norm_ident(tok.text) if tok.kind == "ident" else tok.text for tok in pred]
    return texts in (["test"], ["test", ","])


def is_test_attribute(body) -> bool:
    """Whether *body* is a #[test] / #[tokio::test]-style attribute.

    `cfg`/`cfg_attr` gates are not test attributes.
    """
    if body and body[0].text == "::":
        body = body[1:]
    idents = attr_path_idents(body)
    if not idents:
        return False
    return idents[0] not in ("cfg", "cfg_attr") and idents[-1] == "test"


def is_test_path(words) -> bool:
    """Whether an attribute's word list ends in `test`, whatever follows it:
    `test`, `r#test`, `tokio::test(..)`, `::tokio::test`. A `cfg` gate is not."""
    path: list[str] = []
    separated = True
    for word in words:
        word = norm_ident(word)
        if word in ("::", ":"):
            separated = True
        elif separated and word.isidentifier():
            path.append(word)
            separated = False
        else:
            break
    return bool(path) and path[0] not in ("cfg", "cfg_attr") and path[-1] == "test"


def attr_body_at(tokens, i: int):
    """If tokens[i] opens a `#[...]` attribute, (body, close_index); else None."""
    verifier = load_parser()
    n = len(tokens)
    if i + 1 >= n or tokens[i].text != "#" or tokens[i + 1].text != "[":
        return None
    try:
        close = verifier.match_delim(tokens, i + 1)
    except verifier.VerifierError:
        return None
    return tokens[i + 2 : close - 1], close


def is_cfg_test_attr_at(tokens, hash_idx: int) -> int | None:
    """If tokens[hash_idx] starts exactly `#[cfg(test)]`, the index after the
    closing bracket; otherwise None."""
    found = attr_body_at(tokens, hash_idx)
    if found is None:
        return None
    body, close = found
    if is_exact_cfg_test(body):
        return close
    return None


def has_test_attribute(tokens) -> bool:
    """Whether the token stream carries any #[test]-style attribute."""
    i = 0
    n = len(tokens)
    while i < n:
        if tokens[i].text == "#" and i + 1 < n and tokens[i + 1].text == "[":
            found = attr_body_at(tokens, i)
            if found is not None:
                body, close = found
                if is_test_attribute(body):
                    return True
                i = close
                continue
        i += 1
    return False


def count_test_attrs(tokens) -> int:
    """Every test attribute in a token stream, wherever it sits."""
    count = 0
    i = 0
    n = len(tokens)
    while i < n:
        if tokens[i].text == "#" and i + 1 < n and tokens[i + 1].text == "[":
            found = attr_body_at(tokens, i)
            if found is not None:
                body, close = found
                if is_test_attribute(body):
                    count += 1
                i = close
                continue
        i += 1
    return count


def find_include_macro_lines(tokens) -> list[int]:
    """Lines of `include!(...)` invocations in *tokens*.

    Only `include!` injects items the scanners cannot see; the other
    location-dependent macros (`module_path!`, `file!`, `line!`, ...) do not,
    so they stay allowed (the store tree uses `module_path!`). String
    literals are single tokens, so fixture text inside a string is not seen.
    """
    lines: list[int] = []
    for idx in range(len(tokens) - 2):
        tok = tokens[idx]
        if tok.kind != "ident" or norm_ident(tok.text) != "include":
            continue
        if tokens[idx + 1].text == "!" and tokens[idx + 2].text in ("(", "[", "{"):
            lines.append(tok.line)
    return lines


# ---------------------------------------------------------------------------
# Strict JSON input loading
# ---------------------------------------------------------------------------


class StrictJsonError(ValueError):
    """A JSON input is unreadable, not UTF-8, has a repeated key, or is malformed.

    `kind` is one of "read", "encoding", "duplicate", "syntax".
    """

    def __init__(self, message: str, kind: str) -> None:
        super().__init__(message)
        self.kind = kind


def load_strict_json(path, what: str):
    """Read *path* as UTF-8 JSON, refusing a repeated object key anywhere."""
    file = Path(path)
    try:
        raw = file.read_bytes()
    except OSError as exc:
        raise StrictJsonError(f"cannot read {what} {file}: {exc}", "read") from exc
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise StrictJsonError(
            f"{what} {file} is not valid UTF-8: {exc}", "encoding"
        ) from exc

    def keep_unique(pairs):
        seen: set[str] = set()
        for key, _value in pairs:
            if key in seen:
                raise StrictJsonError(
                    f"repeated object key {key!r} in {what} {file}", "duplicate"
                )
            seen.add(key)
        return dict(pairs)

    try:
        return json.loads(text, object_pairs_hook=keep_unique)
    except json.JSONDecodeError as exc:
        raise StrictJsonError(f"malformed {what} {file}: {exc}", "syntax") from exc
