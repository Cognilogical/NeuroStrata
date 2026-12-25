#!/usr/bin/env python3
"""Extraction gate for the VectorStore impl split (Refs #1009).

A green run proves, for the trait impl named by an extraction map: (1) the map
names only the eleven pinned methods, each in its pinned child file; (2) every
listed method's trait body is exactly `self.<helper>(<params in order>).await`,
under the doc comments, attributes and signature it had; (3) its helper differs
from the base signature only in name and `pub(super)`, carries the base `cfg`
attributes and no others, and has the base body token for token with the same
comments at the same places; (4) every method not listed is unchanged, comments
included; (5) a helper name matches no trait method and no method already on
`LadybugStore`; (6) otherwise only plain `mod` declarations of the mapped files
and `use` items change in the store module, a child file holds one bare
`impl LadybugStore` plus imports of what `vector_store.rs` already imported, and
`tests/` and `src/store/ladybug/tests*` are unchanged byte for byte.

The base is always the one tree M4.1 starts from: stages are judged against it
with the cumulative map, never against the previous stage. `verify --partial`
allows a map that does not yet name all eleven.

`ci` mode is armed by adding or changing
docs/superpowers/plans/*-extraction-map.json; deleting one fails.
"""
import argparse
import importlib.util
import re
import subprocess
import sys
import tempfile
from pathlib import Path


def _load(name):
    path = Path(__file__).resolve().with_name(name)
    spec = importlib.util.spec_from_file_location(name[:-3].replace("-", "_"), path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


MOVE = _load("verify-store-move.py")
SPLIT = MOVE.SPLIT
GateError = MOVE.MoveError

MAP_PATH = re.compile(r"^docs/superpowers/plans/[^/]+-extraction-map\.json$")
MAP_NAME = "docs/superpowers/plans/2026-12-24-ladybug-m41-extraction-map.json"
# The layout table of the spec: child file stem to the methods it receives.
LAYOUT = {
    "export": ("export_graph",),
    "relink": ("relink_edges", "rebind_declared_edges"),
    "generation": (
        "begin_generation",
        "publish_generation",
        "publish_generation_cas_versioned",
        "abort_generation",
    ),
    "mutate": ("delete", "relocate"),
    "init": ("init",),
    "upsert": ("upsert",),
}
PINNED = {
    name: f"src/store/ladybug/vector_store/{stem}.rs"
    for stem, names in LAYOUT.items()
    for name in names
}
STORE_TYPE = "LadybugStore"
SOURCE = "src/store/ladybug/vector_store.rs"
IMPL = "VectorStore for LadybugStore"
CHILD_FILE = re.compile(r"^src/store/ladybug/vector_store/([a-z][a-z0-9_]*)\.rs$")
SOURCE_MODULE = "store::ladybug::vector_store"
IDENT = re.compile(r"^[a-z_][a-z0-9_]*$")


# -- extraction map ------------------------------------------------------------


def load_map(path, partial=False):
    data = MOVE._read_json(path, "extraction map")
    if not isinstance(data, dict) or set(data) != {"source", "impl", "methods"}:
        raise GateError("extraction map must have exactly the keys source, impl, methods")
    if data["source"] != SOURCE:
        raise GateError(f"extraction map source must be {SOURCE}")
    if data["impl"] != IMPL:
        raise GateError(f"extraction map impl must be {IMPL!r}")
    methods = data["methods"]
    if not isinstance(methods, dict) or not methods:
        raise GateError("extraction map methods must be a non-empty object")
    helpers = set()
    for name, entry in methods.items():
        if not isinstance(entry, dict) or set(entry) != {"helper", "file"}:
            raise GateError(f"extraction map entry {name!r} must have exactly helper and file")
        helper, file = entry["helper"], entry["file"]
        if not isinstance(helper, str) or not IDENT.match(helper):
            raise GateError(f"extraction map entry {name!r}: helper is not a plain identifier")
        if helper in helpers:
            raise GateError(f"extraction map names the helper {helper!r} twice")
        helpers.add(helper)
        if name not in PINNED:
            raise GateError(f"extraction map method {name!r} is not in the spec's layout table")
        if file != PINNED[name]:
            raise GateError(f"extraction map entry {name!r}: file must be {PINNED[name]}")
    missing = sorted(set(PINNED) - set(methods))
    if missing and not partial:
        raise GateError(f"extraction map must list all eleven methods; missing {missing}")
    return methods


# -- source elements -----------------------------------------------------------
# A region is a list of elements: a token, or the text of a comment the
# tokenizer drops. Comments keep their place among the tokens.


def _comments(gap):
    found = []
    i = 0
    while i < len(gap):
        if gap.startswith("//", i):
            end = gap.find("\n", i)
            end = len(gap) if end == -1 else end
        elif gap.startswith("/*", i):
            depth, end = 1, i + 2
            while depth and end < len(gap):
                if gap.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif gap.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                else:
                    end += 1
        else:
            i += 1
            continue
        found.append("\n".join(line.rstrip() for line in gap[i:end].split("\n")))
        i = end
    return found


class Source:
    def __init__(self, root, rel):
        self.rel = rel
        self.text = (Path(root) / rel).read_bytes().decode("utf-8")
        self.tokens = SPLIT.tokenize(self.text)

    def gap(self, index):
        """The comments between token *index* and the one before it."""
        start = self.tokens[index - 1].end if index else 0
        return _comments(self.text[start : self.tokens[index].start])

    def region(self, start, stop):
        elements = []
        for index in range(start, stop):
            elements.extend(self.gap(index))
            elements.append(self.tokens[index])
        return elements


def _texts(elements):
    return [element if isinstance(element, str) else element.text for element in elements]


def _render(elements):
    """Comparable form, keeping the punctuation spacing a macro can observe."""
    rendered = []
    for index, element in enumerate(elements):
        if isinstance(element, str):
            rendered.append("\x02" + element)
            continue
        after = elements[index + 1] if index + 1 < len(elements) else None
        joint = (
            element.joint
            and not isinstance(after, str)
            and after is not None
            and after.kind == "punct"
            and after.text not in SPLIT.DELIM_PUNCT
        )
        rendered.append(element.text + ("\x01" if joint else ""))
    return rendered


# -- impl blocks and methods ---------------------------------------------------


class Impl:
    def __init__(self, source, start, keyword, brace, close):
        self.source = source
        self.preamble = source.region(start, keyword)
        self.header = [token.text for token in source.tokens[keyword + 1 : brace]]
        self.head = source.region(keyword, brace + 1)
        self.brace = brace
        self.close = close


def _top_impls(source):
    tokens = source.tokens
    impls = []
    start = index = 0
    while index < len(tokens):
        text = tokens[index].text
        if text in ("(", "["):
            index = SPLIT.match_delim(tokens, index)
        elif text == "{":
            index = start = SPLIT.match_delim(tokens, index)
        elif text == ";":
            index = start = index + 1
        elif text == "impl" and tokens[index].kind == "ident":
            brace = index + 1
            while tokens[brace].text != "{":
                if tokens[brace].text in ("(", "["):
                    brace = SPLIT.match_delim(tokens, brace)
                else:
                    brace += 1
            close = SPLIT.match_delim(tokens, brace)
            impls.append(Impl(source, start, index, brace, close))
            index = start = close
        else:
            index += 1
    return impls


class Method:
    def __init__(self, source, start):
        tokens = source.tokens
        self.attributes = []
        index = start
        while True:
            if tokens[index].kind == "doc":
                self.attributes.append([tokens[index].text])
                index += 1
            elif tokens[index].text == "#" and tokens[index + 1].text == "[":
                end = SPLIT.match_delim(tokens, index + 1)
                self.attributes.append([token.text for token in tokens[index:end]])
                index = end
            else:
                break
        qualifiers = index
        while tokens[index].text != "fn":
            text = tokens[index].text
            if text == "(":
                index = SPLIT.match_delim(tokens, index)
            elif text in ("pub", "const", "async", "unsafe", "extern", "default") or (
                tokens[index].kind == "string"
            ):
                index += 1
            else:
                raise GateError(
                    f"unsupported impl member at {source.rel}:{tokens[index].line}"
                )
        keyword = index
        self.name = tokens[keyword + 1].text
        brace = keyword + 2
        while tokens[brace].text != "{":
            if tokens[brace].text in ("(", "["):
                brace = SPLIT.match_delim(tokens, brace)
            elif tokens[brace].text == ";":
                raise GateError(f"method without a body: {self.name} in {source.rel}")
            else:
                brace += 1
        self.end = SPLIT.match_delim(tokens, brace)
        self.preamble = source.region(start, qualifiers) + source.gap(qualifiers)
        middle = source.region(qualifiers, keyword + 2)[len(source.gap(qualifiers)) :]
        self.qualifiers = _texts(middle)[:-2]
        self.signature = _without_trailing_comma(
            source.region(keyword + 2, brace) + source.gap(brace)
        )
        self.body = [tokens[brace]] + source.region(brace + 1, self.end)

    def whole(self):
        return (
            _render(self.preamble),
            self.qualifiers,
            _render(self.signature),
            _render(self.body),
        )


def _without_trailing_comma(signature):
    """Drop the comma a formatter adds when it wraps the parameter list."""
    depth = 0
    last = None
    for index, element in enumerate(signature):
        if isinstance(element, str):
            continue
        if element.text == "(":
            depth += 1
        elif element.text == ")":
            depth -= 1
            if depth == 0:
                if last is not None and signature[last].text == ",":
                    return signature[:last] + signature[last + 1 :]
                return signature
        last = index
    return signature


def _methods(impl):
    methods = {}
    index = impl.brace + 1
    while index < impl.close - 1:
        method = Method(impl.source, index)
        if method.name in methods:
            raise GateError(f"duplicate method {method.name} in {impl.source.rel}")
        methods[method.name] = method
        index = method.end
    return methods, impl.source.gap(impl.close - 1)


def _parameters(method):
    """The parameter names after `&self`, in declared order."""
    tokens = [element for element in method.signature if not isinstance(element, str)]
    texts = [token.text for token in tokens]
    open_at = texts.index("(")
    close_at = SPLIT.match_delim(tokens, open_at) - 1
    groups, current, depth = [], [], 0
    for text in texts[open_at + 1 : close_at]:
        if text in ("(", "[", "{", "<"):
            depth += 1
        elif text in (")", "]", "}", ">"):
            depth -= 1
        elif text == "<<":
            depth += 2
        elif text == ">>":
            depth -= 2
        if text == "," and depth == 0:
            groups.append(current)
            current = []
        else:
            current.append(text)
    if current:
        groups.append(current)
    if not groups or groups[0] != ["&", "self"]:
        raise GateError(f"{method.name}: only a `&self` method can be extracted")
    names = []
    for group in groups[1:]:
        if group[:1] == ["mut"]:
            group = group[1:]
        if len(group) < 3 or group[1] != ":" or not group[0].isidentifier():
            raise GateError(f"{method.name}: every parameter must be a plain name")
        names.append(group[0])
    return names


def _is_delegation(body, helper, parameters):
    arguments = []
    for name in parameters:
        arguments += [name, ","]
    head = ["{", "self", ".", helper, "("]
    tail = [")", ".", "await", "}"]
    allowed = [head + arguments[:-1] + tail]
    if arguments:
        allowed.append(head + arguments + tail)
    return _texts(body) in allowed


def _relocation_hazards(body):
    """Paths and macros whose meaning depends on the module or file they are in."""
    tokens = [element for element in body if not isinstance(element, str)]
    hazards = []
    for index, token in enumerate(tokens[:-1]):
        if token.text in ("super", "self") and tokens[index + 1].text == "::":
            hazards.append(f"{token.text}::")
    hazards += [f"{name}!" for _, name in SPLIT._find_location_macro_invocations(tokens)]
    return hazards


# -- names already taken -------------------------------------------------------


def _fn_names(source, brace):
    tokens = source.tokens
    close = SPLIT.match_delim(tokens, brace) - 1
    index = brace + 1
    names = set()
    while index < close:
        if tokens[index].text in ("(", "[", "{"):
            index = SPLIT.match_delim(tokens, index)
            continue
        if tokens[index].text == "fn" and tokens[index + 1].kind == "ident":
            names.add(tokens[index + 1].text)
        index += 1
    return names


def _declared_names(root):
    """Method names in every trait, and in every impl that names the store type."""
    traits, on_store = set(), set()
    for path in sorted((Path(root) / "src").rglob("*.rs")):
        source = Source(root, path.relative_to(root).as_posix())
        tokens = source.tokens
        for index, token in enumerate(tokens):
            if token.kind != "ident" or token.text not in ("trait", "impl"):
                continue
            brace = index + 1
            header = []
            angle = 0
            while brace < len(tokens) and tokens[brace].text not in ("{", ";"):
                text = tokens[brace].text
                if angle <= 0 and text in (")", ","):
                    break
                if text == "<":
                    angle += 1
                elif text in (">", ">>") and tokens[brace - 1].text not in ("-", "="):
                    angle -= len(text)
                if tokens[brace].text in ("(", "["):
                    brace = SPLIT.match_delim(tokens, brace)
                    continue
                header.append(tokens[brace].text)
                brace += 1
            if brace >= len(tokens) or tokens[brace].text != "{":
                continue
            if token.text == "trait":
                traits |= _fn_names(source, brace)
            elif STORE_TYPE in header:
                on_store |= _fn_names(source, brace)
    return traits, on_store


# -- use items -----------------------------------------------------------------


def _use_bindings(tokens):
    """(attributes, visibility, path, alias) for every name a `use` item binds."""
    texts = [token.text for token in tokens]
    attributes = []
    index = 0
    while texts[index] == "#" or tokens[index].kind == "doc":
        end = index + 1 if tokens[index].kind == "doc" else SPLIT.match_delim(tokens, index + 1)
        attributes.append(" ".join(texts[index:end]))
        index = end
    keyword = texts.index("use", index)
    visibility = " ".join(texts[index:keyword])
    bindings = set()

    def tree(prefix, parts):
        path = list(prefix)
        position = 0
        while position < len(parts):
            part = parts[position]
            if part == "{":
                depth, group = 1, []
                for inner in parts[position + 1 :]:
                    depth += (inner == "{") - (inner == "}")
                    if depth == 0:
                        break
                    if inner == "," and depth == 1:
                        if group:
                            tree(path, group)
                        group = []
                    else:
                        group.append(inner)
                if group:
                    tree(path, group)
                return
            if part == "as":
                bindings.add((tuple(attributes), visibility, tuple(path), parts[position + 1]))
                return
            if part == "::":
                if position == 0 and not path:
                    path.append("")
            elif not (part == "self" and path and position == len(parts) - 1):
                path.append(part)
            position += 1
        bindings.add((tuple(attributes), visibility, tuple(path), None))

    end = len(texts) - 1 if texts[-1] == ";" else len(texts)
    tree([], texts[keyword + 1 : end])
    return bindings


def _show(binding):
    attributes, visibility, path, alias = binding
    words = [*attributes, visibility, "use", "::".join(path)]
    if alias:
        words += ["as", alias]
    return " ".join(word for word in words if word)


def _child_import_allowed(binding, source_bindings):
    attributes, visibility, path, alias = binding
    if visibility or alias or "*" in path:
        return False
    if any(not text.startswith("# [ cfg (") for text in attributes):
        return False
    if path[:3] == ("crate", "store", "ladybug"):
        return len(path) == 4 and (attributes, "", ("super", path[3]), None) in source_bindings
    return path[0] not in ("", "crate", "super", "self") and binding in source_bindings


def _names_outside_uses(root, rel):
    """Every identifier in *rel* that is not part of a `use` item."""
    names, in_use, previous = set(), False, ""
    for token in Source(root, rel).tokens:
        if token.kind == "ident" and token.text == "use":
            in_use = True
        elif in_use:
            in_use = token.text != ";"
        elif token.kind == "ident" and previous not in ("::", "."):
            # `a::Name` and `x.name` do not resolve through an import.
            names.add(token.text)
        previous = token.text
    return names


def _outside_tree(root):
    """The build inputs the extraction has no reason to touch."""
    root = Path(root)
    paths = [root / name for name in ("Cargo.toml", "Cargo.lock", "build.rs")]
    paths += sorted(root.glob("rust-toolchain*"))
    for folder in ("src", ".cargo"):
        paths += sorted((root / folder).rglob("*"))
    tree = {}
    for path in paths:
        rel = path.relative_to(root).as_posix()
        in_store = rel == "src/store/ladybug.rs" or rel.startswith("src/store/ladybug/")
        if path.is_file() and not in_store:
            tree[rel] = path.read_bytes()
    return tree


# -- the store module ----------------------------------------------------------


def _scan(root):
    items, tokens = SPLIT._scan_root_with_tokens(str(root))
    files = {SPLIT.LAYOUT_ROOT_REL}
    child = Path(root) / SPLIT.LAYOUT_CHILD_DIR_REL
    if child.is_dir():
        files |= {path.relative_to(root).as_posix() for path in child.rglob("*.rs")}
    uses = {file: set() for file in files}
    mods, others = {}, {}
    for item in items:
        if item["kind"] == "use":
            uses[item["file"]] |= _use_bindings(tokens[item["key"]])
        elif item["kind"] == "mod":
            mods[item["key"]] = (item, [token.text for token in tokens[item["key"]]])
        else:
            others[item["key"]] = item
    return files, uses, mods, others


def _store_failures(base_root, head_root, helper_files):
    failures = []
    base_files, base_uses, base_mods, base_items = _scan(base_root)
    head_files, head_uses, head_mods, head_items = _scan(head_root)

    for file in sorted(base_files - head_files):
        failures.append(f"store file removed: {file}")
    for file in sorted(head_files - base_files - helper_files):
        failures.append(f"new store file is not named by the extraction map: {file}")

    for file in sorted(head_files):
        head = head_uses[file]
        base = base_uses.get(file, set())
        if file in helper_files:
            allowed = base_uses.get(SOURCE, set())
            for binding in sorted(head - base, key=repr):
                if not _child_import_allowed(binding, allowed):
                    failures.append(
                        f"{file}: import is not one vector_store.rs had, spelled from "
                        f"crate::store::ladybug: {_show(binding)}"
                    )
        elif file == SOURCE:
            for binding in sorted(head - base, key=repr):
                failures.append(f"{file}: new or repointed use: {_show(binding)}")
            # A removed name that is still written would resolve somewhere else.
            named = _names_outside_uses(head_root, file)
            for binding in sorted(base - head, key=repr):
                if (binding[3] or binding[2][-1]) in named:
                    failures.append(f"{file}: removed use of a name still written: {_show(binding)}")
        elif head != base:
            changed = sorted(head ^ base, key=repr)[0]
            failures.append(f"{file}: use items changed: {_show(changed)}")

    expected = {
        f"mod:{SOURCE_MODULE}::{CHILD_FILE.match(file).group(1)}": CHILD_FILE.match(file).group(1)
        for file in helper_files
    }
    for key in sorted(set(base_mods) | set(head_mods)):
        base = base_mods.get(key)
        head = head_mods.get(key)
        if key in expected:
            if head is None:
                failures.append(f"missing declaration `mod {expected[key]};` in {SOURCE}")
            elif head[1] != ["mod", expected[key]] or head[0]["file"] != SOURCE:
                failures.append(
                    f"`mod {expected[key]};` must be declared plainly, without attributes "
                    f"or visibility, in {SOURCE}"
                )
        elif base is None or head is None or base[0]["hash"] != head[0]["hash"]:
            failures.append(f"mod item changed outside the extraction: {key}")

    def is_extraction_impl(item):
        if item["kind"] != "impl":
            return False
        if item["file"] == SOURCE:
            return item["key"].startswith(f"impl:{SOURCE_MODULE}::{IMPL}::")
        return item["file"] in helper_files and item["key"].startswith(
            f"impl:{SOURCE_MODULE}::{CHILD_FILE.match(item['file']).group(1)}::{STORE_TYPE}::"
        )

    base_other = {k: v for k, v in base_items.items() if not is_extraction_impl(v)}
    head_other = {k: v for k, v in head_items.items() if not is_extraction_impl(v)}
    for key in sorted(set(base_other) | set(head_other)):
        base = base_other.get(key)
        head = head_other.get(key)
        if base is None:
            failures.append(f"new item outside the extraction: {key}")
        elif head is None:
            failures.append(f"item removed: {key}")
        elif base["hash"] != head["hash"] or base["file"] != head["file"]:
            failures.append(f"item changed outside the extraction: {key}")
    return failures


def _test_tree(root):
    """Every test file by its bytes: the store item hashes ignore comments."""
    root = Path(root)
    store = root / SPLIT.LAYOUT_CHILD_DIR_REL
    paths = list((root / "tests").rglob("*"))
    for top in store.glob("tests*"):
        paths += [top, *top.rglob("*")]
    return {
        path.relative_to(root).as_posix(): path.read_bytes() for path in paths if path.is_file()
    }


def _trait_impl(root):
    source = Source(root, SOURCE)
    found = [impl for impl in _top_impls(source) if " ".join(impl.header) == IMPL]
    if len(found) != 1:
        raise GateError(f"{SOURCE} must hold exactly one `impl {IMPL}`")
    return found[0]


def _helpers(root, file):
    """The inherent methods of a child file, and what is wrong with its impls."""
    if not (Path(root) / file).is_file():
        return {}, []
    methods, failures = {}, []
    impls = _top_impls(Source(root, file))
    if len(impls) != 1:
        failures.append(f"{file}: must hold exactly one `impl {STORE_TYPE}`")
    for impl in impls:
        if impl.header != [STORE_TYPE] or any(
            not isinstance(element, str) for element in impl.preamble
        ):
            failures.append(f"{file}: the helper impl must be a bare `impl {STORE_TYPE}`")
        found, _ = _methods(impl)
        for name, method in found.items():
            if name in methods:
                raise GateError(f"duplicate method {name} in {file}")
            methods[name] = method
    return methods, failures


def _new_extraction_failures(name, helper_name, base, head, helper):
    failures = []
    if base.qualifiers != ["async"]:
        return [f"{name}: only a plain `async fn` can be extracted"]
    parameters = _parameters(base)
    if _render(head.preamble) != _render(base.preamble):
        failures.append(f"{name}: doc comments, attributes or comments above the method changed")
    if head.qualifiers != base.qualifiers or _render(head.signature) != _render(base.signature):
        failures.append(f"{name}: the trait method signature changed")
    if not _is_delegation(head.body, helper_name, parameters):
        call = f"self.{helper_name}({', '.join(parameters)}).await"
        failures.append(f"{name}: the delegation body must be exactly `{call}`")
    if helper is None:
        return failures + [f"{name}: helper {helper_name} does not exist"]
    if helper.qualifiers != ["pub", "(", "super", ")", "async"]:
        failures.append(f"{helper_name}: must be `pub(super) async fn`")
    cfgs = [attribute for attribute in base.attributes if attribute[:3] == ["#", "[", "cfg"]]
    if helper.attributes != cfgs:
        failures.append(
            f"{helper_name}: must carry the cfg attribute of {name} and no other attribute "
            "or doc comment"
        )
    if _render(helper.signature) != _render(base.signature):
        failures.append(f"{helper_name}: signature differs from {name}")
    expected, actual = _render(base.body), _render(helper.body)
    if actual != expected:
        at = next(
            (i for i, pair in enumerate(zip(expected, actual)) if pair[0] != pair[1]),
            min(len(expected), len(actual)),
        )
        line = next(
            (e.line for e in helper.body[at:] if not isinstance(e, str)), helper.body[0].line
        )
        failures.append(
            f"{helper_name}: body differs from {name} near helper line {line}: "
            f"base {' '.join(expected[at : at + 6])!r}, helper {' '.join(actual[at : at + 6])!r}"
        )
    for hazard in _relocation_hazards(base.body):
        failures.append(f"{name}: body uses `{hazard}`, which means something else after a move")
    return failures


def check(base_root, head_root, methods):
    """Every failure of the head tree against the base tree and the map."""
    helper_files = {entry["file"] for entry in methods.values()}
    base_impl, head_impl = _trait_impl(base_root), _trait_impl(head_root)
    base_methods, base_tail = _methods(base_impl)
    head_methods, head_tail = _methods(head_impl)
    failures = []

    if _render(head_impl.preamble + head_impl.head) != _render(
        base_impl.preamble + base_impl.head
    ) or head_tail != base_tail:
        failures.append(f"the `impl {IMPL}` header, attributes or comments changed")
    if list(base_methods) != list(head_methods):
        changed = sorted(set(base_methods) ^ set(head_methods))
        failures.append(
            f"the methods of the trait impl were added, removed or reordered: {changed}"
        )

    head_helpers = {}
    for file in sorted(helper_files):
        if (Path(base_root) / file).exists():
            failures.append(f"{file} already exists in the base; use the pre-M4.1 tree")
        head_helpers[file], problems = _helpers(head_root, file)
        failures.extend(problems)

    base_traits, store_names = _declared_names(base_root)
    trait_names = base_traits | _declared_names(head_root)[0]

    for name, entry in methods.items():
        helper_name, file = entry["helper"], entry["file"]
        base, head = base_methods.get(name), head_methods.get(name)
        if base is None or head is None:
            failures.append(f"{name}: not a method of `impl {IMPL}`")
            continue
        if helper_name != f"{name}_body":
            failures.append(f"{name}: the helper must be named {name}_body, not {helper_name}")
        if helper_name in trait_names or helper_name in store_names:
            failures.append(
                f"{helper_name}: this name is already a method on a trait or on {STORE_TYPE}"
            )
        helper = head_helpers[file].get(helper_name)
        failures.extend(_new_extraction_failures(name, helper_name, base, head, helper))

    for name, base in base_methods.items():
        head = head_methods.get(name)
        if name not in methods and head is not None and head.whole() != base.whole():
            failures.append(f"{name}: changed but not listed in the extraction map")

    for file in sorted(helper_files):
        listed = {e["helper"] for e in methods.values() if e["file"] == file}
        for name in sorted(set(head_helpers[file]) - listed):
            failures.append(f"{file}: method {name} is not a helper named by the map")

    failures.extend(_store_failures(base_root, head_root, helper_files))

    base_outside, head_outside = _outside_tree(base_root), _outside_tree(head_root)
    for path in sorted(set(base_outside) | set(head_outside)):
        if base_outside.get(path) != head_outside.get(path):
            failures.append(f"file changed outside the store: {path}")

    base_tests, head_tests = _test_tree(base_root), _test_tree(head_root)
    for path in sorted(set(base_tests) | set(head_tests)):
        if base_tests.get(path) != head_tests.get(path):
            failures.append(f"test file changed: {path}")
    return failures


def report(failures, methods):
    if failures:
        for failure in failures:
            print(f"FAIL: {failure}", file=sys.stderr)
        return 1
    print(f"extraction conserved: {len(methods)} listed method(s)")
    return 0


def run_ci(base_ref, root):
    root = Path(root).resolve()
    merge_base = MOVE._git(root, "merge-base", base_ref, "HEAD").stdout.strip()
    if not merge_base:
        raise GateError(f"no merge base between {base_ref} and HEAD")
    changes = MOVE._name_status(root, merge_base)
    maps = {path: status for status, path in changes if MAP_PATH.match(path)}
    deleted = sorted(path for path, status in maps.items() if status == "D")
    if deleted:
        raise GateError(f"extraction map was deleted: {deleted[0]}")
    if not maps:
        children = {f"{SPLIT.LAYOUT_CHILD_DIR_REL}/vector_store/{stem}.rs" for stem in LAYOUT}
        added = sorted(path for status, path in changes if status == "A" and path in children)
        if added:
            raise GateError(f"{added[0]} is new but the change has no extraction map")
        print("no store extraction in this change")
        return 0
    if len(maps) > 1:
        raise GateError(f"more than one extraction map in this change: {sorted(maps)}")
    ((path, status),) = maps.items()
    if path != MAP_NAME:
        raise GateError(f"the extraction map must be {MAP_NAME}, not {path}")
    if status != "A":
        raise GateError(
            f"{path} already exists at the merge base, which is therefore not the pre-M4.1 tree"
        )
    with tempfile.TemporaryDirectory(prefix="store-extraction-ci-") as tmp:
        head_dir = MOVE._archive(root, "HEAD", Path(tmp) / "head")
        base_dir = MOVE._archive(root, merge_base, Path(tmp) / "base")
        methods = load_map(head_dir / path)
        return report(check(base_dir, head_dir, methods), methods)


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="verify-store-extraction.py", description=__doc__.splitlines()[0]
    )
    parser.add_argument("mode", nargs="?", choices=["verify", "ci"], default="verify")
    parser.add_argument("--base", help="verify mode: base source root")
    parser.add_argument("--root", default=".", help="tree to verify (default: .)")
    parser.add_argument("--map", help="verify mode: extraction map JSON")
    parser.add_argument(
        "--partial", action="store_true", help="verify mode: a stage, not all eleven yet"
    )
    parser.add_argument("--base-ref", dest="base_ref", help="ci mode: the ref to merge-base against")
    args = parser.parse_args(argv)
    try:
        if args.mode == "ci":
            if not args.base_ref:
                parser.error("ci mode needs --base-ref")
            if args.partial:
                parser.error("ci mode requires all eleven methods")
            return run_ci(args.base_ref, args.root)
        if not args.base or not args.map:
            parser.error("verify mode needs --base and --map")
        methods = load_map(args.map, args.partial)
        return report(check(args.base, args.root, methods), methods)
    except (
        GateError,
        SPLIT.VerifierError,
        subprocess.CalledProcessError,
        OSError,
        UnicodeDecodeError,
        IndexError,
        ValueError,
    ) as exc:
        print(f"FAIL: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
