#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-move.py: a populated destination.

Rule 5 of the gate used to refuse a destination module that held items at base.
M5.3 needs those destinations, so the blanket refusal became a list of checks:
the residents stay conserved, a moved item may not renumber, and the module a
block lands in is compared name by name with the module it left. This file
carries the accepted fixture and one refusal per risk, and shares the gate
helpers with `test_verify_store_move.py`.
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

BASE_MAIN = MOVE.BASE_MAIN
HEAD_MAIN = MOVE.HEAD_MAIN
CHILD = MOVE.CHILD
MOVED = MOVE.MOVED
MOVED_TO = MOVE.MOVED_TO


# A destination that already holds items, which is the M5.3 shape: a whole root
# block moves into an existing area file instead of into a new one.
POPULATED_CHILD = """\
pub fn child_item() -> u32 {
    0
}
"""

POPULATED_BASE = BASE_MAIN.replace("mod child;\n", "") + "\nmod child;\n"

# The moved item needs no import here, and `use super::*;` stays refused in a
# destination that already exists, so this head carries none.
POPULATED_HEAD_CHILD = """\
pub fn alpha_one() -> u32 {
    1
}

pub fn child_item() -> u32 {
    0
}
"""

# The destination keeps one `use` of its own (`import#1`) and gains one it needs
# (`import#2`), so the resident ordinal has to stay put while the slice appends.
POPULATED_USES_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn make() -> Alpha {
    Alpha { count: 1 }
}

mod child;
"""

POPULATED_USES_CHILD = """\
use std::fmt;

pub fn child_item() -> u32 {
    0
}
"""

POPULATED_USES_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

mod child;

use self::child::make;
"""

POPULATED_USES_CHILD_HEAD = """\
use std::fmt;
use super::Alpha;

pub fn child_item() -> u32 {
    0
}

pub fn make() -> Alpha {
    Alpha { count: 1 }
}
"""

# A new `use` inserted ahead of a resident one renumbers it: the resident text
# is conserved under the next ordinal, so nothing but the key changed.
RENUMBER_ROOT = """\
use std::fmt;

pub struct Alpha {
    pub count: u32,
}

mod child;
"""

RENUMBER_CHILD = """\
use super::Alpha;

pub fn child_item() -> u32 {
    0
}
"""

RENUMBER_CHILD_HEAD = """\
use std::sync::Arc;
use super::Alpha;

pub fn child_item() -> u32 {
    0
}
"""

# The moved `use` claims the ordinal the destination already holds.
COLLIDE_CHILD_HEAD = """\
use std::fmt;
use super::Alpha;

pub fn child_item() -> u32 {
    0
}
"""

RENUMBER_RESIDENT = "use:store::ladybug::child::import#1"
RENUMBER_RESIDENT_TO = "use:store::ladybug::child::import#2"
RENUMBER_NEW = "use:store::ladybug::child::import#1"

GATED_POPULATED_ROOT = """\
pub struct Alpha {
    pub count: u32,
}

#[cfg(feature = "sidecar-probe")]
mod child;

pub fn alpha_one() -> u32 {
    1
}
"""

GATED_POPULATED_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

#[cfg(feature = "sidecar-probe")]
mod child;
"""

RESIDENT_VISIBILITY_BASE = """\
pub struct Alpha {
    pub count: u32,
}

fn alpha_one() -> u32 {
    1
}

mod child;
"""

RESIDENT_VISIBILITY_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

mod child;
"""

RESIDENT_VISIBILITY_CHILD = """\
struct Resident {
    count: u32,
}

pub fn child_item() -> u32 {
    0
}
"""

# The resident is widened and the moved item is not, so the only visibility
# failure left in this tree is the resident's.
RESIDENT_WIDENED_CHILD_HEAD = """\
pub(super) struct Resident {
    count: u32,
}

pub fn child_item() -> u32 {
    0
}

fn alpha_one() -> u32 {
    1
}
"""

# The moved item is widened and the resident is not.
MOVED_WIDENED_CHILD_HEAD = """\
struct Resident {
    count: u32,
}

pub fn child_item() -> u32 {
    0
}

pub fn alpha_one() -> u32 {
    1
}
"""

DECL_WIDEN_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn alpha_one() -> u32 {
    1
}

mod child;
"""

DECL_WIDEN_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

pub(crate) mod child;
"""

MACRO_DEST_BASE = """\
macro_rules! twice {
    ($x:expr) => {
        $x * 2
    };
}

pub struct Alpha {
    pub count: u32,
}

pub fn alpha_one() -> u32 {
    twice!(1)
}

mod child;
"""

MACRO_DEST_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

pub fn alpha_one() -> u32 {
    twice!(1)
}

mod child;

use self::child::twice;
"""

MACRO_DEST_CHILD_HEAD = """\
macro_rules! twice {
    ($x:expr) => {
        $x * 2
    };
}

pub fn child_item() -> u32 {
    0
}
"""

MACRO_MOVED = "macro_rules:store::ladybug::twice"
MACRO_MOVED_TO = "macro_rules:store::ladybug::child::twice"
IMPL_SIBLING_BASE = """\
pub struct Alpha {
    pub count: u32,
}

impl Alpha {
    pub fn one(&self) -> u32 {
        1
    }
}

mod child;
"""

IMPL_SIBLING_CHILD = """\
use super::Alpha;

pub fn child_item() -> u32 {
    0
}

impl Alpha {
    pub fn two(&self) -> u32 {
        2
    }
}
"""

IMPL_SIBLING_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

mod child;
"""

IMPL_SIBLING_CHILD_HEAD = """\
use super::Alpha;

pub fn child_item() -> u32 {
    0
}

impl Alpha {
    pub fn two(&self) -> u32 {
        2
    }
}

impl Alpha {
    pub fn one(&self) -> u32 {
        1
    }
}
"""

IMPL_MOVED = "impl:store::ladybug::Alpha::one"
IMPL_MOVED_TO = "impl:store::ladybug::child::Alpha::one"

class PopulatedTest(GateCase):
    # -- rule 5: destination module ---------------------------------------
    # A destination may hold items at base. Every guarantee the gate carries
    # still has to hold there, so each risk a populated destination introduces
    # has its own fixture: one accepted, one refused.
    def test_move_into_a_populated_module_is_conserved(self):
        base = self.make_root("base", POPULATED_BASE, {"child.rs": POPULATED_CHILD})
        head = self.make_root(
            "head", HEAD_MAIN, {"child.rs": POPULATED_HEAD_CHILD}
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertEqual(code, 0, output)
        self.assertIn("1 moved", output)

    def test_resident_items_keep_their_keys(self):
        base = self.make_root("base", POPULATED_BASE, {"child.rs": POPULATED_CHILD})
        head = self.make_root(
            "head", HEAD_MAIN, {"child.rs": POPULATED_HEAD_CHILD}
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertEqual(code, 0, output)
        before, after = self.inventory(base), self.inventory(head)
        resident = "fn:store::ladybug::child::child_item"
        self.assertIn(resident, after)
        self.assertEqual(before[resident]["hash"], after[resident]["hash"])
        self.assertEqual(before[resident]["module"], after[resident]["module"])

    def test_renumbered_resident_use_is_refused(self):
        base = self.make_root("base", RENUMBER_ROOT, {"child.rs": RENUMBER_CHILD})
        head = self.make_root("head", RENUMBER_ROOT, {"child.rs": RENUMBER_CHILD_HEAD})
        code, output = self.gate(
            base,
            head,
            {RENUMBER_RESIDENT: RENUMBER_RESIDENT_TO},
            {
                "additions": [
                    {
                        "key": RENUMBER_NEW,
                        "hash": self.inventory(head)[RENUMBER_NEW]["hash"],
                    }
                ],
                "changes": [],
            },
        )
        self.assertFails(
            (code, output), "renumbered item", RENUMBER_RESIDENT, RENUMBER_RESIDENT_TO
        )

    def test_moved_item_may_not_take_a_base_key(self):
        base = self.make_root("base", RENUMBER_ROOT, {"child.rs": RENUMBER_CHILD})
        head = self.make_root(
            "head",
            RENUMBER_ROOT.replace("use std::fmt;\n", ""),
            {"child.rs": COLLIDE_CHILD_HEAD},
        )
        head_items = self.inventory(head)
        code, output = self.gate(
            base,
            head,
            {"use:store::ladybug::import#1": RENUMBER_RESIDENT},
            {
                "additions": [
                    {
                        "key": "use:store::ladybug::child::import#2",
                        "hash": head_items["use:store::ladybug::child::import#2"]["hash"],
                    }
                ],
                "changes": [],
            },
        )
        self.assertFails((code, output), "name collision", RENUMBER_RESIDENT)

    def test_populated_cfg_gated_destination_fails(self):
        base = self.make_root(
            "base", GATED_POPULATED_ROOT, {"child.rs": POPULATED_CHILD}
        )
        head = self.make_root(
            "head",
            GATED_POPULATED_HEAD,
            {"child.rs": POPULATED_CHILD + "\n" + CHILD},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails((code, output), "gated module", MOVED_TO)

    def resident_visibility_case(self, head_child):
        base = self.make_root(
            "base", RESIDENT_VISIBILITY_BASE, {"child.rs": RESIDENT_VISIBILITY_CHILD}
        )
        head = self.make_root(
            "head", RESIDENT_VISIBILITY_HEAD, {"child.rs": head_child}
        )
        return (
            base,
            head,
            {
                "additions": self.additions(base, head, moves=(MOVED_TO,)),
                "changes": self.changes(
                    base, head, {MOVED: MOVED_TO}, "widened"
                ),
            },
        )

    def test_unlisted_resident_widening_fails(self):
        base, head, delta = self.resident_visibility_case(RESIDENT_WIDENED_CHILD_HEAD)
        code, output = self.gate(base, head, {MOVED: MOVED_TO}, delta)
        self.assertFails(
            (code, output), "visibility:", "struct:store::ladybug::child::Resident"
        )

    def test_listed_resident_widening_passes(self):
        base, head, delta = self.resident_visibility_case(RESIDENT_WIDENED_CHILD_HEAD)
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            delta,
            visibility={
                "struct:store::ladybug::child::Resident": {"Resident": "pub(super)"}
            },
        )
        self.assertEqual(code, 0, output)

    def test_unlisted_widening_of_a_moved_item_fails(self):
        base, head, delta = self.resident_visibility_case(MOVED_WIDENED_CHILD_HEAD)
        code, output = self.gate(base, head, {MOVED: MOVED_TO}, delta)
        self.assertFails((code, output), "visibility:", MOVED_TO)

    def test_listed_widening_of_a_moved_item_passes(self):
        base, head, delta = self.resident_visibility_case(MOVED_WIDENED_CHILD_HEAD)
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            delta,
            visibility={MOVED_TO: {"alpha_one": "pub"}},
        )
        self.assertEqual(code, 0, output)

    def test_populated_destination_declaration_widening_needs_an_entry(self):
        base = self.make_root("base", DECL_WIDEN_BASE, {"child.rs": POPULATED_CHILD})
        head = self.make_root(
            "head", DECL_WIDEN_HEAD, {"child.rs": POPULATED_HEAD_CHILD}
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {
                "additions": self.additions(base, head, moves=(MOVED_TO,)),
                "changes": self.changes(
                    base, head, {MOVED: MOVED_TO}, "declaration widened"
                ),
            },
        )
        self.assertFails((code, output), "visibility:", "mod:store::ladybug::child")

    def test_listed_destination_declaration_widening_passes(self):
        base = self.make_root("base", DECL_WIDEN_BASE, {"child.rs": POPULATED_CHILD})
        head = self.make_root(
            "head", DECL_WIDEN_HEAD, {"child.rs": POPULATED_HEAD_CHILD}
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {
                "additions": self.additions(base, head, moves=(MOVED_TO,)),
                "changes": self.changes(
                    base, head, {MOVED: MOVED_TO}, "declaration widened"
                ),
            },
            visibility={"mod:store::ladybug::child": {"child": "pub(crate)"}},
        )
        self.assertEqual(code, 0, output)

    def test_macro_rules_into_a_populated_module_fails(self):
        base = self.make_root("base", MACRO_DEST_BASE, {"child.rs": POPULATED_CHILD})
        head = self.make_root(
            "head",
            MACRO_DEST_HEAD,
            {"child.rs": MACRO_DEST_CHILD_HEAD},
        )
        code, output = self.gate(
            base,
            head,
            {MACRO_MOVED: MACRO_MOVED_TO},
            {
                "additions": self.additions(base, head, moves=(MACRO_MOVED_TO,)),
                "changes": [],
            },
        )
        self.assertFails((code, output), "macro ordering", MACRO_MOVED_TO)

    def test_needed_import_into_a_populated_module_passes(self):
        base = self.make_root(
            "base", POPULATED_USES_BASE, {"child.rs": POPULATED_USES_CHILD}
        )
        head = self.make_root(
            "head", POPULATED_USES_HEAD, {"child.rs": POPULATED_USES_CHILD_HEAD}
        )
        moved, moved_to = "fn:store::ladybug::make", "fn:store::ladybug::child::make"
        code, output = self.gate(
            base,
            head,
            {moved: moved_to},
            {
                "additions": self.additions(base, head, moves=(moved_to,)),
                "changes": [],
            },
        )
        self.assertEqual(code, 0, output)
        self.assertIn("added: use:store::ladybug::child::import#2", output)
        self.assertNotIn("added: use:store::ladybug::child::import#1", output)

    def test_glob_into_a_populated_module_fails(self):
        base = self.make_root("base", POPULATED_BASE, {"child.rs": POPULATED_CHILD})
        head = self.make_root(
            "head",
            HEAD_MAIN,
            {"child.rs": "use super::*;\n\n" + CHILD + "\n" + POPULATED_CHILD},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails((code, output), "added import", "glob")

    def test_impl_beside_an_identical_header_is_conserved(self):
        base = self.make_root(
            "base", IMPL_SIBLING_BASE, {"child.rs": IMPL_SIBLING_CHILD}
        )
        head = self.make_root(
            "head", IMPL_SIBLING_HEAD, {"child.rs": IMPL_SIBLING_CHILD_HEAD}
        )
        code, output = self.gate(
            base,
            head,
            {IMPL_MOVED: IMPL_MOVED_TO},
            {
                "additions": self.additions(base, head, moves=(IMPL_MOVED_TO,)),
                "changes": [],
            },
        )
        self.assertEqual(code, 0, output)

    def test_impl_beside_an_identical_impl_fails(self):
        same = """
impl Alpha {
    pub fn one(&self) -> u32 {
        1
    }
}
"""
        base = self.make_root(
            "base", IMPL_SIBLING_BASE, {"child.rs": IMPL_SIBLING_CHILD + same}
        )
        head = self.make_root(
            "head", IMPL_SIBLING_HEAD, {"child.rs": IMPL_SIBLING_CHILD_HEAD + same}
        )
        code, output = self.gate(
            base,
            head,
            {IMPL_MOVED: IMPL_MOVED_TO},
            {"additions": [], "changes": []},
        )
        self.assertFails((code, output), "duplicate item key", IMPL_MOVED_TO)


class NameTest(GateCase):
    """A name the moved body reads must mean the same thing in the destination.

    The gate compares items, so a body whose free names are not part of its
    tokens is the one thing a populated destination can change silently: the
    residents' names and the destination's own imports are in scope for the
    moved text. Each fixture binds one name the moved body reads to a different
    target in `child` than it had in the root.
    """

    MOVED_NAME = "fn:store::ladybug::uses_name"
    MOVED_NAME_TO = "fn:store::ladybug::child::uses_name"

    def shadow(self, resident, source, statements, children=None):
        item = (
            "fn uses_name() -> u32 {\n"
            + "".join(f"    {line}\n" for line in statements)
            + "}\n"
        )
        base_main = (
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            + source
            + "\n"
            + item
            + "\nmod child;\n"
        )
        base_child = "pub fn child_item() -> u32 {\n    0\n}\n\n" + resident
        head_child = base_child + "\n" + item
        base = self.make_root(
            "base", base_main, {"child.rs": base_child, **(children or {})}
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            + source
            + "\nmod child;\n",
            {"child.rs": head_child, **(children or {})},
        )
        delta = {
            "additions": self.additions(base, head, moves=(self.MOVED_NAME_TO,)),
            "changes": [],
        }
        return base, head, {self.MOVED_NAME: self.MOVED_NAME_TO}, delta

    def assert_shadowed(self, *needles):
        base, head, renames, delta = self.shadow(*self.case)
        code, output = self.gate(base, head, renames, delta)
        self.assertFails((code, output), "name shadowed", *needles)

    def test_a_destination_function_of_the_same_name_fails(self):
        self.case = (
            "fn limit() -> u32 {\n    1\n}\n",
            "fn limit() -> u32 {\n    2\n}\n",
            ["limit()"],
        )
        self.assert_shadowed("'limit'", "store::ladybug::child::limit")

    def test_a_destination_const_of_the_same_name_fails(self):
        self.case = (
            "const LIMIT: u32 = 1;\n",
            "const LIMIT: u32 = 2;\n",
            ["LIMIT"],
        )
        self.assert_shadowed("'LIMIT'", "store::ladybug::child::LIMIT")

    def test_a_destination_static_of_the_same_name_fails(self):
        self.case = (
            "static LIMIT: u32 = 1;\n",
            "static LIMIT: u32 = 2;\n",
            ["LIMIT"],
        )
        self.assert_shadowed("'LIMIT'", "store::ladybug::child::LIMIT")

    def test_a_destination_type_alias_of_the_same_name_fails(self):
        self.case = (
            "type Limit = u32;\n",
            "type Limit = u64;\n",
            ["let _value: Limit = 1;", "1"],
        )
        self.assert_shadowed("'Limit'", "store::ladybug::child::Limit")

    def test_a_destination_struct_of_the_same_name_fails(self):
        self.case = (
            "struct Limit {\n    value: u32,\n}\n",
            "struct Limit {\n    value: u64,\n}\n",
            ["let _value = Limit { value: 1 };", "1"],
        )
        self.assert_shadowed("'Limit'", "store::ladybug::child::Limit")

    def test_a_destination_enum_of_the_same_name_fails(self):
        self.case = (
            "enum Limit {\n    One,\n}\n",
            "enum Limit {\n    Two,\n}\n",
            ["let _value = Limit::One;", "1"],
        )
        self.assert_shadowed("'Limit'", "store::ladybug::child::Limit")

    def test_a_destination_import_of_the_same_name_fails(self):
        self.case = (
            "use core::cmp::max as limit;\n",
            "",
            ["limit(1, 2)"],
        )
        self.assert_shadowed("'limit'", "core::cmp::max")

    def test_a_name_a_destination_glob_adds_fails(self):
        other = "pub fn limit() -> u32 {\n    3\n}\n"
        self.case = (
            "use super::other::*;\n",
            "fn limit() -> u32 {\n    2\n}\n\nmod other;\n",
            ["limit()"],
            {"other.rs": other},
        )
        self.assert_shadowed("'limit'", "store::ladybug::other::limit")

    def test_a_declaration_in_an_inner_block_hides_no_read_outside_it(self):
        self.case = (
            "fn limit() -> u32 {\n    1\n}\n",
            "fn limit() -> u32 {\n    2\n}\n",
            ["{", "    fn limit() -> u32 {", "        9", "    }", "    limit();", "}", "limit()"],
        )
        self.assert_shadowed("'limit'", "store::ladybug::child::limit")

    def test_a_declaration_covers_its_whole_block(self):
        """An item is in scope for all of its block, before its declaration too."""
        base, head, renames, delta = self.shadow(
            "fn limit() -> u32 {\n    1\n}\n",
            "fn limit() -> u32 {\n    2\n}\n",
            ["{", "    limit();", "    fn limit() -> u32 {", "        9", "    }", "}", "0"],
        )
        code, output = self.gate(base, head, renames, delta)
        self.assertEqual(code, 0, output)

    PATTERN_FIELD = "struct Pair {\n    limit: u32,\n}\n"

    def test_a_field_name_in_a_let_pattern_binds_nothing(self):
        """`let Pair { limit: other }` binds `other`; `limit` is the field."""
        self.case = (
            "use super::Pair;\n\nfn limit() -> u32 {\n    1\n}\n",
            self.PATTERN_FIELD + "\nfn limit() -> u32 {\n    2\n}\n",
            [
                "let pair = Pair { limit: 0 };",
                "let Pair { limit: other } = pair;",
                "limit() + other",
            ],
        )
        self.assert_shadowed("'limit'", "store::ladybug::child::limit")

    def test_the_name_after_a_pattern_field_is_a_binding(self):
        base, head, renames, delta = self.shadow(
            "use super::Pair;\n\nconst other: u32 = 2;\n",
            self.PATTERN_FIELD + "\nconst other: u32 = 1;\n",
            [
                "let pair = Pair { limit: 0 };",
                "let Pair { limit: other } = pair;",
                "other",
            ],
        )
        code, output = self.gate(base, head, renames, delta)
        self.assertEqual(code, 0, output)

    def test_the_for_of_a_trait_impl_is_no_loop(self):
        """`impl Reader for Row { .. }` binds nothing from its body."""
        self.case = (
            "const LIMIT: u32 = 2;\n",
            "const LIMIT: u32 = 1;\n",
            [
                "struct Row;",
                "trait Reader {",
                "    fn read(&self) -> u32;",
                "}",
                "impl Reader for Row {",
                "    fn read(&self) -> u32 {",
                "        LIMIT",
                "    }",
                "}",
                "Row.read()",
            ],
        )
        self.assert_shadowed("'LIMIT'", "store::ladybug::child::LIMIT")

    def test_a_raw_const_pointer_declares_no_name(self):
        """`*const Limit` reads `Limit`; it declares no constant of that name."""
        self.case = (
            "type Limit = u64;\n",
            "type Limit = u32;\n",
            ["let _pointer: Option<*const Limit> = None;", "0"],
        )
        self.assert_shadowed("'Limit'", "store::ladybug::child::Limit")

    def test_a_constant_used_as_a_pattern_is_a_read(self):
        self.case = (
            "const LIMIT: u32 = 2;\n",
            "const LIMIT: u32 = 1;\n",
            ["if let LIMIT = 1 {", "    return 1;", "}", "0"],
        )
        self.assert_shadowed("'LIMIT'", "store::ladybug::child::LIMIT")

    def test_a_name_the_destination_does_not_bind_passes(self):
        """The rule refuses a different target, not a name that is only in the source."""
        base, head, renames, delta = self.shadow(
            "", "const LIMIT: u32 = 2;\n", ["LIMIT"]
        )
        code, output = self.gate(base, head, renames, delta)
        self.assertEqual(code, 0, output)
        self.assertIn("1 moved", output)

    def test_a_name_bound_to_a_moved_sibling_passes(self):
        """Two blocks that move together keep meaning the same thing to each other."""
        item = "fn uses_name() -> u32 {\n    LIMIT\n}\n"
        other = "const LIMIT: u32 = 2;\n"
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            + other
            + "\n"
            + item
            + "\nmod child;\n",
            {"child.rs": "pub fn child_item() -> u32 {\n    0\n}\n"},
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nmod child;\n",
            {
                "child.rs": "pub fn child_item() -> u32 {\n    0\n}\n\n"
                + other
                + "\n"
                + item
            },
        )
        renames = {
            self.MOVED_NAME: self.MOVED_NAME_TO,
            "const:store::ladybug::LIMIT": "const:store::ladybug::child::LIMIT",
        }
        delta = {
            "additions": self.additions(
                base,
                head,
                moves=(self.MOVED_NAME_TO, "const:store::ladybug::child::LIMIT"),
            ),
            "changes": [],
        }
        code, output = self.gate(base, head, renames, delta)
        self.assertEqual(code, 0, output)

    def trait_case(self, item):
        """The destination imports a trait of the same name that the source did not.

        The block's method call resolves through whichever trait is in scope, and
        the two traits are two targets: the root declares one, `other` the other.
        """
        other = "pub trait Counter {\n    fn bumps(&self) -> u32;\n}\n"
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub trait Counter {\n    fn bumps(&self) -> u32;\n}\n\n"
            + item
            + "\nmod child;\n\nmod other;\n",
            {"child.rs": "pub fn child_item() -> u32 {\n    0\n}\n", "other.rs": other},
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub trait Counter {\n    fn bumps(&self) -> u32;\n}\n\n"
            "mod child;\n\nmod other;\n",
            {
                "child.rs": "use super::other::Counter;\n\n"
                "pub fn child_item() -> u32 {\n    0\n}\n\n"
                + item,
                "other.rs": other,
            },
        )
        return base, head

    def test_a_trait_the_destination_imports_and_the_source_did_not_fails(self):
        item = "fn total(alpha: &Alpha) -> u32 {\n    alpha.bumps()\n}\n"
        base, head = self.trait_case(item)
        moved = "fn:store::ladybug::total"
        moved_to = "fn:store::ladybug::child::total"
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": [],
        }
        code, output = self.gate(base, head, {moved: moved_to}, delta)
        self.assertFails((code, output), "trait import", "Counter")

    def renamed_trait_case(self, imported):
        """The destination's own import binds the source module's trait by another name.

        A trait is in scope whatever name the import binds it as, `as _` included,
        so an import of the trait the source module already had changes nothing.
        The rule compares the import's target path with what the source module
        bound, not the name it was bound as. The import is resident, because a
        slice may not add one that renames: only a module's own lines may.
        """
        item = "fn total(alpha: &Alpha) -> u32 {\n    alpha.bumps()\n}\n"
        other = "pub trait Counter {\n    fn bumps(&self) -> u32;\n}\n"
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub trait Counter {\n    fn bumps(&self) -> u32;\n}\n\n"
            + item
            + "\nmod child;\n\nmod other;\n",
            {
                "child.rs": imported + "\n\npub fn child_item() -> u32 {\n    0\n}\n",
                "other.rs": other,
            },
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub trait Counter {\n    fn bumps(&self) -> u32;\n}\n\n"
            "mod child;\n\nmod other;\n",
            {
                "child.rs": imported
                + "\n\npub fn child_item() -> u32 {\n    0\n}\n\n"
                + item,
                "other.rs": other,
            },
        )
        moved = "fn:store::ladybug::total"
        moved_to = "fn:store::ladybug::child::total"
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": [],
        }
        return base, head, {moved: moved_to}, delta

    def test_a_trait_import_renamed_as_underscore_where_the_source_bound_it_passes(self):
        base, head, renames, delta = self.renamed_trait_case("use super::Counter as _;")
        code, output = self.gate(base, head, renames, delta)
        self.assertEqual(code, 0, output)

    def test_a_trait_import_renamed_to_another_name_where_the_source_bound_it_passes(self):
        base, head, renames, delta = self.renamed_trait_case(
            "use super::Counter as Weather;"
        )
        code, output = self.gate(base, head, renames, delta)
        self.assertEqual(code, 0, output)

    def test_a_trait_import_renamed_as_underscore_from_another_module_fails(self):
        base, head, renames, delta = self.renamed_trait_case(
            "use super::other::Counter as _;"
        )
        code, output = self.gate(base, head, renames, delta)
        self.assertFails((code, output), "trait import", "other::Counter")

    def test_a_harmless_trait_import_passes(self):
        """A body with no method call and no `?` cannot tell a trait is in scope."""
        base, head = self.trait_case("const HALF: u32 = 2;\n")
        moved = "const:store::ladybug::HALF"
        moved_to = "const:store::ladybug::child::HALF"
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": [],
        }
        code, output = self.gate(base, head, {moved: moved_to}, delta)
        self.assertEqual(code, 0, output)

    def test_a_trait_already_in_scope_where_the_block_was_passes(self):
        """An import of the trait the source module already bound changes nothing."""
        item = "fn total(alpha: &Alpha) -> u32 {\n    alpha.bumps()\n}\n"
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub trait Counter {\n    fn bumps(&self) -> u32;\n}\n\n"
            + item
            + "\nmod child;\n",
            {"child.rs": "pub fn child_item() -> u32 {\n    0\n}\n"},
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub trait Counter {\n    fn bumps(&self) -> u32;\n}\n\nmod child;\n",
            {
                "child.rs": "use super::Counter;\n\n"
                "pub fn child_item() -> u32 {\n    0\n}\n\n"
                + item
            },
        )
        moved = "fn:store::ladybug::total"
        moved_to = "fn:store::ladybug::child::total"
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": [],
        }
        code, output = self.gate(base, head, {moved: moved_to}, delta)
        self.assertEqual(code, 0, output)

    def write_case(self, extra):
        """A block calling a method moves beside `use std::io::Write;`."""
        item = "pub fn util(v: u32) -> String {\n    v.to_string()\n}\n"
        child = "use std::io::Write;\n\npub fn child_item() -> u32 {\n    0\n}\n"
        base = self.make_root(
            "base", "mod child;\n\n" + item + "\n" + extra, {"child.rs": child}
        )
        head = self.make_root(
            "head", "mod child;\n\n" + extra, {"child.rs": child + "\n" + item}
        )
        moved, moved_to = "fn:store::ladybug::util", "fn:store::ladybug::child::util"
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": [],
        }
        return base, head, moved, moved_to, delta

    def test_a_trait_import_whose_target_the_store_does_not_declare_is_refused(self):
        """A path the tree never declares is unknown, so the import is a trait."""
        base, head, moved, moved_to, delta = self.write_case("")
        code, output = self.gate(base, head, {moved: moved_to}, delta)
        self.assertFails((code, output), "trait import", "std::io::Write")

    def test_an_unrelated_item_of_the_imported_name_does_not_hide_a_trait(self):
        """`fn Write` is not `std::io::Write`; the import is still a trait import.

        Reading the leaf name alone let any store item of the same name switch
        the trait rule off, so a `fn Write` in the root silenced a genuinely
        different trait the destination imports.
        """
        base, head, moved, moved_to, delta = self.write_case(
            "\npub fn Write() -> u32 {\n    0\n}\n"
        )
        code, output = self.gate(base, head, {moved: moved_to}, delta)
        self.assertFails((code, output), "trait import", "std::io::Write")

    def test_a_macro_of_the_imported_name_does_not_hide_a_trait(self):
        """`macro_rules! Write` is a macro, never the trait `std::io::Write`."""
        base, head, moved, moved_to, delta = self.write_case(
            "\nmacro_rules! Write {\n    () => {};\n}\n"
        )
        code, output = self.gate(base, head, {moved: moved_to}, delta)
        self.assertFails((code, output), "trait import", "std::io::Write")

    def test_a_bitwise_or_does_not_hide_a_read(self):
        """`(v & 0xFF) | MASK` is an operator, not a closure's parameter list."""
        child = "pub const MASK: u32 = 2;\n\npub fn child_item() -> u32 {\n    0\n}\n"
        item = "pub fn masked(v: u32) -> u32 {\n    (v & 0xFF) | MASK\n}\n"
        base = self.make_root(
            "base", "mod child;\n\npub const MASK: u32 = 1;\n\n" + item, {"child.rs": child}
        )
        head = self.make_root(
            "head",
            "mod child;\n\npub const MASK: u32 = 1;\n",
            {"child.rs": child + "\n" + item},
        )
        moved, moved_to = "fn:store::ladybug::masked", "fn:store::ladybug::child::masked"
        code, output = self.gate(
            base,
            head,
            {moved: moved_to},
            {"additions": self.additions(base, head, moves=(moved_to,)), "changes": []},
        )
        self.assertFails((code, output), "name shadowed", "'MASK'", "child::MASK")

    def test_an_impl_method_does_not_shadow_a_free_read(self):
        """`impl Speed { fn limit }` names a method, not the free `limit()` it calls."""
        child = (
            "use super::Speed;\n\npub fn limit() -> u32 {\n    100\n}\n\n"
            "pub fn child_item() -> u32 {\n    0\n}\n"
        )
        item = "impl Speed {\n    pub fn limit(&self) -> u32 {\n        limit() + 1\n    }\n}\n"
        root = "mod child;\n\npub fn limit() -> u32 {\n    1\n}\n\npub struct Speed;\n"
        base = self.make_root("base", root + "\n" + item, {"child.rs": child})
        head = self.make_root("head", root, {"child.rs": child + "\n" + item})
        moved = "impl:store::ladybug::Speed::limit"
        moved_to = "impl:store::ladybug::child::Speed::limit"
        code, output = self.gate(
            base,
            head,
            {moved: moved_to},
            {"additions": self.additions(base, head, moves=(moved_to,)), "changes": []},
        )
        self.assertFails((code, output), "name shadowed", "'limit'", "child::limit")

    def test_a_destination_glob_the_gate_cannot_read_is_refused(self):
        """`use proptest::prelude::*;` may bring the name in; nothing read says it does not."""
        child = "use proptest::prelude::*;\n\npub fn child_item() -> u32 {\n    0\n}\n"
        item = "pub fn read() -> u32 {\n    limit()\n}\n"
        root = "mod child;\n\npub fn limit() -> u32 {\n    1\n}\n"
        base = self.make_root("base", root + "\n" + item, {"child.rs": child})
        head = self.make_root("head", root, {"child.rs": child + "\n" + item})
        moved, moved_to = "fn:store::ladybug::read", "fn:store::ladybug::child::read"
        code, output = self.gate(
            base,
            head,
            {moved: moved_to},
            {"additions": self.additions(base, head, moves=(moved_to,)), "changes": []},
        )
        self.assertFails(
            (code, output), "name shadowed", "'limit'", "proptest::prelude"
        )


class MovedBindingTest(GateCase):
    """A binding the move itself carries in is compared like a resident one.

    A name the destination binds only because the move put it there is the
    binding the moved body reads at head, so excluding the moved items from the
    destination's names read the block as if nothing bound the name at all.
    """

    def test_a_binding_the_move_brings_in_is_compared(self):
        """A moved `fn limit` beside a moved body that calls `limit()` is a rebind."""
        child = "pub fn child_item() -> u32 {\n    0\n}\n"
        area = "pub fn limit() -> u32 {\n    2\n}\n\npub fn area_item() -> u32 {\n    0\n}\n"
        body = "pub fn read() -> u32 {\n    limit()\n}\n"
        root = (
            "mod area;\nmod child;\n\npub fn limit() -> u32 {\n    1\n}\n\n" + body
        )
        base = self.make_root("base", root, {"area.rs": area, "child.rs": child})
        head = self.make_root(
            "head",
            "mod area;\nmod child;\n\npub fn limit() -> u32 {\n    1\n}\n",
            {
                "area.rs": "pub fn area_item() -> u32 {\n    0\n}\n",
                "child.rs": child + "\npub fn limit() -> u32 {\n    2\n}\n\n" + body,
            },
        )
        moves = ["fn:store::ladybug::read", "fn:store::ladybug::area::limit"]
        renames = self.renames(base, head, moves)
        delta = {
            "additions": self.additions(base, head, moves=tuple(renames.values())),
            "changes": [],
        }
        code, output = self.gate(base, head, renames, delta)
        self.assertFails((code, output), "name shadowed", "'limit'", "child::limit")

    def test_a_resident_binding_of_the_name_fails_the_same_way(self):
        """The same fixture with `fn limit` already there: refused, for the same reason."""
        child = (
            "pub fn limit() -> u32 {\n    2\n}\n\npub fn child_item() -> u32 {\n    0\n}\n"
        )
        body = "pub fn read() -> u32 {\n    limit()\n}\n"
        root = "mod child;\n\npub fn limit() -> u32 {\n    1\n}\n\n" + body
        base = self.make_root("base", root, {"child.rs": child})
        head = self.make_root(
            "head", "mod child;\n\npub fn limit() -> u32 {\n    1\n}\n", {"child.rs": child + "\n" + body}
        )
        moved, moved_to = "fn:store::ladybug::read", "fn:store::ladybug::child::read"
        code, output = self.gate(
            base,
            head,
            {moved: moved_to},
            {"additions": self.additions(base, head, moves=(moved_to,)), "changes": []},
        )
        self.assertFails((code, output), "name shadowed", "'limit'")

    def test_a_moved_import_that_repoints_fails(self):
        """`use super::helper;` read from `area::deep` names `area::helper`."""
        base, head, renames, delta = self.repointing_import(
            "use super::helper;\n"
        )
        code, output = self.gate(base, head, renames, delta)
        self.assertFails((code, output), "name shadowed", "store::ladybug::area::helper")

    def repointing_import(self, line):
        child = "pub fn child_item() -> u32 {\n    0\n}\n"
        area = (
            "pub mod deep;\n\npub fn area_item() -> u32 {\n    0\n}\n\n"
            "pub fn helper() -> u32 {\n    2\n}\n"
        )
        root = "mod area;\nmod child;\nmod other;\n\npub fn helper() -> u32 {\n    1\n}\n"
        base = self.make_root(
            "base",
            root,
            {
                "area.rs": area,
                "area/deep.rs": "pub fn deep_item() -> u32 {\n    0\n}\n",
                "child.rs": child,
                "other.rs": line + "\npub fn other_item() -> u32 {\n    0\n}\n",
            },
        )
        head = self.make_root(
            "head",
            root,
            {
                "area.rs": area,
                "area/deep.rs": "pub fn deep_item() -> u32 {\n    0\n}\n\n" + line,
                "child.rs": child,
                "other.rs": "pub fn other_item() -> u32 {\n    0\n}\n",
            },
        )
        moved = "use:store::ladybug::other::import#1"
        moved_to = "use:store::ladybug::area::deep::import#1"
        renames = {moved: moved_to}
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": self.changes(
                base, head, renames, "the import lands in another module"
            ),
        }
        return base, head, renames, delta

    def test_a_moved_braced_import_keeps_its_head(self):
        """`use super::{helper};` is not the bare name `helper` read in its own module."""
        base, head, renames, delta = self.repointing_import(
            "use super::{helper};\n"
        )
        code, output = self.gate(base, head, renames, delta)
        self.assertFails((code, output), "name shadowed", "store::ladybug::area::helper")


class CollisionTest(GateCase):
    """Two current items may not claim one name or one method in one module."""

    TRAIT_IMPL = """\
impl Counter for Alpha {
    fn one(&self) -> u32 {
        1
    }
}
"""

    RESIDENT_TRAIT_IMPL = """\
impl Counter for Alpha {
    fn two(&self) -> u32 {
        2
    }
}
"""

    OTHER_TRAIT_IMPL = """\
impl Other for Alpha {
    fn three(&self) -> u32 {
        3
    }
}
"""

    TRAITS = """\
pub trait Counter {
    fn one(&self) -> u32;
    fn two(&self) -> u32;
}

pub trait Other {
    fn three(&self) -> u32;
}
"""

    TRAIT_MOVED = "impl:store::ladybug::Counter for Alpha::one"
    TRAIT_MOVED_TO = "impl:store::ladybug::child::Counter for Alpha::one"

    def trait_impl_case(self, resident):
        """Two blocks of one trait and one type land in one module.

        A trait may be implemented for a type once in a crate, so the method
        lists of two such blocks cannot make them one block; only the type and
        the trait decide, and the gate refuses the pair however the methods are
        split. The methods here are disjoint, which is the shape the inherent
        rule accepts.
        """
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            + self.TRAITS
            + "\n"
            + self.TRAIT_IMPL
            + "\nmod child;\n",
            {
                "child.rs": "use super::Alpha;\nuse super::Counter;\nuse super::Other;\n\n"
                "pub fn child_item() -> u32 {\n    0\n}\n\n"
                + resident
            },
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            + self.TRAITS
            + "\nmod child;\n",
            {
                "child.rs": "use super::Alpha;\nuse super::Counter;\nuse super::Other;\n\n"
                "pub fn child_item() -> u32 {\n    0\n}\n\n"
                + resident
                + "\n"
                + self.TRAIT_IMPL
            },
        )
        delta = {
            "additions": self.additions(base, head, moves=(self.TRAIT_MOVED_TO,)),
            "changes": [],
        }
        return base, head, delta

    def test_a_second_trait_impl_of_one_type_in_one_module_fails(self):
        base, head, delta = self.trait_impl_case(self.RESIDENT_TRAIT_IMPL)
        code, output = self.gate(base, head, {self.TRAIT_MOVED: self.TRAIT_MOVED_TO}, delta)
        self.assertFails((code, output), "impl collision", "Counter", "Alpha")

    def test_a_moved_item_beside_a_resident_item_of_one_name_fails(self):
        """Two names in the value namespace are one name, however they are written."""
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "fn limit() -> u32 {\n    1\n}\n\nmod child;\n",
            {"child.rs": "pub const limit: u32 = 2;\n"},
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nmod child;\n",
            {
                "child.rs": "pub const limit: u32 = 2;\n\n"
                "fn limit() -> u32 {\n    1\n}\n"
            },
        )
        moved = "fn:store::ladybug::limit"
        moved_to = "fn:store::ladybug::child::limit"
        code, output = self.gate(
            base,
            head,
            {moved: moved_to},
            {
                "additions": self.additions(base, head, moves=(moved_to,)),
                "changes": [],
            },
        )
        self.assertFails((code, output), "name collision", "limit")

    def test_a_trait_impl_beside_an_impl_of_another_trait_passes(self):
        base, head, delta = self.trait_impl_case(self.OTHER_TRAIT_IMPL)
        code, output = self.gate(base, head, {self.TRAIT_MOVED: self.TRAIT_MOVED_TO}, delta)
        self.assertEqual(code, 0, output)

    def test_an_impl_beside_a_resident_impl_with_an_overlapping_method_fails(self):
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "impl Alpha {\n    pub fn one(&self) -> u32 {\n        1\n    }\n}\n\n"
            "mod child;\n",
            {
                "child.rs": "use super::Alpha;\n\n"
                "pub fn child_item() -> u32 {\n    0\n}\n\n"
                "impl Alpha {\n    pub fn one(&self) -> u32 {\n        1\n    }\n\n"
                "    pub fn two(&self) -> u32 {\n        2\n    }\n}\n"
            },
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nmod child;\n",
            {
                "child.rs": "use super::Alpha;\n\n"
                "pub fn child_item() -> u32 {\n    0\n}\n\n"
                "impl Alpha {\n    pub fn one(&self) -> u32 {\n        1\n    }\n\n"
                "    pub fn two(&self) -> u32 {\n        2\n    }\n}\n\n"
                "impl Alpha {\n    pub fn one(&self) -> u32 {\n        1\n    }\n}\n"
            },
        )
        code, output = self.gate(
            base,
            head,
            {IMPL_MOVED: IMPL_MOVED_TO},
            {
                "additions": self.additions(base, head, moves=(IMPL_MOVED_TO,)),
                "changes": [],
            },
        )
        self.assertFails((code, output), "impl collision", "one", IMPL_MOVED_TO)

    def test_an_impl_beside_a_resident_impl_with_other_methods_passes(self):
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "impl Alpha {\n    pub fn one(&self) -> u32 {\n        1\n    }\n}\n\n"
            "mod child;\n",
            {
                "child.rs": "use super::Alpha;\n\n"
                "impl Alpha {\n    pub fn two(&self) -> u32 {\n        2\n    }\n}\n"
            },
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nmod child;\n",
            {
                "child.rs": "use super::Alpha;\n\n"
                "impl Alpha {\n    pub fn two(&self) -> u32 {\n        2\n    }\n}\n\n"
                "impl Alpha {\n    pub fn one(&self) -> u32 {\n        1\n    }\n}\n"
            },
        )
        code, output = self.gate(
            base,
            head,
            {IMPL_MOVED: IMPL_MOVED_TO},
            {
                "additions": self.additions(base, head, moves=(IMPL_MOVED_TO,)),
                "changes": [],
            },
        )
        self.assertEqual(code, 0, output)

    def test_an_added_import_that_collides_with_a_resident_name_fails(self):
        item = "pub fn moved_fn() -> u32 {\n    7\n}\n"
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub fn helper() -> u32 {\n    1\n}\n\n"
            + item
            + "\nmod child;\n",
            {"child.rs": "pub fn helper() -> u32 {\n    0\n}\n"},
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub fn helper() -> u32 {\n    1\n}\n\nmod child;\n",
            {
                "child.rs": "use super::helper;\n\n"
                "pub fn helper() -> u32 {\n    0\n}\n\n"
                + item
            },
        )
        moved = "fn:store::ladybug::moved_fn"
        moved_to = "fn:store::ladybug::child::moved_fn"
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": [],
        }
        code, output = self.gate(base, head, {moved: moved_to}, delta)
        self.assertFails((code, output), "name collision", "helper")

    def test_two_imports_of_one_name_in_one_module_fail(self):
        item = "pub fn moved_fn() -> u32 {\n    7\n}\n"
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub fn helper() -> u32 {\n    1\n}\n\n"
            + item
            + "\nmod child;\n\nmod other;\n",
            {
                "child.rs": "use crate::other::helper;\n",
                "other.rs": "pub fn helper() -> u32 {\n    0\n}\n",
            },
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub fn helper() -> u32 {\n    1\n}\n\nmod child;\n\nmod other;\n",
            {
                "child.rs": "use crate::other::helper;\nuse super::helper;\n\n" + item,
                "other.rs": "pub fn helper() -> u32 {\n    0\n}\n",
            },
        )
        moved = "fn:store::ladybug::moved_fn"
        moved_to = "fn:store::ladybug::child::moved_fn"
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": [],
        }
        code, output = self.gate(base, head, {moved: moved_to}, delta)
        self.assertFails((code, output), "name collision", "both import helper")

    def test_two_moved_items_of_one_name_in_one_destination_fail(self):
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub struct Dup {\n    pub count: u32,\n}\n\n"
            "mod child;\n\nmod other;\n",
            {
                "child.rs": "pub fn child_item() -> u32 {\n    0\n}\n",
                "other.rs": "pub type Dup = u32;\n",
            },
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "mod child;\n\nmod other;\n",
            {
                "child.rs": "pub fn child_item() -> u32 {\n    0\n}\n\n"
                "pub struct Dup {\n    pub count: u32,\n}\n\n"
                "pub type Dup = u32;\n",
                "other.rs": "",
            },
        )
        renames = {
            "struct:store::ladybug::Dup": "struct:store::ladybug::child::Dup",
            "type:store::ladybug::other::Dup": "type:store::ladybug::child::Dup",
        }
        delta = {
            "additions": self.additions(
                base,
                head,
                moves=(
                    "struct:store::ladybug::child::Dup",
                    "type:store::ladybug::child::Dup",
                ),
            ),
            "changes": [],
        }
        code, output = self.gate(base, head, renames, delta)
        self.assertFails((code, output), "name collision", "Dup")

    # -- two moved items, one name ----------------------------------------
    # `use` items bind no name of their own in the scanned tree, so a moved
    # import claims nothing unless the collision rule reads what it binds.
    def test_two_moved_imports_of_one_name_in_one_destination_fail(self):
        """`use std::fmt::Debug;` twice over in one module is E0252."""
        body = "pub fn area_item() -> u32 {\n    0\n}\n"
        base = self.make_root(
            "base",
            "mod area;\nmod child;\nmod other;\n",
            {
                "area.rs": "use std::fmt::Debug;\n\n" + body,
                "child.rs": "pub fn child_item() -> u32 {\n    0\n}\n",
                "other.rs": "use std::fmt::Write as Debug;\n\n"
                "pub fn other_item() -> u32 {\n    0\n}\n",
            },
        )
        head = self.make_root(
            "head",
            "mod area;\nmod child;\nmod other;\n",
            {
                "area.rs": body,
                "child.rs": "use std::fmt::Debug;\n\nuse std::fmt::Write as Debug;\n\n"
                "pub fn child_item() -> u32 {\n    0\n}\n",
                "other.rs": "pub fn other_item() -> u32 {\n    0\n}\n",
            },
        )
        renames = {
            "use:store::ladybug::area::import#1": "use:store::ladybug::child::import#1",
            "use:store::ladybug::other::import#1": "use:store::ladybug::child::import#2",
        }
        code, output = self.gate(
            base, head, renames, {"additions": [], "changes": [], "removals": []}
        )
        self.assertFails((code, output), "name collision", "Debug")

    def test_a_moved_import_beside_a_moved_function_of_that_name_fails(self):
        """An import and a declaration of one name in one module is E0255, moved or not."""
        base = self.make_root(
            "base",
            "mod area;\nmod child;\n\npub fn helper() -> u32 {\n    1\n}\n",
            {
                "area.rs": "use super::helper;\n\npub fn area_item() -> u32 {\n    0\n}\n",
                "child.rs": "pub fn child_item() -> u32 {\n    0\n}\n",
            },
        )
        head = self.make_root(
            "head",
            "mod area;\nmod child;\n",
            {
                "area.rs": "pub fn area_item() -> u32 {\n    0\n}\n",
                "child.rs": "use super::helper;\n\npub fn child_item() -> u32 {\n    0\n}\n\n"
                "pub fn helper() -> u32 {\n    1\n}\n",
            },
        )
        renames = {
            "fn:store::ladybug::helper": "fn:store::ladybug::child::helper",
            "use:store::ladybug::area::import#1": "use:store::ladybug::child::import#1",
        }
        code, output = self.gate(
            base, head, renames, {"additions": [], "changes": [], "removals": []}
        )
        self.assertFails((code, output), "name collision", "helper")

    # -- a struct's namespaces --------------------------------------------
    # A unit or tuple struct also declares its constructor, which is a value.
    def struct_case(self, resident):
        root = "mod child;\n\npub fn Limit() -> u32 {\n    0\n}\n"
        child = resident + "\npub fn child_item() -> u32 {\n    0\n}\n"
        base = self.make_root("base", root, {"child.rs": child})
        head = self.make_root(
            "head",
            "mod child;\n",
            {"child.rs": child + "\npub fn Limit() -> u32 {\n    0\n}\n"},
        )
        moved, moved_to = "fn:store::ladybug::Limit", "fn:store::ladybug::child::Limit"
        delta = {
            "additions": self.additions(base, head, moves=(moved_to,)),
            "changes": [],
        }
        return self.gate(base, head, {moved: moved_to}, delta)

    def test_a_moved_item_beside_a_resident_unit_struct_of_one_name_fails(self):
        """`struct Limit;` declares the value `Limit` too, so `fn Limit` clashes."""
        code, output = self.struct_case("pub struct Limit;\n")
        self.assertFails((code, output), "name collision", "Limit")

    def test_a_moved_item_beside_a_resident_tuple_struct_of_one_name_fails(self):
        """`struct Limit(u32);` declares a constructor function of that name."""
        code, output = self.struct_case("pub struct Limit(pub u32);\n")
        self.assertFails((code, output), "name collision", "Limit")

    def test_a_moved_item_beside_a_resident_braced_struct_passes(self):
        """A braced struct names a type and nothing else, so the two coexist."""
        code, output = self.struct_case("pub struct Limit {\n    pub count: u32,\n}\n")
        self.assertEqual(code, 0, output)


class MacroCallTest(GateCase):
    """A macro call's key is decided by the calls beside it, so a move may shift it."""

    def additions(self, base, head, moves=()):
        """A renumbered call is not an addition: only the tail of its key changed."""
        return [
            entry
            for entry in super().additions(base, head, moves=moves)
            if not entry["key"].startswith("macro_call:")
        ]

    def test_moving_a_second_call_into_a_module_passes(self):
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nm!(moved_call);\n\nmod child;\n",
            {"child.rs": "pub fn child_item() -> u32 {\n    0\n}\n\nm!(resident_call);\n"},
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nmod child;\n",
            {
                "child.rs": "pub fn child_item() -> u32 {\n    0\n}\n\nm!(resident_call);\n"
                "\nm!(moved_call);\n"
            },
        )
        moved = "macro_call:store::ladybug::m!"
        delta = {
            "additions": self.additions(
                base, head, moves=tuple(self.renames(base, head, [moved]).values())
            ),
            "changes": [],
        }
        code, output = self.gate(
            base, head, self.renames(base, head, [moved]), delta
        )
        self.assertEqual(code, 0, output)

    def test_a_changed_call_beside_a_new_one_fails(self):
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nm!(moved_call);\n\nmod child;\n",
            {"child.rs": "pub fn child_item() -> u32 {\n    0\n}\n\nm!(resident_call);\n"},
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nmod child;\n",
            {
                "child.rs": "pub fn child_item() -> u32 {\n    0\n}\n\n"
                "m!(resident_edited);\n\nm!(moved_call);\n"
            },
        )
        moved = "macro_call:store::ladybug::m!"
        renames = self.renames(base, head, [moved])
        code, output = self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=tuple(renames.values())),
                "changes": [],
            },
        )
        self.assertFails((code, output), "missing item", "macro_call:store::ladybug::child::m!")

    def test_a_renumbered_call_that_stays_put_is_not_a_move(self):
        """The M2a shape: a call keeps its module and only its key tail changes."""
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "m!(first_call);\n\nm!(second_call);\n\nmod child;\n",
            {"child.rs": "pub fn child_item() -> u32 {\n    0\n}\n"},
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nm!(first_call);\n\nmod child;\n",
            {
                "child.rs": "pub fn child_item() -> u32 {\n    0\n}\n\n"
                "m!(second_call);\n"
            },
        )
        moves = [
            key
            for key in self.inventory(base)
            if key.startswith("macro_call:store::ladybug::m!")
        ]
        self.assertEqual(len(moves), 2)
        renames = self.renames(base, head, moves)
        # The call that stays in the root is in the move-map with its module
        # unchanged: its key lost the discriminator its neighbour carried.
        self.assertIn("macro_call:store::ladybug::m!", renames.values())
        code, output = self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=tuple(renames.values())),
                "changes": [],
            },
        )
        self.assertEqual(code, 0, output)


class RenameTest(GateCase):
    """A move-map entry has to move the item, whatever its kind."""

    def test_an_in_place_rename_of_a_private_item_is_refused(self):
        item = "fn helper() -> u32 {\n    1\n}\n"
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n" + item,
            None,
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "fn helper_two() -> u32 {\n    1\n}\n",
            None,
        )
        renames = {
            "fn:store::ladybug::helper": "fn:store::ladybug::helper_two",
        }
        code, output = self.gate(base, head, renames, {"additions": [], "changes": []})
        self.assertFails(
            (code, output),
            "in place",
            "fn:store::ladybug::helper",
            "fn:store::ladybug::helper_two",
        )


class OrderTest(GateCase):
    """A `macro_rules!` is scoped to the text after it in its own file."""

    MACRO = "macro_rules! twice {\n    ($x:expr) => {\n        $x * 2\n    };\n}\n"
    USER = "pub fn uses() -> u32 {\n    twice!(1)\n}\n"
    KEYS = {
        "macro_rules:store::ladybug::twice": "macro_rules:store::ladybug::child::twice",
        "fn:store::ladybug::uses": "fn:store::ladybug::child::uses",
    }

    def order_case(self, child):
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            + self.MACRO
            + "\n"
            + self.USER,
            None,
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nmod child;\n",
            {"child.rs": child},
        )
        delta = {
            "additions": self.additions(
                base, head, moves=tuple(self.KEYS.values())
            ),
            "changes": [],
        }
        return base, head, delta

    def test_a_definition_that_lands_after_its_user_fails(self):
        base, head, delta = self.order_case(self.USER + "\n" + self.MACRO)
        code, output = self.gate(base, head, self.KEYS, delta)
        self.assertFails((code, output), "macro ordering", "twice", "uses")

    def test_a_definition_that_lands_before_its_user_passes(self):
        base, head, delta = self.order_case(self.MACRO + "\n" + self.USER)
        code, output = self.gate(base, head, self.KEYS, delta)
        self.assertEqual(code, 0, output)


class QualifiedTest(GateCase):
    """A `super::` head names another module once the block moves down a level.

    `super` is read relative to the module the path is written in, so one text
    names two targets after a move. The gate resolves the head against the
    source module's parent at base and the destination's parent at head, through
    as many `super`s as the path writes and for a `use` item as well as a call.
    A head whose parent is outside the tree the gate can read is refused rather
    than assumed equal, because nothing it holds is in the inventory.
    """

    TOP = """\
pub struct Top {
    pub count: u32,
}

impl Top {
    pub fn n() -> u32 {
        1
    }
}
"""

    ITEM = """\
fn reads_parent() -> u32 {
    super::Top::n()
}
"""

    GRAND_ITEM = """\
fn reads_parent() -> u32 {
    super::super::Top::n()
}
"""

    CHILD_ITEM = """\
pub fn child_item() -> u32 {
    0
}
"""

    OTHER_ITEM = """\
pub fn other_item() -> u32 {
    0
}
"""

    MOVED = "fn:store::ladybug::reads_parent"
    MOVED_TO = "fn:store::ladybug::child::reads_parent"
    CHILD_MOVED = "fn:store::ladybug::child::reads_parent"
    OTHER_MOVED_TO = "fn:store::ladybug::other::reads_parent"

    def move(self, base, head, renames, moves):
        delta = {
            "additions": self.additions(base, head, moves=tuple(moves)),
            "changes": [],
        }
        return self.gate(base, head, renames, delta)

    def test_a_read_through_super_that_lands_beside_the_parents_own_name_fails(self):
        """`super::Top` is `store::Top` where the block was and the root's here."""
        base = self.make_root(
            "base",
            self.TOP + "\n" + self.ITEM + "\nmod child;\n",
            {"child.rs": self.CHILD_ITEM},
        )
        head = self.make_root(
            "head",
            self.TOP + "\nmod child;\n",
            {"child.rs": self.CHILD_ITEM + "\n" + self.ITEM},
        )
        code, output = self.move(base, head, {self.MOVED: self.MOVED_TO}, (self.MOVED_TO,))
        self.assertFails((code, output), "name shadowed", "super::Top", "store::ladybug::Top")

    def test_a_read_through_super_that_keeps_its_target_passes(self):
        """Two children of one root share their `super`, so the target stays put."""
        base = self.make_root(
            "base",
            self.TOP + "\nmod child;\n\nmod other;\n",
            {"child.rs": self.CHILD_ITEM + "\n" + self.ITEM, "other.rs": self.OTHER_ITEM},
        )
        head = self.make_root(
            "head",
            self.TOP + "\nmod child;\n\nmod other;\n",
            {"child.rs": self.CHILD_ITEM, "other.rs": self.OTHER_ITEM + "\n" + self.ITEM},
        )
        code, output = self.move(
            base,
            head,
            {self.CHILD_MOVED: self.OTHER_MOVED_TO},
            (self.OTHER_MOVED_TO,),
        )
        self.assertEqual(code, 0, output)
        self.assertIn("1 moved", output)

    def test_a_read_through_two_supers_that_lands_under_another_parent_fails(self):
        """A chain is resolved segment by segment, and `store` is not in the tree."""
        base = self.make_root(
            "base",
            self.TOP + "\nmod child;\n",
            {
                "child.rs": "mod grand;\n\n" + self.CHILD_ITEM,
                "child/grand.rs": self.GRAND_ITEM,
            },
        )
        head = self.make_root(
            "head",
            self.TOP + "\nmod child;\n",
            {
                "child.rs": "mod grand;\n\n" + self.CHILD_ITEM + "\n" + self.GRAND_ITEM,
                "child/grand.rs": "",
            },
        )
        moved = "fn:store::ladybug::child::grand::reads_parent"
        moved_to = "fn:store::ladybug::child::reads_parent"
        code, output = self.move(base, head, {moved: moved_to}, (moved_to,))
        self.assertFails((code, output), "name shadowed", "super::super::Top")

    def test_a_moved_import_whose_head_changes_target_fails(self):
        """A `use` item carries a head too, and it lands one level higher."""
        base = self.make_root(
            "base",
            self.TOP + "\nmod child;\n",
            {
                "child.rs": "mod grand;\n\n" + self.CHILD_ITEM,
                "child/grand.rs": "use super::super::Top;\n\npub fn grand_item() -> u32 {\n    0\n}\n",
            },
        )
        head = self.make_root(
            "head",
            self.TOP + "\nmod child;\n",
            {
                "child.rs": "mod grand;\n\nuse super::super::Top;\n\n" + self.CHILD_ITEM,
                "child/grand.rs": "pub fn grand_item() -> u32 {\n    0\n}\n",
            },
        )
        moved = "use:store::ladybug::child::grand::import#1"
        moved_to = "use:store::ladybug::child::import#1"
        code, output = self.move(base, head, {moved: moved_to}, (moved_to,))
        self.assertFails((code, output), "name shadowed", "super::super::Top")

    def test_a_moved_glob_that_names_another_module_fails(self):
        """The glob a module writes brings in the names of one module, not two."""
        base = self.make_root(
            "base",
            self.TOP + "\nuse super::*;\n\nmod child;\n",
            {"child.rs": self.CHILD_ITEM},
        )
        head = self.make_root(
            "head",
            self.TOP + "\nmod child;\n",
            {"child.rs": "use super::*;\n\n" + self.CHILD_ITEM},
        )
        moved = "use:store::ladybug::import#1"
        moved_to = "use:store::ladybug::child::import#1"
        code, output = self.move(base, head, {moved: moved_to}, (moved_to,))
        self.assertFails((code, output), "import target", "store::ladybug::child")

    def test_a_moved_import_whose_head_keeps_its_target_passes(self):
        """Two children import the root's name: both write `super` and both mean it."""
        base = self.make_root(
            "base",
            self.TOP + "\nmod child;\n\nmod other;\n",
            {
                "child.rs": "use super::Top;\n\n" + self.CHILD_ITEM,
                "other.rs": self.OTHER_ITEM,
            },
        )
        head = self.make_root(
            "head",
            self.TOP + "\nmod child;\n\nmod other;\n",
            {
                "child.rs": self.CHILD_ITEM,
                "other.rs": "use super::Top;\n\n" + self.OTHER_ITEM,
            },
        )
        moved = "use:store::ladybug::child::import#1"
        moved_to = "use:store::ladybug::other::import#1"
        code, output = self.move(base, head, {moved: moved_to}, (moved_to,))
        self.assertEqual(code, 0, output)


class ResidentImportTest(GateCase):
    """A moved item may not take a name the destination's own import binds.

    `use super::row_flag_true;` in an area file and a `fn row_flag_true` that
    moves in beside it are one name bound twice, which no compiler accepts. The
    move is legitimate only with the redundant import's removal recorded, and
    that removal renumbers every later `use` in the file, so the ordinals a
    resident keeps have to be read past.
    """

    ROOT = """\
pub struct Alpha {
    pub count: u32,
}

fn row_flag_true(value: u32) -> bool {
    value == 1
}

mod child;
"""

    HEAD_ROOT = """\
pub struct Alpha {
    pub count: u32,
}

mod child;
"""

    CHILD = """\
use super::row_flag_true;
use std::fmt;

pub fn child_item() -> u32 {
    0
}
"""

    # The redundant import is gone and the resident `use std::fmt;` moves from
    # `import#2` to `import#1`; its text is untouched.
    CHILD_WITHOUT_IMPORT = """\
use std::fmt;

pub fn child_item() -> u32 {
    0
}

fn row_flag_true(value: u32) -> bool {
    value == 1
}
"""

    CHILD_WITH_IMPORT = """\
use super::row_flag_true;
use std::fmt;

pub fn child_item() -> u32 {
    0
}

fn row_flag_true(value: u32) -> bool {
    value == 1
}
"""

    # `use std::fmt;` removed instead: it is not an import of the moved item.
    CHILD_LOSING_FMT = """\
use super::row_flag_true;

pub fn child_item() -> u32 {
    0
}

fn row_flag_true(value: u32) -> bool {
    value == 1
}
"""

    OTHER_ITEM = """\
pub fn other_item() -> u32 {
    0
}
"""

    MOVED = "fn:store::ladybug::row_flag_true"
    MOVED_TO = "fn:store::ladybug::child::row_flag_true"
    REDUNDANT = "use:store::ladybug::child::import#1"
    FMT = "use:store::ladybug::child::import#2"

    def removal(self, base, key, reason="the destination's import of it is redundant"):
        return {
            "key": key,
            "from_hash": self.inventory(base)[key]["hash"],
            "reason": reason,
        }

    def case(self, head_child, removals=()):
        base = self.make_root("base", self.ROOT, {"child.rs": self.CHILD})
        head = self.make_root("head", self.HEAD_ROOT, {"child.rs": head_child})
        delta = {
            "additions": self.additions(base, head, moves=(self.MOVED_TO,)),
            "changes": [],
        }
        if removals:
            delta["removals"] = [self.removal(base, key) for key in removals]
        return base, head, delta

    def test_a_moved_item_whose_name_a_resident_import_binds_fails(self):
        base, head, delta = self.case(self.CHILD_WITH_IMPORT)
        code, output = self.gate(base, head, {self.MOVED: self.MOVED_TO}, delta)
        self.assertFails(
            (code, output), "name collision", self.MOVED_TO, "row_flag_true", self.REDUNDANT
        )

    def test_the_removal_of_the_redundant_import_lets_the_move_through(self):
        base, head, delta = self.case(self.CHILD_WITHOUT_IMPORT, (self.REDUNDANT,))
        code, output = self.gate(base, head, {self.MOVED: self.MOVED_TO}, delta)
        self.assertEqual(code, 0, output)
        self.assertIn("1 moved", output)

    def test_the_uses_after_a_redundant_import_removal_keep_their_text(self):
        """`use std::fmt;` is `import#2` at base and `import#1` at head, unchanged."""
        base, head, delta = self.case(self.CHILD_WITHOUT_IMPORT, (self.REDUNDANT,))
        code, output = self.gate(base, head, {self.MOVED: self.MOVED_TO}, delta)
        self.assertEqual(code, 0, output)
        self.assertNotIn("renumbered item", output)
        self.assertNotIn("changed item", output)

    def test_a_removal_of_an_import_the_move_does_not_make_redundant_fails(self):
        base, head, delta = self.case(self.CHILD_LOSING_FMT, (self.FMT,))
        code, output = self.gate(base, head, {self.MOVED: self.MOVED_TO}, delta)
        self.assertFails((code, output), self.FMT, "not test-only")

    def test_a_use_a_moved_item_does_not_explain_is_still_refused_in_production(self):
        """The same removal, with no move into the module at all."""
        base = self.make_root("base", self.ROOT, {"child.rs": self.CHILD})
        head = self.make_root(
            "head", self.ROOT, {"child.rs": self.CHILD.replace("use std::fmt;\n", "")}
        )
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": [], "removals": [self.removal(base, self.FMT)]},
        )
        self.assertFails((code, output), self.FMT, "not test-only")

    def test_the_redundant_import_allowance_compares_the_item(self):
        """`use super::Alpha;` supplied the type; a moved `fn Alpha` is another item.

        The allowance matched the module and the leaf name, so an import of a
        `struct Alpha` was removed for a `fn Alpha` that moved in — and the
        `Alpha` the module's own signature names stopped existing.
        """
        base = self.make_root(
            "base",
            "mod child;\n\npub struct Alpha {\n    pub count: u32,\n}\n\n"
            "pub fn Alpha() -> u32 {\n    0\n}\n",
            {"child.rs": "use super::Alpha;\n\npub fn wrap(a: Alpha) -> u32 {\n    a.count\n}\n"},
        )
        head = self.make_root(
            "head",
            "mod child;\n\npub struct Alpha {\n    pub count: u32,\n}\n",
            {
                "child.rs": "pub fn wrap(a: Alpha) -> u32 {\n    a.count\n}\n\n"
                "pub fn Alpha() -> u32 {\n    0\n}\n"
            },
        )
        moved, moved_to = "fn:store::ladybug::Alpha", "fn:store::ladybug::child::Alpha"
        code, output = self.gate(
            base,
            head,
            {moved: moved_to},
            {
                "additions": self.additions(base, head, moves=(moved_to,)),
                "changes": [],
                "removals": [self.removal(base, "use:store::ladybug::child::import#1")],
            },
        )
        self.assertFails(
            (code, output), "use:store::ladybug::child::import#1", "not test-only"
        )

    def test_a_redundant_public_import_is_not_removed(self):
        """Removing a `pub use` re-exports less; only a private import goes with the move."""
        base = self.make_root(
            "base",
            self.ROOT,
            {
                "child.rs": self.CHILD.replace(
                    "use super::row_flag_true;", "pub use super::row_flag_true;"
                )
            },
        )
        head = self.make_root("head", self.HEAD_ROOT, {"child.rs": self.CHILD_WITHOUT_IMPORT})
        code, output = self.gate(
            base,
            head,
            {self.MOVED: self.MOVED_TO},
            {
                "additions": self.additions(base, head, moves=(self.MOVED_TO,)),
                "changes": [],
                "removals": [self.removal(base, self.REDUNDANT)],
            },
        )
        self.assertFails((code, output), self.REDUNDANT, "not test-only")

    def test_a_moved_import_whose_name_a_resident_item_declares_fails(self):
        """The mirror: the import arrives where the name is already an item."""
        base = self.make_root(
            "base",
            "pub struct Alpha {\n    pub count: u32,\n}\n\n"
            "use self::child::Thing;\n\nmod child;\n\nmod other;\n",
            {
                "child.rs": "pub struct Thing {\n    pub count: u32,\n}\n",
                "other.rs": "pub struct Thing {\n    pub count: u32,\n}\n\n"
                + self.OTHER_ITEM,
            },
        )
        head = self.make_root(
            "head",
            "pub struct Alpha {\n    pub count: u32,\n}\n\nmod child;\n\nmod other;\n",
            {
                "child.rs": "pub struct Thing {\n    pub count: u32,\n}\n",
                "other.rs": "use super::child::Thing;\n\npub struct Thing {\n    pub count: u32,\n}\n\n"
                + self.OTHER_ITEM,
            },
        )
        moved = "use:store::ladybug::import#1"
        moved_to = "use:store::ladybug::other::import#1"
        code, output = self.gate(
            base,
            head,
            {moved: moved_to},
            {
                "additions": self.additions(base, head, moves=(moved_to,)),
                "changes": [],
            },
        )
        self.assertFails((code, output), "Thing", "store::ladybug::other::Thing")

# -- the name a move vacates ----------------------------------------------
#
# A move takes a name out of the module that bound it. Every reader that stays
# behind still resolves that name through the module it left, so the head tree
# has to bind it there again -- through a `use` the slice adds, or through the
# path the item now has. The gate reads the readers that stay put, not only the
# block that moved.

VACATED_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn helper() -> u32 {
    1
}

pub fn caller() -> u32 {
    helper()
}

mod area;
"""

VACATED_AREA_BASE = """\
pub fn area_item() -> u32 {
    0
}
"""

VACATED_HELPER = """\
pub fn helper() -> u32 {
    1
}
"""

VACATED_ROOT_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

pub fn caller() -> u32 {
    helper()
}

mod area;
"""

VACATED_ROOT_REEXPORT = """\
pub struct Alpha {
    pub count: u32,
}

pub fn caller() -> u32 {
    helper()
}

mod area;

use self::area::helper;
"""

SIBLING_ROOT_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn helper() -> u32 {
    1
}

mod area;
"""

SIBLING_ROOT_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

mod area;

mod lexical;
"""

SIBLING_AREA = """\
use super::helper;

pub fn user() -> u32 {
    helper()
}
"""

IMPL_BASE = """\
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

mod area;
"""

IMPL_AREA_BASE = """\
pub fn area_item() -> u8 {
    0
}
"""

IMPL_SOURCE = """\
impl Marker for Thing {
    fn mark(&self) -> u8 {
        self.n
    }
}
"""

IMPL_ROOT_HEAD = """\
pub trait Marker {
    fn mark(&self) -> u8;
}

pub struct Thing {
    pub n: u8,
}

mod area;
"""

IMPL_KEY = "impl:store::ladybug::Marker for Thing::mark"
IMPL_IN_AREA = "impl:store::ladybug::area::Marker for Thing::mark"

# A closure parameter, a typed closure parameter and a `let` path pattern, each
# beside a module-scope read of the same name. A local is only local where its
# text reaches, and a pattern binds the names it introduces rather than the path
# it matches against.
CLOSURE_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn limit() -> u32 {
    1
}

pub fn block() -> u32 {
    let values: Vec<u32> = (0..3).map(|limit| limit + 1).collect();
    limit() + values.len() as u32
}

mod area;
"""

CLOSURE_AREA = """\
pub fn limit() -> u32 {
    9
}

pub fn user() -> u32 {
    limit()
}
"""

CLOSURE_ROOT_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

pub fn limit() -> u32 {
    1
}

mod area;
"""

CLOSURE_BLOCK = """\
pub fn block() -> u32 {
    let values: Vec<u32> = (0..3).map(|limit| limit + 1).collect();
    limit() + values.len() as u32
}
"""

TYPED_CLOSURE_BASE = """\
pub struct Value {
    pub n: u32,
}

pub fn block() -> u32 {
    let pick = |meta: &Value| meta.n;
    pick(&Value { n: 2 }) + Value { n: 1 }.n
}

mod area;
"""

TYPED_CLOSURE_AREA = """\
pub struct Value {
    pub n: u32,
}
"""

TYPED_CLOSURE_ROOT_HEAD = """\
pub struct Value {
    pub n: u32,
}

mod area;
"""

TYPED_CLOSURE_BLOCK = """\
pub fn block() -> u32 {
    let pick = |meta: &Value| meta.n;
    pick(&Value { n: 2 }) + Value { n: 1 }.n
}
"""

LET_PATH_BASE = """\
pub enum Flag {
    On,
    Off,
}

pub fn block(flag: Flag) -> u8 {
    let Flag::On = flag else { return 0 };
    1
}

mod area;
"""

LET_PATH_AREA = """\
pub enum Flag {
    On,
    Off,
}
"""

LET_PATH_ROOT_HEAD = """\
pub enum Flag {
    On,
    Off,
}

mod area;
"""

LET_PATH_BLOCK = """\
pub fn block(flag: Flag) -> u8 {
    let Flag::On = flag else { return 0 };
    1
}
"""

# The same destination, a block that reads nothing at module scope: a local
# there is a local, and the move changes no name.
SHADOWED_AREA = """\
pub fn limit() -> u32 {
    9
}
"""

SHADOWED_CALL_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn block() -> u32 {
    let values: Vec<u32> = (0..3).map(|limit| limit + 1).collect();
    values.len() as u32
}

mod area;
"""

SHADOWED_CALL_ROOT_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

mod area;
"""

SHADOWED_CALL_BLOCK = """\
pub fn block() -> u32 {
    let values: Vec<u32> = (0..3).map(|limit| limit + 1).collect();
    values.len() as u32
}
"""

SHADOWED_LET_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn block() -> u32 {
    let limit = 3u32;
    limit + 1
}

mod area;
"""

SHADOWED_LET_BLOCK = """\
pub fn block() -> u32 {
    let limit = 3u32;
    limit + 1
}
"""

# `pub(super)` and `pub(in ..)` are read from the module they are written in, so
# the same tokens name another scope once the item moves a level down.
SCOPE_VIS_BASE = """\
pub(super) fn helper() -> u32 {
    1
}

pub fn block() -> u32 {
    2
}

mod area;
"""

SCOPE_VIS_AREA_BASE = """\
pub fn area_item() -> u32 {
    0
}
"""

SCOPE_VIS_ROOT_HEAD = """\
pub fn block() -> u32 {
    2
}

mod area;
"""

SCOPE_VIS_MOVED = """\
pub(super) fn helper() -> u32 {
    1
}
"""

SIBLING_VIS_BASE = """\
pub struct Alpha {
    pub count: u32,
}

mod area;

mod helper;
"""

SIBLING_VIS_AREA = """\
pub(super) fn helper() -> u32 {
    1
}
"""

SIBLING_VIS_HELPER = """\
pub fn helper_item() -> u32 {
    2
}
"""

SIBLING_VIS_HELPER_HEAD = """\
pub fn helper_item() -> u32 {
    2
}

pub(super) fn helper() -> u32 {
    1
}
"""


class VacatedNameTest(GateCase):
    """A move that takes a name out of a module its readers still read it in."""

    def moved(self, base, head, key, target):
        renames = self.renames(base, head, [key])
        self.assertEqual(renames[key], target)
        return renames

    def gate_move(self, base, head, renames):
        return self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=tuple(renames.values())),
                "changes": [],
            },
        )

    def test_a_root_reader_of_a_vacated_name_fails(self):
        base = self.make_root("base", VACATED_BASE, {"area.rs": VACATED_AREA_BASE})
        head = self.make_root(
            "head", VACATED_ROOT_HEAD, {"area.rs": VACATED_AREA_BASE + "\n" + VACATED_HELPER}
        )
        renames = self.moved(
            base, head, "fn:store::ladybug::helper", "fn:store::ladybug::area::helper"
        )
        code, output = self.gate_move(base, head, renames)
        self.assertFails(
            (code, output), "vacated name", "caller", "store::ladybug::area::helper"
        )

    def test_a_root_use_of_the_moved_item_passes(self):
        base = self.make_root("base", VACATED_BASE, {"area.rs": VACATED_AREA_BASE})
        head = self.make_root(
            "head",
            VACATED_ROOT_REEXPORT,
            {"area.rs": VACATED_AREA_BASE + "\n" + VACATED_HELPER},
        )
        renames = self.moved(
            base, head, "fn:store::ladybug::helper", "fn:store::ladybug::area::helper"
        )
        code, output = self.gate_move(base, head, renames)
        self.assertEqual(code, 0, output)

    def test_a_sibling_import_of_a_vacated_name_fails(self):
        base = self.make_root(
            "base", SIBLING_ROOT_BASE, {"area.rs": SIBLING_AREA}
        )
        head = self.make_root(
            "head", SIBLING_ROOT_HEAD, {"area.rs": SIBLING_AREA, "lexical.rs": VACATED_HELPER}
        )
        renames = self.moved(
            base, head, "fn:store::ladybug::helper", "fn:store::ladybug::lexical::helper"
        )
        code, output = self.gate_move(base, head, renames)
        self.assertFails((code, output), "vacated name", "use:store::ladybug::area::import#1")

    def test_a_sibling_import_resolves_through_the_root_use(self):
        base = self.make_root(
            "base", SIBLING_ROOT_BASE, {"area.rs": SIBLING_AREA}
        )
        head = self.make_root(
            "head",
            SIBLING_ROOT_HEAD.replace("mod lexical;\n", "mod lexical;\n\nuse self::lexical::helper;\n"),
            {"area.rs": SIBLING_AREA, "lexical.rs": VACATED_HELPER},
        )
        renames = self.moved(
            base, head, "fn:store::ladybug::helper", "fn:store::ladybug::lexical::helper"
        )
        code, output = self.gate_move(base, head, renames)
        self.assertEqual(code, 0, output)

    def test_an_impl_moved_without_its_header_names_fails(self):
        base = self.make_root("base", IMPL_BASE, {"area.rs": IMPL_AREA_BASE})
        head = self.make_root(
            "head", IMPL_ROOT_HEAD, {"area.rs": IMPL_AREA_BASE + "\n" + IMPL_SOURCE}
        )
        renames = self.moved(base, head, IMPL_KEY, IMPL_IN_AREA)
        code, output = self.gate_move(base, head, renames)
        self.assertFails((code, output), "impl header", IMPL_IN_AREA, "'Marker'")

    def test_an_impl_moved_with_its_header_imports_passes(self):
        base = self.make_root("base", IMPL_BASE, {"area.rs": IMPL_AREA_BASE})
        head = self.make_root(
            "head",
            IMPL_ROOT_HEAD,
            {
                "area.rs": "use super::{Marker, Thing};\n\n"
                + IMPL_AREA_BASE
                + "\n"
                + IMPL_SOURCE
            },
        )
        renames = self.moved(base, head, IMPL_KEY, IMPL_IN_AREA)
        code, output = self.gate_move(base, head, renames)
        self.assertEqual(code, 0, output)


class LocalScopeTest(GateCase):
    """A local covers the text it is declared in, not the whole item."""

    def move_block(self, base_main, area_text, root_head, area_extra):
        base = self.make_root("base", base_main, {"area.rs": area_text})
        head = self.make_root("head", root_head, {"area.rs": area_text + "\n" + area_extra})
        renames = self.renames(base, head, ["fn:store::ladybug::block"])
        self.assertEqual(renames["fn:store::ladybug::block"], "fn:store::ladybug::area::block")
        return self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=tuple(renames.values())),
                "changes": [],
            },
        )

    def move_over_limit(self, block):
        """Move *block* from a root whose `limit()` differs from the area's."""
        root = "pub fn limit() -> u32 {\n    1\n}\n\nmod area;\n"
        return self.move_block(
            root.replace("mod area;", block + "\nmod area;"), SHADOWED_AREA, root, block
        )

    def assertShadowed(self, block, name="'limit'"):
        self.assertFails(
            self.move_over_limit(block), "name shadowed", "fn:store::ladybug::area::block", name
        )

    def test_an_earlier_if_does_not_widen_a_let(self):
        self.assertShadowed(
            "pub fn block(x: u32) -> u32 {\n    if x > 0 {\n        return 1\n    }\n"
            "    let inner = {\n        let limit = 3u32;\n        limit\n    };\n"
            "    limit() + inner\n}\n"
        )

    def test_an_earlier_if_keeps_the_initializer_a_read(self):
        self.assertShadowed(
            "pub fn block(x: u32) -> u32 {\n    if x > 9 {\n        return 2\n    }\n"
            "    let limit = limit();\n    limit\n}\n"
        )

    def test_a_loop_binding_ends_with_the_loop(self):
        self.assertShadowed(
            "pub fn block(xs: &[u32]) -> u32 {\n    for limit in xs {\n        drop(limit);\n    }\n"
            "    limit()\n}\n"
        )

    def test_an_if_let_with_a_turbofish_ends_with_its_block(self):
        self.assertShadowed(
            "pub fn block(x: u32) -> u32 {\n"
            "    if let Some(limit) = Option::<Result<u32, u32>>::None {\n        drop(limit);\n    }\n"
            "    limit()\n}\n"
        )

    def test_a_parameter_is_local_behind_a_two_part_return_type(self):
        code, output = self.move_over_limit(
            "pub fn block(limit: u32) -> Result<u32, String> {\n    Ok(limit)\n}\n"
        )
        self.assertEqual(code, 0, output)

    def test_a_parameter_is_local_behind_a_where_clause(self):
        code, output = self.move_over_limit(
            "pub fn block<F, G>(limit: F, other: G) -> u32\nwhere\n    F: Fn() -> u32,\n"
            "    G: Fn() -> u32,\n{\n    limit() + other()\n}\n"
        )
        self.assertEqual(code, 0, output)

    def test_a_closure_parameter_does_not_hide_a_later_read(self):
        code, output = self.move_block(CLOSURE_BASE, CLOSURE_AREA, CLOSURE_ROOT_HEAD, CLOSURE_BLOCK)
        self.assertFails(
            (code, output), "name shadowed", "fn:store::ladybug::area::block", "'limit'"
        )

    def test_a_typed_closure_parameter_binds_only_its_name(self):
        code, output = self.move_block(
            TYPED_CLOSURE_BASE,
            TYPED_CLOSURE_AREA,
            TYPED_CLOSURE_ROOT_HEAD,
            TYPED_CLOSURE_BLOCK,
        )
        self.assertFails(
            (code, output), "name shadowed", "fn:store::ladybug::area::block", "'Value'"
        )

    def test_a_let_path_head_does_not_hide_a_read(self):
        code, output = self.move_block(
            LET_PATH_BASE, LET_PATH_AREA, LET_PATH_ROOT_HEAD, LET_PATH_BLOCK
        )
        self.assertFails(
            (code, output), "name shadowed", "fn:store::ladybug::area::block", "'Flag'"
        )

    def test_a_closure_body_read_stays_local(self):
        code, output = self.move_block(
            SHADOWED_CALL_BASE, SHADOWED_AREA, SHADOWED_CALL_ROOT_HEAD, SHADOWED_CALL_BLOCK
        )
        self.assertEqual(code, 0, output)

    def test_a_plain_let_still_shadows(self):
        code, output = self.move_block(
            SHADOWED_LET_BASE,
            SHADOWED_AREA,
            SHADOWED_CALL_ROOT_HEAD,
            SHADOWED_LET_BLOCK,
        )
        self.assertEqual(code, 0, output)


class VisibilityScopeTest(GateCase):
    """`pub(super)` means another module once the item moves a level down."""

    def gate_move(self, base, head, key):
        renames = self.renames(base, head, [key])
        return self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=tuple(renames.values())),
                "changes": [],
            },
        )

    def test_a_pub_super_item_moved_into_a_child_fails(self):
        base = self.make_root("base", SCOPE_VIS_BASE, {"area.rs": SCOPE_VIS_AREA_BASE})
        head = self.make_root(
            "head", SCOPE_VIS_ROOT_HEAD, {"area.rs": SCOPE_VIS_AREA_BASE + "\n" + SCOPE_VIS_MOVED}
        )
        code, output = self.gate_move(base, head, "fn:store::ladybug::helper")
        self.assertFails(
            (code, output), "visibility scope", "pub(super)", "store::ladybug::area::helper"
        )

    def test_a_pub_super_item_moved_between_siblings_passes(self):
        base = self.make_root(
            "base", SIBLING_VIS_BASE, {"area.rs": SIBLING_VIS_AREA, "helper.rs": SIBLING_VIS_HELPER}
        )
        head = self.make_root(
            "head", SIBLING_VIS_BASE, {"area.rs": "", "helper.rs": SIBLING_VIS_HELPER_HEAD}
        )
        code, output = self.gate_move(base, head, "fn:store::ladybug::area::helper")
        self.assertEqual(code, 0, output)


class ResidentReaderTest(GateCase):
    """An item that lands beside a resident may override what a glob gave it."""

    ROOT = "mod area;\nmod child;\n\npub fn limit() -> u32 {\n    1\n}\n"
    AREA = "pub fn area_item() -> u32 {\n    0\n}\n"
    LIMIT = "pub fn limit() -> u32 {\n    2\n}\n"
    READ = "pub fn read() -> u32 {\n    limit()\n}\n"
    MOVED = "fn:store::ladybug::area::limit"
    MOVED_TO = "fn:store::ladybug::child::limit"

    def moved_beside(self, child, root=None, area=None):
        root = root or self.ROOT
        base = self.make_root(
            "base",
            root,
            {"area.rs": area or self.AREA + "\n" + self.LIMIT, "child.rs": child},
        )
        head = self.make_root(
            "head",
            root,
            {"area.rs": self.AREA, "child.rs": child + "\n" + self.LIMIT},
        )
        return self.gate(
            base,
            head,
            {self.MOVED: self.MOVED_TO},
            {
                "additions": self.additions(base, head, moves=(self.MOVED_TO,)),
                "changes": [],
            },
        )

    def test_a_moved_item_may_not_override_a_residents_glob(self):
        code, output = self.moved_beside("use super::*;\n\n" + self.READ)
        self.assertFails((code, output), "name shadowed", "'limit'", "child::read")

    def test_nor_one_read_through_an_inner_module(self):
        inner = "mod inner {\n    use super::*;\n\n    pub fn read() -> u32 {\n        limit()\n    }\n}\n"
        code, output = self.moved_beside("use super::*;\n\n" + inner)
        self.assertFails((code, output), "name shadowed", "'limit'")

    def test_a_resident_that_reads_the_moved_item_through_a_glob_passes(self):
        """The control: the glob named the moved item, so nothing changes."""
        code, output = self.moved_beside(
            "use super::area::*;\n\n" + self.READ, root="mod area;\nmod child;\n"
        )
        self.assertEqual(code, 0, output)


if __name__ == "__main__":
    unittest.main()
