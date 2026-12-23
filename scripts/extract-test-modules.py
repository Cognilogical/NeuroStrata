#!/usr/bin/env python3
"""Mechanically move inline top-level modules of src/store/ladybug.rs into
direct child files src/store/ladybug/<name>.rs (issue #876, M1).

The move is textual and loss-free: the attributes and doc comments above a
module stay on the root declaration, which becomes ``mod <name>;`` (keeping
``pub(crate)`` if it was there). The body lines move verbatim, so string
literals are byte-identical. Run ``cargo fmt`` afterwards to re-indent.

Module spans come from the verifier's own tokenizer, so braces inside strings,
raw strings, chars and comments (including fixtures that contain ``mod x {``
text) never confuse it.

Default is a dry run. Use ``--apply`` to write.
"""
from __future__ import annotations

import argparse
import importlib.util
import sys
from pathlib import Path

ROOT_REL = Path("src/store/ladybug.rs")


def _load_verifier():
    path = Path(__file__).with_name("verify-store-split.py")
    spec = importlib.util.spec_from_file_location("verify_store_split", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules["verify_store_split"] = module
    spec.loader.exec_module(module)
    return module


def find_modules(src: str, names: set[str]):
    """Return {name: (first_line, mod_line, close_line, vis)} for depth-0 mods.

    Lines are 1-based. ``first_line`` is the first attribute/doc line above.
    """
    vs = _load_verifier()
    tokens = vs.tokenize(src)
    lines = src.split("\n")
    found: dict[str, tuple[int, int, int, str]] = {}
    depth = 0
    for idx, tok in enumerate(tokens):
        if tok.kind == "punct" and tok.text in ("(", "[", "{"):
            depth += 1
            continue
        if tok.kind == "punct" and tok.text in (")", "]", "}"):
            depth -= 1
            continue
        if depth != 0 or tok.text != "mod" or idx + 2 >= len(tokens):
            continue
        name, brace = tokens[idx + 1], tokens[idx + 2]
        if name.text not in names or brace.text != "{":
            continue
        close_idx = vs.match_delim(tokens, idx + 2) - 1  # returns the exclusive end
        if tokens[close_idx].text != "}":
            raise SystemExit(f"module {name.text}: unbalanced close")
        mod_line, close_line = tok.line, tokens[close_idx].line
        vis = "pub(crate) " if (
            idx > 0
            and tokens[idx - 1].text == ")"
            and lines[mod_line - 1].lstrip().startswith("pub(crate) mod ")
        ) else ""
        text = lines[mod_line - 1]
        if text != f"{vis}mod {name.text} {{":
            raise SystemExit(f"unexpected declaration line {mod_line}: {text!r}")
        if lines[close_line - 1] != "}":
            raise SystemExit(f"unexpected closing line {close_line}: {lines[close_line - 1]!r}")
        first = mod_line
        while first > 1 and lines[first - 2].startswith(("#[", "///", "//")):
            first -= 1
        if name.text in found:
            raise SystemExit(f"duplicate top-level module {name.text}")
        found[name.text] = (first, mod_line, close_line, vis)
    return found


def plan(root: Path, names: list[str]):
    raw = (root / ROOT_REL).read_bytes()
    if b"\r" in raw:
        # The move must keep string literals byte-identical, which a newline
        # rewrite would not; refuse rather than normalise silently.
        raise SystemExit(f"{ROOT_REL}: CRLF line endings are not supported")
    src = raw.decode("utf-8")
    try:
        found = find_modules(src, set(names))
    except Exception as exc:  # the verifier tokenizer raises VerifierError
        if isinstance(exc, SystemExit):
            raise
        raise SystemExit(f"cannot parse {ROOT_REL}: {exc}") from exc
    missing = [n for n in names if n not in found]
    if missing:
        raise SystemExit(f"modules not found at top level: {missing}")
    return src, found


def apply(root: Path, names: list[str]) -> list[tuple[str, int]]:
    src, found = plan(root, names)
    lines = src.split("\n")
    child_dir = root / "src/store/ladybug"
    for name in names:
        if (child_dir / f"{name}.rs").exists():
            raise SystemExit(f"{child_dir / (name + '.rs')} already exists")
    out_files: list[tuple[str, int]] = []
    # Edit bottom-up so earlier line numbers stay valid.
    for name in sorted(names, key=lambda n: -found[n][1]):
        first, mod_line, close_line, vis = found[name]
        body = lines[mod_line : close_line - 1]
        while body and not body[0].strip():
            body.pop(0)  # rustfmt rejects a leading blank line
        while body and not body[-1].strip():
            body.pop()
        child_dir.mkdir(parents=True, exist_ok=True)
        (child_dir / f"{name}.rs").write_text(
            "\n".join(body) + "\n", encoding="utf-8", newline="\n"
        )
        lines[mod_line - 1 : close_line] = [f"{vis}mod {name};"]
        out_files.append((name, len(body)))
    (root / ROOT_REL).write_text("\n".join(lines), encoding="utf-8", newline="\n")
    return out_files


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--root", default=".")
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("modules", nargs="+")
    args = parser.parse_args(argv)
    root = Path(args.root)
    if len(set(args.modules)) != len(args.modules):
        raise SystemExit(f"module named more than once: {args.modules}")
    if not args.apply:
        _, found = plan(root, args.modules)
        for name in args.modules:
            first, mod_line, close_line, vis = found[name]
            print(f"{name}: attrs@{first} mod@{mod_line} close@{close_line} "
                  f"body={close_line - mod_line - 1} lines {vis.strip() or 'private'}")
        return 0
    for name, count in reversed(apply(root, args.modules)):
        print(f"moved {name}: {count} body lines")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
