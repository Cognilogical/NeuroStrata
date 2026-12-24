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


def _load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SPLIT = _load(SPLIT_SCRIPT, "verify_store_split")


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

    def move(self, base, root, config):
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

    def test_populated_target_module_is_refused(self):
        children = {"src/store/ladybug/child.rs": "pub fn existing() -> u32 {\n    1\n}\n"}
        base = self.make_root("populated-base", BASE_MAIN, children)
        head = self.copy_root(base, "populated-head")
        config = {"items": [{"key": "fn:store::ladybug::alpha_two", "file": CHILD}]}
        self.assertRefused(base, head, config, "populated target module")

    def test_existing_target_file_is_refused(self):
        base = self.make_root("existing-base", BASE_MAIN, {CHILD: ""})
        head = self.copy_root(base, "existing-head")
        config = {"items": [{"key": "fn:store::ladybug::alpha_two", "file": CHILD}]}
        self.assertRefused(base, head, config, "target file exists")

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


if __name__ == "__main__":
    unittest.main()
