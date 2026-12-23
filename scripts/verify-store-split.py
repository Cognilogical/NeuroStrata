#!/usr/bin/env python3
"""Mechanical verifier for the ladybug store module split.

Scans Rust source items under ``src/store/ladybug.rs`` and
``src/store/ladybug/**/*.rs``, emits a deterministic manifest, and verifies
that a later tree contains every base item exactly once with the same
normalized token hash (allowing pure relocation and declared renames).
"""
from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import json
import os
import stat
import sys
from pathlib import Path


class VerifierError(Exception):
    """A deterministic, user-facing verification failure."""


class Token:
    __slots__ = ("text", "line", "kind", "joint")

    def __init__(self, text: str, line: int, kind: str, joint: bool = False) -> None:
        self.text = text
        self.line = line
        self.kind = kind
        self.joint = joint

    def __repr__(self) -> str:  # pragma: no cover - debugging aid
        return f"Token({self.text!r}, {self.line}, {self.kind!r}, joint={self.joint!r})"


DELIM_PUNCT = frozenset("()[]{}")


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


def _normalize_doc(text: str) -> str:
    return text.replace("\r\n", "\n")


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
    raise VerifierError("unclosed raw string literal")


def _match_char_literal(src: str, i: int, *, is_byte: bool = False) -> int | None:
    """Return the end index of a char literal starting at *i*, if any."""
    n = len(src)
    if i + 1 >= n or src[i + 1] in ("'", "\n", "\r", "\t"):
        return None
    if src[i + 1] == "\\":
        j = i + 2
        if j >= n:
            return None
        esc = src[j]
        if esc == "u" and not is_byte and j + 1 < n and src[j + 1] == "{":
            close = src.find("}", j + 2)
            if close == -1:
                return None
            body = src[j + 2 : close]
            if not body or body[0] not in "0123456789abcdefABCDEF":
                return None
            hex_digits = [c for c in body if c != "_"]
            if (
                not (1 <= len(hex_digits) <= 6)
                or not all(c in "0123456789abcdefABCDEF" for c in hex_digits)
            ):
                return None
            cp = int("".join(hex_digits), 16)
            if cp > 0x10FFFF or 0xD800 <= cp <= 0xDFFF:
                return None
            j = close + 1
        elif esc == "x":
            if j + 2 >= n:
                return None
            if not all(c in "0123456789abcdefABCDEF" for c in (src[j + 1], src[j + 2])):
                return None
            if not is_byte and src[j + 1] not in "01234567":
                return None
            j += 3
        elif esc in ("n", "r", "t", "\\", "0", "'", '"'):
            j += 1
        else:
            return None
        if j < n and src[j] == "'":
            return j + 1
        return None
    if (not is_byte or ord(src[i + 1]) < 128) and i + 2 < n and src[i + 2] == "'":
        return i + 3
    return None


def _scan_literal_suffix(src: str, end: int) -> int:
    n = len(src)
    if end < n and _is_ident_start(src[end]):
        j = end + 1
        while j < n and _is_ident_continue(src[j]):
            j += 1
        return j
    return end


def _scan_number(src: str, i: int) -> int:
    n = len(src)
    j = i
    if j + 1 < n and src[j] == "0" and src[j + 1] in "xXoObB":
        j += 2
        while j < n and (src[j].isalnum() or src[j] == "_"):
            j += 1
        return j
    while j < n and (src[j].isdigit() or src[j] == "_"):
        j += 1
    if j < n and src[j] == ".":
        if j + 1 < n and src[j + 1].isdigit():
            j += 1
            while j < n and (src[j].isdigit() or src[j] == "_"):
                j += 1
        elif j + 1 == n or (src[j + 1] != "." and not _is_ident_start(src[j + 1])):
            return j + 1
    if j < n and src[j] in "eE":
        k = j + 1
        if k < n and src[k] in "+-":
            k += 1
        if k < n and src[k].isdigit():
            j = k + 1
            while j < n and (src[j].isdigit() or src[j] == "_"):
                j += 1
    while j < n and _is_ident_continue(src[j]):
        j += 1
    return j


def _scan_quoted(src: str, start: int, quote: int, line: int) -> int:
    n = len(src)
    j = quote + 1
    closed = False
    while j < n:
        if src[j] == "\\":
            j += 2
        elif src[j] == '"':
            j += 1
            closed = True
            break
        else:
            j += 1
    if not closed:
        raise VerifierError(f"unclosed string literal at line {line}")
    return j


def tokenize(src: str) -> list[Token]:
    tokens: list[Token] = []
    spans: list[tuple[int, int]] = []

    def emit(text: str, tok_line: int, kind: str, start: int, end: int) -> None:
        tokens.append(Token(text, tok_line, kind))
        spans.append((start, end))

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
            if j < n and src[j] == "\n" and text.endswith("\r"):
                text = text[:-1]
            if src.startswith("//!", i):
                emit(_normalize_doc(text), line, "doc_inner", i, j)
            elif src.startswith("///", i) and not src.startswith("////", i):
                emit(_normalize_doc(text), line, "doc", i, j)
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
            if depth > 0:
                raise VerifierError(f"unclosed block comment at line {line}")
            text = src[i:j]
            if src.startswith("/*!", i):
                emit(_normalize_doc(text), line, "doc_inner", i, j)
            elif src.startswith("/**", i) and not src.startswith("/***", i) and text != "/**/":
                emit(_normalize_doc(text), line, "doc", i, j)
            line += text.count("\n")
            i = j
            continue
        if ch in "rbc":
            raw_end = _match_raw_string(src, i)
            if raw_end is not None:
                raw_end = _scan_literal_suffix(src, raw_end)
                text = src[i:raw_end]
                emit(text, line, "string", i, raw_end)
                line += text.count("\n")
                i = raw_end
                continue
        if ch == "r" and i + 2 < n and src[i + 1] == "#" and _is_ident_start(src[i + 2]):
            j = i + 3
            while j < n and _is_ident_continue(src[j]):
                j += 1
            emit(src[i:j], line, "ident", i, j)
            i = j
            continue
        if ch in "bc" and i + 1 < n and src[i + 1] == '"':
            j = _scan_quoted(src, i, i + 1, line)
            j = _scan_literal_suffix(src, j)
            text = src[i:j]
            emit(text, line, "string", i, j)
            line += text.count("\n")
            i = j
            continue
        if ch == "b" and i + 1 < n and src[i + 1] == "'":
            char_end = _match_char_literal(src, i + 1, is_byte=True)
            if char_end is None:
                raise VerifierError(f"malformed byte literal at line {line}")
            char_end = _scan_literal_suffix(src, char_end)
            text = src[i:char_end]
            emit(text, line, "char", i, char_end)
            line += text.count("\n")
            i = char_end
            continue
        if ch == '"':
            j = _scan_quoted(src, i, i, line)
            j = _scan_literal_suffix(src, j)
            text = src[i:j]
            emit(text, line, "string", i, j)
            line += text.count("\n")
            i = j
            continue
        if ch == "'":
            char_end = _match_char_literal(src, i)
            if char_end is not None:
                char_end = _scan_literal_suffix(src, char_end)
                text = src[i:char_end]
                emit(text, line, "char", i, char_end)
                line += text.count("\n")
                i = char_end
                continue
            emit("'", line, "punct", i, i + 1)
            i += 1
            continue
        if _is_ident_start(ch):
            j = i + 1
            while j < n and _is_ident_continue(src[j]):
                j += 1
            emit(src[i:j], line, "ident", i, j)
            i = j
            continue
        if ch.isdigit():
            j = _scan_number(src, i)
            emit(src[i:j], line, "number", i, j)
            i = j
            continue
        matched = None
        for punct in MULTI_PUNCT:
            if src.startswith(punct, i):
                matched = punct
                break
        if matched is not None:
            emit(matched, line, "punct", i, i + len(matched))
            i += len(matched)
            continue
        emit(ch, line, "punct", i, i + 1)
        i += 1
    for idx in range(len(tokens) - 1):
        cur = tokens[idx]
        nxt = tokens[idx + 1]
        if spans[idx][1] == spans[idx + 1][0] and (
            (
                cur.kind == "punct"
                and nxt.kind == "punct"
                and cur.text not in DELIM_PUNCT
                and nxt.text not in DELIM_PUNCT
            )
            or (cur.kind == "punct" and cur.text == "'" and nxt.kind == "ident")
        ):
            cur.joint = True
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


def _token_hash_part(tok: Token, keep_joint: bool) -> str:
    return f"{tok.text}\x01" if (keep_joint and tok.joint) else tok.text


def hash_tokens(
    tokens: list[Token],
    exclude_indices: set[int] | None = None,
    context: tuple[Token, ...] = (),
) -> str:
    excluded = exclude_indices or set()
    parts: list[str] = []
    ctx_len = len(context)
    # Context slices are hashed separately from item tokens, so next_ctx is
    # None on the final context token and cross-boundary jointness is never
    # emitted into item tokens.
    for idx, tok in enumerate(context):
        next_ctx = context[idx + 1] if idx + 1 < ctx_len else None
        keep_joint = next_ctx is not None and (
            (next_ctx.kind == "punct" and next_ctx.text not in DELIM_PUNCT)
            or (tok.kind == "punct" and tok.text == "'" and next_ctx.kind == "ident")
        )
        parts.append(_token_hash_part(tok, keep_joint))
    tok_len = len(tokens)
    for idx, tok in enumerate(tokens):
        if idx in excluded:
            continue
        next_tok = (
            tokens[idx + 1]
            if (idx + 1 < tok_len and (idx + 1) not in excluded)
            else None
        )
        keep_joint = next_tok is not None and (
            (next_tok.kind == "punct" and next_tok.text not in DELIM_PUNCT)
            or (tok.kind == "punct" and tok.text == "'" and next_tok.kind == "ident")
        )
        parts.append(_token_hash_part(tok, keep_joint))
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
        elif text in ("}", ")", "]"):
            raise VerifierError(f"unbalanced delimiter {text!r} at line {tokens[i].line}")
        elif text == ";":
            return i + 1
        else:
            i += 1
    return end


def _macro_call_discriminator(item_tokens: list[Token]) -> str:
    delim_idx = None
    for idx, tok in enumerate(item_tokens):
        if tok.text == "!" and idx + 1 < len(item_tokens) and item_tokens[idx + 1].text in ("{", "(", "["):
            delim_idx = idx + 1
            break
    names: list[str] = []
    if delim_idx is not None:
        close = match_delim(item_tokens, delim_idx)
        i = delim_idx + 1
        end = close - 1
        while i < end:
            tok = item_tokens[i]
            if tok.kind == "ident" and tok.text in (
                "static",
                "const",
                "fn",
                "struct",
                "enum",
                "type",
                "union",
                "trait",
            ):
                j = i + 1
                if tok.text == "static" and j < end and item_tokens[j].text == "mut":
                    j += 1
                if tok.text == "const" and j < end and item_tokens[j].text in ("fn", "unsafe", "extern", "async"):
                    i += 1
                    continue
                if j < end and item_tokens[j].kind == "ident":
                    names.append(item_tokens[j].text)
                    i = j + 1
                    continue
            i += 1
    if names:
        return ",".join(names)
    return "h" + hash_tokens(item_tokens)[:12]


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


def _extract_impl_methods(tokens: list[Token], start: int, end: int) -> list[tuple[str, int]]:
    methods: list[tuple[str, int]] = []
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
                methods.append((tokens[i].text, i))
                i += 1
            angle_depth = 0
            while i < end:
                text = tokens[i].text
                if text in ("(", "["):
                    i = match_delim(tokens, i)
                elif text == "<":
                    angle_depth += 1
                    i += 1
                elif text == ">" and angle_depth > 0:
                    angle_depth -= 1
                    i += 1
                elif text == "{":
                    if angle_depth > 0:
                        i = match_delim(tokens, i)
                    else:
                        i = match_delim(tokens, i)
                        break
                elif text == ";" and angle_depth == 0:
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


_NON_SEMANTIC_INNER_ATTRS = frozenset(
    {"allow", "warn", "deny", "forbid", "expect", "doc"}
)


def _is_semantic_inner_attr(inner_tokens: list[Token]) -> bool:
    if (
        len(inner_tokens) < 5
        or inner_tokens[0].text != "#"
        or inner_tokens[1].text != "!"
        or inner_tokens[2].text != "["
        or inner_tokens[-1].text != "]"
    ):
        return True
    path_idx = 3
    tok = inner_tokens[path_idx]
    if tok.kind != "ident":
        return True
    if path_idx > 0 and inner_tokens[path_idx - 1].text == "::":
        return True
    if path_idx + 1 < len(inner_tokens) and inner_tokens[path_idx + 1].text == "::":
        return True
    return _normalized_ident_text(tok.text) not in _NON_SEMANTIC_INNER_ATTRS


# Only stable Scope::BuiltinAttrs non-macro attributes (where rustc enforces
# AmbiguityKind::BuiltinAttr against shadowing) are allowlisted here. Prelude
# macros, tool-prelude attributes, removed/unstable attributes, and raw-ident
# attributes fail closed as macro_boundary = True.
_BUILTIN_NON_MACRO_ATTRS = frozenset(
    {
        "allow",
        "warn",
        "deny",
        "forbid",
        "expect",
        "doc",
        "deprecated",
        "must_use",
        "cfg",
        "inline",
        "cold",
        "track_caller",
        "repr",
        "non_exhaustive",
        "no_mangle",
        "export_name",
        "link_name",
        "link_section",
        "used",
        "link",
        "target_feature",
        "automatically_derived",
        "ignore",
        "should_panic",
        "no_implicit_prelude",
        "recursion_limit",
        "type_length_limit",
        "windows_subsystem",
        "no_std",
        "no_main",
        "crate_name",
        "crate_type",
        "panic_handler",
        "collapse_debuginfo",
        "instruction_set",
        "naked",
        "debugger_visualizer",
    }
)


def _split_meta_commas(tokens: list[Token]) -> tuple[list[list[Token]], bool] | None:
    if not tokens:
        return [], False
    parts: list[list[Token]] = []
    current: list[Token] = []
    saw_comma = False
    i = 0
    while i < len(tokens):
        text = tokens[i].text
        if text in ("(", "[", "{"):
            try:
                close = match_delim(tokens, i)
            except VerifierError:
                return None
            current.extend(tokens[i:close])
            i = close
            continue
        if text in (")", "]", "}"):
            return None
        if text == ",":
            if not current:
                return None
            parts.append(current)
            current = []
            saw_comma = True
            i += 1
            continue
        current.append(tokens[i])
        i += 1
    if current:
        parts.append(current)
    return parts, saw_comma


def _parse_attr_path(tokens: list[Token]) -> tuple[bool, list[str], int] | None:
    if not tokens:
        return None
    i = 0
    leading_colons = False
    if tokens[0].text == "::":
        leading_colons = True
        i = 1
    if i >= len(tokens) or tokens[i].kind != "ident":
        return None
    segments = [tokens[i].text]
    i += 1
    while i < len(tokens) and tokens[i].text == "::":
        i += 1
        if i >= len(tokens) or tokens[i].kind != "ident":
            return None
        segments.append(tokens[i].text)
        i += 1
    return leading_colons, segments, i


def _is_plain_rust_string_literal(tok: Token) -> bool:
    if tok.kind != "string" or not tok.text:
        return False
    if tok.text[0] == '"':
        return tok.text.endswith('"')
    if tok.text[0] == "r":
        hashes = 0
        while 1 + hashes < len(tok.text) and tok.text[1 + hashes] == "#":
            hashes += 1
        return tok.text.endswith('"' + "#" * hashes)
    return False


def _is_valid_cfg_predicate(tokens: list[Token]) -> bool:
    if not tokens:
        return False
    if len(tokens) == 1:
        return tokens[0].kind == "ident"
    if len(tokens) == 3 and tokens[0].kind == "ident" and tokens[1].text == "=":
        return _is_plain_rust_string_literal(tokens[2])
    if len(tokens) >= 3 and tokens[0].kind == "ident" and tokens[1].text == "(":
        name = _normalized_ident_text(tokens[0].text)
        if name not in ("all", "any", "not"):
            return False
        try:
            if match_delim(tokens, 1) != len(tokens):
                return False
        except VerifierError:
            return False
        split = _split_meta_commas(tokens[2:-1])
        if split is None:
            return False
        parts, saw_comma = split
        if name == "not":
            return (
                len(parts) == 1
                and not saw_comma
                and _is_valid_cfg_predicate(parts[0])
            )
        return all(_is_valid_cfg_predicate(part) for part in parts)
    return False


def _meta_is_macro_boundary(meta_tokens: list[Token]) -> bool:
    parsed = _parse_attr_path(meta_tokens)
    if parsed is None:
        return True
    leading_colons, segments, rest_idx = parsed
    rest = meta_tokens[rest_idx:]
    if not leading_colons and segments == ["unsafe"]:
        if len(rest) < 2 or rest[0].text != "(":
            return True
        try:
            if match_delim(rest, 0) != len(rest):
                return True
        except VerifierError:
            return True
        return _meta_is_macro_boundary(rest[1:-1])
    if not leading_colons and segments == ["cfg"]:
        if len(rest) < 2 or rest[0].text != "(":
            return True
        try:
            if match_delim(rest, 0) != len(rest):
                return True
        except VerifierError:
            return True
        return not _is_valid_cfg_predicate(rest[1:-1])
    if not leading_colons and segments == ["cfg_attr"]:
        if len(rest) < 2 or rest[0].text != "(":
            return True
        try:
            if match_delim(rest, 0) != len(rest):
                return True
        except VerifierError:
            return True
        split = _split_meta_commas(rest[1:-1])
        if split is None:
            return True
        parts, saw_comma = split
        if not parts or not parts[0] or not _is_valid_cfg_predicate(parts[0]):
            return True
        if len(parts) == 1:
            return not saw_comma
        for part in parts[1:]:
            if not part or _meta_is_macro_boundary(part):
                return True
        return False
    if not leading_colons and len(segments) == 1 and segments[0] in _BUILTIN_NON_MACRO_ATTRS:
        if not rest:
            return False
        if rest[0].text == "=":
            if len(rest) != 2:
                return True
            val = rest[1]
            return not (
                val.kind in ("string", "char", "number")
                or (val.kind == "ident" and val.text in ("true", "false"))
            )
        if rest[0].text in ("(", "[", "{"):
            try:
                if match_delim(rest, 0) != len(rest):
                    return True
            except VerifierError:
                return True
            return any(tok.kind == "punct" and tok.text == "!" for tok in rest[1:-1])
        return True
    return True


def _item_has_macro_boundary_attr(kind: str, item_tokens: list[Token]) -> bool:
    if kind == "inner_attr":
        if (
            len(item_tokens) < 5
            or item_tokens[0].text != "#"
            or item_tokens[1].text != "!"
            or item_tokens[2].text != "["
            or item_tokens[-1].text != "]"
        ):
            return True
        return _meta_is_macro_boundary(item_tokens[3:-1])
    k = 0
    while k < len(item_tokens):
        if item_tokens[k].kind == "doc":
            k += 1
            continue
        if (
            item_tokens[k].text == "#"
            and k + 1 < len(item_tokens)
            and item_tokens[k + 1].text == "["
        ):
            try:
                close = match_delim(item_tokens, k + 1)
            except VerifierError:
                return True
            if _meta_is_macro_boundary(item_tokens[k + 2 : close - 1]):
                return True
            k = close
            continue
        break
    return False


def _leading_inner_attrs_have_macro_boundary(
    tokens: list[Token], start: int, end: int
) -> bool:
    k = start
    while k < end:
        if tokens[k].kind == "doc_inner":
            k += 1
            continue
        if (
            tokens[k].text == "#"
            and k + 2 < end
            and tokens[k + 1].text == "!"
            and tokens[k + 2].text == "["
        ):
            try:
                close = match_delim(tokens, k + 2)
            except VerifierError:
                return True
            if close > end:
                return True
            if _meta_is_macro_boundary(tokens[k + 3 : close - 1]):
                return True
            k = close
            continue
        break
    return False


def _parse_items(
    tokens: list[Token],
    start: int,
    end: int,
    module: list[str],
    file_rel: str,
    items: list[dict],
    seen: dict[str, tuple[str, int]],
    context: tuple[Token, ...],
    declared_contexts: dict[tuple[str, ...], tuple[Token, ...]] | None = None,
    item_tokens_by_id: dict[int, list[Token]] | None = None,
) -> None:
    module_prefix = "::".join(module)
    module_context = context
    use_count = 0
    extern_count = 0
    i = start

    def record(
        kind: str,
        key_tail: str,
        item_tokens: list[Token],
        name_idx: int | None = None,
        exclude_indices: set[int] | None = None,
        macro_boundary: bool = False,
    ) -> None:
        if exclude_indices is None:
            exclude = {name_idx} if name_idx is not None else set()
        else:
            exclude = set(exclude_indices)
        key = f"{kind}:{module_prefix}::{key_tail}" if module_prefix else f"{kind}:{key_tail}"
        digest = hash_tokens(item_tokens, exclude, module_context)
        is_boundary = macro_boundary or _item_has_macro_boundary_attr(kind, item_tokens)
        if kind == "macro_call":
            entry = {
                "kind": kind,
                "key": key,
                "module": module_prefix,
                "file": file_rel,
                "line": item_tokens[0].line,
                "hash": digest,
                "tokens": len(item_tokens),
                "macro_boundary": is_boundary,
                "_base_key": key,
                "_disc": _macro_call_discriminator(item_tokens),
            }
            items.append(entry)
            if item_tokens_by_id is not None:
                item_tokens_by_id[id(entry)] = list(item_tokens)
            return
        if key in seen:
            prev_file, prev_line = seen[key]
            raise VerifierError(
                f"duplicate item key: {key} (first at {prev_file}:{prev_line}, again at {file_rel}:{item_tokens[0].line})"
            )
        seen[key] = (file_rel, item_tokens[0].line)
        entry = {
            "kind": kind,
            "key": key,
            "module": module_prefix,
            "file": file_rel,
            "line": item_tokens[0].line,
            "hash": digest,
            "tokens": len(item_tokens),
            "macro_boundary": is_boundary,
        }
        items.append(entry)
        if item_tokens_by_id is not None:
            item_tokens_by_id[id(entry)] = list(item_tokens)

    def record_inner(kind: str, inner_tokens: list[Token]) -> None:
        own = hash_tokens(inner_tokens)
        base_tail = ("a" if kind == "inner_attr" else "d") + own[:12]
        tail = base_tail
        suffix = 2
        while True:
            key = f"{kind}:{module_prefix}::{tail}" if module_prefix else f"{kind}:{tail}"
            if key not in seen:
                break
            tail = f"{base_tail}#{suffix}"
            suffix += 1
        record(kind, tail, inner_tokens)

    while i < end:
        if tokens[i].kind == "doc_inner":
            tok = tokens[i]
            i += 1
            record_inner("inner_doc", [tok])
            continue
        if (
            tokens[i].text == "#"
            and i + 2 < end
            and tokens[i + 1].text == "!"
            and tokens[i + 2].text == "["
        ):
            close = match_delim(tokens, i + 2)
            inner_tokens = tokens[i:close]
            i = close
            record_inner("inner_attr", inner_tokens)
            if _is_semantic_inner_attr(inner_tokens):
                module_context = module_context + tuple(inner_tokens)
            continue
        if tokens[i].text in ("}", ")", "]"):
            raise VerifierError(f"unbalanced delimiter {tokens[i].text!r} at {file_rel}:{tokens[i].line}")

        prefix: list[Token] = []
        while i < end:
            if tokens[i].kind == "doc":
                prefix.append(tokens[i])
                i += 1
                continue
            if tokens[i].text == "#" and i + 1 < end and tokens[i + 1].text == "[":
                close = match_delim(tokens, i + 1)
                prefix.extend(tokens[i:close])
                i = close
                continue
            break
        if i >= end:
            break
        if tokens[i].kind == "doc_inner" or (
            tokens[i].text == "#"
            and i + 2 < end
            and tokens[i + 1].text == "!"
            and tokens[i + 2].text == "["
        ):
            continue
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
        if kw == "{":
            if not any(tok.text == "extern" for tok in head):
                raise VerifierError(
                    f"unsupported top-level item '{kw}' at {file_rel}:{tokens[i].line}"
                )
            extern_count += 1
            close = match_delim(tokens, i)
            item_tokens = list(prefix) + list(head)
            _append_tokens(item_tokens, tokens, i, close)
            record(
                "extern",
                f"foreign#{extern_count}",
                item_tokens,
                macro_boundary=_leading_inner_attrs_have_macro_boundary(
                    tokens, i + 1, close - 1
                ),
            )
            i = close
            continue

        if kw == "use":
            start_i = i
            end_i = None
            j = i
            while j < end:
                text = tokens[j].text
                if text in ("(", "[", "{"):
                    j = match_delim(tokens, j)
                elif text in (")", "]", "}"):
                    raise VerifierError(
                        f"unbalanced delimiter {text!r} at {file_rel}:{tokens[j].line}"
                    )
                elif text == ";":
                    end_i = j + 1
                    break
                else:
                    j += 1
            if end_i is None:
                raise VerifierError(
                    f"malformed use declaration at {file_rel}:{tokens[start_i].line}"
                )
            use_count += 1
            item_tokens = list(prefix) + list(head)
            _append_tokens(item_tokens, tokens, start_i, end_i)
            if not _parse_use_item_metadata(item_tokens)["valid"]:
                raise VerifierError(
                    f"malformed use declaration at {file_rel}:{tokens[start_i].line}"
                )
            record("use", f"import#{use_count}", item_tokens)
            i = end_i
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
            angle_depth = 0
            body_start: int | None = None
            body_close: int | None = None
            while i < end:
                text = tokens[i].text
                if text in ("(", "["):
                    close = match_delim(tokens, i)
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                elif text == "<":
                    angle_depth += 1
                    item_tokens.append(tokens[i])
                    i += 1
                elif text == ">" and angle_depth > 0:
                    angle_depth -= 1
                    item_tokens.append(tokens[i])
                    i += 1
                elif text == "{":
                    close = match_delim(tokens, i)
                    if angle_depth == 0:
                        body_start = i
                        body_close = close
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                    if angle_depth == 0:
                        break
                elif text == ";" and angle_depth == 0:
                    item_tokens.append(tokens[i])
                    i += 1
                    break
                else:
                    item_tokens.append(tokens[i])
                    i += 1
            record(
                "fn",
                name,
                item_tokens,
                name_idx,
                macro_boundary=(
                    body_start is not None
                    and body_close is not None
                    and _leading_inner_attrs_have_macro_boundary(
                        tokens, body_start + 1, body_close - 1
                    )
                ),
            )
            continue

        if kw in ("struct", "enum", "union", "trait"):
            item_tokens = list(prefix) + list(head)
            item_tokens.append(tokens[i])
            i += 1
            if i >= end or tokens[i].kind != "ident":
                raise VerifierError(f"malformed {kw} declaration at {file_rel}:{item_tokens[-1].line}")
            name_idx = len(item_tokens)
            name = tokens[i].text
            item_tokens.append(tokens[i])
            i += 1
            angle_depth = 0
            body_start = None
            body_close = None
            while i < end:
                text = tokens[i].text
                if text in ("(", "["):
                    close = match_delim(tokens, i)
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                elif text == "<":
                    angle_depth += 1
                    item_tokens.append(tokens[i])
                    i += 1
                elif text == ">" and angle_depth > 0:
                    angle_depth -= 1
                    item_tokens.append(tokens[i])
                    i += 1
                elif text == "{":
                    close = match_delim(tokens, i)
                    if kw == "trait" and angle_depth == 0:
                        body_start = i
                        body_close = close
                    _append_tokens(item_tokens, tokens, i, close)
                    i = close
                    if angle_depth == 0:
                        break
                elif text == ";" and angle_depth == 0:
                    item_tokens.append(tokens[i])
                    i += 1
                    break
                else:
                    item_tokens.append(tokens[i])
                    i += 1
            record(
                kw,
                name,
                item_tokens,
                name_idx,
                macro_boundary=(
                    kw == "trait"
                    and body_start is not None
                    and body_close is not None
                    and _leading_inner_attrs_have_macro_boundary(
                        tokens, body_start + 1, body_close - 1
                    )
                ),
            )
            continue

        if kw == "type":
            item_tokens = list(prefix) + list(head)
            item_tokens.append(tokens[i])
            i += 1
            if i >= end or tokens[i].kind != "ident":
                raise VerifierError(f"malformed type declaration at {file_rel}:{item_tokens[-1].line}")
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
            record("type", name, item_tokens, name_idx)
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
            mod_segment = _normalized_ident_text(name)
            item_tokens.append(tokens[i])
            i += 1
            if i < end and tokens[i].text == ";":
                if declared_contexts is not None:
                    declared_contexts[tuple(module + [mod_segment])] = (
                        module_context + tuple(prefix) + tuple(head)
                    )
                record("mod", mod_segment, item_tokens, name_idx)
                i += 1
                continue
            if i < end and tokens[i].text == "{":
                child_context = module_context + tuple(prefix) + tuple(head)
                if declared_contexts is not None:
                    declared_contexts[tuple(module + [mod_segment])] = child_context
                record("mod", mod_segment, item_tokens, name_idx)
                close = match_delim(tokens, i)
                _parse_items(
                    tokens,
                    i + 1,
                    close - 1,
                    module + [mod_segment],
                    file_rel,
                    items,
                    seen,
                    child_context,
                    declared_contexts,
                    item_tokens_by_id,
                )
                i = close
                continue
            raise VerifierError(f"malformed mod declaration at {file_rel}: {item_tokens[-1].line}")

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
            angle_depth = 0
            body_start = None
            body_close = None
            while i < end:
                text = tokens[i].text
                if text in ("(", "["):
                    close = match_delim(tokens, i)
                    header.extend(tokens[i:close])
                    i = close
                elif text == "<":
                    angle_depth += 1
                    header.append(tokens[i])
                    i += 1
                elif text == ">" and angle_depth > 0:
                    angle_depth -= 1
                    header.append(tokens[i])
                    i += 1
                elif text == "{":
                    if angle_depth > 0:
                        close = match_delim(tokens, i)
                        header.extend(tokens[i:close])
                        i = close
                    else:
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
                line = tokens[i - 1].line if i > 0 else tokens[0].line
                raise VerifierError(
                    f"malformed impl declaration at {file_rel}:{line} (missing body)"
                )
            header_text = " ".join(tok.text for tok in header).strip()
            head_text = " ".join(tok.text for tok in head).strip()
            method_entries = _extract_impl_methods(tokens, body_start + 1, body_close - 1)
            methods = [name for name, _ in method_entries]
            offset = len(item_tokens) + len(header)
            exclude = {offset + (idx - body_start) for _, idx in method_entries}
            item_tokens.extend(header)
            _append_tokens(item_tokens, tokens, body_start, body_close)
            tail_head = f"{head_text} {header_text}".strip() if head_text else header_text
            tail = f"{tail_head}::{','.join(methods)}"
            record(
                "impl",
                tail,
                item_tokens,
                None,
                exclude,
                macro_boundary=_leading_inner_attrs_have_macro_boundary(
                    tokens, body_start + 1, body_close - 1
                ),
            )
            continue

        macro = _try_macro_call(tokens, i, end)
        if macro is not None:
            start_idx, path_text, end_idx = macro
            item_tokens = list(prefix) + list(head)
            _append_tokens(item_tokens, tokens, start_idx, end_idx)
            record("macro_call", path_text + "!", item_tokens)
            i = end_idx
            continue

        raise VerifierError(
            f"unsupported top-level item {kw!r} at {file_rel}:{tokens[i].line}"
        )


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


def _finalize_macro_calls(items: list[dict], seen: dict[str, tuple[str, int]]) -> None:
    groups: dict[str, list[dict]] = {}
    for item in items:
        if item.get("kind") == "macro_call":
            groups.setdefault(item["_base_key"], []).append(item)
    for base_key, group in groups.items():
        disc_totals: dict[str, int] = {}
        for item in group:
            disc = item["_disc"]
            disc_totals[disc] = disc_totals.get(disc, 0) + 1
        disc_seen: dict[str, int] = {}
        for item in group:
            disc = item["_disc"]
            if disc_totals[disc] > 1:
                n = disc_seen.get(disc, 0) + 1
                disc_seen[disc] = n
                final_disc = f"{disc}#{n}"
            else:
                final_disc = disc
            final_key = base_key if len(group) == 1 else f"{base_key}::{final_disc}"
            if final_key in seen:
                prev_file, prev_line = seen[final_key]
                raise VerifierError(
                    f"duplicate item key: {final_key} (first at {prev_file}:{prev_line}, again at {item['file']}:{item['line']})"
                )
            seen[final_key] = (item["file"], item["line"])
            item["key"] = final_key
    for item in items:
        if item.get("kind") == "macro_call":
            item.pop("_base_key", None)
            item.pop("_disc", None)


def _lstat_no_symlinks(root: Path, rel: str) -> os.stat_result | None:
    cur = root
    parts = rel.split("/")
    for idx, part in enumerate(parts):
        cur = cur / part
        rel_so_far = "/".join(parts[: idx + 1])
        try:
            st = os.lstat(cur)
        except (FileNotFoundError, NotADirectoryError):
            return None
        except OSError as exc:
            raise VerifierError(f"cannot inspect {cur}: {exc}") from exc
        if stat.S_ISLNK(st.st_mode):
            raise VerifierError(f"symlink is not followed: {rel_so_far}")
        if idx < len(parts) - 1 and not stat.S_ISDIR(st.st_mode):
            return None
    return st


def _collect_child_rs_files(root: Path, child_dir: Path) -> list[Path]:
    found: list[Path] = []

    def visit(dir_path: Path) -> None:
        try:
            with os.scandir(dir_path) as entries:
                ordered = sorted(entries, key=lambda entry: entry.name)
        except OSError as exc:
            raise VerifierError(f"cannot scan {dir_path}: {exc}") from exc
        for entry in ordered:
            path = Path(entry.path)
            rel = path.relative_to(root).as_posix()
            try:
                st = os.lstat(path)
            except OSError as exc:
                raise VerifierError(f"cannot inspect {path}: {exc}") from exc
            if stat.S_ISLNK(st.st_mode):
                raise VerifierError(f"symlink is not followed: {rel}")
            if stat.S_ISDIR(st.st_mode):
                visit(path)
            elif stat.S_ISREG(st.st_mode) and entry.name.endswith(".rs"):
                found.append(path)

    visit(child_dir)
    return found


def _scan_root_with_tokens(
    root_arg: str,
) -> tuple[list[dict], dict[str, list[Token]]]:
    root = Path(root_arg)
    if not root.exists():
        raise VerifierError(f"missing root directory: {root}")
    if root.is_symlink():
        raise VerifierError(f"symlink is not followed: {root}")
    if not root.is_dir():
        raise VerifierError(f"root is not a directory: {root}")
    main_file = root / "src" / "store" / "ladybug.rs"
    main_stat = _lstat_no_symlinks(root, LAYOUT_ROOT_REL)
    if main_stat is None or not stat.S_ISREG(main_stat.st_mode):
        raise VerifierError(f"missing target file: {main_file}")
    files: list[Path] = [main_file]
    child_dir = root / LAYOUT_CHILD_DIR_REL
    child_stat = _lstat_no_symlinks(root, LAYOUT_CHILD_DIR_REL)
    if child_stat is not None:
        if not stat.S_ISDIR(child_stat.st_mode):
            raise VerifierError(f"module child path is not a directory: {child_dir}")
        files.extend(_collect_child_rs_files(root, child_dir))
    files = sorted(set(files))
    items: list[dict] = []
    tokens_by_id: dict[int, list[Token]] = {}
    seen: dict[str, tuple[str, int]] = {}
    declared_contexts: dict[tuple[str, ...], tuple[Token, ...]] = {}
    file_entries: list[tuple[int, str, list[Token], list[str]]] = []
    for path in files:
        try:
            text = path.read_bytes().decode("utf-8")
        except UnicodeDecodeError as exc:
            raise VerifierError(f"cannot decode {path} as UTF-8: {exc}") from exc
        except OSError as exc:
            raise VerifierError(f"cannot read {path}: {exc}") from exc
        tokens = tokenize(text)
        rel = path.relative_to(root).as_posix()
        path_attr_lines = _find_path_attributes(tokens)
        if path_attr_lines:
            raise VerifierError(
                f"unsupported #[path] attribute at {rel}:{path_attr_lines[0]}"
            )
        module = module_path_for_file(root, path)
        file_entries.append((len(module), rel, tokens, module))
    file_entries.sort(key=lambda entry: (entry[0], entry[1]))
    for _, rel, tokens, module in file_entries:
        context = declared_contexts.get(tuple(module), ())
        _parse_items(
            tokens,
            0,
            len(tokens),
            module,
            rel,
            items,
            seen,
            context,
            declared_contexts,
            tokens_by_id,
        )
    _finalize_macro_calls(items, seen)
    if not items:
        raise VerifierError(f"empty inventory: no items found in {main_file}")
    items.sort(key=lambda item: (item["file"], item["line"]))
    tokens_by_key: dict[str, list[Token]] = {}
    for item in items:
        item_id = id(item)
        if item_id not in tokens_by_id:
            raise VerifierError(
                f"internal error: missing tokens for item {item['key']}"
            )
        tokens_by_key[item["key"]] = tokens_by_id[item_id]
    return items, tokens_by_key


def scan_root(root_arg: str) -> list[dict]:
    items, _ = _scan_root_with_tokens(root_arg)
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
    except UnicodeDecodeError as exc:
        raise VerifierError(
            f"malformed manifest JSON in {path}: invalid UTF-8: {exc}"
        ) from exc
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
        if "module" in item and not isinstance(item["module"], str):
            raise VerifierError(f"malformed manifest item {idx}: invalid module")
        if "macro_boundary" in item and not isinstance(item["macro_boundary"], bool):
            raise VerifierError(
                f"malformed manifest item {idx}: invalid macro_boundary"
            )
        if "module" not in item and item["kind"] in ("impl", "macro_call"):
            raise VerifierError(
                f"malformed manifest item {idx}: legacy {item['kind']} item {item['key']} requires explicit module"
            )
        if item["key"] in seen:
            raise VerifierError(f"duplicate key in base manifest: {item['key']}")
        seen.add(item["key"])
        items.append(item)
    if not items:
        raise VerifierError("empty base manifest: items must not be empty")
    return items


def load_move_map(path_arg: str | None) -> dict[str, str]:
    if path_arg is None:
        return {}
    path = Path(path_arg)
    if not path.is_file():
        raise VerifierError(f"missing move-map: {path}")
    try:
        doc = json.loads(
            path.read_text(encoding="utf-8"),
            object_pairs_hook=_strict_json_object,
            parse_constant=_reject_json_constant,
        )
    except VerifierError as exc:
        raise VerifierError(f"malformed move-map JSON in {path}: {exc}") from exc
    except UnicodeDecodeError as exc:
        raise VerifierError(
            f"malformed move-map JSON in {path}: invalid UTF-8: {exc}"
        ) from exc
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


def _is_sha256_hex(value: object) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 64
        and all(ch in "0123456789abcdef" for ch in value)
    )


def _strict_json_object(pairs):
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise VerifierError(f"duplicate JSON key: {key}")
        obj[key] = value
    return obj


def _reject_json_constant(value):
    raise VerifierError(f"non-JSON constant: {value}")


def load_approved_delta(path_arg: str) -> dict:
    path = Path(path_arg)
    if not path.is_file():
        raise VerifierError(f"missing approved-delta: {path}")
    try:
        doc = json.loads(
            path.read_text(encoding="utf-8"),
            object_pairs_hook=_strict_json_object,
            parse_constant=_reject_json_constant,
        )
    except VerifierError as exc:
        raise VerifierError(f"malformed approved-delta JSON in {path}: {exc}") from exc
    except UnicodeDecodeError as exc:
        raise VerifierError(
            f"malformed approved-delta JSON in {path}: invalid UTF-8: {exc}"
        ) from exc
    except json.JSONDecodeError as exc:
        raise VerifierError(f"malformed approved-delta JSON in {path}: {exc}") from exc
    except OSError as exc:
        raise VerifierError(f"cannot read approved-delta {path}: {exc}") from exc
    if not isinstance(doc, dict):
        raise VerifierError("malformed approved-delta: top level must be a JSON object")
    allowed = {
        "schema_version",
        "issue",
        "milestone",
        "base_commit",
        "description",
        "additions",
        "changes",
        "upstream",
        "moved_changes",
        "glob_additions",
    }
    unknown = sorted(set(doc) - allowed)
    if unknown:
        raise VerifierError(f"malformed approved-delta: unknown fields {unknown}")
    missing = {"schema_version", "additions", "changes"} - set(doc)
    if missing:
        raise VerifierError(
            f"malformed approved-delta: missing fields {sorted(missing)}"
        )
    if type(doc["schema_version"]) is not int or doc["schema_version"] != 1:
        raise VerifierError(
            "malformed approved-delta: schema_version must be exactly integer 1"
        )
    if "issue" in doc and (
        isinstance(doc["issue"], bool)
        or not isinstance(doc["issue"], int)
        or doc["issue"] <= 0
    ):
        raise VerifierError("malformed approved-delta: issue must be a positive integer")
    for key in ("milestone", "base_commit", "description"):
        if key in doc and (not isinstance(doc[key], str) or not doc[key]):
            raise VerifierError(
                f"malformed approved-delta: {key} must be a non-empty string"
            )
    additions_raw = doc["additions"]
    changes_raw = doc["changes"]
    if not isinstance(additions_raw, list):
        raise VerifierError("malformed approved-delta: additions must be a list")
    if not isinstance(changes_raw, list):
        raise VerifierError("malformed approved-delta: changes must be a list")
    additions: dict[str, str] = {}
    changes: dict[str, tuple[str, str]] = {}
    seen: set[str] = set()
    for idx, entry in enumerate(additions_raw):
        if not isinstance(entry, dict) or set(entry) != {"key", "hash"}:
            raise VerifierError(
                f"malformed approved-delta addition {idx}: expected key and hash"
            )
        key = entry["key"]
        digest = entry["hash"]
        if not isinstance(key, str) or not key:
            raise VerifierError(
                f"malformed approved-delta addition {idx}: invalid key"
            )
        if not _is_sha256_hex(digest):
            raise VerifierError(
                f"malformed approved-delta addition {idx}: invalid hash for {key}"
            )
        if key in seen:
            raise VerifierError(f"duplicate approved-delta key: {key}")
        seen.add(key)
        additions[key] = digest
    for idx, entry in enumerate(changes_raw):
        if not isinstance(entry, dict) or set(entry) != {
            "key",
            "base_hash",
            "head_hash",
        }:
            raise VerifierError(
                f"malformed approved-delta change {idx}: expected key, base_hash, head_hash"
            )
        key = entry["key"]
        base_hash = entry["base_hash"]
        head_hash = entry["head_hash"]
        if not isinstance(key, str) or not key:
            raise VerifierError(
                f"malformed approved-delta change {idx}: invalid key"
            )
        if not _is_sha256_hex(base_hash) or not _is_sha256_hex(head_hash):
            raise VerifierError(
                f"malformed approved-delta change {idx}: invalid hash for {key}"
            )
        if key in seen:
            raise VerifierError(f"duplicate approved-delta key: {key}")
        seen.add(key)
        changes[key] = (base_hash, head_hash)
    upstream = _parse_upstream_section(doc.get("upstream"))
    for section, parsed in (("additions", additions), ("changes", changes)):
        overlaps = sorted(set(upstream[section]) & set(parsed))
        if overlaps:
            raise VerifierError(
                "malformed approved-delta: upstream "
                f"{section} overlaps top-level {section}: {overlaps}"
            )
    rename_keys = set(upstream["renames"]) | {
        rename[0] for rename in upstream["renames"].values()
    }
    clash = sorted(rename_keys & (set(additions) | set(changes)))
    if clash:
        raise VerifierError(
            "malformed approved-delta: upstream renames overlap other sections: "
            f"{clash}"
        )
    moved_changes = _parse_moved_changes(doc.get("moved_changes"))
    reserved = rename_keys | set(additions) | set(changes)
    clash = sorted(
        (set(moved_changes) | {moved[0] for moved in moved_changes.values()})
        & reserved
    )
    if clash:
        raise VerifierError(
            "malformed approved-delta: moved_changes overlap other sections: "
            f"{clash}"
        )
    return {
        "additions": additions,
        "changes": changes,
        "upstream": upstream,
        "moved_changes": moved_changes,
        "glob_additions": _parse_glob_additions(
            doc.get("glob_additions"), additions
        ),
    }


def _parse_glob_additions(
    raw: object, additions: dict[str, str]
) -> frozenset[str]:
    """Parse the optional `glob_additions` allowance list.

    A glob import binds names this verifier cannot enumerate, so an added glob
    fails closed unless the delta names it here. Each allowed key must also be a
    declared addition, so its exact text stays hash-pinned.
    """
    if raw is None:
        return frozenset()
    if not isinstance(raw, list):
        raise VerifierError(
            "malformed approved-delta: glob_additions must be a list"
        )
    allowed: set[str] = set()
    for idx, key in enumerate(raw):
        if not isinstance(key, str) or not key:
            raise VerifierError(
                f"malformed approved-delta glob_additions {idx}: invalid key"
            )
        if key in allowed:
            raise VerifierError(
                f"duplicate approved-delta glob addition key: {key}"
            )
        if key not in additions:
            raise VerifierError(
                f"malformed approved-delta glob addition: {key} is not an "
                "approved addition"
            )
        allowed.add(key)
    return frozenset(allowed)


_MOVED_CHANGE_FIELDS = {"from", "to", "from_hash", "to_hash"}


def _parse_moved_changes(raw: object) -> dict[str, tuple[str, str, str]]:
    """Parse the optional top-level `moved_changes` section.

    A moved-and-edited item needs both a rename and an approved hash change.
    Before this section existed that pair required an `upstream` commit pin,
    which a slice that only reflows its own move cannot point at. The section
    carries the same exact-hash authority without an upstream commit, and still
    needs the explicit `macro_boundary` flag a legacy base manifest lacks.
    """
    if raw is None:
        return {}
    if not isinstance(raw, list):
        raise VerifierError(
            "malformed approved-delta: moved_changes must be a list"
        )
    moved: dict[str, tuple[str, str, str]] = {}
    targets: set[str] = set()
    for idx, entry in enumerate(raw):
        if not isinstance(entry, dict) or set(entry) != _MOVED_CHANGE_FIELDS:
            raise VerifierError(
                f"malformed approved-delta moved change {idx}: "
                "expected from, to, from_hash, to_hash"
            )
        source = entry["from"]
        target = entry["to"]
        from_hash = entry["from_hash"]
        to_hash = entry["to_hash"]
        if not isinstance(source, str) or not source:
            raise VerifierError(
                f"malformed approved-delta moved change {idx}: invalid from key"
            )
        if not isinstance(target, str) or not target:
            raise VerifierError(
                f"malformed approved-delta moved change {idx}: invalid to key"
            )
        if source == target:
            raise VerifierError(
                f"malformed approved-delta moved change {idx}: "
                f"from and to are identical for {source}"
            )
        if not _is_sha256_hex(from_hash) or not _is_sha256_hex(to_hash):
            raise VerifierError(
                "malformed approved-delta moved change "
                f"{idx}: invalid hash for {source}"
            )
        if source in moved:
            raise VerifierError(
                f"duplicate approved-delta moved change key: {source}"
            )
        if target in targets:
            raise VerifierError(
                f"duplicate approved-delta moved change target: {target}"
            )
        targets.add(target)
        moved[source] = (target, from_hash, to_hash)
    return moved


_UPSTREAM_FIELDS = {"commit", "additions", "changes", "renames", "drops"}


def _parse_upstream_section(raw: object) -> dict:
    empty = {"commit": None, "additions": {}, "changes": {}, "renames": {}, "drops": {}}
    if raw is None:
        return empty
    if not isinstance(raw, dict):
        raise VerifierError("malformed approved-delta: upstream must be an object")
    unknown = sorted(set(raw) - _UPSTREAM_FIELDS)
    if unknown:
        raise VerifierError(
            f"malformed approved-delta: unknown upstream fields {unknown}"
        )
    commit = raw.get("commit")
    if not isinstance(commit, str) or not commit:
        raise VerifierError(
            "malformed approved-delta: upstream requires a non-empty commit"
        )
    if len(commit) != 40 or any(ch not in "0123456789abcdef" for ch in commit):
        raise VerifierError(
            "malformed approved-delta: upstream commit must be a lowercase 40-hex sha"
        )
    for section in ("additions", "changes", "renames", "drops"):
        if section in raw and not isinstance(raw[section], list):
            raise VerifierError(
                f"malformed approved-delta: upstream {section} must be a list"
            )
    additions: dict[str, str] = {}
    changes: dict[str, tuple[str, str]] = {}
    renames: dict[str, tuple[str, str, str]] = {}
    drops: dict[str, str] = {}
    seen: set[str] = set()
    rename_targets: set[str] = set()
    for idx, entry in enumerate(raw.get("additions", [])):
        if not isinstance(entry, dict) or set(entry) != {"key", "hash"}:
            raise VerifierError(
                f"malformed approved-delta upstream addition {idx}: "
                "expected key and hash"
            )
        key = entry["key"]
        digest = entry["hash"]
        if not isinstance(key, str) or not key:
            raise VerifierError(
                f"malformed approved-delta upstream addition {idx}: invalid key"
            )
        if not _is_sha256_hex(digest):
            raise VerifierError(
                f"malformed approved-delta upstream addition {idx}: invalid hash for {key}"
            )
        if key in seen:
            raise VerifierError(f"duplicate approved-delta upstream key: {key}")
        seen.add(key)
        additions[key] = digest
    for idx, entry in enumerate(raw.get("changes", [])):
        if not isinstance(entry, dict) or set(entry) != {
            "key",
            "base_hash",
            "head_hash",
        }:
            raise VerifierError(
                f"malformed approved-delta upstream change {idx}: "
                "expected key, base_hash, head_hash"
            )
        key = entry["key"]
        base_hash = entry["base_hash"]
        head_hash = entry["head_hash"]
        if not isinstance(key, str) or not key:
            raise VerifierError(
                f"malformed approved-delta upstream change {idx}: invalid key"
            )
        if not _is_sha256_hex(base_hash) or not _is_sha256_hex(head_hash):
            raise VerifierError(
                f"malformed approved-delta upstream change {idx}: invalid hash for {key}"
            )
        if key in seen:
            raise VerifierError(f"duplicate approved-delta upstream key: {key}")
        seen.add(key)
        changes[key] = (base_hash, head_hash)
    for idx, entry in enumerate(raw.get("renames", [])):
        if not isinstance(entry, dict) or set(entry) != {
            "from",
            "to",
            "from_hash",
            "to_hash",
        }:
            raise VerifierError(
                f"malformed approved-delta upstream rename {idx}: "
                "expected from, to, from_hash, to_hash"
            )
        source = entry["from"]
        target = entry["to"]
        from_hash = entry["from_hash"]
        to_hash = entry["to_hash"]
        if not isinstance(source, str) or not source:
            raise VerifierError(
                f"malformed approved-delta upstream rename {idx}: invalid from key"
            )
        if not isinstance(target, str) or not target:
            raise VerifierError(
                f"malformed approved-delta upstream rename {idx}: invalid to key"
            )
        if source == target:
            raise VerifierError(
                f"malformed approved-delta upstream rename {idx}: "
                f"from and to are identical for {source}"
            )
        if not _is_sha256_hex(from_hash) or not _is_sha256_hex(to_hash):
            raise VerifierError(
                "malformed approved-delta upstream rename "
                f"{idx}: invalid hash for {source}"
            )
        if source in seen:
            raise VerifierError(
                f"duplicate approved-delta upstream key: {source}"
            )
        if target in rename_targets:
            raise VerifierError(
                f"duplicate approved-delta upstream rename target: {target}"
            )
        if target in seen:
            raise VerifierError(
                f"duplicate approved-delta upstream key: {target}"
            )
        seen.add(source)
        rename_targets.add(target)
        renames[source] = (target, from_hash, to_hash)
    for idx, entry in enumerate(raw.get("drops", [])):
        if not isinstance(entry, dict) or set(entry) != {"key", "hash"}:
            raise VerifierError(
                f"malformed approved-delta upstream drop {idx}: expected key and hash"
            )
        key = entry["key"]
        digest = entry["hash"]
        if not isinstance(key, str) or not key:
            raise VerifierError(
                f"malformed approved-delta upstream drop {idx}: invalid key"
            )
        if not _is_sha256_hex(digest):
            raise VerifierError(
                f"malformed approved-delta upstream drop {idx}: invalid hash for {key}"
            )
        if key in seen:
            raise VerifierError(f"duplicate approved-delta upstream key: {key}")
        seen.add(key)
        drops[key] = digest
    return {
        "commit": commit,
        "additions": additions,
        "changes": changes,
        "renames": renames,
        "drops": drops,
    }


def _leaf_name(key: str) -> str:
    return key.rsplit("::", 1)[-1]


def _item_module(key: str) -> str:
    after_kind = key.split(":", 1)[1] if ":" in key else key
    if "::" in after_kind:
        return after_kind.rsplit("::", 1)[0]
    return ""


def _item_enclosing_module(item: dict) -> str:
    if "module" in item:
        return item["module"]
    if item.get("kind") in ("impl", "macro_call"):
        raise VerifierError(
            f"malformed manifest item: legacy {item['kind']} item {item['key']} requires explicit module"
        )
    return _item_module(item["key"])


_MACRO_BEARING_KINDS_BASE = frozenset({"macro_call", "macro_rules", "mod"})
_DATA_TYPE_KINDS = frozenset({"struct", "enum", "union"})
_BENIGN_ITEM_ATTRS = frozenset({"derive", "cfg", "cfg_attr", "doc"})


def _leading_attributes_are_benign(item_tokens: list[Token]) -> bool:
    """True when every leading attribute on an item is derive/cfg/cfg_attr/doc.

    A derive generates impls without introducing a lexical name, and cfg,
    cfg_attr and doc do not expand to sibling items, so an item carrying only
    those is not a macro boundary in a moved scope. Any other attribute may emit
    items for later siblings, and an unreadable or unparsable token stream, both
    fail closed.
    """
    if not item_tokens:
        return False
    k = 0
    n = len(item_tokens)
    while k < n:
        if item_tokens[k].kind == "doc":
            k += 1
            continue
        if (
            item_tokens[k].text == "#"
            and k + 1 < n
            and item_tokens[k + 1].text == "["
        ):
            try:
                close = match_delim(item_tokens, k + 1)
            except VerifierError:
                return False
            if not _attr_is_benign(item_tokens[k + 2 : close - 1]):
                return False
            k = close
            continue
        break
    return True


def _attr_is_benign(meta: list[Token]) -> bool:
    parsed = _parse_attr_path(meta)
    if parsed is None:
        return False
    leading_colons, segments, _ = parsed
    if leading_colons or len(segments) != 1:
        return False
    name = segments[0]
    if name not in _BENIGN_ITEM_ATTRS:
        return False
    if name == "cfg_attr":
        return _cfg_attr_payload_is_benign(meta)
    return True


def _cfg_attr_payload_is_benign(meta: list[Token]) -> bool:
    """A cfg_attr payload carries the same expansion risk as a plain attribute."""
    parsed = _parse_attr_path(meta)
    if parsed is None:
        return False
    _, segments, rest_idx = parsed
    rest = meta[rest_idx:]
    if segments != ["cfg_attr"] or not rest or rest[0].text != "(":
        return False
    try:
        if match_delim(rest, 0) != len(rest):
            return False
    except VerifierError:
        return False
    split = _split_meta_commas(rest[1:-1])
    if split is None:
        return False
    parts, _ = split
    if len(parts) < 2:
        return False
    for part in parts[1:]:
        if not part or not _attr_is_benign(part):
            return False
    return True


def _mod_module_path(item: dict) -> str:
    leaf = _leaf_name(item["key"])
    parent = _item_enclosing_module(item)
    return f"{parent}::{leaf}" if parent else leaf


def _inner_macro_boundary_modules(items: list[dict]) -> set[str]:
    """Modules whose own inner attribute is a macro boundary.

    A child file that opens with `#![macro_use]` puts its macros into the
    parent's scope at the `mod` declaration, so the declaration counts as a
    boundary. Containing `macro_rules!` or a macro call does not: those stay
    inside the child.
    """
    modules: set[str] = set()
    for item in items:
        if item["kind"] == "inner_attr" and item.get("macro_boundary", False):
            modules.add(_item_enclosing_module(item))
    return modules


def _scope_ignorable_current(item: dict, inner_boundaries: set[str]) -> bool:
    """True when an approved item cannot change textual macro scope.

    A module is neutral unless its own attributes make it a boundary, so
    `#[macro_use]`, its raw-identifier spelling, any other attribute macro, and
    a `#![macro_use]` inner attribute inside the child file all keep it out of
    the ignore set. A plain `mod child;` stays ignorable even when the child
    holds macro producers: textual scope never descends into a child module.
    The same rule covers an inner attribute and an `extern` block, whose own
    macro-boundary inner attributes reach their siblings.
    """
    kind = item["kind"]
    if kind in ("macro_call", "macro_rules"):
        return False
    if kind == "mod":
        if item.get("macro_boundary", False):
            return False
        return _mod_module_path(item) not in inner_boundaries
    if kind in ("inner_attr", "extern"):
        return not item.get("macro_boundary", False)
    return True


def _ordered_tokens(items: list[dict]) -> list[dict]:
    return [item for item in items if item["kind"] in ("use", "extern")]

def _ordered_key_ordinal(item: dict) -> int:
    leaf = _leaf_name(item["key"])
    _, sep, tail = leaf.rpartition("#")
    return int(tail) if sep and tail.isdigit() else 0


def _verify_ordered_items(
    base_items: list[dict],
    current_items: list[dict],
    current_by_key: dict[str, dict],
    renames: dict[str, str],
    valid_additions: dict[str, str],
    valid_changes: dict[str, tuple[str, str]],
    used_renames: set[str],
    used_additions: set[str],
    used_changes: set[str],
    failures: list[str],
    matched_pairs: list[tuple[dict, dict]] | None = None,
) -> None:
    effective_base: list[dict] = []
    for item in base_items:
        key = item["key"]
        if key in valid_changes:
            current_item = current_by_key[key]
            effective_base.append({**item, "hash": current_item["hash"]})
            used_changes.add(key)
        else:
            effective_base.append(item)
    effective_current: list[dict] = []
    for item in current_items:
        key = item["key"]
        if key in valid_additions:
            used_additions.add(key)
        else:
            effective_current.append(item)

    ordered_sort_key = lambda entry: (
        entry["file"],
        entry["line"],
        _ordered_key_ordinal(entry),
        entry["key"],
    )
    effective_base.sort(key=ordered_sort_key)
    effective_current.sort(key=ordered_sort_key)

    current_left = list(effective_current)
    base_module_hashes = Counter(
        (_item_enclosing_module(item), item["hash"]) for item in effective_base
    )
    unmatched_base: list[dict] = []
    # Pass 1: declared move-map renames.
    for base_item in effective_base:
        base_key = base_item["key"]
        if base_key not in renames:
            continue
        used_renames.add(base_key)
        target = renames[base_key]
        target_idx = next(
            (
                idx
                for idx, current_item in enumerate(current_left)
                if current_item["key"] == target
            ),
            None,
        )
        if target_idx is None:
            failures.append(
                f"missing: {base_key} (move-map target {target} not found)"
            )
            continue
        current_item = current_left.pop(target_idx)
        if current_item["hash"] != base_item["hash"]:
            failures.append(f"changed: {base_key} (moved to {target})")
        elif matched_pairs is not None:
            matched_pairs.append((base_item, current_item))

    # Pass 2: approved-delta hash changes match by key before hash fallback.
    for base_item in effective_base:
        base_key = base_item["key"]
        if base_key in renames or base_key not in valid_changes:
            continue
        match_idx = next(
            (
                idx
                for idx, current_item in enumerate(current_left)
                if current_item["key"] == base_key
            ),
            None,
        )
        if match_idx is None:
            unmatched_base.append(base_item)
        else:
            current_item = current_left.pop(match_idx)
            if matched_pairs is not None:
                matched_pairs.append((base_item, current_item))

    # Pass 3: remaining items match by kind, hash, and enclosing module.
    for base_item in effective_base:
        base_key = base_item["key"]
        if base_key in renames or base_key in valid_changes:
            continue
        module = _item_enclosing_module(base_item)
        match_idx = next(
            (
                idx
                for idx, current_item in enumerate(current_left)
                if current_item["kind"] == base_item["kind"]
                and current_item["hash"] == base_item["hash"]
                and _item_enclosing_module(current_item) == module
            ),
            None,
        )
        if match_idx is None:
            unmatched_base.append(base_item)
        else:
            current_item = current_left.pop(match_idx)
            if matched_pairs is not None:
                matched_pairs.append((base_item, current_item))

    for base_item in unmatched_base:
        key = base_item["key"]
        same_key_idx = next(
            (
                idx
                for idx, current_item in enumerate(current_left)
                if current_item["key"] == key
            ),
            None,
        )
        if same_key_idx is not None:
            current_item = current_left.pop(same_key_idx)
            failures.append(
                f"changed: {key} ({base_item['file']}:{base_item['line']} -> "
                f"{current_item['file']}:{current_item['line']})"
            )
        else:
            failures.append(
                f"missing: {key} ({base_item['file']}:{base_item['line']})"
            )
    for current_item in current_left:
        module = _item_enclosing_module(current_item)
        label = (
            "duplicate"
            if base_module_hashes[(module, current_item["hash"])] > 0
            else "unexpected"
        )
        failures.append(
            f"{label}: {current_item['key']} "
            f"({current_item['file']}:{current_item['line']})"
        )
    if unmatched_base or current_left:
        return

    def groups(items: list[dict]) -> dict[tuple[str, str], list[str]]:
        grouped: dict[tuple[str, str], list[dict]] = {}
        for item in sorted(items, key=ordered_sort_key):
            grouped.setdefault((item["kind"], _item_enclosing_module(item)), []).append(
                item
            )
        return {
            group_key: [entry["hash"] for entry in entries]
            for group_key, entries in grouped.items()
        }

    base_groups = groups(effective_base)
    current_groups = groups(effective_current)
    for group_key in sorted(set(base_groups) | set(current_groups)):
        base_seq = base_groups.get(group_key, [])
        current_seq = current_groups.get(group_key, [])
        common = Counter(base_seq) & Counter(current_seq)

        def common_sequence(seq: list[str]) -> list[str]:
            remaining = Counter(common)
            filtered: list[str] = []
            for digest in seq:
                if remaining[digest] > 0:
                    filtered.append(digest)
                    remaining[digest] -= 1
            return filtered

        if common_sequence(base_seq) != common_sequence(current_seq):
            kind, module = group_key
            failures.append(
                f"changed: {kind} order in {module} (items were reordered)"
            )


def _verify_macro_sensitive_order(
    base_items: list[dict],
    current_items: list[dict],
    renames: dict[str, str],
    valid_additions: dict[str, str],
    valid_changes: dict[str, tuple[str, str]],
    failures: list[str],
) -> None:
    macro_sensitive_kinds = {"mod", "macro_rules", "macro_call"}
    base_by_module: dict[str, list[dict]] = {}
    for item in base_items:
        base_by_module.setdefault(_item_enclosing_module(item), []).append(item)
    current_by_module: dict[str, list[dict]] = {}
    for item in current_items:
        current_by_module.setdefault(_item_enclosing_module(item), []).append(item)
    current_by_key = {item["key"]: item for item in current_items}
    legacy_base_macro_keys = {
        item["key"]
        for item in base_items
        if "macro_boundary" not in item
        and _is_macro_producer(
            current_by_key.get(renames.get(item["key"], item["key"]), {"kind": ""})
        )
    }
    base_controlled = _macro_controlled_modules(base_items, legacy_base_macro_keys)
    current_controlled = _macro_controlled_modules(current_items)
    module_pairs: set[tuple[str, str]] = {
        (m, m) for m in set(base_by_module) & set(current_by_module)
    }
    for base_item in base_items:
        if base_item["key"] not in renames:
            continue
        target_item = current_by_key.get(renames[base_item["key"]])
        if target_item is None:
            continue
        bm = _item_enclosing_module(base_item)
        cm = _item_enclosing_module(target_item)
        if bm != cm and bm in base_by_module and cm in current_by_module:
            module_pairs.add((bm, cm))
    for base_module, current_module in sorted(module_pairs):
        same_module = base_module == current_module
        base_group = sorted(
            base_by_module[base_module], key=lambda item: (item["file"], item["line"])
        )
        current_group = sorted(
            current_by_module[current_module],
            key=lambda item: (item["file"], item["line"]),
        )
        current_pos = {item["key"]: idx for idx, item in enumerate(current_group)}
        base_keys = {item["key"] for item in base_group}
        incoming_rename_targets = {
            target for src, target in renames.items() if src not in base_keys
        }
        ordered_claimed: dict[str, set[int]] = {}
        ordered_targets: dict[str, dict[int, int]] = {}
        for ordered_kind in ("use", "extern"):
            claimed_idxs = {
                idx
                for idx, item in enumerate(current_group)
                if item["kind"] == ordered_kind
                and (
                    item["key"] in valid_additions
                    or item["key"] in incoming_rename_targets
                )
            }
            targets: dict[int, int] = {}
            for idx, item in enumerate(base_group):
                if item["kind"] != ordered_kind:
                    continue
                key = item["key"]
                if key in renames:
                    target_idx = current_pos.get(renames[key])
                    if (
                        target_idx is not None
                        and current_group[target_idx]["kind"] == ordered_kind
                        and target_idx not in claimed_idxs
                    ):
                        targets[idx] = target_idx
                        claimed_idxs.add(target_idx)
                elif same_module and key in valid_changes:
                    target_idx = current_pos.get(key)
                    if (
                        target_idx is not None
                        and current_group[target_idx]["kind"] == ordered_kind
                        and target_idx not in claimed_idxs
                    ):
                        targets[idx] = target_idx
                        claimed_idxs.add(target_idx)
            ordered_claimed[ordered_kind] = claimed_idxs
            ordered_targets[ordered_kind] = targets
        claimed_macro_call_idxs = {
            idx
            for idx, item in enumerate(current_group)
            if item["kind"] == "macro_call"
            and (
                item["key"] in valid_additions
                or item["key"] in incoming_rename_targets
            )
        }
        macro_call_targets: dict[int, int] = {}
        for idx, item in enumerate(base_group):
            if item["kind"] != "macro_call":
                continue
            key = item["key"]
            if key in renames:
                target_idx = current_pos.get(renames[key])
                if (
                    target_idx is not None
                    and current_group[target_idx]["kind"] == "macro_call"
                    and target_idx not in claimed_macro_call_idxs
                ):
                    macro_call_targets[idx] = target_idx
                    claimed_macro_call_idxs.add(target_idx)
            elif same_module and key in current_pos:
                target_idx = current_pos[key]
                if (
                    current_group[target_idx]["kind"] == "macro_call"
                    and target_idx not in claimed_macro_call_idxs
                ):
                    macro_call_targets[idx] = target_idx
                    claimed_macro_call_idxs.add(target_idx)
        common_base: list[tuple[int, dict, int]] = []
        for idx, item in enumerate(base_group):
            key = item["key"]
            if item["kind"] in ("use", "extern"):
                kind = item["kind"]
                targets = ordered_targets[kind]
                claimed_idxs = ordered_claimed[kind]
                if idx in targets:
                    common_base.append((idx, item, targets[idx]))
                elif same_module and key not in renames and key not in valid_changes:
                    match_idx = next(
                        (
                            c_idx
                            for c_idx, c_item in enumerate(current_group)
                            if c_item["kind"] == kind
                            and c_idx not in claimed_idxs
                            and c_item["hash"] == item["hash"]
                        ),
                        None,
                    )
                    if match_idx is not None:
                        claimed_idxs.add(match_idx)
                        common_base.append((idx, item, match_idx))
                continue
            if item["kind"] == "macro_call":
                if idx in macro_call_targets:
                    common_base.append((idx, item, macro_call_targets[idx]))
                elif same_module and key not in renames:
                    match_idx = next(
                        (
                            c_idx
                            for c_idx, c_item in enumerate(current_group)
                            if c_item["kind"] == "macro_call"
                            and c_idx not in claimed_macro_call_idxs
                            and c_item["hash"] == item["hash"]
                        ),
                        None,
                    )
                    if match_idx is not None:
                        claimed_macro_call_idxs.add(match_idx)
                        common_base.append((idx, item, match_idx))
                continue
            target_key = renames.get(key, key) if same_module else renames.get(key)
            if target_key is not None and target_key in current_pos:
                common_base.append((idx, item, current_pos[target_key]))
        if _is_in_controlled_module(
            base_module, base_controlled
        ) or _is_in_controlled_module(current_module, current_controlled):
            sensitive = list(common_base)
        else:
            sensitive = [
                (idx, item, current_idx)
                for idx, item, current_idx in common_base
                if item["kind"] in macro_sensitive_kinds
                or _is_macro_producer(item)
                or _is_macro_producer(current_group[current_idx])
            ]
        if not sensitive:
            continue
        module_label = (
            base_module if same_module else f"{base_module} -> {current_module}"
        )
        reported: set[tuple[str, str]] = set()
        for sensitive_idx, sensitive_item, sensitive_current_idx in sensitive:
            sensitive_key = sensitive_item["key"]
            for other_idx, other_item, other_current_idx in common_base:
                other_key = other_item["key"]
                if (
                    other_key == sensitive_key
                    or sensitive_current_idx == other_current_idx
                ):
                    continue
                if (sensitive_idx < other_idx) != (
                    sensitive_current_idx < other_current_idx
                ):
                    pair = (
                        (sensitive_key, other_key)
                        if sensitive_idx < other_idx
                        else (other_key, sensitive_key)
                    )
                    if pair in reported:
                        continue
                    reported.add(pair)
                    failures.append(
                        f"changed: macro-sensitive declaration order in {module_label} "
                        f"({pair[0]} and {pair[1]} were reordered)"
                    )


def _is_macro_producer(item: dict) -> bool:
    return item["kind"] in ("macro_rules", "macro_call") or bool(
        item.get("macro_boundary")
    )


def _macro_controlled_modules(
    items: list[dict],
    extra_macro_keys: set[str] | None = None,
) -> set[str]:
    extra = extra_macro_keys or set()
    controlled: set[str] = set()
    for item in items:
        if not (_is_macro_producer(item) or item["key"] in extra):
            continue
        parent = _item_enclosing_module(item)
        if item["kind"] == "mod":
            leaf = _leaf_name(item["key"])
            controlled.add(f"{parent}::{leaf}" if parent else leaf)
        elif item["kind"] == "inner_attr":
            controlled.add(parent)
    return controlled


def _is_in_controlled_module(module: str, controlled: set[str]) -> bool:
    for prefix in controlled:
        if not prefix or module == prefix or module.startswith(f"{prefix}::"):
            return True
    return False


def _macro_bearing_modules(
    items: list[dict],
    extra_macro_keys: set[str] | None = None,
) -> set[str]:
    extra = extra_macro_keys or set()
    bearing: set[str] = set()
    for item in items:
        if not (_is_macro_producer(item) or item["key"] in extra):
            continue
        module = _item_enclosing_module(item)
        if not module:
            bearing.add("")
            continue
        parts = module.split("::")
        for depth in range(1, len(parts) + 1):
            bearing.add("::".join(parts[:depth]))
    return bearing


def _inherited_macro_scope(
    item: dict,
    by_module: dict[str, list[dict]],
    inner_boundaries: set[str],
    extra_macro_keys: set[str] | None = None,
) -> list[str] | None:
    extra = extra_macro_keys or set()
    target_module = _item_enclosing_module(item)
    if target_module == "store::ladybug":
        cur_mod = "store::ladybug"
        rel_segments: list[str] = []
    elif target_module.startswith("store::ladybug::"):
        cur_mod = "store::ladybug"
        rel_segments = target_module[len("store::ladybug::") :].split("::")
    elif not target_module:
        cur_mod = ""
        rel_segments = []
    else:
        parts = target_module.split("::")
        cur_mod = parts[0]
        rel_segments = parts[1:]

    def is_macro_boundary(entry: dict, parent_mod: str) -> bool:
        if _is_macro_producer(entry) or entry["key"] in extra:
            return True
        if entry["kind"] == "mod":
            leaf = _leaf_name(entry["key"])
            child_mod = f"{parent_mod}::{leaf}" if parent_mod else leaf
            return child_mod in inner_boundaries
        return False

    scope: list[str] = []
    for seg in rel_segments:
        mod_key = f"mod:{cur_mod}::{seg}" if cur_mod else f"mod:{seg}"
        entries = by_module.get(cur_mod, [])
        mod_idx = next(
            (idx for idx, entry in enumerate(entries) if entry["key"] == mod_key),
            None,
        )
        if mod_idx is None:
            return None
        for entry in entries[:mod_idx]:
            if is_macro_boundary(entry, cur_mod):
                scope.append(entry["key"])
        if _is_macro_producer(entries[mod_idx]) or entries[mod_idx]["key"] in extra:
            scope.append(entries[mod_idx]["key"])
        cur_mod = f"{cur_mod}::{seg}" if cur_mod else seg

    entries = by_module.get(target_module, [])
    item_idx = next(
        (idx for idx, entry in enumerate(entries) if entry["key"] == item["key"]),
        None,
    )
    if item_idx is None:
        return None
    for entry in entries[:item_idx]:
        if is_macro_boundary(entry, target_module):
            scope.append(entry["key"])
    return scope


def _parent_module(module: str) -> str:
    if "::" not in module:
        return ""
    return module.rsplit("::", 1)[0]


def _module_ancestors(module: str) -> list[str]:
    if not module:
        return [""]
    stop = "store::ladybug" if (module == "store::ladybug" or module.startswith("store::ladybug::")) else ""
    ancestors: list[str] = []
    cur = module
    while True:
        ancestors.append(cur)
        if cur == stop or not cur:
            break
        cur = _parent_module(cur)
    return ancestors


def _is_same_or_descendant_module(candidate: str, ancestor: str) -> bool:
    if not ancestor:
        return True
    return candidate == ancestor or candidate.startswith(ancestor + "::")


_RUST_2021_STRICT_KEYWORDS = frozenset(
    {
        "as", "async", "await", "break", "const", "continue", "crate", "dyn",
        "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in",
        "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
        "Self", "self", "static", "struct", "super", "trait", "true", "type",
        "unsafe", "use", "where", "while",
    }
)
_RUST_2021_RESERVED_KEYWORDS = frozenset(
    {
        "abstract", "become", "box", "do", "final", "macro", "override",
        "priv", "try", "typeof", "unsized", "virtual", "yield",
    }
)
_RUST_2021_KEYWORDS = _RUST_2021_STRICT_KEYWORDS | _RUST_2021_RESERVED_KEYWORDS
_INVALID_RAW_IDENTS = frozenset({"r#_", "r#crate", "r#self", "r#super", "r#Self"})


def _validate_use_segment(
    seg: str, leading: bool, prior_segs: list[str], is_followed_by_colons: bool
) -> bool:
    if seg in _INVALID_RAW_IDENTS or seg == "_":
        return False
    if seg == "crate":
        return not leading and not prior_segs
    if seg == "super":
        if leading:
            return False
        if not prior_segs or all(s == "super" for s in prior_segs):
            return True
        return prior_segs[0] == "self" and all(s == "super" for s in prior_segs[1:])
    if seg == "self":
        if not prior_segs:
            return not leading
        return not is_followed_by_colons
    if seg in _RUST_2021_KEYWORDS:
        return False
    return True


def _parse_vis_path(
    vis_path: list[Token],
) -> tuple[bool, bool, tuple[str, tuple[str, ...]] | None] | None:
    if not vis_path:
        return None
    k = 0
    leading = False
    if vis_path[k].text == "::":
        leading = True
        k += 1
    if k >= len(vis_path):
        return None
    segs: list[str] = []
    while True:
        tok = vis_path[k]
        if tok.kind != "ident":
            return None
        seg = tok.text
        followed = k + 1 < len(vis_path)
        if followed and vis_path[k + 1].text != "::":
            return None
        if seg == "self" and segs:
            return None
        if not _validate_use_segment(seg, leading, segs, followed):
            return None
        segs.append(seg)
        k += 1
        if k == len(vis_path):
            break
        if vis_path[k].text != "::":
            return None
        k += 1
        if k >= len(vis_path):
            return None
    if leading:
        return None
    if segs == ["crate"]:
        return False, False, None
    if segs[0] == "crate":
        return False, False, ("crate", tuple(segs[1:]))
    if segs[0] == "super":
        return True, False, ("super", tuple(segs))
    if segs[0] == "self" and len(segs) >= 2 and segs[1] == "super":
        return True, False, ("super", tuple(segs[1:]))
    return False, True, ("self", tuple(segs))


def _resolve_vis_target(
    vis_path: tuple[str, tuple[str, ...]] | None, module: str
) -> str | None:
    if vis_path is None:
        return ""
    kind, segs = vis_path
    if kind in ("invalid", "self"):
        return None
    if kind == "crate":
        target = "::".join(_normalized_ident_text(s) for s in segs)
        if not target or not _is_same_or_descendant_module(module, target):
            return None
        return target
    if kind == "super":
        up = 0
        while up < len(segs) and segs[up] == "super":
            up += 1
        cur = module
        for _ in range(up):
            cur = _parent_module(cur)
            if not cur:
                return None
        tail = [_normalized_ident_text(s) for s in segs[up:]]
        target = f"{cur}::{'::'.join(tail)}" if tail else cur
        if not _is_same_or_descendant_module(module, target):
            return None
        return target
    return None


def _resolve_self_module(module: str, tail: tuple[str, ...]) -> str | None:
    """Resolve a `self`-rooted import path against its enclosing module."""
    current = module
    for seg in tail:
        if seg == "self":
            continue
        if seg == "super":
            current = _parent_module(current)
            if not current:
                return None
            continue
        current = f"{current}::{seg}" if current else seg
    return current


def _fail_closed_use_metadata(is_pub: bool = False) -> dict:
    return {
        "valid": False,
        "is_pub": is_pub,
        "vis_uses_super": True,
        "vis_uses_self": True,
        "vis_path": ("invalid", ()),
        "is_glob": True,
        "has_underscore_alias": True,
        "uses_super": True,
        "uses_self": True,
        "has_single_segment": True,
        "root_segments": set(),
        "bound_names": set(),
    }


def _parse_use_item_metadata(
    item_tokens: list[Token],
    bindings_out: dict[str, tuple[bool, tuple[str, ...]]] | None = None,
) -> dict:
    if not item_tokens:
        return _fail_closed_use_metadata()
    i = 0
    n = len(item_tokens)
    while i < n:
        if item_tokens[i].kind == "doc":
            i += 1
            continue
        if (
            item_tokens[i].text == "#"
            and i + 1 < n
            and item_tokens[i + 1].text == "["
        ):
            try:
                i = match_delim(item_tokens, i + 1)
            except VerifierError:
                return _fail_closed_use_metadata()
            continue
        break
    is_pub = False
    vis_uses_super = False
    vis_uses_self = False
    vis_path: tuple[str, tuple[str, ...]] | None = None
    if i < n and item_tokens[i].kind == "ident" and item_tokens[i].text == "pub":
        is_pub = True
        i += 1
        if i < n and item_tokens[i].text == "(":
            try:
                close = match_delim(item_tokens, i)
            except VerifierError:
                return _fail_closed_use_metadata(is_pub=True)
            vis_inner = item_tokens[i + 1 : close - 1]
            if not vis_inner:
                return _fail_closed_use_metadata(is_pub=True)
            if any(tok.text in _INVALID_RAW_IDENTS for tok in vis_inner):
                return _fail_closed_use_metadata(is_pub=True)
            if len(vis_inner) == 1 and vis_inner[0].kind == "ident":
                scope_kw = vis_inner[0].text
                if scope_kw == "crate":
                    pass
                elif scope_kw == "super":
                    vis_uses_super = True
                    vis_path = ("super", ("super",))
                elif scope_kw == "self":
                    vis_uses_self = True
                    vis_path = ("self", ("self",))
                else:
                    return _fail_closed_use_metadata(is_pub=True)
            elif (
                len(vis_inner) >= 2
                and vis_inner[0].kind == "ident"
                and vis_inner[0].text == "in"
            ):
                parsed_vis = _parse_vis_path(vis_inner[1:])
                if parsed_vis is None:
                    return _fail_closed_use_metadata(is_pub=True)
                vis_uses_super, vis_uses_self, vis_path = parsed_vis
            else:
                return _fail_closed_use_metadata(is_pub=True)
            i = close
    if i >= n or item_tokens[i].kind != "ident" or item_tokens[i].text != "use":
        return _fail_closed_use_metadata(is_pub=is_pub)
    i += 1
    end = n
    if end <= i or item_tokens[end - 1].text != ";":
        return _fail_closed_use_metadata(is_pub=is_pub)
    body = item_tokens[i : end - 1]
    if not body:
        return _fail_closed_use_metadata(is_pub=is_pub)

    meta = {
        "valid": True,
        "is_pub": is_pub,
        "vis_uses_super": vis_uses_super,
        "vis_uses_self": vis_uses_self,
        "vis_path": vis_path,
        "is_glob": False,
        "has_underscore_alias": False,
        "uses_super": False,
        "uses_self": False,
        "has_single_segment": False,
        "root_segments": set(),
        "bound_names": set(),
    }

    def record_leaf(leading: bool, segs: list[str], alias: str | None) -> bool:
        if not segs:
            return False
        if alias is not None and (
            alias in _INVALID_RAW_IDENTS
            or (alias != "_" and alias in _RUST_2021_KEYWORDS)
        ):
            return False
        effective = segs[:-1] if (len(segs) >= 2 and segs[-1] == "self") else segs
        if effective[-1] in ("crate", "super", "self") and alias is None:
            return False
        if not leading:
            if "super" in segs:
                meta["uses_super"] = True
            if segs[0] == "self":
                meta["uses_self"] = True
                meta.setdefault("self_tails", set()).add(tuple(effective[1:]))
            elif segs[0] not in ("crate", "super"):
                meta["root_segments"].add(_normalized_ident_text(segs[0]))
                if len(effective) == 1:
                    meta["has_single_segment"] = True
        if alias is not None:
            if alias == "_":
                meta["has_underscore_alias"] = True
            else:
                bound = _normalized_ident_text(alias)
                meta["bound_names"].add(bound)
                if bindings_out is not None:
                    bindings_out[bound] = (leading, tuple(effective))
        else:
            bound = _normalized_ident_text(effective[-1])
            meta["bound_names"].add(bound)
            if bindings_out is not None:
                bindings_out[bound] = (leading, tuple(effective))
        return True

    def parse_tree(
        toks: list[Token], prefix_leading: bool, prefix_segs: list[str]
    ) -> bool:
        if not toks:
            return False
        k = 0
        leading = prefix_leading
        segs = list(prefix_segs)
        if not segs and not leading and toks[k].text == "::":
            leading = True
            k += 1
        if k >= len(toks):
            return False
        if toks[k].text == "*":
            if not segs:
                return False
            if not leading and segs == ["self"]:
                return False
            if not leading:
                if "super" in segs:
                    meta["uses_super"] = True
                if segs[0] == "self":
                    meta["uses_self"] = True
                    meta.setdefault("self_tails", set()).add(tuple(segs[1:]))
                elif segs[0] not in ("crate", "super"):
                    meta["root_segments"].add(_normalized_ident_text(segs[0]))
            meta["is_glob"] = True
            return k + 1 == len(toks)
        if toks[k].text == "{":
            try:
                close = match_delim(toks, k)
            except VerifierError:
                return False
            if close != len(toks):
                return False
            inner = toks[k + 1 : close - 1]
            if not inner:
                return True
            split = _split_meta_commas(inner)
            if split is None:
                return False
            parts, _ = split
            return all(parse_tree(part, leading, segs) for part in parts)
        if toks[k].kind != "ident":
            return False
        seg = toks[k].text
        k += 1
        followed = k < len(toks) and toks[k].text == "::"
        if not _validate_use_segment(seg, leading, segs, followed):
            return False
        segs.append(seg)
        while k < len(toks) and toks[k].text == "::":
            k += 1
            if k >= len(toks):
                return False
            if toks[k].text == "*":
                if not segs:
                    return False
                if not leading and segs == ["self"]:
                    return False
                if not leading:
                    if "super" in segs:
                        meta["uses_super"] = True
                    if segs[0] == "self":
                        meta["uses_self"] = True
                        meta.setdefault("self_tails", set()).add(tuple(segs[1:]))
                    elif segs[0] not in ("crate", "super"):
                        meta["root_segments"].add(_normalized_ident_text(segs[0]))
                meta["is_glob"] = True
                return k + 1 == len(toks)
            if toks[k].text == "{":
                try:
                    close = match_delim(toks, k)
                except VerifierError:
                    return False
                if close != len(toks):
                    return False
                inner = toks[k + 1 : close - 1]
                if not inner:
                    return True
                split = _split_meta_commas(inner)
                if split is None:
                    return False
                parts, _ = split
                return all(parse_tree(part, leading, segs) for part in parts)
            if toks[k].kind != "ident":
                return False
            seg = toks[k].text
            k += 1
            followed = k < len(toks) and toks[k].text == "::"
            if not _validate_use_segment(seg, leading, segs, followed):
                return False
            segs.append(seg)
        if k == len(toks):
            return record_leaf(leading, segs, None)
        if (
            k + 2 == len(toks)
            and toks[k].kind == "ident"
            and toks[k].text == "as"
            and toks[k + 1].kind == "ident"
        ):
            return record_leaf(leading, segs, toks[k + 1].text)
        return False

    if not parse_tree(body, False, []):
        return _fail_closed_use_metadata(is_pub=is_pub)
    return meta


def _item_ident_names(item_tokens: list[Token]) -> set[str]:
    return {
        _normalized_ident_text(tok.text)
        for tok in item_tokens
        if tok.kind == "ident"
    }


def _use_depends_on_module_context(tokens: list[Token]) -> bool:
    """True when the import's target depends on the module it is declared in."""
    meta = _parse_use_item_metadata(tokens)
    if not meta["valid"]:
        return True
    return bool(meta["root_segments"] or meta["uses_super"] or meta["uses_self"])


def _relocated_import_is_unreferenced(
    use_item: dict,
    moved_tokens: list[Token],
    tokens_by_key: dict[str, list[Token]],
) -> bool:
    """True when `use_item` cannot affect code whose tokens are `moved_tokens`.

    An import the destination module already had does not change scope on its
    own, but it does reach the moved item. A glob or an unparsable import binds
    unknown names, and any bound name the moved item mentions is a real change,
    so both fail closed.
    """
    if not moved_tokens:
        return False
    meta = _parse_use_item_metadata(tokens_by_key.get(use_item["key"], []))
    if not meta["valid"] or meta["is_glob"] or meta["has_underscore_alias"]:
        return False
    return not (meta["bound_names"] & _item_ident_names(moved_tokens))


def _verify_inherited_macro_scope(
    base_items: list[dict],
    current_items: list[dict],
    matched_pairs: list[tuple[dict, dict]],
    failures: list[str],
    current_tokens_by_key: dict[str, list[Token]] | None = None,
    ignored_base_keys: frozenset[str] | set[str] = frozenset(),
    ignored_current_keys: frozenset[str] | set[str] = frozenset(),
) -> None:
    tokens_by_key = current_tokens_by_key or {}
    base_by_module: dict[str, list[dict]] = {}
    for item in base_items:
        base_by_module.setdefault(_item_enclosing_module(item), []).append(item)
    for entries in base_by_module.values():
        entries.sort(key=lambda entry: (entry["file"], entry["line"]))
    current_by_module: dict[str, list[dict]] = {}
    for item in current_items:
        current_by_module.setdefault(_item_enclosing_module(item), []).append(item)
    for entries in current_by_module.values():
        entries.sort(key=lambda entry: (entry["file"], entry["line"]))
    legacy_base_macro_keys = {
        b["key"]
        for b, c in matched_pairs
        if "macro_boundary" not in b and _is_macro_producer(c)
    }
    base_inner = _inner_macro_boundary_modules(base_items)
    current_inner = _inner_macro_boundary_modules(current_items)
    # Only used to decide whether a missing enclosing declaration is worth
    # reporting: an orphan file matters only in a tree that holds macros at all.
    base_bearing = _macro_bearing_modules(base_items, legacy_base_macro_keys)
    current_bearing = _macro_bearing_modules(current_items)
    base_by_key = {b["key"]: b for b in base_items}
    current_by_key = {c["key"]: c for c in current_items}
    base_to_current_key = {b["key"]: c["key"] for b, c in matched_pairs}
    current_to_base: dict[str, dict] = {c["key"]: b for b, c in matched_pairs}
    current_module_to_base: dict[str, str] = {}
    for base_mod_item in base_items:
        if base_mod_item["kind"] != "mod":
            continue
        mapped_mod_key = base_to_current_key.get(base_mod_item["key"])
        if mapped_mod_key is None or not mapped_mod_key.startswith("mod:"):
            continue
        current_module_to_base[mapped_mod_key[len("mod:") :]] = _mod_module_path(
            base_mod_item
        )

    def entry_tokens(entry: dict) -> list[Token]:
        tokens = tokens_by_key.get(entry["key"])
        if tokens is not None:
            return tokens
        mapped = base_to_current_key.get(entry["key"])
        if mapped is None:
            return []
        return tokens_by_key.get(mapped, [])

    def keeps_macro_scope(entry: dict) -> bool:
        """True when moving `entry` away genuinely removes a macro boundary.

        `macro_rules!` names are lexical, a macro-boundary module attribute
        reaches the parent, and an inner attribute is tied to its module, so a
        move never excuses losing those from the origin's scope. An attribute on
        a `fn`, `static`, `trait`, `impl`, `const` or `type` is a procedural
        attribute that may emit items for later siblings, so it stays strict.

        A macro call and a `#[derive]` on a data type are different: a macro
        call only expands in place, and a derive generates impls without adding
        a lexical name, so the declared move is the approval and their program
        text stays hash-checked at the destination. A data type is excused only
        while every leading attribute on it is derive/cfg/cfg_attr/doc: any
        other attribute may emit siblings exactly like the same attribute on a
        fn, and a data type whose attributes cannot be read fails closed.
        """
        if entry["kind"] in ("macro_rules", "inner_attr"):
            return True
        if entry["kind"] == "mod":
            return bool(entry.get("macro_boundary"))
        if entry["kind"] in _DATA_TYPE_KINDS:
            return not _leading_attributes_are_benign(entry_tokens(entry))
        return bool(entry.get("macro_boundary"))

    def moved_away(key: str) -> bool:
        mapped = base_to_current_key.get(key)
        if mapped is None or mapped == key:
            return False
        base_entry = base_by_key.get(key)
        current_entry = current_by_key.get(mapped)
        if base_entry is None or current_entry is None:
            return False
        if _item_enclosing_module(base_entry) == _item_enclosing_module(
            current_entry
        ):
            return False
        return not keeps_macro_scope(base_entry)

    def moved_in(key: str) -> bool:
        base_entry = current_to_base.get(key)
        if base_entry is None or base_entry["key"] == key:
            return False
        current_entry = current_by_key.get(key)
        if current_entry is None:
            return False
        if _item_enclosing_module(base_entry) == _item_enclosing_module(
            current_entry
        ):
            return False
        # The destination entry is the one that now sits in this scope, so its
        # own attributes decide whether the arrival is excused.
        return not (
            keeps_macro_scope(base_entry) or keeps_macro_scope(current_entry)
        )

    for base_item, current_item in matched_pairs:
        base_scope = _inherited_macro_scope(
            base_item, base_by_module, base_inner, legacy_base_macro_keys
        )
        current_scope = _inherited_macro_scope(
            current_item, current_by_module, current_inner
        )
        if base_scope is not None and ignored_base_keys:
            base_scope = [k for k in base_scope if k not in ignored_base_keys]
        if current_scope is not None and ignored_current_keys:
            current_scope = [
                k for k in current_scope if k not in ignored_current_keys
            ]
        base_module = _item_enclosing_module(base_item)
        current_module = _item_enclosing_module(current_item)
        same_module = base_module == current_module
        if not same_module:
            base_uses = [
                e for e in base_by_module.get(base_module, []) if e["kind"] == "use"
            ]
            current_uses = [
                e
                for e in current_by_module.get(current_module, [])
                if e["kind"] == "use"
            ]
            base_child_mods = sorted(
                base_to_current_key.get(m["key"], m["key"])
                for m in base_by_module.get(base_module, [])
                if m["kind"] == "mod" and m["key"] not in ignored_base_keys
            )
            current_child_mods = sorted(
                m["key"]
                for m in current_by_module.get(current_module, [])
                if m["kind"] == "mod" and m["key"] not in ignored_current_keys
            )
            base_uses_by_depth = {
                depth: sorted(
                    base_to_current_key.get(u["key"], u["key"]) for u in mod_uses
                )
                for depth, anc in enumerate(_module_ancestors(base_module))
                if (
                    mod_uses := [
                        e for e in base_by_module.get(anc, []) if e["kind"] == "use"
                    ]
                )
            }
            current_uses_by_depth = {
                depth: sorted(u["key"] for u in mod_uses)
                for depth, anc in enumerate(_module_ancestors(current_module))
                if (
                    mod_uses := [
                        e
                        for e in current_by_module.get(anc, [])
                        if e["kind"] == "use"
                    ]
                )
            }
            if base_item["kind"] != "use":
                # Compare the bindings visible to the item as flat sets, not per
                # ancestry depth: a move into a direct child adds one level of
                # ancestry without changing which bindings reach the item. The
                # move map reconciles the base side, and approved additions are
                # excluded on the current side, so only real drift remains.
                base_use_set = sorted(
                    base_to_current_key.get(u["key"], u["key"])
                    for anc in _module_ancestors(base_module)
                    for u in base_by_module.get(anc, [])
                    if u["kind"] == "use" and u["key"] not in ignored_base_keys
                )
                current_use_set = sorted(
                    u["key"]
                    for anc in _module_ancestors(current_module)
                    for u in current_by_module.get(anc, [])
                    if u["kind"] == "use" and u["key"] not in ignored_current_keys
                )
                base_scope_keys = set(base_use_set)
                current_scope_keys = set(current_use_set)
                # Imports the destination module already had are not drift: they
                # were in the base tree too, in that same module. They still
                # reach the moved code now, so any binding the moved item names,
                # and any glob, is a real change.
                dest_base_module = current_module_to_base.get(current_module)
                drift: list[str] = []
                for other_key in sorted(current_scope_keys - base_scope_keys):
                    base_use_item = current_to_base.get(other_key)
                    if (
                        base_use_item is not None
                        and base_use_item["kind"] == "use"
                        and dest_base_module is not None
                        and _item_enclosing_module(base_use_item)
                        == dest_base_module
                        and _relocated_import_is_unreferenced(
                            base_use_item,
                            tokens_by_key.get(current_item["key"], []),
                            tokens_by_key,
                        )
                    ):
                        continue
                    drift.append(other_key)
                if base_scope_keys - current_scope_keys or drift:
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use bindings differ: "
                        f"base={base_use_set}, current={current_use_set})"
                    )
                elif base_uses and any(
                    _use_depends_on_module_context(
                        tokens_by_key.get(
                            base_to_current_key.get(u["key"], u["key"]), []
                        )
                    )
                    for u in base_uses
                ) and base_child_mods != current_child_mods:
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use binding module "
                        f"context changed: base_mods={base_child_mods}, "
                        f"current_mods={current_child_mods})"
                    )
            else:
                use_meta = _parse_use_item_metadata(
                    tokens_by_key.get(current_item["key"], [])
                )
                base_other_uses_norm = sorted(
                    base_to_current_key.get(u["key"], u["key"])
                    for u in base_uses
                    if u["key"] != base_item["key"]
                )
                current_other_uses = sorted(
                    u["key"] for u in current_uses if u["key"] != current_item["key"]
                )
                base_other_set = set(base_other_uses_norm)
                has_macro_scope = bool(base_scope or current_scope)
                base_anc_uses = {
                    d: v for d, v in base_uses_by_depth.items() if d >= 1
                }
                current_anc_uses = {
                    d: v for d, v in current_uses_by_depth.items() if d >= 1
                }
                left_behind_uses: dict[str, dict] = {}
                for b_other, c_other in matched_pairs:
                    if (
                        b_other["kind"] == "use"
                        and b_other["key"] != base_item["key"]
                        and _item_enclosing_module(b_other) == base_module
                        and _item_enclosing_module(c_other) != current_module
                    ):
                        left_behind_uses[c_other["key"]] = c_other
                for cur_other in current_by_module.get(base_module, []):
                    if (
                        cur_other["kind"] == "use"
                        and cur_other["key"] != current_item["key"]
                    ):
                        left_behind_uses[cur_other["key"]] = cur_other
                left_behind_supports = False
                for lb in left_behind_uses.values():
                    lb_meta = _parse_use_item_metadata(tokens_by_key.get(lb["key"], []))
                    if (
                        not lb_meta["valid"]
                        or lb_meta["is_glob"]
                        or (lb_meta["bound_names"] & use_meta["root_segments"])
                    ):
                        left_behind_supports = True
                        break
                vis_path = use_meta["vis_path"]
                vis_target_changed = False
                if vis_path is not None:
                    base_vis_target = _resolve_vis_target(vis_path, base_module)
                    cur_vis_target = _resolve_vis_target(vis_path, current_module)
                    vis_target_changed = (
                        base_vis_target is None
                        or cur_vis_target is None
                        or base_vis_target != cur_vis_target
                    )
                base_self_module = base_module
                base_mod_rename = base_to_current_key.get(f"mod:{base_module}")
                if base_mod_rename is not None and base_mod_rename.startswith("mod:"):
                    base_self_module = base_mod_rename[len("mod:") :]
                self_targets_differ = any(
                    _resolve_self_module(base_self_module, tail)
                    != _resolve_self_module(current_module, tail)
                    for tail in use_meta.get("self_tails") or {()}
                )
                if not use_meta["valid"]:
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; malformed use declaration)"
                    )
                elif use_meta["vis_uses_self"]:
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use visibility "
                        f"depends on enclosing module)"
                    )
                elif vis_target_changed and not use_meta["vis_uses_super"]:
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use visibility "
                        f"restricted ancestor changed: base={base_module}, "
                        f"current={current_module})"
                    )
                elif any(k not in base_other_set for k in current_other_uses):
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use bindings differ: "
                        f"base={base_other_uses_norm}, current={current_other_uses})"
                    )
                elif (
                    use_meta["uses_super"]
                    and (
                        _parent_module(base_module) != _parent_module(current_module)
                        or base_anc_uses != current_anc_uses
                    )
                ) or (
                    use_meta["vis_uses_super"]
                    and (vis_target_changed or base_anc_uses != current_anc_uses)
                ):
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use bindings changed "
                        f"parent module: base={base_module}, current={current_module})"
                    )
                elif use_meta["uses_self"] and self_targets_differ:
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use binding resolves "
                        f"self in a different module: base={base_module}, "
                        f"current={current_module})"
                    )
                elif current_other_uses and (
                    _parent_module(base_module) != _parent_module(current_module)
                ):
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use bindings changed "
                        f"parent module: base={base_module}, current={current_module})"
                    )
                elif base_other_uses_norm != current_other_uses and (
                    has_macro_scope
                    or use_meta["is_pub"]
                    or use_meta["has_single_segment"]
                    or left_behind_supports
                ):
                    failures.append(
                        f"changed: inherited macro scope for {base_item['key']} "
                        f"(moved to {current_item['key']}; module use bindings differ: "
                        f"base={base_other_uses_norm}, current={current_other_uses})"
                    )
                origin_modules = {base_module}
                origin_mod_key = f"mod:{base_module}"
                if origin_mod_key in base_to_current_key:
                    renamed_key = base_to_current_key[origin_mod_key]
                    if renamed_key.startswith("mod:"):
                        renamed_mod = renamed_key[len("mod:") :]
                        if not _is_same_or_descendant_module(
                            renamed_mod, current_module
                        ):
                            origin_modules.add(renamed_mod)
                origin_remaining_by_key: dict[str, dict] = {}
                for rem in current_items:
                    if rem["key"] == current_item["key"]:
                        continue
                    rem_mod = _item_enclosing_module(rem)
                    if _is_same_or_descendant_module(rem_mod, current_module):
                        continue
                    if any(
                        _is_same_or_descendant_module(rem_mod, om)
                        for om in origin_modules
                    ):
                        origin_remaining_by_key[rem["key"]] = rem
                for rem in origin_remaining_by_key.values():
                    rem_mod = _item_enclosing_module(rem)
                    rem_tokens = tokens_by_key.get(rem["key"], [])
                    rem_is_glob = False
                    if rem["kind"] == "use":
                        rem_use_meta = _parse_use_item_metadata(rem_tokens)
                        rem_is_glob = (
                            not rem_use_meta["valid"] or rem_use_meta["is_glob"]
                        )
                    if (
                        use_meta["is_glob"]
                        or use_meta["has_underscore_alias"]
                        or rem_is_glob
                        or (_item_ident_names(rem_tokens) & use_meta["bound_names"])
                    ):
                        failures.append(
                            f"changed: inherited macro scope for {rem['key']} "
                            f"(relocated import {base_item['key']} removed binding "
                            f"referenced in {rem_mod})"
                        )
                for c_dest in current_items:
                    if c_dest["key"] == current_item["key"]:
                        continue
                    c_dest_mod = _item_enclosing_module(c_dest)
                    if not _is_same_or_descendant_module(c_dest_mod, current_module):
                        continue
                    b_dest = current_to_base.get(c_dest["key"])
                    if b_dest is not None and _is_same_or_descendant_module(
                        _item_enclosing_module(b_dest), base_module
                    ):
                        continue
                    c_dest_tokens = tokens_by_key.get(c_dest["key"], [])
                    c_dest_is_glob = False
                    if c_dest["kind"] == "use":
                        dest_use_meta = _parse_use_item_metadata(c_dest_tokens)
                        c_dest_is_glob = (
                            not dest_use_meta["valid"] or dest_use_meta["is_glob"]
                        )
                    if (
                        use_meta["is_glob"]
                        or use_meta["has_underscore_alias"]
                        or c_dest_is_glob
                        or (
                            _item_ident_names(c_dest_tokens)
                            & use_meta["bound_names"]
                        )
                    ):
                        report_key = (
                            b_dest["key"] if b_dest is not None else c_dest["key"]
                        )
                        failures.append(
                            f"changed: inherited macro scope for {report_key} "
                            f"(relocated import {base_item['key']} introduced binding "
                            f"referenced in {c_dest_mod})"
                        )
        if base_scope is None or current_scope is None:
            if (base_bearing or current_bearing) and (
                not same_module or (base_scope is None) != (current_scope is None)
            ):
                failures.append(
                    f"changed: inherited macro scope for {base_item['key']} "
                    f"(missing enclosing module declaration for {current_item['key']})"
                )
            continue
        base_norm = [
            base_to_current_key.get(k, k) for k in base_scope if not moved_away(k)
        ]
        current_scope = [k for k in current_scope if not moved_in(k)]
        if base_norm != current_scope:
            if base_item["key"] == current_item["key"]:
                failures.append(
                    f"changed: inherited macro scope for {base_item['key']} "
                    f"(base={base_norm}, current={current_scope})"
                )
            else:
                failures.append(
                    f"changed: inherited macro scope for {base_item['key']} "
                    f"(moved to {current_item['key']}; base={base_norm}, current={current_scope})"
                )


_NAME_BINDING_KINDS = frozenset(
    {
        "fn",
        "struct",
        "enum",
        "union",
        "trait",
        "type",
        "const",
        "static",
        "mod",
        "macro_rules",
    }
)


def _item_bound_name(item: dict) -> str | None:
    """The single name `item` introduces into its enclosing module, if any."""
    if item["kind"] not in _NAME_BINDING_KINDS:
        return None
    return _leaf_name(item["key"])


def _module_binding_index(
    items: list[dict], tokens_by_key: dict[str, list[Token]]
) -> dict[str, dict[str, tuple[str, str]]]:
    """Map module -> bound name -> (kind, item key) for every declared binding."""
    index: dict[str, dict[str, tuple[str, str]]] = {}
    for item in items:
        module = _item_enclosing_module(item)
        bindings = index.setdefault(module, {})
        if item["kind"] == "use":
            meta = _parse_use_item_metadata(tokens_by_key.get(item["key"], []))
            if not meta["valid"]:
                continue
            for name in meta["bound_names"]:
                bindings[name] = ("use", item["key"])
            continue
        name = _item_bound_name(item)
        if name is not None:
            bindings[name] = (item["kind"], item["key"])
    return index


def _path_to_target(
    module: str, leading: bool, segs: tuple[str, ...]
) -> tuple[str, tuple[str, ...]] | None:
    """Resolve an import path to a canonical target, or None when it is unknown.

    A root-level path (`::std::fmt`) and a bare first segment both name an
    external crate, so they carry the same target wherever they are written. A
    `crate`, `self` or `super` path is anchored to an absolute module list, so
    the same spelling in two modules resolves to different targets.
    """
    if not segs:
        return None
    if leading:
        return ("root", tuple(segs))
    first = segs[0]
    if first == "crate":
        return ("abs", tuple(segs[1:]))
    if first == "self":
        return ("abs", _module_parts(module) + tuple(segs[1:]))
    if first == "super":
        up = 0
        while up < len(segs) and segs[up] == "super":
            up += 1
        current = module
        for _ in range(up):
            if not current:
                return None
            current = _parent_module(current)
        return ("abs", _module_parts(current) + tuple(segs[up:]))
    return ("root", tuple(segs))


def _module_parts(module: str) -> tuple[str, ...]:
    return tuple(module.split("::")) if module else ()


def _follow_binding_target(
    target: tuple[str, tuple[str, ...]] | None,
    index: dict[str, dict[str, tuple[str, str]]],
    tokens_by_key: dict[str, list[Token]],
    depth: int = 0,
) -> tuple[str, tuple[str, ...]] | None:
    """Follow a target that names another `use` binding, so both sides compare.

    `use super::Budget;` in a child names the parent's binding `Budget`; when
    the parent binds it with `use crate::support::Budget;` the two imports name
    the same item and neither shadows the other.
    """
    if target is None or depth > 4:
        return None
    kind, parts = target
    if kind != "abs" or not parts:
        return target
    module = "::".join(parts[:-1])
    name = parts[-1]
    bound = index.get(module, {}).get(name)
    if bound is None or bound[0] != "use":
        return target
    paths: dict[str, tuple[bool, tuple[str, ...]]] = {}
    meta = _parse_use_item_metadata(tokens_by_key.get(bound[1], []), paths)
    if not meta["valid"] or meta["is_glob"]:
        return None
    entry = paths.get(name)
    if entry is None:
        return None
    return _follow_binding_target(
        _path_to_target(module, entry[0], entry[1]),
        index,
        tokens_by_key,
        depth + 1,
    )


def _import_binding_targets(
    module: str, tokens: list[Token]
) -> dict[str, tuple[str, tuple[str, ...]] | None]:
    """Resolve every name an import binds to its canonical target."""
    paths: dict[str, tuple[bool, tuple[str, ...]]] = {}
    meta = _parse_use_item_metadata(tokens, paths)
    return {
        name: _path_to_target(module, leading, segs)
        for name, (leading, segs) in paths.items()
    }


def _verify_added_use_shadowing(
    current_items: list[dict],
    added_keys: set[str],
    tokens_by_key: dict[str, list[Token]],
    failures: list[str],
    allowed_globs: frozenset[str] | set[str] = frozenset(),
) -> None:
    """An approved import inside a child may not shadow an inherited binding.

    Ordinary names in relocated code resolve through the destination module's
    scope, so a child `use` rebinds a name inherited from any ancestor item, not
    only from an ancestor `use`. Adding an import that rebinds an inherited name
    therefore changes what the moved code means even when nothing was renamed
    (#923). A glob import binds names that cannot be enumerated, so it fails
    closed unless the approved delta names it in `glob_additions`, which pins
    its exact text as an addition. A rebinding is only a shadow when it
    resolves to a different target:
    `use super::Budget;` under a `use crate::support::Budget;` parent names the
    same item, while the same text written in another module does not.
    """
    current_by_module: dict[str, list[dict]] = {}
    for item in current_items:
        current_by_module.setdefault(_item_enclosing_module(item), []).append(item)
    index = _module_binding_index(current_items, tokens_by_key)

    def resolved_targets(
        module: str, tokens: list[Token]
    ) -> dict[str, tuple | None]:
        return {
            name: _follow_binding_target(target, index, tokens_by_key)
            for name, target in _import_binding_targets(module, tokens).items()
        }

    for key in sorted(added_keys):
        item = next((entry for entry in current_items if entry["key"] == key), None)
        if item is None or item["kind"] != "use":
            continue
        module = _item_enclosing_module(item)
        own_tokens = tokens_by_key.get(key, [])
        meta = _parse_use_item_metadata(own_tokens)
        if not meta["valid"]:
            failures.append(
                f"changed: added import {key} in {module} cannot be parsed, so it "
                "cannot be proven not to shadow an inherited binding"
            )
            continue
        if meta["is_glob"]:
            if key in allowed_globs:
                continue
            failures.append(
                f"changed: added glob import {key} in {module} binds names that "
                "cannot be enumerated, so it cannot be proven not to shadow an "
                "inherited binding; allow it explicitly with glob_additions"
            )
            continue
        targets = resolved_targets(module, own_tokens)
        for ancestor in _module_ancestors(module)[1:]:
            for other in current_by_module.get(ancestor, []):
                other_time = tokens_by_key.get(other["key"], [])
                if other["kind"] == "use":
                    other_meta = _parse_use_item_metadata(other_time)
                    if not other_meta["valid"] or other_meta["is_glob"]:
                        failures.append(
                            f"changed: added import {key} in {module} cannot be proven "
                            f"not to shadow the inherited import {other['key']}"
                        )
                        continue
                    shared = sorted(meta["bound_names"] & other_meta["bound_names"])
                    other_targets = resolved_targets(ancestor, other_time)
                    shadowed = [
                        name
                        for name in shared
                        if targets.get(name) is None
                        or targets.get(name) != other_targets.get(name)
                    ]
                    if shadowed:
                        failures.append(
                            f"changed: added import {key} in {module} shadows "
                            f"inherited binding {', '.join(shadowed)} from "
                            f"{other['key']}"
                        )
                    continue
                name = _item_bound_name(other)
                if name is None or name not in meta["bound_names"]:
                    continue
                item_target = ("abs", _module_parts(ancestor) + (name,))
                if targets.get(name) == item_target:
                    continue
                failures.append(
                    f"changed: added import {key} in {module} shadows inherited "
                    f"item {name} from {other['key']}"
                )


def verify_tree(
    base_items: list[dict],
    root_arg: str,
    renames: dict[str, str],
    approved_delta: dict | None = None,
) -> list[str]:
    current_items, current_tokens_by_key = _scan_root_with_tokens(root_arg)
    current_by_key = {item["key"]: item for item in current_items}
    base_by_key = {item["key"]: item for item in base_items}
    failures: list[str] = []
    valid_additions: dict[str, str] = {}
    valid_changes: dict[str, tuple[str, str]] = {}
    if approved_delta is not None:
        for key in sorted(approved_delta["additions"]):
            expected_hash = approved_delta["additions"][key]
            if key in base_by_key:
                failures.append(
                    f"invalid approved-delta addition: {key} is already in base manifest"
                )
            elif key not in current_by_key:
                failures.append(
                    f"unmatched approved-delta addition: {key} (not found in current tree)"
                )
            elif current_by_key[key]["hash"] != expected_hash:
                failures.append(
                    f"approved-delta addition hash mismatch: {key} "
                    f"(expected {expected_hash}, got {current_by_key[key]['hash']})"
                )
            else:
                valid_additions[key] = expected_hash
        for key in sorted(approved_delta["changes"]):
            expected_base, expected_head = approved_delta["changes"][key]
            base_item = base_by_key.get(key)
            current_item = current_by_key.get(key)
            if base_item is None:
                failures.append(
                    f"invalid approved-delta change: {key} is not in base manifest"
                )
            elif current_item is None:
                failures.append(
                    f"unmatched approved-delta change: {key} (not found in current tree)"
                )
            elif "macro_boundary" not in base_item:
                failures.append(
                    f"invalid approved-delta change: legacy manifest item {key} requires explicit macro_boundary"
                )
            elif base_item["hash"] != expected_base:
                failures.append(
                    f"approved-delta base hash mismatch: {key} "
                    f"(expected {expected_base}, base has {base_item['hash']})"
                )
            elif current_item["hash"] == base_item["hash"]:
                failures.append(
                    f"stale approved-delta change: {key} is unchanged from base hash"
                )
            elif current_item["hash"] != expected_head:
                failures.append(
                    f"approved-delta head hash mismatch: {key} "
                    f"(expected {expected_head}, got {current_item['hash']})"
                )
            else:
                valid_changes[key] = (expected_base, expected_head)
    ordered_kinds = {"use", "extern"}
    valid_upstream_renames: dict[str, tuple[str, str, str]] = {}
    valid_upstream_drops: dict[str, str] = {}
    valid_moved_changes: dict[str, tuple[str, str, str]] = {}
    if approved_delta is not None:
        upstream = approved_delta["upstream"]
        for key in sorted(upstream["additions"]):
            expected_hash = upstream["additions"][key]
            if key in base_by_key:
                failures.append(
                    f"invalid approved-delta upstream addition: {key} is already in base manifest"
                )
            elif key not in current_by_key:
                failures.append(
                    f"unmatched approved-delta upstream addition: {key} (not found in current tree)"
                )
            elif current_by_key[key]["hash"] != expected_hash:
                failures.append(
                    f"approved-delta upstream addition hash mismatch: {key} "
                    f"(expected {expected_hash}, got {current_by_key[key]['hash']})"
                )
            else:
                valid_additions[key] = expected_hash
        for key in sorted(upstream["changes"]):
            expected_base, expected_head = upstream["changes"][key]
            base_item = base_by_key.get(key)
            current_item = current_by_key.get(key)
            if base_item is None:
                failures.append(
                    f"invalid approved-delta upstream change: {key} is not in base manifest"
                )
            elif current_item is None:
                failures.append(
                    f"unmatched approved-delta upstream change: {key} (not found in current tree)"
                )
            elif base_item["hash"] != expected_base:
                failures.append(
                    f"approved-delta upstream base hash mismatch: {key} "
                    f"(expected {expected_base}, base has {base_item['hash']})"
                )
            elif current_item["hash"] == base_item["hash"]:
                failures.append(
                    f"stale approved-delta upstream change: {key} is unchanged from base hash"
                )
            elif current_item["hash"] != expected_head:
                failures.append(
                    f"approved-delta upstream head hash mismatch: {key} "
                    f"(expected {expected_head}, got {current_item['hash']})"
                )
            else:
                valid_changes[key] = (expected_base, expected_head)
        for source in sorted(upstream["renames"]):
            target, from_hash, to_hash = upstream["renames"][source]
            base_item = base_by_key.get(source)
            current_item = current_by_key.get(target)
            if base_item is None:
                failures.append(
                    f"invalid approved-delta upstream rename: {source} is not in base manifest"
                )
            elif base_item["hash"] != from_hash:
                failures.append(
                    f"approved-delta upstream rename base hash mismatch: {source} "
                    f"(expected {from_hash}, base has {base_item['hash']})"
                )
            elif base_item["kind"] in ordered_kinds:
                failures.append(
                    f"invalid approved-delta upstream rename: {source} is an ordered "
                    "kind and requires a move-map"
                )
            elif target in base_by_key:
                failures.append(
                    f"invalid approved-delta upstream rename: target {target} is already "
                    "in base manifest"
                )
            elif current_item is None:
                failures.append(
                    f"unmatched approved-delta upstream rename: {source} "
                    f"(target {target} not found in current tree)"
                )
            elif current_item["hash"] != to_hash:
                failures.append(
                    f"approved-delta upstream rename target hash mismatch: {source} "
                    f"(expected {to_hash} for {target}, got {current_item['hash']})"
                )
            else:
                valid_upstream_renames[source] = (target, from_hash, to_hash)
        for key in sorted(upstream["drops"]):
            expected_hash = upstream["drops"][key]
            base_item = base_by_key.get(key)
            if base_item is None:
                failures.append(
                    f"invalid approved-delta upstream drop: {key} is not in base manifest"
                )
            elif base_item["hash"] != expected_hash:
                failures.append(
                    f"approved-delta upstream drop hash mismatch: {key} "
                    f"(expected {expected_hash}, base has {base_item['hash']})"
                )
            elif key in current_by_key:
                failures.append(
                    f"stale approved-delta upstream drop: {key} is still present in current tree"
                )
            else:
                valid_upstream_drops[key] = expected_hash
        for source in sorted(approved_delta["moved_changes"]):
            target, from_hash, to_hash = approved_delta["moved_changes"][source]
            base_item = base_by_key.get(source)
            current_moved = current_by_key.get(target)
            if source in renames:
                failures.append(
                    f"invalid approved-delta moved change: {source} collides with a "
                    "--move-map entry"
                )
            elif base_item is None:
                failures.append(
                    f"invalid approved-delta moved change: {source} is not in base manifest"
                )
            elif "macro_boundary" not in base_item:
                failures.append(
                    f"invalid approved-delta moved change: legacy manifest item {source} "
                    "requires explicit macro_boundary"
                )
            elif base_item["kind"] in ordered_kinds:
                failures.append(
                    f"invalid approved-delta moved change: {source} is an ordered kind "
                    "and requires a move-map"
                )
            elif from_hash == to_hash:
                failures.append(
                    f"stale approved-delta moved change: {source} declares identical "
                    "from_hash and to_hash; declare a plain rename in the move map"
                )
            elif base_item["hash"] != from_hash:
                failures.append(
                    f"approved-delta moved change base hash mismatch: {source} "
                    f"(expected {from_hash}, base has {base_item['hash']})"
                )
            elif target in base_by_key:
                failures.append(
                    f"invalid approved-delta moved change: target {target} is already "
                    "in base manifest"
                )
            elif current_moved is None:
                failures.append(
                    f"unmatched approved-delta moved change: {source} "
                    f"(target {target} not found in current tree)"
                )
            elif current_moved["kind"] != base_item["kind"]:
                failures.append(
                    f"invalid approved-delta moved change: {source} is a "
                    f"{base_item['kind']} but target {target} is a "
                    f"{current_moved['kind']}; a move preserves the item kind"
                )
            elif _is_macro_producer(current_moved) and not _is_macro_producer(
                base_item
            ):
                failures.append(
                    f"invalid approved-delta moved change: target {target} is a "
                    f"macro producer but {source} was not; a move cannot launder "
                    "a macro into the destination"
                )
            elif current_moved["hash"] != to_hash:
                failures.append(
                    f"approved-delta moved change target hash mismatch: {source} "
                    f"(expected {to_hash} for {target}, got {current_moved['hash']})"
                )
            else:
                valid_moved_changes[source] = (target, from_hash, to_hash)
    used_upstream_renames: set[str] = set()
    used_upstream_drops: set[str] = set()
    used_moved_changes: set[str] = set()
    used_renames: set[str] = set()
    used_changes: set[str] = set()
    used_additions: set[str] = set()
    matched_pairs: list[tuple[dict, dict]] = []
    _verify_ordered_items(
        [item for item in base_items if item["kind"] in ordered_kinds],
        [item for item in current_items if item["kind"] in ordered_kinds],
        current_by_key,
        renames,
        valid_additions,
        valid_changes,
        used_renames,
        used_additions,
        used_changes,
        failures,
        matched_pairs,
    )
    declared_renames = dict(renames)
    declared_renames.update(
        {source: entry[0] for source, entry in valid_upstream_renames.items()}
    )
    declared_renames.update(
        {source: entry[0] for source, entry in valid_moved_changes.items()}
    )
    _verify_macro_sensitive_order(
        base_items,
        current_items,
        declared_renames,
        valid_additions,
        valid_changes,
        failures,
    )
    remaining = {
        key: item
        for key, item in current_by_key.items()
        if item["kind"] not in ordered_kinds
    }
    claimed: set[str] = set()
    unmatched_base: list[dict] = []

    for base_key in sorted(base_by_key):
        base_item = base_by_key[base_key]
        if base_item["kind"] in ordered_kinds:
            continue
        if base_key in remaining:
            current_item = remaining.pop(base_key)
            claimed.add(base_key)
            matched_pairs.append((base_item, current_item))
            if current_item["hash"] != base_item["hash"]:
                if base_key in valid_changes:
                    used_changes.add(base_key)
                else:
                    failures.append(
                        f"changed: {base_key} ({base_item['file']}:{base_item['line']} -> "
                        f"{current_item['file']}:{current_item['line']})"
                    )
        else:
            unmatched_base.append(base_item)

    for base_item in unmatched_base:
        base_key = base_item["key"]
        if base_key in valid_upstream_drops:
            used_upstream_drops.add(base_key)
            continue
        if base_key in valid_moved_changes:
            target, _from_hash, _to_hash = valid_moved_changes[base_key]
            if target not in remaining:
                failures.append(
                    f"duplicate: {base_key} (moved-change target {target} already matched)"
                )
                continue
            current_item = remaining.pop(target)
            claimed.add(target)
            matched_pairs.append((base_item, current_item))
            used_moved_changes.add(base_key)
            continue
        if base_key in valid_upstream_renames:
            target, _from_hash, _to_hash = valid_upstream_renames[base_key]
            if target not in remaining:
                failures.append(
                    f"duplicate: {base_key} (upstream rename target {target} already matched)"
                )
                continue
            current_item = remaining.pop(target)
            claimed.add(target)
            matched_pairs.append((base_item, current_item))
            used_upstream_renames.add(base_key)
            continue
        if base_key in renames:
            used_renames.add(base_key)
            target = renames[base_key]
            if target not in current_by_key:
                failures.append(f"missing: {base_key} (move-map target {target} not found)")
                continue
            if target in claimed or target not in remaining:
                failures.append(f"duplicate: {base_key} (move-map target {target} already matched)")
                continue
            current_item = remaining.pop(target)
            claimed.add(target)
            matched_pairs.append((base_item, current_item))
            if current_item["hash"] != base_item["hash"]:
                failures.append(f"changed: {base_key} (renamed to {target})")
            continue
        leaf = _leaf_name(base_key)
        module = _item_enclosing_module(base_item)
        candidates = [
            key
            for key, item in remaining.items()
            if item["kind"] == base_item["kind"]
            and item["hash"] == base_item["hash"]
            and _leaf_name(key) == leaf
            and _item_enclosing_module(item) == module
        ]
        if len(candidates) == 1:
            chosen = candidates[0]
            current_item = remaining.pop(chosen)
            claimed.add(chosen)
            matched_pairs.append((base_item, current_item))
        elif len(candidates) > 1:
            failures.append(
                f"duplicate: ambiguous relocation for {base_key}: {', '.join(sorted(candidates))}"
            )
        else:
            if base_item["kind"] == "macro_call":
                fallback = [
                    key
                    for key, item in remaining.items()
                    if item["kind"] == "macro_call"
                    and item["hash"] == base_item["hash"]
                    and _item_enclosing_module(item) == module
                ]
                if len(fallback) == 1:
                    chosen = fallback[0]
                    current_item = remaining.pop(chosen)
                    claimed.add(chosen)
                    matched_pairs.append((base_item, current_item))
                    continue
                if len(fallback) > 1:
                    failures.append(
                        f"duplicate: ambiguous relocation for {base_key}: {', '.join(sorted(fallback))}"
                    )
                    continue
            failures.append(
                f"missing: {base_key} ({base_item['file']}:{base_item['line']})"
            )

    ignored_base_scope: set[str] = set()
    ignored_current_scope: set[str] = set()
    if approved_delta is not None:
        upstream_raw = approved_delta["upstream"]
        ignored_base_scope = {
            key
            for key in list(upstream_raw["drops"]) + list(upstream_raw["renames"])
            if key in base_by_key
            and base_by_key[key]["kind"] not in _MACRO_BEARING_KINDS_BASE
        }
        approved_added_keys = set(approved_delta["additions"]) | set(
            upstream_raw["additions"]
        )
        current_inner = _inner_macro_boundary_modules(current_items)
        for key in sorted(approved_added_keys):
            item = current_by_key.get(key)
            if item is None:
                continue
            if _scope_ignorable_current(item, current_inner):
                ignored_current_scope.add(key)
        for rename in upstream_raw["renames"].values():
            target = rename[0]
            item = current_by_key.get(target)
            if item is None:
                continue
            if _scope_ignorable_current(item, current_inner):
                ignored_current_scope.add(target)

    _verify_inherited_macro_scope(
        base_items,
        current_items,
        matched_pairs,
        failures,
        current_tokens_by_key,
        ignored_base_keys=ignored_base_scope,
        ignored_current_keys=ignored_current_scope,
    )

    _verify_added_use_shadowing(
        current_items,
        set(valid_additions),
        current_tokens_by_key,
        failures,
        frozenset(approved_delta["glob_additions"]) if approved_delta else frozenset(),
    )

    for base_item, current_item in matched_pairs:
        if base_item["file"] == current_item["file"]:
            continue
        names: list[str] = []
        for _line, name in _find_location_macro_invocations(
            current_tokens_by_key.get(current_item["key"], [])
        ):
            if name not in names:
                names.append(name)
        for name in names:
            failures.append(
                f"location-dependent macro {name}! in relocated item "
                f"{base_item['key']} -> {current_item['key']} "
                f"({current_item['file']}:{current_item['line']}): "
                "resolve inputs before moving"
            )

    for old in sorted(renames):
        if old not in base_by_key:
            failures.append(f"missing: move-map source not in base manifest: {old}")
        elif old not in used_renames:
            if old in current_by_key:
                failures.append(f"stale move-map entry: {old} (source key still present in current tree)")
            else:
                failures.append(f"unused move-map entry: {old}")

    for key in sorted(remaining):
        item = remaining[key]
        if key in valid_additions:
            used_additions.add(key)
            continue
        failures.append(f"unexpected: {key} ({item['file']}:{item['line']})")
    for source in sorted(valid_upstream_renames):
        if source not in used_upstream_renames:
            failures.append(f"unused approved-delta upstream rename: {source}")
    for source in sorted(valid_moved_changes):
        if source not in used_moved_changes:
            failures.append(f"unused approved-delta moved change: {source}")
    for key in sorted(valid_upstream_drops):
        if key not in used_upstream_drops:
            failures.append(f"unused approved-delta upstream drop: {key}")
    for key in sorted(valid_additions):
        if key not in used_additions:
            failures.append(
                f"unmatched approved-delta addition: {key} (matched as a base relocation)"
            )
    for key in sorted(valid_changes):
        if key not in used_changes:
            failures.append(
                f"unmatched approved-delta change: {key} (not applied to current tree)"
            )
    return failures


LAYOUT_ROOT_REL = "src/store/ladybug.rs"
LAYOUT_CHILD_DIR_REL = "src/store/ladybug"
LAYOUT_RULES = (
    "empty_root",
    "include_macro",
    "invalid_module_dir",
    "missing_root",
    "mod_rs",
    "orphan_file",
    "oversize_module",
    "oversize_root",
    "path_attribute",
    "symlink",
)
DEFAULT_LAYOUT_CONFIG = {
    "root_max_lines": 500,
    "module_max_lines": 2000,
    "exceptions": {"src/store/ladybug/vector_store.rs": 4985},
}


def _layout_violation(rule: str, path: str, message: str) -> dict:
    return {"rule": rule, "path": path, "message": message}


def _positive_config_int(value: object, label: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        raise VerifierError(
            f"malformed layout config: {label} must be a positive integer"
        )
    return value


def _normalize_exception_path(raw: object, label: str) -> str:
    if not isinstance(raw, str) or not raw:
        raise VerifierError(
            f"malformed layout config: {label} keys must be non-empty strings"
        )
    normalized = raw.replace("\\", "/")
    parts = normalized.split("/")
    if normalized.startswith("/") or any(
        part in ("", ".", "..") for part in parts
    ):
        raise VerifierError(
            f"malformed layout config: invalid exception path: {raw!r}"
        )
    return normalized


def load_layout_config(path_arg: str | None) -> dict:
    config = {
        "root_max_lines": DEFAULT_LAYOUT_CONFIG["root_max_lines"],
        "module_max_lines": DEFAULT_LAYOUT_CONFIG["module_max_lines"],
        "exceptions": dict(DEFAULT_LAYOUT_CONFIG["exceptions"]),
    }
    if path_arg is None:
        return config
    path = Path(path_arg)
    if not path.is_file():
        raise VerifierError(f"missing layout config: {path}")
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except UnicodeDecodeError as exc:
        raise VerifierError(
            f"malformed layout config JSON in {path}: invalid UTF-8: {exc}"
        ) from exc
    except json.JSONDecodeError as exc:
        raise VerifierError(
            f"malformed layout config JSON in {path}: {exc}"
        ) from exc
    except OSError as exc:
        raise VerifierError(f"cannot read layout config {path}: {exc}") from exc
    if not isinstance(doc, dict):
        raise VerifierError(
            "malformed layout config: top level must be a JSON object"
        )
    allowed = {"root_max_lines", "module_max_lines", "exceptions", "allowlist"}
    unknown = sorted(set(doc) - allowed)
    if unknown:
        raise VerifierError(
            f"malformed layout config: unknown fields {unknown}"
        )
    for key in ("root_max_lines", "module_max_lines"):
        if key in doc:
            config[key] = _positive_config_int(doc[key], key)
    for key in ("exceptions", "allowlist"):
        if key not in doc:
            continue
        value = doc[key]
        if not isinstance(value, dict):
            raise VerifierError(
                f"malformed layout config: {key} must be an object mapping paths to line budgets"
            )
        for raw_path, raw_limit in value.items():
            rel = _normalize_exception_path(raw_path, key)
            limit = _positive_config_int(raw_limit, f"{key}[{rel}]")
            config["exceptions"][rel] = limit
    return config


def _classify_layout_root(root: Path, violations: list[dict]) -> Path | None:
    root_path = root / LAYOUT_ROOT_REL
    try:
        st = os.lstat(root_path)
    except FileNotFoundError:
        violations.append(
            _layout_violation(
                "missing_root",
                LAYOUT_ROOT_REL,
                f"missing root module file: {LAYOUT_ROOT_REL}",
            )
        )
        return None
    except OSError as exc:
        raise VerifierError(f"cannot inspect {root_path}: {exc}") from exc
    if stat.S_ISLNK(st.st_mode):
        violations.append(
            _layout_violation(
                "symlink",
                LAYOUT_ROOT_REL,
                f"symlink is not followed: {LAYOUT_ROOT_REL}",
            )
        )
        return None
    if not stat.S_ISREG(st.st_mode):
        violations.append(
            _layout_violation(
                "missing_root",
                LAYOUT_ROOT_REL,
                f"root module path is not a regular file: {LAYOUT_ROOT_REL}",
            )
        )
        return None
    return root_path


def _walk_ladybug_children(root: Path, violations: list[dict]) -> list[Path]:
    child_dir = root / LAYOUT_CHILD_DIR_REL
    children: list[Path] = []
    try:
        st = os.lstat(child_dir)
    except FileNotFoundError:
        return children
    except OSError as exc:
        raise VerifierError(f"cannot inspect {child_dir}: {exc}") from exc
    if stat.S_ISLNK(st.st_mode):
        violations.append(
            _layout_violation(
                "symlink",
                LAYOUT_CHILD_DIR_REL,
                f"symlink directory is not followed: {LAYOUT_CHILD_DIR_REL}",
            )
        )
        return children
    if not stat.S_ISDIR(st.st_mode):
        violations.append(
            _layout_violation(
                "invalid_module_dir",
                LAYOUT_CHILD_DIR_REL,
                f"module child path is not a directory: {LAYOUT_CHILD_DIR_REL}",
            )
        )
        return children

    def visit(dir_path: Path) -> None:
        try:
            with os.scandir(dir_path) as entries:
                ordered = sorted(entries, key=lambda entry: entry.name)
        except OSError as exc:
            raise VerifierError(f"cannot scan {dir_path}: {exc}") from exc
        for entry in ordered:
            path = Path(entry.path)
            rel = path.relative_to(root).as_posix()
            if entry.is_symlink():
                violations.append(
                    _layout_violation(
                        "symlink", rel, f"symlink is not followed: {rel}"
                    )
                )
                continue
            if entry.is_dir(follow_symlinks=False):
                visit(path)
                continue
            if entry.is_file(follow_symlinks=False) and entry.name.endswith(
                ".rs"
            ):
                children.append(path)

    visit(child_dir)
    children.sort(key=lambda path: path.relative_to(root).as_posix())
    return children


def _read_layout_file(
    root: Path, path: Path
) -> tuple[dict, list[Token]]:
    rel = path.relative_to(root).as_posix()
    try:
        raw = path.read_bytes()
    except OSError as exc:
        raise VerifierError(f"cannot read {rel}: {exc}") from exc
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise VerifierError(f"cannot decode {path} as UTF-8: {exc}") from exc
    tokens = tokenize(text)
    entry = {
        "path": rel,
        "lines": len(text.splitlines()),
        "bytes": len(raw),
    }
    return entry, tokens


def _collect_mod_declarations(
    tokens: list[Token], start: int, end: int, module_dir: str
) -> list[str]:
    targets: list[str] = []
    i = start
    while i < end:
        text = tokens[i].text
        if (
            text == "mod"
            and i + 1 < end
            and tokens[i + 1].kind == "ident"
        ):
            name = _normalized_ident_text(tokens[i + 1].text)
            if i + 2 < end and tokens[i + 2].text == ";":
                base = f"{module_dir}/{name}" if module_dir else name
                targets.append(f"{base}.rs")
                targets.append(f"{base}/mod.rs")
                i += 3
                continue
            if i + 2 < end and tokens[i + 2].text == "{":
                close = match_delim(tokens, i + 2)
                inline_dir = f"{module_dir}/{name}" if module_dir else name
                targets.extend(
                    _collect_mod_declarations(
                        tokens, i + 3, close - 1, inline_dir
                    )
                )
                i = close
                continue
        if text in ("{", "(", "["):
            i = match_delim(tokens, i)
            continue
        i += 1
    return targets


def _module_dir_for_file(rel: str) -> str:
    parts = rel.split("/")
    filename = parts[-1]
    parent = "/".join(parts[:-1])
    if filename == "mod.rs":
        return parent
    stem = filename[:-3] if filename.endswith(".rs") else filename
    return f"{parent}/{stem}" if parent else stem


def _reachable_layout_files(
    root_rel: str,
    child_rels: set[str],
    tokens_by_rel: dict[str, list[Token]],
) -> set[str]:
    reachable: set[str] = set()
    queue = [root_rel] if root_rel in tokens_by_rel else []
    while queue:
        rel = queue.pop(0)
        if rel in reachable:
            continue
        reachable.add(rel)
        tokens = tokens_by_rel[rel]
        module_dir = _module_dir_for_file(rel)
        for target in _collect_mod_declarations(
            tokens, 0, len(tokens), module_dir
        ):
            if target in child_rels and target not in reachable:
                queue.append(target)
    return reachable


def _normalized_ident_text(text: str) -> str:
    return text[2:] if text.startswith("r#") else text


LOCATION_DEPENDENT_MACROS = (
    "include",
    "include_str",
    "include_bytes",
    "file",
    "module_path",
    "line",
    "column",
)


def _find_location_macro_invocations(tokens: list[Token]) -> list[tuple[int, str]]:
    found: list[tuple[int, str]] = []
    for idx in range(len(tokens) - 2):
        tok = tokens[idx]
        if tok.kind != "ident":
            continue
        name = _normalized_ident_text(tok.text)
        if name not in LOCATION_DEPENDENT_MACROS:
            continue
        nxt = tokens[idx + 1]
        delim = tokens[idx + 2]
        if nxt.text == "!" and delim.text in ("(", "[", "{"):
            found.append((tok.line, name))
    return found


def _find_include_macros(tokens: list[Token]) -> list[int]:
    return [line for line, _name in _find_location_macro_invocations(tokens)]


def _tokens_mention_path(tokens: list[Token], start: int, end: int) -> bool:
    return any(
        tok.kind == "ident" and _normalized_ident_text(tok.text) == "path"
        for tok in tokens[start:end]
    )


def _cfg_attr_emits_path(tokens: list[Token], start: int, end: int) -> bool:
    if start >= end or tokens[start].text != "(":
        return _tokens_mention_path(tokens, start, end)
    inner_start = start + 1
    inner_end = end - 1
    if inner_end <= inner_start:
        return False
    first_comma = None
    i = inner_start
    while i < inner_end:
        text = tokens[i].text
        if text in ("(", "[", "{"):
            i = match_delim(tokens, i)
            continue
        if text == ",":
            first_comma = i
            break
        i += 1
    if first_comma is None:
        return _tokens_mention_path(tokens, inner_start, inner_end)
    pos = first_comma + 1
    while pos < inner_end:
        item_end = pos
        while item_end < inner_end:
            text = tokens[item_end].text
            if text in ("(", "[", "{"):
                item_end = match_delim(tokens, item_end)
                continue
            if text == ",":
                break
            item_end += 1
        if pos < item_end:
            tok = tokens[pos]
            if tok.kind != "ident":
                if _tokens_mention_path(tokens, pos, item_end):
                    return True
            else:
                name = _normalized_ident_text(tok.text)
                if pos + 1 < item_end and tokens[pos + 1].text == "::":
                    if _tokens_mention_path(tokens, pos, item_end):
                        seg_end = pos + 1
                        while (
                            seg_end + 1 < item_end
                            and tokens[seg_end].text == "::"
                            and tokens[seg_end + 1].kind == "ident"
                        ):
                            seg_end += 2
                        after_seg = seg_end
                        if (
                            after_seg < item_end
                            and tokens[after_seg].text in ("(", "[", "{")
                        ):
                            after_seg = match_delim(tokens, after_seg)
                        elif after_seg < item_end and tokens[after_seg].text == "=":
                            after_seg += 1
                            if after_seg < item_end and tokens[after_seg].text in (
                                "(",
                                "[",
                                "{",
                            ):
                                after_seg = match_delim(tokens, after_seg)
                            elif after_seg < item_end:
                                after_seg += 1
                        if after_seg < item_end:
                            return True
                elif name == "path":
                    return True
                elif name == "cfg_attr":
                    if pos + 1 < item_end and tokens[pos + 1].text == "(":
                        close = match_delim(tokens, pos + 1)
                        if close > item_end:
                            return True
                        if _cfg_attr_emits_path(tokens, pos + 1, close):
                            return True
                        if close < item_end and _tokens_mention_path(
                            tokens, close, item_end
                        ):
                            return True
                    elif _tokens_mention_path(tokens, pos + 1, item_end):
                        return True
                else:
                    after = pos + 1
                    if after < item_end and tokens[after].text in ("(", "[", "{"):
                        after = match_delim(tokens, after)
                    elif after < item_end and tokens[after].text == "=":
                        after += 1
                        if after < item_end and tokens[after].text in ("(", "[", "{"):
                            after = match_delim(tokens, after)
                        elif after < item_end:
                            after += 1
                    if after < item_end and _tokens_mention_path(
                        tokens, after, item_end
                    ):
                        return True
        pos = item_end + 1
    return False


def _is_path_attribute(attr_tokens: list[Token]) -> bool:
    if len(attr_tokens) < 4 or attr_tokens[0].text != "#":
        return False
    path_idx = 3 if attr_tokens[1].text == "!" else 2
    if path_idx >= len(attr_tokens) - 1 or attr_tokens[path_idx - 1].text != "[":
        return False
    tok = attr_tokens[path_idx]
    if tok.kind != "ident":
        return False
    if path_idx + 1 < len(attr_tokens) - 1 and attr_tokens[path_idx + 1].text == "::":
        return False
    name = _normalized_ident_text(tok.text)
    if name == "path":
        return True
    if name == "cfg_attr":
        return _cfg_attr_emits_path(attr_tokens, path_idx + 1, len(attr_tokens) - 1)
    return False


def _find_path_attributes(tokens: list[Token]) -> list[int]:
    lines: list[int] = []
    i = 0
    n = len(tokens)
    while i < n:
        if tokens[i].text == "#":
            bracket_idx = i + 1
            if bracket_idx < n and tokens[bracket_idx].text == "!":
                bracket_idx += 1
            if bracket_idx < n and tokens[bracket_idx].text == "[":
                close = match_delim(tokens, bracket_idx)
                if _is_path_attribute(tokens[i:close]):
                    lines.append(tokens[i].line)
                i = close
                continue
        i += 1
    return lines


def _layout_ancestor_symlink(
    root: Path, violations: list[dict]
) -> bool:
    cur = root
    parts = ("src", "store")
    for idx, part in enumerate(parts):
        cur = cur / part
        rel = "/".join(parts[: idx + 1])
        try:
            st = os.lstat(cur)
        except (FileNotFoundError, NotADirectoryError):
            return False
        except OSError as exc:
            raise VerifierError(f"cannot inspect {cur}: {exc}") from exc
        if stat.S_ISLNK(st.st_mode):
            violations.append(
                _layout_violation(
                    "symlink",
                    rel,
                    f"symlink is not followed: {rel}",
                )
            )
            return True
        if idx < len(parts) - 1 and not stat.S_ISDIR(st.st_mode):
            return False
    return False


def scan_layout(root_arg: str, config: dict, enforce: bool) -> dict:
    root = Path(root_arg)
    if not root.exists():
        raise VerifierError(f"missing root directory: {root}")
    if root.is_symlink():
        raise VerifierError(f"symlink is not followed: {root}")
    if not root.is_dir():
        raise VerifierError(f"root is not a directory: {root}")
    violations: list[dict] = []
    if _layout_ancestor_symlink(root, violations):
        root_path = None
        children: list[Path] = []
    else:
        root_path = _classify_layout_root(root, violations)
        children = _walk_ladybug_children(root, violations)
    scanned_paths = ([root_path] if root_path is not None else []) + children
    scanned_paths.sort(key=lambda path: path.relative_to(root).as_posix())
    files: list[dict] = []
    tokens_by_rel: dict[str, list[Token]] = {}
    for path in scanned_paths:
        entry, tokens = _read_layout_file(root, path)
        files.append(entry)
        tokens_by_rel[entry["path"]] = tokens
    child_rels = {path.relative_to(root).as_posix() for path in children}
    reachable: set[str] = set()
    if root_path is not None:
        reachable = _reachable_layout_files(
            LAYOUT_ROOT_REL, child_rels, tokens_by_rel
        )
    for rel in sorted(child_rels):
        if rel not in reachable:
            violations.append(
                _layout_violation(
                    "orphan_file",
                    rel,
                    f"child module file is not declared from the module tree: {rel}",
                )
            )
    by_path = {entry["path"]: entry for entry in files}
    if root_path is not None:
        if not any(
            tok.kind not in ("doc", "doc_inner")
            for tok in tokens_by_rel[LAYOUT_ROOT_REL]
        ):
            violations.append(
                _layout_violation(
                    "empty_root",
                    LAYOUT_ROOT_REL,
                    f"{LAYOUT_ROOT_REL} is empty or comment-only",
                )
            )
        lines = by_path[LAYOUT_ROOT_REL]["lines"]
        root_max = config["root_max_lines"]
        if lines > root_max:
            violations.append(
                _layout_violation(
                    "oversize_root",
                    LAYOUT_ROOT_REL,
                    f"{LAYOUT_ROOT_REL} has {lines} lines (budget {root_max})",
                )
            )
    exceptions = config["exceptions"]
    for rel in sorted(child_rels):
        lines = by_path[rel]["lines"]
        if rel in exceptions:
            module_max = exceptions[rel]
            if lines > module_max:
                violations.append(
                    _layout_violation(
                        "oversize_module",
                        rel,
                        f"{rel} has {lines} lines (allowlisted exception budget {module_max})",
                    )
                )
        else:
            module_max = config["module_max_lines"]
            if lines > module_max:
                violations.append(
                    _layout_violation(
                        "oversize_module",
                        rel,
                        f"{rel} has {lines} lines (budget {module_max})",
                    )
                )
    for entry in files:
        rel = entry["path"]
        if rel == f"{LAYOUT_CHILD_DIR_REL}/mod.rs":
            violations.append(
                _layout_violation(
                    "mod_rs",
                    rel,
                    f"{rel} is forbidden; the module root is {LAYOUT_ROOT_REL}",
                )
            )
        for line, name in _find_location_macro_invocations(tokens_by_rel[rel]):
            violations.append(
                _layout_violation(
                    "include_macro",
                    rel,
                    f"{name}! macro invocation at line {line} is forbidden",
                )
            )
        for line in _find_path_attributes(tokens_by_rel[rel]):
            violations.append(
                _layout_violation(
                    "path_attribute",
                    rel,
                    f"#[path] attribute at line {line} is forbidden",
                )
            )
    violations.sort(
        key=lambda item: (item["rule"], item["path"], item["message"])
    )
    by_rule = {rule: 0 for rule in LAYOUT_RULES}
    for violation in violations:
        by_rule[violation["rule"]] += 1
    files.sort(key=lambda entry: entry["path"])
    return {
        "schema_version": 1,
        "mode": "enforce" if enforce else "report",
        "root": str(root),
        "files": files,
        "violations": violations,
        "counts": {
            "files": len(files),
            "violations": len(violations),
            "by_rule": by_rule,
        },
    }


def write_layout_report(doc: dict, out_arg: str | None) -> None:
    payload = json.dumps(doc, indent=2) + "\n"
    if out_arg is not None:
        out = Path(out_arg)
        try:
            if out.parent and not out.parent.exists():
                out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(payload, encoding="utf-8")
        except OSError as exc:
            raise VerifierError(
                f"cannot write layout report {out}: {exc}"
            ) from exc
    sys.stdout.write(payload)


def cmd_inventory(args: argparse.Namespace) -> int:
    items = scan_root(args.root)
    write_manifest(items, args.out)
    return 0


def cmd_verify(args: argparse.Namespace) -> int:
    base_items = load_base_manifest(args.base)
    renames = load_move_map(args.move_map)
    approved_delta = (
        load_approved_delta(args.approved_delta)
        if args.approved_delta is not None
        else None
    )
    failures = verify_tree(base_items, args.root, renames, approved_delta)
    if failures:
        for line in failures:
            print(f"error: {line}", file=sys.stderr)
        return 1
    return 0


def cmd_layout(args: argparse.Namespace) -> int:
    config = load_layout_config(args.config)
    doc = scan_layout(args.root, config, args.enforce)
    write_layout_report(doc, args.out)
    if args.enforce and doc["violations"]:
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
    ver.add_argument(
        "--approved-delta",
        default=None,
        help="optional exact-hash approved additions/changes delta JSON",
    )
    ver.set_defaults(func=cmd_verify)
    lay = subparsers.add_parser(
        "layout", help="report ladybug store layout budget and hygiene violations"
    )
    lay.add_argument("--root", required=True, help="repository root")
    lay.add_argument("--out", default=None, help="optional output JSON path")
    lay.add_argument("--config", default=None, help="optional layout config JSON")
    lay.add_argument(
        "--enforce",
        action="store_true",
        help="exit 1 when any layout violation is present",
    )
    lay.set_defaults(func=cmd_layout)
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
