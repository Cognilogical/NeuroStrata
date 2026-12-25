#!/usr/bin/env python3
"""Conservation gate for store production moves (Refs #877 #878 #879).

A green run proves: (1) every base item appears exactly once, at its mapped key,
with the same token hash, unless a `changes` entry names both hashes; (2) a
listed change differs only in visibility tokens, at declaration position; (3)
the only new items are `mod` and `use` items, each listed with its hash; (4) no
current item is claimed twice; (5) a moved item lands in a module that held no
items at base; (6) every move-map, addition and change entry is used; (7) every
receiving module is declared by a `mod` chain from `store::ladybug`, and each
link is a `mod x;` that loads a file rather than an inline `mod x { }`; (8) a
newly added destination `mod` carries no attributes and no visibility; (9) a
moved item keeps the module gate (`#[cfg(..)]`, `#![cfg(..)]`) it had at base; (10) no `mod.rs` sits
under `src/store/ladybug/`; (11) every `pub` group in declaration position is
the base list with the `--visibility` file applied, exactly.

Rule 11 records each `pub` group as (offset, name, visibility). The offset
counts the tokens the visibility-stripped stream keeps, so a record is pinned to
its declaration: a `pub` that moves to another field or method has another
offset even when its name is unchanged, while a `pub` inserted ahead of an
existing one shifts nothing. The name is the following identifier, skipping
declaration keywords; `.0`, `.1` … for a tuple-struct field, which has no name
of its own; or failing both the following token. A raw identifier such as
`r#async` is always a name and keeps its prefix, as its item key does. A `(`
directly after `pub` restricts the visibility only when it starts `crate`,
`self`, `super` or `in`; `pub (u8, u8)` is a plain `pub` on a tuple type.

`--visibility` is required in both modes, so rule 11 cannot be switched off.

`--base` is a source root: the tree the slice starts from. A manifest is not
accepted, because a manifest generated from any tree proves nothing about the
real base.

Only `src/store/ladybug.rs` and `src/store/ladybug/**/*.rs` are examined.
Anything added outside them is invisible to this gate, and is left to the
reviewer and the compiler.

`verify-store-split.py` parses and hashes the items; this script never
re-implements that parser. Name, trait-method and macro resolution stay with
`rustc`, clippy, the tests and two reviewers who read every listed addition.

    verify-store-move.py --base <root> --root . \
        --move-map <map.json> --delta <delta.json> --visibility <visibility.json>
    verify-store-move.py ci --base-ref <ref> [--root .]

`ci` is opt-in by marker: a change that adds or modifies
`docs/superpowers/plans/*-move-map.json` (with its siblings `*-move-delta.json`
and `*-move-visibility.json`) verifies HEAD, read from `git archive HEAD`,
against the merge base with that map, delta and visibility file. A change that
deletes a marker fails, and so does deleting or editing the delta or visibility
file of a marker it leaves unchanged. Any `mod.rs` under `src/store/ladybug/` at
HEAD fails, marker or no marker. A re-land slips past every marker: it re-applies
moved source while the merged marker stays unchanged, so ci fails when an item
key is a rename target of a retained marker, present at HEAD and absent at the
merge base while the merge base has its old key again, unless a marker of this
change names it. A modified marker whose
`renames` did not change arms nothing.

A change that arms no marker fails when a base item leaves its file and another
file that is not `cfg(test)` gains it: the same kind with the same key apart from
the module, or the same tokens apart from visibility. In a slice, an added `use`
may not be a glob or an `as` rename, apart from a private `use super::*;` in a
module the slice creates.

Known limit: adding or removing a method
in an already-moved `impl` changes that block's key, so the re-land rule cannot
see the block come back. Any other change prints `no store slice in this change`
and exits 0.
"""
import argparse
import importlib.util
import json
import re
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

MARKER = re.compile(r"^docs/superpowers/plans/[^/]+-move-map\.json$")
SIBLING = re.compile(
    r"^docs/superpowers/plans/[^/]+-move-(?:delta|visibility)\.json$"
)
STORE_MODULE = "store::ladybug"
ADDED_KINDS = ("mod", "use")
REMOVABLE_KINDS = ("mod", "use")
GATE_IDENTS = frozenset({"cfg", "cfg_attr", "path"})
CHANGE_FIELDS = {"from_key", "to_key", "from_hash", "to_hash", "reason"}
REMOVAL_FIELDS = {"key", "from_hash", "reason"}
DELTA_SECTION_KEYS = frozenset({"additions", "changes", "removals"})
# Descriptive keys that committed deltas already carry.
DELTA_METADATA_KEYS = frozenset(
    {"schema_version", "issue", "milestone", "base_commit", "description", "upstream"}
)
VISIBILITY = re.compile(r"^(?:pub|pub\(.+\))?$")
# The only identifiers that turn `pub (..)` into a restriction on a visibility.
RESTRICTIONS = frozenset({"crate", "in", "self", "super"})
# Tokens that stand between a visibility and the name it applies to.
VISIBILITY_KEYWORDS = frozenset(
    {
        "as", "async", "const", "crate", "default", "dyn", "enum", "extern", "fn",
        "for", "impl", "in", "let", "macro_rules", "mod", "mut", "ref", "self",
        "Self", "static", "struct", "super", "trait", "type", "union", "unsafe",
        "use", "where",
    }
)


class MoveError(Exception):
    pass


def _load_split():
    path = Path(__file__).resolve().with_name("verify-store-split.py")
    spec = importlib.util.spec_from_file_location("verify_store_split", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SPLIT = _load_split()


def _strict_object(pairs):
    seen = {}
    for key, value in pairs:
        if key in seen:
            raise MoveError(f"duplicate JSON key: {key}")
        seen[key] = value
    return seen


def _read_json(path, label):
    target = Path(path)
    if not target.is_file():
        raise MoveError(f"missing {label}: {target}")
    try:
        text = target.read_text(encoding="utf-8")
        return json.loads(
            text,
            object_pairs_hook=_strict_object,
            parse_constant=lambda value: (_ for _ in ()).throw(
                MoveError(f"non-JSON number in {label}: {value}")
            ),
        )
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise MoveError(f"cannot read {label} {target}: {exc}") from exc


def _is_hash(value):
    return isinstance(value, str) and len(value) == 64 and all(
        char in "0123456789abcdef" for char in value
    )


def load_move_map(path):
    doc = _read_json(path, "move-map")
    if not isinstance(doc, dict) or not isinstance(doc.get("renames"), dict):
        raise MoveError("malformed move-map: expected an object with a 'renames' object")
    renames = {}
    for old, new in doc["renames"].items():
        if not isinstance(old, str) or not isinstance(new, str) or not old or not new:
            raise MoveError("malformed move-map: renames must map non-empty strings")
        renames[old] = new
    return renames


def load_delta(path):
    doc = _read_json(path, "delta")
    if not isinstance(doc, dict):
        raise MoveError("malformed delta: top level must be a JSON object")
    unknown = sorted(set(doc) - DELTA_SECTION_KEYS - DELTA_METADATA_KEYS)
    if unknown:
        raise MoveError(f"unknown delta section: {unknown[0]}")
    for section in ("additions", "changes"):
        if not isinstance(doc.get(section), list):
            raise MoveError(f"malformed delta: {section} must be a list")
    removals_doc = doc.get("removals", [])
    if not isinstance(removals_doc, list):
        raise MoveError("malformed delta: removals must be a list")
    additions, changes, removals = {}, {}, {}
    for index, entry in enumerate(doc["additions"]):
        if not isinstance(entry, dict) or set(entry) != {"key", "hash"}:
            raise MoveError(f"malformed delta addition {index}: expected key and hash")
        if not isinstance(entry["key"], str) or not entry["key"] or not _is_hash(entry["hash"]):
            raise MoveError(f"malformed delta addition {index}: invalid key or hash")
        if entry["key"] in additions:
            raise MoveError(f"duplicate delta addition: {entry['key']}")
        additions[entry["key"]] = entry["hash"]
    for index, entry in enumerate(doc["changes"]):
        if not isinstance(entry, dict) or set(entry) != CHANGE_FIELDS:
            raise MoveError(f"malformed delta change {index}: expected {sorted(CHANGE_FIELDS)}")
        if not all(isinstance(entry[field], str) and entry[field] for field in CHANGE_FIELDS):
            raise MoveError(f"malformed delta change {index}: empty field")
        if not _is_hash(entry["from_hash"]) or not _is_hash(entry["to_hash"]):
            raise MoveError(f"malformed delta change {index}: invalid hash")
        if entry["from_key"] in changes:
            raise MoveError(f"duplicate delta change: {entry['from_key']}")
        changes[entry["from_key"]] = entry
    for index, entry in enumerate(removals_doc):
        key_label = (
            entry.get("key", f"#{index}") if isinstance(entry, dict) else f"#{index}"
        )
        if not isinstance(entry, dict) or set(entry) != REMOVAL_FIELDS:
            raise MoveError(
                f"malformed delta removal {key_label}: expected {sorted(REMOVAL_FIELDS)}"
            )
        if not all(isinstance(entry[field], str) and entry[field] for field in REMOVAL_FIELDS):
            raise MoveError(f"malformed delta removal {key_label}: empty field")
        if not _is_hash(entry["from_hash"]):
            raise MoveError(f"malformed delta removal {key_label}: invalid hash")
        if entry["key"] in removals:
            raise MoveError(f"duplicate delta removal: {entry['key']}")
        removals[entry["key"]] = entry
    return additions, changes, removals


def load_visibility(path):
    """{item key: {declared name: visibility}} from an expected-visibility file."""
    doc = _read_json(path, "visibility")
    if not isinstance(doc, dict):
        raise MoveError("malformed visibility: top level must be a JSON object")
    entries = {}
    for key, members in doc.items():
        if not key:
            raise MoveError("malformed visibility: item keys must be non-empty")
        if not isinstance(members, dict):
            raise MoveError(
                f"malformed visibility {key}: expected an object of name -> visibility"
            )
        listed = {}
        for name, value in members.items():
            if not name or not isinstance(value, str) or not VISIBILITY.match(
                _compact(value)
            ):
                raise MoveError(
                    f'malformed visibility {key}:{name}: expected "", "pub" or "pub(..)"'
                )
            listed[name] = value
        entries[key] = listed
    return entries


def _scan(root):
    try:
        return SPLIT._scan_root_with_tokens(str(root))
    except SPLIT.VerifierError as exc:
        raise MoveError(str(exc)) from exc


def load_base(path):
    """Return (items, tokens) for the base source root."""
    if not Path(path).is_dir():
        raise MoveError(f"--base must be a source root directory, not a file: {path}")
    return _scan(path)


def _bare(text):
    """An identifier without its raw prefix: `r#cfg` names `cfg`."""
    return text[2:] if text.startswith("r#") else text


def _attribute_start(tokens, index):
    """Index of the `[` of an attribute starting at *index*, else `None`."""
    if tokens[index].text != "#":
        return None
    bracket = index + 1
    if bracket < len(tokens) and tokens[bracket].text == "!":
        bracket += 1
    return bracket if bracket < len(tokens) and tokens[bracket].text == "[" else None


def _signature_commas(tokens):
    """Indexes of a trailing comma closing a `fn` parameter list.

    rustfmt adds one when it wraps a signature that a wider visibility made too
    long. Nowhere else is a trailing comma dropped: `(1,)` is not `(1)`.
    """
    found, skip_to = set(), 0
    for index in range(len(tokens) - 2):
        if index < skip_to:
            continue
        opaque = _attribute_start(tokens, index)
        if tokens[index].text == "!":
            opaque = index + 1
            if tokens[opaque].kind == "ident":
                opaque += 1  # the name in `macro_rules! name`
        if opaque is not None and opaque < len(tokens) and tokens[opaque].text in ("(", "[", "{"):
            skip_to = SPLIT.match_delim(tokens, opaque)
            continue
        if tokens[index].text != "fn" or tokens[index + 1].kind != "ident":
            continue
        if tokens[index + 2].text not in ("(", "<"):
            continue
        angle, cursor = 0, index + 2
        while cursor < len(tokens):
            text = tokens[cursor].text
            if text == "(" and angle == 0:
                close = SPLIT.match_delim(tokens, cursor)
                if tokens[close - 2].text == ",":
                    found.add(close - 2)
                break
            if text in ("(", "[", "{"):
                # A const expression inside `<..>` is always delimited, and its
                # `<` or `>` compares. Outside them the signature has no list.
                if angle == 0:
                    break
                cursor = SPLIT.match_delim(tokens, cursor)
                continue
            if text == "<":
                angle += 1
            elif text == ">":  # `->` is one token
                angle -= 1
            cursor += 1
    return found


def _is_use_item(tokens):
    """Whether the item is a `use` declaration, past its attributes and visibility."""
    index = 0
    while index < len(tokens):
        if tokens[index].kind == "doc":
            index += 1
            continue
        bracket = _attribute_start(tokens, index)
        if bracket is not None:
            index = SPLIT.match_delim(tokens, bracket)
            continue
        text = tokens[index].text
        if text == "pub":
            index += 1
            if index < len(tokens) and tokens[index].text == "(" and _restriction(tokens, index):
                index = SPLIT.match_delim(tokens, index)
            continue
        return text == "use"
    return False


def _use_group_commas(tokens):
    """Indexes of a trailing comma before the `}` of a multi-line `use` group.

    rustfmt wraps a `use` that a widened visibility made too long and adds that
    comma. Anywhere else a comma is a token of the code, so it stays.
    """
    found = set()
    if not _is_use_item(tokens):
        return found
    for index, token in enumerate(tokens):
        if token.text != "{":
            continue
        close = SPLIT.match_delim(tokens, index)
        comma = close - 2
        if (
            comma > index
            and tokens[comma].text == ","
            # The closing brace's own line, not the line of what follows it.
            and tokens[close - 1].line != tokens[comma].line
        ):
            found.add(comma)
    return found


def strip_visibility(tokens):
    """(text, joint) of every token, with each declaration-position `pub`/`pub(..)` removed.

    Jointness is kept: `>>` and `> >` are different macro arguments.

    Attributes, macro invocations and `macro_rules!` bodies are copied out
    verbatim: inside them
    a `pub` token is an argument or a body token, not a visibility modifier, so
    stripping it there would hide a real change. The one comma that rustfmt
    adds to a wrapped signature or to a wrapped `use` group is dropped as well.
    """
    return _strip_and_record(tokens)[0]


def _restriction(tokens, index):
    """Whether the `(` at *index* restricts a visibility, rather than starting a type."""
    if index + 1 >= len(tokens):
        return False
    first = tokens[index + 1]
    return first.kind == "ident" and _bare(first.text) in RESTRICTIONS


def _angle_close(tokens, index):
    """The index after the `>` that closes the `<` at *index*."""
    depth, cursor = 0, index
    while cursor < len(tokens):
        text = tokens[cursor].text
        if text == "<":
            depth += 1
        elif text == ">":
            depth -= 1
            if depth == 0:
                return cursor + 1
        elif text in ("(", "[", "{"):
            cursor = SPLIT.match_delim(tokens, cursor)
            continue
        cursor += 1
    return cursor


def _field_lead(tokens, start, end):
    """The first real token of the field at *start*, past its docs and attributes."""
    cursor = start
    while cursor < end:
        if tokens[cursor].kind == "doc":
            cursor += 1
            continue
        bracket = _attribute_start(tokens, cursor)
        if bracket is not None:
            cursor = SPLIT.match_delim(tokens, bracket)
            continue
        return cursor
    return cursor


def _field_starts(tokens, start, end):
    """Indexes of the fields in a tuple-struct body, past their docs and attributes."""
    if start >= end:
        return []
    bounds, cursor, angle = [start], start, 0
    while cursor < end:
        text = tokens[cursor].text
        if text in ("(", "[", "{"):
            cursor = SPLIT.match_delim(tokens, cursor)
            continue
        if text == "<":
            angle += 1
        elif text == ">":
            angle -= 1
        elif text == "," and angle <= 0 and cursor + 1 < end:
            bounds.append(cursor + 1)
        cursor += 1
    limits = bounds[1:] + [end]
    leads = [_field_lead(tokens, begin, limit) for begin, limit in zip(bounds, limits)]
    return [lead for lead in leads if lead < end]


def _tuple_fields(tokens):
    """{index of a tuple-struct field's first token: its position}."""
    fields, index = {}, 0
    while index < len(tokens):
        if tokens[index].text != "struct":
            index += 1
            continue
        cursor = index + 1
        if cursor < len(tokens) and tokens[cursor].kind == "ident":
            cursor += 1
        if cursor < len(tokens) and tokens[cursor].text == "<":
            cursor = _angle_close(tokens, cursor)
        if cursor < len(tokens) and tokens[cursor].text == "(":
            close = SPLIT.match_delim(tokens, cursor)
            for position, start in enumerate(_field_starts(tokens, cursor + 1, close - 1)):
                fields[start] = position
        index += 1
    return fields


def _record_name(tokens, index):
    """The name the `pub` group ending at *index* applies to."""
    cursor = index
    while cursor < len(tokens):
        candidate = tokens[cursor]
        if candidate.kind == "ident" and (
            candidate.text.startswith("r#")
            or _bare(candidate.text) not in VISIBILITY_KEYWORDS
        ):
            return candidate.text
        if candidate.text in (";", "{", "(", ")", ",", ":"):
            break
        cursor += 1
    return tokens[index].text if index < len(tokens) else ""


def _strip_and_record(tokens):
    """One walk for rules 2 and 11: (stripped texts, visibility records).

    Each record is (offset, name, visibility). The offset counts the tokens the
    stripped stream keeps, so a record is pinned to its declaration position:
    a `pub` that moves to another field, method or item has another offset even
    when its name is unchanged, and inserting a `pub` ahead of one does not
    shift it.
    """
    texts, records, index = [], [], 0
    dropped = _signature_commas(tokens) | _use_group_commas(tokens)
    fields = _tuple_fields(tokens)
    while index < len(tokens):
        text = tokens[index].text
        if index in dropped:
            # `>,` marks `>` joint; give it the spacing the comma leaves behind.
            texts[-1] = (texts[-1][0], tokens[index].joint)
            index += 1
            continue
        bracket = _attribute_start(tokens, index)
        if bracket is not None:
            close = SPLIT.match_delim(tokens, bracket)
            texts.extend((token.text, token.joint) for token in tokens[index:close])
            index = close
            continue
        if text == "!":
            texts.append((text, tokens[index].joint))
            index += 1
            if index < len(tokens) and tokens[index].kind == "ident":
                texts.append((tokens[index].text, tokens[index].joint))
                index += 1
            if index < len(tokens) and tokens[index].text in ("(", "[", "{"):
                close = SPLIT.match_delim(tokens, index)
                texts.extend((token.text, token.joint) for token in tokens[index:close])
                index = close
            continue
        if text == "pub":
            offset = len(texts)
            position = fields.get(index)
            index += 1
            if index < len(tokens) and tokens[index].text == "(" and _restriction(tokens, index):
                close = SPLIT.match_delim(tokens, index)
                visibility = "pub(" + " ".join(t.text for t in tokens[index + 1 : close - 1]) + ")"
                index = close
            else:
                visibility = "pub"
            name = f".{position}" if position is not None else _record_name(tokens, index)
            records.append((offset, name, _compact(visibility)))
            continue
        texts.append((text, tokens[index].joint))
        index += 1
    return texts, records


def _compact(text):
    """A visibility without its spacing: `pub ( super )` is `pub(super)`."""
    return "".join(text.split())


def _visibility_records(tokens):
    """(offset, name, visibility) for every `pub` group in declaration position.

    A `pub` inside an attribute, a macro invocation or a `macro_rules!` body is
    an argument or a body token, not a visibility, so it is skipped.
    """
    return _strip_and_record(tokens)[1]


def _render(records):
    if not records:
        return "nothing"
    return ", ".join(f"@{offset} {name}={visibility}" for offset, name, visibility in records)


def _visibility_failures(entries, base_tokens, current_tokens, claimed):
    """Rule 11: head visibility is the base records with only the file's entries applied.

    A record is expected at every `pub` group the base has, at the offset the
    base pins it to, so an unlisted widening, narrowing or move fails even when
    the name is unchanged. The file names a base-private declaration to widen
    it, and `""` takes a record away.
    """
    failures = []
    for new_key in sorted(claimed):
        old_key = claimed[new_key]
        base_records = _visibility_records(base_tokens[old_key])
        head_records = _visibility_records(current_tokens[new_key])
        listed = entries.get(new_key, {})
        base_names = {name for _, name, _ in base_records}
        head_at = {}
        for offset, name, _ in head_records:
            head_at.setdefault(name, []).append(offset)
        for name in sorted(listed):
            if name not in base_names and name not in head_at:
                failures.append(
                    f"unused visibility entry: {new_key}:{name} (neither tree "
                    "declares such a visibility)"
                )
        expected = [
            (offset, name, _compact(listed[name]) if name in listed else visibility)
            for offset, name, visibility in base_records
        ]
        for name in sorted(listed):
            if name in base_names:
                continue
            expected.extend(
                (offset, name, _compact(listed[name])) for offset in head_at.get(name, [])
            )
        expected = sorted(record for record in expected if record[2])
        head_records = sorted(head_records)
        if expected != head_records:
            failures.append(
                f"visibility: {new_key}: the visibility file predicts {_render(expected)}, "
                f"the tree has {_render(head_records)}"
            )
    for key in sorted(entries):
        if key not in claimed:
            failures.append(f"unused visibility entry: {key} (not a conserved item)")
    return failures


def _mod_rs_failures(root):
    """Rule 10: no `mod.rs` below `src/store/ladybug/`, which the layout scan allows."""
    child = Path(root) / SPLIT.LAYOUT_CHILD_DIR_REL
    if not child.is_dir():
        return []
    root = Path(root)
    return [
        f"nested module root: {path.relative_to(root).as_posix()} is forbidden; "
        f"the module root is {SPLIT.LAYOUT_ROOT_REL}"
        for path in SPLIT._collect_child_rs_files(root, child)
        if path.name == "mod.rs"
    ]


def _attribute_tokens(tokens):
    """The texts of every `#[cfg..]`, `#![cfg..]` and `#[path..]` attribute."""
    texts, index = [], 0
    while index < len(tokens):
        start = _attribute_start(tokens, index)
        if start is None:
            index += 1
            continue
        close = SPLIT.match_delim(tokens, start)
        attribute = [token.text for token in tokens[index:close]]
        if any(_bare(text) in GATE_IDENTS for text in attribute):
            texts.extend(attribute)
        index = close
    return texts


def _inner_gate(items, tokens, module):
    """The `#![cfg..]` attributes at the top of *module*'s own file."""
    texts = []
    for key, item in items.items():
        if item["kind"] == "inner_attr" and item["module"] == module:
            texts.extend(_attribute_tokens(tokens[key]))
    return texts


def _module_gate(module, items, tokens):
    """The tokens that gate *module*: every ancestor file plus every `mod` link.

    `None` when the chain is not declared under `store::ladybug`, which the
    declaration rules report on their own.
    """
    chain, node = [], module
    while node.startswith(STORE_MODULE + "::"):
        parent = node.rpartition("::")[0]
        key = f"mod:{parent}::{node[len(parent) + 2:]}"
        if key not in tokens:
            return None
        chain.append((node, key))
        node = parent
    if node != STORE_MODULE:
        return None
    chain.append((STORE_MODULE, None))
    gate = []
    for name, key in reversed(chain):
        if key is not None:
            gate.extend(_attribute_tokens(tokens[key]))
        gate.extend(_inner_gate(items, tokens, name))
    return tuple(gate)


def _test_only(item, items, tokens):
    """Whether `cfg(test)` gates the item, itself or through any enclosing module."""
    gated = [tokens[item["key"]]]
    module = item["module"]
    while module.startswith(STORE_MODULE):
        gated.extend(
            tokens[key]
            for key, other in items.items()
            if other["kind"] == "inner_attr" and other["module"] == module
        )
        parent, _, leaf = module.rpartition("::")
        link = tokens.get(f"mod:{parent}::{leaf}")
        if link is not None:
            gated.append(link)
        module = parent
    # The `!` of an inner attribute is not part of its predicate.
    return any(
        SPLIT._is_test_only([token for token in part if token.text != "!"])
        for part in gated
    )


def _key_tail(item):
    """The item key without its kind and module."""
    return item["key"][len(f"{item['kind']}:{item['module']}::") :]


def _unmarked_moves(base_path, head_path):
    """Base items that left their file and turned up in another production file.

    For a change that arms no marker. An item key includes its module, so a moved
    item always gets a new key: a match is the same kind with the same
    module-stripped key, or the same visibility-stripped tokens. `mod` and `use`
    items are left out, since a slice may add them anyway.
    """
    base_items, base_tokens = load_base(base_path)
    head_items, head_tokens = _scan(head_path)
    base = {item["key"]: item for item in base_items}
    head = {item["key"]: item for item in head_items}
    base_places = {(item["file"], item["key"]) for item in base_items}
    head_places = {(item["file"], item["key"]) for item in head_items}
    gained = [
        item
        for item in head_items
        if item["kind"] not in ADDED_KINDS
        and (item["file"], item["key"]) not in base_places
        and not _test_only(item, head, head_tokens)
    ]
    by_key, by_tokens = {}, {}
    for item in gained:
        by_key.setdefault((item["kind"], _key_tail(item)), []).append(item)
        stripped = tuple(strip_visibility(head_tokens[item["key"]]))
        by_tokens.setdefault((item["kind"], stripped), []).append(item)
    failures = []
    for old_key, item in sorted(base.items()):
        if item["kind"] in ADDED_KINDS or (item["file"], old_key) in head_places:
            continue
        stripped = tuple(strip_visibility(base_tokens[old_key]))
        matches = by_key.get((item["kind"], _key_tail(item)), []) + by_tokens.get(
            (item["kind"], stripped), []
        )
        for target in matches:
            if target["file"] != item["file"]:
                failures.append(
                    f"unmarked move: {old_key} left {item['file']} and {target['key']} "
                    f"appeared in {target['file']}; a move needs a move-map marker"
                )
                break
    return failures


def _import_failure(item, tokens, base_modules):
    """Why an added `use` can change name resolution, or `None`.

    The one glob a slice needs is a private `use super::*;` in a module it
    creates, which gives the moved code the names it had.
    """
    texts, index = [], 0
    while index < len(tokens):
        bracket = _attribute_start(tokens, index)
        if bracket is not None:
            index = SPLIT.match_delim(tokens, bracket)
            continue
        if tokens[index].kind != "doc":
            texts.append(tokens[index].text)
        index += 1
    if "*" not in texts and "as" not in texts:
        return None
    if "".join(texts) == "usesuper::*;" and item["module"] not in base_modules:
        return None
    return (
        f"added import: {item['key']} is a glob or a rename; only `use super::*;` "
        "in a module this slice creates may be a glob"
    )


def _item_tokens_only(tokens):
    """*tokens* without attributes and macro bodies, which declare no module."""
    kept, index = [], 0
    while index < len(tokens):
        bracket = _attribute_start(tokens, index)
        if bracket is not None:
            index = SPLIT.match_delim(tokens, bracket)
            continue
        if tokens[index].text == "!":
            index += 1
            if index < len(tokens) and tokens[index].kind == "ident":
                index += 1  # the name in `macro_rules! name`
            if index < len(tokens) and tokens[index].text in ("(", "[", "{"):
                index = SPLIT.match_delim(tokens, index)
            continue
        kept.append(tokens[index])
        index += 1
    return kept


def _inline_mods(root, items, item_tokens):
    """Keys of `mod` items written `mod x { .. }`, which load no file."""
    caches, inline = {}, set()
    for key, item in items.items():
        if item["kind"] != "mod":
            continue
        rel = item["file"]
        if rel not in caches:
            caches[rel] = _item_tokens_only(
                SPLIT.tokenize((Path(root) / rel).read_text(encoding="utf-8"))
            )
        tokens = caches[rel]
        leaf = _bare(key.rsplit("::", 1)[-1])
        line = item_tokens[key][-1].line  # the declared name
        if any(
            tokens[index].text == "mod"
            and tokens[index + 1].line == line
            and _bare(tokens[index + 1].text) == leaf
            and tokens[index + 2].text == "{"
            for index in range(len(tokens) - 2)
        ):
            inline.add(key)
    return inline


def _unreachable(items, inline):
    """{key: why} for items whose `mod` chain from the store root does not load them."""
    lost = {}
    for key, item in items.items():
        node = item["module"]
        # The file that must hold the next declaration up: an inline module
        # loads nothing, so what it declares sits in its own file.
        source = item["file"]
        while node.startswith(STORE_MODULE + "::"):
            parent, _, leaf = node.rpartition("::")
            link = f"mod:{parent}::{leaf}"
            declaration = items.get(link)
            if declaration is None:
                lost[key] = f"nothing declares '{link}'"
                break
            if link in inline and declaration["file"] != source:
                lost[key] = f"'{link}' is an inline module, so {source} is not loaded"
                break
            source = declaration["file"]
            node = parent
    return lost


def _declaration_failures(dest, current, base_keys, tokens, inline):
    """Rules 7 and 8: the receiving module is declared by `mod x;`, unattributed."""
    failures, chain = [], dest
    while chain != STORE_MODULE and chain.startswith(STORE_MODULE + "::"):
        parent, _, leaf = chain.rpartition("::")
        key = f"mod:{parent}::{leaf}"
        item = current.get(key)
        if item is None or item["kind"] != "mod":
            failures.append(f"orphan module: {dest} is not declared by '{key}' in module {parent}")
            return failures
        if key in inline:
            failures.append(
                f"orphan module: {dest} is declared by '{key}', an inline module that loads "
                f"no file; a file destination needs 'mod {leaf};'"
            )
            return failures
        if key not in base_keys and "#" in [token.text for token in tokens[key]]:
            failures.append(
                f"new module declaration {key} must carry no attributes "
                "(no #[cfg(..)], no #[path]) so moved code cannot be compiled out"
            )
        if key not in base_keys and _visibility_records(tokens[key]):
            failures.append(
                f"new module declaration {key} must carry no visibility; a `pub(..) mod "
                f"{leaf};` is hashed into every item it declares"
            )
        chain = parent
    if chain != STORE_MODULE:
        failures.append(f"module outside {STORE_MODULE}: {dest}")
    return failures


def _removal_failures(removals, renames, additions, changes, base, base_tokens, current, current_items, current_tokens):
    """Validate each `removals` entry; return (failures, covered base keys).

    An entry covers its own item only: whatever else a removed module held
    still has to be accounted for by a rename or a change.

    An entry is refused unless it names a base item of kind `mod` or `use`, is
    in neither `renames` nor `changes` nor `additions`, its `from_hash` matches
    the base item, and no current item has that key. A `mod` entry additionally
    requires the module to be test-only at base with no current item in it or
    below. A `use` entry
    requires its enclosing module to be test-only at base and empty at head; the
    root is never emptied, so a root `use` is refused.
    """
    failures, covered = [], set()
    for key in sorted(removals):
        entry = removals[key]
        item = base.get(key)
        if item is None:
            failures.append(f"unused removal: {key} (not a base item)")
            continue
        valid = True
        if key in renames:
            failures.append(f"removal {key} is also in the move-map; a removed item cannot be renamed")
            valid = False
        if key in changes:
            failures.append(f"removal {key} is also in the changes list; a removed item cannot be changed")
            valid = False
        if key in additions:
            failures.append(f"removal {key} conflicts with a same-key addition")
            valid = False
        if entry["from_hash"] != item["hash"]:
            failures.append(
                f"removal {key}: from_hash {entry['from_hash']} does not match "
                f"the base item hash {item['hash']}"
            )
            valid = False
        if key in current:
            failures.append(f"removal {key}: item is still present at head")
            valid = False
        if item["kind"] not in REMOVABLE_KINDS:
            failures.append(
                f"removal {key} has kind '{item['kind']}'; only 'mod' and 'use' items may be removed"
            )
            valid = False
        elif item["kind"] == "mod":
            leaf = key.rsplit("::", 1)[-1]
            module = f"{item['module']}::{leaf}" if item["module"] else leaf
            if not _test_only(item, base, base_tokens):
                failures.append(f"removal {key}: module {module} is not test-only at base")
                valid = False
            prefix = module + "::"
            if any(
                c["module"] == module or c["module"].startswith(prefix)
                for c in current_items
            ):
                failures.append(
                    f"removal {key}: module {module} is populated at head; "
                    "only an emptied test-only module may be removed"
                )
                valid = False
        else:  # kind == "use"
            module = item["module"]
            if module == STORE_MODULE:
                failures.append(
                    f"removal {key}: a root use cannot be removed; the root is never emptied"
                )
                valid = False
            else:
                parent, _, leaf = module.rpartition("::")
                mod_key = f"mod:{parent}::{leaf}"
                mod_item = base.get(mod_key)
                if mod_item is None or not _test_only(mod_item, base, base_tokens):
                    failures.append(
                        f"removal {key}: enclosing module {module} is not test-only at base"
                    )
                    valid = False
                prefix = module + "::"
                if any(
                    c["module"] == module or c["module"].startswith(prefix)
                    for c in current_items
                ):
                    failures.append(
                        f"removal {key}: enclosing module {module} is populated at head"
                    )
                    valid = False
        if valid:
            covered.add(key)
    return failures, covered


def verify(base_path, root, renames, additions, changes, removals, visibility):
    base_items, base_tokens = load_base(base_path)
    current_items, current_tokens = _scan(root)
    base = {item["key"]: item for item in base_items}
    current = {item["key"]: item for item in current_items}
    if len(current) != len(current_items):
        raise MoveError("duplicate item key in the current tree")
    base_modules = {item["module"] for item in base_items}
    failures, claimed, used, destinations = _mod_rs_failures(root), {}, set(), set()

    removal_failures, covered = _removal_failures(
        removals, renames, additions, changes,
        base, base_tokens, current, current_items, current_tokens,
    )
    failures.extend(removal_failures)

    for item in sorted(base_items, key=lambda entry: entry["key"]):
        if item["key"] in covered:
            continue
        old_key = item["key"]
        new_key = renames.get(old_key, old_key)
        change = changes.get(old_key)
        if change is not None:
            used.add(("changes", old_key))
            if change["to_key"] != new_key:
                failures.append(
                    f"change {old_key}: to_key {change['to_key']} does not match the "
                    f"move-map target {new_key}"
                )
                continue
        target = current.get(new_key)
        if target is None:
            failures.append(f"missing item: {new_key} (base item {old_key})")
            continue
        if new_key in claimed:
            failures.append(f"duplicate item: {new_key} is claimed by both {claimed[new_key]} and {old_key}")
            continue
        claimed[new_key] = old_key
        if new_key != old_key:
            used.add(("renames", old_key))
        if change is not None:
            if item["hash"] != change["from_hash"]:
                failures.append(f"change {old_key}: from_hash does not match the base tree (base has {item['hash']})")
            elif target["hash"] != change["to_hash"]:
                failures.append(f"change {new_key}: to_hash does not match the current tree (tree has {target['hash']})")
            elif target["hash"] == item["hash"]:
                failures.append(f"stale change: {new_key} still has its base hash")
            elif not current_tokens.get(new_key):
                failures.append(f"change {new_key}: cannot read the current tokens")
            elif strip_visibility(base_tokens[old_key]) != strip_visibility(current_tokens[new_key]):
                failures.append(
                    f"change {new_key}: base and current items differ beyond visibility tokens"
                )
        elif target["hash"] != item["hash"]:
            failures.append(
                f"changed item: {new_key} hashes to {target['hash']}, the base item to "
                f"{item['hash']}, and the delta lists no change for it"
            )
        if target["module"] != item["module"]:
            destinations.add(target["module"])
            if target["module"] in base_modules:
                failures.append(
                    f"populated module: {new_key} moves into {target['module']}, which held "
                    "items in the base tree"
                )
            source_gate = _module_gate(item["module"], base, base_tokens)
            dest_gate = _module_gate(target["module"], current, current_tokens)
            if source_gate is not None and dest_gate is not None and source_gate != dest_gate:
                failures.append(
                    f"gated module: {new_key} moves from {item['module']} into "
                    f"{target['module']}, gated by {' '.join(dest_gate)}, while the source "
                    f"module is gated by {' '.join(source_gate) or 'nothing'}"
                )

    for item in current_items:
        key = item["key"]
        if key in claimed:
            continue
        digest = additions.get(key)
        if digest is None:
            failures.append(
                f"unlisted item: {key} (kind {item['kind']}) is absent from the base "
                "tree and is not a listed addition"
            )
            continue
        used.add(("additions", key))
        if digest != item["hash"]:
            failures.append(f"addition {key}: listed hash does not match the current tree (tree has {item['hash']})")
        elif item["kind"] not in ADDED_KINDS:
            failures.append(f"addition {key} has kind '{item['kind']}'; only 'mod' and 'use' items may be added")
        elif item["kind"] == "use":
            failure = _import_failure(item, current_tokens[key], base_modules)
            if failure:
                failures.append(failure)

    for old_key in sorted(renames):
        if ("renames", old_key) not in used:
            failures.append(f"unused move-map entry: {old_key} -> {renames[old_key]} (not a base item that moved)")
    for key in sorted(additions):
        if ("additions", key) not in used:
            failures.append(f"unused addition: {key} (not an added item in the tree)")
    for key in sorted(changes):
        if ("changes", key) not in used:
            failures.append(f"unused change: {key} (not a base item)")
    inline = _inline_mods(root, current, current_tokens)
    # A conserved item hashes the same whether or not anything still loads it.
    old_keys = {new: old for old, new in renames.items()}
    was_lost = _unreachable(base, _inline_mods(base_path, base, base_tokens))
    for key, why in sorted(_unreachable(current, inline).items()):
        if old_keys.get(key, key) not in was_lost:
            failures.append(f"{key} is not reachable: {why}")
    for dest in sorted(destinations):
        failures.extend(
            _declaration_failures(dest, current, set(base), current_tokens, inline)
        )
    failures.extend(
        _visibility_failures(visibility, base_tokens, current_tokens, claimed)
    )

    if failures:
        for failure in failures:
            print(f"FAIL: {failure}", file=sys.stderr)
        return 1
    for key in sorted(key for kind, key in used if kind == "additions"):
        print(f"added: {key}")
    for key in sorted(changes):
        change = changes[key]
        print(f"change: {change['from_key']} -> {change['to_key']} ({change['reason']})")
    print(
        f"verify-store-move: OK ({len(base_items)} base items conserved, "
        f"{sum(1 for kind, _ in used if kind == 'renames')} moved, "
        f"{len(additions)} added, {len(changes)} changed)"
    )
    return 0


def _git(root, *args):
    return subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True, check=True)


def _name_status(root, merge_base):
    """(status, path) for every path that differs, unrenamed and unquoted."""
    raw = _git(
        root, "diff", "--name-status", "-z", "--no-renames", merge_base, "HEAD"
    ).stdout
    fields = raw.split("\0")
    return [
        (fields[index], fields[index + 1])
        for index in range(0, len(fields) - 1, 2)
        if fields[index]
    ]


def _archive(root, revision, dest):
    """Extract *revision* from the object database, never from the working tree."""
    archive = dest.with_suffix(".tar")
    _git(root, "archive", "--format=tar", f"--output={archive}", revision)
    dest.mkdir()
    with tarfile.open(archive) as tar:
        tar.extractall(dest, filter="data")
    return dest


def _head_files(root):
    """Every path at HEAD, read from the tree and not the worktree.

    `-z` keeps git from quoting a path that is not plain ASCII, which would hide
    a nested `mod.rs` and a marker from the checks below.
    """
    listing = _git(root, "ls-tree", "-r", "-z", "--name-only", "HEAD").stdout
    return [path for path in listing.split("\0") if path]


def _retained_markers(listing):
    """Move-map markers present at HEAD and not replaced by this change."""
    return sorted(path for path in listing if MARKER.match(path))


def _nested_mod_rs(listing):
    """Rule 10 at HEAD: `mod.rs` files below `src/store/ladybug/`."""
    prefix = SPLIT.LAYOUT_CHILD_DIR_REL + "/"
    return sorted(
        path
        for path in listing
        if path.startswith(prefix) and path.rsplit("/", 1)[-1] == "mod.rs"
    )


def _store_touched(statuses):
    """Whether the change touches the sources the move gate guards."""
    prefix = SPLIT.LAYOUT_CHILD_DIR_REL + "/"
    return any(
        path == SPLIT.LAYOUT_ROOT_REL or path.startswith(prefix) for _, path in statuses
    )


def _sibling_failures(changes, retained):
    """The sibling rule: a retained marker keeps its delta and visibility files.

    A marker is the one place a slice records what it moved, so a sibling cannot
    be edited or dropped behind it. Siblings of a marker this change changes
    (adds, or modifies with new renames) travel with it and are allowed.
    """
    stems = {path[: -len("-move-map.json")] for path in retained}
    failures = []
    for status, path in sorted(changes, key=lambda change: change[1]):
        if not SIBLING.match(path) or status not in ("D", "M"):
            continue
        stem = path.rpartition("-move-")[0]
        if stem not in stems:
            continue
        failures.append(
            f"retained move-map marker {stem}-move-map.json keeps its sibling {path}; "
            f"it cannot be {'deleted' if status == 'D' else 'modified'} without a new marker"
        )
    return failures


def _module_set(head_items):
    """Every module the tree declares, including the ones only a `mod` names."""
    modules = {item["module"] for item in head_items}
    for item in head_items:
        if item["kind"] != "mod":
            continue
        leaf = item["key"].rsplit("::", 1)[-1]
        modules.add(f"{item['module']}::{leaf}" if item["module"] else leaf)
    return modules


def _destination_module(key, modules):
    """The module a destination key lands in: the longest module the tree declares.

    An `impl` key embeds `::` in its header, so the module is found by matching
    the tree's own modules rather than by splitting the key.
    """
    rest = key.partition(":")[2]
    named = [
        module for module in modules if rest == module or rest.startswith(module + "::")
    ]
    return max(named, key=len) if named else None


def _reland_failures(retained, head_dir, base_dir, new_markers, added):
    """The re-land rule: a destination came back without a marker of its own.

    A re-land re-applies moved source while the merged marker stays unchanged, so
    the marker arms nothing. Every item key that is a rename target of a retained
    marker, present at HEAD and absent at the merge base, is that re-land, when
    the merge base has the item back under its old key. Without the old key the
    source was not put back: the item was removed and restored in place. An
    added destination file is the same rule, because its items are new keys, so
    the check does not rest on the file's status: it must not fire for an edit
    inside a moved module, whose keys the merge base already has.
    """
    if not retained:
        return []
    head_items, _ = _scan(head_dir)
    by_key = {item["key"]: item for item in head_items}
    base_keys = {item["key"] for item in _scan(base_dir)[0]}
    modules = _module_set(head_items)
    armed = set()
    armed_modules = set()
    for marker in new_markers:
        targets = load_move_map(head_dir / marker).values()
        armed.update(targets)
        armed_modules.update(_destination_module(key, modules) for key in targets)
    added_modules = {
        "::".join(SPLIT.module_path_for_file(head_dir, head_dir / path)): path
        for path in added
    }
    failures = []
    for marker in retained:
        # Only renames whose source is back at the merge base can be re-applied.
        targets = [
            new
            for old, new in load_move_map(head_dir / marker).items()
            if old in base_keys
        ]
        reapplied = {}
        for target in targets:
            if target in armed or target in base_keys or target not in by_key:
                continue
            reapplied.setdefault(by_key[target]["file"], []).append(target)
        for path in sorted(reapplied):
            failures.append(
                f"re-land: {path} gains {sorted(reapplied[path])[0]}, a destination of the "
                f"retained move-map marker {marker} that the merge base does not have; "
                "a re-land needs new map, delta and visibility filenames"
            )
        # A destination file can come back empty or comment-only, so its items
        # say nothing; the path the marker names is the signal.
        named = {
            module for module in (_destination_module(k, modules) for k in targets) if module
        }
        for module, path in sorted(added_modules.items()):
            if module not in named or module in armed_modules:
                continue
            if path in reapplied:
                continue
            failures.append(
                f"re-land: {path} is a destination file of the retained move-map marker "
                f"{marker}, which this change does not re-arm; a re-land needs new map, "
                "delta and visibility filenames"
            )
    return failures


def run_ci(base_ref, root):
    root = Path(root).resolve()
    merge_base = _git(root, "merge-base", base_ref, "HEAD").stdout.strip()
    if not merge_base:
        raise MoveError(f"no merge base between {base_ref} and HEAD")
    statuses = _name_status(root, merge_base)
    listing = _head_files(root)
    nested = _nested_mod_rs(listing)
    if nested:
        raise MoveError(
            f"nested module root: {nested[0]} is forbidden; the module root is "
            f"{SPLIT.LAYOUT_ROOT_REL}"
        )
    markers = {path: status for status, path in statuses if MARKER.match(path)}
    deleted = sorted(path for path, status in markers.items() if status == "D")
    if deleted:
        raise MoveError(f"move-map marker was deleted: {deleted[0]}")
    siblings = [(status, path) for status, path in statuses if SIBLING.match(path)]
    added = [
        path
        for status, path in statuses
        if status == "A"
        and path.startswith(SPLIT.LAYOUT_CHILD_DIR_REL + "/")
        and path.endswith(".rs")
    ]
    touched = _store_touched(statuses)
    if not markers and not siblings and not touched:
        print("no store slice in this change")
        return 0
    with tempfile.TemporaryDirectory(prefix="store-move-ci-") as tmp:
        head_dir = _archive(root, "HEAD", Path(tmp) / "head")
        base_dir = None
        # A modified marker arms the gate only when its renames changed.
        new_markers = [path for path, status in markers.items() if status == "A"]
        modified = sorted(path for path, status in markers.items() if status == "M")
        if modified:
            base_dir = _archive(root, merge_base, Path(tmp) / "base")
            new_markers.extend(
                path
                for path in modified
                if load_move_map(base_dir / path) != load_move_map(head_dir / path)
            )
        new_markers.sort()
        retained = [
            path for path in _retained_markers(listing) if path not in new_markers
        ]
        failures = _sibling_failures(siblings, retained)
        if touched and not new_markers:
            if base_dir is None:
                base_dir = _archive(root, merge_base, Path(tmp) / "base")
            failures.extend(_unmarked_moves(base_dir, head_dir))
        if touched and retained:
            if base_dir is None:
                base_dir = _archive(root, merge_base, Path(tmp) / "base")
            failures.extend(
                _reland_failures(retained, head_dir, base_dir, new_markers, added)
            )
        if failures:
            for failure in failures:
                print(f"FAIL: {failure}", file=sys.stderr)
            return 1
        if not new_markers:
            print("no store slice in this change")
            return 0
        if len(new_markers) > 1:
            raise MoveError(
                f"more than one move-map marker in this change: {new_markers}"
            )
        marker = new_markers[0]
        stem = marker[: -len("-move-map.json")]
        delta_rel = stem + "-move-delta.json"
        visibility_rel = stem + "-move-visibility.json"
        if base_dir is None:
            base_dir = _archive(root, merge_base, Path(tmp) / "base")
        if not (head_dir / delta_rel).is_file():
            raise MoveError(f"move-map marker {marker} has no sibling {delta_rel}")
        if not (head_dir / visibility_rel).is_file():
            raise MoveError(f"move-map marker {marker} has no sibling {visibility_rel}")
        additions, changes, removals = load_delta(head_dir / delta_rel)
        return verify(
            base_dir,
            head_dir,
            load_move_map(head_dir / marker),
            additions,
            changes,
            removals,
            visibility=load_visibility(head_dir / visibility_rel),
        )


def main(argv=None):
    parser = argparse.ArgumentParser(prog="verify-store-move.py", description=__doc__.splitlines()[0])
    parser.add_argument("mode", nargs="?", choices=["verify", "ci"], default="verify")
    parser.add_argument("--base", help="base source root")
    parser.add_argument("--root", default=".", help="tree to verify (default: .)")
    parser.add_argument("--move-map", dest="move_map", help="move-map JSON")
    parser.add_argument("--delta", help="delta JSON")
    parser.add_argument("--visibility", help="expected-visibility JSON")
    parser.add_argument("--base-ref", dest="base_ref", help="ci mode: the ref to merge-base against")
    args = parser.parse_args(argv)
    try:
        if args.mode == "ci":
            if not args.base_ref:
                parser.error("ci mode needs --base-ref")
            return run_ci(args.base_ref, args.root)
        missing = [
            name for name in ("base", "move_map", "delta", "visibility") if not getattr(args, name)
        ]
        if missing:
            parser.error(f"missing --{' --'.join(missing)}")
        additions, changes, removals = load_delta(args.delta)
        return verify(
            args.base,
            args.root,
            load_move_map(args.move_map),
            additions,
            changes,
            removals,
            visibility=load_visibility(args.visibility),
        )
    except (MoveError, SPLIT.VerifierError, subprocess.CalledProcessError) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
