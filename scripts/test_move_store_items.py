#!/usr/bin/env python3
"""Fixture tests for scripts/move-store-items.py (TDD red-first).

Every accepted move is checked by scripts/verify-store-move.py against the tree
the tool wrote, so a green test means the emitted map, delta and visibility
files describe the result the scanner sees, not the tool's own edit list.
"""
import importlib.util
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("move-store-items.py")
GATE = Path(__file__).with_name("verify-store-move.py")
SPLIT_SCRIPT = Path(__file__).with_name("verify-store-split.py")

ROOT_REL = "src/store/ladybug.rs"
CHILD = "src/store/ladybug/child.rs"
NESTED = "src/store/ladybug/migration/a.rs"

BASE_MAIN = """\
use std::fmt;

pub struct Alpha {
    pub count: u32,
}

/// Doc for alpha_one.
#[inline]
pub fn alpha_one() -> u32 {
    1
}

struct Beta {
    value: u32,
}

impl Beta {
    fn doubled(&self) -> u32 {
        self.value * 2
    }
}

fn alpha_two() -> u32 {
    2
}
"""

MOVE_CONFIG = {
    "items": [
        {
            "key": "fn:store::ladybug::alpha_one",
            "file": CHILD,
            "visibility": "pub",
            "import": "use",
        },
        {
            "key": "struct:store::ladybug::Beta",
            "file": CHILD,
            "visibility": "pub(super)",
            "members": {"value": "pub(super)"},
            "import": "use",
        },
        {
            "key": "impl:store::ladybug::Beta::doubled",
            "file": CHILD,
            "members": {"doubled": "pub(super)"},
        },
        {
            "key": "fn:store::ladybug::alpha_two",
            "file": CHILD,
            "visibility": "pub(super)",
            "import": "cfg_test_use",
        },
    ],
    "file_imports": {CHILD: ["use super::Alpha;"]},
}

EXPECTED_CHILD = """\
use super::Alpha;

/// Doc for alpha_one.
#[inline]
pub fn alpha_one() -> u32 {
    1
}

pub(super) struct Beta {
    pub(super) value: u32,
}

impl Beta {
    pub(super) fn doubled(&self) -> u32 {
        self.value * 2
    }
}

pub(super) fn alpha_two() -> u32 {
    2
}
"""

NESTED_CONFIG = {
    "items": [
        {
            "key": "fn:store::ladybug::alpha_two",
            "file": NESTED,
            "visibility": "pub(in crate::store::ladybug)",
            "import": "use",
        }
    ]
}

EXPECTED_MIGRATION = """\
mod a;

pub(super) use self::a::alpha_two;
"""

SECOND_CONFIG = {
    "items": [
        {
            "key": "fn:store::ladybug::alpha_one",
            "file": "src/store/ladybug/migration/b.rs",
            "visibility": "pub(super)",
            "import": "use",
        }
    ]
}

EXPECTED_MIGRATION_SECOND = """\
mod a;
mod b;

pub(super) use self::a::alpha_two;

pub(super) use self::b::alpha_one;
"""


# A destination that already holds items, which is the M5.3 shape: the area
# file exists at base, keeps its own `use` group, and the slice appends to it.
POPULATED_ROOT = """\
use std::fmt;

pub struct Alpha {
    pub count: u32,
}

mod child;

pub fn alpha_one() -> u32 {
    1
}
"""

POPULATED_CHILD = """\
use std::fmt;

pub struct Resident {
    pub value: u32,
}
"""

POPULATED_IMPORT_CONFIG = {
    "items": [
        {
            "key": "fn:store::ladybug::alpha_one",
            "file": CHILD,
            "visibility": "pub(super)",
            "import": "use",
        }
    ],
    "file_imports": {CHILD: ["use super::Alpha;"]},
}

# The resident `use` keeps ordinal #1 and the slice's import becomes #2.
EXPECTED_POPULATED_CHILD = """\
use std::fmt;

pub struct Resident {
    pub value: u32,
}

use super::Alpha;

pub(super) fn alpha_one() -> u32 {
    1
}
"""

POPULATED_RESIDENT_USE = "use:store::ladybug::child::import#1"
POPULATED_NEW_USE = "use:store::ladybug::child::import#2"

# The destination imports the item the slice is about to append, so the import
# and the item are one name bound twice: the redundant line goes, and the
# removal is recorded, which renumbers every later `use` in the file.
REDUNDANT_ROOT = """\
use std::fmt;

pub struct Alpha {
    pub count: u32,
}

fn alpha_two() -> u32 {
    2
}

mod child;
"""

REDUNDANT_CHILD = """\
use super::alpha_two;
use std::fmt;
use std::sync::Arc;

pub struct Resident {
    pub value: u32,
}
"""

REDUNDANT_CONFIG = {
    "items": [
        {
            "key": "fn:store::ladybug::alpha_two",
            "file": CHILD,
            "visibility": "pub(super)",
        }
    ],
}

EXPECTED_REDUNDANT_CHILD = """\
use std::fmt;
use std::sync::Arc;

pub struct Resident {
    pub value: u32,
}

pub(super) fn alpha_two() -> u32 {
    2
}
"""

REDUNDANT_REMOVED = "use:store::ladybug::child::import#1"
# Both residents move down one ordinal, and neither text changes.
REDUNDANT_RESIDENTS = (
    ("use:store::ladybug::child::import#2", "use:store::ladybug::child::import#1"),
    ("use:store::ladybug::child::import#3", "use:store::ladybug::child::import#2"),
)

COLLIDING_CHILD = POPULATED_CHILD + """
pub fn alpha_two() -> u32 {
    2
}
"""

MACRO_ROOT = """\
macro_rules! twice {
    ($x:expr) => {
        $x * 2
    };
}

pub struct Alpha {
    pub count: u32,
}

mod child;

pub fn alpha_one() -> u32 {
    twice!(1)
}
"""

MACRO_CONFIG = {
    "items": [{"key": "macro_rules:store::ladybug::twice", "file": CHILD}]
}


def _load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SPLIT = _load(SPLIT_SCRIPT, "verify_store_split")


class BodyRangeTest(unittest.TestCase):
    def test_a_brace_inside_generics_is_not_read_as_an_angle(self):
        """`{ N < 3 }` is a const argument; its `<` opens no generic list."""
        mover = _load(SCRIPT, "move_store_items")
        tokens = SPLIT.tokenize("impl<const N: usize> Box<{ N < 3 }> { fn target(&self) {} }")
        first, last = mover._body_range(tokens, "impl")
        self.assertEqual(tokens[first].text, "fn")
        self.assertEqual(tokens[last - 1].text, "}")


class MoveCase(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="store-items-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)

    # -- fixtures ---------------------------------------------------------
    def make_root(self, name, main, children=None):
        root = self.tmp / name
        (root / "src" / "store").mkdir(parents=True)
        (root / ROOT_REL).write_text(main, encoding="utf-8")
        for rel, text in (children or {}).items():
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        return root

    def copy_root(self, source, name):
        target = self.tmp / name
        shutil.copytree(source, target)
        return target

    def text(self, root, rel):
        return (root / rel).read_text(encoding="utf-8")

    def inventory(self, root):
        items, _ = SPLIT._scan_root_with_tokens(str(root))
        return {item["key"]: item for item in items}

    # -- tool and gate ----------------------------------------------------
    def artifacts(self, name):
        base = self.tmp / f"{name}-artifacts"
        return (
            base.with_name(f"{name}-artifacts-move-map.json"),
            base.with_name(f"{name}-artifacts-move-delta.json"),
            base.with_name(f"{name}-artifacts-move-visibility.json"),
        )

    def move(self, base, root, config, *extra):
        config_path = self.tmp / f"{root.name}-config.json"
        config_path.write_text(
            config if isinstance(config, str) else json.dumps(config),
            encoding="utf-8",
        )
        map_path, delta_path, visibility_path = self.artifacts(root.name)
        return subprocess.run(
            [
                sys.executable,
                "-I",
                str(SCRIPT),
                "--base",
                str(base),
                "--root",
                str(root),
                "--config",
                str(config_path),
                "--move-map",
                str(map_path),
                "--delta",
                str(delta_path),
                "--visibility",
                str(visibility_path),
                *extra,
            ],
            capture_output=True,
            text=True,
        )

    def gate(self, base, root, artifacts):
        map_path, delta_path, visibility_path = artifacts
        return subprocess.run(
            [
                sys.executable,
                "-I",
                str(GATE),
                "--base",
                str(base),
                "--root",
                str(root),
                "--move-map",
                str(map_path),
                "--delta",
                str(delta_path),
                "--visibility",
                str(visibility_path),
            ],
            capture_output=True,
            text=True,
        )

    def assertMoved(self, base, root, config, result=None):
        if result is None:
            result = self.move(base, root, config)
        self.assertEqual(result.returncode, 0, result.stderr)
        outcome = self.gate(base, root, self.artifacts(root.name))
        self.assertEqual(outcome.returncode, 0, outcome.stderr)
        return self.artifacts(root.name)

    def assertRefused(self, base, root, config, *needles):
        result = self.move(base, root, config)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        for needle in needles:
            self.assertIn(needle, result.stderr)
        return result

    def base_and_head(self, name="case"):
        base = self.make_root(f"{name}-base", BASE_MAIN)
        return base, self.copy_root(base, f"{name}-head")


class MoveTest(MoveCase):
    def test_moves_items_with_their_doc_comments_and_attributes(self):
        base, head = self.base_and_head("docs")
        self.assertMoved(base, head, MOVE_CONFIG)
        self.assertEqual(self.text(head, CHILD), EXPECTED_CHILD)

    def test_root_declaration_is_bare_and_imports_are_grouped(self):
        base, head = self.base_and_head("root")
        self.assertMoved(base, head, MOVE_CONFIG)
        root = self.text(head, ROOT_REL)
        self.assertIn("\nmod child;\n", f"\n{root}")
        self.assertIn("use self::child::alpha_one;", root)
        self.assertIn("use self::child::Beta;", root)
        self.assertIn("#[cfg(test)] use self::child::alpha_two;", root)
        self.assertIn(
            "use std::fmt;\n\n"
            "use self::child::Beta;\n"
            "use self::child::alpha_one;\n"
            "#[cfg(test)] use self::child::alpha_two;\n",
            root,
        )
        self.assertEqual(root.count("use std::fmt;"), 1)
        self.assertIn("pub struct Alpha {", root)
        for gone in ("alpha_one() -> u32", "struct Beta", "doubled", "alpha_two() -> u32"):
            self.assertNotIn(gone, root)

    def test_pub_crate_use_re_exports_with_crate_visibility(self):
        base, head = self.base_and_head("crate-use")
        config = json.loads(json.dumps(MOVE_CONFIG))
        entry = next(
            item for item in config["items"]
            if item["key"] == "fn:store::ladybug::alpha_one"
        )
        entry["visibility"] = "pub(crate)"
        entry["import"] = "pub_crate_use"
        self.assertMoved(base, head, config)
        self.assertIn(
            "pub(crate) use self::child::alpha_one;", self.text(head, ROOT_REL)
        )

    def test_cfg_test_pub_crate_use_keeps_the_cfg_and_the_visibility(self):
        main = (
            "#[cfg(test)]\n"
            "pub(crate) fn alpha_three() -> u32 {\n"
            "    3\n"
            "}\n"
        )
        base = self.make_root("cfg-crate-base", main)
        head = self.copy_root(base, "cfg-crate-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_three",
                    "file": CHILD,
                    "import": "cfg_test_pub_crate_use",
                }
            ]
        }
        self.assertMoved(base, head, config)
        self.assertIn(
            "#[cfg(test)] pub(crate) use self::child::alpha_three;",
            self.text(head, ROOT_REL),
        )

    def test_cfg_test_pub_crate_use_gates_both_halves_of_a_migration_chain(self):
        main = (
            "#[cfg(test)]\n"
            "pub(crate) fn alpha_three() -> u32 {\n"
            "    3\n"
            "}\n"
        )
        base = self.make_root("cfg-chain-base", main)
        head = self.copy_root(base, "cfg-chain-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_three",
                    "file": NESTED,
                    "import": "cfg_test_pub_crate_use",
                }
            ]
        }
        self.assertMoved(base, head, config)
        self.assertEqual(
            self.text(head, "src/store/ladybug/migration.rs"),
            "mod a;\n\n#[cfg(test)] pub(crate) use self::a::alpha_three;\n",
        )
        self.assertIn(
            "#[cfg(test)] pub(crate) use self::migration::alpha_three;",
            self.text(head, ROOT_REL),
        )

    def test_map_renames_name_every_moved_key(self):
        base, head = self.base_and_head("map")
        map_path, _, _ = self.assertMoved(base, head, MOVE_CONFIG)
        doc = json.loads(map_path.read_text(encoding="utf-8"))
        self.assertEqual(
            doc["renames"],
            {
                "fn:store::ladybug::alpha_one": "fn:store::ladybug::child::alpha_one",
                "struct:store::ladybug::Beta": "struct:store::ladybug::child::Beta",
                "impl:store::ladybug::Beta::doubled": (
                    "impl:store::ladybug::child::Beta::doubled"
                ),
                "fn:store::ladybug::alpha_two": "fn:store::ladybug::child::alpha_two",
            },
        )

    def test_delta_is_derived_from_the_two_scanner_inventories(self):
        base, head = self.base_and_head("delta")
        _, delta_path, _ = self.assertMoved(base, head, MOVE_CONFIG)
        before, after = self.inventory(base), self.inventory(head)
        pairs = {
            "fn:store::ladybug::alpha_one": "fn:store::ladybug::child::alpha_one",
            "struct:store::ladybug::Beta": "struct:store::ladybug::child::Beta",
            "impl:store::ladybug::Beta::doubled": (
                "impl:store::ladybug::child::Beta::doubled"
            ),
            "fn:store::ladybug::alpha_two": "fn:store::ladybug::child::alpha_two",
        }
        expected_additions = sorted(
            (
                {"key": key, "hash": item["hash"]}
                for key, item in after.items()
                if key not in before and key not in pairs.values()
            ),
            key=lambda entry: entry["key"],
        )
        expected_changes = sorted(
            (
                {
                    "from_key": old,
                    "to_key": new,
                    "from_hash": before[old]["hash"],
                    "to_hash": after[new]["hash"],
                    "reason": "visibility",
                }
                for old, new in pairs.items()
                if after[new]["hash"] != before[old]["hash"]
            ),
            key=lambda entry: entry["from_key"],
        )
        doc = json.loads(delta_path.read_text(encoding="utf-8"))
        self.assertEqual(doc["additions"], expected_additions)
        self.assertEqual(doc["changes"], expected_changes)
        self.assertEqual(
            [entry["key"] for entry in doc["additions"]],
            [
                "mod:store::ladybug::child",
                "use:store::ladybug::child::import#1",
                "use:store::ladybug::import#2",
                "use:store::ladybug::import#3",
                "use:store::ladybug::import#4",
            ],
        )

    def test_visibility_file_lists_the_configured_widening(self):
        base, head = self.base_and_head("visibility")
        _, _, visibility_path = self.assertMoved(base, head, MOVE_CONFIG)
        doc = json.loads(visibility_path.read_text(encoding="utf-8"))
        self.assertEqual(
            doc,
            {
                "fn:store::ladybug::child::alpha_one": {"alpha_one": "pub"},
                "struct:store::ladybug::child::Beta": {
                    "Beta": "pub(super)",
                    "value": "pub(super)",
                },
                "impl:store::ladybug::child::Beta::doubled": {"doubled": "pub(super)"},
                "fn:store::ladybug::child::alpha_two": {"alpha_two": "pub(super)"},
            },
        )

    def test_base_tree_is_untouched_when_the_root_differs(self):
        base, head = self.base_and_head("untouched")
        before = (base / ROOT_REL).read_bytes()
        self.assertMoved(base, head, MOVE_CONFIG)
        self.assertEqual((base / ROOT_REL).read_bytes(), before)
        self.assertFalse((base / CHILD).exists())

    def test_untouched_blank_lines_survive_the_move(self):
        main = (
            'pub fn keeper() -> u32 {\n'
            '    let blank = r"one\n'
            "\n"
            'two";\n'
            "    let _ = blank;\n"
            "\n"
            "\n"
            "    5\n"
            "}\n"
            "\n"
            "fn moved() -> u32 {\n"
            "    3\n"
            "}\n"
        )
        base = self.make_root("blank-base", main)
        head = self.copy_root(base, "blank-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::moved",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertMoved(base, head, config)
        root = self.text(head, ROOT_REL)
        self.assertIn('let blank = r"one\n\ntwo";', root)
        self.assertIn("    let _ = blank;\n\n\n    5\n", root)


    def test_tuple_struct_field_can_be_listed(self):
        base = self.make_root(
            "tuple-base", "pub struct Pair(pub u32, u8);\n"
        )
        head = self.copy_root(base, "tuple-head")
        config = {
            "items": [
                {
                    "key": "struct:store::ladybug::Pair",
                    "file": CHILD,
                    "visibility": "pub(super)",
                    "members": {".0": "pub(super)"},
                    "import": "use",
                }
            ]
        }
        self.assertMoved(base, head, config)
        self.assertEqual(
            self.text(head, CHILD),
            "pub(super) struct Pair(pub(super) u32, u8);\n",
        )
        root = self.text(head, ROOT_REL)
        self.assertIn("mod child;", root)
        self.assertIn("use self::child::Pair;", root)

    def test_rustfmt_output_is_what_the_artifacts_record(self):
        main = (
            "pub struct Alpha;\n"
            "pub struct Zulu;\n"
            "\n"
            "fn a_rather_long_function_name_for_wrapping(first: &Alpha, second: &Zulu) -> u32 {\n"
            "    let _ = (first, second);\n"
            "    7\n"
            "}\n"
            "\n"
            "pub fn keep() -> u32 {\n"
            "    a_rather_long_function_name_for_wrapping(&Alpha, &Zulu)\n"
            "}\n"
        )
        base = self.make_root("fmt-base", main)
        head = self.copy_root(base, "fmt-head")
        key = "fn:store::ladybug::a_rather_long_function_name_for_wrapping"
        config = {
            "items": [
                {"key": key, "file": CHILD, "visibility": "pub(super)", "import": "use"}
            ],
            "file_imports": {CHILD: ["use super::Zulu;", "use super::Alpha;"]},
        }
        self.assertMoved(base, head, config, self.move(base, head, config, "--rustfmt"))
        for rel in (ROOT_REL, CHILD):
            check = subprocess.run(
                ["rustfmt", "--edition", "2024", "--check", str(head / rel)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(check.returncode, 0, check.stdout + check.stderr)

    def _move_one(self, main, key="fn:store::ladybug::moved", name="one", **extra):
        base = self.make_root(f"{name}-base", main)
        head = self.copy_root(base, f"{name}-head")
        item = {"key": key, "file": CHILD, "visibility": "pub(super)", "import": "use"}
        item.update(extra)
        return base, head, {"items": [item]}

    def test_shared_line_removal_keeps_a_neighbours_string_bytes(self):
        base, head, config = self._move_one(
            'const S: &str = "abc\n    def"; fn moved() -> u32 { 1 }\n'
        )
        self.assertMoved(base, head, config)
        self.assertIn('"abc\n    def";', self.text(head, ROOT_REL))

    def test_an_unwritable_artifact_leaves_the_tree_unchanged(self):
        base, head, config = self._move_one("pub fn moved() -> u32 { 1 }\n")
        self.artifacts(head.name)[1].mkdir()
        before = self.text(head, ROOT_REL)
        result = self.move(base, head, config)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("Traceback", result.stderr)
        self.assertEqual(self.text(head, ROOT_REL), before)
        self.assertFalse((head / CHILD).exists())

    def test_an_artifact_behind_a_symlinked_directory_is_refused(self):
        base, head, config = self._move_one("pub fn moved() -> u32 { 1 }\n")
        outside = self.tmp / "outside"
        outside.mkdir()
        (self.tmp / "linked").symlink_to(outside)
        before = self.text(head, ROOT_REL)
        real = self.artifacts
        self.artifacts = lambda name: (
            self.tmp / "linked" / "map.json",
            *real(name)[1:],
        )
        self.assertRefused(base, head, config, "symlink")
        self.assertEqual(list(outside.iterdir()), [])
        self.assertEqual(self.text(head, ROOT_REL), before)

    def test_new_declarations_follow_inner_docs_and_precede_test_modules(self):
        base, head, config = self._move_one(
            "//! module docs\n#![allow(dead_code)]\n\n"
            "#[cfg(test)]\nmod tests {}\n\npub fn moved() -> u32 { 1 }\n"
        )
        self.assertMoved(base, head, config)
        root = self.text(head, ROOT_REL)
        for emitted in ("mod child;", "use self::child::moved;"):
            self.assertLess(root.index("#![allow(dead_code)]"), root.index(emitted), root)
            self.assertLess(root.index(emitted), root.index("mod tests"), root)

    def test_comment_after_a_visibility_survives_the_rewrite(self):
        base, head, config = self._move_one("pub(crate) // keep me\nfn moved() {}\n")
        self.assertMoved(base, head, config)
        self.assertIn("// keep me", self.text(head, CHILD))

    def test_comment_inside_a_visibility_is_refused(self):
        base, head, config = self._move_one(
            "pub(\n    // keep me\n    crate\n)\nfn moved() {}\n"
        )
        self.assertRefused(base, head, config, "comment inside")

    def test_crlf_source_is_refused(self):
        base, head, config = self._move_one("pub fn moved() {}\r\n")
        (base / ROOT_REL).write_bytes(b"pub fn moved() {}\r\n")
        self.assertRefused(base, head, config, "CRLF")

    def _refuse_with_artifact(self, index, path, needle, name):
        base, head, config = self._move_one("pub fn moved() {}\n", name=name)
        real = self.artifacts
        paths = list(real(head.name))
        paths[index] = path(head, paths)
        self.artifacts = lambda _name: tuple(paths)
        before = self.text(head, ROOT_REL)
        try:
            self.assertRefused(base, head, config, needle)
        finally:
            self.artifacts = real
        self.assertEqual(self.text(head, ROOT_REL), before)
        return head

    def test_mod_anchor_inside_an_inline_module_is_refused(self):
        base, head, config = self._move_one(
            "mod tests {\n    mod helper;\n}\n\npub fn moved() {}\n"
        )
        config["mod_anchor"] = "mod:store::ladybug::tests::helper"
        self.assertRefused(base, head, config, "not a root module declaration")

    def test_artifact_under_a_symlinked_grandparent_is_refused(self):
        (self.tmp / "outside" / "sub").mkdir(parents=True)
        (self.tmp / "linked").symlink_to(self.tmp / "outside")
        self._refuse_with_artifact(
            0, lambda *_: self.tmp / "linked" / "sub" / "map.json", "symlink", "gp"
        )
        self.assertEqual(list((self.tmp / "outside" / "sub").iterdir()), [])

    def test_artifact_path_with_a_parent_step_is_refused(self):
        self._refuse_with_artifact(
            0, lambda *_: f"{self.tmp}/gp/../map.json", "'..'", "dots"
        )

    def test_artifact_that_is_not_json_is_refused(self):
        self._refuse_with_artifact(
            0, lambda head, _: head / ROOT_REL, ".json", "collide"
        )

    def test_artifacts_must_be_three_files(self):
        self._refuse_with_artifact(
            0, lambda _, paths: paths[1], "distinct", "same"
        )

    def test_narrowing_a_commented_visibility_is_refused(self):
        base, head, config = self._move_one(
            "pub(/* keep */ crate) fn moved() {}\n", visibility=""
        )
        del config["items"][0]["import"]
        self.assertRefused(base, head, config, "comment inside")

    def test_rustfmt_may_not_rewrite_an_unmoved_item(self):
        base, head, config = self._move_one(
            "pub struct Keep{value:u32,other:u32}\n\npub fn moved() {}\n"
        )
        before = self.text(head, ROOT_REL)
        result = self.move(base, head, config, "--rustfmt")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("unmoved item changed", result.stderr)
        self.assertEqual(self.text(head, ROOT_REL), before)

    def test_inner_attribute_sharing_the_first_items_line_is_refused(self):
        base, head, config = self._move_one("#![allow(dead_code)] pub fn moved() {}\n")
        self.assertRefused(base, head, config, "inner attribute")

    def test_root_imports_follow_the_module_declarations(self):
        base = self.make_root(
            "order-base",
            "mod existing;\n\npub fn moved() {}\n",
            {"src/store/ladybug/existing.rs": "pub fn e() {}\n"},
        )
        head = self.copy_root(base, "order-head")
        _, _, config = self._move_one("", name="order-config")
        self.assertMoved(base, head, config)
        root = self.text(head, ROOT_REL)
        self.assertLess(root.index("mod child;"), root.index("use self::child"), root)

    def test_a_failed_write_leaves_no_new_directories(self):
        base, head, config = self._move_one("pub fn moved() {}\n")
        self.artifacts(head.name)[1].mkdir()
        self.assertNotEqual(self.move(base, head, config).returncode, 0)
        self.assertFalse((head / "src" / "store" / "ladybug").exists())

    def test_an_encoding_failure_restores_the_tree(self):
        base, head, config = self._move_one("pub fn moved() {}\n")
        config["reason"] = "bad\ud800reason"
        config["items"][0]["visibility"] = "pub(super)"
        before = self.text(head, ROOT_REL)
        result = self.move(base, head, config)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertNotIn("Traceback", result.stderr)
        self.assertEqual(self.text(head, ROOT_REL), before)

    def test_an_edit_only_in_the_output_tree_is_not_overwritten(self):
        base, head, config = self._move_one(
            "pub fn keeper() -> u32 { 1 }\n\npub fn moved() {}\n"
        )
        (head / ROOT_REL).write_text(
            "pub fn keeper() -> u32 { 99 }\n\npub fn moved() {}\n", encoding="utf-8"
        )
        self.assertRefused(base, head, config, "differs from --base")
        self.assertIn("99", self.text(head, ROOT_REL))
        self.assertFalse((head / CHILD).exists())

    def test_a_parent_that_receives_items_still_declares_its_child(self):
        base = self.make_root(
            "both-base", "pub fn in_parent() {}\n\npub fn in_child() {}\n"
        )
        head = self.copy_root(base, "both-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::in_parent",
                    "file": "src/store/ladybug/migration.rs",
                    "import": "use",
                },
                {
                    "key": "fn:store::ladybug::in_child",
                    "file": "src/store/ladybug/migration/a.rs",
                    "import": "use",
                },
            ]
        }
        self.assertMoved(base, head, config)
        parent = self.text(head, "src/store/ladybug/migration.rs")
        self.assertLess(parent.index("mod a;"), parent.index("use self::a::in_child;"))
        self.assertIn("pub fn in_parent() {}", parent)

    def test_an_inline_module_in_the_destination_chain_is_refused(self):
        base, head, config = self._move_one("mod migration {}\n\npub fn moved() {}\n")
        config["items"][0]["file"] = "src/store/ladybug/migration/a.rs"
        before = self.text(head, ROOT_REL)
        self.assertRefused(base, head, config, "inline module")
        self.assertEqual(self.text(head, ROOT_REL), before)

    def test_declarations_land_after_a_whole_multiline_module(self):
        inline = "mod helpers {\n    pub fn one() -> u32 {\n        1\n    }\n}\n"
        base, head, config = self._move_one(inline + "\nfn moved() -> u32 { 1 }\n")
        self.assertMoved(base, head, config)
        root = self.text(head, ROOT_REL)
        self.assertIn(inline, root)
        self.assertIn("}\nmod child;", root)

    def test_uses_land_after_a_whole_split_use_declaration(self):
        split = "use std::fmt::Debug\n;\n"
        base, head, config = self._move_one(split + "\nfn moved() -> u32 { 1 }\n")
        self.assertMoved(base, head, config)
        self.assertIn(split, self.text(head, ROOT_REL))

    def test_an_import_the_gate_rejects_leaves_the_tree_unchanged(self):
        for name, line in (
            ("rename", "use std::fmt as renamed_fmt;"),
            ("glob", "use std::fmt::*;"),
        ):
            with self.subTest(name):
                base, head, config = self._move_one(
                    "fn moved() -> u32 { 1 }\n", name=name
                )
                config["file_imports"] = {CHILD: [line]}
                before = self.text(head, ROOT_REL)
                self.assertRefused(base, head, config, "conservation gate")
                self.assertEqual(self.text(head, ROOT_REL), before)

    def test_a_destination_file_holding_only_comments_is_appended_to(self):
        """A declared file that holds no item yet still holds its own lines."""
        main = (
            "pub struct Alpha {\n"
            "    pub count: u32,\n"
            "}\n"
            "\n"
            "mod child;\n"
            "\n"
            "pub fn alpha_two() -> u32 {\n"
            "    2\n"
            "}\n"
        )
        child = "// A destination that holds a note and no item yet.\n"
        base = self.make_root("comments-base", main, {CHILD: child})
        head = self.copy_root(base, "comments-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_two",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertMoved(base, head, config)
        written = self.text(head, CHILD)
        self.assertIn("A destination that holds a note", written)
        self.assertIn("pub(super) fn alpha_two() -> u32 {", written)
        self.assertEqual(written.count("//"), 1)

    def test_trailing_comment_stays_in_source(self):
        main = (
            "pub fn keep() -> u32 {\n"
            "    4\n"
            "}\n"
            "\n"
            "pub fn alpha_one() -> u32 { 1 } // trailing note\n"
        )
        base = self.make_root("comment-base", main)
        head = self.copy_root(base, "comment-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_one",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertMoved(base, head, config)
        self.assertEqual(
            self.text(head, CHILD),
            "pub(super) fn alpha_one() -> u32 { 1 }\n",
        )
        root = self.text(head, ROOT_REL)
        self.assertIn("// trailing note", root)
        self.assertNotIn("alpha_one", root)

    def test_trailing_comment_after_multiline_item_stays(self):
        main = (
            "pub fn keep() -> u32 {\n"
            "    4\n"
            "}\n"
            "\n"
            "pub fn alpha_one() -> u32 {\n"
            "    1\n"
            "} // after item\n"
        )
        base = self.make_root("multicomment-base", main)
        head = self.copy_root(base, "multicomment-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_one",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertMoved(base, head, config)
        child = self.text(head, CHILD)
        self.assertNotIn("after item", child)
        self.assertIn("pub(super) fn alpha_one() -> u32 {", child)
        self.assertIn("// after item", self.text(head, ROOT_REL))

    def test_item_sharing_a_line_keeps_its_neighbour(self):
        main = (
            "pub fn keep() -> u32 {\n"
            "    4\n"
            "}\n"
            "\n"
            "pub fn alpha_one() -> u32 { 1 } pub fn alpha_two() -> u32 { 2 }\n"
        )
        base = self.make_root("shared-base", main)
        head = self.copy_root(base, "shared-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_one",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertMoved(base, head, config)
        self.assertEqual(
            self.text(head, CHILD),
            "pub(super) fn alpha_one() -> u32 { 1 }\n",
        )
        root = self.text(head, ROOT_REL)
        self.assertIn("pub fn alpha_two() -> u32 { 2 }", root)
        self.assertNotIn("alpha_one", root)

    def test_multiline_item_visibility_is_rewritten(self):
        main = (
            "pub(\n"
            "    crate\n"
            ")\n"
            "fn alpha_one() -> u32 {\n"
            "    1\n"
            "}\n"
        )
        base = self.make_root("multivis-base", main)
        head = self.copy_root(base, "multivis-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_one",
                    "file": CHILD,
                    "visibility": "pub(super)",
                    "import": "use",
                }
            ]
        }
        self.assertMoved(base, head, config)
        self.assertEqual(
            self.text(head, CHILD),
            "pub(super) fn alpha_one() -> u32 {\n    1\n}\n",
        )
        self.assertIn("use self::child::alpha_one;", self.text(head, ROOT_REL))

    def test_multiline_member_visibility_is_rewritten(self):
        main = (
            "pub struct Beta {\n"
            "    pub(\n"
            "        super\n"
            "    )\n"
            "    value: u32,\n"
            "}\n"
        )
        base = self.make_root("multimember-base", main)
        head = self.copy_root(base, "multimember-head")
        config = {
            "items": [
                {
                    "key": "struct:store::ladybug::Beta",
                    "file": CHILD,
                    "members": {"value": "pub(crate)"},
                }
            ]
        }
        self.assertMoved(base, head, config)
        self.assertEqual(
            self.text(head, CHILD),
            "pub struct Beta {\n    pub(crate) value: u32,\n}\n",
        )

    def test_root_mod_goes_beside_production_mods_not_test_mods(self):
        main = (
            "#[cfg(test)]\n"
            "mod tests;\n"
            "\n"
            "mod production;\n"
            "\n"
            "#[cfg(test)]\n"
            "mod later_tests;\n"
            "\n"
            "pub fn alpha_two() -> u32 {\n"
            "    2\n"
            "}\n"
        )
        base = self.make_root("modplace-base", main)
        head = self.copy_root(base, "modplace-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_two",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertMoved(base, head, config)
        root = self.text(head, ROOT_REL)
        self.assertIn("mod production;\nmod child;\n", root)
        self.assertLess(root.index("mod child;"), root.index("mod later_tests;"))

    def test_nested_use_group_is_ordered_by_child_then_name(self):
        main = (
            "pub fn zeta() -> u32 {\n"
            "    1\n"
            "}\n"
            "\n"
            "pub fn alpha() -> u32 {\n"
            "    2\n"
            "}\n"
        )
        base = self.make_root("modorder-base", main)
        head = self.copy_root(base, "modorder-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::zeta",
                    "file": "src/store/ladybug/migration/a.rs",
                    "visibility": "pub(in crate::store::ladybug)",
                    "import": "use",
                },
                {
                    "key": "fn:store::ladybug::alpha",
                    "file": "src/store/ladybug/migration/b.rs",
                    "visibility": "pub(in crate::store::ladybug)",
                    "import": "use",
                },
            ]
        }
        self.assertMoved(base, head, config)
        self.assertEqual(
            self.text(head, "src/store/ladybug/migration.rs"),
            "mod a;\n"
            "mod b;\n"
            "\n"
            "pub(super) use self::a::zeta;\n"
            "pub(super) use self::b::alpha;\n",
        )
        self.assertIn("use self::migration::alpha;", self.text(head, ROOT_REL))
        self.assertIn("use self::migration::zeta;", self.text(head, ROOT_REL))

    def test_emitted_imports_pass_the_module_import_rule(self):
        main = (
            "pub fn alpha_one() -> u32 {\n"
            "    1\n"
            "}\n"
            "\n"
            "pub fn alpha_two() -> u32 {\n"
            "    2\n"
            "}\n"
            "\n"
            "pub fn beta_one() -> u32 {\n"
            "    3\n"
            "}\n"
        )
        base = self.make_root("imports-base", main)
        head = self.copy_root(base, "imports-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_one",
                    "file": "src/store/ladybug/identity.rs",
                    "visibility": "pub(super)",
                    "import": "use",
                },
                {
                    "key": "fn:store::ladybug::alpha_two",
                    "file": "src/store/ladybug/migration/a.rs",
                    "visibility": "pub(in crate::store::ladybug)",
                    "import": "use",
                },
                {
                    "key": "fn:store::ladybug::beta_one",
                    "file": "src/store/ladybug/migration/b.rs",
                    "visibility": "pub(in crate::store::ladybug)",
                    "import": "use",
                },
            ],
            "file_imports": {
                "src/store/ladybug/identity.rs": ["use super::alpha_two;"],
                "src/store/ladybug/migration/a.rs": [
                    "use crate::store::ladybug::beta_one;"
                ],
            },
        }
        self.assertMoved(base, head, config)
        layout = subprocess.run(
            [
                sys.executable,
                "-I",
                str(SPLIT_SCRIPT),
                "layout",
                "--root",
                str(head),
                "--enforce-cycles",
            ],
            capture_output=True,
            text=True,
        )
        self.assertEqual(layout.returncode, 0, layout.stdout + layout.stderr)
        doc = json.loads(layout.stdout)
        cycles = [v for v in doc["violations"] if v["rule"] == "module_cycle"]
        self.assertEqual(cycles, [])

    def test_nested_slice_creates_the_module_file(self):
        base, head = self.base_and_head("nested")
        self.assertMoved(base, head, NESTED_CONFIG)
        self.assertEqual(self.text(head, "src/store/ladybug/migration.rs"), EXPECTED_MIGRATION)
        self.assertIn("\nmod migration;\n", f"\n{self.text(head, ROOT_REL)}")
        self.assertIn("use self::migration::alpha_two;", self.text(head, ROOT_REL))

    def test_second_slice_appends_a_module_and_a_use_group(self):
        base = self.make_root("second-base", BASE_MAIN)
        first = self.copy_root(base, "second-first")
        self.assertMoved(base, first, NESTED_CONFIG)
        second = self.copy_root(first, "second-head")
        self.assertMoved(first, second, SECOND_CONFIG)
        self.assertEqual(
            self.text(second, "src/store/ladybug/migration.rs"),
            EXPECTED_MIGRATION_SECOND,
        )


    def test_appends_into_an_existing_destination(self):
        base = self.make_root(
            "populated-base", POPULATED_ROOT, {CHILD: POPULATED_CHILD}
        )
        head = self.copy_root(base, "populated-head")
        before = self.inventory(base)
        result = self.move(base, head, POPULATED_IMPORT_CONFIG, "--rustfmt")
        self.assertMoved(base, head, POPULATED_IMPORT_CONFIG, result)
        self.assertEqual(self.text(head, CHILD), EXPECTED_POPULATED_CHILD)
        after = self.inventory(head)
        self.assertEqual(
            before[POPULATED_RESIDENT_USE]["hash"],
            after[POPULATED_RESIDENT_USE]["hash"],
        )
        self.assertIn(POPULATED_NEW_USE, after)
        _, delta_path, _ = self.artifacts(head.name)
        delta = json.loads(delta_path.read_text(encoding="utf-8"))
        self.assertIn(
            POPULATED_NEW_USE, [entry["key"] for entry in delta["additions"]]
        )
        root = self.text(head, ROOT_REL)
        self.assertIn("mod child;", root)
        self.assertIn("use self::child::alpha_one;", root)

    def test_a_redundant_import_in_the_destination_is_removed_and_recorded(self):
        """`use super::alpha_two;` cannot stay once `alpha_two` lives there.

        The import names the item the slice is about to append, so the tool takes
        the line out and records the removal; the resident `use std::sync::Arc;`
        is `import#2` before and `import#1` after, with its text untouched.
        """
        base = self.make_root(
            "redundant-import-base", REDUNDANT_ROOT, {CHILD: REDUNDANT_CHILD}
        )
        head = self.copy_root(base, "redundant-import-head")
        before = self.inventory(base)
        result = self.move(base, head, REDUNDANT_CONFIG)
        self.assertMoved(base, head, REDUNDANT_CONFIG, result)
        child = self.text(head, CHILD)
        self.assertNotIn("use super::alpha_two;", child)
        self.assertEqual(child, EXPECTED_REDUNDANT_CHILD)
        after = self.inventory(head)
        self.assertNotEqual(after[REDUNDANT_REMOVED]["hash"], before[REDUNDANT_REMOVED]["hash"])
        for old_key, new_key in REDUNDANT_RESIDENTS:
            self.assertEqual(before[old_key]["hash"], after[new_key]["hash"])
        _, delta_path, _ = self.artifacts(head.name)
        delta = json.loads(delta_path.read_text(encoding="utf-8"))
        removals = delta["removals"]
        self.assertEqual([entry["key"] for entry in removals], [REDUNDANT_REMOVED])
        self.assertEqual(removals[0]["from_hash"], before[REDUNDANT_REMOVED]["hash"])

class RefusalTest(MoveCase):
    def test_unknown_item_key_is_refused(self):
        base, head = self.base_and_head("unknown")
        config = {"items": [{"key": "fn:store::ladybug::missing", "file": CHILD}]}
        self.assertRefused(base, head, config, "unknown item")

    def test_duplicate_item_is_refused(self):
        base, head = self.base_and_head("duplicate")
        config = {
            "items": [
                {"key": "fn:store::ladybug::alpha_two", "file": CHILD},
                {"key": "fn:store::ladybug::alpha_two", "file": CHILD},
            ]
        }
        self.assertRefused(base, head, config, "duplicate item")

    def test_name_collision_in_a_populated_destination_is_refused(self):
        colliding = POPULATED_CHILD + """
pub fn alpha_one() -> u32 {
    1
}
"""
        base = self.make_root("collide-base", POPULATED_ROOT, {CHILD: colliding})
        head = self.copy_root(base, "collide-head")
        config = {
            "items": [{"key": "fn:store::ladybug::alpha_one", "file": CHILD}]
        }
        self.assertRefused(base, head, config, "duplicate item key")

    def test_macro_rules_into_a_populated_destination_is_refused(self):
        base = self.make_root("macro-base", MACRO_ROOT, {CHILD: POPULATED_CHILD})
        head = self.copy_root(base, "macro-head")
        self.assertRefused(
            base, head, MACRO_CONFIG, "fails the conservation gate", "macro ordering"
        )

    def test_glob_import_into_a_populated_destination_is_refused(self):
        base = self.make_root("glob-base", POPULATED_ROOT, {CHILD: POPULATED_CHILD})
        head = self.copy_root(base, "glob-head")
        config = {
            "items": [{"key": "fn:store::ladybug::alpha_one", "file": CHILD}],
            "file_imports": {CHILD: ["use super::*;"]},
        }
        self.assertRefused(base, head, config, "module import rule")

    def test_existing_target_file_is_refused(self):
        base = self.make_root("existing-base", BASE_MAIN, {CHILD: ""})
        head = self.copy_root(base, "existing-head")
        config = {"items": [{"key": "fn:store::ladybug::alpha_two", "file": CHILD}]}
        self.assertRefused(base, head, config, "target file exists")

    def test_a_redundant_import_of_another_item_is_not_removed(self):
        """`use super::Alpha;` names the struct, and a moved `fn Alpha` is not it.

        The allowance matched the module and the leaf name, so the import that
        gave the module its type was taken out for a function of the same name
        and the resident signature that reads the type stopped resolving.
        """
        root = REDUNDANT_ROOT.replace(
            "fn alpha_two() -> u32 {\n    2\n}\n",
            "pub fn Alpha() -> u32 {\n    0\n}\n",
        )
        child = REDUNDANT_CHILD.replace("use super::alpha_two;", "use super::Alpha;")
        base = self.make_root("other-item-base", root, {CHILD: child})
        head = self.copy_root(base, "other-item-head")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::Alpha",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertRefused(
            base, head, config, "fails the conservation gate", "name collision"
        )
        self.assertIn("use super::Alpha;", self.text(head, CHILD))

    def test_a_public_import_in_the_destination_is_refused(self):
        """A `pub use` re-exports the name, so the allowance never removes one.

        The layout import rule refuses a `pub use` in a destination file before
        the redundant-import allowance can see it, and the line stays. The gate's
        own fixture covers the allowance itself.
        """
        child = REDUNDANT_CHILD.replace(
            "use super::alpha_two;", "pub use super::alpha_two;"
        )
        base = self.make_root("public-import-base", REDUNDANT_ROOT, {CHILD: child})
        head = self.copy_root(base, "public-import-head")
        self.assertRefused(
            base, head, REDUNDANT_CONFIG, "re-exports an import"
        )
        self.assertIn("pub use super::alpha_two;", self.text(head, CHILD))

    def test_mod_rs_target_is_refused(self):
        base, head = self.base_and_head("modrs")
        config = {
            "items": [
                {"key": "fn:store::ladybug::alpha_two", "file": "src/store/ladybug/x/mod.rs"}
            ]
        }
        self.assertRefused(base, head, config, "mod.rs")

    def test_use_item_cannot_move(self):
        base, head = self.base_and_head("useitem")
        config = {"items": [{"key": "use:store::ladybug::import#1", "file": CHILD}]}
        self.assertRefused(base, head, config, "cannot move")

    def test_impl_item_cannot_take_a_visibility(self):
        base, head = self.base_and_head("implvis")
        config = {
            "items": [
                {
                    "key": "impl:store::ladybug::Beta::doubled",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertRefused(base, head, config, "cannot set a visibility")

    def test_unknown_member_is_refused(self):
        base, head = self.base_and_head("member")
        config = {
            "items": [
                {
                    "key": "struct:store::ladybug::Beta",
                    "file": CHILD,
                    "members": {"absent": "pub(super)"},
                }
            ]
        }
        self.assertRefused(base, head, config, "absent")

    def test_unknown_config_key_is_refused(self):
        base, head = self.base_and_head("configkey")
        config = {
            "items": [{"key": "fn:store::ladybug::alpha_two", "file": CHILD}],
            "word": True,
        }
        self.assertRefused(base, head, config, "unknown keys")

    def test_imports_for_a_file_without_items_are_refused(self):
        base, head = self.base_and_head("imports")
        config = {
            "items": [{"key": "fn:store::ladybug::alpha_two", "file": CHILD}],
            "file_imports": {"src/store/ladybug/other.rs": ["use super::Alpha;"]},
        }
        self.assertRefused(base, head, config, "other.rs")


    def test_a_refused_run_leaves_the_tree_unchanged(self):
        base = self.make_root("atomic-base", BASE_MAIN)
        head = self.copy_root(base, "atomic-head")
        before = {
            p.relative_to(head).as_posix(): p.read_bytes()
            for p in head.rglob("*")
            if p.is_file()
        }
        config = {
            "items": [
                {
                    "key": "struct:store::ladybug::Beta",
                    "file": CHILD,
                    "members": {"value": ""},
                }
            ]
        }
        self.assertRefused(base, head, config, "value")
        after = {
            p.relative_to(head).as_posix(): p.read_bytes()
            for p in head.rglob("*")
            if p.is_file()
        }
        self.assertEqual(after, before)

    def test_a_refused_member_rewrite_leaves_the_tree_unchanged(self):
        base = self.make_root("atomic-member-base", BASE_MAIN)
        head = self.copy_root(base, "atomic-member-head")
        before = {
            p.relative_to(head).as_posix(): p.read_bytes()
            for p in head.rglob("*")
            if p.is_file()
        }
        config = {
            "items": [
                {
                    "key": "struct:store::ladybug::Beta",
                    "file": CHILD,
                    "members": {"absent": "pub(super)"},
                }
            ]
        }
        self.assertRefused(base, head, config, "absent")
        after = {
            p.relative_to(head).as_posix(): p.read_bytes()
            for p in head.rglob("*")
            if p.is_file()
        }
        self.assertEqual(after, before)

    def test_context_only_hash_change_is_refused(self):
        main = (
            "#[cfg(unix)]\n"
            "mod existing;\n"
            "\n"
            "pub fn keeper() -> u32 {\n"
            "    5\n"
            "}\n"
        )
        children = {
            "src/store/ladybug/existing.rs": (
                "pub fn alpha_one() -> u32 {\n    1\n}\n"
            )
        }
        base = self.make_root("context-base", main, children)
        head = self.copy_root(base, "context-head")
        before = {
            p.relative_to(head).as_posix(): p.read_bytes()
            for p in head.rglob("*")
            if p.is_file()
        }
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::existing::alpha_one",
                    "file": CHILD,
                }
            ]
        }
        self.assertRefused(base, head, config, "context")
        after = {
            p.relative_to(head).as_posix(): p.read_bytes()
            for p in head.rglob("*")
            if p.is_file()
        }
        self.assertEqual(after, before)

    def test_parent_symlink_cannot_redirect_writes(self):
        base = self.make_root("symlink-parent-base", BASE_MAIN)
        head = self.copy_root(base, "symlink-parent-head")
        outside = self.tmp / "symlink-parent-outside"
        outside.mkdir()
        (head / "src" / "store" / "ladybug").symlink_to(
            outside, target_is_directory=True
        )
        before = (head / ROOT_REL).read_bytes()
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_two",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertRefused(base, head, config, "symlink")
        self.assertFalse((outside / "child.rs").exists())
        self.assertEqual((head / ROOT_REL).read_bytes(), before)

    def test_dangling_target_symlink_cannot_redirect_writes(self):
        base = self.make_root("symlink-target-base", BASE_MAIN)
        head = self.copy_root(base, "symlink-target-head")
        child_dir = head / "src" / "store" / "ladybug"
        child_dir.mkdir(parents=True)
        outside = self.tmp / "symlink-target-outside.rs"
        (child_dir / "child.rs").symlink_to(outside)
        before = (head / ROOT_REL).read_bytes()
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_two",
                    "file": CHILD,
                    "visibility": "pub(super)",
                }
            ]
        }
        self.assertRefused(base, head, config, "symlink")
        self.assertFalse(outside.exists())
        self.assertEqual((head / ROOT_REL).read_bytes(), before)

    def test_import_outside_the_module_rule_is_refused(self):
        base, head = self.base_and_head("badimport")
        config = {
            "items": [
                {
                    "key": "fn:store::ladybug::alpha_two",
                    "file": "src/store/ladybug/migration/a.rs",
                    "visibility": "pub(in crate::store::ladybug)",
                    "import": "use",
                }
            ],
            "file_imports": {
                "src/store/ladybug/migration/a.rs": ["use super::Alpha;"]
            },
        }
        self.assertRefused(base, head, config, "import")

    def test_a_member_narrowing_that_declares_nothing_is_refused(self):
        base, head = self.base_and_head("narrow")
        config = {
            "items": [
                {
                    "key": "struct:store::ladybug::Beta",
                    "file": CHILD,
                    "members": {"value": ""},
                }
            ]
        }
        self.assertRefused(base, head, config, "value")


# A root that reads a name it is about to lose. The mover can write the root
# re-export that keeps the name bound, and it records that line in the delta; a
# form of `none` writes nothing, which leaves the reader pointing at a module
# that no longer has the item, so the gate refuses the staged result.
VACATED_MAIN = """\
pub struct Alpha {
    pub count: u32,
}

pub fn helper() -> u32 {
    1
}

pub fn caller() -> u32 {
    helper()
}
"""

VACATED_CONFIG = {
    "items": [{"key": "fn:store::ladybug::helper", "file": CHILD}],
}

VACATED_USE_CONFIG = {
    "items": [{"key": "fn:store::ladybug::helper", "file": CHILD, "import": "use"}],
}

# An `impl` header names a type and a trait in the module it is written in, so a
# destination that binds neither needs the imports the slice lists.
IMPL_MAIN = """\
pub trait Marker {
    fn mark(&self) -> u8;
}

pub struct Thing {
    pub n: u8,
}

impl Marker for Thing {
    fn mark(&self) -> u8 {
        self.n
    }
}
"""

IMPL_CONFIG = {
    "items": [{"key": "impl:store::ladybug::Marker for Thing::mark", "file": CHILD}],
}

IMPL_IMPORTED_CONFIG = {
    "items": [{"key": "impl:store::ladybug::Marker for Thing::mark", "file": CHILD}],
    "file_imports": {CHILD: ["use super::{Marker, Thing};"]},
}


class VacatedNameTest(MoveCase):
    """A move may not leave a name behind that the tree still reads."""

    def test_a_root_reader_of_the_vacated_name_is_refused(self):
        base, head = self.base_and_head("vacated")
        (base / ROOT_REL).write_text(VACATED_MAIN, encoding="utf-8")
        (head / ROOT_REL).write_text(VACATED_MAIN, encoding="utf-8")
        self.assertRefused(base, head, VACATED_CONFIG, "vacated name", "caller")
        # Nothing is written when a check fails, so the reader is still there.
        self.assertEqual(self.text(head, ROOT_REL), VACATED_MAIN)

    def test_the_use_form_keeps_the_root_reader(self):
        base, head = self.base_and_head("vacated-use")
        (base / ROOT_REL).write_text(VACATED_MAIN, encoding="utf-8")
        (head / ROOT_REL).write_text(VACATED_MAIN, encoding="utf-8")
        self.assertMoved(base, head, VACATED_USE_CONFIG)
        self.assertIn("use self::child::helper;", self.text(head, ROOT_REL))

    def test_an_impl_moved_without_its_header_names_is_refused(self):
        base, head = self.base_and_head("impl-header")
        (base / ROOT_REL).write_text(IMPL_MAIN, encoding="utf-8")
        (head / ROOT_REL).write_text(IMPL_MAIN, encoding="utf-8")
        self.assertRefused(base, head, IMPL_CONFIG, "impl header", "Marker")

    def test_an_impl_moved_with_its_file_imports_passes(self):
        base, head = self.base_and_head("impl-imports")
        (base / ROOT_REL).write_text(IMPL_MAIN, encoding="utf-8")
        (head / ROOT_REL).write_text(IMPL_MAIN, encoding="utf-8")
        self.assertMoved(base, head, IMPL_IMPORTED_CONFIG)
        self.assertIn("use super::{Marker, Thing};", self.text(head, CHILD))


class RecordedImportTest(MoveCase):
    """The compiler's unused-import list, recorded per file in the config.

    A moved block brings every name it read with it, so a slice's `file_imports`
    are the union of what its items might need, and some of those lines bind
    nothing the compiler keeps. The tool cannot know that; the config records
    the list instead, and the tool refuses a record that names no line it emits.
    """

    def _config(self, **recorded):
        config = json.loads(json.dumps(MOVE_CONFIG))
        config.update(recorded)
        return config

    def test_a_recorded_dropped_import_is_not_emitted(self):
        base, head = self.base_and_head("drop-import")
        config = self._config(
            file_imports={CHILD: ["use super::Alpha;", "use super::unused_helper;"]},
            dropped_imports={CHILD: ["use super::unused_helper;"]},
        )
        _, delta_path, _ = self.assertMoved(base, head, config)
        child = self.text(head, CHILD)
        self.assertIn("use super::Alpha;\n", child)
        self.assertNotIn("unused_helper", child)
        doc = json.loads(delta_path.read_text(encoding="utf-8"))
        self.assertEqual(
            [
                entry["key"]
                for entry in doc["additions"]
                if entry["key"].startswith("use:store::ladybug::child::")
            ],
            ["use:store::ladybug::child::import#1"],
        )

    def test_a_recorded_cfg_test_import_is_gated_not_dropped(self):
        base, head = self.base_and_head("gate-import")
        config = self._config(
            file_imports={CHILD: ["use super::Alpha;", "use super::PathBuf;"]},
            cfg_test_imports={CHILD: ["use super::PathBuf;"]},
        )
        self.assertMoved(base, head, config)
        child = self.text(head, CHILD)
        self.assertIn("#[cfg(test)] use super::PathBuf;\n", child)
        self.assertNotIn("\nuse super::PathBuf;\n", child)
        self.assertIn("use super::Alpha;\n", child)

    def test_a_recorded_drop_removes_a_line_the_plan_already_gates(self):
        base, head = self.base_and_head("drop-gated")
        config = self._config(
            file_imports={CHILD: ["#[cfg(test)] use super::Alpha;"]},
            dropped_imports={CHILD: ["use super::Alpha;"]},
        )
        self.assertMoved(base, head, config)
        self.assertNotIn("use super::Alpha;", self.text(head, CHILD))

    def test_a_recorded_root_re_export_is_not_emitted(self):
        base, head = self.base_and_head("drop-root-use")
        config = self._config(
            dropped_imports={ROOT_REL: ["use self::child::alpha_one;"]},
        )
        _, delta_path, _ = self.assertMoved(base, head, config)
        root = self.text(head, ROOT_REL)
        self.assertIn("use self::child::Beta;", root)
        self.assertNotIn("use self::child::alpha_one;", root)
        doc = json.loads(delta_path.read_text(encoding="utf-8"))
        self.assertEqual(
            [
                entry["key"]
                for entry in doc["additions"]
                if entry["key"].startswith("use:store::ladybug::import#")
            ],
            ["use:store::ladybug::import#2", "use:store::ladybug::import#3"],
        )

    def test_a_recorded_public_re_export_is_not_emitted(self):
        base, head = self.base_and_head("drop-pub-use")
        config = json.loads(json.dumps(MOVE_CONFIG))
        entry = next(
            item
            for item in config["items"]
            if item["key"] == "fn:store::ladybug::alpha_one"
        )
        entry["visibility"] = "pub"
        entry["import"] = "pub_use"
        config["dropped_imports"] = {ROOT_REL: ["pub use self::child::alpha_one;"]}
        self.assertMoved(base, head, config)
        self.assertNotIn("alpha_one;", self.text(head, ROOT_REL))

    def test_a_recorded_root_re_export_is_gated(self):
        base, head = self.base_and_head("gate-root-use")
        config = json.loads(json.dumps(MOVE_CONFIG))
        entry = next(
            item
            for item in config["items"]
            if item["key"] == "fn:store::ladybug::alpha_one"
        )
        entry["visibility"] = "pub(crate)"
        entry["import"] = "pub_crate_use"
        config["cfg_test_imports"] = {
            ROOT_REL: ["pub(crate) use self::child::alpha_one;"]
        }
        self.assertMoved(base, head, config)
        root = self.text(head, ROOT_REL)
        self.assertIn("#[cfg(test)] pub(crate) use self::child::alpha_one;", root)
        self.assertNotIn("\npub(crate) use self::child::alpha_one;", root)

    def test_a_recorded_import_the_move_does_not_emit_is_refused(self):
        base, head = self.base_and_head("record-absent")
        config = self._config(dropped_imports={CHILD: ["use super::Ghost;"]})
        self.assertRefused(base, head, config, "Ghost", "emits no such import")
        self.assertFalse((head / CHILD).is_file())

    def test_a_statement_recorded_in_both_lists_is_refused(self):
        base, head = self.base_and_head("record-both")
        config = self._config(
            dropped_imports={CHILD: ["use super::Alpha;"]},
            cfg_test_imports={CHILD: ["use super::Alpha;"]},
        )
        self.assertRefused(base, head, config, "both")

    def test_recorded_imports_for_a_file_the_move_does_not_write_are_refused(self):
        base, head = self.base_and_head("record-stray")
        config = self._config(
            dropped_imports={"src/store/ladybug/other.rs": ["use super::Alpha;"]}
        )
        self.assertRefused(base, head, config, "targets that file")

    def test_a_recorded_statement_that_carries_the_gate_is_refused(self):
        base, head = self.base_and_head("record-gated")
        config = self._config(
            cfg_test_imports={CHILD: ["#[cfg(test)] use super::Alpha;"]}
        )
        self.assertRefused(base, head, config, "#[cfg(test)]")

    def test_gating_a_line_the_plan_already_gates_is_refused(self):
        base, head = self.base_and_head("record-regate")
        config = self._config(
            file_imports={CHILD: ["#[cfg(test)] use super::Alpha;"]},
            cfg_test_imports={CHILD: ["use super::Alpha;"]},
        )
        self.assertRefused(base, head, config, "already gated")


if __name__ == "__main__":
    unittest.main()
