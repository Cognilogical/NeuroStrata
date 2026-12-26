#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-move.py: which names moved text reads.

A populated destination may bind a name the moved text also writes. These cases
cover when that write is a read of the module-scope name and when it is not
(fields, keys, associated items), and what a `use` head may name. They share the
gate helpers with `test_verify_store_move.py`.
"""
import importlib.util
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


def _load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


MOVE = _load(HERE / "test_verify_store_move.py", "test_verify_store_move")
GateCase = MOVE.GateCase
NAMES = _load(HERE / "verify-store-move-names.py", "verify_store_move_names_under_test")

CHILD = MOVE.CHILD


class ReadPositionTest(GateCase):
    """A name a field, a key or a declaration writes is not a name the body reads.

    The destination binds the identifier the moved text writes: `edges` is a
    module `child` declares, and the text writes `edges:` in a struct literal or
    an associated `fn edges`. A field name is resolved against the type, and an
    associated item's name is resolved through the type too, so neither reads a
    module-scope name and a destination that binds one changes nothing. The
    shorthand `Row { edges }` is a read and stays refused, and so does a name a
    `where` clause bounds, which reads a type.
    """

    ROW_ROOT = """\
pub struct Row {
    pub count: u32,
    pub edges: u32,
}

pub static edges: u32 = 2;

mod child;

"""

    CHILD = """\
pub fn child_item() -> u32 {
    0
}
"""

    EDGES_MODULE = ""

    def gate_move(self, base, head, keys):
        renames = self.renames(base, head, keys)
        return self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=tuple(renames.values())),
                "changes": [],
            },
        )

    def move_into_child(self, main, item, children=None, child_extra="mod edges;\n"):
        """*item* leaves the root and lands in `child`, which binds `edges`."""
        base = self.make_root(
            "base", main + item, {"child.rs": self.CHILD, **(children or {})}
        )
        head = self.make_root(
            "head",
            main,
            {
                "child.rs": "use super::Row;\n\n"
                + self.CHILD
                + "\n"
                + item
                + "\n"
                + child_extra,
                "child/edges.rs": self.EDGES_MODULE,  # empty: only `mod` and `use` may be added
                **(children or {}),
            },
        )
        return base, head

    def test_a_struct_literal_field_name_the_destination_binds_passes(self):
        item = """\
fn uses_name() -> u32 {
    let row = Row {
        count: 1,
        edges: 2,
    };
    row.count
}
"""
        base, head = self.move_into_child(self.ROW_ROOT, item)
        code, output = self.gate_move(base, head, ["fn:store::ladybug::uses_name"])
        self.assertEqual(code, 0, output)

    def test_a_struct_shorthand_read_of_the_same_name_still_fails(self):
        """`Row { count: 1, edges }` reads `edges`; the destination binds another one."""
        item = """\
fn uses_name() -> u32 {
    let row = Row {
        count: 1,
        edges,
    };
    row.count
}
"""
        base, head = self.move_into_child(self.ROW_ROOT, item)
        code, output = self.gate_move(base, head, ["fn:store::ladybug::uses_name"])
        self.assertFails(
            (code, output), "name shadowed", "'edges'", "store::ladybug::child::edges"
        )

    def test_a_macro_key_the_destination_binds_passes(self):
        """`json!({ metadata: 1 })` writes a key, and `child` declares `mod metadata`."""
        main = """\
use serde_json::json;

pub struct Row {
    pub count: u32,
}

mod child;

"""
        item = """\
fn uses_name() -> u32 {
    let row = json!({ metadata: 1 });
    row["metadata"].as_u64().unwrap_or(0) as u32
}
"""
        base = self.make_root(
            "base", main + item, {"child.rs": self.CHILD}
        )
        head = self.make_root(
            "head",
            main,
            {
                "child.rs": "use serde_json::json;\n\n"
                + self.CHILD
                + "\n"
                + item
                + "\nmod metadata;\n",
                "child/metadata.rs": "",
            },
        )
        code, output = self.gate_move(base, head, ["fn:store::ladybug::uses_name"])
        self.assertEqual(code, 0, output)

    def test_a_where_clause_bound_is_still_read(self):
        """`where Speed: Bound` reads a type; another `Speed` in the child is a rebind."""
        main = """\
pub struct Speed;

pub trait Bound {}

mod child;

"""
        item = """\
fn uses_name() -> u32
where
    Speed: Bound,
{
    0
}
"""
        base = self.make_root("base", main + item, {"child.rs": self.CHILD})
        head = self.make_root(
            "head",
            main,
            {
                "child.rs": "use super::Bound;\n\n"
                "pub struct Speed;\n\n"
                + self.CHILD
                + "\n"
                + item,
            },
        )
        code, output = self.gate_move(base, head, ["fn:store::ladybug::uses_name"])
        self.assertFails(
            (code, output), "name shadowed", "'Speed'", "store::ladybug::child::Speed"
        )

    def test_an_associated_declaration_is_not_a_read(self):
        """`impl Speed { fn limit }` declares a method beside the child's free `limit`."""
        main = """\
pub struct Speed;

mod child;

mod other;

"""
        item = """\
impl Speed {
    pub fn limit(&self) -> u32 {
        1
    }
}
"""
        base = self.make_root(
            "base",
            main + item,
            {"child.rs": self.CHILD, "other.rs": "pub fn limit() -> u32 {\n    7\n}\n"},
        )
        head = self.make_root(
            "head",
            main,
            {
                "child.rs": "use super::other::limit;\nuse super::Speed;\n\n"
                + self.CHILD
                + "\n"
                + item,
                "other.rs": "pub fn limit() -> u32 {\n    7\n}\n",
            },
        )
        code, output = self.gate_move(base, head, ["impl:store::ladybug::Speed::limit"])
        self.assertEqual(code, 0, output)


    def test_a_type_after_a_static_lifetime_is_still_read(self):
        """`&'static Alpha` writes `static` as a lifetime, and `Alpha` is a read."""
        main = """\
pub struct Alpha;

pub struct Speed;

mod child;

mod other;

"""
        item = """\
impl Speed {
    pub fn kept(&self) -> &'static Alpha {
        panic!("none")
    }
}
"""
        other = "pub struct Alpha {\n    pub kept: u32,\n}\n"
        base = self.make_root(
            "base", main + item, {"child.rs": self.CHILD, "other.rs": other}
        )
        head = self.make_root(
            "head",
            main,
            {
                "child.rs": "use super::other::Alpha;\nuse super::Speed;\n\n"
                + self.CHILD
                + "\n"
                + item,
                "other.rs": other,
            },
        )
        code, output = self.gate_move(base, head, ["impl:store::ladybug::Speed::kept"])
        self.assertFails(
            (code, output), "name shadowed", "'Alpha'", "store::ladybug::other::Alpha"
        )


    def test_a_type_after_a_static_lifetime_at_module_scope_is_read(self):
        """The same `&'static Alpha` outside an `impl`, where it also names nothing."""
        main = """\
pub struct Alpha;

mod child;

mod other;

"""
        item = """\
fn kept() -> &'static Alpha {
    panic!("none")
}
"""
        other = "pub struct Alpha {\n    pub kept: u32,\n}\n"
        base = self.make_root(
            "base", main + item, {"child.rs": self.CHILD, "other.rs": other}
        )
        head = self.make_root(
            "head",
            main,
            {
                "child.rs": "use super::other::Alpha;\n\n" + self.CHILD + "\n" + item,
                "other.rs": other,
            },
        )
        code, output = self.gate_move(base, head, ["fn:store::ladybug::kept"])
        self.assertFails(
            (code, output), "name shadowed", "'Alpha'", "store::ladybug::other::Alpha"
        )


class ImportHeadTest(GateCase):
    """A `use` head written bare is the module's own item, then the crate root.

    `use support::helper;` inside a module that declares `mod support;` names that
    submodule, which is how the Rust 2018 uniform-path rule reads it. Read from
    the crate root instead, the import names nothing, so the moved body looked
    like it read a name the destination never bound. An extern crate head has no
    local module, and stays the crate name it is: `use serde_json::json;` in both
    modules is one binding, not two.
    """

    MAIN = """\
pub struct Alpha {
    pub count: u32,
}

pub(crate) fn helper() -> u32 {
    1
}

mod child;

"""

    CHILD = """\
pub fn child_item() -> u32 {
    0
}
"""

    HELPER = """\
pub(crate) fn helper() -> u32 {
    1
}
"""

    USES = """\
fn uses_name() -> u32 {
    helper()
}
"""

    def gate_move(self, base, head, keys):
        renames = self.renames(base, head, keys)
        return self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=tuple(renames.values())),
                "changes": [],
            },
        )

    def test_a_bare_head_names_the_modules_own_submodule(self):
        base = self.make_root(
            "base", self.MAIN + self.USES, {"child.rs": self.CHILD}
        )
        head = self.make_root(
            "head",
            """\
pub struct Alpha {
    pub count: u32,
}

mod child;

""",
            {
                "child.rs": "pub use support::{helper};\n\n"
                + self.CHILD
                + "\n"
                + self.USES
                + "\nmod support;\n",
                "child/support.rs": "pub use part3::helper;\n\nmod part3;\n",
                "child/support/part3.rs": self.HELPER,
            },
        )
        code, output = self.gate_move(
            base,
            head,
            ["fn:store::ladybug::helper", "fn:store::ladybug::uses_name"],
        )
        self.assertEqual(code, 0, output)

    def test_a_bare_head_over_another_module_still_fails(self):
        """The child's `helper` import points at `other`, not at the moved item."""
        other = "pub fn helper() -> u32 {\n    3\n}\n\npub fn other_item() -> u32 {\n    0\n}\n"
        base = self.make_root(
            "base",
            self.MAIN + self.USES + "\nmod other;\n",
            {"child.rs": self.CHILD, "other.rs": other},
        )
        head = self.make_root(
            "head",
            """\
pub struct Alpha {
    pub count: u32,
}

mod child;

mod other;

""",
            {
                "child.rs": "use super::other::helper;\n\nmod support;\n\n"
                + self.CHILD
                + "\n"
                + self.USES,
                "other.rs": other,
                "child/support.rs": "mod part3;\n",
                "child/support/part3.rs": self.HELPER,
            },
        )
        code, output = self.gate_move(
            base,
            head,
            ["fn:store::ladybug::helper", "fn:store::ladybug::uses_name"],
        )
        self.assertFails(
            (code, output), "name shadowed", "'helper'", "store::ladybug::other::helper"
        )

    def test_an_extern_crate_head_is_not_a_submodule(self):
        """`use serde_json::json;` in two modules is one binding, not two."""
        main = """\
use serde_json::json;

pub struct Alpha {
    pub count: u32,
}

mod child;

"""
        item = """\
fn uses_name() -> u32 {
    let row = json!({ "count": 1 });
    row.as_object().map(|map| map.len()).unwrap_or(0) as u32
}
"""
        base = self.make_root("base", main + item, {"child.rs": self.CHILD})
        head = self.make_root(
            "head",
            main,
            {
                "child.rs": "use serde_json::json;\n\n" + self.CHILD + "\n" + item,
            },
        )
        code, output = self.gate_move(base, head, ["fn:store::ladybug::uses_name"])
        self.assertEqual(code, 0, output)

    def test_an_anchored_head_is_not_read_as_a_submodule(self):
        """`use crate::store::..` stays absolute beside a module named `store`."""
        main = """\
pub struct Alpha {
    pub count: u32,
}

mod child;

"""
        item = """\
fn uses_alpha() -> Option<Alpha> {
    None
}
"""
        store = "pub fn decoy() -> u32 {\n    0\n}\n"
        child = "mod store;\n\n" + self.CHILD
        base = self.make_root(
            "base", main + item, {"child.rs": child, "child/store.rs": store}
        )
        head = self.make_root(
            "head",
            main,
            {
                "child.rs": "use crate::store::ladybug::Alpha;\n\n" + child + "\n" + item,
                "child/store.rs": store,
            },
        )
        code, output = self.gate_move(base, head, ["fn:store::ladybug::uses_alpha"])
        self.assertEqual(code, 0, output)

    def test_lifetimes_and_labels_are_not_reads(self):
        """`'a` and `'counter` name nothing the destination's items could change."""
        main = """\
mod child;

"""
        item = """\
fn kept<'a>(value: &'a u32) -> &'a u32 {
    'counter: loop {
        break 'counter value;
    }
}
"""
        child = self.CHILD + "\nfn a() {}\n\nfn counter() {}\n"
        base = self.make_root("base", main + item, {"child.rs": child})
        head = self.make_root("head", main, {"child.rs": child + "\n" + item})
        code, output = self.gate_move(base, head, ["fn:store::ladybug::kept"])
        self.assertEqual(code, 0, output)

    def test_a_leading_double_colon_is_not_the_modules_own_submodule(self):
        """`use ::support::helper;` is never the destination's `mod support;`."""
        main = """\
pub struct Alpha {
    pub count: u32,
}

mod child;

"""
        item = """\
fn uses_name() -> u32 {
    helper()
}
"""
        child = self.CHILD + "\nmod support;\n"
        files = {"child.rs": child, "child/support.rs": self.HELPER}
        base = self.make_root(
            "base", main + "use child::support::helper;\n\n" + item, files
        )
        head = self.make_root(
            "head",
            main + "use child::support::helper;\n",
            {
                "child.rs": "use ::support::helper;\n\n" + child + "\n" + item,
                "child/support.rs": self.HELPER,
            },
        )
        code, output = self.gate_move(base, head, ["fn:store::ladybug::uses_name"])
        self.assertFails((code, output), "name shadowed", "'helper'")

    def test_an_empty_submodule_still_names_the_modules_own(self):
        modules = NAMES._module_paths(
            {"mod:store::ladybug::child::support": {"module": "store::ladybug::child", "kind": "mod"}}
        )
        self.assertIn("store::ladybug::child::support", modules)


if __name__ == "__main__":
    unittest.main()
