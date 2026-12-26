#!/usr/bin/env python3
"""Conservation gate for store production moves (Refs #877 #878 #879).

A green run proves: (1) every base item appears exactly once, at its mapped key,
with the same token hash, unless a `changes` entry names both hashes; (2) a
listed change differs only in visibility tokens, at declaration position; (3)
the only new items are `mod` and `use` items, each listed with its hash; (4) no
current item is claimed twice; (5) a move lands where it can be proved harmless:
every item the destination held at base is still conserved, no moved item takes a
key the base tree holds, every name the moved body reads binds to a target that
was in scope where the body was — whether the destination binds it as an item, a
`use` leaf, a glob or a trait import — every reader that stays behind still
resolves a name the move vacates to the path the item now has, an `impl` header's
trait and type are in scope where the block lands, no two moved items bind one
name or one method in one destination, a `macro_rules!` lands ahead of every block
of its file that expands it, and no `macro_rules!` is appended to a module that
held items at base; (6) every move-map entry moves the item — a key that keeps the item's
module is refused, apart from a macro call whose key tail moved with the calls
beside it — and every move-map, addition and change entry is used; (7) every
receiving module is
declared by a `mod` chain from `store::ladybug`, and each link is a `mod x;`
that loads a file rather than an inline `mod x { }`; (8) a newly added
destination `mod` carries no attributes and no visibility; (9) a moved item
keeps the module gate (`#[cfg(..)]`, `#![cfg(..)]`) it had at base; (10) no
`mod.rs` sits under `src/store/ladybug/`; (11) every `pub` group in declaration
position is the base list with the `--visibility` file applied, exactly, and a
record the move leaves token for token alone may not change the module it is
visible in.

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

Rule 11 reads tokens, and tokens are not what a visibility means: `pub(super)`
in the store root reaches `store`, and the same `pub(super)` in a child reaches
`store::ladybug`. A record that moves with its tokens unchanged is therefore
compared as the module it resolves to, and refused when that module changed —
unless the slice rewrote the visibility, in which case the file states the
record and the narrowing is a decision somebody wrote down rather than a silent
one.

`--visibility` is required in both modes, so rule 11 cannot be switched off.

`--base` is a source root: the tree the slice starts from. A manifest is not
accepted, because a manifest generated from any tree proves nothing about the
real base.

Only `src/store/ladybug.rs` and `src/store/ladybug/**/*.rs` are examined.
Anything added outside them is invisible to this gate, and is left to the
reviewer and the compiler.

`verify-store-split.py` parses and hashes the items; this script never
re-implements that parser. What a moved body's free names mean is checked one
name at a time against the two modules (rule 5) and nothing beyond that: a name
neither module binds, a local that shadows one — a local covers the text it is
declared in, and no more — what a macro expands to and every type-level question
stay with `rustc`, clippy, the tests and the two reviewers who read every listed
addition.

`verify-store-move-names.py` carries rule 5 and rule 2's name half: the
`_Scope` a module's bindings are read from and the shadow, trait-import, glob,
name-clash and impl-collision rules that compare them. This file loads it by
path and re-exports every name it defines, because other scripts load this file
the same way and call them here, and it takes the tokenizer from that module so
both halves read one `Token` class.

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

A change that arms more than one marker is verified commit by commit instead,
each commit against its parent with every rule above, so a slice is one commit
and carries at most one marker. Such a change may not contain merge commits; the
merge ref a pull request run checks out is read through to the branch.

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
ADDED_KINDS = ("mod", "use")
REMOVABLE_KINDS = ("mod", "use")
# Kinds whose item key carries a per-module ordinal rather than a name.
ORDINAL_KINDS = frozenset({"use", "extern"})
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


def _load_names():
    """The name rules, from the sibling module this gate shares them with.

    A move is checked for what it does to a name as well as for what it does to
    item text, and that reading is a module of its own so neither file outgrows
    the size ceiling. Every name below is re-exported because other scripts load
    this file by path and call them here, and the tokenizer comes from that
    module so both halves see one `Token` class.
    """
    path = Path(__file__).resolve().with_name("verify-store-move-names.py")
    spec = importlib.util.spec_from_file_location("verify_store_move_names", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


NAMES = _load_names()
SPLIT = NAMES.SPLIT
_angle_close = NAMES._angle_close
_attribute_start = NAMES._attribute_start
_bare = NAMES._bare
_binding_text = NAMES._binding_text
_collision_failures = NAMES._collision_failures
_glob_failures = NAMES._glob_failures
_impl_failures = NAMES._impl_failures
_impl_header_failures = NAMES._impl_header_failures
_item_tokens_only = NAMES._item_tokens_only
_key_path = NAMES._key_path
_key_tail = NAMES._key_tail
_leaf = NAMES._leaf
_macro_declared = NAMES._macro_declared
_macro_path = NAMES._macro_path
_name_clash = NAMES._name_clash
_order_failures = NAMES._order_failures
_overridden_failures = NAMES._overridden_failures
_reference_paths = NAMES._reference_paths
_references = NAMES._references
_resident_name_failures = NAMES._resident_name_failures
_resolved_module = NAMES._resolved_module
_Scope = NAMES._Scope
_shadow_failures = NAMES._shadow_failures
_target_path = NAMES._target_path
_trait_failures = NAMES._trait_failures
_use_bindings = NAMES._use_bindings
_vacated_failures = NAMES._vacated_failures
BINDING_KINDS = NAMES.BINDING_KINDS
STORE_MODULE = NAMES.STORE_MODULE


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


def _visibility_scope(module, visibility):
    """The module a visibility is read from, which is not what its tokens say.

    `pub` and `pub(crate)` reach the whole crate wherever they are written; `pub`
    with no restriction is private to the module; and `pub(super)` and
    `pub(in ..)` are read from the module the item sits in, so the same tokens
    name another module one level down.
    """
    visibility = _compact(visibility)
    if visibility == "" or visibility == "pub(self)":
        return module
    if visibility == "pub" or visibility == "pub(crate)":
        return ""
    if visibility == "pub(super)":
        return module.rpartition("::")[0]
    inner = visibility[len("pub(in") : -1]
    return _resolved_module(module, tuple(inner.split("::")))


def _scope_text(scope):
    return scope or "the crate root"


def _resolved_visibility_failures(moved, base_tokens, current_tokens):
    """Rule 11 read as a scope: `pub(super)` names another module once it moves.

    Rule 11 compares the tokens of every `pub` group, and the same tokens are
    another visibility a level down: `pub(super)` in the store root reaches
    `store`, and the same `pub(super)` in a child reaches `store::ladybug`. So a
    move that narrows — or widens — a scope-relative visibility beside tokens that
    did not change is invisible to it, and to the reviewer reading a diff where
    nothing changed. Each record whose tokens are the same on both sides is
    compared as the module it resolves to instead, and refused with both modules
    named. A record the slice rewrote is rule 11's: the visibility file states it,
    so the narrowing is a decision somebody wrote down.
    """
    failures = []
    for item, target in moved:
        if item["module"] == target["module"]:
            continue
        before = {
            (offset, name): visibility
            for offset, name, visibility in _visibility_records(base_tokens[item["key"]])
        }
        after = {
            (offset, name): visibility
            for offset, name, visibility in _visibility_records(current_tokens[target["key"]])
        }
        for (offset, name), visibility in sorted(before.items()):
            landed = after.get((offset, name))
            if landed is None:
                continue  # rule 11 reports a record the move did not bring along
            if _compact(landed) != _compact(visibility):
                continue  # a rewritten visibility is stated in the visibility file
            was = _visibility_scope(item["module"], visibility)
            now = _visibility_scope(target["module"], landed)
            if was == now:
                continue
            failures.append(
                f"visibility scope: {target['key']} declares {landed} at @{offset} in "
                f"{target['module']}, which reaches {_scope_text(now)}, where {visibility} "
                f"in {item['module']} reached {_scope_text(was)}; a scope-relative "
                "visibility may not change what it means when the item moves"
            )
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
























































def _macro_renumbers(base, current, unresolved, claimed):
    """{base key: current key} for a macro call whose key tail moved, not its text.

    A macro call's key ends in the discriminator and ordinal the other calls of
    its module decide, so a call that stays put is renumbered when a neighbour
    arrives or leaves. The pair is the same call when the path up to the bang
    and the hash both match; paired in key order, so nothing depends on which key
    the scanner handed out first.
    """
    wanted = {}
    for key in sorted(unresolved):
        item = base[key]
        if item["kind"] == "macro_call":
            wanted.setdefault((_macro_path(key), item["hash"]), []).append(key)
    pairs = {}
    for key in sorted(current):
        item = current[key]
        if item["kind"] != "macro_call" or key in claimed:
            continue
        bucket = wanted.get((_macro_path(key), item["hash"]))
        if bucket:
            pairs[bucket.pop(0)] = key
    return pairs


def _populated_failures(item, target):
    """Why a move into a populated destination still changes what compiles.

    A destination that held items at base keeps every conservation guarantee the
    other rules carry: its residents are base items like any other, so rules 1, 2
    and 11 check them, and rule 9 checks the destination's gate. What a populated
    destination adds is order. A `macro_rules!` is scoped to the text that follows
    it in its own file, so appending one under items that precede it, or putting
    the block that uses it before the definition, is a change the gate cannot see.
    Refused rather than guessed at.
    """
    if item["kind"] != "macro_rules":
        return []
    return [
        f"macro ordering: {target['key']} is a macro_rules item and moves into "
        f"{target['module']}, which holds items at base; a macro_rules! is scoped to "
        "the text after it in its own file, so its order cannot be proved"
    ]


def _rename_failures(renames, base, current, covered):
    """A move-map entry must move the item.

    An entry that keeps the item's module claims a move it did not make, whatever
    the kind: a private rename is not a move, and a renumbered resident of a
    populated destination is indistinguishable from a moved one.

    `use` and `extern` items are keyed by their ordinal in their module
    (`use:<module>::import#N`, `extern:<module>::foreign#N`), so a rename that
    keeps the module changes no text at all. A macro call is the one key whose
    tail its neighbours decide, so a call that keeps its module, its path and its
    hash moved only its discriminator and is the call it was.

    The second rule is the first one at a key the base tree already holds: a
    resident item keeps its key, so a moved item may not claim it, unless the
    item that holds it is removed by this change.
    """
    failures = []
    for old_key, new_key in sorted(renames.items()):
        before, after = base.get(old_key), current.get(new_key)
        if before is None or after is None:
            continue  # rule 1 reports the missing or unlisted item
        if after["module"] != before["module"]:
            if new_key in base and new_key not in renames and new_key not in covered:
                failures.append(
                    f"name collision: {old_key} lands on {new_key}, which the base "
                    "tree holds; a resident item keeps its key"
                )
            continue
        if (
            before["kind"] == "macro_call"
            and _macro_path(old_key) == _macro_path(new_key)
            and before["hash"] == after["hash"]
        ):
            continue  # the discriminator moved, the call did not
        if before["kind"] in ORDINAL_KINDS:
            failures.append(
                f"renumbered item: {old_key} -> {new_key} keeps its module "
                f"{before['module']}, so an ordinal moved and the item reads as moved "
                "while its text is the base text; a resident item keeps its key"
            )
        else:
            failures.append(
                f"in place: {old_key} -> {new_key} keeps the item's module "
                f"{before['module']}; a move-map entry has to move the item, and a "
                "rename in place is invisible to every other rule"
            )
    return failures


























def _move_failures(moved, base_items, base_tokens, current_items, current_tokens):
    """Every check a destination needs, one destination at a time.

    *moved* is each base item beside the current item it became.
    """
    failures = []
    if not moved:
        return failures
    base_scope = _Scope(base_items, base_tokens)
    current_scope = _Scope(current_items, current_tokens)
    moved_keys = {target["key"] for _, target in moved}
    move = {_key_path(item["key"]): _key_path(target["key"]) for item, target in moved}
    declared_names = _macro_declared(base_items, base_tokens) | _macro_declared(
        current_items, current_tokens
    )
    by_destination = {}
    for item, target in moved:
        by_destination.setdefault(target["module"], []).append((item, target))
    for module in sorted(by_destination):
        pairs = sorted(by_destination[module], key=lambda pair: pair[1]["key"])
        for item, target in pairs:
            failures.extend(
                _shadow_failures(
                    item,
                    target,
                    base_scope,
                    current_scope,
                    base_tokens,
                    move,
                )
            )
            failures.extend(
                _glob_failures(item, target, base_tokens, current_tokens)
            )
            failures.extend(_impl_failures(item, target, current_items, current_tokens))
            failures.extend(
                _impl_header_failures(item, target, base_scope, current_scope, base_tokens)
            )
            failures.extend(_order_failures(item, target, current_items, current_tokens))
        failures.extend(
            _trait_failures(
                module,
                pairs,
                base_scope,
                current_scope,
                base_tokens,
                base_items,
                current_items,
                current_tokens,
                declared_names,
                move,
            )
        )
        failures.extend(_collision_failures(pairs, current_tokens))
        failures.extend(
            _resident_name_failures(pairs, current_items, current_tokens, moved_keys)
        )
    # A name the move vacates belongs to the whole tree, not to one destination.
    failures.extend(
        _vacated_failures(
            moved, base_scope, current_scope, current_items, current_tokens, move
        )
    )
    failures.extend(
        _overridden_failures(
            moved, base_scope, current_scope, current_items, current_tokens, move
        )
    )
    return failures


def _claimed_name_failures(item, current, use_names):
    """An added import may not bind a name the module already binds.

    `use super::Alpha;` in a module that declares `struct Alpha` is E0255, and two
    imports of one name in one module are E0252. A destination that held items at
    base holds names of its own.
    """
    bound, _ = use_names.get(item["key"], ({}, []))
    failures = []
    for name in sorted(bound):
        for key in sorted(current):
            other = current[key]
            if other["module"] != item["module"] or key == item["key"]:
                continue
            if other["kind"] == "use":
                if name in use_names.get(key, ({}, []))[0]:
                    failures.append(
                        f"name collision: {item['key']} and {key} both import {name} in "
                        f"{item['module']}; one module binds one name"
                    )
                continue
            if other["kind"] not in BINDING_KINDS or _leaf(key) != name:
                continue
            failures.append(
                f"name collision: {item['key']} imports {name}, which {key} declares in "
                f"{item['module']}; one module binds one name"
            )
    return failures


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


def _module_declaration(module, items):
    """The `mod` item that declares *module*, or `None` for the store root."""
    if module == STORE_MODULE:
        return None
    parent, _, leaf = module.rpartition("::")
    return items.get(f"mod:{parent}::{leaf}")


def _redundant_import(key, item, base, base_tokens, current, renames):
    """The move that makes this `use` redundant, or `None`.

    `use super::row_flag_true;` in an area file and a `fn row_flag_true` that
    moves in beside it are one name bound twice, so the import has to go with the
    move. Only that import: the removal names the module a move lands in, binds
    one name, and that name is the moved item's, at the path the item had. A glob
    binds no name the gate can read, and `as _` binds none at all.

    The import has to resolve to the moved item itself. A module and a leaf name
    are not an item: `use super::Alpha;` names the `struct Alpha` that supplied
    the type a resident signature reads, and a `fn Alpha` that moves in is
    another item under the same name, so removing the import for it loses the
    type. So the path the import names must be declared by one base item and no
    other, and that item is the one that moves.

    A `pub use` re-exports the name for the modules that read it, so removing it
    is a change of its own and is refused here.
    """
    module = item["module"]
    bound, globs = _use_bindings(item["module"], base_tokens.get(key, []))
    if module == STORE_MODULE or globs or len(bound) != 1:
        return None
    name, path = next(iter(bound.items()))
    if name == "_" or _visibility_records(base_tokens.get(key, [])):
        return None
    if len({other["key"] for other in base.values() if _target_path(other) == path}) != 1:
        return None  # the path names more than one item, or none the gate reads
    for old_key, new_key in sorted(renames.items()):
        before, after = base.get(old_key), current.get(new_key)
        if before is None or after is None:
            continue
        if after["module"] != module or after["kind"] not in BINDING_KINDS:
            continue
        if _leaf(after["key"]) != name:
            continue
        if path != _target_path(before):
            continue
        return old_key, new_key
    return None


def _use_renumbers(base, current, shifted):
    """{base use key: current use key} for the uses a removed import renumbers.

    Removing one `use` moves every later one in its module down an ordinal, so
    their keys change while their text does not. Each base `use` is paired with
    the first current one in that module of the same text, so an import the slice
    appends at the end pairs with nothing and keeps the ordinary rules: a `use`
    inserted ahead of a resident one still reads as renumbered.
    """
    pairs = {}
    for module in sorted(shifted):
        base_keys = sorted(
            key
            for key, other in base.items()
            if other["kind"] == "use" and other["module"] == module and key not in shifted[module]
        )
        remaining = sorted(
            key
            for key, other in current.items()
            if other["kind"] == "use" and other["module"] == module
        )
        for old in base_keys:
            for position, new in enumerate(remaining):
                if current[new]["hash"] == base[old]["hash"]:
                    pairs[old] = new
                    del remaining[position]
                    break
    return pairs


def _removal_failures(removals, renames, additions, changes, base, base_tokens, current, current_items, current_tokens):
    """Validate each `removals` entry; return (failures, covered base keys, shifts).

    An entry covers its own item only: whatever else a removed module held
    still has to be accounted for by a rename or a change.

    An entry is refused unless it names a base item of kind `mod` or `use`, is
    in neither `renames` nor `changes` nor `additions`, its `from_hash` matches
    the base item, and no current item has that key. A `mod` entry additionally
    requires the module to be test-only at base with no current item in it or
    below. A `use` entry requires its enclosing module to be test-only at base
    and empty at head, or — in a production module that holds items — to be the
    destination's own redundant import of an item that moves there, which the
    move cannot land beside. That second case renumbers the later `use` items of
    the module, so it is returned in *shifts*. The root is never emptied, so a
    root `use` is refused.
    """
    failures, covered, shifts = [], set(), {}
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
        redundant = (
            _redundant_import(key, item, base, base_tokens, current, renames)
            if item["kind"] == "use"
            else None
        )
        # A removed `use` leaves its ordinal to the item that moved up into it,
        # so the key is only proof of the item when the text is the same.
        if key in current and (redundant is None or current[key]["hash"] == item["hash"]):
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
            if redundant is not None:
                declaration = _module_declaration(module, base)
                if declaration is not None and _test_only(declaration, base, base_tokens):
                    failures.append(
                        f"removal {key}: enclosing module {module} is test-only at base; "
                        "a redundant import of a moved item is removed from production code "
                        "only, where the move is what makes it redundant"
                    )
                    valid = False
                elif valid:
                    covered.add(key)
                    shifts.setdefault(module, set()).add(key)
                continue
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
    return failures, covered, shifts


def verify(base_path, root, renames, additions, changes, removals, visibility):
    base_items, base_tokens = load_base(base_path)
    current_items, current_tokens = _scan(root)
    base = {item["key"]: item for item in base_items}
    current = {item["key"]: item for item in current_items}
    if len(current) != len(current_items):
        raise MoveError("duplicate item key in the current tree")
    base_modules = {item["module"] for item in base_items}
    failures, claimed, used, destinations = _mod_rs_failures(root), {}, set(), set()
    moved = []

    removal_failures, covered, shifted = _removal_failures(
        removals, renames, additions, changes,
        base, base_tokens, current, current_items, current_tokens,
    )
    failures.extend(removal_failures)
    # A redundant import's removal moves every later `use` in its module down an
    # ordinal: the text is the base text, so the item is conserved, not moved.
    renumbered_uses = _use_renumbers(base, current, shifted)
    # A macro call whose module gains or loses a call is renumbered, so the key
    # the base tree holds for one that stays put is not the key it has now. The
    # pairing excludes every key a move-map entry names and every key that is a
    # resident: a renumber always lands on a key the base tree does not hold.
    renumbers = _macro_renumbers(
        base,
        current,
        [key for key in base if key not in renames and key not in covered],
        set(renames.values()) | set(base),
    )

    for item in sorted(base_items, key=lambda entry: entry["key"]):
        if item["key"] in covered:
            continue
        old_key = item["key"]
        new_key = renames.get(old_key, renumbered_uses.get(old_key, old_key))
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
            renumbered = renumbers.get(old_key)
            if renumbered is not None:
                target = current[renumbered]
        if target is None:
            failures.append(f"missing item: {new_key} (base item {old_key})")
            continue
        key = target["key"]
        if key in claimed:
            failures.append(f"duplicate item: {key} is claimed by both {claimed[key]} and {old_key}")
            continue
        claimed[key] = old_key
        if key != old_key and old_key in renames:
            used.add(("renames", old_key))
        if change is not None:
            if item["hash"] != change["from_hash"]:
                failures.append(f"change {old_key}: from_hash does not match the base tree (base has {item['hash']})")
            elif target["hash"] != change["to_hash"]:
                failures.append(f"change {key}: to_hash does not match the current tree (tree has {target['hash']})")
            elif target["hash"] == item["hash"]:
                failures.append(f"stale change: {key} still has its base hash")
            elif not current_tokens.get(key):
                failures.append(f"change {key}: cannot read the current tokens")
            elif strip_visibility(base_tokens[old_key]) != strip_visibility(current_tokens[key]):
                failures.append(
                    f"change {key}: base and current items differ beyond visibility tokens"
                )
        elif target["hash"] != item["hash"]:
            failures.append(
                f"changed item: {key} hashes to {target['hash']}, the base item to "
                f"{item['hash']}, and the delta lists no change for it"
            )
        if target["module"] != item["module"]:
            moved.append((item, target))
            destinations.add(target["module"])
            if target["module"] in base_modules:
                failures.extend(_populated_failures(item, target))
            source_gate = _module_gate(item["module"], base, base_tokens)
            dest_gate = _module_gate(target["module"], current, current_tokens)
            if source_gate is not None and dest_gate is not None and source_gate != dest_gate:
                failures.append(
                    f"gated module: {key} moves from {item['module']} into "
                    f"{target['module']}, gated by {' '.join(dest_gate)}, while the source "
                    f"module is gated by {' '.join(source_gate) or 'nothing'}"
                )

    use_names = {
        key: _use_bindings(item["module"], current_tokens.get(key, []))
        for key, item in current.items()
        if item["kind"] == "use"
    }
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
            failures.extend(_claimed_name_failures(item, current, use_names))

    for old_key in sorted(renames):
        if ("renames", old_key) not in used:
            failures.append(f"unused move-map entry: {old_key} -> {renames[old_key]} (not a base item that moved)")
    failures.extend(_rename_failures(renames, base, current, covered))
    failures.extend(_move_failures(moved, base, base_tokens, current, current_tokens))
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
    failures.extend(_resolved_visibility_failures(moved, base_tokens, current_tokens))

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


def _name_status(root, merge_base, head="HEAD"):
    """(status, path) for every path that differs, unrenamed and unquoted."""
    raw = _git(
        root, "diff", "--name-status", "-z", "--no-renames", merge_base, head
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


def _head_files(root, head="HEAD"):
    """Every path at HEAD, read from the tree and not the worktree.

    `-z` keeps git from quoting a path that is not plain ASCII, which would hide
    a nested `mod.rs` and a marker from the checks below.
    """
    listing = _git(root, "ls-tree", "-r", "-z", "--name-only", head).stdout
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


def _verify_range(root, merge_base, head, split=None):
    """Verify what *head* changes against *merge_base* as one move slice.

    A range that arms more than one marker is handed to *split*, which verifies
    it commit by commit; without it, as for a single commit, it is refused.
    """
    statuses = _name_status(root, merge_base, head)
    listing = _head_files(root, head)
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
        head_dir = _archive(root, head, Path(tmp) / "head")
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
        if len(new_markers) > 1:
            if split is not None:
                return split()
            raise MoveError(
                f"more than one move-map marker in this change: {new_markers}"
            )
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


def _pull_request_tip(root, base_ref):
    """The commit under test: HEAD, or the branch side of a pull request's merge ref.

    A pull request run checks out a merge of the branch into the base. Its first
    parent is on the base, so the branch's own commits end at the second.
    """
    parents = _git(root, "rev-list", "--parents", "-n", "1", "HEAD").stdout.split()[1:]
    if len(parents) == 2:
        on_base = subprocess.run(
            ["git", "-C", str(root), "merge-base", "--is-ancestor", parents[0], base_ref],
            capture_output=True,
        )
        if on_base.returncode == 0:
            return parents[1]
    return "HEAD"


def _verify_commits(root, base_ref):
    """Verify each commit of the change against its parent, oldest first.

    This is what one pull request per commit would check, so a change may stack
    several slices as long as each commit carries at most one of them.
    """
    tip = _pull_request_tip(root, base_ref)
    merge_base = _git(root, "merge-base", base_ref, tip).stdout.strip()
    commits = [
        line.split()
        for line in _git(
            root, "rev-list", "--reverse", "--topo-order", "--parents",
            f"{merge_base}..{tip}",
        ).stdout.splitlines()
    ]
    merges = [commit for commit, *parents in commits if len(parents) != 1]
    if merges:
        raise MoveError(
            f"merge commit {merges[0][:12]} in a change with more than one move-map "
            "marker: each commit is verified against its parent, so rebase onto the base"
        )
    for commit, parent in commits:
        print(f"commit {commit[:12]}:", flush=True)
        if _verify_range(root, parent, commit):
            print(f"FAIL: commit {commit[:12]} does not verify", file=sys.stderr)
            return 1
    return 0


def run_ci(base_ref, root):
    root = Path(root).resolve()
    merge_base = _git(root, "merge-base", base_ref, "HEAD").stdout.strip()
    if not merge_base:
        raise MoveError(f"no merge base between {base_ref} and HEAD")
    return _verify_range(
        root, merge_base, "HEAD", split=lambda: _verify_commits(root, base_ref)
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
