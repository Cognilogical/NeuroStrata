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
      }
    }

``import`` selects one row of the plan's import table and emits both halves: the
root statement, and the ``migration.rs`` re-export for a file under
``migration/``. ``file_imports`` are the destination file's own imports: one-line
``use`` statements, in the order given.

Placement follows the plan's declaration and file rules. Every emitted module
declaration is a bare ``mod <name>;``, with no visibility, attribute or ``///``
comment, because each of those is hashed into every item the module declares. A
new file gets no ``//!`` line. Module declarations stay above the ``use`` groups,
and each slice's imports become one blank-line-separated group appended to the
file. In the root, ``mod_anchor`` names the existing declaration to insert the
new one after, so a slice can sit beside the module block instead of at the end
of the file.

    move-store-items.py --base <root> --root <root> --config <json> \
        --move-map <map.json> --delta <delta.json> --visibility <visibility.json>

``--base`` is read and ``--root`` is written. They are the same directory for an
in-place move, and different for a rehearsal against a copy. Nothing outside the
two paths named by the config is read or written, and no artifact is written when
a check fails, so a refused run leaves no half-description of a tree.

Refused, because a slice must not guess: an item key absent from the base
inventory, a key listed twice, a target whose module held items at base, an
existing target file, a target under ``mod.rs``, an item kind that is not a
named item, a visibility on an ``impl``, a member that matches no declaration or
more than one, a visibility that removes nothing, and an unexpected non-``mod``,
non-``use`` item in the result. Two-level nesting is the supported depth: a
re-export chain runs root, ``migration.rs``, ``migration/<file>.rs``.

Name, trait-method and macro resolution stay with rustc, clippy, the tests and
the reviewers; this script moves text and states what the scanner saw.
"""
import argparse
import importlib.util
import json
import re
import sys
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
    "cfg_test_pub_use": ("#[cfg(test)] pub use", "#[cfg(test)] pub use"),
    "none": (None, None),
}
DEFAULT_IMPORT = "none"
DEFAULT_REASON = "visibility"
VISIBILITY = re.compile(r"^(?:pub|pub\(.+\))?$")
IMPORT_LINE = re.compile(r"^(?:#\[cfg\(test\)\] )?(?:pub(?:\([^()]*\))? )?use .+;$")
TARGET_FILE = re.compile(r"^src/store/ladybug/(?:[A-Za-z0-9_]+/)*[A-Za-z0-9_]+\.rs$")
TOP_KEYS = frozenset({"items", "file_imports", "reason", "mod_anchor"})
ITEM_KEYS = frozenset({"key", "file", "visibility", "members", "import"})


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


def _scan(root):
    try:
        return SPLIT._scan_root_with_tokens(str(root))
    except SPLIT.VerifierError as exc:
        raise MoveError(str(exc)) from exc


def _declaration(tokens):
    """(existing visibility or None, index of the first token past it)."""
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
    visibility = None
    if index < len(tokens) and tokens[index].text == "pub":
        cursor = index + 1
        if cursor < len(tokens) and tokens[cursor].text == "(":
            close = SPLIT.match_delim(tokens, cursor)
            visibility = "pub(" + "".join(t.text for t in tokens[cursor + 1 : close - 1]) + ")"
            cursor = close
        else:
            visibility = "pub"
        index = cursor
    return visibility, index


def _body_range(tokens, label):
    """(first, last) token index inside the item's body braces."""
    _, index = _declaration(tokens)
    angle = 0
    while index < len(tokens):
        text = tokens[index].text
        if text in ("(", "["):
            index = SPLIT.match_delim(tokens, index)
            continue
        if text == "<":
            angle += 1
        elif text == ">":
            angle -= 1
        elif text == "{" and angle <= 0:
            return index + 1, SPLIT.match_delim(tokens, index) - 1
        elif text == ";":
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


def _member(tokens, name, label):
    """(index of the member's declaration, the token the line starts with)."""
    start, end = _body_range(tokens, label)
    found = []
    if name.startswith("."):
        try:
            position = int(name[1:])
        except ValueError as exc:
            raise MoveError(f"{label}: tuple field {name!r} is not a position") from exc
        for index, place in sorted(GATE._tuple_fields(tokens).items()):
            if place == position and start <= index < end:
                found.append((index, tokens[index].text))
    else:
        for index in _statement_level(tokens, start, end):
            token = tokens[index]
            if token.kind != "ident":
                continue
            if token.text == name and index + 1 < end and tokens[index + 1].text == ":":
                found.append((index, name))
            elif token.text == "fn" and index + 1 < end and tokens[index + 1].text == name:
                found.append((index, "fn"))
    if not found:
        raise MoveError(f"{label}: {name} is not a member of the item")
    if len(found) > 1:
        raise MoveError(
            f"{label}: {name} matches {len(found)} declarations; refusing to guess"
        )
    return found[0]


def _rewrite(body, rel, expected, visibility, label):
    """Set the visibility on one line of the span, leaving the rest byte-identical."""
    if rel < 0 or rel >= len(body):
        raise MoveError(f"{label}: the declaration sits outside the item span")
    line = body[rel]
    indent = len(line) - len(line.lstrip(" "))
    rest = line[indent:]
    existing = ""
    if rest.startswith("pub"):
        if rest.startswith("pub("):
            depth, close = 0, None
            for offset, char in enumerate(rest):
                if char == "(":
                    depth += 1
                elif char == ")":
                    depth -= 1
                    if depth == 0:
                        close = offset + 1
                        break
            if close is None:
                raise MoveError(f"{label}: unbalanced visibility on its declaration line")
            existing = rest[:close]
        else:
            existing = "pub"
        rest = rest[len(existing):].lstrip(" ")
    if not rest.startswith(expected):
        raise MoveError(
            f"{label}: expected `{expected}` on the declaration line, "
            f"found {rest[:40]!r}"
        )
    if not existing and not visibility:
        return line
    prefix = f"{visibility} " if visibility else ""
    return line[:indent] + prefix + rest


def _emit_item(entry, base_tokens, source_lines):
    item = entry["item"]
    tokens = base_tokens[item["key"]]
    first, last = tokens[0].line, tokens[-1].line
    source = source_lines[item["file"]]
    body = list(source[first - 1 : last])
    while body and not body[-1].strip():
        body.pop()
    if not body:
        raise MoveError(f"{item['key']}: the item span is empty")
    edits = {}
    if entry["visibility"] is not None and item["kind"] != "impl":
        _, index = _declaration(tokens)
        rel = tokens[index].line - first
        edits[rel] = _rewrite(
            body, rel, tokens[index].text, entry["visibility"], item["key"]
        )
    for name in sorted(entry["members"]):
        index, expected = _member(tokens, name, item["key"])
        rel = tokens[index].line - first
        edits[rel] = _rewrite(
            body, rel, expected, entry["members"][name], f"{item['key']}:{name}"
        )
    for rel, text in edits.items():
        body[rel] = text
    return body


def _insert(state, anchor, order, pad, block):
    state["inserts"].setdefault(anchor, []).append((order, pad, list(block)))


def _render(state):
    """The file's lines with deletions dropped and insertions rendered.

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


def _last_end(base_items, base_tokens, rel, module, kinds):
    """1-based end line of the last item of *kinds* in *rel*, else 0."""
    found = 0
    for item in base_items:
        if item["file"] != rel or item["module"] != module or item["kind"] not in kinds:
            continue
        found = max(found, base_tokens[item["key"]][-1].line)
    return found


def _lines(uses):
    """Import statements in name order, so a group reads the same every slice."""
    return [line for _, line in sorted(uses)]


def _state(files, base_root, rel):
    if rel not in files:
        try:
            lines = (base_root / rel).read_text(encoding="utf-8").split("\n")
        except OSError as exc:
            raise MoveError(f"cannot read {rel}: {exc}") from exc
        files[rel] = {"lines": lines, "keep": [True] * len(lines), "inserts": {}}
    return files[rel]


def build(base_root, out_root, config):
    if not (base_root / STORE_ROOT_REL).is_file():
        raise MoveError(f"--base has no {STORE_ROOT_REL}: {base_root}")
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

    groups = {}
    for entry in entries:
        groups.setdefault(entry["file"], []).append(entry)
    for rel, group in sorted(groups.items()):
        module = group[0]["module"]
        if any(item["module"] == module for item in base_items):
            raise MoveError(
                f"populated target module: {module} holds items in the base tree"
            )
        if (base_root / rel).exists() or (out_root / rel).exists():
            raise MoveError(f"target file exists: {rel}")

    existing = {STORE_MODULE}
    for item in base_items:
        if item["kind"] == "mod":
            existing.add(item["module"] + "::" + _tail(item))
    declarations, planned = {}, set()
    for module in sorted({entry["module"] for entry in entries}):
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
            root_uses.append((name, f"{root_vis} self::{leaf}::{name};"))
        elif parent == STORE_MODULE + "::migration":
            root_uses.append((name, f"{root_vis} self::migration::{name};"))
            module_uses.setdefault(_file_for_module(parent), []).append(
                (name, f"{module_vis} self::{leaf}::{name};")
            )
        else:
            raise MoveError(
                f"{entry['item']['key']}: {entry['module']} is nested too deep for a "
                "re-export chain (root, migration.rs, migration/<file>.rs)"
            )

    files = {}
    source_lines = {}
    for entry in entries:
        item = entry["item"]
        if item["file"] not in source_lines:
            source_lines[item["file"]] = _state(files, base_root, item["file"])["lines"]
        state = _state(files, base_root, item["file"])
        first, last = base_tokens[item["key"]][0].line, base_tokens[item["key"]][-1].line
        for index in range(first - 1, last):
            state["keep"][index] = False
        if last < len(state["lines"]) and not state["lines"][last].strip():
            state["keep"][last] = False
        elif first > 1 and not state["lines"][first - 2].strip():
            state["keep"][first - 2] = False

    root = _state(files, base_root, STORE_ROOT_REL)
    mod_leaves = declarations.get(STORE_ROOT_REL, [])
    if mod_leaves:
        block = [f"mod {leaf};" for leaf in sorted(mod_leaves)]
        anchor = _last_end(base_items, base_tokens, STORE_ROOT_REL, STORE_MODULE, ("mod",))
        pad = False
        if config["mod_anchor"]:
            item = by_key.get(config["mod_anchor"])
            if item is None or item["kind"] != "mod" or item["file"] != STORE_ROOT_REL:
                raise MoveError(
                    f"mod_anchor: {config['mod_anchor']} is not a root module declaration"
                )
            anchor = base_tokens[item["key"]][-1].line
        if anchor:
            _insert(root, anchor - 1, 0, pad, block)
        else:
            anchor = _last_end(
                base_items, base_tokens, STORE_ROOT_REL, STORE_MODULE, MOVABLE_KINDS
            )
            _insert(root, anchor - 1 if anchor else -1, 0, True, block)
    if root_uses:
        anchor = _last_end(base_items, base_tokens, STORE_ROOT_REL, STORE_MODULE, ("use",))
        if anchor:
            _insert(root, anchor - 1, 1, True, _lines(root_uses))
        else:
            _insert(root, -1, 1, True, _lines(root_uses))

    created = {}
    for rel, leaves in sorted(declarations.items()):
        if rel == STORE_ROOT_REL:
            continue
        block = [f"mod {leaf};" for leaf in sorted(leaves)]
        uses = _lines(module_uses.get(rel, []))
        if not (base_root / rel).exists():
            created[rel] = [block, uses]
            continue
        state = _state(files, base_root, rel)
        module = _module_for_file(rel)
        anchor = _last_end(base_items, base_tokens, rel, module, ("mod",))
        if anchor:
            _insert(state, anchor - 1, 0, False, block)
        else:
            _insert(state, -1, 0, True, block)
        if uses:
            anchor = _last_end(base_items, base_tokens, rel, module, ("use",))
            _insert(state, anchor - 1 if anchor else -1, 1, True, uses)

    for rel, state in sorted(files.items()):
        path = out_root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(_render(state), encoding="utf-8", newline="\n")
    for rel, blocks in sorted(created.items()):
        path = out_root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(_assemble(blocks), encoding="utf-8", newline="\n")
    for rel, group in sorted(groups.items()):
        blocks = []
        imports = config["imports"].get(rel, [])
        if imports:
            blocks.append(imports)
        for entry in group:
            blocks.append(_emit_item(entry, base_tokens, source_lines))
        path = out_root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(_assemble(blocks), encoding="utf-8", newline="\n")
    return {
        "entries": entries,
        "base_items": base_items,
        "base_tokens": base_tokens,
        "by_key": by_key,
        "files": sorted(set(created) | {rel for rel in files}),
        "items": sorted(groups),
    }


def artifacts(result, out_root, config):
    """Map, delta and visibility, read back from the two inventories."""
    base_items, base_tokens = result["base_items"], result["base_tokens"]
    by_key = result["by_key"]
    after_items, after_tokens = _scan(out_root)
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
        "visibility": dict(sorted(visibility.items())),
    }


def _write_json(path, doc):
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(
        json.dumps(doc, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
        newline="\n",
    )


def run(base, root, config, map_path, delta_path, visibility_path):
    base_root, out_root = Path(base), Path(root)
    document = load_config(config)
    result = build(base_root, out_root, document)
    derived = artifacts(result, out_root, document)
    _write_json(map_path, {"renames": derived["renames"]})
    _write_json(
        delta_path,
        {"additions": derived["additions"], "changes": derived["changes"]},
    )
    _write_json(visibility_path, derived["visibility"])
    return result, derived


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--base", required=True, help="source root to read")
    parser.add_argument("--root", required=True, help="source root to write")
    parser.add_argument("--config", required=True)
    parser.add_argument("--move-map", required=True)
    parser.add_argument("--delta", required=True)
    parser.add_argument("--visibility", required=True)
    args = parser.parse_args(argv)
    try:
        result, derived = run(
            args.base,
            args.root,
            args.config,
            args.move_map,
            args.delta,
            args.visibility,
        )
    except MoveError as exc:
        print(f"move-store-items: {exc}", file=sys.stderr)
        return 1
    for old_key, new_key in derived["renames"].items():
        print(f"moved: {old_key} -> {new_key}")
    for key in derived["additions"]:
        print(f"added: {key['key']}")
    for file_rel in result["items"]:
        print(f"wrote: {file_rel}")
    print(
        f"move-store-items: OK ({len(derived['renames'])} moved, "
        f"{len(derived['additions'])} added, {len(derived['changes'])} changed)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
