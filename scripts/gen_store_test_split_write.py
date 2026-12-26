#!/usr/bin/env python3
"""The `write` half of scripts/gen-store-test-split.py (spec item 4.5).

`gen-store-test-split.py write` splits the three large Rust test modules of the
ladybug store into area folders, in the order 4.5 fixes: emit the area files,
the area module files, `common/`, the support files and the `mod` lines; delete
the two extra sources and their root `mod` lines; run `rustfmt --edition 2021`
on every generated or edited file; then write the rename map, the registry
rewrite, the supersets file, the areas file, the index and the move-gate marker
triplet.

The split is planned and rendered in memory, formatted in a staged tree, and
only then copied into the repository, so a refusal leaves the tree untouched.
Two runs on the same base are byte-identical.

Item text is copied, never edited except where the move forces it:

* a test or helper leaving an inline `mod` is de-indented;
* an item placed in `common/`, in a support file or in an area module file gets
  `pub(in crate::store::ladybug::tests)`; a tuple struct's positional fields get
  `pub(crate)`, because the longer visibility makes rustfmt wrap the list and
  add a comma the base item does not carry; the wire back to the sibling
  modules outside `tests/` is `tests.rs`'s `pub(crate) use ...::{...}`.

A body keeps every token it had. A `super::NAME` path in a moved body still
names what it named before, because the parent module of the destination file
gains a `use` for it; the path itself is never rewritten.

Every `mod` line is plain. A private module is visible inside its own subtree
only, so a `use` may only cross a link its file sits inside of: `_check_reach`
refuses any path that does not, and `_place` keeps a name a cross-branch import
needs behind a module every branch can name.

The marker triplet is read off the two trees, never off the plan: the map is
the pairs the scans explain, the delta lists what only one tree holds, and the
visibility file lists the names whose `pub` a match changed. The derived
triplet is checked with the gate's own `verify` before anything is written.

Standard library only; nothing here runs cargo.
"""
from __future__ import annotations

import contextlib
import importlib.util
import io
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
# A generated file above this many lines has to be split by topic, not by count.
FILE_LINE_BUDGET = 1200
# A topic file is named for its concern: a `snake_case` noun, never a number.
TOPIC_NAME = re.compile(r"[a-z][a-z0-9_]*")
RENAME_MAP_REL = "docs/superpowers/plans/2026-12-20-ladybug-test-rename-map.json"
SUPERSETS_REL = "docs/superpowers/plans/2026-12-25-ladybug-m51-suite-supersets.json"
REGISTRY_REL = "eval/registry.json"
INDEX_REL = "docs/features-api/store-index.md"
# The move gate arms on a new `*-move-map.json` and reads its two siblings.
MARKER_STEM = "docs/superpowers/plans/2026-12-25-ladybug-m51-test-split"
MOVE_MAP_REL = f"{MARKER_STEM}-move-map.json"
MOVE_DELTA_REL = f"{MARKER_STEM}-move-delta.json"
MOVE_VISIBILITY_REL = f"{MARKER_STEM}-move-visibility.json"
TUPLE_FIELD_VIS = "pub(crate)"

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


def _topic_file(info, key: str, pin: str) -> str:
    """The `<area>/<topic>.rs` a helper pin names, for helpers too many for one.

    A topic is a `snake_case` noun for the concern, so a numbered name is not a
    topic: `turn/part2` would put the numbered split back under another name.
    """
    area, _, topic = pin.partition("/")
    if area not in info["area_shapes"]:
        raise Refusal(f"bad helper pin: {key} -> {pin}: no such area")
    if info["area_shapes"][area]:
        raise Refusal(
            f"bad helper pin: {key} -> {pin}: {area} is one file and holds no topic"
        )
    if TOPIC_NAME.fullmatch(topic) is None or topic[-1].isdigit():
        raise Refusal(f"bad helper pin: {key} -> {pin}: {topic} is not a topic name")
    return f"{TESTS_DIR}/{area}/{topic}.rs"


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

    def propagate() -> bool:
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
        return changed

    def adopt() -> bool:
        """Give an unreached item the areas of what it names.

        A test always carries the area its row names, so only a helper, an
        `impl` or a type behind one is placed this way. It lands beside the code
        it names instead of in `common/`, where the name it calls could sit
        behind a private module its new parent cannot import through.
        """
        changed = False
        for item in items:
            if reach[item.key]:
                continue
            adopted: set[str] = set()
            for name in item.refs:
                for target in by_name.get(name, ()):
                    if target.key != item.key:
                        adopted |= reach[target.key]
            if adopted:
                reach[item.key] = adopted
                changed = True
        return changed

    while propagate() or adopt():
        pass
    return reach


def _place(info, items: list[Item]) -> None:
    """Set each item's destination file.

    A helper used by exactly one area lands in that area's file when the area is
    one file, and in `<area>/support.rs` when it has a folder, whose `<area>.rs`
    holds only `mod` and `use` lines; two or more areas reach `common/` (plan section 5, "Rules for
    the move"). A lock and the helpers `tests.rs` re-exports to the sibling
    modules go to `common/`: that re-export is written at the top of `tests`,
    so the name has to sit in a module every branch of `tests` can name.

    A `helpers` pin names the file outright: `common`, an area, or an area's
    topic as `<area>/<topic>`, which is how a set of helpers too big for one
    file is split by concern instead of by line count.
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
        if item.name in FORCED_COMMON or item.name in REEXPORTED_HELPERS:
            item.target = _common_file(item.file, info["module_root"])
            continue
        pin = pins.get(item.key)
        if pin is not None:
            if pin == "common":
                item.target = _common_file(item.file, info["module_root"])
            elif pin in area_shapes:
                helper_areas.append((item, pin))
            elif "/" in pin:
                item.target = _topic_file(info, item.key, pin)
            else:
                raise Refusal(f"bad helper pin: {item.key} -> {pin}")
            continue
        areas = reach[item.key]
        if len(areas) != 1:
            item.target = _common_file(item.file, info["module_root"])
            continue
        helper_areas.append((item, next(iter(areas))))

    for item, area in helper_areas:
        if area_shapes[area]:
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
        # A tuple struct's positional fields need the same reach. They get
        # `pub(crate)` and not the longer subtree visibility: rustfmt wraps a
        # field list that the wider `pub(in ..)` pushes past the line budget and
        # adds a trailing comma, which the move gate reads as a changed token.
        close = _match_delim(tokens, i)
        j = i + 1
        while j < close - 1:
            k = _decl_start(tokens, j, close - 1)
            if k < close - 1 and tokens[k].text != "pub":
                edits.append((tokens[k].start - start, 0, f"{TUPLE_FIELD_VIS} "))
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


def _super_names(tokens) -> set[str]:
    """The names a body reaches as `super::NAME`.

    `super::super::X`, which names the grandparent, and a `super` behind another
    `::` belong to a longer path and are left to the reader.
    """
    names: set[str] = set()
    for index in range(len(tokens) - 2):
        tok = tokens[index]
        if (
            tok.kind == "ident"
            and tok.text == "super"
            and tokens[index + 1].text == "::"
            and tokens[index + 2].kind == "ident"
            and tokens[index + 2].text != "super"
            and (index == 0 or tokens[index - 1].text != "::")
        ):
            names.add(tokens[index + 2].text)
    return names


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
    edits = []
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


def _module_path_parts(parts: tuple[str, ...]) -> str:
    return "::".join(["crate", *parts])


def _reexported_modules(info, items: list[Item]) -> dict[str, list[str]]:
    """{destination file: names} `tests.rs` hands on to the sibling modules."""
    reexports: dict[str, set[str]] = {}
    for item in items:
        if item.kind == "use" or item.name not in REEXPORTED_HELPERS:
            continue
        reexports.setdefault(item.target, set()).add(item.name)
    return {rel: sorted(names) for rel, names in reexports.items()}


def _module_parts(rel: str) -> tuple[str, ...]:
    """The module a file declares, as path segments without `crate`."""
    parts = rel[: -len(".rs")].split("/")
    if parts[:1] == ["src"]:
        parts = parts[1:]
    return tuple(parts)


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

    An entry is the path the compiler saw. A cross-branch path is written
    against the module the generator hands the name up to, so an entry also
    matches the line that binds its name: the name is the part of the record the
    compiler's finding is about. A compiler run sees one platform, so a name in
    *keep* (referenced by a file with a platform gate) stays. An entry matching
    no import means the record is stale and is refused.
    """
    matched: set[str] = set()
    by_name: dict[str, set[str]] = {}
    for entry in sorted(unused):
        by_name.setdefault(entry.rsplit("::", 1)[-1], set()).add(entry)

    def pinned(path: str, name: str) -> bool:
        found = ({path} & unused) | by_name.get(name, set())
        matched.update(found)
        return bool(found)

    result = []
    for line in lines:
        # rustfmt writes a one-name group as a plain path, which is what the
        # compiler reports.
        path = re.sub(r"\{(\w+)\}$", r"\1", line[len("use ") : -1].strip())
        if not path.endswith("}"):
            name = path.rsplit("::", 1)[-1]
            if pinned(path, name) and name not in keep:
                continue
            result.append(line)
            continue
        prefix, group = path.split("{", 1)
        members = _split_group(group[:-1])
        kept = []
        for member in members:
            found = pinned(prefix + member, member.rsplit("::", 1)[-1])
            if found and member not in keep:
                continue
            kept.append(member)
        if not kept:
            continue
        result.append(line if kept == members else f"use {prefix}{{{', '.join(kept)}}};")
    stale = sorted(unused - matched)
    if stale:
        raise Refusal(f"unused-import record matches nothing in {rel}: {stale}")
    return result


def _pruned(info, rel: str, header: list[str], body: list[Item]) -> list[str]:
    """`header` without the imports the compiler found unused in *rel*.

    The record describes the file the split first planned. A file that took an
    item from another source file holds code the record never saw, so its
    `use super::*;` - the one line whose users no scan can list - stays.
    """
    unused = set(info.get("unused_imports", {}).get(rel, ()))
    if not unused:
        return header
    gated = (item.refs for item in body if _PLATFORM_RE.search(item.text))
    keep: set[str] = set().union(*gated)
    if len({item.file for item in body}) > 1:
        keep.add("*")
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

    _settle_imports(items, files)
    _refuse_oversized(files)
    _check_name_clashes(files)
    deps = _resolve_imports(items, files)
    deps, routed = _route_imports(files, deps)
    _check_handed_names(files, routed)
    super_imports = _super_imports(info, items, files)
    _check_reach(files, deps, super_imports, _reexported_modules(info, items))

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
        for source, names in sorted(routed.get(rel, {}).items()):
            header.append(f"{VIS} use {source}::{{{', '.join(names)}}};")
        for home, names in sorted(super_imports.get(rel, {}).items()):
            header.append(f"use {_module_path_parts(home)}::{{{', '.join(names)}}};")
        header = _pruned(info, rel, header, body)
        chunks = ["\n".join(header)] if header else []
        mods = _child_modules(rel, files, info)
        if mods:
            # A plain `mod` is private to the module that declares it, so a
            # name another branch needs is placed where that branch can name it
            # and a path that cannot be written is refused, not widened.
            chunks.append("\n".join(f"mod {name};" for name in mods))
        if body:
            chunks.append(
                "\n\n".join(_render_item(item, not item.is_test) for item in body)
            )
        rendered[rel] = "\n\n".join(chunks) + "\n"
    rendered[MODULE_ROOT_REL] = _render_module_root(info, items, files, super_imports)
    return rendered


def _refuse_oversized(files: dict[str, list[Item]]) -> None:
    """Refuse a generated file the split would push past the line budget.

    Cutting one file into `<stem>/partN.rs` would be a size-only split: the parts
    carry no theme, their names say nothing about the concern, and the numbered
    folder sits below topic level. So the file is named and the run stops; the
    plan gives it topics, either by splitting the test destinations or by a
    `helpers` pin such as `source_guards/rust_lexemes`.
    """
    for rel in sorted(files):
        lines = sum(item.lines() for item in files[rel])
        if lines <= FILE_LINE_BUDGET:
            continue
        raise Refusal(
            f"{rel} would hold {lines} lines, over the {FILE_LINE_BUDGET}-line "
            "budget: give it topics, not part numbers"
        )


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


def _render_module_root(info, items: list[Item], files: dict, super_imports: dict) -> str:
    origin = [item for item in items if item.file == info["module_root"]]
    header = sorted(
        {
            item.text.strip()
            for item in origin
            if item.kind == "use" and item.module == info["module_root"][: -len(".rs")].replace("src/", "").replace("/", "::")
        }
    )
    header.sort(key=lambda line: (line != "use super::*;", line))
    areas = sorted(
        rel[len(TESTS_DIR) + 1 : -len(".rs")]
        for rel in files
        if _is_prefix_dir_of(rel, TESTS_DIR)
    )
    # The root is never pruned: the gate conserves every base item it holds, and
    # a root `use` cannot be listed as a removal, so an unused-import record for
    # this file is refused before a run starts. The residents therefore keep
    # their ordinals as their keys, and a binding the split adds is a group of
    # its own: rustfmt sorts the group an import sits in, so one appended to
    # theirs would land ahead of a resident and renumber it, which the move gate
    # reads as a move the split did not make.
    appended = [
        f"use {_module_path_parts(home)}::{{{', '.join(names)}}};"
        for home, names in sorted(super_imports.get(MODULE_ROOT_REL, {}).items())
    ]
    chunks = ["\n".join(header)]
    if appended:
        chunks.append("\n".join(appended))
    if areas:
        chunks.append("\n".join(f"mod {name};" for name in areas))
    reexports = _reexported_modules(info, items)
    if reexports:
        chunks.append(
            "\n".join(
                f"pub(crate) use {_module_path(rel)}::{{{', '.join(names)}}};"
                for rel, names in sorted(reexports.items())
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


def _common_prefix(parts: list[tuple[str, ...]]) -> tuple[str, ...]:
    """The deepest module path every entry starts with."""
    prefix = list(parts[0])
    for other in parts[1:]:
        cut = 0
        while cut < len(prefix) and cut < len(other) and prefix[cut] == other[cut]:
            cut += 1
        prefix = prefix[:cut]
    return tuple(prefix)


def _settle_imports(items: list[Item], files: dict[str, list[Item]]) -> None:
    """Keep every name two declarations share out of one handed-up module.

    A cross-branch import is served by handing the name up to the module at the
    top of `tests` (see `_route_imports`), and only one definition of a name can
    sit there. When two would meet, the definition whose importers share the
    deepest module moves there instead: apart from `tests/common.rs`, that is
    the only place where both definitions stay nameable without widening a `mod`
    line.

    The importer set is read off the resolved imports, not off the names, since
    the plan's reach analysis cannot tell two `FaultGuard`s apart.
    """
    for _ in range(8):
        module_of = {rel: _module_parts(rel) for rel in files}
        owner = {parts: rel for rel, parts in module_of.items()}
        declared = {
            rel: {item.name for item in body if item.kind in DECL_KINDS}
            for rel, body in files.items()
        }
        deps = _resolve_imports(items, files)
        wanted: dict[str, list[tuple[str, set[str]]]] = {}
        for rel, targets in sorted(deps.items()):
            for target, names in sorted(targets.items()):
                if _reaches(module_of[rel], module_of[target]):
                    continue
                for name in names:
                    entries = wanted.setdefault(name, [])
                    for seen, importers in entries:
                        if seen == target:
                            importers.add(rel)
                            break
                    else:
                        entries.append((target, {rel}))
        if not wanted:
            return
        blocked = False
        for name in sorted(wanted):
            entries = wanted[name]
            holders = {module_of[target][:4] for target, _ in entries}
            contested = len(entries) > 1 or any(
                owner.get(holder) not in (None, target)
                and name in declared.get(owner[holder], ())
                for target, _ in entries
                for holder in holders
            )
            if not contested:
                continue
            blocked = True
            choices = sorted(
                entries,
                key=lambda entry: (
                    -len(_common_prefix([module_of[rel] for rel in sorted(entry[1])])),
                    entry[0],
                ),
            )
            target, importers = choices[0]
            shared = _common_prefix([module_of[rel] for rel in sorted(importers)])
            destination = None
            for cut in range(len(shared), 3, -1):
                destination = owner.get(shared[:cut])
                if destination is not None:
                    break
            if destination is None:
                destination = f"{TESTS_DIR}/common.rs"
                files.setdefault(destination, [])
            moved = [
                item
                for item in files[target]
                if item.name == name and item.kind in DECL_KINDS
            ]
            if not moved:
                raise Refusal(
                    f"two definitions named {name} would meet in one module, and "
                    f"{target} holds neither"
                )
            if destination != target and any(
                item.name == name and item.kind in DECL_KINDS
                for item in files[destination]
            ):
                raise Refusal(
                    f"{destination} would hold two definitions named {name}: "
                    "neither one is nameable from every importer"
                )
            if destination == target:
                raise Refusal(
                    f"two definitions named {name} cannot be told apart; "
                    f"{target} holds one of them"
                )
            files[target] = [item for item in files[target] if item not in moved]
            for item in moved:
                item.target = destination
                files[destination].append(item)
            break
        if not blocked:
            return
    raise Refusal("cannot settle the shared names of the split")


def _reaches(importer: tuple[str, ...], target: tuple[str, ...]) -> bool:
    """Whether *importer* may name *target* through the plain `mod` links.

    A `mod child;` written in a module is private to that module, which makes
    the link visible inside that module's own subtree only. A path crosses one
    link per segment past its first, so it may only be written from inside the
    module that declares each of them.
    """
    if not target:
        return True
    for cut in range(1, len(target)):
        if importer[:cut] != target[:cut]:
            return False
    return True


def _super_imports(info, items: list[Item], files: dict) -> dict[str, dict]:
    """For each file, the `use` lines that keep a body's `super::NAME` working.

    A body is copied verbatim, so `super::NAME` still names the parent of the
    module the item sat in at base. That parent's name comes back as a binding
    in the parent module of the destination file: two or three levels deeper,
    the parent the body now sees would otherwise be the wrong one.
    """
    homes: dict[tuple[str, str], tuple[str, ...]] = {}
    for item in items:
        homes[(item.module, item.name)] = _module_parts(item.target)
    for raw in info["items"]:
        if raw["kind"] not in DECL_KINDS and raw["kind"] != "mod":
            continue
        key = (raw["module"], raw["key"].rsplit("::", 1)[-1])
        homes.setdefault(key, tuple(raw["module"].split("::")))
    owner = {_module_parts(rel): rel for rel in files}
    owner[_module_parts(MODULE_ROOT_REL)] = MODULE_ROOT_REL
    needed: dict[str, dict[tuple[str, ...], set[str]]] = {}
    for item in items:
        names = _super_names(item.tokens)
        if not names:
            continue
        base_parent = item.module.rpartition("::")[0]
        dest_parent = _module_parts(item.target)[:-1]
        parent_file = owner.get(dest_parent)
        if parent_file is None:
            raise Refusal(
                f"cannot bind {', '.join(sorted(names))} for {item.key}: "
                f"{'::'.join(dest_parent)} is not a generated file"
            )
        for name in sorted(names):
            home = homes.get((base_parent, name))
            if home is None:
                raise Refusal(
                    f"cannot resolve {base_parent}::{name}, which {item.key} "
                    "reaches as a super path"
                )
            if home == dest_parent:
                continue
            needed.setdefault(parent_file, {}).setdefault(home, set()).add(name)
    return {
        rel: {home: sorted(names) for home, names in homes_wanted.items()}
        for rel, homes_wanted in needed.items()
    }


def _route_imports(files: dict, deps: dict) -> tuple[dict, dict]:
    """Point every cross-branch import at a module any branch can name.

    A name behind a private `mod` link is handed up one level at a time with a
    `pub(in crate::store::ladybug::tests) use` line, until it sits in the
    depth-one module of `tests` that every branch can traverse; the importer is
    then written against that module. A file that both needs a name and hands
    it up keeps only the hand-up line, which binds the name locally as well.
    """
    module_of = {rel: _module_parts(rel) for rel in files}
    owner = {parts: rel for rel, parts in module_of.items()}
    routed: dict[str, dict[str, set[str]]] = {}
    kept: dict[str, dict[str, set[str]]] = {}
    for rel in sorted(deps):
        for target in sorted(deps[rel]):
            names = set(deps[rel][target])
            if _reaches(module_of[rel], module_of[target]):
                kept.setdefault(rel, {}).setdefault(target, set()).update(names)
                continue
            parts = module_of[target]
            for cut in range(len(parts) - 1, 3, -1):
                holder = owner.get(parts[:cut])
                if holder is None:
                    raise Refusal(
                        f"cannot hand {', '.join(sorted(names))} up from {target}: "
                        f"{'::'.join(parts[:cut])} is not a generated file"
                    )
                routed.setdefault(holder, {}).setdefault(parts[cut], set()).update(names)
            branch = owner.get(parts[:4])
            if branch is None:
                raise Refusal(
                    f"cannot reach {target} from {rel}: "
                    f"{'::'.join(parts[:4])} is not a generated file"
                )
            kept.setdefault(rel, {}).setdefault(branch, set()).update(names)
    for rel, sources in routed.items():
        local = {name for names in sources.values() for name in names}
        for target in list(kept.get(rel, ())):
            remaining = kept[rel][target] - local
            if remaining:
                kept[rel][target] = remaining
            else:
                del kept[rel][target]
    return (
        {rel: {target: sorted(names) for target, names in targets.items()} for rel, targets in kept.items()},
        {rel: {source: sorted(names) for source, names in sources.items()} for rel, sources in routed.items()},
    )


def _check_handed_names(files: dict, routed: dict) -> None:
    """Refuse a name handed up into a module that already holds it."""
    for rel, sources in sorted(routed.items()):
        declared = {item.name for item in files[rel]}
        seen: dict[str, str] = {}
        for source, names in sorted(sources.items()):
            for name in names:
                if name in declared:
                    raise Refusal(
                        f"{rel} declares {name}, so it cannot also hand it up "
                        f"from {source}"
                    )
                if name in seen:
                    raise Refusal(
                        f"{rel} would hold {name} from both {seen[name]} and "
                        f"{source}; a handed-up name cannot arrive twice"
                    )
                seen[name] = source


def _check_reach(files: dict, deps: dict, super_imports: dict, reexports: dict) -> None:
    """Refuse a `use` whose path crosses a module the writer cannot see.

    Every `mod` line the generator writes is plain, so each link it crosses is
    private to the module that declares it. This is the guard that keeps the
    import graph legal without widening a `mod` line.
    """
    module_of = {rel: _module_parts(rel) for rel in files}
    module_of[MODULE_ROOT_REL] = _module_parts(MODULE_ROOT_REL)
    for rel, targets in sorted(deps.items()):
        for target, names in sorted(targets.items()):
            if not _reaches(module_of[rel], module_of[target]):
                raise Refusal(
                    f"private path: {rel} cannot reach {target} for "
                    f"{', '.join(names)}; a plain `mod` link is visible only "
                    "inside the module that declares it"
                )
    for rel, homes in sorted(super_imports.items()):
        for home, names in sorted(homes.items()):
            if not _reaches(module_of[rel], home):
                raise Refusal(
                    f"private path: {rel} cannot bind {', '.join(names)} from "
                    f"{'::'.join(home)} for a moved body's super path"
                )
    root = module_of[MODULE_ROOT_REL]
    for target, names in sorted(reexports.items()):
        if not _reaches(root, module_of[target]):
            raise Refusal(
                f"private path: {MODULE_ROOT_REL} cannot re-export "
                f"{', '.join(names)} from {target}; the sibling modules outside "
                "`tests/` reach it through this re-export"
            )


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


def _store_filters(coverage, filters: list[str]) -> bool:
    """Whether every filter names a module of the store test tree.

    Only such a filter is safe to replace: a name it selects lives in the tree
    the split rewrites, while any other filter can reach a test that stays.
    """
    if not filters:
        return True
    prefix = coverage.STORE_MODULE_PREFIX
    return all(f == prefix or f.startswith(prefix + "::") for f in filters)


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
            picked = coverage.select(old_names, filters, exact, skips)
            targets = {renames.get(n, n) for n in picked}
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
            # A filter that does not sit inside the store tree can also select
            # a test the split leaves where it is - `tests::` reaches the
            # binary's own tests - and those names never move, so replacing the
            # filter would stop selecting them. The command is kept beside the
            # new ones, and whatever it still selects at head is a gain the
            # supersets file declares.
            if not _store_filters(coverage, filters):
                replaced.append(command)
                selected |= coverage.select(new_names, filters, exact, skips)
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
    if MODULE_ROOT_REL in info["unused_imports"]:
        raise Refusal(
            f"the unused-import record names {MODULE_ROOT_REL}: the module root is "
            "never pruned, so the move gate could not conserve its imports"
        )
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
        # The base tree is still on disk, so the triplet is read off the two
        # scans and checked against the gate before the repository is touched.
        triplet = _derive_triplet(script_dir, root, stage)
    finally:
        shutil.rmtree(stage, ignore_errors=True)

    # Read before the first write, so a bad registry leaves the tree as it was.
    try:
        registry, supersets = _rewrite_registry(module, root, info, items, renames)
    except (OSError, ValueError, KeyError, AttributeError) as exc:
        raise Refusal(f"unreadable registry {REGISTRY_REL}: {exc}") from exc
    areas_text = _areas_without(root, areas, deleted)

    for rel in sorted(formatted):
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(formatted[rel], encoding="utf-8")
    (root / STORE_ROOT_REL).write_text(store_root, encoding="utf-8")
    for rel in deleted:
        (root / rel).unlink()

    (root / areas).write_text(areas_text, encoding="utf-8")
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
    for rel, document in triplet:
        _write_json(root / rel, document)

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


def _load_gate(script_dir: Path):
    """Import verify-store-move.py by path, for its scans and its token rulings."""
    path = script_dir / "verify-store-move.py"
    spec = importlib.util.spec_from_file_location("verify_store_move", path)
    if spec is None or spec.loader is None:
        raise Refusal(f"cannot import verify-store-move: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _theme_stem(rel: str) -> str:
    """The theme a generated file is named for: its own stem, or the chunk's."""
    parts = rel[:-len(".rs")].split("/")
    leaf = parts[-1]
    if re.fullmatch(r"part\d+", leaf) and len(parts) > 1:
        leaf = parts[-2]
    for suffix in ("_tx_tests", "_tests", "_tx", "_helpers"):
        if leaf.endswith(suffix):
            return leaf[: -len(suffix)]
    return leaf


def _pair_items(gate, base, base_tokens, head, head_tokens):
    """{base key: head key} for every item the two scans explain.

    An item keeps its key unless its module moved. A moved declaration is found
    by its kind and the tail of its key, on the same hash and then on the same
    tokens once visibility is stripped.

    A `mod` or a `use` is paired only inside its own module: its key numbers the
    line's position, so an added import renumbers the lines below it, and a
    `use super::*;` in one file says nothing about the copy in another. An
    identical line that merely moved down is paired by its tokens.

    Two candidates that both fit are told apart by the theme their files are
    named for - `common/ontology_projection.rs` keeps the items of
    `ontology_projection_tx_tests.rs` - and otherwise by key, so the map is
    deterministic. Two blocks that are identical either way conserve the same
    thing.
    """

    def bare(tokens):
        return tuple(gate.strip_visibility(tokens))

    matched: dict[str, str] = {key: key for key in head if key in base}
    for key in sorted(base):
        twin = matched.get(key)
        if twin is None or base[key]["hash"] == head[twin]["hash"]:
            continue
        item = base[key]
        if item["kind"] not in gate.ADDED_KINDS:
            continue
        same_line = [
            other
            for other in sorted(head)
            if other not in base
            and head[other]["kind"] == item["kind"]
            and head[other]["module"] == item["module"]
            and bare(head_tokens[other]) == bare(base_tokens[key])
        ]
        if len(same_line) == 1:
            matched[key] = same_line[0]

    taken = set(matched.values())
    buckets: dict[tuple[str, str], list[str]] = {}
    for key in sorted(base):
        if key in matched or base[key]["kind"] in gate.ADDED_KINDS:
            continue
        item = base[key]
        buckets.setdefault((item["kind"], gate._key_tail(item)), []).append(key)

    unmatched: list[str] = []
    for key in sorted(head):
        if key in taken:
            continue
        item = head[key]
        free = [
            candidate
            for candidate in buckets.get((item["kind"], gate._key_tail(item)), ())
            if candidate not in matched
        ]
        same = [c for c in free if base[c]["hash"] == item["hash"]]
        if not same:
            same = [c for c in free if bare(base_tokens[c]) == bare(head_tokens[key])]
        if same:
            theme = _theme_stem(item["file"])
            same.sort(key=lambda c: (_theme_stem(base[c]["file"]) != theme, c))
            matched[same[0]] = key
            taken.add(key)
            continue
        unmatched.append(key)
    return matched, unmatched


def _derive_triplet(script_dir: Path, base_root: Path, head_root: Path):
    """The map, delta and visibility documents, derived from the two trees.

    Nothing here reads the plan. A pair is what the scans explain; what no pair
    explains is an addition or a removal, and a pair whose hash differs is a
    change that may only move `pub` tokens, with the names that changed listed.
    The documents are then handed to the gate's own `verify`, so a triplet that
    does not conserve the move is refused instead of written.
    """
    gate = _load_gate(script_dir)
    try:
        base_items, base_tokens = gate.load_base(base_root)
        head_items, head_tokens = gate._scan(head_root)
    except gate.MoveError as exc:
        raise Refusal(f"cannot scan the two trees for the marker triplet: {exc}")
    base = {item["key"]: item for item in base_items}
    head = {item["key"]: item for item in head_items}
    if len(base) != len(base_items) or len(head) != len(head_items):
        raise Refusal("duplicate item key in a tree scanned for the marker triplet")

    matched, unmatched = _pair_items(gate, base, base_tokens, head, head_tokens)

    renames = {old: new for old, new in matched.items() if old != new}
    additions, changes, removals, visibility = [], [], [], {}
    for old in sorted(matched):
        new = matched[old]
        if base[old]["hash"] != head[new]["hash"]:
            if tuple(gate.strip_visibility(base_tokens[old])) != tuple(
                gate.strip_visibility(head_tokens[new])
            ):
                raise Refusal(
                    f"the two trees differ beyond visibility tokens: {old} -> {new}"
                )
            changes.append(
                {
                    "from_key": old,
                    "to_key": new,
                    "from_hash": base[old]["hash"],
                    "to_hash": head[new]["hash"],
                    "reason": "visibility",
                }
            )
        before = gate._visibility_records(base_tokens[old])
        after = gate._visibility_records(head_tokens[new])
        listed = {}
        for name in sorted({name for _, name, _ in before} | {name for _, name, _ in after}):
            old_values = [value for _, declared, value in before if declared == name]
            new_values = [value for _, declared, value in after if declared == name]
            if old_values != new_values:
                listed[name] = new_values[-1] if new_values else ""
        if listed:
            visibility[new] = listed

    for key in sorted(unmatched):
        if head[key]["kind"] not in gate.ADDED_KINDS:
            raise Refusal(
                f"the triplet cannot explain {key}: a new item may only be a `mod` "
                "or a `use`"
            )
        additions.append({"key": key, "hash": head[key]["hash"]})
    for key in sorted(base):
        if key in matched:
            continue
        if base[key]["kind"] not in gate.ADDED_KINDS:
            raise Refusal(f"the triplet cannot explain the loss of {key}")
        removals.append(
            {
                "key": key,
                "from_hash": base[key]["hash"],
                "reason": "absent from the split tree",
            }
        )

    delta = {"additions": additions, "changes": changes}
    if removals:
        delta["removals"] = removals
    documents = [
        (MOVE_MAP_REL, {"renames": dict(sorted(renames.items()))}),
        (MOVE_DELTA_REL, delta),
        (MOVE_VISIBILITY_REL, dict(sorted(visibility.items()))),
    ]

    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = gate.verify(
            str(base_root),
            str(head_root),
            renames,
            {entry["key"]: entry["hash"] for entry in additions},
            {entry["from_key"]: entry for entry in changes},
            {entry["key"]: entry for entry in removals},
            visibility,
        )
    if code != 0:
        raise Refusal(
            "the derived marker triplet does not verify:\n" + err.getvalue().strip()
        )
    return documents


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


def _areas_without(root: Path, areas_rel: str, deleted: list[str]) -> str:
    """The hand-written areas file without the deleted root test modules.

    Only the array elements are cut from the text, so its layout stays the
    author's, on one line or many. The result is checked against the parsed
    document before anything is written.
    """
    text = (root / areas_rel).read_text(encoding="utf-8")
    gone = {rel.rsplit("/", 1)[-1][: -len(".rs")] for rel in deleted}

    def drop(value):
        if isinstance(value, dict):
            return {key: drop(item) for key, item in value.items()}
        if isinstance(value, list):
            return [drop(item) for item in value if item not in list(gone)]
        return value

    updated = text
    for name in sorted(gone):
        element = re.escape(json.dumps(name))
        # A middle element with its comma, then a last one, then the only one.
        updated = re.sub(rf"(?<=[\[,])\s*{element}\s*,", "", updated)
        updated = re.sub(rf",\s*{element}(?=\s*\])", "", updated)
        updated = re.sub(rf"(?<=\[)\s*{element}\s*(?=\])", "", updated)
    try:
        matches = json.loads(updated) == drop(json.loads(text))
    except ValueError:
        matches = False
    if not matches:
        raise Refusal(f"cannot drop the deleted root test modules from {areas_rel}")
    return updated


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
