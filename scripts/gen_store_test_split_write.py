#!/usr/bin/env python3
"""The `write` half of scripts/gen-store-test-split.py (spec item 4.5).

`gen-store-test-split.py write` splits the three large Rust test modules of the
ladybug store into area folders, in the order 4.5 fixes: emit the area files,
the area module files, `common/`, the support files and the `mod` lines; delete
the two extra sources and their root `mod` lines; run `rustfmt --edition 2021`
on every generated or edited file; then write the rename map, the registry
rewrite, the supersets file, the areas file and the index.

The split is planned and rendered in memory, formatted in a staged tree, and
only then copied into the repository, so a refusal leaves the tree untouched.
Two runs on the same base are byte-identical.

Item text is copied, never edited except where the move forces it:

* a test or helper leaving an inline `mod` is de-indented;
* a `super::NAME` path becomes the bare `NAME`, which the `use super::*` chain
  from `tests.rs` resolves (the path now sits two or three levels deeper);
* an item placed in `common/`, in a support file or in an area module file gets
  `pub(in crate::store::ladybug::tests)`; the wire back to the sibling modules
  outside `tests/` is `tests.rs`'s `pub(crate) use ...::{...}`.

Standard library only; nothing here runs cargo.
"""
from __future__ import annotations

import json
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

TESTS_DIR = "src/store/ladybug/tests"
MODULE_ROOT_REL = f"{TESTS_DIR}.rs"
STORE_ROOT_REL = "src/store/ladybug.rs"
VIS = "pub(in crate::store::ladybug::tests)"
LINE_LIMIT = 2000
BYTE_LIMIT = 120_000
SMALL_HELPER_LINES = 100
CHUNK_LINES = 1200
RENAME_MAP_REL = "docs/superpowers/plans/2026-12-20-ladybug-test-rename-map.json"
SUPERSETS_REL = "docs/superpowers/plans/2026-12-25-ladybug-m51-suite-supersets.json"
REGISTRY_REL = "eval/registry.json"
INDEX_REL = "docs/features-api/store-index.md"

# Items `tests.rs` must hand on to the four sibling modules that import them
# from `super::tests` (plan section 5, "Rules for the move").
REEXPORTED_HELPERS = (
    "RETENTION_ENV_LOCK",
    "WAL_ENV_LOCK",
    "allow_unverified_wal_recovery",
    "plant_corrupted_uncheckpointed_wal",
    "restore_model_env",
    "restore_wal_env",
    "without_model_env",
)

# The three locks keep one definition each, in `common/` (plan section 5).
FORCED_COMMON = ("CAP_ENV_LOCK", "RETENTION_ENV_LOCK", "WAL_ENV_LOCK")

DECL_KINDS = frozenset(
    {"const", "enum", "fn", "static", "struct", "trait", "type", "union"}
)
IMPL_METHOD_KEYWORDS = frozenset(
    {"async", "const", "default", "extern", "fn", "static", "type", "unsafe"}
)
# Options whose `=` form carries a value, for rebuilding a registry command.
VALUE_OPTIONS = frozenset(
    {
        "--bin",
        "--test",
        "--package",
        "--profile",
        "--target",
        "--features",
        "--jobs",
        "--manifest-path",
        "--config",
        "--message-format",
        "--target-dir",
        "--exclude",
        "--skip",
        "--test-threads",
    }
)


class Refusal(Exception):
    """A step cannot run: the tree is left as it was."""

    def __init__(self, message: str, code: int = 1) -> None:
        super().__init__(message)
        self.code = code


_MATCH_DELIM = None


def _install_parser(parser) -> None:
    global _MATCH_DELIM
    _MATCH_DELIM = parser.match_delim


def _match_delim(tokens, idx: int) -> int:
    """Index of the closing delimiter that matches `tokens[idx]`."""
    if _MATCH_DELIM is None:
        raise Refusal("internal error: the parser's delimiter matcher is missing")
    return _MATCH_DELIM(tokens, idx)


# ---------------------------------------------------------------------------
# Item models
# ---------------------------------------------------------------------------


class Item:
    """One top-level item of a source file, with the text the move copies."""

    __slots__ = (
        "key",
        "kind",
        "module",
        "file",
        "line",
        "name",
        "full_path",
        "is_test",
        "start",
        "end",
        "text",
        "tokens",
        "indent",
        "refs",
        "target",
    )

    def __init__(self, **fields) -> None:
        for slot in self.__slots__:
            setattr(self, slot, fields.get(slot))

    def lines(self) -> int:
        return self.text.count("\n") + 1


# `{NAME}` and `{NAME:spec}` capture a name from scope; `{{` is a literal brace.
_CAPTURE_RE = re.compile(r"(?<!\{)(?:\{\{)*\{([A-Za-z_]\w*)(?=[:}])")


def _captured_names(tokens) -> set[str]:
    """Names a format string captures, which no identifier token shows."""
    return {
        name
        for tok in tokens
        if tok.kind == "string"
        for name in _CAPTURE_RE.findall(tok.text)
    }


def _split_sources(gen, info) -> list[str]:
    """The files this milestone splits: the module root and every source with a test.

    A sibling root module that holds only helpers is indexed by the areas file
    and folds in Phase T, so it stays where it is.
    """
    sources = []
    for rel in sorted(info["source_files"]):
        if rel == info["module_root"]:
            sources.append(rel)
            continue
        if any(
            raw["file"] == rel
            and raw["kind"] == "fn"
            and gen._has_test_attr(info["tokens_by_key"][raw["key"]])
            for raw in info["items"]
        ):
            sources.append(rel)
    return sources


def _collect_items(gen, info, root: Path) -> list[Item]:
    """Every source item with its copied text, in file then source order."""
    sources = _split_sources(gen, info)
    texts = {rel: (root / rel).read_text(encoding="utf-8") for rel in sources}
    by_file: dict[str, list[dict]] = {}
    for raw in info["items"]:
        by_file.setdefault(raw["file"], []).append(raw)
    items: list[Item] = []
    for rel in sources:
        for raw in by_file.get(rel, []):
            tokens = info["tokens_by_key"][raw["key"]]
            start = tokens[0].start
            end = tokens[-1].end
            line_start = texts[rel].rfind("\n", 0, start) + 1
            prefix = texts[rel][line_start:start]
            indent = len(prefix) if not prefix.strip() else 0
            items.append(
                Item(
                    key=raw["key"],
                    kind=raw["kind"],
                    module=raw["module"],
                    file=rel,
                    line=raw["line"],
                    name=raw["key"].rsplit("::", 1)[-1],
                    full_path=raw["key"][3:] if raw["kind"] == "fn" else raw["key"],
                    is_test=gen._has_test_attr(tokens),
                    start=start,
                    end=end,
                    text=texts[rel][start:end],
                    tokens=tokens,
                    indent=indent,
                    refs={
                        gen._ATTRS.norm_ident(tok.text)
                        for tok in tokens
                        if tok.kind == "ident"
                    }
                    | _captured_names(tokens),
                )
            )
    return items


# ---------------------------------------------------------------------------
# Placement
# ---------------------------------------------------------------------------


def _common_file(rel: str, module_root_rel: str) -> str:
    """The `common/` file an item from *rel* goes to."""
    if rel == module_root_rel:
        return f"{TESTS_DIR}/common.rs"
    stem = rel.rsplit("/", 1)[-1][: -len(".rs")]
    if stem.endswith("_tests"):
        stem = stem[: -len("_tests")]
    if stem.endswith("_tx"):
        stem = stem[: -len("_tx")]
    return f"{TESTS_DIR}/common/{stem}.rs"


def _test_file(info, destination: str) -> str:
    parts = destination.split("/")
    if info["area_shapes"][parts[0]]:
        return f"{TESTS_DIR}/{parts[0]}.rs"
    return f"{TESTS_DIR}/{parts[0]}/{parts[1]}.rs"


def _reach(items: list[Item], table: dict) -> dict[str, set[str]]:
    """The areas that reach each item, directly or through another item."""
    by_name: dict[str, list[Item]] = {}
    for item in items:
        if item.kind in DECL_KINDS:
            by_name.setdefault(item.name, []).append(item)
    reach: dict[str, set[str]] = {item.key: set() for item in items}
    for item in items:
        if item.is_test:
            reach[item.key].add(table["tests"][item.full_path].split("/")[0])
    changed = True
    while changed:
        changed = False
        for item in items:
            areas = reach[item.key]
            if not areas:
                continue
            for name in item.refs:
                for target in by_name.get(name, ()):
                    if target.key == item.key or areas <= reach[target.key]:
                        continue
                    reach[target.key] |= areas
                    changed = True
    return reach


def _place(info, items: list[Item]) -> None:
    """Set each item's destination file.

    A helper used by exactly one area lands in that area's module file when the
    area's helpers fit under 100 lines together and in `<area>/support.rs`
    otherwise; two or more areas reach `common/` (plan section 5, "Rules for
    the move").
    """
    table = info["table"]
    pins = table.get("helpers", {})
    area_shapes = info["area_shapes"]
    reach = _reach(items, table)
    helper_areas: list[tuple[Item, str]] = []
    for item in items:
        if item.is_test:
            item.target = _test_file(info, table["tests"][item.full_path])
            continue
        if item.name in FORCED_COMMON:
            item.target = _common_file(item.file, info["module_root"])
            continue
        pin = pins.get(item.key)
        if pin is not None:
            if pin == "common":
                item.target = _common_file(item.file, info["module_root"])
            elif pin in area_shapes:
                helper_areas.append((item, pin))
            else:
                raise Refusal(f"bad helper pin: {item.key} -> {pin}")
            continue
        areas = reach[item.key]
        if len(areas) != 1:
            item.target = _common_file(item.file, info["module_root"])
            continue
        helper_areas.append((item, next(iter(areas))))

    totals: dict[str, int] = {}
    for item, area in helper_areas:
        totals[area] = totals.get(area, 0) + item.lines()
    for item, area in helper_areas:
        if area_shapes[area] or totals[area] < SMALL_HELPER_LINES:
            item.target = f"{TESTS_DIR}/{area}.rs"
        else:
            item.target = f"{TESTS_DIR}/{area}/support.rs"


# ---------------------------------------------------------------------------
# Text transforms
# ---------------------------------------------------------------------------


def _decl_start(tokens, i: int, end: int) -> int:
    """Index of the first token of the declaration that follows docs/attrs."""
    while i < end:
        tok = tokens[i]
        if tok.kind in ("doc", "doc_inner"):
            i += 1
            continue
        if tok.text == "#" and i + 1 < end:
            if tokens[i + 1].text == "[":
                i = _match_delim(tokens, i + 1)
                continue
            if i + 2 < end and tokens[i + 1].text == "!" and tokens[i + 2].text == "[":
                i = _match_delim(tokens, i + 2)
                continue
        break
    return i


def _apply_edits(text: str, edits: list[tuple[int, int, str]]) -> str:
    for offset, remove, insert in sorted(edits, key=lambda e: e[0], reverse=True):
        text = text[:offset] + insert + text[offset + remove :]
    return text


def _skip_delims(tokens, i: int, end: int) -> int:
    """Step over a bracketed group, or one token; `<` is an operator here."""
    if tokens[i].text in ("(", "[", "{"):
        return _match_delim(tokens, i)
    return i + 1


def _skip_group(tokens, i: int, end: int) -> int:
    """Step over a delimited group, a generic argument list, or one token."""
    if tokens[i].text in ("(", "[", "{"):
        return _match_delim(tokens, i)
    if tokens[i].text == "<" and (i == 0 or tokens[i - 1].text != "->"):
        depth = 0
        while i < end:
            if tokens[i].text == "<":
                depth += 1
            elif tokens[i].text == ">":
                depth -= 1
                if depth == 0:
                    return i + 1
            i += 1
        return i
    return i + 1


def _visibility_edits(tokens, start: int, item: Item, vis: str) -> list[tuple[int, int, str]]:
    """Where `pub(in ...)` goes, if the item needs one at all.

    An item's own `pub(super)` named the old module, so it is widened to the
    `tests` subtree: `common/` and support items are read from another branch of
    that tree, and `tests.rs` re-exports some of them to the sibling modules.
    """
    edits: list[tuple[int, int, str]] = []
    end = len(tokens)
    first = _decl_start(tokens, 0, end)
    if first >= end:
        return edits
    if tokens[first].text == "pub":
        if (
            first + 3 < end
            and tokens[first + 1].text == "("
            and tokens[first + 3].text == ")"
            and tokens[first + 2].text in ("super", "self")
        ):
            edits.append(
                (
                    tokens[first].start - start,
                    tokens[first + 3].end - tokens[first].start,
                    vis,
                )
            )
        return edits
    if item.kind in DECL_KINDS:
        edits.append((tokens[first].start - start, 0, f"{vis} "))
        if item.kind in ("struct", "union"):
            _struct_field_edits(tokens, first, end, start, edits)
        return edits
    if item.kind == "impl" and " for " not in item.key:
        _impl_method_edits(tokens, first, end, start, edits)
    return edits


def _struct_field_edits(tokens, first, end, start, edits) -> None:
    i = first
    while i < end and tokens[i].text not in ("{", "("):
        i = _skip_group(tokens, i, end)
    if i >= end:
        return
    if tokens[i].text == "(":
        # A tuple struct's positional fields need the same reach.
        close = _match_delim(tokens, i)
        j = i + 1
        while j < close - 1:
            k = _decl_start(tokens, j, close - 1)
            if k < close - 1 and tokens[k].text != "pub":
                edits.append((tokens[k].start - start, 0, f"{VIS} "))
            while j < close - 1 and tokens[j].text != ",":
                j = _skip_group(tokens, j, close - 1)
            j += 1
        return
    body_end = _match_delim(tokens, i) - 1
    j = i + 1
    while j < body_end:
        k = _decl_start(tokens, j, body_end)
        if k >= body_end:
            break
        if tokens[k].text != "pub":
            edits.append((tokens[k].start - start, 0, f"{VIS} "))
        while j < body_end and tokens[j].text != ",":
            j = _skip_group(tokens, j, body_end)
        j += 1


def _impl_method_edits(tokens, first, end, start, edits) -> None:
    i = first
    while i < end and tokens[i].text != "{":
        i = _skip_delims(tokens, i, end)
    if i >= end:
        return
    close = _match_delim(tokens, i)
    j = i + 1
    while j < close:
        k = _decl_start(tokens, j, close)
        if k >= close:
            break
        keyword = tokens[k].text
        if keyword in IMPL_METHOD_KEYWORDS:
            edits.append((tokens[k].start - start, 0, f"{VIS} "))
        advanced = False
        while k < close:
            if tokens[k].text == ";":
                j = k + 1
                advanced = True
                break
            if tokens[k].text == "{":
                j = _match_delim(tokens, k)
                advanced = True
                break
            k = _skip_delims(tokens, k, close)
        if not advanced:
            break


def _super_edits(tokens, start: int) -> list[tuple[int, int, str]]:
    """`super::NAME` -> `NAME` for code tokens, which `use super::*` resolves.

    A `super` behind another `::` belongs to a longer path and is left alone;
    string literals are single tokens, so fixture text is never touched.
    """
    edits: list[tuple[int, int, str]] = []
    i = 0
    while i + 2 < len(tokens):
        tok = tokens[i]
        if (
            tok.kind == "ident"
            and tok.text == "super"
            and tokens[i + 1].text == "::"
            and tokens[i + 2].kind == "ident"
            and (i == 0 or tokens[i - 1].text != "::")
        ):
            edits.append((tok.start - start, tokens[i + 2].start - tok.start, ""))
            i += 3
            continue
        i += 1
    return edits


def _de_indent(text: str, indent: int) -> str:
    if indent <= 0:
        return text
    out = []
    for line in text.split("\n"):
        strip = 0
        while strip < indent and strip < len(line) and line[strip] == " ":
            strip += 1
        out.append(line[strip:] if strip == indent else line)
    return "\n".join(out)


def _item_visibility(item: Item) -> str:
    """`pub(crate)` for the names tests.rs re-exports, else the tests subtree.

    A `pub(crate) use` of an item narrower than `pub(crate)` is refused (E0364),
    and the sibling modules are outside `tests/`.
    """
    return "pub(crate)" if item.name in REEXPORTED_HELPERS else VIS


def _render_item(item: Item, visible: bool) -> str:
    edits = _super_edits(item.tokens, item.start)
    if visible:
        edits += _visibility_edits(item.tokens, item.start, item, _item_visibility(item))
    return _de_indent(_apply_edits(item.text, edits), item.indent)


# ---------------------------------------------------------------------------
# Rendering
# ---------------------------------------------------------------------------


def _module_path(rel: str) -> str:
    parts = rel[: -len(".rs")].split("/")
    if parts[:1] == ["src"]:
        parts = parts[1:]
    return "::".join(["crate"] + parts)


def _prefix(name: str) -> str:
    return f"{TESTS_DIR}/{name}"


def _is_prefix_dir_of(rel: str, parent: str) -> bool:
    """Whether *rel* is a direct child file of the directory *parent*."""
    if not rel.startswith(f"{parent}/"):
        return False
    return "/" not in rel[len(parent) + 1 :]


_PLATFORM_RE = re.compile(r"cfg(?:_attr)?\([^\]]*\b(?:unix|windows|target_\w+)\b")


def _split_group(body: str) -> list[str]:
    """The members of a `{..}` use group, nested groups kept whole."""
    parts, depth, current = [], 0, ""
    for char in body:
        depth += {"{": 1, "}": -1}.get(char, 0)
        if char == "," and depth == 0:
            parts.append(current.strip())
            current = ""
        else:
            current += char
    parts.append(current.strip())
    return [part for part in parts if part]


def _drop_imports(rel: str, lines: list[str], unused: set, keep: set) -> list[str]:
    """*lines* without the imports the compiler reported unused in *rel*.

    A compiler run sees one platform, so a name in *keep* (referenced by a file
    with a platform gate) stays. An entry matching no import means the record
    is stale and is refused.
    """
    matched: set[str] = set()
    result = []
    for line in lines:
        # rustfmt writes a one-name group as a plain path, which is what the
        # compiler reports.
        path = re.sub(r"\{(\w+)\}$", r"\1", line[len("use ") : -1].strip())
        if path in unused:
            matched.add(path)
            if path.rsplit("::", 1)[-1] not in keep:
                continue
        elif path.endswith("}"):
            prefix, group = path.split("{", 1)
            members = _split_group(group[:-1])
            matched.update(unused.intersection(members))
            kept = [m for m in members if m not in unused or m in keep]
            if not kept:
                continue
            if kept != members:
                line = f"use {prefix}{{{', '.join(kept)}}};"
        result.append(line)
    stale = sorted(unused - matched)
    if stale:
        raise Refusal(f"unused-import record matches nothing in {rel}: {stale}")
    return result


def _pruned(info, rel: str, header: list[str], body: list[Item]) -> list[str]:
    unused = set(info.get("unused_imports", {}).get(rel, ()))
    if not unused:
        return header
    gated = (item.refs for item in body if _PLATFORM_RE.search(item.text))
    keep: set[str] = set().union(*gated)
    return _drop_imports(rel, header, unused, keep)


def _render(gen, info, items: list[Item]) -> dict[str, str]:
    # `use` lines travel with the module they were written in: a name an inline
    # module imported is no longer in scope once its item sits in a new file,
    # and `use super::*` only covers the parent's names. A relative import says
    # where the name sat, not what it is, so the resolver re-derives those.
    uses_by_module: dict[str, list[str]] = {}
    for item in items:
        if item.kind != "use":
            continue
        line = item.text.strip()
        if line.startswith("use super::") or line.startswith("use self::"):
            continue
        uses_by_module.setdefault(item.module, []).append(line)

    files: dict[str, list[Item]] = {}
    for item in items:
        if item.kind in ("use", "mod"):
            continue
        files.setdefault(item.target, []).append(item)
    area_modules = {_prefix(f"{name}.rs") for name in info["area_shapes"]}
    for rel in area_modules:
        files.setdefault(rel, [])
    files.setdefault(f"{TESTS_DIR}/common.rs", [])
    for rel in list(files):
        if rel.startswith(f"{TESTS_DIR}/common/"):
            files.setdefault(f"{TESTS_DIR}/common.rs", [])

    _chunk_oversized(files)
    _check_name_clashes(files)
    deps = _resolve_imports(items, files)

    rendered: dict[str, str] = {}
    for rel in sorted(files):
        body = files[rel]
        header = ["use super::*;"]
        for item in body:
            for line in uses_by_module.get(item.module, ()):
                if line not in header:
                    header.append(line)
        for target, names in sorted(deps.get(rel, {}).items()):
            header.append(f"use {_module_path(target)}::{{{', '.join(names)}}};")
        header = _pruned(info, rel, header, body)
        chunks = ["\n".join(header)] if header else []
        mods = _child_modules(rel, files, info)
        if mods:
            # A branch of the tree is imported from another branch (`common/`
            # reaching an area's support chunks) and `tests.rs` re-exports a few
            # names to the sibling modules, so no child module is private to its
            # own parent.
            chunks.append(
                "\n".join(f"{VIS} mod {name};" for name in mods)
            )
        if body:
            chunks.append(
                "\n\n".join(_render_item(item, not item.is_test) for item in body)
            )
        rendered[rel] = "\n\n".join(chunks) + "\n"
    rendered[MODULE_ROOT_REL] = _render_module_root(info, items, files)
    return rendered


def _chunk_oversized(files: dict[str, list[Item]]) -> None:
    """Split any generated file over the chunk budget into `<stem>/partN.rs`.

    Source order is kept, so an item keeps the neighbours it had in the source
    file; the parts carry no theme of their own.
    """
    for rel in sorted(files):
        body = files[rel]
        if sum(item.lines() for item in body) <= CHUNK_LINES:
            continue
        chunks: list[list[Item]] = [[]]
        used = 0
        for item in body:
            if chunks[-1] and used + item.lines() > CHUNK_LINES:
                chunks.append([])
                used = 0
            chunks[-1].append(item)
            used += item.lines()
        if len(chunks) == 1:
            continue
        files[rel] = chunks[0]
        for index, chunk in enumerate(chunks[1:], start=2):
            part = f"{rel[: -len('.rs')]}/part{index}.rs"
            for item in chunk:
                item.target = part
            files[part] = chunk


def _child_modules(rel: str, files: dict, info) -> list[str]:
    """The `mod` lines a module file needs so its children stay reachable."""
    if rel == MODULE_ROOT_REL:
        parent = TESTS_DIR
    elif rel.endswith(".rs") and not rel.endswith("/mod.rs"):
        parent = rel[: -len(".rs")]
    else:
        return []
    return sorted(
        path.rsplit("/", 1)[-1][: -len(".rs")]
        for path in files
        if _is_prefix_dir_of(path, parent)
    )


def _render_module_root(info, items: list[Item], files: dict) -> str:
    origin = [item for item in items if item.file == info["module_root"]]
    header = sorted(
        {
            item.text.strip()
            for item in origin
            if item.kind == "use" and item.module == info["module_root"][: -len(".rs")].replace("src/", "").replace("/", "::")
        }
    )
    header.sort(key=lambda line: (line != "use super::*;", line))
    header = _pruned(info, info["module_root"], header, [])
    areas = sorted(
        rel[len(TESTS_DIR) + 1 : -len(".rs")]
        for rel in files
        if _is_prefix_dir_of(rel, TESTS_DIR)
    )
    chunks = ["\n".join(header)]
    if areas:
        chunks.append("\n".join(f"{VIS} mod {name};" for name in areas))
    reexports: dict[str, set[str]] = {}
    for item in items:
        if item.kind == "use" or item.name not in REEXPORTED_HELPERS:
            continue
        reexports.setdefault(_module_path(item.target), set()).add(item.name)
    if reexports:
        chunks.append(
            "\n".join(
                f"pub(crate) use {module}::{{{', '.join(sorted(names))}}};"
                for module, names in sorted(reexports.items())
            )
        )
    return "\n\n".join(chunks) + "\n"


def _check_name_clashes(files: dict[str, list[Item]]) -> None:
    for rel, body in files.items():
        seen: dict[tuple[str, str], Item] = {}
        for item in body:
            if item.kind not in DECL_KINDS:
                continue
            key = (item.kind if item.kind != "fn" else "fn", item.name)
            first = seen.get(key)
            if first is not None:
                raise Refusal(
                    f"name clash in {rel}: {item.name} from {first.file} and {item.file}"
                )
            seen[key] = item


def _resolve_imports(items, files) -> dict[str, dict[str, list[str]]]:
    """For each file, the `use` lines its items need from other files."""
    defs: dict[str, list[Item]] = {}
    for item in items:
        if item.kind in DECL_KINDS:
            defs.setdefault(item.name, []).append(item)
    deps: dict[str, dict[str, set]] = {}
    for rel, body in files.items():
        local = {item.name for item in body if item.kind in DECL_KINDS}
        for item in body:
            for name in item.refs - local:
                candidates = [
                    other
                    for other in defs.get(name, ())
                    if other.key != item.key and other.target != rel
                ]
                if not candidates:
                    continue
                same_origin = [c for c in candidates if c.file == item.file]
                chosen = same_origin or candidates
                deps.setdefault(rel, {}).setdefault(chosen[0].target, set()).add(name)
    return {
        rel: {target: sorted(names) for target, names in targets.items()}
        for rel, targets in deps.items()
    }


# ---------------------------------------------------------------------------
# The module root's siblings in `ladybug.rs`
# ---------------------------------------------------------------------------


def _strip_root_mods(gen, info, root: Path, deleted: list[str]) -> str:
    """`ladybug.rs` without the root `mod` lines of the two deleted sources."""
    text = (root / STORE_ROOT_REL).read_text(encoding="utf-8")
    spans = []
    for raw in info["items"]:
        if raw["file"] != STORE_ROOT_REL or raw["kind"] != "mod":
            continue
        name = raw["key"].rsplit("::", 1)[-1]
        if f"src/store/ladybug/{name}.rs" not in deleted:
            continue
        tokens = info["tokens_by_key"][raw["key"]]
        start, end = tokens[0].start, tokens[-1].end
        line_start = text.rfind("\n", 0, start) + 1
        line_end = text.find("\n", end)
        line_end = len(text) if line_end < 0 else line_end + 1
        if line_start >= 2 and text[line_start - 2 : line_start] == "\n\n":
            line_start -= 1
        spans.append((line_start, line_end))
    for start, end in sorted(spans, reverse=True):
        text = text[:start] + text[end:]
    return text


# ---------------------------------------------------------------------------
# Registry, supersets, rename map
# ---------------------------------------------------------------------------


def _new_name(info, item: Item) -> str:
    parts = info["table"]["tests"][item.full_path].split("/")
    tail = [parts[0]] if info["area_shapes"][parts[0]] else [parts[0], parts[1]]
    return "::".join(["store::ladybug::tests", *tail, item.name])


def _rename_map(gen, info, items: list[Item]) -> dict[str, str]:
    """Every test name in the tree: split tests mapped, the rest unchanged.

    The sibling root modules keep their names until Phase T, and the rename
    check wants one entry per old name, so they carry identity entries.
    """
    moved = {item.full_path: _new_name(info, item) for item in items if item.is_test}
    renames: dict[str, str] = {}
    for raw in info["items"]:
        if raw["kind"] != "fn":
            continue
        if not gen._has_test_attr(info["tokens_by_key"][raw["key"]]):
            continue
        name = raw["key"][3:]
        renames[name] = moved.get(name, name)
    return renames


def _old_new_names(gen, info, renames: dict[str, str]):
    old_names = set()
    for raw in info["items"]:
        if raw["kind"] != "fn":
            continue
        if gen._has_test_attr(info["tokens_by_key"][raw["key"]]):
            old_names.add(raw["key"][3:])
    return sorted(old_names), sorted({renames.get(name, name) for name in old_names})


def _topic_filter(info, destination: str) -> str:
    parts = destination.split("/")
    if info["area_shapes"][parts[0]]:
        return f"store::ladybug::tests::{parts[0]}"
    return f"store::ladybug::tests::{parts[0]}::{parts[1]}"


def _rebuild_command(tokens: list[str], filters: list[str]) -> str:
    """The same command with its positional filter replaced by *filters*."""
    sep = tokens.index("--") if "--" in tokens else len(tokens)
    cargo_side, harness = tokens[:sep], tokens[sep:]
    kept: list[str] = list(cargo_side[:2])
    i = 2
    while i < len(cargo_side):
        tok = cargo_side[i]
        if tok.startswith("-"):
            kept.append(tok)
            if (
                tok.split("=")[0] in VALUE_OPTIONS
                and "=" not in tok
                and i + 1 < len(cargo_side)
            ):
                kept.append(cargo_side[i + 1])
                i += 2
                continue
            i += 1
            continue
        i += 1
    return " ".join(kept + filters + harness)


def _rewrite_registry(gen, root: Path, info, items, renames):
    """(the rewritten registry document, the supersets document)."""
    coverage = gen._ATTRS.load_tool("verify_suite_coverage", "verify-suite-coverage.py")
    old_names, new_names = _old_new_names(gen, info, renames)
    table = info["table"]
    dest_of_new = {_new_name(info, i): table["tests"][i.full_path] for i in items if i.is_test}
    document = json.loads((root / REGISTRY_REL).read_text(encoding="utf-8"))
    supersets: dict[str, dict[str, list[str]]] = {}
    for name, suite in document["suites"].items():
        replaced: list[str] = []
        mapped: set[str] = set()
        selected: set[str] = set()
        for command in suite.get("commands", []):
            try:
                targets_bin, filters, exact, skips = coverage.parse_command(command)
            except coverage.UnusableInput:
                replaced.append(command)
                continue
            if not targets_bin:
                replaced.append(command)
                continue
            targets = {
                renames.get(n, n) for n in coverage.select(old_names, filters, exact, skips)
            }
            mapped |= targets
            if targets <= coverage.select(new_names, filters, exact, skips):
                replaced.append(command)
                selected |= coverage.select(new_names, filters, exact, skips)
                continue
            if exact and len(targets) == 1:
                narrowed = sorted(targets)
                replaced.append(_rebuild_command(command.split(), narrowed))
                selected |= coverage.select(new_names, narrowed, True, skips)
                continue
            destinations = sorted({dest_of_new[n] for n in targets if n in dest_of_new})
            for destination in destinations:
                new_filter = _topic_filter(info, destination)
                replaced.append(_rebuild_command(command.split(), [new_filter]))
                selected |= coverage.select(new_names, [new_filter], False, skips)
        # One replacement per base command keeps the suite's command count from
        # shrinking: the coverage check reports every base command a shorter
        # suite no longer holds verbatim, so a repeat beats a lost command.
        suite["commands"] = replaced
        if "tests" in suite:
            suite["tests"] = [renames.get(n, n) for n in suite["tests"]]
        extra = sorted(selected - mapped)
        if extra:
            supersets[name] = {"tests": extra, "ignored": []}
    return document, {"schema_version": 1, "suites": supersets}


# ---------------------------------------------------------------------------
# Driver
# ---------------------------------------------------------------------------


def run(module, root: Path, script_dir: Path, assignments: str, areas: str, rustfmt: str, unused: str | None = None) -> int:
    _install_parser(module._load_parser(script_dir))
    taken = sorted(
        rel
        for rel in (
            path.relative_to(root).as_posix()
            for path in (root / TESTS_DIR).rglob("*.rs")
        )
    )
    if taken:
        print(f"error: destination exists: {taken[0]}", file=sys.stderr)
        return 1
    code, info = module.analyse(root, script_dir, assignments, areas)
    for err in info["errors"]:
        print(err, file=sys.stderr)
    if code != 0:
        return code

    try:
        info["unused_imports"] = (
            json.loads((root / unused).read_text(encoding="utf-8"))["unused"]
            if unused
            else {}
        )
    except (OSError, ValueError, KeyError) as exc:
        print(f"error: unreadable unused-import record: {exc}", file=sys.stderr)
        return 2

    formatter = shutil.which(rustfmt)
    if formatter is None:
        print(f"error: rustfmt is missing: {rustfmt}", file=sys.stderr)
        return 2

    try:
        return _write(module, root, script_dir, info, areas, formatter)
    except Refusal as exc:
        print(f"error: {exc}", file=sys.stderr)
        return exc.code


def _write(module, root, script_dir, info, areas, formatter) -> int:
    items = _collect_items(module, info, root)
    _place(info, items)
    files = _render(module, info, items)
    absent = sorted(set(info["unused_imports"]) - set(files))
    if absent:
        raise Refusal(f"unused-import record names no generated file: {absent}")
    deleted = sorted(
        rel for rel in _split_sources(module, info) if rel != info["module_root"]
    )
    store_root = _strip_root_mods(module, info, root, deleted)
    renames = _rename_map(module, info, items)

    for rel in sorted(files):
        if rel != MODULE_ROOT_REL and (root / rel).exists():
            raise Refusal(f"destination exists: {rel}")
    for rel in deleted:
        if not (root / rel).is_file():
            raise Refusal(f"source is missing: {rel}")

    touched = sorted(set(files) | {STORE_ROOT_REL})
    stage = Path(tempfile.mkdtemp(prefix="gen-store-write-"))
    try:
        # The stage mirrors the store tree so rustfmt can resolve the module
        # graph from `ladybug.rs`; only the files this run owns are copied back.
        (stage / "src" / "store").mkdir(parents=True, exist_ok=True)
        shutil.copy2(root / STORE_ROOT_REL, stage / STORE_ROOT_REL)
        shutil.copytree(
            root / STORE_ROOT_REL[: -len(".rs")], stage / STORE_ROOT_REL[: -len(".rs")]
        )
        for rel in deleted:
            (stage / rel).unlink(missing_ok=True)
        for rel in sorted(files):
            path = stage / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(files[rel], encoding="utf-8")
        (stage / STORE_ROOT_REL).write_text(store_root, encoding="utf-8")
        _format(stage, touched, formatter)
        formatted = {
            rel: (stage / rel).read_text(encoding="utf-8") for rel in sorted(files)
        }
        store_root = (stage / STORE_ROOT_REL).read_text(encoding="utf-8")
        _check_sizes(stage, touched)
    finally:
        shutil.rmtree(stage, ignore_errors=True)

    for rel in sorted(formatted):
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(formatted[rel], encoding="utf-8")
    (root / STORE_ROOT_REL).write_text(store_root, encoding="utf-8")
    for rel in deleted:
        (root / rel).unlink()

    _write_areas(root, areas, deleted)
    registry, supersets = _rewrite_registry(module, root, info, items, renames)
    _write_json(root / REGISTRY_REL, registry)
    _write_json(
        root / RENAME_MAP_REL,
        {
            "schema_version": 1,
            "base_commit": info["table"].get("pinned_base", ""),
            "renames": renames,
        },
    )
    _write_json(root / SUPERSETS_REL, supersets)

    result = subprocess.run(
        [
            sys.executable,
            "-I",
            str(script_dir / "verify-store-index.py"),
            "index",
            "--root",
            str(root),
            "--areas",
            str(root / areas),
            "--out",
            str(root / INDEX_REL),
        ],
        cwd=str(root),
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        print(result.stdout + result.stderr, file=sys.stderr)
        return 1

    _report(root, formatted, renames)
    return 0


def _format(stage: Path, rels: list[str], formatter: str) -> None:
    result = subprocess.run(
        [formatter, "--edition", "2021", *rels],
        cwd=str(stage),
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        raise Refusal(
            "rustfmt failed: " + (result.stderr.strip() or result.stdout.strip())
        )


def _check_sizes(stage: Path, rels: list[str]) -> None:
    for rel in rels:
        if rel == STORE_ROOT_REL:
            continue  # the root's 2,000 budget is M5.3's, not this split's
        data = (stage / rel).read_bytes()
        if data.count(b"\n") > LINE_LIMIT or len(data) > BYTE_LIMIT:
            raise Refusal(
                f"oversize output: {rel} has {data.count(chr(10).encode())} lines"
                f" and {len(data)} bytes"
            )


def _write_json(path: Path, document) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")


def _write_areas(root: Path, areas_rel: str, deleted: list[str]) -> None:
    """Drop the deleted root test modules from the hand-written areas file.

    The file is edited line by line, not re-serialized, so its layout stays the
    author's and the diff is the two removed names.
    """
    path = root / areas_rel
    text = path.read_text(encoding="utf-8")
    gone = {rel.rsplit("/", 1)[-1][: -len(".rs")] for rel in deleted}
    kept = []
    for line in text.split("\n"):
        stripped = line.strip().rstrip(",")
        if stripped.startswith('"') and stripped[1:-1] in gone:
            continue
        kept.append(line)
    # A removed last element leaves the new last one with a trailing comma.
    for index, line in enumerate(kept):
        if not line.rstrip().endswith(","):
            continue
        following = next(
            (later.strip() for later in kept[index + 1 :] if later.strip()), ""
        )
        if following[:1] in ("]", "}"):
            kept[index] = line.rstrip()[:-1]
    updated = "\n".join(kept)
    document = json.loads(updated)
    if any(name in gone for name in document["root_test_modules"]):
        raise Refusal(f"cannot drop the deleted root test modules from {areas_rel}")
    path.write_text(updated, encoding="utf-8")


def _report(root: Path, files: dict[str, str], renames) -> None:
    test_files = [rel for rel in files if rel != MODULE_ROOT_REL]
    common = [rel for rel in test_files if "/common" in rel or rel.endswith("/common.rs")]
    support = [rel for rel in test_files if rel.endswith("/support.rs")]
    modules = [
        rel
        for rel in test_files
        if _is_prefix_dir_of(rel, TESTS_DIR) and not rel.endswith("/common.rs")
    ]
    largest = max((root / rel).read_bytes().count(b"\n") for rel in files)
    biggest = max(files, key=lambda rel: (root / rel).read_bytes().count(b"\n"))
    print(
        f"write: {len(test_files)} test files, {len(modules)} area modules, "
        f"{len(common)} common files, {len(support)} support files, "
        f"{len(renames)} renames"
    )
    print(f"write: largest {biggest} {largest} lines")
