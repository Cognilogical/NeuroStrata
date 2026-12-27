#!/usr/bin/env python3
"""The name rules of the store-move gate: what a moved item's text reads.

`scripts/verify-store-move.py` decides whether a move left behaviour alone. The
conservation rules are about item text and keys; this half is about names. A
moved block lands among a destination's residents, its imports and its globs, and
every name the block reads has to keep the target it had. So this module holds:

- `_Scope`: what one tree binds, module by module, resolved to a path from the
  crate root so two spellings of one binding compare equal, with `_qualify`
  reading a `use` head that names the module's own submodule;
- the readers that say which names a block reads at all (`_reference_paths`,
  `_use_reference_paths`, `_references`), which of them are local to the block
  (`_local_names` with the region each binding covers, `_declared_regions`), and
  which of them write a name instead of reading one (`_reads_name`, with
  `_where_names` for the clause that reads the type it bounds);
- the rules that compare them: `_shadow_failures`, `_trait_failures`,
  `_glob_failures`, `_name_clash` with `_resident_name_failures` and
  `_collision_failures`, `_overridden_failures`, `_impl_failures`, `_impl_header_failures`,
  `_order_failures`, and `_vacated_failures`, which reads what a move takes out
  of a module rather than what it brings to one.

The gate loads this file by path and re-exports every name below, because other
scripts load the gate the same way and call them there. The tokenizer is loaded
here and the gate takes this module's instance, so both halves read one `Token`
class.

Textual, not a compiler: section 8 of
`docs/superpowers/specs/2026-12-25-ladybug-m53-populated-move-design.md` says
where it reads less than it seems to.
"""
import importlib.util
from pathlib import Path


def _load_split():
    path = Path(__file__).resolve().with_name("verify-store-split.py")
    spec = importlib.util.spec_from_file_location("verify_store_split", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SPLIT = _load_split()


STORE_MODULE = "store::ladybug"

# Kinds that bind a name in their own module, so a moved body may resolve through
# one. `impl`, `macro_call`, `extern` and the inner items bind none.
BINDING_KINDS = frozenset(
    {"const", "enum", "fn", "macro_rules", "mod", "static", "struct", "trait", "type", "union"}
)

# Kinds that bind their name in the type namespace, and in the value namespace.
# Two items of one name in one namespace cannot compile together; a `struct` is
# read as a type alone, so it is not refused beside a function of its name.
TYPE_KINDS = frozenset({"enum", "mod", "struct", "trait", "type", "union"})

VALUE_KINDS = frozenset({"const", "fn", "static"})

# Words that introduce a name the item declares, which is not a read of one.
DECLARING_KEYWORDS = frozenset(
    {"const", "enum", "fn", "macro_rules", "mod", "static", "struct", "trait", "type", "union"}
)

# Words that are never a read of a module-scope name.
KEYWORDS = frozenset(
    {
        "as", "async", "await", "break", "const", "continue", "crate", "default", "dyn",
        "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop",
        "macro", "macro_rules", "match", "mod", "move", "mut", "pub", "ref", "return",
        "Self", "self", "static", "struct", "super", "trait", "true", "type", "union",
        "unsafe", "use", "where", "while", "yield",
    }
)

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

def _key_tail(item):
    """The item key without its kind and module."""
    return item["key"][len(f"{item['kind']}:{item['module']}::") :]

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

def _leaf(key):
    return key.rsplit("::", 1)[-1]

def _target_path(item):
    """The item as a path from the crate root, which is how two bindings compare."""
    module = item["module"]
    return f"{module}::{_leaf(item['key'])}" if module else _leaf(item["key"])

def _key_path(key):
    """The path an item key names, without its kind, where that kind binds a name."""
    kind, _, rest = key.partition(":")
    return rest if rest and kind in BINDING_KINDS else key

def _macro_path(key):
    """The part of a macro call's key its neighbours do not decide.

    `_finalize_macro_calls` appends a discriminator and an ordinal to every call
    whose module holds more than one call of the same macro, so the tail of the
    key moves when a call arrives or leaves. The path a call names ends at the
    bang, and that is the part that identifies the call.
    """
    bang = key.find("!")
    return key[: bang + 1] if bang >= 0 else key

class _BareHead(str):
    """A `use` path whose written head was bare, so `_qualify` may re-read it."""

def _use_path(module, segments):
    """The path a `use` names, with `crate`, `self` and `super` resolved.

    A bare head segment is resolved from the crate root, as the 2018 edition and
    later do, so two imports of one item compare equal in any module. That is the
    extern-prelude reading; a head that names the module's own submodule is read
    by `_qualify`, which needs the tree to tell the two apart.
    """
    base, rest = module, list(segments)
    if rest and rest[0] == "::":
        # Kept in the path, so it never reads as a module of the tree.
        return "::" + "::".join(rest[1:])
    if rest and rest[0] not in ("crate", "self", "super"):
        return _BareHead("::".join(rest))
    while rest and rest[0] in ("crate", "self", "super"):
        head = rest.pop(0)
        if head == "crate":
            base = ""
        elif head == "super":
            base = base.rpartition("::")[0]
    if not rest:
        return base
    tail = "::".join(rest)
    return f"{base}::{tail}" if base else tail

def _module_paths(items):
    """Every module the tree holds, as a path from the crate root.

    A module is known when an item sits in it, and every prefix of a module is
    one too, so `a::b::c` says `a` and `a::b` exist.
    """
    found = set()
    for key, item in items.items():
        module = item["module"]
        if item["kind"] == "mod":
            module = key.partition(":")[2]  # an empty module holds no item
        while module and module not in found:
            found.add(module)
            module = module.rpartition("::")[0]
    return found

def _qualify(module, path, modules):
    """The path a `use` names, with a bare head read as the module's own item.

    `_use_path` resolves `crate`, `self` and `super` and reads a bare head from
    the crate root, which is the extern-prelude reading. Rust reads the module's
    own items first: `use support::helper;` inside `a::b` names
    `a::b::support::helper` when `a::b::support` is a module of the tree, and only
    an extern crate name when it is not. Reading every bare head from the crate
    root left the import naming nothing, so a body that read through it looked
    like a name the destination never bound.
    """
    if not module or not isinstance(path, _BareHead):
        return path
    head = path.split("::", 1)[0]
    if f"{module}::{head}" not in modules:
        return path
    return f"{module}::{path}"

def _resolved_module(module, segments):
    """The module a path's head names, read from *module* as a `use` is not.

    A written path resolves its head in the module it sits in, so a `super`
    counts from there: the same text names another module once the item that
    writes it moves. A bare head is a submodule of *module*, not the crate root.
    """
    base = module
    for segment in segments:
        if segment == "crate":
            base = ""
        elif segment == "super":
            base = base.rpartition("::")[0]
        elif segment != "self":
            base = f"{base}::{segment}" if base else segment
    return base

def _in_store(module):
    """Whether the scanned tree holds every item of *module*.

    Anything outside it — the crate root, `store` above the store, a sibling of
    the store — has items the gate never reads, so a name there is unknown
    rather than absent.
    """
    return module == STORE_MODULE or module.startswith(STORE_MODULE + "::")

def _binding_text(module, paths):
    """How a name's binding reads in a refusal: its targets, or that it is unseen."""
    if paths:
        return ", ".join(sorted(paths))
    return "nothing" if _in_store(module) else "nothing the gate can read"

def _split_use_groups(texts):
    """The comma-separated parts of one `use` group, as lists of texts."""
    parts, current, depth = [], [], 0
    for text in texts:
        if text in ("{", "(", "["):
            depth += 1
        elif text in ("}", ")", "]"):
            depth -= 1
        if text == "," and depth == 0:
            parts.append(current)
            current = []
            continue
        current.append(text)
    if current:
        parts.append(current)
    return parts

def _group_close(texts, index):
    """The index of the bracket that closes the group opened at *index*."""
    depth = 0
    for position in range(index, len(texts)):
        if texts[position] in ("{", "(", "["):
            depth += 1
        elif texts[position] in ("}", ")", "]"):
            depth -= 1
            if depth == 0:
                return position
    return len(texts) - 1

def _walk_use(texts, module, bound, globs, prefix=(), anonymous=None):
    """Collect one `use` path's bound names and the globs it names."""
    path, index = list(prefix), 0
    while index < len(texts):
        text = texts[index]
        if text == "{":
            close = _group_close(texts, index)
            for part in _split_use_groups(texts[index + 1 : close]):
                if part:
                    _walk_use(part, module, bound, globs, path, anonymous)
            index = close + 1
            path = list(prefix)
            continue
        if text in (",", ";"):
            index += 1
            continue
        if text == "::":
            if not path:
                path.append(text)  # a leading `::` anchors the head
            index += 1
            continue
        if text == "*":
            globs.append(_use_path(module, path))
            index += 1
            path = list(prefix)
            continue
        if text == "as":
            name = texts[index + 1] if index + 1 < len(texts) else None
            if name:
                bound[name] = _use_path(module, path)
                if name == "_" and anonymous is not None:
                    anonymous.append(bound[name])
            index += 2
            path = list(prefix)
            continue
        path.append(text)
        index += 1
    if path:
        if path[-1] == "self" and len(path) > 1:
            bound[path[-2]] = _use_path(module, path[:-1])
        else:
            bound[path[-1]] = _use_path(module, path)

def _anonymous_imports(module, tokens):
    """Every path one `use` imports `as _`, which `_use_bindings` keys alike."""
    texts = [token.text for token in _item_tokens_only(tokens)]
    if "use" in texts:
        texts = texts[texts.index("use") + 1 :]
    found = []
    _walk_use(texts, module, {}, [], anonymous=found)
    return found

def _use_bindings(module, tokens):
    """({bound name: path}, [glob module]) for one `use` item.

    The item's own visibility and attributes are not part of the path it names.
    """
    texts = [token.text for token in _item_tokens_only(tokens)]
    if "use" in texts:
        texts = texts[texts.index("use") + 1 :]
    bound, globs = {}, []
    _walk_use(texts, module, bound, globs)
    return bound, globs

def _push_use_path(path, found):
    """Record one `use` path's (written head, leaf name), skipping a keyword leaf."""
    if not path or path[-1] in KEYWORDS:
        return
    found.append((tuple(path[:-1]), path[-1]))

def _walk_use_paths(texts, prefix, found):
    """Collect the (written head, name) pairs one `use` path names.

    A group keeps the segments written before it, so `use super::{helper};` is
    `super::helper`, read in the parent module, and not the bare name `helper`,
    read in the item's own module. `as` renames what the path binds, not the path
    a name is read through, so the alias is dropped and the path is kept.
    """
    path, index = list(prefix), 0
    while index < len(texts):
        text = texts[index]
        if text == "{":
            close = _group_close(texts, index)
            for part in _split_use_groups(texts[index + 1 : close]):
                if part:
                    _walk_use_paths(part, path, found)
            index = close + 1
            path = list(prefix)
            continue
        if text in (",", ";"):
            index += 1
            continue
        if text == "::":
            index += 1
            continue
        if text == "*":
            index += 1
            path = list(prefix)
            continue
        if text == "as":
            _push_use_path(path, found)
            index += 2
            path = list(prefix)
            continue
        path.append(text)
        index += 1
    _push_use_path(path, found)

def _use_reference_paths(tokens):
    """The (written head, name) pairs a `use` item names.

    The written head travels with the name for an import as it does for a call:
    the leaf of a `use` is read in one module and the same text is read in
    another once the line moves, and a group's parts continue the segments the
    group was written under.
    """
    texts = [token.text for token in _item_tokens_only(tokens)]
    if "use" in texts:
        texts = texts[texts.index("use") + 1 :]
    found = []
    _walk_use_paths(texts, (), found)
    return found

# Words that may stand before a closure's `|`. Any other identifier before a `|`
# is an operand, so the `|` is the bitwise operator.
CLOSURE_LEAD = frozenset(
    {"as", "async", "await", "else", "if", "in", "loop", "match", "move", "return", "yield"}
)

def _ends_operand(tokens, index):
    """Whether the token at *index* can be the left side of a bitwise `|`.

    `a | b`, `(v & 0xFF) | MASK` and `x? | y` are operators. Reading one as a
    closure's parameter list hid every identifier after the `|`, which switched
    the shadow rule off for all of them.
    """
    if index < 0:
        return False
    token = tokens[index]
    if token.kind in ("number", "string", "char"):
        return True
    if token.text in (")", "]", "}", "?", "'"):
        return True
    return token.kind == "ident" and _bare(token.text) not in CLOSURE_LEAD

def _opens_closure(tokens, index):
    """Whether the `|` at *index* opens a closure's parameter list.

    Two tests, both cheap and both needed: nothing an operand could end with may
    stand before it, and its closing `|` has to exist in the same item. A `|`
    whose partner is missing is an operator, whatever follows it.
    """
    if _ends_operand(tokens, index - 1):
        return False
    return any(token.text == "|" for token in tokens[index + 1 :])

def _local_names(tokens):
    """(name, first index, index after) for every name an item binds inside itself.

    A local shadows a module-scope name, so a `let`, a loop binding, a closure
    parameter or a function parameter is not a read of one, and refusing it would
    refuse a move that changes nothing.

    A local reaches no further than the text it is declared in, and the region is
    what says so: a closure parameter covers its closure's body and no more, a
    `let` covers its block from the statement after it, and an `if let` condition
    covers the block it guards. Read item-wide, one `|limit|` anywhere in a body
    hid a `limit()` call three lines further down. Each binding also covers its
    own token, so the declaration is not read as a use of the name; a type it is
    written beside is not covered, because `|meta: &Value|` reads `Value`.
    """
    regions, index = [], 0
    while index < len(tokens):
        text = tokens[index].text
        if text == "let":
            first, end = _pattern_span(tokens, index + 1)
            names = _binding_names(tokens, first, end)
            low, high = _let_scope(tokens, index, end)
            regions.extend((name, low, high) for name, _ in names)
            regions.extend((name, at, at + 1) for name, at in names)
            index = max(index, end - 1)
        elif text == "for":
            first, end = _pattern_span(tokens, index + 1)
            if end >= len(tokens) or tokens[end].text != "in":
                index += 1  # `impl Trait for Type` or `for<'a>`, not a loop
                continue
            names = _binding_names(tokens, first, end)
            low, high = _next_block(tokens, end) or (index, index)
            regions.extend((name, low, high) for name, _ in names)
            regions.extend((name, at, at + 1) for name, at in names)
            index = max(index, end - 1)
        elif text == "|" and _opens_closure(tokens, index):
            close = index + 1
            while close < len(tokens) and tokens[close].text != "|":
                close += 1
            names = []
            for first, end in _split_groups(tokens, index + 1, close):
                pattern_end = _before_type(tokens, first, end)
                names.extend(_binding_names(tokens, first, pattern_end))
            low, high = _body_region(tokens, close + 1)
            regions.extend((name, low, high) for name, _ in names)
            regions.extend((name, at, at + 1) for name, at in names)
            index = close
        elif text == "fn":
            ahead = index + 1
            while ahead < len(tokens) and tokens[ahead].text != "(":
                ahead += 1
            if ahead < len(tokens):
                close = SPLIT.match_delim(tokens, ahead)
                inner = tokens[ahead + 1 : close - 1]
                names = []
                for position, token in enumerate(inner):
                    before = inner[position - 1].text if position else "("
                    following = inner[position + 1].text if position + 1 < len(inner) else ""
                    if (
                        token.kind == "ident"
                        and before in ("(", ",", "mut")
                        and following in (":", ",", "")
                        and not (following == ":" and _inside_braces(inner, 0, position))
                    ) or (
                        token.kind == "ident"
                        and before == ":"
                        and following in (",", "}")
                        and _inside_braces(inner, 0, position)
                    ):
                        names.append((token.text, ahead + 1 + position))
                low, high = _next_block(tokens, close, generics=True) or (close, close)
                regions.extend((name, low, high) for name, _ in names)
                regions.extend((name, at, at + 1) for name, at in names)
                index = close - 1
        index += 1
    return regions

def _split_groups(tokens, first, end):
    """(first, end) of each part of a closure's parameter list, cut at commas."""
    parts, start, depth = [], first, 0
    for index in range(first, end):
        text = tokens[index].text
        if text in ("(", "[", "{"):
            depth += 1
        elif text in (")", "]", "}"):
            depth -= 1
        elif text == "," and depth == 0:
            parts.append((start, index))
            start = index + 1
    if start < end:
        parts.append((start, end))
    return parts

def _before_type(tokens, first, end):
    """The index of the `:` that starts a parameter's type, or *end* if none."""
    depth = 0
    for index in range(first, end):
        text = tokens[index].text
        if text in ("(", "[", "{"):
            depth += 1
        elif text in (")", "]", "}"):
            depth -= 1
        elif text == ":" and depth == 0:
            return index
    return end

def _binding_names(tokens, first, end):
    """(name, index) for the names the pattern in tokens[first:end] binds.

    `let mut limit` binds `limit`; `Some(Value::Object(obj))` binds `obj` and
    reads `Some` and `Value`; `RowFlag::True` binds nothing at all. A name is a
    binding when no `::` reaches it and no `(` or `{` follows it, which leaves
    every path head, every constructor and every type in the pattern a read.
    """
    names = []
    for index in range(first, end):
        token = tokens[index]
        if token.kind != "ident" or token.text in KEYWORDS:
            continue
        before = tokens[index - 1].text if index else ""
        after = tokens[index + 1].text if index + 1 < len(tokens) else ""
        if before == "::" or after in ("::", "(", "{", "<", "!"):
            continue
        if after == ":" and _inside_braces(tokens, first, index):
            continue  # a field of a struct pattern, not the name it binds
        if token.text.isupper():
            continue  # a `const` or `static` matched as a pattern, which is a read
        names.append((token.text, index))
    return names

def _inside_braces(tokens, first, index):
    """Whether tokens[index] sits inside a `{` opened at or after *first*."""
    depth = 0
    for token in tokens[first:index]:
        depth += {"{": 1, "}": -1}.get(token.text, 0)
    return depth > 0

def _pattern_span(tokens, index):
    """(first, index after) the binding pattern that starts at *index*."""
    start, cursor = index, index
    while cursor < len(tokens):
        text = tokens[cursor].text
        if text in ("(", "[", "{"):
            cursor = SPLIT.match_delim(tokens, cursor)
            continue
        if text in ("=", ":", "in", ";"):
            break
        cursor += 1
    return start, cursor

def _next_block(tokens, index, generics=False):
    """(index of `{`, index after its `}`) for the block a header introduces.

    Brackets and turbofishes are stepped over, so their commas do not end the
    search, and in a signature (*generics*) so is every `<...>`. A header that
    reaches `;` or `=>` first introduces no block.
    """
    cursor = index
    while cursor < len(tokens):
        text = tokens[cursor].text
        if text == "{":
            return cursor, SPLIT.match_delim(tokens, cursor)
        if text in (";", "=>"):
            return None
        if text in ("(", "["):
            cursor = SPLIT.match_delim(tokens, cursor)
        elif text == "<" and (generics or tokens[cursor - 1].text == "::"):
            cursor = _angle_close(tokens, cursor)
        else:
            cursor += 1
    return None

def _body_region(tokens, index):
    """(first, index after) a closure body that starts at *index*.

    A block body is the braces that follow, after the return type if there is
    one; an expression body ends at the first token that closes the expression
    it is part of.
    """
    if index < len(tokens) and tokens[index].text == "->":
        return _next_block(tokens, index, generics=True) or (index, index)
    if index < len(tokens) and tokens[index].text == "{":
        return index, SPLIT.match_delim(tokens, index)
    cursor = index
    while cursor < len(tokens):
        text = tokens[cursor].text
        if text in ("(", "[", "{"):
            cursor = SPLIT.match_delim(tokens, cursor)
            continue
        if text == "<" and tokens[cursor - 1].text == "::":
            cursor = _angle_close(tokens, cursor)
            continue
        if text in (")", "]", "}", ",", ";"):
            return index, cursor
        cursor += 1
    return index, len(tokens)

def _let_scope(tokens, index, pattern_end):
    """(first, index after) the text a `let` binding shadows a name in.

    A `let` takes effect after its own statement, so the initializer still reads
    the name it is about to bind. An `if let` condition is not in its block yet,
    so it covers the block it guards instead: reading it to the end of the
    enclosing block hid a later read of the name.
    """
    if index and tokens[index - 1].text in ("if", "while", "&&"):
        # A guard with no block of its own (a match arm) covers nothing.
        return _next_block(tokens, pattern_end) or (index, index)
    block = _enclosing_block(tokens, index)
    if block is None:
        return index, len(tokens)
    return min(_statement_end(tokens, index, block[1]), block[1]), block[1]

def _statement_end(tokens, index, limit):
    """The index after the `;` that ends the statement at *index*."""
    cursor = index
    while cursor < limit:
        text = tokens[cursor].text
        if text in ("(", "[", "{"):
            cursor = SPLIT.match_delim(tokens, cursor)
            continue
        if text == ";":
            return cursor + 1
        cursor += 1
    return limit

def _enclosing_block(tokens, index):
    """(index of `{`, index after its `}`) for the block that holds *index*."""
    depth = 0
    for cursor in range(index - 1, -1, -1):
        text = tokens[cursor].text
        if text in (")", "]", "}"):
            depth += 1
        elif text in ("(", "[", "{"):
            if depth:
                depth -= 1
                continue
            if text != "{":
                return None
            return cursor, SPLIT.match_delim(tokens, cursor)
    return None

def _associated_bodies(tokens):
    """(body open index, body close index, the depth of the body's own level).

    The body of an `impl` or a `trait`, whose immediate items are associated
    items rather than names in the module scope. `impl` is a type as well as an
    item: in `fn f() -> impl Iterator<Item = u8> { .. }` and `fn f(x: impl A)`
    it stands where a type goes, so the `{` after it is a function body and its
    nested `fn` is a body name. Those positions follow `->`, `:`, `,`, `(`, `&`,
    `*`, `+`, `=` or `<`, and nothing else does.
    """
    bodies, index = [], 0
    while index < len(tokens):
        token = tokens[index]
        if (
            token.kind == "ident"
            and token.text in ("impl", "trait")
            and not (
                index and tokens[index - 1].text in (".", "::", "!", "->", ":", ",", "(", "&", "*", "+", "=", "<")
            )
        ):
            cursor = index + 1
            while cursor < len(tokens) and tokens[cursor].text != "{":
                if tokens[cursor].text in ("(", "["):
                    cursor = SPLIT.match_delim(tokens, cursor)
                    continue
                if tokens[cursor].text == "<":
                    cursor = _angle_close(tokens, cursor)
                    continue
                cursor += 1
            if cursor < len(tokens):
                bodies.append((cursor, SPLIT.match_delim(tokens, cursor)))
            index = cursor
        index += 1
    return bodies

def _declared_names(tokens):
    """The names an item declares anywhere in its own body."""
    return {name for name, _, _ in _declared_regions(tokens)}

def _declared_regions(tokens):
    """(name, first index, index after) for every name declared in an item body.

    A declaration is in scope for the whole of the block it sits in and no
    further, so a `fn limit` in an inner block hides no `limit()` outside it.

    A nested `fn`, `const`, `static` or `struct` inside a body shadows the module
    scope for the text it covers, so it is not a read. An associated item is not
    one of those: `impl Speed { fn limit(&self) -> u32 { limit() + 1 } }` names a
    method `limit`, and that method is not in scope unqualified in its own body,
    so the `limit()` the body calls is still the module's. A trait's items are
    associated the same way. A declaration inside a method body is a body
    declaration again, one level further in.
    """
    depths, depth = [], 0
    for token in tokens:
        if token.text == "}":
            depth -= 1
        depths.append(depth)
        if token.text == "{":
            depth += 1
    bodies = _associated_bodies(tokens)
    regions, blocks = [], []
    for index, token in enumerate(tokens):
        if token.text == "{":
            blocks.append((index, SPLIT.match_delim(tokens, index)))
        while blocks and blocks[-1][1] <= index:
            blocks.pop()
        if token.kind != "ident" or token.text not in DECLARING_KEYWORDS:
            continue
        if index and tokens[index - 1].text in ("'", "*"):
            continue  # a lifetime's `static` or `*const`, which declare nothing
        if any(
            open_index < index < close_index and depths[index] == depths[open_index] + 1
            for open_index, close_index in bodies
        ):
            continue  # an associated item, which binds no name in its own body
        ahead = index + 1
        if token.text == "macro_rules" and ahead < len(tokens) and tokens[ahead].text == "!":
            ahead += 1
        if ahead < len(tokens) and tokens[ahead].kind == "ident":
            low, high = blocks[-1] if blocks else (0, len(tokens))
            regions.append((tokens[ahead].text, low, high))
    return regions

def _where_names(tokens):
    """Indexes of every `name:` in a `where` clause, so each stays a read.

    `where Row: Named` bounds a type the clause reads, so the name stays a read:
    only the clause that introduces the name is a declaration, and the clause
    runs to the body of the item it belongs to.
    """
    found = set()
    for index, token in enumerate(tokens):
        if token.text != "where":
            continue
        cursor = index + 1
        while cursor < len(tokens):
            text = tokens[cursor].text
            if text in ("(", "["):
                cursor = SPLIT.match_delim(tokens, cursor)
                continue
            if text == "<":
                cursor = _angle_close(tokens, cursor)
                continue
            if text in ("{", ";"):
                break
            if (
                tokens[cursor].kind == "ident"
                and cursor + 1 < len(tokens)
                and tokens[cursor + 1].text == ":"
            ):
                found.add(cursor)
            cursor += 1
    return found

def _reads_name(tokens, index, bounded):
    """Whether the identifier at *index* reads a module-scope name.

    A field name, a key in a macro body, a label or a binding writes a name and
    resolves it against a type or a value already in hand, never against the
    module: `Row { edges: found }` reads `found`, and `edges` is the field the
    destination's `mod edges;` cannot change. A name a declaration introduces is
    not a read of one either, and neither is the name an associated `fn` gives a
    method, which `_declared_regions` leaves out of the item's own names because a
    method is not in scope unqualified in its body. `'static` writes the keyword
    as a lifetime's name, so the word has a `'` before it and names nothing: the
    type after it, `&'static Alpha`, is a read.
    """
    if index and tokens[index - 1].text == "'":
        return False  # a lifetime or a label
    if index and tokens[index - 1].text in DECLARING_KEYWORDS:
        if not (index >= 2 and tokens[index - 2].text in ("'", "*")):
            return False
    if index >= 2 and tokens[index - 1].text == "!" and tokens[index - 2].text == "macro_rules":
        return False
    return not (
        index + 1 < len(tokens)
        and tokens[index + 1].text == ":"
        and index not in bounded
    )

def _reference_paths(tokens):
    """The module-scope names an item may read, with the head written before them.

    A member name after a `.` is left to the trait-import check: a field is not
    a module-scope name, and a method is resolved by a trait being in scope. A
    name the item declares is its own, and a local shadows the module scope — but
    only over the text the local reaches, which is what `_local_names` returns a
    region for. The names a field, a key, a label, a binding or a declaration
    writes are not reads of a module-scope name either, which is what `_reads_name`
    tells apart.

    The segments before a name are the module it is read in: `super::Top::n()`
    reads `Top` in the parent module, so the head travels with the name. A path
    headed by `Self` names the item's own type, which no module name stands in
    for, so it keeps the plain-name reading it had before.
    """
    bounded = _where_names(tokens)
    values, declared = {}, {}
    for regions, names in ((_local_names(tokens), values), (_declared_regions(tokens), declared)):
        for name, low, high in regions:
            names.setdefault(name, []).append((low, high))

    def covers(names, name, index):
        return any(low <= index < high for low, high in names.get(name, ()))

    found = []
    for index, token in enumerate(tokens):
        if token.kind != "ident" or token.text in KEYWORDS:
            continue
        if index and tokens[index - 1].text == ".":
            continue
        if not _reads_name(tokens, index, bounded):
            continue
        segments, back = [], index
        while (
            back >= 2
            and tokens[back - 1].text == "::"
            and tokens[back - 2].kind == "ident"
        ):
            segments.insert(0, tokens[back - 2].text)
            back -= 2
        # A local is a value: it covers a bare name, and neither the head of a
        # path nor a name read through one. A nested declaration covers both, so
        # a path into an item the body declares reads nothing from the module.
        heads_path = index + 1 < len(tokens) and tokens[index + 1].text == "::"
        if segments and segments[0] not in ("self", "super", "crate", "Self"):
            if covers(declared, segments[0], index):
                continue
        elif not segments:
            if covers(declared, token.text, index):
                continue
            if not heads_path and covers(values, token.text, index):
                continue
        if "Self" in segments:
            segments = []
        found.append((tuple(segments), token.text))
    return found

def _references(tokens):
    """The module-scope names an item may read, whatever path head they carry."""
    return {name for _, name in _reference_paths(tokens)}

def _method_sensitive(tokens):
    """Whether a trait being in scope can change what this body resolves to.

    A method call needs its trait in scope, and `?` is treated the same way. No
    other syntax in an item body reads a trait import, so a body without either
    cannot tell that the destination imports a trait the source did not.
    """
    for index, token in enumerate(tokens):
        if token.text == "?":
            return True
        if token.text == "." and index + 1 < len(tokens) and tokens[index + 1].kind == "ident":
            following = tokens[index + 2].text if index + 2 < len(tokens) else ""
            if following in ("(", "::"):
                return True
    return False

def _uses_macro(tokens, name):
    """Whether an item expands `name!` somewhere in its own text."""
    for index, token in enumerate(tokens[:-1]):
        if token.kind == "ident" and _bare(token.text) == name and tokens[index + 1].text == "!":
            return True
    return False

def _impl_parts(tokens, tail):
    """(the type an `impl` block is for, its trait or None, its method names)."""
    head, _, listed = tail.rpartition("::")
    methods = {name for name in listed.split(",") if name}
    type_name, trait, path = None, None, []
    depth, index = 0, 0
    while index < len(tokens) and tokens[index].text != "impl":
        index += 1
    index += 1
    while index < len(tokens):
        text = tokens[index].text
        if text == "{":
            break
        if text == "<":
            depth += 1
        elif text == ">":
            depth -= 1
        elif depth == 0 and text == "for":
            trait = path[-1] if path else None
            path = []
        elif depth == 0 and tokens[index].kind == "ident" and text not in (
            "default",
            "unsafe",
            "where",
        ):
            path.append(text)
        index += 1
    type_name = path[-1] if path else None
    return type_name, trait, methods

class _Scope:
    """The names one tree binds, module by module.

    A name is bound by an item that declares it, by a `use` leaf, or by the items
    of a module a glob import names. Two bindings are the same target when they
    resolve to the same path from the crate root, so `use super::Alpha;` in a
    child and `struct Alpha` in the root agree, while a resident `fn limit` and
    the root's own `fn limit` do not.
    """

    def __init__(self, items, tokens):
        self.items = items
        self.tokens = tokens
        self.cache = {}
        self.bound_cache = {}
        self.opaque_cache = {}
        self.modules = _module_paths(items)
        self.declared = set()
        self.aliases = {}
        for item_key, item in sorted(items.items()):
            if item["kind"] in BINDING_KINDS:
                self.declared.add(_target_path(item))
            elif item["kind"] == "use":
                bound, _ = _use_bindings(item["module"], tokens.get(item_key, []))
                for name, path in bound.items():
                    self.aliases.setdefault(
                        (item["module"], name),
                        _qualify(item["module"], path, self.modules),
                    )

    def resolve(self, path):
        """The item a path names, through the imports that re-export it."""
        for _ in range(4):
            if path in self.declared:
                return path
            module, _, name = path.rpartition("::")
            target = self.aliases.get((module, name))
            if target is None or target == path:
                break
            path = target
        if path in self.declared:
            return path
        # A bare head segment is resolved from the crate root, so a slice that
        # writes the module-relative shape names nothing as written; take the one
        # item whose path ends with it, and leave the path alone if there is none
        # or more than one.
        matches = {
            declared
            for declared in self.declared
            if declared.endswith("::" + path)
        }
        return matches.pop() if len(matches) == 1 else path

    def bindings(self, module, skip=frozenset()):
        skip = frozenset(skip)
        key = (module, skip)
        if key not in self.cache:
            names, globs, imported = {}, [], set()
            for item_key, item in sorted(self.items.items()):
                if item["module"] != module or item_key in skip:
                    continue
                if item["kind"] in BINDING_KINDS:
                    names.setdefault(_leaf(item_key), set()).add(_target_path(item))
                elif item["kind"] == "use":
                    bound, targets = _use_bindings(module, self.tokens.get(item_key, []))
                    anonymous = _anonymous_imports(module, self.tokens.get(item_key, []))
                    for name, path in list(bound.items()) + [("_", p) for p in anonymous]:
                        path = _qualify(module, path, self.modules)
                        names.setdefault(name, set()).add(path)
                        imported.add((name, path))
                    globs.extend(_qualify(module, target, self.modules) for target in targets)
            self.cache[key] = (names, globs, imported)
        return self.cache[key]

    def bound_targets(self, module):
        """Every path a module binds, each resolved to the item it names.

        The name an import is bound as decides nothing here: a trait in scope
        changes what a method call resolves to whatever name it was imported
        under, `as _` included, so an import is compared by the target it names.
        """
        if module not in self.bound_cache:
            targets = set()
            for paths in self.bindings(module)[0].values():
                for path in paths:
                    targets.add(self.resolve(path))
            self.bound_cache[module] = targets
        return self.bound_cache[module]

    def imports(self, module):
        """The (name, path) pairs one module's own `use` items bind."""
        return set(self.bindings(module)[2])

    def lookup(self, name, module, skip=frozenset(), depth=2):
        """Every path *name* may mean in *module*, following one glob chain."""
        names, globs = self.bindings(module, skip)[:2]
        found = set(names.get(name, ()))
        if not found and depth > 0:
            for glob in globs:
                found |= self.lookup(name, glob, frozenset(), depth - 1)
        return found

    def targets(self, name, module, skip=frozenset()):
        """Every item *name* may mean in *module*, each resolved to what it declares."""
        return {self.resolve(path) for path in self.lookup(name, module, skip)}

    def opaque_globs(self, module, depth=2):
        """The globs *module* takes in that the gate cannot read.

        A glob names a module, and the names in scope through it are that
        module's. A module outside the scanned tree holds items the gate never
        reads, so a name the destination binds by no item and no `use` may still
        resolve through one of these, and the gate has to say it cannot tell.
        """
        key = (module, depth)
        if key in self.opaque_cache:
            return self.opaque_cache[key]
        found, pending = set(), [(module, depth)]
        seen = set()
        while pending:
            current, left = pending.pop()
            if (current, left) in seen:
                continue
            seen.add((current, left))
            for glob in self.bindings(current)[1]:
                if _in_store(glob):
                    if left > 1:
                        pending.append((glob, left - 1))
                else:
                    found.add(glob)
        self.opaque_cache[key] = found
        return found

def _shadow_failures(item, target, base_scope, current_scope, base_tokens, move):
    """A name the moved body reads must not bind to something else at the destination.

    A binding is compared as the item it names, so a base binding follows the
    move map: a block that reads a sibling which moved with it still reads it.

    The destination is read with everything in it, the items this move put there
    included. A name the move itself rebinds is the name the moved body reads, so
    skipping the moved items read the destination as if nothing bound the name at
    all, and a moved `fn limit` beside a body that calls `limit()` passed.

    The head of the path is part of the read. `super::Top` is `store::Top` where
    a root block wrote it and the root's own `Top` once the block lands in a
    child, so the head is resolved against the source module's parent at base and
    the destination's parent at head, chain and all. A `use` item's written head
    travels with it the same way, a brace group included. A parent outside the
    scanned tree is refused rather than assumed equal, because nothing it holds
    is in the inventory; so is a name that no item, no `use` and no glob the gate
    can read binds at the destination. A destination that binds the name to
    nothing at all is accepted, because that is a compile error and not a silent
    change.
    """
    failures = []
    paths = (
        _use_reference_paths(base_tokens[item["key"]])
        if item["kind"] == "use"
        else _reference_paths(base_tokens[item["key"]])
    )
    for prefix, name in paths:
        before_module = _resolved_module(item["module"], prefix)
        after_module = _resolved_module(target["module"], prefix)
        before = {
            move.get(path, path) for path in base_scope.targets(name, before_module)
        }
        after = current_scope.targets(name, after_module)
        if after and (after == before or f"{before_module}::{name}" in after):
            # The same binding, or the destination's own name for it.
            continue
        read = "::".join(prefix + (name,))
        if not after and (before_module == after_module or _in_store(after_module)):
            # A name the source module bound may still resolve through a glob the
            # gate cannot read, which is not the same as one that binds nothing.
            opaque = current_scope.opaque_globs(after_module) if before else set()
            if opaque:
                failures.append(
                    f"name shadowed: {target['key']} reads '{read}', which "
                    f"{after_module} binds by no item and no import; it takes in "
                    f"{', '.join(sorted(opaque))}, whose names the gate cannot "
                    f"read, so the name may still resolve to "
                    f"{_binding_text(before_module, before)}"
                )
            # Otherwise the name stops resolving, which is a compile error rather
            # than a silent change, and a module the tree holds binds nothing.
            continue
        failures.append(
            f"name shadowed: {target['key']} reads '{read}', bound in "
            f"{after_module} to {_binding_text(after_module, after)}, and in "
            f"{before_module} to {_binding_text(before_module, before)}"
        )
    return failures

def _vacated_failures(pairs, base_scope, current_scope, current_items, current_tokens, move):
    """A name a move takes out of a module has to keep resolving to the item.

    The shadow rule above reads the block that moved. This one reads what stays:
    an item binds a name in its module, so everything still in that module reads
    the name there, and so does every `use` that names it through that module.
    Once the item leaves, the name is bound by nothing unless the slice binds it
    again — a `use` the move records, or the path the item now has — so each
    reader is read twice, resolving to the moved item at base and to the item's
    new path at head. A reader that managed the first and not the second is
    refused by name, because that head tree either does not compile or reads
    something else under the same name.
    """
    moved_keys = {target["key"] for _, target in pairs}
    readers = {}
    for key in sorted(current_items):
        reader = current_items[key]
        if key in moved_keys:
            continue  # a block that moved reads its names under the shadow rule
        paths = (
            _use_reference_paths(current_tokens.get(key, []))
            if reader["kind"] == "use"
            else _reference_paths(current_tokens.get(key, []))
        )
        for prefix, name in paths:
            module = _resolved_module(reader["module"], prefix)
            readers.setdefault(name, []).append((module, key))
    failures = []
    for item, target in pairs:
        if item["kind"] not in BINDING_KINDS:
            continue
        source, name = item["module"], _leaf(item["key"])
        landed = _key_path(target["key"])
        before, after = {}, {}
        for module, key in readers.get(name, ()):
            if module not in before:
                # One resolution per module, because each reader asks the same
                # question of it: does the name still reach the item here?
                before[module] = {
                    move.get(path, path) for path in base_scope.targets(name, module)
                }
                after[module] = current_scope.targets(name, module)
            if landed not in before[module] or landed in after[module]:
                continue
            failures.append(
                f"vacated name: {target['key']} takes '{name}' out of {source}, and "
                f"{key} still reads it in {module}; bind it there again (a `use` of "
                f"{landed}) or move the reader too"
            )
    return failures

def _overridden_failures(pairs, base_scope, current_scope, current_items, current_tokens, move):
    """A moved item may not override the name a resident already reads.

    A resident reading `limit()` through a glob compiles beside a `fn limit`
    that lands in its module and reads the new one from then on, because an
    item wins over a glob. No import or declaration collides, so every resident
    reader of a moved name is resolved in both trees: where it reaches the moved
    item now, it has to have reached it before.
    """
    moved_keys = {target["key"] for _, target in pairs}
    landed = {}
    for _, target in pairs:
        if target["kind"] in BINDING_KINDS:
            landed.setdefault(_leaf(target["key"]), []).append(
                (_key_path(target["key"]), target["key"])
            )
    failures = []
    for key in sorted(current_items):
        reader = current_items[key]
        if key in moved_keys or key not in base_scope.items or reader["kind"] == "use":
            continue
        for prefix, name in _reference_paths(current_tokens.get(key, [])):
            if name not in landed:
                continue
            module = _resolved_module(reader["module"], prefix)
            before = {
                move.get(path, path) for path in base_scope.targets(name, module)
            }
            after = current_scope.targets(name, module)
            for path, moved_key in landed[name]:
                if path in after and path not in before:
                    failures.append(
                        f"name shadowed: {key} reads '{name}', which {moved_key} "
                        f"binds where it lands; before the move {module} read "
                        f"{_binding_text(module, before)}"
                    )
    return failures

def _macro_declared(items, tokens):
    """The names a macro invocation in the tree declares, which no item key carries.

    `tokio::task_local! { static PAUSE: .. }` is one `macro_call` item, and the
    names it declares are inside its tokens, so a `use` of one of them imports an
    item even though the scanner has no item for it. A `macro_rules!` definition
    declares nothing until it is invoked, and its own name is a macro's, which
    can never be the trait an import names.
    """
    names = set()
    for key, item in sorted(items.items()):
        if item["kind"] == "macro_call":
            names |= _declared_names(tokens.get(key, []))
    return names

def _possible_trait(resolved, base_items, current_items, declared_names):
    """Whether the tree cannot show that the resolved import names something else.

    The import's own target decides. A `trait` at that path is one; an item of
    another kind at that path is not, and the name it binds is what the shadow
    rule reads. A path the tree declares nothing at is unknown, and an unknown
    import is treated as the trait a method call could use.

    Reading the leaf name instead let an unrelated `struct Counter` anywhere in
    the store switch the rule off for a `Counter` trait the destination imports.
    """
    kinds = set()
    for items in (base_items, current_items):
        for item in items.values():
            if _target_path(item) == resolved:
                kinds.add(item["kind"])
    if "trait" in kinds:
        return True
    if kinds & BINDING_KINDS:
        return False
    return _leaf(resolved) not in declared_names

def _trait_methods(tokens):
    """The names of the members a `trait` item declares."""
    return {
        tokens[index + 1].text
        for index, token in enumerate(tokens[:-1])
        if token.text in ("fn", "const", "type") and tokens[index + 1].kind == "ident"
    }

def _called_names(tokens):
    """The names an item reads as members, through a receiver or a path."""
    return {
        token.text
        for index, token in enumerate(tokens)
        if index
        and token.kind == "ident"
        and (
            tokens[index - 1].text == "::"
            or tokens[index - 1].text == "."
            and index + 1 < len(tokens)
            and tokens[index + 1].text in ("(", "::")
        )
    }

def _in_scope(scope, module):
    """Every path a module can name a trait by: declared, imported or globbed."""
    found, pending, seen = set(), [module], set()
    while pending:
        current = pending.pop()
        if current in seen:
            continue
        seen.add(current)
        names, globs = scope.bindings(current)[:2]
        found |= {scope.resolve(path) for paths in names.values() for path in paths}
        pending.extend(glob for glob in globs if _in_store(glob))
    return found

def _trait_failures(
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
):
    """The traits in scope for an item landing or living at the destination.

    A trait in scope decides what a method call or an associated-function call
    resolves to, so each caller there is compared with the scope it had. The
    moved items are asked about the module they left, and the residents about
    the destination as it was. A trait the tree declares is read by its method
    names, gained or lost. A path the tree declares nothing at may be a trait,
    so it is held against a moved item that calls anything at all.
    """
    moved_keys = {target["key"] for _, target in pairs}
    readers = []
    for item, target in pairs:
        tokens = base_tokens[item["key"]]
        readers.append(
            (item["module"], target["key"], _references(tokens), _called_names(tokens),
             _method_sensitive(tokens), False)
        )
    for key in sorted(current_items):
        resident = current_items[key]
        if key in moved_keys or key not in base_scope.items:
            continue
        home = resident["module"]
        if home != module and module not in current_scope.bindings(home)[1]:
            continue
        tokens = current_tokens.get(key, [])
        # A resident's names are not read by the shadow rule, so none is skipped.
        readers.append((home, key, frozenset(), _called_names(tokens), False, True))
    traits = {
        _target_path(item): _trait_methods(current_tokens.get(key, []))
        for key, item in current_items.items()
        if item["kind"] == "trait"
    }
    after = _in_scope(current_scope, module)
    before = {}
    for home, *_ in readers:
        if home not in before:
            before[home] = {move.get(path, path) for path in _in_scope(base_scope, home)}
    failures = []
    for path, methods in sorted(traits.items()):
        gained = sorted(
            key
            for home, key, _, called, _, _ in readers
            if path in after and path not in before[home] and methods & called
        )
        lost = sorted(
            key
            for home, key, _, called, _, _ in readers
            if path not in after and path in before[home] and methods & called
        )
        if gained:
            failures.append(
                f"trait import: {module} has '{path}' in scope, which was not in scope "
                f"for {', '.join(gained)} before the move; a call there can resolve "
                "to something else"
            )
        if lost:
            failures.append(
                f"trait lost: '{path}' was in scope for {', '.join(lost)} and is not in "
                f"{module}; a call there can resolve to something else"
            )
    bound = current_scope.bindings(module)[0]
    for name, path in sorted((n, p) for n, paths in bound.items() for p in paths):
        resolved = current_scope.resolve(path)
        if resolved in traits:
            continue
        exposed = sorted(
            key
            for home, key, references, called, sensitive, resident in readers
            # A resident gains whatever the slice imports for the block it takes
            # in, types included, so an outside path is not held against it.
            if not resident
            and (sensitive or called)
            and name not in references
            and resolved not in before[home]
        )
        if not exposed:
            continue
        if not _possible_trait(resolved, base_items, current_items, declared_names):
            continue
        failures.append(
            f"trait import: {module} has '{path}' in scope as {name}, which was not in "
            f"scope for {', '.join(exposed)} before the move; a method call or '?' "
            "there can resolve to something else"
        )
    return failures

def _impl_failures(item, target, current, current_tokens):
    """A moved `impl` may not repeat a resident `impl`'s trait or method.

    A trait is implemented for a type once in a crate, so two `impl Trait for T`
    blocks in one module are one block too many however their methods are split:
    the type and the trait decide. An inherent `impl` is not restricted that way
    — methods may be split across modules — so two inherent blocks of one type
    collide only on a method they both define.
    """
    if item["kind"] != "impl":
        return []
    moved_type, moved_trait, moved_methods = _impl_parts(
        current_tokens[target["key"]], _key_tail(target)
    )
    if moved_type is None:
        return []
    for key in sorted(current):
        other = current[key]
        if other["kind"] != "impl" or key == target["key"]:
            continue
        if other["module"] != target["module"]:
            continue
        type_name, trait, methods = _impl_parts(current_tokens[key], _key_tail(other))
        if type_name != moved_type or trait != moved_trait:
            continue
        if moved_trait is not None:
            return [
                f"impl collision: {target['key']} implements {moved_trait} for "
                f"{moved_type}, which {key} already implements in {target['module']}; "
                "a trait is implemented for a type once, whatever the methods are"
            ]
        shared = sorted(moved_methods & methods)
        if not shared:
            continue
        return [
            f"impl collision: {target['key']} defines {', '.join(shared)} on "
            f"{moved_type}, which {key} already defines in {target['module']}; one "
            "impl of a type may not repeat a method another one defines"
        ]
    return []

def _impl_header_failures(item, target, base_scope, current_scope, base_tokens):
    """An `impl` header names its trait and its type in the module it lands in.

    The shadow rule reads the block's body, and passes a name the destination
    binds by nothing at all, because a body that reads one is a compile error the
    reviewer will meet. An `impl` moved on its own is that shape in its purest
    form: `impl Marker for Thing` names two module-scope items in its header and
    no line of its body mentions either, so a destination that binds neither is a
    slice no compiler accepts and no other rule reports. A name the source bound
    in this tree and the destination does not is refused, and the fix is a `use`
    in the destination, which is what the slice's own imports are for.
    """
    if item["kind"] != "impl":
        return []
    type_name, trait, _ = _impl_parts(base_tokens[item["key"]], _key_tail(item))
    failures = []
    for name in (trait, type_name):
        if not name:
            continue
        if not base_scope.targets(name, item["module"]):
            continue  # not a name this tree binds; the shadow rule leaves it alone
        if current_scope.targets(name, target["module"]):
            continue
        failures.append(
            f"impl header: {target['key']} reads '{name}' in its header, and "
            f"{target['module']} binds it by nothing; a moved impl needs its trait "
            "and its type in scope where it lands"
        )
    return failures

def _collision_failures(pairs, current_tokens):
    """Two blocks that land in one module may not claim one name.

    A `use` item declares no name of its own, so a moved import claims nothing
    unless the pair is read by the names it binds: two moved imports of one name
    are E0252, and a moved import beside a moved item of that name is E0255.
    """
    failures, seen = [], []
    for item, target in sorted(pairs, key=lambda pair: pair[1]["key"]):
        module = target["module"]
        if target["kind"] == "use":
            names = set(_use_bindings(module, current_tokens.get(target["key"], []))[0])
            names.discard("_")
        elif target["kind"] in BINDING_KINDS:
            names = {_leaf(target["key"])}
        else:
            continue
        for name in sorted(names):
            for other, other_name in seen:
                if other_name != name:
                    continue
                if not _name_clash(target, other, current_tokens):
                    continue
                failures.append(
                    f"name collision: {target['key']} and {other['key']} both bind "
                    f"{name} in {module}; one module binds one name"
                )
            seen.append((target, name))
    return failures

def _binds_constructor(tokens):
    """Whether a `struct` declares a value name as well as a type name.

    A unit or tuple struct declares its constructor function, so `struct Limit;`
    and `struct Limit(u32);` both put `Limit` in the value namespace. A braced
    struct declares fields and no constructor, so it names a type and nothing
    else.
    """
    if not tokens:
        return True  # nothing to read, so take the wider set and refuse
    for index, token in enumerate(tokens):
        if token.text != "struct":
            continue
        cursor = index + 1
        while cursor < len(tokens) and tokens[cursor].text not in ("{", "(", ";", "}"):
            if tokens[cursor].text in ("(", "["):
                cursor = SPLIT.match_delim(tokens, cursor)
                continue
            cursor += 1
        return cursor < len(tokens) and tokens[cursor].text != "{"
    return True

def _namespaces(kind, tokens=None):
    """The namespaces an item of this kind binds in its own module.

    The type namespace holds types, traits and modules; the value namespace
    functions, constants, statics and a struct's constructor. Two items of one
    name clash when these sets overlap.
    """
    if kind in VALUE_KINDS:
        return {"value"}
    if kind != "struct":
        return {"type"} if kind in TYPE_KINDS else set()
    return {"type", "value"} if _binds_constructor(tokens) else {"type"}

def _name_clash(left, right, tokens):
    """Whether two items of one name in one module cannot compile together.

    A `use` and an item of the name it binds are one name bound twice, in either
    direction (E0255), and refused rather than guessed at because the tree cannot
    say which namespaces an external import fills. Two declared items clash when
    they share a namespace, and a `struct` is read by what it declares: a braced
    struct names a type alone, a unit or tuple struct names its constructor too.
    """
    if "use" in (left["kind"], right["kind"]):
        return True
    return bool(
        _namespaces(left["kind"], tokens.get(left["key"]))
        & _namespaces(right["kind"], tokens.get(right["key"]))
    )

def _glob_failures(item, target, base_tokens, current_tokens):
    """A moved `use` may not point its globs at another module.

    `use super::*;` names the parent, which is another module once the item that
    writes it moves, so the names the glob brings in are another set. A glob a
    slice *adds* to a module it creates is how that module gets the names the
    block had; a glob that moves is a name set nothing in the tree records.
    """
    if item["kind"] != "use":
        return []
    before = _use_bindings(item["module"], base_tokens[item["key"]])[1]
    after = _use_bindings(target["module"], current_tokens[target["key"]])[1]
    changed = [glob for glob in before if glob not in after]
    if not changed:
        return []
    return [
        f"import target: {target['key']} globs {changed[0]} where it was, and "
        f"{', '.join(sorted(after)) or 'nothing'} where it lands; the names a glob "
        "brings in are another set, and a moved import cannot say which"
    ]

def _resident_name_failures(pairs, current, current_tokens, moved_keys):
    """A moved item may not take a name the destination's residents already bind.

    A resident `use super::row_flag_true;` and a `fn row_flag_true` that lands
    beside it are one name bound twice, which no compiler accepts. Only a
    redundant import's recorded removal makes that move legal, and then the
    import is gone from the tree this reads.
    """
    residents = {}
    for key in sorted(current):
        other = current[key]
        if key in moved_keys:
            continue
        module = other["module"]
        if other["kind"] == "use":
            names = _use_bindings(module, current_tokens.get(key, []))[0]
        elif other["kind"] in BINDING_KINDS:
            names = {_leaf(key): None}
        else:
            continue
        for name in names:
            if name != "_":
                residents.setdefault((module, name), []).append(key)
    failures = []
    for item, target in pairs:
        module = target["module"]
        if target["kind"] == "use":
            names = set(_use_bindings(module, current_tokens[target["key"]])[0])
        elif target["kind"] in BINDING_KINDS:
            names = {_leaf(target["key"])}
        else:
            continue
        for name in sorted(names):
            if name == "_":
                continue
            for key in residents.get((module, name), []):
                if not _name_clash(target, current[key], current_tokens):
                    continue
                failures.append(
                    f"name collision: {target['key']} binds {name} in {module}, which "
                    f"{key} already binds; one module binds one name"
                )
    return failures

def _order_failures(item, target, current, current_tokens):
    """A `macro_rules!` is in scope only after its own text in its own file."""
    if item["kind"] != "macro_rules":
        return []
    name = _leaf(target["key"])
    for key in sorted(current):
        other = current[key]
        if other["file"] != target["file"] or other["module"] != target["module"]:
            continue
        if other["line"] >= target["line"]:
            continue
        if not _uses_macro(current_tokens[key], name):
            continue
        return [
            f"macro ordering: {target['key']} lands after {key} in {target['file']}, "
            f"which expands {name}!; a macro_rules! is scoped to the text after it in "
            "its own file, so the block that uses it has to follow it"
        ]
    return []
