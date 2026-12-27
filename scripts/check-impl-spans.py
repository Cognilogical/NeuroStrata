#!/usr/bin/env python3
"""Report every top-level `impl` span in the store and fail above a limit.

Spec item 4.7 of docs/superpowers/specs/2026-12-25-ladybug-m5-prep-design.md:
the large `impl LadybugStore` block must stay under 2,000 lines so a later
area file cannot inherit an over-budget block by construction.

    python3 -I scripts/check-impl-spans.py [PATH]

With no PATH it measures the repository's src/store/ladybug.rs and every file
under src/store/ladybug/, resolved from this script's own location, so the
caller's working directory is irrelevant.

Exit 0    every top-level impl span is at most LIMIT lines.
Exit 1    at least one span is longer; each span is printed as
          `<path>:<start>-<end>` and the run ends with a line naming the
          largest span.
Exit 2    the input cannot be measured: an unreadable path, a file with no
          top-level impl, or braces that do not balance. Fails closed on
          purpose: a lexer that breaks may not report a clean bill of health.

Only top-level impl items are measured: an `impl` inside a `mod`, a function
body or a macro token tree is not a top-level span. Braces inside string,
byte string, raw string and char literals and inside line or block comments
are never counted, and the braces of items nested in an impl body only nest
the span, never end it early. A span that never closes raises ValueError
naming its line.
"""

from __future__ import annotations

import sys
from dataclasses import dataclass
from pathlib import Path

LIMIT = 2000

# Keywords that may precede `impl` at the start of an item.
# Tokens that can follow a brace group only inside an impl header.
HEADER_GOES_ON = frozenset({">", ",", "]", "{", "for", "where", "+", "="})
IMPL_MODIFIERS = ("unsafe", "default", "const")


@dataclass
class Span:
    """One top-level impl block. Lines are 1-based and inclusive."""

    start: int
    end: int
    header: str

    @property
    def lines(self) -> int:
        return self.end - self.start + 1


def _scan_char(text: str, quote: int) -> int | None:
    """End index of a char literal opening at `quote`, or None for a lifetime."""
    n = len(text)
    j = quote + 1
    if j >= n:
        return None
    if text[j] == "\\":
        while j < n:
            if text[j] == "\\":
                j += 2
            elif text[j] == "'":
                return j + 1
            else:
                j += 1
        return None
    if text[j].isalpha() or text[j] == "_":
        k = j
        while k < n and (text[k].isalnum() or text[k] == "_"):
            k += 1
        # `'a'` is a char literal; `'a` without a close is a lifetime.
        if k < n and text[k] == "'":
            return k + 1
        return None
    if j + 1 < n and text[j + 1] == "'":
        return j + 2
    return None


def _scan_string(text: str, start: int, quote: int) -> int:
    """End index of a regular string whose opening quote is at `quote`."""
    n = len(text)
    j = quote + 1
    while j < n:
        c = text[j]
        if c == "\\":
            j += 2
        elif c == '"':
            return j + 1
        else:
            j += 1
    return n


def _scan_raw_string(text: str, start: int) -> int | None:
    """End index of a raw string opening at `start`, or None if there is none.

    Handles `r"..."`, `r#"..."#` and any hash count, with the optional `b`
    or `c` prefix (`br#"..."#`, `cr"..."`).
    """
    n = len(text)
    j = start
    if j < n and text[j] in "bc":
        j += 1
    if j >= n or text[j] != "r":
        return None
    j += 1
    hashes = 0
    while j < n and text[j] == "#":
        hashes += 1
        j += 1
    if j >= n or text[j] != '"':
        return None
    j += 1
    while j < n:
        if text[j] == '"':
            k = j + 1
            seen = 0
            while k < n and text[k] == "#":
                seen += 1
                k += 1
            if seen == hashes:
                return k
            j += 1
        else:
            j += 1
    return n


def tokenize(text: str) -> list[tuple[str, int]]:
    """Significant tokens as (text, 1-based line).

    Whitespace, comments and literal contents are dropped, so no brace
    inside them is ever seen. Identifiers and single-character punctuation
    are emitted.
    """
    tokens: list[tuple[str, int]] = []
    i = 0
    line = 1
    n = len(text)
    while i < n:
        c = text[i]
        if c == "\n":
            line += 1
            i += 1
            continue
        if c in " \t\r":
            i += 1
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            j = text.find("\n", i)
            i = n if j == -1 else j
            continue
        if c == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth:
                if text[i] == "\n":
                    line += 1
                    i += 1
                elif text.startswith("/*", i):
                    depth += 1
                    i += 2
                elif text.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        # Literals: raw strings first, then regular strings, then chars.
        raw_end = _scan_raw_string(text, i)
        if raw_end is not None:
            line += text.count("\n", i, raw_end)
            i = raw_end
            continue
        if c == '"' or (c in "bc" and i + 1 < n and text[i + 1] == '"'):
            quote = i + 1 if c in "bc" else i
            end = _scan_string(text, i, quote)
            line += text.count("\n", i, end)
            i = end
            continue
        if c == "'" or (c == "b" and i + 1 < n and text[i + 1] == "'"):
            quote = i + 1 if c == "b" else i
            end = _scan_char(text, quote)
            if end is not None:
                i = end
                continue
            # A lifetime: emit the quote and move on; the ident follows.
            tokens.append(("'", line))
            i = quote + 1
            continue
        if c.isalpha() or c == "_":
            j = i + 1
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            tokens.append((text[i:j], line))
            i = j
            continue
        if c.isdigit():
            j = i + 1
            while j < n and (text[j].isalnum() or text[j] in "._"):
                j += 1
            i = j
            continue
        tokens.append((c, line))
        i += 1
    return tokens


def _header(line_text: str) -> str:
    """The impl line, stripped of whitespace and of a trailing `{` or `{}`."""
    h = line_text.strip()
    if h.endswith("{}"):
        h = h[:-2].rstrip()
    elif h.endswith("{"):
        h = h[:-1].rstrip()
    return h


def impl_spans(text: str) -> list[Span]:
    """Top-level impl spans in source order.

    Raises ValueError naming the line when braces do not balance: an impl
    whose body never closes, a construct left open at end of file, or a
    closing brace with no opener.
    """
    tokens = tokenize(text)
    lines = text.splitlines()
    spans: list[Span] = []
    depth = 0
    paren = 0
    bracket = 0
    at_item_start = True
    open_lines: list[int] = []
    i = 0
    n = len(tokens)
    while i < n:
        tok, line = tokens[i]
        if tok == "{":
            depth += 1
            open_lines.append(line)
            at_item_start = False
            i += 1
            continue
        if tok == "}":
            if depth == 0:
                raise ValueError(
                    f"unbalanced braces: closing brace at line {line} has no opener"
                )
            depth -= 1
            open_lines.pop()
            if depth == 0 and paren == 0 and bracket == 0:
                at_item_start = True
            i += 1
            continue
        if tok == "(":
            paren += 1
            i += 1
            continue
        if tok == ")":
            paren = max(0, paren - 1)
            i += 1
            continue
        if tok == "[":
            bracket += 1
            i += 1
            continue
        if tok == "]":
            bracket = max(0, bracket - 1)
            i += 1
            continue
        if tok == ";" and depth == 0 and paren == 0 and bracket == 0:
            at_item_start = True
            i += 1
            continue
        if at_item_start and depth == 0 and paren == 0 and bracket == 0:
            if tok == "#":
                # An attribute: `#![...]` or `#[...]`. Skip to its close.
                j = i + 1
                if j < n and tokens[j][0] == "!":
                    j += 1
                if j < n and tokens[j][0] == "[":
                    b = 1
                    j += 1
                    while j < n and b:
                        if tokens[j][0] == "[":
                            b += 1
                        elif tokens[j][0] == "]":
                            b -= 1
                        j += 1
                    i = j
                    continue
                at_item_start = False
                i += 1
                continue
            if tok in IMPL_MODIFIERS:
                i += 1
                continue
            if tok == "impl":
                start_line = line
                # Scan for the brace that opens the body. A brace group in
                # the header (a const argument or array length) is followed
                # by more header, which a body never is.
                j = i + 1
                while True:
                    while j < n and tokens[j][0] != "{":
                        if tokens[j][0] == "}":
                            raise ValueError(
                                "unbalanced braces: closing brace at line "
                                f"{tokens[j][1]} has no opener"
                            )
                        j += 1
                    # Find the brace that closes this group.
                    d = 1
                    k = j + 1
                    while k < n and d:
                        if tokens[k][0] == "{":
                            d += 1
                        elif tokens[k][0] == "}":
                            d -= 1
                        k += 1
                    if j >= n or d:
                        raise ValueError(
                            f"unbalanced braces: impl at line {start_line} is never closed"
                        )
                    k -= 1
                    if k + 1 < n and tokens[k + 1][0] in HEADER_GOES_ON:
                        j = k + 1
                        continue
                    close_line = tokens[k][1]
                    break
                header = _header(lines[start_line - 1]) if start_line <= len(lines) else ""
                spans.append(Span(start_line, close_line, header))
                i = k + 1
                at_item_start = True
                continue
            at_item_start = False
            i += 1
            continue
        i += 1
    if depth > 0:
        raise ValueError(
            "unbalanced braces: construct opening at line "
            f"{open_lines[0] if open_lines else '?'} is never closed"
        )
    return spans


def main(argv: list[str]) -> int:
    if len(argv) > 1:
        paths = [Path(argv[1])]
    else:
        root = Path(__file__).resolve().parent.parent / "src" / "store" / "ladybug.rs"
        paths = [root, *sorted(root.with_suffix("").rglob("*.rs"))]
    found = []
    for path in paths:
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeError) as exc:
            print(f"error: cannot read {path}: {exc}", file=sys.stderr)
            return 2
        try:
            found.extend((path, span) for span in impl_spans(text))
        except ValueError as exc:
            print(f"error: {path}: {exc}", file=sys.stderr)
            return 2
    if not found:
        print(f"error: {paths[0]}: no top-level impl found", file=sys.stderr)
        return 2
    for path, span in found:
        print(f"{path}:{span.start}-{span.end}: {span.lines} lines: {span.header}")
    path, largest = max(found, key=lambda pair: pair[1].lines)
    print(
        f"largest: {path}:{largest.start}-{largest.end}: "
        f"{largest.lines} lines: {largest.header}"
    )
    return 1 if any(span.lines > LIMIT for _, span in found) else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
