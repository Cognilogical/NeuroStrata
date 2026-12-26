#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-move.py: what a name resolves through.

A move can change what a body calls without any declaration colliding: a local
may look like it covers a path it does not, and a trait one moved item had in
scope may reach another that did not. Shares the gate helpers with
`test_verify_store_move.py`.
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


GateCase = _load(HERE / "test_verify_store_move.py", "test_verify_store_move").GateCase


class QualifiedPathLocalTest(GateCase):
    """A local covers a bare name, never a name read through a path."""

    def moved_read(self, body):
        limit = "pub fn limit() -> u32 {\n    %d\n}\n"
        read = "pub fn read() -> u32 {\n    %s\n}\n" % body
        root = "mod child;\n\n" + limit % 1
        child = limit % 2
        base = self.make_root("base", root + "\n" + read, {"child.rs": child})
        head = self.make_root("head", root, {"child.rs": child + "\n" + read})
        moved, moved_to = "fn:store::ladybug::read", "fn:store::ladybug::child::read"
        return self.gate(
            base,
            head,
            {moved: moved_to},
            {"additions": self.additions(base, head, moves=(moved_to,)), "changes": []},
        )

    def test_a_local_does_not_cover_a_qualified_read(self):
        code, output = self.moved_read("let limit = 0;\n    self::limit() + limit")
        self.assertFails((code, output), "name shadowed", "limit")

    def test_a_local_still_covers_the_bare_read(self):
        code, output = self.moved_read("let limit = 0;\n    limit")
        self.assertEqual(code, 0, output)


class TraitPerItemTest(GateCase):
    """One moved item's trait import does not vouch for another's."""

    TRAITS = (
        "pub trait First {\n    fn pick(&self) -> u32;\n}\n\n"
        "pub trait Second {\n    fn pick(&self) -> u32;\n}\n"
    )
    ONE = "pub fn one(value: &u8) -> u32 {\n    value.pick()\n}\n"
    TWO = "pub fn two(value: &u8) -> u32 {\n    value.pick()\n}\n"

    def test_each_moved_item_is_checked_against_its_own_module(self):
        root = "mod area;\nmod child;\nmod traits;\n"
        area = "use super::traits::Second;\n\npub fn area_item() -> u32 {\n    0\n}\n"
        child = (
            "use super::traits::First;\nuse super::traits::Second;\n\n"
            "pub fn child_item() -> u32 {\n    0\n}\n"
        )
        first = "use traits::First;\n\n"
        base = self.make_root(
            "base",
            first + root + "\n" + self.ONE,
            {
                "area.rs": area + "\n" + self.TWO,
                "child.rs": child,
                "traits.rs": self.TRAITS,
            },
        )
        head = self.make_root(
            "head",
            first + root,
            {
                "area.rs": area,
                "child.rs": child + "\n" + self.ONE + "\n" + self.TWO,
                "traits.rs": self.TRAITS,
            },
        )
        renames = {
            "fn:store::ladybug::one": "fn:store::ladybug::child::one",
            "fn:store::ladybug::area::two": "fn:store::ladybug::child::two",
        }
        delta = {
            "additions": self.additions(base, head, moves=tuple(renames.values())),
            "changes": [],
        }
        code, output = self.gate(base, head, renames, delta)
        self.assertFails((code, output), "trait import", "First", "child::two")


class TraitInDestinationScopeTest(GateCase):
    """A trait reaches method calls however the destination came to hold it."""

    PICK = "pub trait %s {\n    fn pick(&self) -> u32;\n}\n"
    TRAITS = PICK % "First" + "\n" + PICK % "Second"

    def run_move(self, base_files, head_files, name):
        base = self.make_root("base", base_files[0], base_files[1])
        head = self.make_root("head", head_files[0], head_files[1])
        renames = {
            f"fn:store::ladybug::{name}": f"fn:store::ladybug::child::{name}"
        }
        delta = {
            "additions": self.additions(base, head, moves=tuple(renames.values())),
            "changes": [],
        }
        return self.gate(base, head, renames, delta)

    def test_a_trait_the_destination_declares_is_in_scope_too(self):
        read = "pub fn read(value: &u8) -> u32 {\n    value.pick()\n}\n"
        root = "mod child;\n\n" + self.PICK % "Second"
        child = self.PICK % "First"
        code, output = self.run_move(
            (root + "\n" + read, {"child.rs": child}),
            (root, {"child.rs": child + "\n" + read}),
            "read",
        )
        self.assertFails((code, output), "trait import", "child::First")

    def test_a_trait_the_move_brings_in_reaches_the_residents(self):
        make = "pub fn make(value: &u8) -> u32 {\n    First::pick(value)\n}\n"
        root = "mod child;\nmod traits;\n"
        first = "use traits::First;\n\n"
        child = (
            "use super::traits::Second;\n\n"
            "pub fn read(value: &u8) -> u32 {\n    value.pick()\n}\n"
        )
        code, output = self.run_move(
            (first + root + "\n" + make, {"child.rs": child, "traits.rs": self.TRAITS}),
            (
                first + root,
                {
                    "child.rs": child.replace(
                        "Second;\n", "Second;\nuse super::traits::First;\n"
                    )
                    + "\n"
                    + make,
                    "traits.rs": self.TRAITS,
                },
            ),
            "make",
        )
        self.assertFails((code, output), "trait import", "First", "child::read")


class TraitReachTest(GateCase):
    """However a call is written and however a trait arrives or leaves."""

    PICK = "pub trait %s {\n    fn pick(&self) -> u32;\n}\n"

    def move_read(self, call, destination, extra=None, head_import=True):
        read = "pub fn read(value: &u8) -> u32 {\n    %s\n}\n" % call
        root = "mod child;\nmod other;\n\n" + self.PICK % "Second"
        files = {"child.rs": destination, "other.rs": extra or "pub fn o() {}\n"}
        base = self.make_root("base", root + "\n" + read, files)
        head = self.make_root(
            "head", root, dict(files, **{"child.rs": destination + "\n" + read})
        )
        moved, moved_to = "fn:store::ladybug::read", "fn:store::ladybug::child::read"
        return self.gate(
            base,
            head,
            {moved: moved_to},
            {"additions": self.additions(base, head, moves=(moved_to,)), "changes": []},
        )

    def test_an_associated_function_call_reads_the_trait_scope(self):
        code, output = self.move_read("u8::pick(value)", self.PICK % "First")
        self.assertFails((code, output), "trait import", "child::First")

    def test_a_trait_the_destination_takes_through_a_glob_is_in_scope(self):
        code, output = self.move_read(
            "value.pick()", "use super::other::*;\n", extra=self.PICK % "First"
        )
        self.assertFails((code, output), "trait import", "First")

    def test_a_trait_the_move_takes_away_is_refused(self):
        code, output = self.move_read("value.pick()", "pub fn c() {}\n")
        self.assertFails((code, output), "trait lost", "Second")


class TraitMemberTest(GateCase):
    """An associated constant resolves by the trait scope as a method does."""

    def move_read(self, body, destination, source_traits, other="pub fn o() {}\n"):
        read = "pub fn read() -> u32 {\n    %s\n}\n" % body
        root = "mod child;\nmod other;\n\n" + source_traits
        files = {"child.rs": destination, "other.rs": other}
        base = self.make_root("base", root + "\n" + read, files)
        head = self.make_root(
            "head", root, dict(files, **{"child.rs": destination + "\n" + read})
        )
        moved, moved_to = "fn:store::ladybug::read", "fn:store::ladybug::child::read"
        return self.gate(
            base,
            head,
            {moved: moved_to},
            {"additions": self.additions(base, head, moves=(moved_to,)), "changes": []},
        )

    def test_an_associated_constant_reads_the_trait_scope(self):
        trait = "pub trait %s {\n    const PICK: u32;\n}\n"
        code, output = self.move_read("u8::PICK", trait % "First", trait % "Second")
        self.assertFails((code, output), "trait import", "child::First")

    def test_every_anonymous_import_of_a_group_is_in_scope(self):
        trait = "pub trait %s {\n    fn pick(&self) -> u32;\n}\n"
        code, output = self.move_read(
            "0u8.pick()",
            "use super::other::{First as _, Second as _};\n",
            "pub trait Third {\n    fn pick(&self) -> u32;\n}\n",
            other=trait % "First" + "\n" + trait % "Second",
        )
        self.assertFails((code, output), "trait import", "other::First")


if __name__ == "__main__":
    unittest.main()
