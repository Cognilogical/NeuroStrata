#!/usr/bin/env python3
"""Mechanical verifier for the ladybug store module split.

Scans Rust source items under ``src/store/ladybug.rs`` and
``src/store/ladybug/**/*.rs``, emits a deterministic manifest, and verifies
that a later tree contains every base item exactly once with the same
normalized token hash (allowing pure relocation and declared renames).
"""
from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path


class VerifierError(Exception):
    """A deterministic, user-facing verification failure."""


class Token:
    __slots__ = ("text", "line", "kind")

    def __init__(self, text: str, line: int, kind: str) -> None:
        self.text = text
        self.line = line
        self.kind = kind

    def __repr__(self) -> str:  # pragma: no cover - debugging aid
        return f"Token({self.text!r}, {self.line}, {self.kind!r})"


MULTI_PUNCT = (
    "..=",
    "...",
    "<<=",
    ">>=",
    "::",
    "->",
    "=>",
    "..",
    "==",
    "!=",
    "<=",
    ">=",
    "&&",
    "||",
    "+=",
    "-=",
    "*=",
    "/=",
    "%=",
    "&=",
    "|=",
    "^=",
)


def _is_ident_start(ch: str) -> bool:
    return ch == "_" or ch.isalpha()


def _is_ident_continue(ch: str) -> bool:
    return ch == "_" or ch.isalnum()


def _match_raw_string(src: str, i: int) -> int | None:
    """Return the end index of a raw string literal starting at *i*, if any."""
    n = len(src)
    j = i
    if src[j] in "bc":
        if j + 1 < n and src[j + 1] == "r":
            j += 2
        else:
            return None
    elif src[j] == "r":
        j += 1
    else:
        return None
    hashes_start = j
    while j < n and src[j] == "#":
        j += 1
    hashes = j - hashes_start
    if j >= n or src[j] != '"':
        return None
    j += 1
    while j < n:
        if src[j] == '"':
            k = j + 1
            count = 0
            while k < n and count < hashes and src[k] == "#":
                k += 1
                count += 1
            if count == hashes:
                return k
        j += 1
    return n


def _match_char_literal(src: str, i: int) -> int | None:
    """Return the end index of a char literal starting at *i*, if any."""
    n = len(src)
    if i + 1 >= n:
        return None
    if src[i + 1] == "\\":
        j = i + 2
        if j < n and src[j] == "u" and j + 1 < n and src[j + 1] == "{":
            close = src.find("}", j + 2)
            if close == -1:
                return None
            j = close + 1
        else:
            j += 1
        if j < n and src[j] == "'":
            return j + 1
        return None
    if i + 2 < n and src[i + 2] == "'":
        return i + 3
    return None


def tokenize(src: str) -> list[Token]:
    tokens: list[Token] = []
    i = 0
    n = len(src)
    line = 1
    while i < n:
        ch = src[i]
        if ch.isspace():
            j = i + 1
            while j < n and src[j].isspace():
                j += 1
            line += src.count("\n", i, j)
            i = j
            continue
        if src.startswith("//", i):
            j = i + 2
            while j < n and src[j] != "\n":
                j += 1
            text = src[i:j]
            is_doc = (src.startswith("///", i) and not src.startswith("////", i)) or src.startswith("//!", i)
            if is_doc:
                tokens.append(Token(text, line, "doc"))
            line += text.count("\n")
            i = j
            continue
        if src.startswith("/*", i):
            j = i + 2
            depth = 1
            while j < n and depth > 0:
                if src.startswith("/*", j):
                    depth += 1
                    j += 2
                elif src.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            text = src[i:j]
            is_doc = (src.startswith("/**", i) and text != "/**/") or src.startswith("/*!", i)
            if is_doc:
                tokens.append(Token(text, line, "doc"))
            line += text.count("\n")
            i = j
            continue
        if ch in "rbc":
            raw_end = _match_raw_string(src, i)
            if raw_end is not None:
                text = src[i:raw_end]
                tokens.append(Token(text, line, "string"))
                line += text.count("\n")
                i = raw_end
                continue
        if ch == '"':
            j = i + 1
            while j < n:
                if src[j] == "\\":
                    j += 2
                elif src[j] == '"':
                    j += 1
                    break
                else:
                    j += 1
            text = src[i:j]
            tokens.append(Token(text, line, "string"))
            line += text.count("\n")
            i = j
            continue
        if ch == "'":
            char_end = _match_char_literal(src, i)
            if char_end is not None:
                text = src[i:char_end]
                tokens.append(Token(text, line, "char"))
                line += text.count("\n")
                i = char_end
                continue
            tokens.append(Token("'", line, "punct"))
            i += 1
            continue
        if _is_ident_start(ch):
            j = i + 1
            while j < n and _is_ident_continue(src[j]):
                j += 1
            tokens.append(Token(src[i:j], line, "ident"))
            i = j
            continue
        if ch.isdigit():
            j = i + 1
            while j < n and (_is_ident_continue(src[j]) or src[j] == "."):
                j += 1
            tokens.append(Token(src[i:j], line, "number"))
            i = j
            continue
        matched = None
        for punct in MULTI_PUNCT:
            if src.startswith(punct, i):
                matched = punct
                break
        if matched is not None:
            tokens.append(Token(matched, line, "punct"))
            i += len(matched)
            continue
        tokens.append(Token(ch, line, "punct"))
        i += 1
    return tokens


def match_delim(tokens: list[Token], idx: int) -> int:
    """Return the index just after the delimiter group starting at *idx*."""
    pairs = {"{": "}", "(": ")", "[": "]"}
    opening = tokens[idx].text
    if opening not in pairs:
        raise VerifierError(f"internal scanner error: expected delimiter at line {tokens[idx].line}")
    stack = [pairs[opening]]
    j = idx + 1
    while j < len(tokens):
        text = tokens[j].text
        if text in pairs:
            stack.append(pairs[text])
        elif text in ("}", ")", "]"):
            if not stack or stack[-1] != text:
                raise VerifierError(f"unbalanced delimiter {text!r} at line {tokens[j].line}")
            stack.pop()
            if not stack:
                return j + 1
        j += 1
    raise VerifierError(f"unclosed delimiter {opening!r} at line {tokens[idx].line}")


def hash_tokens(tokens: list[Token], name_idx: int | None) -> str:
    parts = [tok.text for idx, tok in enumerate(tokens) if idx != name_idx]
    payload = "\x00".join(parts).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def _append_tokens(target: list[Token], tokens: list[Token], start: int, end: int) -> None:
    target.extend(tokens[start:end])


def _skip_unknown(tokens: list[Token], i: int, end: int) -> int:
    while i < end:
        text = tokens[i].text
        if text in ("(", "["):
            i = match_delim(tokens, i)
        elif text == "{":
            return match_delim(tokens, i)
        elif text == ";":
            return i + 1
        else:
            i += 1
    return end


def _try_macro_call(tokens: list[Token], i: int, end: int):
    start = i
    j = i
    if j < end and tokens[j].text == "::":
        j += 1
    if j >= end or tokens[j].kind != "ident":
        return None
    path_parts = []
    if start != j:
        path_parts.append("::")
    path_parts.append(tokens[j].text)
    j += 1
    while j + 1 < end and tokens[j].text == "::" and tokens[j + 1].kind == "ident":
        path_parts.append("::")
        path_parts.append(tokens[j + 1].text)
        j += 2
    if j + 1 >= end or tokens[j].text != "!":
        return None
    delim_idx = j + 1
    if tokens[delim_idx].text not in ("{", "(", "["):
        return None
    close = match_delim(tokens, delim_idx)
    end_idx = close
    if end_idx < end and tokens[end_idx].text == ";":
        end_idx += 1
    return start, "".join(path_parts), end_idx


def _extract_impl_methods(tokens: list[Token], start: int, end: int) -> list[str]:
    methods: list[str] = []
    i = start
    while i < end:
        while i < end:
            if tokens[i].kind == "doc":
                i += 1
                continue
            if tokens[i].text == "#" and i + 1 < end and tokens[i + 1].text == "[":
                i = match_delim(tokens, i + 1)
                continue
            if (
                tokens[i].text == "#"
                and i + 2 < end
                and tokens[i + 1].text == "!"
                and tokens[i + 2].text == "["
            ):
                i = match_delim(tokens, i + 2)
                continue
            break
        if i >= end:
            break
        while i < end:
            text = tokens[i].text
            if text == "pub":
                i += 1
                if i < end and tokens[i].text == "(":
                    i = match_delim(tokens, i)
                continue
            if text == "const":
                j = i + 1
                if j < end and tokens[j].text in ("fn", "unsafe", "extern", "async"):
                    i += 1
                    continue
                break
            if text in ("default", "unsafe", "async"):
                i += 1
                continue
            if text == "extern":
                i += 1
                if i < end and tokens[i].kind == "string":
                    i += 1
                continue
            break
        if i >= end:
            break
        if tokens[i].text == "fn":
            i += 1
            if i < end and tokens[i].kind == "ident":
                methods.append(tokens[i].text)
                i += 1
            while i < end:
                text = tokens[i].text
                if text in ("(", "["):
                    i = match_delim(tokens, i)
                elif text == "{":
                    i = match_delim(tokens, i)
                    break
                elif text == ";":
                    i += 1
                    break
                else:
                    i += 1
            continue
        if tokens[i].text == ";":
            i += 1
            continue
        before = i
        i = _skip_unknown(tokens, i, end)
        if i == before:
            i += 1
    return methods


def _parse_items(
    tokens: list[Token],
    start: int,
    end: int,
    module: list[str],
    file_rel: str,
    items: list[dict],
    seen: dict[str, tuple[str, int]],
) -> None:
    module_prefix = "::".join(module)
    i = start

    def record(
        kind: str,
        key_tail: str,
        item_tokens: list[Token],
        name_idx: int | None,
    ) -> None:
        key = f"{kind}:{module_prefix}::{key_tail}" if module_prefix else f"{kind}:{key_tail}"
        if key in seen:
            prev_file, prev_line = seen[key]
            raise VerifierError(
                f"duplicate item key: {key} (first at {prev_file}:{prev_line}, again at {file_rel}:{item_tokens[0].line})"
            )
        seen[key] = (file_rel, item_tokens[0].line)
        items.append(
            {
                "kind": kind,
                "key": key,
                "file": file_rel,
                "line": item_tokens[0].line,
                "hash": hash_tokens(item_tokens, name_idx),
                "tokens": len(item_tokens),
            }
        )

    while i < end:
        prefix: list[Token] = []
        while i < end:
            if tokens[i].kind == "doc":
                prefix.append(tokens[i])
                i += 1
                continue
            if tokens[i].text == "#":
                if i + 1 < end and tokens[i + 1].text == "[":
                    close = match_delim(tokens, i + 1)
                    prefix.extend(tokens[i:close])
                    i = close
                    continue
                if (
                    i + 2 < end
                    and tokens[i + 1].text == "!"
                    and tokens[i + 2].text == "["
                ):
                    close = match_delim(tokens, i + 2)
                    prefix.extend(tokens[i:close])
                    i = close
                    continue
            break
        if i >= end:
            break
        if tokens[i].text == ";":
            i += 1
            continue

        head: list[Token] = []
        while i < end:
            text = tokens[i].text
            if text == "pub":
                head.append(tokens[i])
                i += 1
                if i < end and tokens[i].text == "(":
                    close = match_delim(tokens, i)
                    head.extend(tokens[i:close])
                    i = close
                continue
            if text in ("default", "unsafe", "async", "auto"):
                head.append(tokens[i])
                i += 1
                continue
            if text == "extern":
                head.append(tokens[i])
                i += 1
                if i < end and tokens[i].kind == "string":
                    head.append(tokens[i])
                    i += 1
                continue
            if text == "const":
                j = i + 1
                if j < end and tokens[j].text in ("fn", "unsafe", "extern", "async"):
                    head.append(tokens[i])
                    i += 1
                    continue
                break
            break
        if i >= end:
            break

        kw = tokens[i].text
        if kw == "use":
            i = _skip_unknown(tokens, i, end)
            continue

        if kw == "fn":
            item_tokens = list(prefix) + list(head)
            item_tokens.append(tokens[i])
            i += 1
            if i >= end or tokens[i].kind != "ident":
                raise VerifierError(f"malformed fn declaration at {file_rel}:{item_tokens[-1].line}")
            name_idx = len(item_tokens)
            name = tokens[i].text
            item_tokens.append(tokens[i])
            i += 1
            while i < end:
                text = tokens[i].text
                if text in ("(", "["):
                    close = match_delim(tokens, i)
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                elif text == "{":
                    close = match_delim(tokens, i)
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                    break
                elif text == ";":
                    item_tokens.append(tokens[i])
                    i += 1
                    break
                else:
                    item_tokens.append(tokens[i])
                    i += 1
            record("fn", name, item_tokens, name_idx)
            continue

        if kw in ("struct", "enum"):
            item_tokens = list(prefix) + list(head)
            item_tokens.append(tokens[i])
            i += 1
            if i >= end or tokens[i].kind != "ident":
                raise VerifierError(f"malformed {kw} declaration at {file_rel}:{item_tokens[-1].line}")
            name_idx = len(item_tokens)
            name = tokens[i].text
            item_tokens.append(tokens[i])
            i += 1
            while i < end:
                text = tokens[i].text
                if text in ("(", "["):
                    close = match_delim(tokens, i)
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                elif text == "{":
                    close = match_delim(tokens, i)
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                    break
                elif text == ";":
                    item_tokens.append(tokens[i])
                    i += 1
                    break
                else:
                    item_tokens.append(tokens[i])
                    i += 1
            record(kw, name, item_tokens, name_idx)
            continue

        if kw in ("const", "static"):
            item_tokens = list(prefix) + list(head)
            item_tokens.append(tokens[i])
            i += 1
            if kw == "static" and i < end and tokens[i].text == "mut":
                item_tokens.append(tokens[i])
                i += 1
            if i >= end or tokens[i].kind != "ident":
                raise VerifierError(f"malformed {kw} declaration at {file_rel}:{item_tokens[-1].line}")
            name_idx = len(item_tokens)
            name = tokens[i].text
            item_tokens.append(tokens[i])
            i += 1
            while i < end:
                text = tokens[i].text
                if text in ("(", "[", "{"):
                    close = match_delim(tokens, i)
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                elif text == ";":
                    item_tokens.append(tokens[i])
                    i += 1
                    break
                else:
                    item_tokens.append(tokens[i])
                    i += 1
            record(kw, name, item_tokens, name_idx)
            continue

        if kw == "mod":
            item_tokens = list(prefix) + list(head)
            item_tokens.append(tokens[i])
            i += 1
            if i >= end or tokens[i].kind != "ident":
                raise VerifierError(f"malformed mod declaration at {file_rel}:{item_tokens[-1].line}")
            name_idx = len(item_tokens)
            name = tokens[i].text
            item_tokens.append(tokens[i])
            i += 1
            if i < end and tokens[i].text == ";":
                item_tokens.append(tokens[i])
                i += 1
                record("mod", name, item_tokens, name_idx)
                continue
            if i < end and tokens[i].text == "{":
                close = match_delim(tokens, i)
                body_start = i + 1
                body_end = close - 1
                _parse_items(tokens, body_start, body_end, module + [name], file_rel, items, seen)
                i = close
                continue
            raise VerifierError(f"malformed mod declaration at {file_rel}:{item_tokens[-1].line}")

        if kw == "macro_rules":
            item_tokens = list(prefix) + list(head)
            item_tokens.append(tokens[i])
            i += 1
            if i >= end or tokens[i].text != "!":
                raise VerifierError(f"malformed macro_rules declaration at {file_rel}:{item_tokens[-1].line}")
            item_tokens.append(tokens[i])
            i += 1
            if i >= end or tokens[i].kind != "ident":
                raise VerifierError(f"malformed macro_rules declaration at {file_rel}:{item_tokens[-1].line}")
            name_idx = len(item_tokens)
            name = tokens[i].text
            item_tokens.append(tokens[i])
            i += 1
            if i >= end or tokens[i].text not in ("{", "(", "["):
                raise VerifierError(f"malformed macro_rules declaration at {file_rel}:{item_tokens[-1].line}")
            close = match_delim(tokens, i)
            _append_tokens(item_tokens, tokens, i, close)
            i = close
            if i < end and tokens[i].text == ";":
                item_tokens.append(tokens[i])
                i += 1
            record("macro_rules", name, item_tokens, name_idx)
            continue

        if kw == "impl":
            item_tokens = list(prefix) + list(head)
            item_tokens.append(tokens[i])
            i += 1
            header: list[Token] = []
            body_start = None
            body_close = None
            while i < end:
                text = tokens[i].text
                if text in ("(", "["):
                    close = match_delim(tokens, i)
                    header.extend(tokens[i:close])
                    i = close
                elif text == "{":
                    body_start = i
                    body_close = match_delim(tokens, i)
                    i = body_close
                    break
                elif text == ";":
                    i += 1
                    break
                else:
                    header.append(tokens[i])
                    i += 1
            if body_start is None or body_close is None:
                continue
            header_text = " ".join(tok.text for tok in header).strip()
            methods = _extract_impl_methods(tokens, body_start + 1, body_close - 1)
            item_tokens.extend(header)
            _append_tokens(item_tokens, tokens, body_start, body_close)
            tail = f"{header_text}::{','.join(methods)}"
            record("impl", tail, item_tokens, None)
            continue

        macro = _try_macro_call(tokens, i, end)
        if macro is not None:
            start_idx, path_text, end_idx = macro
            item_tokens = list(prefix) + list(head)
            _append_tokens(item_tokens, tokens, start_idx, end_idx)
            record("macro_call", path_text + "!", item_tokens, None)
            i = end_idx
            continue

        before = i
        i = _skip_unknown(tokens, i, end)
        if i == before:
            i += 1


def module_path_for_file(root: Path, path: Path) -> list[str]:
    rel = path.relative_to(root).as_posix()
    parts = rel.split("/")
    if parts and parts[0] == "src":
        parts = parts[1:]
    if parts and parts[-1].endswith(".rs"):
        parts[-1] = parts[-1][:-3]
    if parts and parts[-1] == "mod":
        parts = parts[:-1]
    return parts


def scan_root(root_arg: str) -> list[dict]:
    root = Path(root_arg)
    if not root.exists():
        raise VerifierError(f"missing root directory: {root}")
    if not root.is_dir():
        raise VerifierError(f"root is not a directory: {root}")
    files: list[Path] = []
    main_file = root / "src" / "store" / "ladybug.rs"
    if main_file.is_file():
        files.append(main_file)
    child_dir = root / "src" / "store" / "ladybug"
    if child_dir.is_dir():
        files.extend(sorted(p for p in child_dir.rglob("*.rs") if p.is_file()))
    files = sorted(set(files))
    items: list[dict] = []
    seen: dict[str, tuple[str, int]] = {}
    for path in files:
        try:
            text = path.read_text(encoding="utf-8")
        except OSError as exc:
            raise VerifierError(f"cannot read {path}: {exc}") from exc
        tokens = tokenize(text)
        rel = path.relative_to(root).as_posix()
        module = module_path_for_file(root, path)
        _parse_items(tokens, 0, len(tokens), module, rel, items, seen)
    items.sort(key=lambda item: (item["file"], item["line"], item["key"]))
    return items


def write_manifest(items: list[dict], out_arg: str) -> None:
    out = Path(out_arg)
    try:
        if out.parent and not out.parent.exists():
            out.parent.mkdir(parents=True, exist_ok=True)
        payload = json.dumps({"schema_version": 1, "items": items}, indent=2) + "\n"
        out.write_text(payload, encoding="utf-8")
    except OSError as exc:
        raise VerifierError(f"cannot write manifest {out}: {exc}") from exc


def load_base_manifest(path_arg: str) -> list[dict]:
    path = Path(path_arg)
    if not path.is_file():
        raise VerifierError(f"missing base manifest: {path}")
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise VerifierError(f"malformed manifest JSON in {path}: {exc}") from exc
    except OSError as exc:
        raise VerifierError(f"cannot read base manifest {path}: {exc}") from exc
    if not isinstance(doc, dict):
        raise VerifierError("malformed manifest: top level must be a JSON object")
    if doc.get("schema_version") != 1:
        raise VerifierError("malformed manifest: schema_version must be 1")
    raw_items = doc.get("items")
    if not isinstance(raw_items, list):
        raise VerifierError("malformed manifest: items must be a list")
    required = {"kind", "key", "file", "line", "hash", "tokens"}
    items: list[dict] = []
    seen: set[str] = set()
    for idx, item in enumerate(raw_items):
        if not isinstance(item, dict):
            raise VerifierError(f"malformed manifest item {idx}: not an object")
        missing = required - set(item.keys())
        if missing:
            raise VerifierError(f"malformed manifest item {idx}: missing fields {sorted(missing)}")
        if not isinstance(item["kind"], str) or not item["kind"]:
            raise VerifierError(f"malformed manifest item {idx}: invalid kind")
        if not isinstance(item["key"], str) or not item["key"]:
            raise VerifierError(f"malformed manifest item {idx}: invalid key")
        if not isinstance(item["file"], str):
            raise VerifierError(f"malformed manifest item {idx}: invalid file")
        if not isinstance(item["line"], int) or isinstance(item["line"], bool):
            raise VerifierError(f"malformed manifest item {idx}: invalid line")
        if not isinstance(item["hash"], str) or len(item["hash"]) != 64:
            raise VerifierError(f"malformed manifest item {idx}: invalid hash")
        if not isinstance(item["tokens"], int) or isinstance(item["tokens"], bool) or item["tokens"] <= 0:
            raise VerifierError(f"malformed manifest item {idx}: invalid tokens")
        if item["key"] in seen:
            raise VerifierError(f"duplicate key in base manifest: {item['key']}")
        seen.add(item["key"])
        items.append(item)
    return items


def load_move_map(path_arg: str | None) -> dict[str, str]:
    if path_arg is None:
        return {}
    path = Path(path_arg)
    if not path.is_file():
        raise VerifierError(f"missing move-map: {path}")
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise VerifierError(f"malformed move-map JSON in {path}: {exc}") from exc
    except OSError as exc:
        raise VerifierError(f"cannot read move-map {path}: {exc}") from exc
    if not isinstance(doc, dict) or not isinstance(doc.get("renames"), dict):
        raise VerifierError("malformed move-map: expected object with 'renames' object")
    renames: dict[str, str] = {}
    for old, new in doc["renames"].items():
        if not isinstance(old, str) or not isinstance(new, str) or not old or not new:
            raise VerifierError("malformed move-map: renames must map non-empty strings")
        renames[old] = new
    return renames


def _leaf_name(key: str) -> str:
    return key.rsplit("::", 1)[-1]


def verify_tree(base_items: list[dict], root_arg: str, renames: dict[str, str]) -> list[str]:
    current_items = scan_root(root_arg)
    current_by_key = {item["key"]: item for item in current_items}
    base_by_key = {item["key"]: item for item in base_items}
    failures: list[str] = []

    for old in sorted(renames):
        if old not in base_by_key:
            failures.append(f"missing: move-map source not in base manifest: {old}")

    remaining = dict(current_by_key)
    claimed: set[str] = set()
    unmatched_base: list[dict] = []

    for base_key in sorted(base_by_key):
        base_item = base_by_key[base_key]
        if base_key in remaining:
            current_item = remaining.pop(base_key)
            claimed.add(base_key)
            if current_item["hash"] != base_item["hash"]:
                failures.append(
                    f"changed: {base_key} ({base_item['file']}:{base_item['line']} -> "
                    f"{current_item['file']}:{current_item['line']})"
                )
        else:
            unmatched_base.append(base_item)

    for base_item in unmatched_base:
        base_key = base_item["key"]
        if base_key in renames:
            target = renames[base_key]
            if target not in current_by_key:
                failures.append(f"missing: {base_key} (move-map target {target} not found)")
                continue
            if target in claimed or target not in remaining:
                failures.append(f"duplicate: {base_key} (move-map target {target} already matched)")
                continue
            current_item = remaining.pop(target)
            claimed.add(target)
            if current_item["hash"] != base_item["hash"]:
                failures.append(f"changed: {base_key} (renamed to {target})")
            continue
        leaf = _leaf_name(base_key)
        candidates = [
            key
            for key, item in remaining.items()
            if item["kind"] == base_item["kind"]
            and item["hash"] == base_item["hash"]
            and _leaf_name(key) == leaf
        ]
        if len(candidates) == 1:
            chosen = candidates[0]
            remaining.pop(chosen)
            claimed.add(chosen)
        elif len(candidates) > 1:
            failures.append(
                f"duplicate: ambiguous relocation for {base_key}: {', '.join(sorted(candidates))}"
            )
        else:
            failures.append(
                f"missing: {base_key} ({base_item['file']}:{base_item['line']})"
            )

    for key in sorted(remaining):
        item = remaining[key]
        failures.append(f"unexpected: {key} ({item['file']}:{item['line']})")
    return failures


def cmd_inventory(args: argparse.Namespace) -> int:
    items = scan_root(args.root)
    write_manifest(items, args.out)
    return 0


def cmd_verify(args: argparse.Namespace) -> int:
    base_items = load_base_manifest(args.base)
    renames = load_move_map(args.move_map)
    failures = verify_tree(base_items, args.root, renames)
    if failures:
        for line in failures:
            print(f"error: {line}", file=sys.stderr)
        return 1
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Inventory and verify the mechanical ladybug store module split."
    )
    subparsers = parser.add_subparsers(dest="command", required=True)
    inv = subparsers.add_parser("inventory", help="write a manifest of store items")
    inv.add_argument("--root", required=True, help="repository root")
    inv.add_argument("--out", required=True, help="output manifest path")
    inv.set_defaults(func=cmd_inventory)
    ver = subparsers.add_parser("verify", help="verify a tree against a base manifest")
    ver.add_argument("--base", required=True, help="base manifest path")
    ver.add_argument("--root", required=True, help="repository root")
    ver.add_argument("--move-map", default=None, help="optional declared-rename map")
    ver.set_defaults(func=cmd_verify)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except VerifierError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
