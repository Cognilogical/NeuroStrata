#!/usr/bin/env python3
"""Verify the store area index (spec item 4.4, E11).

Reads docs/features-api/store-areas.json, scans the store tree, and checks that every
file is mapped, every path exists, sizes are within limits, and the
generated index matches the committed one.

Usage:
    python3 -I scripts/verify-store-index.py index --root . \\
        --areas docs/features-api/store-areas.json [--check | --out FILE]

Exit codes: 0 pass, 1 a rule failed, 2 unusable input.
"""
from __future__ import annotations

import argparse
import importlib.util
import re
import sys
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent

# Import the Rust parser from verify-store-split.py (by path, registered in
# sys.modules before exec_module, as verify_m1_test_extraction.py:60-84 does).
_spec = importlib.util.spec_from_file_location(
    "verify_store_split", SCRIPT_DIR / "verify-store-split.py"
)
if _spec is None or _spec.loader is None:
    raise SystemExit("cannot import verify-store-split.py")
_verify = importlib.util.module_from_spec(_spec)
sys.modules["verify_store_split"] = _verify
_spec.loader.exec_module(_verify)

# The shared attribute spellings (r# idents, cfg(test,)), also by path.
_attrs_spec = importlib.util.spec_from_file_location(
    "store_rust_attrs", SCRIPT_DIR / "store_rust_attrs.py"
)
if _attrs_spec is None or _attrs_spec.loader is None:
    raise SystemExit("cannot import store_rust_attrs.py")
_attrs = importlib.util.module_from_spec(_attrs_spec)
sys.modules["store_rust_attrs"] = _attrs
_attrs_spec.loader.exec_module(_attrs)

Token = _verify.Token
VerifierError = _verify.VerifierError
tokenize = _verify.tokenize
match_delim = _verify.match_delim
_normalized_ident_text = _verify._normalized_ident_text

LINE_LIMIT = 2000
BYTE_LIMIT = 120_000

STORE_ROOT_REL = "src/store/ladybug.rs"
STORE_CHILD_DIR_REL = "src/store/ladybug"
TEST_MODULE_FILE_REL = "src/store/ladybug/tests.rs"
TEST_MODULE_DIR_REL = "src/store/ladybug/tests/"
INDEX_REL = "docs/features-api/store-index.md"


class RuleFailure:
    """A single rule violation."""

    def __init__(self, rule: str, detail: str) -> None:
        self.rule = rule
        self.detail = detail

    def __str__(self) -> str:
        return f"error: {self.rule}: {self.detail}"


class UnusableInput(Exception):
    """The areas file is missing or malformed (exit 2)."""


# ---------------------------------------------------------------------------
# Areas file loading and validation
# ---------------------------------------------------------------------------


def load_areas(path: Path) -> dict:
    """Load and validate the areas file. Raises UnusableInput on failure."""
    if not path.is_file():
        raise UnusableInput(f"missing areas file: {path}")
    try:
        doc = _attrs.load_strict_json(path, "areas file")
    except _attrs.StrictJsonError as exc:
        raise UnusableInput(str(exc)) from exc
    if not isinstance(doc, dict):
        raise UnusableInput(f"malformed areas file {path}: top level must be an object")
    if doc.get("schema_version") != 1:
        raise UnusableInput(f"malformed areas file {path}: schema_version must be 1")
    module_root = doc.get("module_root")
    if not isinstance(module_root, str) or not module_root:
        raise UnusableInput(f"malformed areas file {path}: module_root must be a non-empty string")
    root_test_modules = doc.get("root_test_modules")
    if not isinstance(root_test_modules, list) or not all(
        isinstance(m, str) and m for m in root_test_modules
    ):
        raise UnusableInput(
            f"malformed areas file {path}: root_test_modules must be a list of non-empty strings"
        )
    areas = doc.get("areas")
    if not isinstance(areas, dict):
        raise UnusableInput(f"malformed areas file {path}: areas must be an object")
    for name, area in areas.items():
        if not isinstance(name, str) or not name:
            raise UnusableInput(f"malformed areas file {path}: area names must be non-empty strings")
        if not isinstance(area, dict):
            raise UnusableInput(f"malformed areas file {path}: area {name!r} must be an object")
        test = area.get("test")
        if not isinstance(test, str) or not test:
            raise UnusableInput(
                f"malformed areas file {path}: area {name!r} test must be a non-empty string"
            )
        production = area.get("production", [])
        if not isinstance(production, list) or not all(
            isinstance(p, str) and p for p in production
        ):
            raise UnusableInput(
                f"malformed areas file {path}: area {name!r} production must be a list of non-empty strings"
            )
        mounted = area.get("mounted_test_modules", [])
        if not isinstance(mounted, list) or not all(
            isinstance(m, str) and m for m in mounted
        ):
            raise UnusableInput(
                f"malformed areas file {path}: area {name!r} mounted_test_modules must be a list of non-empty strings"
            )
        sibling_modules = area.get("sibling_modules", [])
        if not isinstance(sibling_modules, list) or not all(
            isinstance(s, str) and s for s in sibling_modules
        ):
            raise UnusableInput(
                f"malformed areas file {path}: area {name!r} sibling_modules must be a list of non-empty strings"
            )
        untested = area.get("untested", [])
        if not isinstance(untested, list):
            raise UnusableInput(
                f"malformed areas file {path}: area {name!r} untested must be a list"
            )
        for entry in untested:
            if not isinstance(entry, dict):
                raise UnusableInput(
                    f"malformed areas file {path}: area {name!r} untested entries must be objects"
                )
            if not isinstance(entry.get("path"), str) or not entry["path"]:
                raise UnusableInput(
                    f"malformed areas file {path}: area {name!r} untested entry path must be a non-empty string"
                )
            if not isinstance(entry.get("reason"), str) or not entry["reason"]:
                raise UnusableInput(
                    f"malformed areas file {path}: area {name!r} untested entry reason must be a non-empty string"
                )
    return doc


# ---------------------------------------------------------------------------
# Tree scanning
# ---------------------------------------------------------------------------


def _collect_rs_files(root: Path) -> list[Path]:
    """Collect all .rs files under the store: ladybug.rs + ladybug/**."""
    found: list[Path] = []
    main = root / STORE_ROOT_REL
    if main.is_file():
        found.append(main)
    child_dir = root / STORE_CHILD_DIR_REL
    if child_dir.is_dir():
        for path in sorted(child_dir.rglob("*.rs")):
            if path.is_file():
                found.append(path)
    return sorted(set(found))


def _rel(root: Path, path: Path) -> str:
    return path.relative_to(root).as_posix()


def _is_under_tests_dir(rel: str) -> bool:
    return rel.startswith(TEST_MODULE_DIR_REL)


def _file_line_count(path: Path) -> int:
    data = path.read_bytes()
    return data.count(b"\n")


def _file_byte_count(path: Path) -> int:
    return len(path.read_bytes())


# ---------------------------------------------------------------------------
# Token-based analysis
# ---------------------------------------------------------------------------


def _has_test_attribute(tokens: list[Token]) -> bool:
    """Whether the token stream contains #[test] or #[tokio::test]."""
    return _attrs.has_test_attribute(tokens)


def _is_test_path(words: list[str]) -> bool:
    """Whether an attribute's path ends in `test`, whatever follows it:
    `test`, `r#test`, `tokio::test(..)`, `::tokio::test`. A `cfg` gate is not."""
    return _attrs.is_test_path(words)


def _is_test_attr_inner(inner: list[Token]) -> bool:
    """Whether attribute inner tokens declare a test."""
    return _attrs.is_test_attribute(inner)


def _is_cfg_test_attr(tokens: list[Token], hash_idx: int) -> int | None:
    """If tokens[hash_idx] starts exactly #[cfg(test)] (cfg(test,) included),
    return the index after the closing bracket; otherwise None."""
    return _attrs.is_cfg_test_attr_at(tokens, hash_idx)


def find_root_cfg_test_mods(root: Path) -> list[str]:
    """Find all ROOT-scope #[cfg(test)] mod declarations in ladybug.rs.

    Only declarations at brace depth 0 count: a `#[cfg(test)] mod x;` nested
    inside another mod is not a root test module.
    """
    ladybug_path = root / STORE_ROOT_REL
    if not ladybug_path.is_file():
        return []
    return _cfg_test_file_mods(ladybug_path)


def _cfg_test_file_mods(path: Path) -> list[str]:
    """The `#[cfg(test)] mod x;` declarations at brace depth 0 of one file."""
    text = path.read_text(encoding="utf-8")
    tokens = tokenize(text)
    mods: list[str] = []
    i = 0
    n = len(tokens)
    depth = 0
    while i < n:
        tok = tokens[i]
        # Any delimiter: a `mod` inside a macro body declares nothing.
        if tok.text in ("{", "(", "["):
            depth += 1
            i += 1
            continue
        if tok.text in ("}", ")", "]"):
            depth = max(0, depth - 1)
            i += 1
            continue
        if depth == 0 and tok.text == "#":
            after = _is_cfg_test_attr(tokens, i)
            if after is not None:
                # Skip visibility modifiers between the attribute and `mod`
                j = after
                while j < n:
                    if tokens[j].text == "pub":
                        j += 1
                        if j < n and tokens[j].text == "(":
                            try:
                                j = match_delim(tokens, j)
                            except VerifierError:
                                break
                        continue
                    if tokens[j].kind == "doc":
                        j += 1
                        continue
                    if tokens[j].text == "#" and j + 1 < n and tokens[j + 1].text == "[":
                        # Another attribute; skip it
                        try:
                            j = match_delim(tokens, j + 1)
                        except VerifierError:
                            break
                        continue
                    break
                if j < n and tokens[j].text == "mod" and j + 1 < n:
                    if tokens[j + 1].kind == "ident":
                        name = _normalized_ident_text(tokens[j + 1].text)
                        # Only root-level: the next token after the name must be `;`
                        if j + 2 < n and tokens[j + 2].text == ";":
                            mods.append(name)
                i = after
                continue
        i += 1
    return mods


def _declared_idents(tokens: list[Token]) -> set[str]:
    """Collect identifiers declared by items in the token stream:
    fn, struct, enum, union, trait, type, const, static, mod names,
    macro_rules! names, and method names inside impl blocks."""
    idents: set[str] = set()
    i = 0
    n = len(tokens)
    while i < n:
        tok = tokens[i]
        text = tok.text
        if text in ("fn", "struct", "enum", "union", "trait", "type", "const", "static", "mod"):
            j = i + 1
            # Skip `mut` after `static`
            if text == "static" and j < n and tokens[j].text == "mut":
                j += 1
            # Skip `unsafe`/`extern`/`async` after `const` or `fn`
            if text in ("const", "fn") and j < n and tokens[j].text in (
                "unsafe",
                "extern",
                "async",
            ):
                j += 1
            if j < n and tokens[j].kind == "ident":
                idents.add(_normalized_ident_text(tokens[j].text))
        if (
            _normalized_ident_text(text) == "macro_rules"
            and i + 2 < n
            and tokens[i + 1].text == "!"
            and tokens[i + 2].kind == "ident"
        ):
            idents.add(_normalized_ident_text(tokens[i + 2].text))
        i += 1
    # Also collect method names inside impl blocks
    idents.update(_impl_method_names(tokens))
    return idents


def _impl_method_names(tokens: list[Token]) -> set[str]:
    """Collect method names from impl blocks."""
    names: set[str] = set()
    i = 0
    n = len(tokens)
    while i < n:
        if tokens[i].text == "impl":
            # Find the opening brace of the impl body
            j = i + 1
            depth = 0
            while j < n:
                t = tokens[j].text
                if t in ("(", "["):
                    try:
                        j = match_delim(tokens, j)
                    except VerifierError:
                        break
                    continue
                if t == "<":
                    depth += 1
                elif t == ">":
                    depth = max(0, depth - 1)
                elif t == "{" and depth == 0:
                    break
                elif t == ";" and depth == 0:
                    break
                j += 1
            if j < n and tokens[j].text == "{":
                try:
                    close = match_delim(tokens, j)
                except VerifierError:
                    i += 1
                    continue
                # Scan the impl body for fn names
                k = j + 1
                while k < close - 1:
                    if tokens[k].text == "fn" and k + 1 < close - 1:
                        if tokens[k + 1].kind == "ident":
                            names.add(_normalized_ident_text(tokens[k + 1].text))
                    k += 1
                i = close
                continue
        i += 1
    return names


def _all_idents_in_file(path: Path) -> set[str]:
    """All identifier tokens in a file (for whole-word matching)."""
    text = path.read_text(encoding="utf-8")
    tokens = tokenize(text)
    return {
        _normalized_ident_text(t.text) for t in tokens if t.kind == "ident"
    }


# ---------------------------------------------------------------------------
# Rule checking
# ---------------------------------------------------------------------------


def check_rules(root: Path, areas_doc: dict) -> list[RuleFailure]:
    """Run all rules. Returns a list of failures (empty means pass).

    Raises UnusableInput when the store tree carries source the scanners
    cannot see (`include!` or a `#[path]` attribute).
    """
    failures: list[RuleFailure] = []
    module_root_rel = areas_doc["module_root"]
    root_test_modules = set(areas_doc["root_test_modules"])
    areas = areas_doc["areas"]

    # -- Collect all listed paths and check existence ----------------------
    all_listed_paths: set[str] = set()
    all_listed_paths.add(module_root_rel)
    for name, area in areas.items():
        all_listed_paths.add(area["test"])
        for p in area.get("production", []):
            all_listed_paths.add(p)
        for entry in area.get("untested", []):
            all_listed_paths.add(entry["path"])

    for rel in sorted(all_listed_paths):
        if not (root / rel).exists():
            failures.append(RuleFailure("missing path", rel))

    # -- module_root checks -------------------------------------------------
    module_root_path = root / module_root_rel
    if module_root_path.is_file():
        data = module_root_path.read_bytes()
        line_count = data.count(b"\n")
        byte_count = len(data)
        if line_count > LINE_LIMIT:
            failures.append(
                RuleFailure(
                    "oversize",
                    f"{module_root_rel} has {line_count} lines (limit {LINE_LIMIT})",
                )
            )
        if byte_count > BYTE_LIMIT:
            failures.append(
                RuleFailure(
                    "oversize",
                    f"{module_root_rel} has {byte_count} bytes (limit {BYTE_LIMIT})",
                )
            )
        try:
            text = data.decode("utf-8")
            tokens = tokenize(text)
            if _has_test_attribute(tokens):
                failures.append(
                    RuleFailure(
                        "test in module root",
                        f"{module_root_rel} holds a test attribute (module_root must hold none)",
                    )
                )
        except (UnicodeDecodeError, VerifierError) as exc:
            failures.append(
                RuleFailure(
                    "module root cannot be parsed",
                    f"{module_root_rel}: {exc}",
                )
            )

    # -- Scan the store tree -------------------------------------------------
    rs_files = _collect_rs_files(root)
    rel_files = {_rel(root, p): p for p in rs_files}

    # The scanners cannot see past include! or #[path]: refuse both.
    for rel in sorted(rel_files):
        path = rel_files[rel]
        try:
            tokens = tokenize(path.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError) as exc:
            raise UnusableInput(f"cannot read store file {rel}: {exc}") from exc
        except VerifierError as exc:
            raise UnusableInput(f"cannot parse store file {rel}: {exc}") from exc
        path_attr_lines = _verify._find_path_attributes(tokens)
        if path_attr_lines:
            raise UnusableInput(
                f"unsupported #[path] attribute at {rel}:{path_attr_lines[0]}"
            )
        include_lines = _attrs.find_include_macro_lines(tokens)
        if include_lines:
            raise UnusableInput(
                f"unsupported include! macro at {rel}:{include_lines[0]}"
            )

    # Classify each file
    root_test_module_files: dict[str, str] = {}  # module name -> rel path
    for mod_name in root_test_modules:
        candidate = f"{STORE_CHILD_DIR_REL}/{mod_name}.rs"
        if candidate == module_root_rel:
            continue  # module_root is handled separately
        if candidate in rel_files:
            root_test_module_files[mod_name] = candidate

    # A child file may mount its own test module: that file is a test file.
    mounted_test_files: set[str] = set()
    for rel, path in rel_files.items():
        if rel in (STORE_ROOT_REL, module_root_rel) or _is_under_tests_dir(rel):
            continue
        for mod_name in _cfg_test_file_mods(path):
            stem = f"{rel[:-len('.rs')]}/{mod_name}"
            for candidate in (f"{stem}.rs", f"{stem}/mod.rs"):
                if candidate in rel_files:
                    mounted_test_files.add(candidate)

    test_files_under_tests: list[str] = []  # rel paths under tests/
    production_files: list[str] = []  # rel paths that are production

    for rel, path in sorted(rel_files.items()):
        if rel == module_root_rel:
            continue  # handled separately
        if _is_under_tests_dir(rel):
            test_files_under_tests.append(rel)
        elif rel in root_test_module_files.values():
            pass  # claimed by root_test_modules
        elif rel in mounted_test_files:
            pass  # claimed by an area's mounted_test_modules
        else:
            production_files.append(rel)

    # -- Rule: every mounted test module is claimed by exactly one area ------
    claims: dict[str, list[str]] = {}
    for name, area in areas.items():
        for rel in area.get("mounted_test_modules", []):
            claims.setdefault(rel, []).append(name)
    for rel in sorted(mounted_test_files - set(claims)):
        failures.append(RuleFailure("unmapped test file", rel))
    for rel, names in sorted(claims.items()):
        if rel not in mounted_test_files:
            failures.append(
                RuleFailure("unmapped test file", f"{rel} is not a mounted test module")
            )
        elif len(names) > 1:
            failures.append(
                RuleFailure("two areas", f"{rel} claimed by {', '.join(sorted(names))}")
            )

    # -- Rule: every file under tests/** in exactly one area's test subtree --
    area_test_subtrees: dict[str, list[str]] = {}  # area name -> list of test file rels
    for name, area in areas.items():
        test_path = area["test"]
        prefix = test_path.rstrip("/") + "/"
        # Single-file area: test path is a file
        if not test_path.endswith("/") and (root / test_path).is_file():
            matched = [rel for rel in test_files_under_tests if rel == test_path]
        else:
            # The directory, and the area's own module file beside it.
            module_file = test_path.rstrip("/") + ".rs"
            matched = [
                rel
                for rel in test_files_under_tests
                if rel.startswith(prefix) or rel == module_file
            ]
        area_test_subtrees[name] = matched

    # Check each test file under tests/ is in exactly one area
    shared_file = f"{module_root_rel[:-len('.rs')]}/common.rs"
    shared_prefix = shared_file[: -len(".rs")] + "/"
    for rel in test_files_under_tests:
        # Helpers two or more areas use belong to none and hold no tests.
        if rel == shared_file or rel.startswith(shared_prefix):
            try:
                tokens = tokenize((root / rel).read_text(encoding="utf-8"))
            except (UnicodeDecodeError, VerifierError) as exc:
                failures.append(RuleFailure("test in shared module", f"{rel} cannot be parsed: {exc}"))
                continue
            if _has_test_attribute(tokens):
                failures.append(RuleFailure("test in shared module", rel))
            continue
        claiming_areas = [
            name for name, matched in area_test_subtrees.items() if rel in matched
        ]
        if len(claiming_areas) == 0:
            failures.append(RuleFailure("unmapped test file", rel))
        elif len(claiming_areas) > 1:
            failures.append(
                RuleFailure("two areas", f"{rel} claimed by {', '.join(sorted(claiming_areas))}")
            )

    # -- Rule: every other .rs under the store is in production or untested --
    all_production_listed: set[str] = set()
    all_untested_listed: set[str] = set()
    for name, area in areas.items():
        for p in area.get("production", []):
            all_production_listed.add(p)
        for entry in area.get("untested", []):
            all_untested_listed.add(entry["path"])

    for rel in production_files:
        if rel not in all_production_listed and rel not in all_untested_listed:
            failures.append(RuleFailure("unmapped production", rel))

    # -- Rule: root_test_modules files are not in production or untested -----
    for mod_name, rel in root_test_module_files.items():
        if rel in all_production_listed:
            failures.append(
                RuleFailure(
                    "unmapped production",
                    f"{rel} (root test module {mod_name}) listed in production",
                )
            )
        if rel in all_untested_listed:
            failures.append(
                RuleFailure(
                    "unmapped production",
                    f"{rel} (root test module {mod_name}) listed in untested",
                )
            )

    # -- Rule: mounted test modules are not in production or untested -------
    for rel in sorted(mounted_test_files):
        for listed, key in ((all_production_listed, "production"), (all_untested_listed, "untested")):
            if rel in listed:
                failures.append(
                    RuleFailure("unmapped production", f"{rel} (mounted test module) listed in {key}")
                )

    # -- Rule: every test file within size limits ----------------------------
    all_test_files = (
        set(test_files_under_tests)
        | set(root_test_module_files.values())
        | mounted_test_files
    )
    for rel in sorted(all_test_files):
        path = root / rel
        if not path.is_file():
            continue
        data = path.read_bytes()
        line_count = data.count(b"\n")
        byte_count = len(data)
        if line_count > LINE_LIMIT:
            failures.append(
                RuleFailure("oversize", f"{rel} has {line_count} lines (limit {LINE_LIMIT})")
            )
        if byte_count > BYTE_LIMIT:
            failures.append(
                RuleFailure("oversize", f"{rel} has {byte_count} bytes (limit {BYTE_LIMIT})")
            )

    # -- Rule: every area's test subtree holds at least one test attribute ---
    for name, area in areas.items():
        test_path = area["test"]
        matched = area_test_subtrees.get(name, [])
        has_test = False
        for rel in matched:
            path = root / rel
            if not path.is_file():
                continue
            try:
                tokens = tokenize(path.read_text(encoding="utf-8"))
                if _has_test_attribute(tokens):
                    has_test = True
                    break
            except (UnicodeDecodeError, VerifierError):
                continue
        # Also check the test path itself if it's a single file
        if not has_test and (root / test_path).is_file():
            try:
                tokens = tokenize((root / test_path).read_text(encoding="utf-8"))
                if _has_test_attribute(tokens):
                    has_test = True
            except (UnicodeDecodeError, VerifierError):
                pass
        if not has_test:
            failures.append(RuleFailure("empty area", name))

    # -- Rule: refused untested ----------------------------------------------
    # Collect all identifiers declared by each production file
    prod_decls: dict[str, set[str]] = {}  # rel -> set of declared idents
    for rel in sorted(all_production_listed | all_untested_listed):
        path = root / rel
        if not path.is_file():
            continue
        try:
            tokens = tokenize(path.read_text(encoding="utf-8"))
            prod_decls[rel] = _declared_idents(tokens)
        except (UnicodeDecodeError, VerifierError):
            prod_decls[rel] = set()

    # Collect all identifiers appearing in any test file
    test_idents: set[str] = set()
    for rel in sorted(all_test_files):
        path = root / rel
        if not path.is_file():
            continue
        try:
            test_idents.update(_all_idents_in_file(path))
        except (UnicodeDecodeError, VerifierError):
            continue
    # Also include the module_root's identifiers
    if module_root_path.is_file():
        try:
            test_idents.update(_all_idents_in_file(module_root_path))
        except (UnicodeDecodeError, VerifierError):
            pass

    # For each untested entry, check if any test file names an identifier
    # that only this production file declares
    for name, area in areas.items():
        for entry in area.get("untested", []):
            rel = entry["path"]
            if rel not in prod_decls:
                continue
            my_decls = prod_decls[rel]
            # Find identifiers declared only by this file
            for ident in my_decls:
                declared_elsewhere = any(
                    ident in decls and other != rel
                    for other, decls in prod_decls.items()
                )
                if declared_elsewhere:
                    continue
                if ident in test_idents:
                    failures.append(
                        RuleFailure(
                            "refused untested",
                            f"{rel} declares {ident!r} which appears in a test file",
                        )
                    )
                    break

    # -- Rule: every root #[cfg(test)] mod is in root_test_modules, and every
    #    listed root_test_modules entry IS an actual root #[cfg(test)] mod ----
    actual_root_mods = set(find_root_cfg_test_mods(root))
    for mod_name in sorted(actual_root_mods - root_test_modules):
        failures.append(RuleFailure("unknown root test module", mod_name))
    for mod_name in sorted(root_test_modules - actual_root_mods):
        failures.append(RuleFailure("root test module not declared", mod_name))

    return failures


# ---------------------------------------------------------------------------
# Index generation
# ---------------------------------------------------------------------------


def generate_index(root: Path, areas_doc: dict) -> str:
    """Generate the deterministic index document."""
    areas = areas_doc["areas"]
    lines: list[str] = []
    lines.append("# Store area index")
    lines.append("")
    lines.append("Generated by scripts/verify-store-index.py. Do not edit by hand.")
    lines.append("")
    for name in sorted(areas.keys()):
        area = areas[name]
        lines.append(f"## {name}")
        lines.append("")
        test_path = area["test"]
        lines.append(f"- Test: `{test_path}`")
        lines.append(f"- Filter: `store::ladybug::tests::{name}`")
        production = area.get("production", [])
        if production:
            lines.append("- Production:")
            for p in sorted(production):
                lines.append(f"  - `{p}`")
        else:
            lines.append("- Production: none")
        siblings = area.get("sibling_modules", [])
        if siblings:
            lines.append("- Sibling modules:")
            for s in sorted(siblings):
                lines.append(f"  - `{s}`")
        else:
            lines.append("- Sibling modules: none")
        mounted = area.get("mounted_test_modules", [])
        if mounted:
            lines.append("- Mounted test modules:")
            for p in sorted(mounted):
                lines.append(f"  - `{p}`")
        untested = area.get("untested", [])
        if untested:
            lines.append("- Untested:")
            for entry in sorted(untested, key=lambda e: e["path"]):
                lines.append(f"  - `{entry['path']}` — {entry['reason']}")
        else:
            lines.append("- Untested: none")
        lines.append("")
    return "\n".join(lines).rstrip("\n") + "\n"


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)
    index_parser = subparsers.add_parser("index")
    index_parser.add_argument("--root", required=True)
    index_parser.add_argument("--areas", required=True)
    group = index_parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--check", action="store_true")
    group.add_argument("--out")
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    areas_path = Path(args.areas).resolve()

    try:
        areas_doc = load_areas(areas_path)
        failures = check_rules(root, areas_doc)
    except UnusableInput as exc:
        print(str(exc), file=sys.stderr)
        return 2
    if failures:
        for f in failures:
            print(str(f))
        return 1

    index_text = generate_index(root, areas_doc)

    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(index_text, encoding="utf-8")
        return 0

    # --check
    index_path = root / INDEX_REL
    if not index_path.is_file():
        print(f"error: hand-edited index: {INDEX_REL} does not exist")
        return 1
    committed = index_path.read_text(encoding="utf-8")
    if committed != index_text:
        # Find first differing line
        committed_lines = committed.splitlines()
        generated_lines = index_text.splitlines()
        for i, (a, b) in enumerate(zip(committed_lines, generated_lines)):
            if a != b:
                print(f"error: hand-edited index: line {i + 1}: {a!r} != {b!r}")
                return 1
        # Length differs
        print(
            f"error: hand-edited index: length differs "
            f"({len(committed_lines)} vs {len(generated_lines)} lines)"
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
