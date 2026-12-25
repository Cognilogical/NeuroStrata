#!/usr/bin/env python3
"""Generator for the M5.1 ladybug test split.

This commit ships the ``check-table`` subcommand only: it validates the
committed assignment table against the real store sources and the areas
file, proving the table is complete before any file moves. The ``write``
subcommand lands in the next commit.

Usage:
    python3 -I scripts/gen-store-test-split.py check-table --root . \
        --assignments docs/superpowers/plans/2026-12-25-ladybug-m51-test-assignments.json \
        --areas docs/features-api/store-areas.json

Exit codes: 0 pass, 1 a rule failed, 2 unusable input.
"""
from __future__ import annotations

import argparse
import importlib.util
import json
import stat
import sys
from pathlib import Path


def _load_parser(script_dir: Path):
    """Import verify-store-split.py by path, registering in sys.modules first."""
    parser_path = script_dir / "verify-store-split.py"
    spec = importlib.util.spec_from_file_location("verify_store_split", parser_path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _load_attrs(script_dir: Path):
    """Import the shared store_rust_attrs.py, registered in sys.modules first."""
    attrs_path = script_dir / "store_rust_attrs.py"
    spec = importlib.util.spec_from_file_location("store_rust_attrs", attrs_path)
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot import store_rust_attrs: {attrs_path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["store_rust_attrs"] = module
    spec.loader.exec_module(module)
    return module


def _load_write(script_dir: Path):
    """Import the write half of the generator by path, registered first."""
    path = script_dir / "gen_store_test_split_write.py"
    spec = importlib.util.spec_from_file_location("gen_store_test_split_write", path)
    if spec is None or spec.loader is None:
        raise FileNotFoundError(f"cannot import gen_store_test_split_write: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _is_test_path(words: list[str]) -> bool:
    """Whether an attribute's path ends in `test`, whatever follows it:
    `test`, `r#test`, `tokio::test(..)`, `::tokio::test`. A `cfg` gate is not."""
    return _ATTRS.is_test_path(words)


def _count_test_attrs(tokens) -> int:
    """Every test attribute in a file, wherever it sits, macro bodies included."""
    return _ATTRS.count_test_attrs(tokens)


def _has_test_attr(tokens) -> bool:
    """Whether the token list carries a #[test] or #[tokio::test] attribute."""
    return _ATTRS.has_test_attribute(tokens)


_ATTRS = _load_attrs(Path(__file__).resolve().parent)


def _module_path_for_rel(rel: str) -> list[str]:
    """Mirror of verify-store-split.py's module_path_for_file for a rel path."""
    parts = rel.split("/")
    if parts and parts[0] == "src":
        parts = parts[1:]
    if parts and parts[-1].endswith(".rs"):
        parts[-1] = parts[-1][:-3]
    if parts and parts[-1] == "mod":
        parts = parts[:-1]
    return parts


def _scan_root_lenient(parser, root: Path):
    """Scan the tree like _scan_root_with_tokens but with per-file seen dicts.

    The host parser raises VerifierError on any duplicate item key, including
    duplicate `use` imports. check-table must report duplicate *test* names as
    a rule failure (exit 1), not as an unusable input (exit 2), so each file
    gets its own `seen` dict and cross-file duplicates are detected here.
    Returns (items, tokens_by_key, duplicate_keys).
    """
    VerifierError = parser.VerifierError
    root = Path(root)
    if not root.exists():
        raise VerifierError(f"missing root directory: {root}")
    if root.is_symlink():
        raise VerifierError(f"symlink is not followed: {root}")
    if not root.is_dir():
        raise VerifierError(f"root is not a directory: {root}")
    main_file = root / "src" / "store" / "ladybug.rs"
    main_stat = parser._lstat_no_symlinks(root, parser.LAYOUT_ROOT_REL)
    if main_stat is None or not stat.S_ISREG(main_stat.st_mode):
        raise VerifierError(f"missing target file: {main_file}")
    files: list[Path] = [main_file]
    child_dir = root / parser.LAYOUT_CHILD_DIR_REL
    child_stat = parser._lstat_no_symlinks(root, parser.LAYOUT_CHILD_DIR_REL)
    if child_stat is not None:
        if not stat.S_ISDIR(child_stat.st_mode):
            raise VerifierError(f"module child path is not a directory: {child_dir}")
        files.extend(parser._collect_child_rs_files(root, child_dir))
    files = sorted(set(files))

    items: list[dict] = []
    tokens_by_id: dict[int, list] = {}
    declared_contexts: dict[tuple[str, ...], tuple] = {}
    file_entries: list[tuple[int, str, list, list[str]]] = []
    for path in files:
        try:
            text = path.read_bytes().decode("utf-8")
        except UnicodeDecodeError as exc:
            raise VerifierError(f"cannot decode {path} as UTF-8: {exc}") from exc
        except OSError as exc:
            raise VerifierError(f"cannot read {path}: {exc}") from exc
        tokens = parser.tokenize(text)
        rel = path.relative_to(root).as_posix()
        path_attr_lines = parser._find_path_attributes(tokens)
        if path_attr_lines:
            raise VerifierError(
                f"unsupported #[path] attribute at {rel}:{path_attr_lines[0]}"
            )
        include_lines = _ATTRS.find_include_macro_lines(tokens)
        if include_lines:
            raise VerifierError(
                f"unsupported include! macro at {rel}:{include_lines[0]}"
            )
        module = parser.module_path_for_file(root, path)
        file_entries.append((len(module), rel, tokens, module))
    file_entries.sort(key=lambda entry: (entry[0], entry[1]))

    # Each file gets its own `seen` so cross-file duplicate keys do not raise.
    for _, rel, tokens, module in file_entries:
        seen: dict[str, tuple[str, int]] = {}
        context = declared_contexts.get(tuple(module), ())
        parser._parse_items(
            tokens,
            0,
            len(tokens),
            module,
            rel,
            items,
            seen,
            context,
            declared_contexts,
            tokens_by_id,
        )

    # Detect cross-file duplicates by key.
    key_first: dict[str, tuple[str, int]] = {}
    duplicate_keys: list[str] = []
    for item in items:
        key = item["key"]
        loc = (item["file"], item["line"])
        if key in key_first:
            duplicate_keys.append(key)
        else:
            key_first[key] = loc

    # Finalize macro call keys (needs a shared seen for dedup within macro groups).
    macro_seen: dict[str, tuple[str, int]] = {}
    parser._finalize_macro_calls(items, macro_seen)

    if not items:
        raise VerifierError(f"empty inventory: no items found in {main_file}")
    items.sort(key=lambda item: (item["file"], item["line"]))
    tokens_by_key: dict[str, list] = {}
    for item in items:
        item_id = id(item)
        if item_id not in tokens_by_id:
            raise VerifierError(
                f"internal error: missing tokens for item {item['key']}"
            )
        tokens_by_key[item["key"]] = tokens_by_id[item_id]
    return items, tokens_by_key, duplicate_keys


def analyse(root: Path, script_dir: Path, assignments: str, areas: str):
    """Validate the table against the tree.

    Returns ``(code, info)``: code 0 pass, 1 a rule failed, 2 unusable input;
    ``info`` carries the parsed areas file, table, scanned items and the
    source/tests/helpers maps so ``write`` can reuse one scan.
    """
    parser = _load_parser(script_dir)
    info: dict = {"errors": [], "areas": None, "table": None, "items": []}

    # Load the areas file (strict JSON: a repeated key is exit 2).
    areas_path = root / areas
    try:
        areas_data = _ATTRS.load_strict_json(areas_path, "areas file")
    except _ATTRS.StrictJsonError as exc:
        return 2, {"errors": [f"error: {exc}"], "areas": None, "table": None, "items": []}
    if not isinstance(areas_data, dict) or not isinstance(areas_data.get("areas"), dict):
        return 2, {
            "errors": [f"error: areas file {areas} is malformed"],
            "areas": None,
            "table": None,
            "items": [],
        }
    module_root_rel = areas_data.get("module_root")
    if not isinstance(module_root_rel, str) or not module_root_rel:
        return 2, {
            "errors": [f"error: areas file {areas} is missing module_root"],
            "areas": None,
            "table": None,
            "items": [],
        }
    root_test_modules_list = areas_data.get("root_test_modules")
    if not isinstance(root_test_modules_list, list) or not all(
        isinstance(m, str) and m for m in root_test_modules_list
    ):
        return 2, {
            "errors": [f"error: areas file {areas} is missing root_test_modules"],
            "areas": None,
            "table": None,
            "items": [],
        }
    root_test_modules = set(root_test_modules_list)
    info["areas"] = areas_data

    # Load the assignment table. A repeated key stays `duplicate row` (exit 1).
    table_path = root / assignments
    repeated_rows: list[str] = []

    def keep_pairs(pairs):
        seen: set[str] = set()
        for key, _ in pairs:
            if key in seen:
                repeated_rows.append(key)
            seen.add(key)
        return dict(pairs)

    try:
        table_text = table_path.read_bytes().decode("utf-8")
    except OSError as exc:
        return 2, _failed(f"error: cannot read assignments table {assignments}: {exc}")
    except UnicodeDecodeError as exc:
        return 2, _failed(
            f"error: assignments table {assignments} is not valid UTF-8: {exc}"
        )
    try:
        table = json.loads(table_text, object_pairs_hook=keep_pairs)
    except json.JSONDecodeError as exc:
        return 2, _failed(f"error: cannot read assignments table {assignments}: {exc}")
    if not isinstance(table, dict) or not isinstance(table.get("tests"), dict):
        return 2, _failed(f"error: assignments table {assignments} is malformed")
    info["table"] = table

    # Scan the tree with the host parser (lenient: per-file seen dicts).
    try:
        items, tokens_by_key, duplicate_keys = _scan_root_lenient(parser, root)
    except parser.VerifierError as exc:
        return 2, _failed(f"error: cannot scan tree: {exc}")
    info["items"] = items
    info["tokens_by_key"] = tokens_by_key

    areas = areas_data["areas"]

    # Collect sibling modules claimed by any area.
    sibling_modules: set[str] = set()
    for area in areas.values():
        if isinstance(area, dict):
            siblings = area.get("sibling_modules", [])
            if isinstance(siblings, list):
                sibling_modules.update(
                    s for s in siblings if isinstance(s, str)
                )

    # Source modules: root test modules no area claims as a sibling.
    source_module_names = root_test_modules - sibling_modules

    # The module_root file's module path; files under it are also sources.
    module_root_parts = _module_path_for_rel(module_root_rel)

    # Determine which scanned files are sources.
    source_files: set[str] = set()
    for item in items:
        rel = item["file"]
        parts = _module_path_for_rel(rel)
        if parts[: len(module_root_parts)] == module_root_parts:
            source_files.add(rel)
            continue
        if len(parts) == 3 and parts[0] == "store" and parts[1] == "ladybug":
            if parts[2] in source_module_names:
                source_files.add(rel)
    info["source_files"] = source_files
    info["module_root"] = module_root_rel
    info["root_test_modules"] = root_test_modules
    info["sibling_modules"] = sibling_modules

    # Collect tests and helpers from source files.
    tests: dict[str, str] = {}  # full_path -> file
    helpers: dict[str, str] = {}  # full_key (with kind: prefix) -> file
    duplicates: list[str] = []
    for item in items:
        if item["file"] not in source_files:
            continue
        if item["kind"] != "fn":
            continue
        tokens = tokens_by_key[item["key"]]
        full_path = item["key"][3:]  # strip "fn:"
        if _has_test_attr(tokens):
            if full_path in tests:
                duplicates.append(full_path)
            else:
                tests[full_path] = item["file"]
        else:
            helpers[item["key"]] = item["file"]
    info["tests"] = tests
    info["helpers"] = helpers

    # Also check the parser-level duplicate keys for fn items in source files.
    for key in duplicate_keys:
        if key.startswith("fn:") and key[3:] in tests:
            if key[3:] not in duplicates:
                duplicates.append(key[3:])

    errors: list[str] = []

    # Rule: every sibling_modules entry is one of the root test modules.
    for sibling in sorted(sibling_modules - root_test_modules):
        errors.append(f"sibling not a root test module: {sibling}")

    # Rule: every test attribute in a source belongs to a test that was placed.
    # A test made by a macro is no `fn` item, so the split would drop it.
    for rel in sorted(source_files):
        written = _count_test_attrs(parser.tokenize((root / rel).read_text(encoding="utf-8")))
        placed = sum(
            1
            for item in items
            if item["file"] == rel
            and item["kind"] == "fn"
            and _has_test_attr(tokens_by_key[item["key"]])
        )
        if written != placed:
            errors.append(
                f"unplaceable test: {rel}: {written} test attributes, {placed} tests found"
            )

    # Rule: no two sources share a full path.
    for dup in sorted(set(duplicates)):
        errors.append(f"duplicate test name: {dup}")

    table_tests = table["tests"]
    table_helpers = table.get("helpers", {})

    # Rule: every test has exactly one row.
    for full_path in sorted(tests):
        if full_path not in table_tests:
            errors.append(f"unassigned: {full_path}")

    # Rule: every row names a test that exists.
    for full_path in sorted(table_tests):
        if full_path not in tests:
            errors.append(f"unknown test: {full_path}")

    # Rule: every destination is an area of the right shape.
    area_shapes: dict[str, bool] = {}  # area name -> is_single_file
    for name, area in areas.items():
        if not isinstance(area, dict):
            continue
        test_path = area.get("test", "")
        area_shapes[name] = test_path.endswith(".rs")
    info["area_shapes"] = area_shapes

    for full_path in sorted(table_tests):
        dest = table_tests[full_path]
        if not isinstance(dest, str):
            errors.append(f"bad destination: {full_path} -> {dest!r}")
            continue
        parts = dest.split("/")
        area_name = parts[0]
        if area_name not in area_shapes:
            errors.append(f"bad destination: {full_path} -> {dest}")
            continue
        is_single = area_shapes[area_name]
        if is_single and len(parts) != 1:
            errors.append(f"bad destination: {full_path} -> {dest}")
        elif not is_single and (len(parts) != 2 or not parts[1]):
            errors.append(f"bad destination: {full_path} -> {dest}")

    # Rule: one row for each key.
    for key in sorted(set(repeated_rows)):
        errors.append(f"duplicate row: {key}")

    # Rule: every area receives a row.
    areas_with_rows: set[str] = set()
    for dest in table_tests.values():
        if isinstance(dest, str):
            areas_with_rows.add(dest.split("/")[0])
    for name in sorted(areas):
        if name not in areas_with_rows:
            errors.append(f"empty area in table: {name}")
    info["areas_with_rows"] = areas_with_rows

    # Rule: every helper pin names a helper.
    for helper_key in sorted(table_helpers):
        if helper_key not in helpers:
            errors.append(f"unknown helper: {helper_key}")

    for err in errors:
        info["errors"].append(err)
    if errors:
        return 1, info

    # Count destination files: distinct test destinations.
    dest_files = set()
    for dest in table_tests.values():
        if isinstance(dest, str):
            dest_files.add(dest)

    info["summary"] = (
        len(table_tests),
        len(areas_with_rows),
        len(dest_files),
    )
    return 0, info


def _failed(message: str) -> dict:
    """An unusable-input result with one diagnostic."""
    return {"errors": [message], "areas": None, "table": None, "items": []}


def cmd_check_table(args: argparse.Namespace, script_dir: Path) -> int:
    code, info = analyse(
        Path(args.root).resolve(), script_dir, args.assignments, args.areas
    )
    for err in info["errors"]:
        print(err, file=sys.stderr)
    if code != 0:
        return code
    n_tests, n_areas, n_files = info["summary"]
    print(f"table: {n_tests} tests, {n_areas} areas, {n_files} files")
    return 0


def cmd_write(args: argparse.Namespace, script_dir: Path) -> int:
    write_module = _load_write(script_dir)
    return write_module.run(
        module=sys.modules[__name__],
        root=Path(args.root).resolve(),
        script_dir=script_dir,
        assignments=args.assignments,
        areas=args.areas,
        rustfmt=args.rustfmt,
        unused=args.unused_imports,
    )


def main(argv: list[str] | None = None) -> int:
    script_dir = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    check = subparsers.add_parser("check-table", help="validate the assignment table")
    check.add_argument("--root", required=True, help="repository root")
    check.add_argument("--assignments", required=True, help="assignment table path (relative to root)")
    check.add_argument("--areas", required=True, help="areas file path (relative to root)")

    write_cmd = subparsers.add_parser("write", help="perform the split")
    write_cmd.add_argument("--root", required=True, help="repository root")
    write_cmd.add_argument(
        "--assignments", required=True, help="assignment table path (relative to root)"
    )
    write_cmd.add_argument(
        "--areas", required=True, help="areas file path (relative to root)"
    )
    write_cmd.add_argument(
        "--unused-imports",
        help="compiler-reported unused imports to drop (path relative to root)",
    )
    write_cmd.add_argument(
        "--rustfmt",
        default="rustfmt",
        help="rustfmt program to run on every generated or edited file",
    )

    args = parser.parse_args(argv)
    if args.command == "check-table":
        return cmd_check_table(args, script_dir)
    if args.command == "write":
        return cmd_write(args, script_dir)
    return 2


if __name__ == "__main__":
    sys.exit(main())
