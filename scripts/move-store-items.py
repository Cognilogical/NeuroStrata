#!/usr/bin/env python3
"""Move named top-level store items into child files, with the gate's artifacts.

M3-V Task 2 of the identity/migration plan. ``scripts/verify-store-move.py``
proves a move; this script performs one. Scanners decide, never the edit list:
the move-map and delta come from two inventories of the tree (``--base`` before,
``--root`` after), so a key or hash the tool merely *intended* cannot appear in
them. The visibility file comes from the config, so it states what the slice
asked for and the gate reports the tree's own answer.

Only ``src/store/ladybug.rs`` and ``src/store/ladybug/**/*.rs`` are touched, and
only whole items move: a span starts at the item's first doc comment or
attribute and ends at its last token. A partial entry, such as one method of an
``impl``, is refused by the gate rather than attempted here.

Config (JSON):

    {
      "reason": "identity widening",                # optional delta change reason
      "mod_anchor": "mod:store::ladybug::wal_recovery",   # optional placement key
      "items": [
        {
          "key": "fn:store::ladybug::db_alias_key",  # scanner item key, from --base
          "file": "src/store/ladybug/identity.rs",   # target, a new file
          "visibility": "pub(super)",                # optional; "" narrows to private
          "members": {"store_state": "pub(super)"},  # optional; fields and methods
          "import": "use"                            # optional; see IMPORT_FORMS
        }
      ],
      "file_imports": {
        "src/store/ladybug/identity.rs": ["use super::escape_ladybug_string;"]
      },
      "dropped_imports": {                           # optional; the compiler's answer
        "src/store/ladybug/identity.rs": ["use super::RowResult;"]
      },
      "cfg_test_imports": {
        "src/store/ladybug/identity.rs": ["use super::PathBuf;"],
        "src/store/ladybug.rs": ["pub(crate) use self::ontology::OntobugOnConn;"]
      }
    }

``import`` selects one row of the plan's import table and emits both halves: the
root statement, and the ``migration.rs`` re-export for a file under
``migration/``. That root statement is also what keeps a name the move vacates
bound where it was read: a block that leaves the root takes ``helper`` with it,
and the root's own callers, and every ``use super::helper`` that reached it
through the root, still resolve through the re-export. A move that leaves such a
reader behind without one is refused by the gate rather than written.
``file_imports`` are the destination file's own imports: one-line ``use``
statements, in the order given; they are what gives a moved ``impl`` the trait
and the type its header names.

A moved block takes every name it read with it, so a slice's import list is the
union of what its items might name, and only the compiler knows which of those
lines the result keeps. ``dropped_imports`` and ``cfg_test_imports`` record that
answer per file, and the tool emits neither line as planned: a statement in
``dropped_imports`` is not emitted at all, and one in ``cfg_test_imports`` is
emitted behind ``#[cfg(test)]``. A line the compiler reports unused in the
production build alone belongs in the second list, because the test build is the
one that reads it, and deleting it there would break that build instead. Root
re-export statements — the ``import`` forms' other half — are recorded the same
way, under ``src/store/ladybug.rs``; a re-export nothing reads is dead in both
builds, so it goes, and one only the test build names is gated. A recorded
statement must name one line the run emits, in one list only, without its own
``#[cfg(test)]`` gate; anything else is refused rather than ignored.

A target file that already exists and whose module the base tree declares is a
populated destination: the slice is appended after the file's own lines, so every
item the file already holds keeps its text, its key and its hash, the ordinals of
its ``use`` items do not move, and a file that holds only comments keeps them. A
target file whose module the base tree does not declare is refused: adding the
declaration would load a file that was never compiled, and its items would be
already-unreachable code.

Placement follows the plan's declaration and file rules. Every emitted module
declaration is a bare ``mod <name>;``, with no visibility, attribute or ``///``
comment, because each of those is hashed into every item the module declares. A
new file gets no ``//!`` line. Module declarations stay above the ``use`` groups,
and each slice's imports become one blank-line-separated group appended to the
file. In the root, production module declarations go beside the last production
module declaration, not beside a ``cfg(test)`` module; ``mod_anchor`` names an
existing declaration to insert the new one after instead.

    move-store-items.py --base <root> --root <root> --config <json> \
        --move-map <map.json> --delta <delta.json> --visibility <visibility.json> \
        --rustfmt

``--base`` is read and ``--root`` is written. They are the same directory for an
in-place move, and different for a rehearsal against a copy. Nothing outside the
two paths named by the config is read or written, and no artifact or tree file is
written when a check fails: every result is assembled and scanned in a staging
copy first, so a refused run leaves the tree unchanged. Writes under ``--root``
refuse a symlink on any path component.

Refused, because a slice must not guess: an item key absent from the base
inventory, a key listed twice, a target under ``mod.rs``, an existing target file
whose module the base tree does not declare, an item kind that is not a named
item, a visibility on an ``impl``, a member that matches no declaration or more
than one, a visibility that removes nothing, a hash change not explained by
visibility tokens alone (including one from changed module context), an
unexpected non-``mod``, non-``use`` item in the result, a result that breaks the
module import rule or has an import cycle, and a symlink in the written tree.
Two-level nesting is the supported depth: a re-export chain runs root,
``migration.rs``, ``migration/<file>.rs``.

Name, trait-method and macro resolution stay with rustc, clippy, the tests and
the reviewers; this script moves text and states what the scanner saw.
"""
import argparse
import bisect
import contextlib
import importlib.util
import io
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

STORE_MODULE = "store::ladybug"
STORE_ROOT_REL = "src/store/ladybug.rs"
CHILD_PREFIX = "src/store/ladybug/"
MOVABLE_KINDS = frozenset(
    {
        "const",
        "enum",
        "fn",
        "impl",
        "macro_rules",
        "static",
        "struct",
        "trait",
        "type",
        "union",
    }
)
ADDED_KINDS = ("mod", "use")
# One row of the plan's import table: (root statement, migration.rs re-export).
IMPORT_FORMS = {
    "use": ("use", "pub(super) use"),
    "cfg_test_use": ("#[cfg(test)] use", "#[cfg(test)] pub(super) use"),
    "pub_use": ("pub use", "pub use"),
    "pub_crate_use": ("pub(crate) use", "pub(crate) use"),
    "cfg_test_pub_use": ("#[cfg(test)] pub use", "#[cfg(test)] pub use"),
    "cfg_test_pub_crate_use": (
        "#[cfg(test)] pub(crate) use",
        "#[cfg(test)] pub(crate) use",
    ),
    "none": (None, None),
}
DEFAULT_IMPORT = "none"
DEFAULT_REASON = "visibility"
VISIBILITY = re.compile(r"^(?:pub|pub\(.+\))?$")
# The compiler's answer, recorded per file: the statements it reports unused in
# both builds go, and the ones only the production build does not keep are
# gated. A recorded statement names no gate of its own; the list applies it.
DROPPED_IMPORTS = "dropped_imports"
CFG_TEST_IMPORTS = "cfg_test_imports"
CFG_TEST = "#[cfg(test)] "
RECORDED_IMPORT = re.compile(r"^(?:pub(?:\([^()]*\))? )?use .+;$")
IMPORT_LINE = re.compile(r"^(?:#\[cfg\(test\)\] )?(?:pub(?:\([^()]*\))? )?use .+;$")
TARGET_FILE = re.compile(r"^src/store/ladybug/(?:[A-Za-z0-9_]+/)*[A-Za-z0-9_]+\.rs$")
TOP_KEYS = frozenset(
    {
        "items",
        "file_imports",
        "reason",
        "mod_anchor",
        DROPPED_IMPORTS,
        CFG_TEST_IMPORTS,
    }
)
ITEM_KEYS = frozenset({"key", "file", "visibility", "members", "import"})
MODIFIERS = frozenset({"default", "unsafe", "async", "const", "extern"})


class MoveError(Exception):
    """A deterministic, user-facing refusal."""


def _load(name, filename):
    path = Path(__file__).resolve().with_name(filename)
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# The scanner parses and hashes the items; the gate owns the visibility record
# shape. Both are read, never re-implemented here.
SPLIT = _load("verify_store_split", "verify-store-split.py")
GATE = _load("verify_store_move", "verify-store-move.py")
# Kinds a `use` can name, so a destination's import of one can be redundant.
IMPORTABLE_KINDS = GATE.BINDING_KINDS - {"macro_rules"}


def _strict_object(pairs):
    seen = {}
    for key, value in pairs:
        if key in seen:
            raise MoveError(f"duplicate JSON key: {key}")
        seen[key] = value
    return seen


def _compact(text):
    return "".join(text.split())


def _spaced(text):
    """A visibility as source text: one space between its words."""
    return " ".join(text.split())


def _check_visibility(value, label):
    if not isinstance(value, str) or not VISIBILITY.match(_compact(value)):
        raise MoveError(
            f'malformed visibility {label}: expected "", "pub" or "pub(..)"'
        )
    return _spaced(value)


def _module_for_file(rel):
    parts = rel[: -len(".rs")].split("/")
    if parts and parts[0] == "src":
        parts = parts[1:]
    return "::".join(parts)


def _file_for_module(module):
    return "src/" + "/".join(module.split("::")) + ".rs"


def _tail(item):
    prefix = f"{item['kind']}:{item['module']}::" if item["module"] else f"{item['kind']}:"
    if not item["key"].startswith(prefix):
        raise MoveError(f"cannot read a name from the item key {item['key']}")
    return item["key"][len(prefix):]


def _name(item):
    tail = _tail(item)
    if item["kind"] in ("impl", "macro_call") or "::" in tail or tail.endswith("!"):
        raise MoveError(
            f"cannot import {item['key']}: only a named item has a use path"
        )
    return tail


def load_config(path):
    target = Path(path)
    if not target.is_file():
        raise MoveError(f"missing config: {target}")
    try:
        doc = json.loads(
            target.read_text(encoding="utf-8"), object_pairs_hook=_strict_object
        )
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise MoveError(f"cannot read config {target}: {exc}") from exc
    if not isinstance(doc, dict):
        raise MoveError("malformed config: the top level must be a JSON object")
    unknown = sorted(set(doc) - TOP_KEYS)
    if unknown:
        raise MoveError(f"malformed config: unknown keys {unknown}")
    raw_items = doc.get("items")
    if not isinstance(raw_items, list) or not raw_items:
        raise MoveError("malformed config: 'items' must be a non-empty list")
    items = [_normalize_item(index, raw) for index, raw in enumerate(raw_items)]
    reason = doc.get("reason", DEFAULT_REASON)
    if not isinstance(reason, str) or not reason.strip():
        raise MoveError("malformed config: 'reason' must be a non-empty string")
    anchor = doc.get("mod_anchor")
    if anchor is not None and (not isinstance(anchor, str) or not anchor):
        raise MoveError("malformed config: 'mod_anchor' must be an item key")
    targets = {item["file"] for item in items}
    return {
        "items": items,
        "imports": _normalize_imports(doc.get("file_imports"), targets),
        "recorded": _normalize_recorded(doc, targets),
        "reason": reason,
        "mod_anchor": anchor,
    }


def _normalize_item(index, raw):
    if not isinstance(raw, dict):
        raise MoveError(f"malformed config item {index}: expected an object")
    unknown = sorted(set(raw) - ITEM_KEYS)
    if unknown:
        raise MoveError(f"malformed config item {index}: unknown keys {unknown}")
    key = raw.get("key")
    if not isinstance(key, str) or not key:
        raise MoveError(f"malformed config item {index}: 'key' must be a scanner key")
    rel = raw.get("file")
    if not isinstance(rel, str) or not TARGET_FILE.match(rel):
        raise MoveError(
            f"malformed config item {key}: 'file' must name a file under {CHILD_PREFIX}"
        )
    if rel.rsplit("/", 1)[-1] == "mod.rs":
        raise MoveError(
            f"malformed config item {key}: mod.rs is not a target; "
            f"the module root is {STORE_ROOT_REL}"
        )
    visibility = raw.get("visibility")
    if visibility is not None:
        visibility = _check_visibility(visibility, key)
    raw_members = raw.get("members") or {}
    if not isinstance(raw_members, dict):
        raise MoveError(f"malformed config item {key}: 'members' must be an object")
    members = {}
    for name, value in raw_members.items():
        if not isinstance(name, str) or not name:
            raise MoveError(f"malformed config item {key}: empty member name")
        members[name] = _check_visibility(value, f"{key}:{name}")
    form = raw.get("import", DEFAULT_IMPORT)
    if form not in IMPORT_FORMS:
        raise MoveError(
            f"malformed config item {key}: unknown import form {form!r}; "
            f"expected one of {sorted(IMPORT_FORMS)}"
        )
    return {
        "key": key,
        "file": rel,
        "module": _module_for_file(rel),
        "visibility": visibility,
        "members": members,
        "import": form,
    }


def _normalize_imports(raw, targets):
    if raw is None:
        return {}
    if not isinstance(raw, dict):
        raise MoveError("malformed config: 'file_imports' must be an object")
    out = {}
    for rel, lines in raw.items():
        if rel not in targets:
            raise MoveError(f"imports for {rel}: no item in the config targets that file")
        if not isinstance(lines, list):
            raise MoveError(f"imports for {rel}: expected a list of use statements")
        block = []
        for line in lines:
            if not isinstance(line, str) or not IMPORT_LINE.match(line.strip()):
                raise MoveError(f"imports for {rel}: not a one-line use statement: {line!r}")
            block.append(line.strip())
        out[rel] = block
    return out


def _normalize_recorded(doc, targets):
    """{file: {statement: "drop" | "cfg_test"}} from the compiler's answer.

    A statement is recorded as the plan would emit it, without a gate of its
    own: the list is what applies the gate, so a record that already carries one
    is refused instead of quietly gated twice. Only a file the move writes can
    hold a recorded line, and the root is one of them: its re-export statements
    are imports nothing else names.
    """
    allowed = targets | {STORE_ROOT_REL}
    recorded = {}
    for key, action in ((DROPPED_IMPORTS, "drop"), (CFG_TEST_IMPORTS, "cfg_test")):
        raw = doc.get(key)
        if raw is None:
            continue
        if not isinstance(raw, dict):
            raise MoveError(f"malformed config: '{key}' must be an object")
        for rel, lines in raw.items():
            if rel not in allowed:
                raise MoveError(
                    f"recorded imports for {rel}: no item in the config targets "
                    f"that file, and it is not {STORE_ROOT_REL}"
                )
            if not isinstance(lines, list):
                raise MoveError(
                    f"recorded imports for {rel}: expected a list of use statements"
                )
            table = recorded.setdefault(rel, {})
            for line in lines:
                if not isinstance(line, str) or not RECORDED_IMPORT.match(line.strip()):
                    raise MoveError(
                        f"recorded import for {rel}: not a one-line use "
                        f"statement: {line!r}"
                    )
                statement = line.strip()
                if statement.startswith(CFG_TEST):
                    raise MoveError(
                        f"recorded import for {rel}: {statement!r} carries "
                        f"{CFG_TEST.strip()}; record the statement the plan emits"
                    )
                if statement in table:
                    if table[statement] == action:
                        raise MoveError(
                            f"recorded import for {rel}: {statement} is listed twice"
                        )
                    raise MoveError(
                        f"recorded import for {rel}: {statement} is in both lists; "
                        "a line is dropped or gated, not both"
                    )
                table[statement] = action
    return recorded


def _scan(root):
    try:
        return SPLIT._scan_root_with_tokens(str(root))
    except SPLIT.VerifierError as exc:
        raise MoveError(str(exc)) from exc


def _read_text(path, label):
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise MoveError(f"cannot read {label}: {exc}") from exc
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise MoveError(f"cannot decode {label} as UTF-8: {exc}") from exc


def _check_no_symlink(root, rel, label):
    """lstat every component of *rel* under *root*; return (exists, stat)."""
    cur = Path(root)
    parts = rel.split("/")
    for index, part in enumerate(parts):
        cur = cur / part
        shown = "/".join(parts[: index + 1])
        try:
            info = os.lstat(cur)
        except (FileNotFoundError, NotADirectoryError):
            return False, None
        except OSError as exc:
            raise MoveError(f"{label}: cannot inspect {shown}: {exc}") from exc
        if stat.S_ISLNK(info.st_mode):
            raise MoveError(f"{label}: symlink is not followed: {shown}")
        if index < len(parts) - 1 and not stat.S_ISDIR(info.st_mode):
            return False, None
    return True, info


def _preflight_root(root, label):
    if Path(root).is_symlink():
        raise MoveError(f"{label}: symlink is not followed: {root}")
    if not Path(root).is_dir():
        raise MoveError(f"{label}: not a directory: {root}")


def _write_tree_file(root, rel, text):
    _preflight_root(root, "write")
    exists, info = _check_no_symlink(root, rel, "write")
    if exists and stat.S_ISLNK(info.st_mode):
        raise MoveError(f"write: symlink is not followed: {rel}")
    path = Path(root) / rel
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        with open(path, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(text)
    except OSError as exc:
        raise MoveError(f"cannot write {rel}: {exc}") from exc


def _copy_tree_for_scan(source_root, stage_root):
    """Copy the scanner's inputs from *source_root* into a fresh stage tree."""
    _preflight_root(source_root, "root")
    exists, info = _check_no_symlink(source_root, STORE_ROOT_REL, "root")
    if not exists or not stat.S_ISREG(info.st_mode):
        raise MoveError(f"--root has no {STORE_ROOT_REL}: {source_root}")
    rels = [STORE_ROOT_REL]
    child_rel = CHILD_PREFIX.rstrip("/")
    exists, info = _check_no_symlink(source_root, child_rel, "root")
    if exists:
        if not stat.S_ISDIR(info.st_mode):
            raise MoveError(f"root: module child path is not a directory: {child_rel}")
        try:
            children = SPLIT._collect_child_rs_files(
                Path(source_root), Path(source_root) / child_rel
            )
        except SPLIT.VerifierError as exc:
            raise MoveError(str(exc)) from exc
        rels.extend(path.relative_to(source_root).as_posix() for path in children)
    for rel in sorted(set(rels)):
        text = _read_text(Path(source_root) / rel, rel)
        target = Path(stage_root) / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8", newline="\n")


def _skip_prefix(tokens):
    index = 0
    while index < len(tokens):
        token = tokens[index]
        if token.kind == "doc":
            index += 1
            continue
        if (
            token.text == "#"
            and index + 1 < len(tokens)
            and tokens[index + 1].text == "["
        ):
            index = SPLIT.match_delim(tokens, index + 1)
            continue
        break
    return index


def _visibility_at(tokens, start):
    """(first, end) token indexes of a `pub` visibility at or after *start*."""
    if start < len(tokens) and tokens[start].text == "pub":
        cursor = start + 1
        if (
            cursor < len(tokens)
            and tokens[cursor].text == "("
            and GATE._restriction(tokens, cursor)
        ):
            return start, SPLIT.match_delim(tokens, cursor)
        return start, cursor
    return None, None


def _declaration_visibility(tokens):
    """(declaration token index, visibility start, visibility end)."""
    index = _skip_prefix(tokens)
    vis_start, vis_end = _visibility_at(tokens, index)
    if vis_start is not None:
        return vis_end, vis_start, vis_end
    return index, None, None


def _body_range(tokens, label):
    """(first, last) token index inside the item's body braces."""
    index, _, _ = _declaration_visibility(tokens)
    angle = 0
    while index < len(tokens):
        text = tokens[index].text
        if text in ("(", "[") or (text == "{" and angle > 0):
            index = SPLIT.match_delim(tokens, index)
            continue
        if text == "<":
            angle += 1
        elif text == ">":
            angle = max(angle - 1, 0)
        elif text == "{" and angle <= 0:
            return index + 1, SPLIT.match_delim(tokens, index) - 1
        elif text == ";" and angle <= 0:
            break
        index += 1
    raise MoveError(f"{label}: the item has no body to read members from")


def _statement_level(tokens, start, end):
    """Indexes of the tokens directly inside a body, never inside a child block."""
    found, index = [], start
    while index < end:
        if tokens[index].text in ("(", "[", "{"):
            index = SPLIT.match_delim(tokens, index)
            continue
        found.append(index)
        index += 1
    return found


def _tuple_field_starts(tokens, label):
    index, vis_start, _ = _declaration_visibility(tokens)
    if vis_start is not None:
        index = _skip_prefix(tokens)
        _, vis_end = _visibility_at(tokens, index)
        index = vis_end
    if index >= len(tokens) or tokens[index].text != "struct":
        raise MoveError(f"{label}: the item is not a tuple struct")
    cursor = index + 1
    if cursor < len(tokens) and tokens[cursor].kind == "ident":
        cursor += 1
    if cursor < len(tokens) and tokens[cursor].text == "<":
        cursor = GATE._angle_close(tokens, cursor)
    if cursor >= len(tokens) or tokens[cursor].text != "(":
        raise MoveError(f"{label}: the item is not a tuple struct")
    close = SPLIT.match_delim(tokens, cursor)
    return GATE._field_starts(tokens, cursor + 1, close - 1)


def _member(tokens, item, name, label):
    """(declaration token index, visibility start, visibility end) for a member."""
    if name.startswith("."):
        if item["kind"] != "struct" or not name[1:].isdigit():
            raise MoveError(f"{label}: {name} is not a tuple-struct field")
        position = int(name[1:])
        starts = _tuple_field_starts(tokens, label)
        if position >= len(starts):
            raise MoveError(f"{label}: {name} is not a member of the item")
        field_start = starts[position]
        vis_start, vis_end = _visibility_at(tokens, field_start)
        if vis_start is not None:
            return vis_end, vis_start, vis_end
        return field_start, None, None

    start, end = _body_range(tokens, label)
    statement = _statement_level(tokens, start, end)
    found = []
    for position, index in enumerate(statement):
        token = tokens[index]
        if token.kind != "ident":
            continue
        if (
            token.text == name
            and index + 1 < end
            and tokens[index + 1].text == ":"
        ):
            found.append((index, position))
        elif (
            token.text == "fn"
            and index + 1 < end
            and tokens[index + 1].kind == "ident"
            and tokens[index + 1].text == name
        ):
            found.append((index, position))
    if not found:
        raise MoveError(f"{label}: {name} is not a member of the item")
    if len(found) > 1:
        raise MoveError(
            f"{label}: {name} matches {len(found)} declarations; refusing to guess"
        )
    decl_token, position = found[0]
    first_decl = decl_token
    cursor = position - 1
    while cursor >= 0:
        token = tokens[statement[cursor]]
        if token.text in MODIFIERS:
            first_decl = statement[cursor]
            cursor -= 1
            continue
        if token.kind == "string" and cursor > 0 and tokens[statement[cursor - 1]].text == "extern":
            first_decl = statement[cursor - 1]
            cursor -= 2
            continue
        break
    if cursor >= 0 and tokens[statement[cursor]].text == "pub":
        vis_start, vis_end = _visibility_at(tokens, statement[cursor])
        return first_decl, vis_start, vis_end
    return first_decl, None, None


def _visibility_edit(source, tokens, decl_idx, vis_start, vis_end, visibility, span_end):
    if vis_start is not None:
        start = tokens[vis_start].start
        end = tokens[vis_end - 1].end
        if "//" in source[start:end] or "/*" in source[start:end]:
            raise MoveError("a comment inside a visibility cannot be rewritten")
        if visibility == "":
            limit = tokens[vis_end].start if vis_end < len(tokens) else span_end
            while end < limit and source[end].isspace():
                end += 1
            return start, end, ""
        gap_end = tokens[decl_idx].start if decl_idx < len(tokens) else end
        if "\n" in source[start:gap_end] and not source[end:gap_end].strip():
            return start, gap_end, visibility + " "
        return start, end, visibility
    if visibility:
        anchor = tokens[decl_idx].start
        return anchor, anchor, visibility + " "
    return None


def _emit_item(entry, base_tokens, source_texts):
    item = entry["item"]
    tokens = base_tokens[item["key"]]
    first, last = tokens[0], tokens[-1]
    if first.start is None or last.end is None:
        raise MoveError(f"{item['key']}: the scanner gave no source offsets")
    source = source_texts[item["file"]]
    edits = []
    if entry["visibility"] is not None and item["kind"] != "impl":
        decl_idx, vis_start, vis_end = _declaration_visibility(tokens)
        edit = _visibility_edit(
            source,
            tokens,
            decl_idx,
            vis_start,
            vis_end,
            entry["visibility"],
            last.end,
        )
        if edit is not None:
            edits.append(edit)
    for name in sorted(entry["members"]):
        decl_idx, vis_start, vis_end = _member(tokens, item, name, item["key"])
        edit = _visibility_edit(
            source,
            tokens,
            decl_idx,
            vis_start,
            vis_end,
            entry["members"][name],
            last.end,
        )
        if edit is not None:
            edits.append((edit[0], edit[1], edit[2], name))
    relative = []
    for edit in edits:
        start, end, replacement = edit[:3]
        if start < first.start or end > last.end or start > end:
            raise MoveError(f"{item['key']}: a visibility edit sits outside the item span")
        relative.append((start - first.start, end - first.start, replacement))
    relative.sort(key=lambda change: (change[0], change[1]))
    for earlier, later in zip(relative, relative[1:]):
        if earlier[1] > later[0]:
            raise MoveError(f"{item['key']}: overlapping visibility edits")
    snippet = source[first.start:last.end]
    for start, end, replacement in reversed(relative):
        snippet = snippet[:start] + replacement + snippet[end:]
    return snippet.split("\n")


def _insert(state, anchor, order, pad, block):
    state["inserts"].setdefault(anchor, []).append((order, pad, list(block)))


def _render(state):
    """The file's lines with cuts applied, deletions dropped and inserts rendered.

    A kept line is copied verbatim, blank ones included: only the boundary at an
    insertion is normalised, so a double blank line inside an untouched body or
    inside a raw string literal survives the move byte for byte.
    """
    lines, keep, inserts = state["lines"], state["keep"], state["inserts"]
    out, after_block = [], False

    def push(block, pad):
        body = list(block)
        while body and not body[0].strip():
            body.pop(0)
        while body and not body[-1].strip():
            body.pop()
        if not body:
            return
        if pad:
            while out and not out[-1].strip():
                out.pop()
            if out:
                out.append("")
        out.extend(body)
        out.append("")

    for _, pad, block in sorted(inserts.get(-1, [])):
        push(block, pad)
        after_block = True
    for index, line in enumerate(lines):
        if keep[index]:
            if after_block and not line.strip():
                after_block = False
                continue
            after_block = False
            out.append(line)
        for _, pad, block in sorted(inserts.get(index, [])):
            push(block, pad)
            after_block = True
    while out and not out[-1].strip():
        out.pop()
    out.append("")
    return "\n".join(out)


def _assemble(blocks):
    """A new file from blocks, one blank line apart, ending in one newline."""
    out = []
    for block in blocks:
        body = [line for line in block]
        while body and not body[0].strip():
            body.pop(0)
        while body and not body[-1].strip():
            body.pop()
        if not body:
            continue
        if out:
            out.append("")
        out.extend(body)
    out.append("")
    return "\n".join(out)


def _module_close(root, item, base_tokens):
    """(terminator, last line) of a module declaration.

    The scanner's tokens for a module stop at its name, so read on to the ``;``
    or to the brace that closes its body.
    """
    tokens = SPLIT.tokenize((root / item["file"]).read_text(encoding="utf-8"))
    name_end = base_tokens[item["key"]][-1].end
    index = next(i for i, token in enumerate(tokens) if token.start >= name_end)
    opener = tokens[index]
    if opener.text == "{":
        return "{", tokens[SPLIT.match_delim(tokens, index) - 1].line
    return opener.text, opener.line


def _last_end(root, base_items, base_tokens, rel, module, kinds, production_only=False):
    """1-based end line of the last item of *kinds* in *rel*, else 0."""
    found = 0
    for item in base_items:
        if item["file"] != rel or item["module"] != module or item["kind"] not in kinds:
            continue
        if production_only and SPLIT._is_test_only(base_tokens[item["key"]]):
            continue
        if item["kind"] == "mod":
            found = max(found, _module_close(root, item, base_tokens)[1])
        else:
            found = max(found, base_tokens[item["key"]][-1].line)
    return found


def _before_first_item(base_items, base_tokens):
    """Line after which a root declaration goes when nothing anchors it.

    That is just above the first item, so it follows the file's inner docs and
    attributes and precedes any `cfg(test)` module.
    """
    starts, inner_end = [], 0
    for item in base_items:
        if item["file"] != STORE_ROOT_REL or item["module"] != STORE_MODULE:
            continue
        tokens = base_tokens[item["key"]]
        if item["kind"] == "inner_attr" or tokens[0].kind == "doc_inner":
            inner_end = max(inner_end, tokens[-1].line)
        else:
            starts.append(tokens[0].line)
    if not starts:
        return inner_end
    if min(starts) <= inner_end:
        raise MoveError(
            "cannot place a declaration: the first item shares a line with an "
            "inner attribute or doc"
        )
    return min(starts) - 1


def _lines(uses):
    """Import statements in child-name then item-name order, stable per slice."""
    return [line for _, _, line in sorted(uses)]


class _Recorded:
    """The recorded lists, applied to the import lines one run emits.

    ``emit`` answers with the line as it goes into the file: ``None`` for a
    drop, the gated line for a gate, and the plan's own line otherwise. A record
    that names no line this run emits is refused by ``finish``, so a list left
    behind by an earlier tree cannot quietly stop applying, and every line is
    asked for exactly once.
    """

    def __init__(self, recorded):
        self.table = {rel: dict(table) for rel, table in recorded.items()}
        self.used = set()

    def emit(self, rel, line):
        statement = line.strip()
        gated = statement.startswith(CFG_TEST)
        base = statement[len(CFG_TEST) :] if gated else statement
        action = self.table.get(rel, {}).get(base)
        if action is None:
            return line
        self.used.add((rel, base))
        if action == "drop":
            return None
        if gated:
            raise MoveError(
                f"recorded import for {rel}: {base} is already gated by the plan; "
                "record it as dropped instead"
            )
        return CFG_TEST + base

    def finish(self):
        for rel, table in sorted(self.table.items()):
            for statement in sorted(table):
                if (rel, statement) in self.used:
                    continue
                raise MoveError(
                    f"recorded import for {rel}: {statement} is recorded, but this "
                    "move emits no such import"
                )


def _recorded_lines(recorded, rel, uses):
    """`_lines`, with the recorded lists applied to each statement."""
    return _recorded_imports(recorded, rel, _lines(uses))


def _recorded_imports(recorded, rel, imports):
    """`file_imports`, with the recorded lists applied to each statement."""
    lines = (recorded.emit(rel, line) for line in imports)
    return [line for line in lines if line is not None]


def _state(files, base_root, rel):
    if rel not in files:
        if b"\r\n" in (base_root / rel).read_bytes():
            raise MoveError(f"{rel}: CRLF line endings are not supported")
        text = _read_text(base_root / rel, rel)
        lines = text.split("\n")
        starts, position = [], 0
        for line in lines:
            starts.append(position)
            position += len(line) + 1
        files[rel] = {
            "text": text,
            "lines": lines,
            "line_starts": starts,
            "keep": [True] * len(lines),
            "cuts": {},
            "inserts": {},
        }
    return files[rel]


def _line_of(state, offset):
    index = bisect.bisect_right(state["line_starts"], offset) - 1
    return max(0, min(index, len(state["lines"]) - 1))


def _remove_intervals(state, intervals):
    """Remove item spans; full-line spans also take one blank neighbour line."""
    lines = state["lines"]
    for start, end in sorted(intervals):
        first_idx = _line_of(state, start)
        last_idx = _line_of(state, max(start, end - 1))
        first_start = state["line_starts"][first_idx]
        last_start = state["line_starts"][last_idx]
        col_start = start - first_start
        col_end = end - last_start
        prefix = lines[first_idx][:col_start]
        suffix = lines[last_idx][col_end:]
        if prefix.strip() == "" and suffix.strip() == "":
            for line_index in range(first_idx, last_idx + 1):
                state["keep"][line_index] = False
            if last_idx + 1 < len(lines) and lines[last_idx + 1].strip() == "":
                state["keep"][last_idx + 1] = False
            elif first_idx > 0 and lines[first_idx - 1].strip() == "":
                state["keep"][first_idx - 1] = False
            continue
        if first_idx == last_idx:
            state["cuts"].setdefault(first_idx, []).append((col_start, col_end))
            continue
        state["cuts"].setdefault(first_idx, []).append(
            (col_start, len(lines[first_idx]))
        )
        for line_index in range(first_idx + 1, last_idx):
            state["cuts"].setdefault(line_index, []).append((0, len(lines[line_index])))
        state["cuts"].setdefault(last_idx, []).append((0, col_end))
    for line_index, cuts in state["cuts"].items():
        if not state["keep"][line_index]:
            continue
        merged = []
        for start, end in sorted(cuts):
            if merged and start <= merged[-1][1]:
                merged[-1] = (merged[-1][0], max(merged[-1][1], end))
            else:
                merged.append((start, end))
        text = lines[line_index]
        for start, end in reversed(merged):
            head, tail = text[:start], text[end:]
            # Only whitespace that touched the removed span goes: the rest of
            # the line can be inside another item's string.
            if not tail.strip():
                head, tail = head.rstrip(), ""
            elif not head.strip():
                head, tail = "", tail.lstrip()
            text = head + tail
        if text.strip():
            lines[line_index] = text
        else:
            state["keep"][line_index] = False


def _rustfmt_staged(stage, outputs):
    """Format the staged outputs in place and return them as rustfmt left them.

    rustfmt reorders `use` lines and adds trailing commas, both of which change
    the hashes the artifacts record, so it must run before the stage is scanned.
    It follows `mod` declarations, so a file outside *outputs* that changes
    means the tree was not formatted to begin with: refused, not rewritten.
    """
    before = {
        path: path.read_text(encoding="utf-8") for path in Path(stage).rglob("*.rs")
    }
    targets = [str(Path(stage) / rel) for rel in sorted(outputs)]
    try:
        run_ = subprocess.run(
            ["rustfmt", "--edition", "2024", *targets], capture_output=True, text=True
        )
    except OSError as exc:
        raise MoveError(f"rustfmt could not run: {exc}") from exc
    if run_.returncode != 0:
        raise MoveError(f"rustfmt failed: {run_.stderr.strip()}")
    written = {Path(stage) / rel for rel in outputs}
    for path, text in sorted(before.items()):
        if path not in written and path.read_text(encoding="utf-8") != text:
            raise MoveError(
                f"not rustfmt-clean before the move: {path.relative_to(stage)}"
            )
    return {rel: (Path(stage) / rel).read_text(encoding="utf-8") for rel in outputs}


def _require_gate_pass(base_root, stage, derived):
    """Refuse a result CI would reject, while nothing is written yet."""
    docs = (
        ("--move-map", {"renames": derived["renames"]}),
        (
            "--delta",
            {
                "additions": derived["additions"],
                "changes": derived["changes"],
                "removals": derived["removals"],
            },
        ),
        ("--visibility", derived["visibility"]),
    )
    with tempfile.TemporaryDirectory(prefix="move-store-gate-") as folder:
        argv = ["verify", "--base", str(base_root), "--root", str(stage)]
        for flag, doc in docs:
            path = Path(folder) / f"{flag[2:]}.json"
            try:
                _write_json(path, doc)
            except (OSError, UnicodeError) as exc:
                raise MoveError(f"nothing was moved, a write failed: {exc}") from exc
            argv += [flag, str(path)]
        errors = io.StringIO()
        with contextlib.redirect_stdout(io.StringIO()):
            with contextlib.redirect_stderr(errors):
                status = GATE.main(argv)
    if status:
        raise MoveError(
            "result fails the conservation gate: " + errors.getvalue().strip()
        )


def _redundant_imports(entries, base_items, base_tokens):
    """{file: [the `use` item]} for the destination imports a move makes redundant.

    `use super::row_flag_true;` in an area file and a `fn row_flag_true` that
    lands beside it are one name bound twice, so the import has to go with the
    move. Only the import of the moved item itself: one `use` whose single bound
    name is the item's name, at the path the item had in its own module. A glob
    binds no name the gate can read, and `as _` binds none at all, so neither is
    taken for one.

    The import has to resolve to the moved item, not to its name. A module and a
    leaf name are not an item: `use super::Alpha;` can name the `struct Alpha`
    that supplied a type a resident signature reads, and a `fn Alpha` that moves
    in is another item under that name, so taking the import out loses the type.
    So the path the import names must be declared by one base item and no other.
    A `pub use` re-exports the name for the modules that read it, so removing it
    is a change of its own; the line stays and the gate refuses the collision.
    """
    uses = {}
    for other in base_items:
        if other["kind"] == "use":
            uses.setdefault(other["module"], []).append(other)
    found = {}
    for entry in entries:
        item, module = entry["item"], entry["module"]
        if module == STORE_MODULE or item["kind"] not in IMPORTABLE_KINDS:
            continue
        path = f"{item['module']}::{_name(item)}"
        if len([o for o in base_items if GATE._target_path(o) == path]) != 1:
            continue
        for use in uses.get(module, []):
            if GATE._visibility_records(base_tokens[use["key"]]):
                continue
            bound, globs = GATE._use_bindings(module, base_tokens[use["key"]])
            if globs or len(bound) != 1:
                continue
            name, target = next(iter(bound.items()))
            if name != _name(item) or target != path:
                continue
            found.setdefault(use["file"], []).append(use)
    return found


def build(base_root, out_root, config, rustfmt=False):
    base_root, out_root = Path(base_root), Path(out_root)
    _preflight_root(base_root, "--base")
    if not (base_root / STORE_ROOT_REL).is_file():
        raise MoveError(f"--base has no {STORE_ROOT_REL}: {base_root}")
    _preflight_root(out_root, "--root")
    if not (out_root / STORE_ROOT_REL).is_file():
        raise MoveError(f"--root has no {STORE_ROOT_REL}: {out_root}")
    base_items, base_tokens = _scan(base_root)
    by_key = {item["key"]: item for item in base_items}
    entries, seen = [], set()
    for spec in config["items"]:
        key = spec["key"]
        if key in seen:
            raise MoveError(f"duplicate item: {key} is listed more than once")
        seen.add(key)
        item = by_key.get(key)
        if item is None:
            raise MoveError(f"unknown item: {key} is not in the base inventory")
        if item["kind"] not in MOVABLE_KINDS:
            raise MoveError(
                f"cannot move {key}: kind '{item['kind']}' is not a named item"
            )
        if item["module"] == spec["module"]:
            raise MoveError(f"no move: {key} already lives in {spec['module']}")
        if item["kind"] == "impl" and spec["visibility"]:
            raise MoveError(
                f"cannot set a visibility on {key}: an impl block takes none"
            )
        entries.append({**spec, "item": item})

    recorded = _Recorded(config["recorded"])

    existing, inline = {STORE_MODULE}, set()
    for item in base_items:
        if item["kind"] != "mod":
            continue
        path = item["module"] + "::" + _tail(item)
        existing.add(path)
        if _module_close(base_root, item, base_tokens)[0] == "{":
            inline.add(path)

    groups, appended = {}, set()
    for entry in entries:
        groups.setdefault(entry["file"], []).append(entry)
    for rel, group in sorted(groups.items()):
        module = group[0]["module"]
        base_exists, _ = _check_no_symlink(base_root, rel, "--base")
        out_exists, out_info = _check_no_symlink(out_root, rel, "--root")
        if not base_exists and not out_exists:
            continue
        if out_exists and stat.S_ISLNK(out_info.st_mode):
            raise MoveError(f"target file is a symlink: {rel}")
        if not base_exists:
            raise MoveError(
                f"target file exists: {rel} is in --root only; every output is built "
                "from --base"
            )
        if module not in existing:
            raise MoveError(
                f"target file exists: {rel} is not a module the base tree declares; "
                "a populated destination is a module it already loads"
            )
        # Any file the base tree declares keeps its own lines, whether or not it
        # holds an item yet: a file that holds only comments is still a file
        # somebody wrote, and the slice goes after it.
        appended.add(rel)
    declarations, planned = {}, set()
    for module in sorted({entry["module"] for entry in entries}):
        node = module
        while node != STORE_MODULE:
            if node in inline:
                raise MoveError(
                    f"{node} is an inline module: a file at its conventional path "
                    "would not be compiled"
                )
            node = node.rpartition("::")[0]
        chain, node = [], module
        while node != STORE_MODULE and node not in existing and node not in planned:
            parent, _, leaf = node.rpartition("::")
            chain.append((parent, leaf))
            node = parent
        for parent, leaf in reversed(chain):
            planned.add(parent + "::" + leaf)
            declarations.setdefault(_file_for_module(parent), []).append(leaf)

    root_uses, module_uses = [], {}
    for entry in entries:
        root_vis, module_vis = IMPORT_FORMS[entry["import"]]
        if root_vis is None:
            continue
        name = _name(entry["item"])
        parent, _, leaf = entry["module"].rpartition("::")
        if parent == STORE_MODULE:
            root_uses.append((leaf, name, f"{root_vis} self::{leaf}::{name};"))
        elif parent == STORE_MODULE + "::migration":
            root_uses.append(("migration", name, f"{root_vis} self::migration::{name};"))
            module_uses.setdefault(_file_for_module(parent), []).append(
                (leaf, name, f"{module_vis} self::{leaf}::{name};")
            )
        else:
            raise MoveError(
                f"{entry['item']['key']}: {entry['module']} is nested too deep for a "
                "re-export chain (root, migration.rs, migration/<file>.rs)"
            )

    files, source_texts = {}, {}
    intervals = {}
    for entry in entries:
        item = entry["item"]
        state = _state(files, base_root, item["file"])
        source_texts[item["file"]] = state["text"]
        tokens = base_tokens[item["key"]]
        intervals.setdefault(item["file"], []).append((tokens[0].start, tokens[-1].end))
    # A destination that already imports the item cannot keep the line: the
    # import and the block would bind one name twice. It is the move that makes
    # the import redundant, and only the import of this item itself goes.
    redundant = _redundant_imports(entries, base_items, base_tokens)
    for rel, uses in sorted(redundant.items()):
        _state(files, base_root, rel)
        for use in uses:
            tokens = base_tokens[use["key"]]
            intervals.setdefault(rel, []).append((tokens[0].start, tokens[-1].end))
    for rel, spans in intervals.items():
        _remove_intervals(files[rel], spans)

    root = _state(files, base_root, STORE_ROOT_REL)
    mod_leaves = declarations.get(STORE_ROOT_REL, [])
    if mod_leaves:
        block = [f"mod {leaf};" for leaf in sorted(mod_leaves)]
        anchor = 0
        pad = True
        if config["mod_anchor"]:
            item = by_key.get(config["mod_anchor"])
            if (
                item is None
                or item["kind"] != "mod"
                or item["file"] != STORE_ROOT_REL
                or item["module"] != STORE_MODULE
            ):
                raise MoveError(
                    f"mod_anchor: {config['mod_anchor']} is not a root module declaration"
                )
            anchor = _module_close(base_root, item, base_tokens)[1]
            pad = False
        else:
            anchor = _last_end(
                base_root,
                base_items,
                base_tokens,
                STORE_ROOT_REL,
                STORE_MODULE,
                ("mod",),
                production_only=True,
            )
            if anchor:
                pad = False
            else:
                anchor = _before_first_item(base_items, base_tokens)
        _insert(root, anchor - 1, 0, pad, block)
    root_lines = _recorded_lines(recorded, STORE_ROOT_REL, root_uses)
    if root_lines:
        anchor = _last_end(
            base_root, base_items, base_tokens, STORE_ROOT_REL, STORE_MODULE, ("use",)
        )
        anchor = (
            anchor
            or _last_end(
                base_root,
                base_items,
                base_tokens,
                STORE_ROOT_REL,
                STORE_MODULE,
                ("mod",),
                production_only=True,
            )
            or _before_first_item(base_items, base_tokens)
        )
        _insert(root, anchor - 1, 1, True, root_lines)

    created = {}
    for rel, leaves in sorted(declarations.items()):
        if rel == STORE_ROOT_REL:
            continue
        block = [f"mod {leaf};" for leaf in sorted(leaves)]
        uses = _recorded_lines(recorded, rel, module_uses.get(rel, []))
        base_has, _ = _check_no_symlink(base_root, rel, "--base")
        out_has, _ = _check_no_symlink(out_root, rel, "--root")
        if not base_has and not out_has:
            created[rel] = [block] + ([uses] if uses else [])
            continue
        state = _state(files, base_root, rel)
        module = _module_for_file(rel)
        anchor = _last_end(base_root, base_items, base_tokens, rel, module, ("mod",))
        if anchor:
            _insert(state, anchor - 1, 0, False, block)
        else:
            first_use = _first_line(base_items, rel, module, "use")
            if first_use:
                _insert(state, first_use - 2 if first_use > 1 else -1, 0, True, block)
            else:
                _insert(state, len(state["lines"]) - 1, 0, True, block)
        if uses:
            _insert(state, len(state["lines"]) - 1, 1, True, uses)

    source_texts.update(
        {rel: state["text"] for rel, state in files.items() if rel not in source_texts}
    )
    outputs = {}
    for rel, state in sorted(files.items()):
        outputs[rel] = _render(state)
    for rel, blocks in sorted(created.items()):
        outputs[rel] = _assemble(blocks)
    for rel, group in sorted(groups.items()):
        # A parent that also receives items keeps its `mod` and re-export lines.
        blocks = list(created.get(rel, []))
        imports = _recorded_imports(recorded, rel, config["imports"].get(rel, []))
        if imports:
            blocks.append(imports)
        for entry in group:
            blocks.append(_emit_item(entry, base_tokens, source_texts))
        if rel in appended:
            # An existing destination keeps its own lines: the slice follows
            # them, so every resident item keeps its text, its key and its hash.
            state = _state(files, base_root, rel)
            for order, block in enumerate(blocks):
                _insert(state, len(state["lines"]) - 1, 2 + order, True, block)
            outputs[rel] = _render(state)
        else:
            outputs[rel] = _assemble(blocks)

    # Every recorded statement must have named a line this run emits: a list
    # that has drifted from the config would otherwise stop applying silently.
    recorded.finish()

    for rel, text in sorted(outputs.items()):
        exists, info = _check_no_symlink(out_root, rel, "--root")
        if exists and not stat.S_ISREG(info.st_mode):
            raise MoveError(f"target path is not a regular file: {rel}")
        # Outputs are built from --base, so writing one over a --root file that
        # has moved on would drop those edits, and every check reads --base.
        base_exists, _ = _check_no_symlink(base_root, rel, "--base")
        current = (out_root / rel).read_bytes() if exists else None
        original = (base_root / rel).read_bytes() if base_exists else None
        if current != original:
            raise MoveError(f"--root {rel} differs from --base; refusing to overwrite")

    result = {
        "entries": entries,
        "base_items": base_items,
        "base_tokens": base_tokens,
        "by_key": by_key,
        "removals": [
            {
                "key": use["key"],
                "from_hash": use["hash"],
                "reason": f"{use['module']} imports the item the move puts there",
            }
            for _, uses in sorted(redundant.items())
            for use in uses
        ],
        "files": sorted(set(created) | set(files) | set(groups)),
        "items": sorted(groups),
        "outputs": outputs,
    }
    with tempfile.TemporaryDirectory(prefix="move-store-stage-") as stage:
        _copy_tree_for_scan(out_root, stage)
        for rel, text in sorted(outputs.items()):
            path = Path(stage) / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8", newline="\n")
        if rustfmt:
            # The scanner refuses `#[path]`, which rustfmt would follow.
            _scan(stage)
            outputs.update(_rustfmt_staged(stage, outputs))
        after_items, after_tokens = _scan(stage)
        try:
            refusals, edges = SPLIT.find_import_edges(stage)
            cycles = SPLIT.find_cycles(edges)
        except SPLIT.VerifierError as exc:
            raise MoveError(f"module import rule could not run: {exc}") from exc
        if refusals or cycles:
            messages = list(refusals) + [
                f"import cycle between child modules: {', '.join(members)}"
                for members in cycles
            ]
            raise MoveError(
                "result fails the module import rule: " + "; ".join(messages)
            )
        derived = artifacts(
            result, after_items, after_tokens, config
        )
        _require_gate_pass(base_root, stage, derived)
    result["derived"] = derived
    return result


def _first_line(base_items, rel, module, kind):
    found = []
    for item in base_items:
        if item["file"] == rel and item["module"] == module and item["kind"] == kind:
            found.append(item["line"])
    return min(found) if found else 0


def _context_lookup(items, tokens_by_key):
    root = STORE_MODULE
    module_inner = {}
    mod_decls = {}
    for item in items:
        tokens = tokens_by_key[item["key"]]
        start = tokens[0].start if tokens and tokens[0].start is not None else 0
        if item["kind"] == "inner_attr":
            if SPLIT._is_semantic_inner_attr(tokens):
                module_inner.setdefault(item["module"], []).append((start, tuple(tokens)))
        elif item["kind"] == "mod":
            name = SPLIT._normalized_ident_text(item["key"].rsplit("::", 1)[-1])
            child = f"{item['module']}::{name}" if item["module"] else name
            mod_pos = next(
                (index for index, token in enumerate(tokens) if token.text == "mod"),
                None,
            )
            prefix = tuple(tokens[:mod_pos]) if mod_pos is not None else ()
            mod_decls.setdefault(child, (start, item["module"], prefix))
    declared = {}

    def context_at(module, start):
        if module == root:
            base = ()
        else:
            if module not in declared:
                info = mod_decls.get(module)
                if info is None:
                    declared[module] = ()
                else:
                    mod_start, parent, prefix = info
                    declared[module] = context_at(parent, mod_start) + prefix
            base = declared[module]
        extra = []
        for inner_start, tokens in module_inner.get(module, ()):
            if inner_start < start:
                extra.extend(tokens)
        return base + tuple(extra)

    return context_at


def _context_digest(context):
    return SPLIT.hash_tokens([], (), context)


def artifacts(result, after_items, after_tokens, config):
    """Map, delta and visibility, read back from the two inventories."""
    base_items, base_tokens = result["base_items"], result["base_tokens"]
    by_key = result["by_key"]
    base_keys = {item["key"] for item in base_items}
    moved, renames = {}, {}
    for entry in result["entries"]:
        item = entry["item"]
        tail = _tail(item)
        candidates = [
            other
            for other in after_items
            if other["kind"] == item["kind"]
            and other["module"] == entry["module"]
            and _tail(other) == tail
        ]
        if len(candidates) != 1:
            raise MoveError(
                f"{item['key']}: the result tree holds {len(candidates)} matching "
                f"items in {entry['module']}; expected exactly one"
            )
        target = candidates[0]
        if target["key"] in base_keys:
            raise MoveError(f"{target['key']}: the destination key is not new")
        moved[item["key"]] = target
        renames[item["key"]] = target["key"]

    new_keys = {target["key"] for target in moved.values()}
    additions = []
    for other in after_items:
        key = other["key"]
        if key in base_keys or key in new_keys:
            continue
        if other["kind"] not in ADDED_KINDS:
            raise MoveError(
                f"unexpected item: {key} (kind {other['kind']}) is in the result tree "
                "and is not a mod or use item"
            )
        additions.append({"key": key, "hash": other["hash"]})
    additions.sort(key=lambda entry: entry["key"])

    after_hashes = {other["key"]: other["hash"] for other in after_items}
    for item in base_items:
        key = item["key"]
        if key in moved or item["kind"] in ADDED_KINDS:
            continue
        if after_hashes.get(key) != item["hash"]:
            raise MoveError(
                f"unmoved item changed: {key} (is the tree rustfmt-clean?)"
            )

    base_context = _context_lookup(base_items, base_tokens)
    after_context = _context_lookup(after_items, after_tokens)
    changes = []
    for old_key in sorted(moved):
        before, target = by_key[old_key], moved[old_key]
        if before["hash"] == target["hash"]:
            continue
        if GATE.strip_visibility(base_tokens[old_key]) != GATE.strip_visibility(
            after_tokens[target["key"]]
        ):
            raise MoveError(
                f"{target['key']}: the move changed more than its visibility tokens"
            )
        before_ctx = base_context(
            before["module"], base_tokens[old_key][0].start
        )
        target_ctx = after_context(
            target["module"], after_tokens[target["key"]][0].start
        )
        if _context_digest(before_ctx) != _context_digest(target_ctx):
            raise MoveError(
                f"{target['key']}: the move changed module context, not just "
                "visibility tokens"
            )
        if GATE._visibility_records(base_tokens[old_key]) == GATE._visibility_records(
            after_tokens[target["key"]]
        ):
            raise MoveError(
                f"{target['key']}: the move's hash changed without a visibility change"
            )
        changes.append(
            {
                "from_key": old_key,
                "to_key": target["key"],
                "from_hash": before["hash"],
                "to_hash": target["hash"],
                "reason": config["reason"],
            }
        )

    visibility = {}
    for entry in result["entries"]:
        before = entry["item"]
        listed = {}
        if entry["visibility"] is not None and before["kind"] != "impl":
            listed[_name(before)] = entry["visibility"]
        for name in sorted(entry["members"]):
            listed[name] = entry["members"][name]
        if not listed:
            continue
        declared = {
            name for _, name, _ in GATE._visibility_records(base_tokens[before["key"]])
        }
        for name, value in sorted(listed.items()):
            if value == "" and name not in declared:
                raise MoveError(
                    f'visibility {before["key"]}:{name} is "" and the base item '
                    "declares no such visibility to remove"
                )
        visibility[moved[before["key"]]["key"]] = listed
    return {
        "renames": dict(sorted(renames.items())),
        "additions": additions,
        "changes": changes,
        "removals": result["removals"],
        "visibility": dict(sorted(visibility.items())),
    }


def _preflight_artifact(path):
    """A `.json` file reached through no symlink and no `..`.

    Only a link directly under `/` is followed: that is the machine's own
    layout (macOS `/var`, `/tmp`), not something a caller can plant.
    """
    if ".." in Path(path).parts:
        raise MoveError(f"artifact path must not contain '..': {path}")
    target = Path(os.path.abspath(path))
    if target.suffix != ".json":
        raise MoveError(f"artifact path must end in .json: {path}")
    for candidate in [target, *target.parents]:
        if candidate.parent != candidate.parent.parent and candidate.is_symlink():
            raise MoveError(f"refusing to write through a symlink: {candidate}")


def _write_json(path, doc):
    target = Path(path)
    if target.is_symlink():
        raise MoveError(f"refusing to write through a symlink: {target}")
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(
        json.dumps(doc, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
        newline="\n",
    )


def _restore(originals, missing_dirs):
    for path, data in originals.items():
        try:
            if data is not None:
                path.write_bytes(data)
            elif path.is_file():
                path.unlink()
        except OSError as exc:
            print(f"move-store-items: could not restore {path}: {exc}", file=sys.stderr)
    for directory in missing_dirs:
        try:
            directory.rmdir()
        except OSError:
            pass  # never created, or no longer empty


def run(base, root, config, map_path, delta_path, visibility_path, rustfmt=False):
    base_root, out_root = Path(base), Path(root)
    document = load_config(config)
    artifact_paths = (map_path, delta_path, visibility_path)
    for path in artifact_paths:
        _preflight_artifact(path)
    if len({os.path.abspath(path) for path in artifact_paths}) != 3:
        raise MoveError("the three artifact paths must be distinct")
    result = build(base_root, out_root, document, rustfmt)
    derived = result["derived"]
    artifacts_ = (
        (map_path, {"renames": derived["renames"]}),
        (
            delta_path,
            {
                "additions": derived["additions"],
                "changes": derived["changes"],
                "removals": derived["removals"],
            },
        ),
        (visibility_path, derived["visibility"]),
    )
    targets = [out_root / rel for rel in result["outputs"]]
    targets += [Path(path) for path, _ in artifacts_]
    originals = {
        path: path.read_bytes() if path.is_file() else None for path in targets
    }
    missing_dirs = sorted(
        {parent for path in targets for parent in path.parents if not parent.exists()},
        key=lambda parent: len(parent.parts),
        reverse=True,
    )
    try:
        for rel, text in sorted(result["outputs"].items()):
            _write_tree_file(out_root, rel, text)
        for path, doc in artifacts_:
            _write_json(path, doc)
    except BaseException as exc:
        _restore(originals, missing_dirs)
        if not isinstance(exc, Exception):
            raise
        raise MoveError(f"nothing was moved, a write failed: {exc}") from exc
    return result, derived


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--base", required=True, help="source root to read")
    parser.add_argument("--root", required=True, help="source root to write")
    parser.add_argument("--config", required=True)
    parser.add_argument("--move-map", required=True)
    parser.add_argument("--delta", required=True)
    parser.add_argument("--visibility", required=True)
    parser.add_argument(
        "--rustfmt",
        action="store_true",
        help="format the result before recording it, as CI requires",
    )
    args = parser.parse_args(argv)
    try:
        result, derived = run(
            args.base,
            args.root,
            args.config,
            args.move_map,
            args.delta,
            args.visibility,
            args.rustfmt,
        )
    except MoveError as exc:
        print(f"move-store-items: {exc}", file=sys.stderr)
        return 1
    for old_key, new_key in derived["renames"].items():
        print(f"moved: {old_key} -> {new_key}")
    for key in derived["additions"]:
        print(f"added: {key['key']}")
    for entry in derived["removals"]:
        print(f"removed: {entry['key']}")
    for file_rel in result["items"]:
        print(f"wrote: {file_rel}")
    print(
        f"move-store-items: OK ({len(derived['renames'])} moved, "
        f"{len(derived['additions'])} added, {len(derived['changes'])} changed, "
        f"{len(derived['removals'])} removed)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
