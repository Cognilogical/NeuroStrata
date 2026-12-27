#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-move.py (TDD red-first)."""
import importlib.util
import json
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-store-move.py")
SPLIT_SCRIPT = Path(__file__).with_name("verify-store-split.py")
REPO_ROOT = Path(__file__).resolve().parents[1]

BASE_MAIN = """\
pub struct Alpha {
    pub count: u32,
}

pub fn alpha_one() -> u32 {
    1
}

pub fn alpha_two() -> u32 {
    2
}
"""

HEAD_MAIN = """\
pub struct Alpha {
    pub count: u32,
}

pub fn alpha_two() -> u32 {
    2
}

mod child;

pub(crate) use child::alpha_one;
"""

CHILD = """\
use super::*;

pub fn alpha_one() -> u32 {
    1
}
"""

# The same root declaration with the moved item back in place: the revert that
# empties a destination file without dropping `mod child;`.
REVERT_MAIN = BASE_MAIN + "\nmod child;\n"

MOVED = "fn:store::ladybug::alpha_one"
MOVED_TO = "fn:store::ladybug::child::alpha_one"

BASE_COMMIT = "6abfec6c"

# Kinds that bind a name of their own, which a `use` can bring back into the root.
NAMED_KINDS = frozenset(
    {"const", "enum", "fn", "static", "struct", "trait", "type", "union"}
)

# The three M2a spans of the real tree at `BASE_COMMIT`, as (first, last) item
# keys. Each span is cut from `ladybug.rs` by the lines its items occupy.
SPANS = (
    ("struct:store::ladybug::StoreCaller", "fn:store::ladybug::annotate_store_busy"),
    ("const:store::ladybug::READ_TURN_BUDGET", "const:store::ladybug::READ_TURN_BUDGET"),
    ("struct:store::ladybug::StoreBusy", "fn:store::ladybug::bounded"),
)

GATED_TESTS = """\
pub fn helper() -> u32 {
    1
}
"""

# `mod tests` is gated at base, so anything below it is compiled out of
# production builds even though the item text is unchanged.
GATED_BASE = """\
pub struct Alpha {
    pub count: u32,
}

#[cfg(test)]
mod tests;

pub fn moved_fn() -> u32 {
    7
}
"""

GATED_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

#[cfg(test)]
mod tests;
"""

MACRO_BASE = """\
pub const FIRST: u8 = m!(pub (1));

pub const SECOND: &str = stringify!(pub);
"""

MACRO_HEAD = """\
pub const FIRST: u8 = m!();

pub const SECOND: &str = stringify!();
"""

GATED_FILE_MAIN = """\
pub struct Alpha {
    pub count: u32,
}

mod extra;

pub fn alpha_one() -> u32 {
    1
}
"""

INLINE_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn alpha_one() -> u32 {
    1
}
"""

NESTED_BASE = """\
pub struct Alpha {
    pub count: u32,
}

pub fn alpha_one() -> u32 {
    1
}
"""

# The first nested slice: the root imports the moved item through `migration`,
# and `migration.rs` declares its child with a plain `mod` and a re-export.
NESTED_ROOT = """\
pub struct Alpha {
    pub count: u32,
}

mod migration;

use self::migration::alpha_one;
"""

NESTED_MIGRATION = """\
mod a;

pub(super) use self::a::alpha_one;
"""

NESTED_A = """\
pub fn alpha_one() -> u32 {
    1
}
"""

SECOND_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

pub fn alpha_one() -> u32 {
    1
}

mod other;

use self::other::alpha_two;
"""

OTHER = """\
pub fn alpha_two() -> u32 {
    2
}
"""

MOVED_TWO = "fn:store::ladybug::alpha_two"
MOVED_TWO_TO = "fn:store::ladybug::other::alpha_two"

IMPL_BASE = """\
pub struct RestartToApplyError {
    detail: &'static str,
}

impl std::fmt::Display for RestartToApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}
"""

# The trait impl is the only item the destination file holds.
IMPL_HEAD = """\
pub struct RestartToApplyError {
    detail: &'static str,
}

mod identity;
"""

IMPL_IN_IDENTITY = """\
impl std::fmt::Display for super::RestartToApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}
"""

NESTED_MOVED = "fn:store::ladybug::alpha_one"
NESTED_MOVED_TO = "fn:store::ladybug::migration::a::alpha_one"

# The state after the first slice, plus one item the second slice moves.
NESTED_ROOT_TWO = NESTED_ROOT.replace(
    "use self::migration::alpha_one;\n",
    "use self::migration::alpha_one;\n\npub fn alpha_two() -> u32 {\n    2\n}\n",
)

# The second slice appends `mod b;` and its re-exports; nothing before it moves.
NESTED_ROOT_THREE = """\
pub struct Alpha {
    pub count: u32,
}

mod migration;

use self::migration::alpha_one;

use self::migration::alpha_two;
"""

NESTED_MIGRATION_TWO = """\
mod a;
mod b;

pub(super) use self::a::alpha_one;

pub(super) use self::b::alpha_two;
"""

NESTED_B = """\
pub fn alpha_two() -> u32 {
    2
}
"""

NESTED_MOVED_TWO = "fn:store::ladybug::alpha_two"
NESTED_MOVED_TWO_TO = "fn:store::ladybug::migration::b::alpha_two"

INLINE_HEAD = """\
pub struct Alpha {
    pub count: u32,
}

mod child { }
"""


def load_split_module():
    spec = importlib.util.spec_from_file_location("verify_store_split", SPLIT_SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SPLIT = load_split_module()


def git(args, cwd, check=True):
    env = {
        "GIT_AUTHOR_NAME": "Test",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "Test",
        "GIT_COMMITTER_EMAIL": "test@example.com",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_SYSTEM": "/dev/null",
        "PATH": "/usr/bin:/bin:/usr/local/bin",
        "HOME": str(cwd),
    }
    return subprocess.run(
        ["git", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main", *args],
        cwd=str(cwd),
        check=check,
        capture_output=True,
        text=True,
        env=env,
    )


class GateCase(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="store-move-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def gate(
        self,
        base,
        head,
        renames,
        delta,
        base_path=None,
        visibility=None,
        omit_visibility=False,
    ):
        map_path = self.tmp / "move-map.json"
        map_path.write_text(
            renames if isinstance(renames, str) else json.dumps({"renames": renames}),
            encoding="utf-8",
        )
        delta_path = self.tmp / "move-delta.json"
        delta_path.write_text(
            delta if isinstance(delta, str) else json.dumps(delta), encoding="utf-8"
        )
        args = [
            "--base",
            str(base_path or base),
            "--root",
            str(head),
            "--move-map",
            str(map_path),
            "--delta",
            str(delta_path),
        ]
        if not omit_visibility:
            visibility_path = self.tmp / "move-visibility.json"
            visibility_path.write_text(
                visibility
                if isinstance(visibility, str)
                else json.dumps({} if visibility is None else visibility),
                encoding="utf-8",
            )
            args += ["--visibility", str(visibility_path)]
        return run(args)

    # -- fixtures ---------------------------------------------------------
    def make_root(self, name, main, children=None):
        root = self.tmp / name
        (root / "src" / "store").mkdir(parents=True)
        (root / "src" / "store" / "ladybug.rs").write_text(main, encoding="utf-8")
        for rel, text in (children or {}).items():
            path = root / "src" / "store" / "ladybug" / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        return root

    def inventory(self, root):
        items, _ = SPLIT._scan_root_with_tokens(str(root))
        return {item["key"]: item for item in items}

    def manifest(self, root):
        path = self.tmp / f"{root.name}-manifest.json"
        SPLIT.write_manifest(list(self.inventory(root).values()), str(path))
        return path

    def renames(self, base, head, move_keys):
        base_items, head_items = self.inventory(base), self.inventory(head)
        by_hash = {}
        for key, item in head_items.items():
            by_hash.setdefault(item["hash"], []).append(key)
        out = {}
        for key in move_keys:
            matches = [c for c in by_hash.get(base_items[key]["hash"], []) if c != key]
            self.assertEqual(len(matches), 1, f"ambiguous move for {key}: {matches}")
            out[key] = matches[0]
        return out

    def additions(self, base, head, moves=(), drop=(), inject=()):
        base_items, head_items = self.inventory(base), self.inventory(head)
        entries = [
            {"key": key, "hash": item["hash"]}
            for key, item in sorted(head_items.items())
            if key not in base_items and key not in moves and key not in drop
        ]
        return entries + list(inject)

    def changes(self, base, head, renames, reason):
        base_items, head_items = self.inventory(base), self.inventory(head)
        entries = []
        for key, item in sorted(base_items.items()):
            target = renames.get(key, key)
            if target in head_items and head_items[target]["hash"] != item["hash"]:
                entries.append(
                    {
                        "from_key": key,
                        "to_key": target,
                        "from_hash": item["hash"],
                        "to_hash": head_items[target]["hash"],
                        "reason": reason,
                    }
                )
        return entries

    def assertFails(self, result, *needles):
        code, output = result
        self.assertNotEqual(code, 0, f"gate passed unexpectedly:\n{output}")
        for needle in needles:
            self.assertIn(needle, output)


class GateTest(GateCase):
    def green(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root("head", HEAD_MAIN, {"child.rs": CHILD})
        return base, head, self.renames(base, head, [MOVED]), self.additions(base, head, moves=(MOVED_TO,))

    # -- rule 1: conservation ---------------------------------------------
    def test_conserves_a_verbatim_move(self):
        base, head, renames, additions = self.green()
        code, output = self.gate(
            base, head, renames, {"additions": additions, "changes": []}
        )
        self.assertEqual(code, 0, output)
        self.assertIn("added: mod:store::ladybug::child", output)
        self.assertIn("added: use:store::ladybug::child::import#1", output)
        self.assertIn("conserved", output)

    def test_dropped_item_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root(
            "head",
            HEAD_MAIN,
            {"child.rs": "use super::*;\n\npub fn other() -> u32 {\n    1\n}\n"},
        )
        renames = {MOVED: MOVED_TO}
        code, output = self.gate(
            base,
            head,
            renames,
            {"additions": self.additions(base, head, moves=(MOVED_TO,), drop={MOVED_TO}), "changes": []},
        )
        self.assertFails((code, output), "missing item", MOVED_TO)

    def test_changed_body_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root("head", HEAD_MAIN, {"child.rs": CHILD.replace("    1", "    11")})
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails((code, output), "changed item", MOVED_TO, "delta lists no change")

    # -- rule 4: duplicates -----------------------------------------------
    def test_duplicate_item_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root(
            "head",
            HEAD_MAIN,
            {"child.rs": "use super::*;\n\npub fn alpha_one() -> u32 {\n    1\n}\n"},
        )
        renames = {MOVED: MOVED_TO, "fn:store::ladybug::alpha_two": MOVED_TO}
        code, output = self.gate(
            base,
            head,
            renames,
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails((code, output), "duplicate item", MOVED_TO)

    # -- rule 3: additions ------------------------------------------------
    def test_unlisted_addition_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root(
            "head",
            HEAD_MAIN,
            {"child.rs": CHILD + "\npub fn extra() -> u32 {\n    3\n}\n"},
        )
        additions = self.additions(base, head, moves=(MOVED_TO,), drop={"fn:store::ladybug::child::extra"})
        code, output = self.gate(
            base, head, {MOVED: MOVED_TO}, {"additions": additions, "changes": []}
        )
        self.assertFails(
            (code, output), "unlisted item", "fn:store::ladybug::child::extra"
        )

    def test_added_fn_listed_as_addition_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root(
            "head",
            HEAD_MAIN,
            {"child.rs": CHILD + "\npub fn extra() -> u32 {\n    3\n}\n"},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails(
            (code, output), "only 'mod' and 'use'", "fn:store::ladybug::child::extra"
        )

    # -- rule 2: changes --------------------------------------------------
    def test_body_change_disguised_in_changes_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root("head", HEAD_MAIN, {"child.rs": CHILD.replace("    1", "    11")})
        base_items = self.inventory(base)
        change = {
            "from_key": MOVED,
            "to_key": MOVED_TO,
            "from_hash": base_items[MOVED]["hash"],
            "to_hash": self.inventory(head)[MOVED_TO]["hash"],
            "reason": "disguised body change",
        }
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": [change]},
        )
        self.assertFails((code, output), "differ", "visibility", MOVED_TO)

    def test_macro_argument_pub_is_not_visibility(self):
        base = self.make_root("base", MACRO_BASE)
        head = self.make_root("head", MACRO_HEAD)
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": self.changes(base, head, {}, "claimed visibility-only"),
            },
        )
        self.assertFails((code, output), "differ", "visibility")

    def test_cfg_gated_destination_module_fails(self):
        base = self.make_root("base", GATED_BASE, {"tests.rs": GATED_TESTS})
        head = self.make_root(
            "head",
            GATED_HEAD,
            {
                "tests.rs": GATED_TESTS + "\nmod inner;\n",
                "tests/inner.rs": (
                    "use super::*;\n\npub fn moved_fn() -> u32 {\n    7\n}\n"
                ),
            },
        )
        moved = "fn:store::ladybug::moved_fn"
        moved_to = "fn:store::ladybug::tests::inner::moved_fn"
        renames = {moved: moved_to}
        code, output = self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=(moved_to,)),
                "changes": self.changes(base, head, renames, "claimed visibility-only"),
            },
        )
        self.assertFails((code, output), "gated module", moved_to)

    def test_cfg_gated_ancestor_file_fails(self):
        head_main = GATED_FILE_MAIN.replace(
            "\npub fn alpha_one() -> u32 {\n    1\n}\n", ""
        )
        base = self.make_root("base", GATED_FILE_MAIN, {"extra.rs": "#![cfg(test)]\n"})
        head = self.make_root(
            "head",
            head_main,
            {
                "extra.rs": "#![cfg(test)]\n\nmod inner;\n",
                "extra/inner.rs": "pub fn alpha_one() -> u32 {\n    1\n}\n",
            },
        )
        moved_to = "fn:store::ladybug::extra::inner::alpha_one"
        renames = {MOVED: moved_to}
        code, output = self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=(moved_to,)),
                "changes": self.changes(base, head, renames, "claimed visibility-only"),
            },
        )
        self.assertFails((code, output), "gated module", moved_to)

    def test_visibility_only_change_passes(self):
        head_main = BASE_MAIN.replace("    pub count: u32,", "    pub(crate) count: u32,")
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root("head", head_main)
        base_items = self.inventory(base)
        change = {
            "from_key": "struct:store::ladybug::Alpha",
            "to_key": "struct:store::ladybug::Alpha",
            "from_hash": base_items["struct:store::ladybug::Alpha"]["hash"],
            "to_hash": self.inventory(head)["struct:store::ladybug::Alpha"]["hash"],
            "reason": "field visibility narrowed to pub(crate)",
        }
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": [change]},
            visibility={"struct:store::ladybug::Alpha": {"count": "pub(crate)"}},
        )
        self.assertEqual(code, 0, output)
        self.assertIn("change: struct:store::ladybug::Alpha", output)

    # -- rule 7: module declaration chain ---------------------------------
    def test_orphan_module_file_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root(
            "head",
            HEAD_MAIN.replace("mod child;\n", "").replace(
                "pub(crate) use child::alpha_one;\n", ""
            ),
            {"child.rs": CHILD},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails(
            (code, output),
            "orphan module",
            "mod:store::ladybug::child",
        )

    def test_inline_mod_does_not_declare_a_file(self):
        base = self.make_root("base", INLINE_BASE)
        head = self.make_root(
            "head",
            INLINE_HEAD,
            {"child.rs": "pub fn alpha_one() -> u32 {\n    1\n}\n"},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails(
            (code, output),
            "orphan module",
            "mod:store::ladybug::child",
        )

    def test_inline_mod_elsewhere_does_not_hide_a_file_declaration(self):
        unrelated = "\nmacro_rules! unrelated {\n    () => {\n        mod child {}\n    };\n}\n"
        base = self.make_root("base", INLINE_BASE + unrelated)
        head = self.make_root(
            "head",
            INLINE_HEAD.replace("mod child { }", "mod child;") + unrelated,
            {"child.rs": "pub fn alpha_one() -> u32 {\n    1\n}\n"},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertEqual(code, 0, output)

    def test_conserved_file_module_turned_inline_fails(self):
        main = "mod keep;\n\npub fn stays() -> u32 {\n    1\n}\n"
        kept = {"keep.rs": "pub fn kept() -> u32 {\n    2\n}\n"}
        base = self.make_root("base", main, kept)
        head = self.make_root("head", main.replace("mod keep;", "mod keep {}"), kept)
        code, output = self.gate(base, head, {}, {"additions": [], "changes": []})
        self.assertFails((code, output), "inline", "mod:store::ladybug::keep")

    def test_file_module_beneath_an_inline_ancestor_is_loaded(self):
        main = "mod outer {\n    mod keep;\n}\n\npub fn stays() -> u32 {\n    1\n}\n"
        kept = "pub fn kept() -> u32 {\n    2\n}\n"
        base = self.make_root("base", main, {"outer/keep.rs": kept})
        head = self.make_root("head", main, {"outer/keep.rs": "use super::stays;\n\n" + kept})
        code, output = self.gate(
            base, head, {}, {"additions": self.additions(base, head), "changes": []}
        )
        self.assertEqual(code, 0, output)

    def test_added_super_glob_in_a_populated_module_fails(self):
        main = "mod keep;\n\npub fn stays() -> u32 {\n    1\n}\n"
        kept = "pub fn kept() -> u32 {\n    2\n}\n"
        base = self.make_root("base", main, {"keep.rs": kept})
        head = self.make_root("head", main, {"keep.rs": "use super::*;\n\n" + kept})
        code, output = self.gate(
            base, head, {}, {"additions": self.additions(base, head), "changes": []}
        )
        self.assertFails((code, output), "added import", "use:store::ladybug::keep::")

    def test_declaration_left_outside_an_inline_ancestor_fails(self):
        main = "mod outer {\n    mod keep;\n}\n\npub fn stays() -> u32 {\n    1\n}\n"
        kept = "pub fn kept() -> u32 {\n    2\n}\n"
        base = self.make_root("base", main, {"outer/keep.rs": kept})
        head = self.make_root(
            "head",
            main.replace("\n    mod keep;\n", ""),
            {"outer.rs": "mod keep;\n", "outer/keep.rs": kept},
        )
        code, output = self.gate(base, head, {}, {"additions": [], "changes": []})
        self.assertFails((code, output), "not reachable", "fn:store::ladybug::outer::keep::kept")

    def test_descendant_left_behind_by_a_moved_declaration_fails(self):
        kept = "pub fn kept() -> u32 {\n    2\n}\n"
        stays = "pub fn alpha_one() -> u32 {\n    1\n}\n"
        base = self.make_root("base", "mod keep;\n\n" + stays, {"keep.rs": kept})
        head = self.make_root(
            "head",
            "mod child;\n",
            {"child.rs": "mod keep;\n\n" + stays, "keep.rs": kept, "child/keep.rs": ""},
        )
        renames = {
            MOVED: MOVED_TO,
            "mod:store::ladybug::keep": "mod:store::ladybug::child::keep",
        }
        code, output = self.gate(
            base,
            head,
            renames,
            {"additions": self.additions(base, head, moves=tuple(renames.values())), "changes": []},
        )
        self.assertFails((code, output), "not reachable", "fn:store::ladybug::keep::kept")

    def test_macro_body_on_the_declaration_line_is_not_an_inline_mod(self):
        unrelated = "macro_rules! unrelated { () => { mod child {} }; } "
        base = self.make_root("base", INLINE_BASE + "\n" + unrelated + "\n")
        head = self.make_root(
            "head",
            INLINE_HEAD.replace("mod child { }", unrelated + "mod child;"),
            {"child.rs": "pub fn alpha_one() -> u32 {\n    1\n}\n"},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertEqual(code, 0, output)

    def test_raw_identifier_cfg_gate_fails(self):
        def raw(text):
            return text.replace("cfg(test)", "r#cfg(test)")

        base = self.make_root("base", raw(GATED_BASE), {"tests.rs": GATED_TESTS})
        head = self.make_root(
            "head",
            raw(GATED_HEAD),
            {
                "tests.rs": GATED_TESTS + "\nmod inner;\n",
                "tests/inner.rs": "use super::*;\n\npub fn moved_fn() -> u32 {\n    7\n}\n",
            },
        )
        moved = "fn:store::ladybug::moved_fn"
        moved_to = "fn:store::ladybug::tests::inner::moved_fn"
        renames = {moved: moved_to}
        code, output = self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=(moved_to,)),
                "changes": self.changes(base, head, renames, "claimed visibility-only"),
            },
        )
        self.assertFails((code, output), "gated module", moved_to)

    def test_pub_inside_an_attribute_is_not_visibility(self):
        main = "#[mypkg::attr(pub(crate))]\npub fn tagged() -> u32 {\n    1\n}\n"
        base = self.make_root("base", main)
        head = self.make_root("head", main.replace("attr(pub(crate))", "attr(pub)"))
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "claimed visibility-only")},
        )
        self.assertFails((code, output), "differ", "visibility")

    def test_inline_raw_identifier_mod_does_not_declare_a_file(self):
        base = self.make_root("base", INLINE_BASE)
        head = self.make_root(
            "head",
            INLINE_HEAD.replace("mod child", "mod r#child"),
            {"child.rs": "pub fn alpha_one() -> u32 {\n    1\n}\n"},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails((code, output), "orphan module", "child")

    def test_punctuation_jointness_is_not_visibility(self):
        main = "pub fn pick() -> u32 {\n    choose!(>>)\n}\n"
        base = self.make_root("base", main)
        head = self.make_root("head", main.replace("(>>)", "(> >)"))
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "claimed visibility-only")},
        )
        self.assertFails((code, output), "differ", "visibility")

    def test_rustfmt_trailing_comma_in_a_widened_signature_passes(self):
        main = "fn pick<F: Fn(u32) -> u32>(first_value: F, second_value: u32) -> u32 {\n    1\n}\n"
        wrapped = (
            "pub(super) fn pick<F: Fn(u32) -> u32>(\n    first_value: F,\n"
            "    second_value: u32,\n) -> u32 {\n    1\n}\n"
        )
        base = self.make_root("base", main)
        head = self.make_root("head", wrapped)
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "widened")},
            visibility={"fn:store::ladybug::pick": {"pick": "pub(super)"}},
        )
        self.assertEqual(code, 0, output)

    def test_rustfmt_trailing_comma_after_a_generic_parameter_passes(self):
        main = "fn pick(first_value: u32, logged: &mut Option<(u64, u64)>) {}\n"
        wrapped = (
            "pub(super) fn pick(\n    first_value: u32,\n"
            "    logged: &mut Option<(u64, u64)>,\n) {}\n"
        )
        base = self.make_root("base", main)
        head = self.make_root("head", wrapped)
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "widened")},
            visibility={"fn:store::ladybug::pick": {"pick": "pub(super)"}},
        )
        self.assertEqual(code, 0, output)

    def test_one_element_tuple_is_not_a_trailing_comma(self):
        main = "fn pick() -> (u32,) {\n    (1,)\n}\n"
        base = self.make_root("base", main)
        head = self.make_root("head", "pub(super) fn pick() -> (u32,) {\n    (1)\n}\n")
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "claimed visibility-only")},
        )
        self.assertFails((code, output), "differ", "visibility")

    def test_fn_inside_a_macro_does_not_open_a_signature(self):
        body = 'stringify!(fn fake);\n    let x = %s;\n    format!("{x:?}")\n}\n'
        main = "fn pick() -> String {\n    " + body % "(1,)"
        head_src = "pub(super) fn pick() -> String {\n    " + body % "(1)"
        base = self.make_root("base", main)
        head = self.make_root("head", head_src)
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "claimed visibility-only")},
        )
        self.assertFails((code, output), "differ", "visibility")

    def test_const_expression_in_generics_does_not_widen_the_signature(self):
        body = 'let _ = 2 > 1;\n    let x = %s;\n    format!("{x:?}")\n}\n'
        signature = "fn pick<T: Trait<{ 1 < 2 }>>() -> String {\n    "
        main = signature + body % "(1,)"
        head_src = "pub(super) " + signature + body % "(1)"
        base = self.make_root("base", main)
        head = self.make_root("head", head_src)
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "claimed visibility-only")},
        )
        self.assertFails((code, output), "differ", "visibility")

    # -- rule 8: added `mod` must carry no attributes ----------------------
    def test_cfg_test_mod_destination_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root(
            "head",
            HEAD_MAIN.replace("mod child;", "#[cfg(test)]\nmod child;"),
            {"child.rs": CHILD},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails(
            (code, output), "no attributes", "mod:store::ladybug::child"
        )

    # -- rule 6: unused entries, duplicate JSON keys ----------------------
    def test_unused_entries_fail(self):
        base, head, renames, additions = self.green()
        renames = dict(renames)
        renames["fn:store::ladybug::absent"] = "fn:store::ladybug::absent"
        additions = additions + [
            {"key": "use:store::ladybug::import#9", "hash": "0" * 64}
        ]
        base_items = self.inventory(base)
        changes = [
            {
                "from_key": "fn:store::ladybug::ghost",
                "to_key": "fn:store::ladybug::ghost",
                "from_hash": base_items[MOVED]["hash"],
                "to_hash": base_items[MOVED]["hash"],
                "reason": "ghost entry",
            }
        ]
        code, output = self.gate(
            base, head, renames, {"additions": additions, "changes": changes}
        )
        self.assertFails(
            (code, output), "unused move-map entry", "unused addition", "unused change"
        )

    def test_duplicate_json_keys_fail(self):
        base, head, renames, additions = self.green()
        old = next(iter(renames))
        raw = '{"renames": {%s: "%s", %s: "%s"}}' % (
            json.dumps(old),
            renames[old],
            json.dumps(old),
            renames[old],
        )
        code, output = self.gate(
            base, head, raw, {"additions": additions, "changes": []}
        )
        self.assertFails((code, output), "duplicate JSON key")

    def test_duplicate_delta_entries_fail(self):
        base, head, renames, additions = self.green()
        head_items = self.inventory(head)
        repeated = [
            {"key": "mod:store::ladybug::child", "hash": head_items["mod:store::ladybug::child"]["hash"]}
        ]
        code, output = self.gate(
            base, head, renames, {"additions": additions + repeated, "changes": []}
        )
        self.assertFails((code, output), "duplicate delta addition")

        base = self.make_root("base-narrowed", BASE_MAIN)
        head = self.make_root(
            "head-narrowed",
            BASE_MAIN.replace("    pub count: u32,", "    pub(crate) count: u32,"),
        )
        change = self.changes(base, head, {}, "narrowed")[0]
        code, output = self.gate(
            base, head, {}, {"additions": [], "changes": [change, change]}
        )
        self.assertFails((code, output), "duplicate delta change")

    def test_manifest_base_is_rejected(self):
        base, head, renames, additions = self.green()
        code, output = self.gate(
            base,
            head,
            renames,
            {"additions": additions, "changes": []},
            base_path=self.manifest(base),
        )
        self.assertFails((code, output), "--base must be a source root")

    # -- G-1: a nested slice, re-exported through a plain `mod` -------------
    def nested(self, name, root_main, migration, child):
        return self.make_root(name, root_main, {"migration.rs": migration, "migration/a.rs": child})

    def test_nested_first_slice_is_conserved(self):
        base = self.make_root("base", NESTED_BASE)
        head = self.nested("head", NESTED_ROOT, NESTED_MIGRATION, NESTED_A)
        code, output = self.gate(
            base,
            head,
            {NESTED_MOVED: NESTED_MOVED_TO},
            {"additions": self.additions(base, head, moves=(NESTED_MOVED_TO,)), "changes": []},
        )
        self.assertEqual(code, 0, output)
        self.assertIn("added: mod:store::ladybug::migration", output)
        self.assertIn("added: mod:store::ladybug::migration::a", output)
        self.assertIn("added: use:store::ladybug::import#1", output)
        self.assertIn("added: use:store::ladybug::migration::import#1", output)

    def test_nested_second_slice_appends_a_module(self):
        base = self.make_root("base", NESTED_ROOT_TWO, {"migration.rs": NESTED_MIGRATION, "migration/a.rs": NESTED_A})
        head = self.make_root(
            "head",
            NESTED_ROOT_THREE,
            {"migration.rs": NESTED_MIGRATION_TWO, "migration/a.rs": NESTED_A, "migration/b.rs": NESTED_B},
        )
        code, output = self.gate(
            base,
            head,
            {NESTED_MOVED_TWO: NESTED_MOVED_TWO_TO},
            {"additions": self.additions(base, head, moves=(NESTED_MOVED_TWO_TO,)), "changes": []},
        )
        self.assertEqual(code, 0, output)
        self.assertIn("added: mod:store::ladybug::migration::b", output)
        self.assertIn("added: use:store::ladybug::migration::import#2", output)

    def test_nested_pub_use_variant_is_conserved(self):
        root_main = NESTED_ROOT.replace("use self::migration::alpha_one;", "pub use self::migration::alpha_one;")
        migration = NESTED_MIGRATION.replace("pub(super) use", "pub use")
        base = self.make_root("base", NESTED_BASE)
        head = self.nested("head", root_main, migration, NESTED_A)
        code, output = self.gate(
            base,
            head,
            {NESTED_MOVED: NESTED_MOVED_TO},
            {"additions": self.additions(base, head, moves=(NESTED_MOVED_TO,)), "changes": []},
        )
        self.assertEqual(code, 0, output)

    def test_nested_cfg_test_pub_use_variant_is_conserved(self):
        root_main = NESTED_ROOT.replace(
            "use self::migration::alpha_one;", "#[cfg(test)]\npub use self::migration::alpha_one;"
        )
        migration = NESTED_MIGRATION.replace(
            "pub(super) use", "#[cfg(test)]\npub use"
        )
        base = self.make_root("base", NESTED_BASE)
        head = self.nested("head", root_main, migration, NESTED_A)
        code, output = self.gate(
            base,
            head,
            {NESTED_MOVED: NESTED_MOVED_TO},
            {"additions": self.additions(base, head, moves=(NESTED_MOVED_TO,)), "changes": []},
        )
        self.assertEqual(code, 0, output)

    def test_nested_slice_with_a_visible_mod_declaration_fails(self):
        migration = NESTED_MIGRATION.replace("mod a;", "pub(super) mod a;")
        base = self.make_root("base", NESTED_BASE)
        head = self.nested("head", NESTED_ROOT, migration, NESTED_A)
        code, output = self.gate(
            base,
            head,
            {NESTED_MOVED: NESTED_MOVED_TO},
            {"additions": self.additions(base, head, moves=(NESTED_MOVED_TO,)), "changes": []},
        )
        self.assertFails(
            (code, output), "changed item", NESTED_MOVED_TO, "the delta lists no change for it"
        )

    # -- G-4: an existing `use` item cannot be extended --------------------
    def test_extending_an_existing_use_item_fails(self):
        base_main = "use crate::store::ladybug::alpha_one;\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        head_main = "use crate::store::ladybug::{alpha_one, alpha_two};\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        base = self.make_root("base", base_main)
        head = self.make_root("head", head_main)
        base_items, head_items = self.inventory(base), self.inventory(head)
        key = "use:store::ladybug::import#1"
        code, output = self.gate(base, head, {}, {"additions": [], "changes": []})
        self.assertFails(
            (code, output),
            f"changed item: {key} hashes to {head_items[key]['hash']}, the base item to "
            f"{base_items[key]['hash']}, and the delta lists no change for it",
        )

    # -- G-2: no nested `mod.rs` under the store module --------------------
    def test_nested_mod_rs_destination_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root("head", HEAD_MAIN, {"child/mod.rs": CHILD})
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails((code, output), "mod.rs", "src/store/ladybug/child/mod.rs")

    # -- G-3: the expected-visibility file ---------------------------------
    def visible(self, head_main, visibility, base_main=BASE_MAIN):
        base = self.make_root("base", base_main)
        head = self.make_root("head", head_main)
        return self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "visibility only")},
            visibility=visibility,
        )

    def test_visibility_file_predicts_a_widening(self):
        code, output = self.visible(
            BASE_MAIN.replace("pub fn alpha_one", "pub(super) fn alpha_one"),
            {"fn:store::ladybug::alpha_one": {"alpha_one": "pub(super)"}},
            base_main=BASE_MAIN.replace("pub fn alpha_one", "fn alpha_one"),
        )
        self.assertEqual(code, 0, output)
        self.assertIn("change: fn:store::ladybug::alpha_one", output)

    def test_unlisted_widening_fails(self):
        code, output = self.visible(
            BASE_MAIN.replace("pub fn alpha_one", "pub(super) fn alpha_one"),
            {},
            base_main=BASE_MAIN.replace("pub fn alpha_one", "fn alpha_one"),
        )
        self.assertFails((code, output), "visibility", "alpha_one")

    def test_wider_than_the_visibility_file_fails(self):
        code, output = self.visible(
            BASE_MAIN,
            {"fn:store::ladybug::alpha_one": {"alpha_one": "pub(super)"}},
            base_main=BASE_MAIN.replace("pub fn alpha_one", "fn alpha_one"),
        )
        self.assertFails((code, output), "visibility", "alpha_one", "pub(super)")

    def test_unlisted_narrowing_fails(self):
        code, output = self.visible(
            BASE_MAIN.replace("pub fn alpha_one", "fn alpha_one"),
            {},
        )
        self.assertFails((code, output), "visibility", "alpha_one")

    def test_unlisted_field_widening_fails(self):
        code, output = self.visible(
            BASE_MAIN.replace("    pub count: u32,", "    pub(super) count: u32,"),
            {},
            base_main=BASE_MAIN.replace("    pub count: u32,", "    count: u32,"),
        )
        self.assertFails((code, output), "visibility", "count")

    def test_listed_field_left_unchanged_fails(self):
        code, output = self.visible(
            BASE_MAIN,
            {"struct:store::ladybug::Alpha": {"count": "pub(super)"}},
        )
        self.assertFails((code, output), "visibility", "count", "pub(super)")

    def test_visibility_entry_without_a_declaration_fails(self):
        code, output = self.visible(
            BASE_MAIN, {"struct:store::ladybug::Alpha": {"absent": "pub(super)"}}
        )
        self.assertFails((code, output), "unused visibility entry", "absent")

    def test_visibility_entry_for_an_unknown_item_fails(self):
        code, output = self.visible(
            BASE_MAIN, {"fn:store::ladybug::absent": {"absent": "pub(super)"}}
        )
        self.assertFails((code, output), "unused visibility entry", "fn:store::ladybug::absent")

    def test_malformed_visibility_file_fails(self):
        code, output = self.visible(BASE_MAIN, '{"fn:store::ladybug::alpha_one": "pub"}')
        self.assertFails((code, output), "malformed visibility")

    # -- R1: a record is pinned to its position, not only to its name ------
    def pair(self, base_main, head_main, visibility=None):
        base = self.make_root("base", base_main)
        head = self.make_root("head", head_main)
        return self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": self.changes(base, head, {}, "visibility only")},
            visibility=visibility,
        )

    def test_field_visibility_position_is_checked(self):
        code, output = self.pair(
            "pub struct Pair(pub u8, u8);\n", "pub struct Pair(u8, pub u8);\n"
        )
        self.assertFails((code, output), "visibility", "struct:store::ladybug::Pair")

    def test_field_visibility_position_is_checked_backwards(self):
        code, output = self.pair(
            "pub struct Pair(u8, pub u8);\n", "pub struct Pair(pub u8, u8);\n"
        )
        self.assertFails((code, output), "visibility", "struct:store::ladybug::Pair")

    def test_array_field_visibility_position_is_checked(self):
        code, output = self.pair(
            "pub struct Pair(pub [u8; 1], [u8; 1]);\n",
            "pub struct Pair([u8; 1], pub [u8; 1]);\n",
        )
        self.assertFails((code, output), "visibility", "struct:store::ladybug::Pair")

    def test_named_field_visibility_position_is_checked(self):
        code, output = self.pair(
            "pub struct Pair {\n    pub first: [u8; 1],\n    second: [u8; 1],\n}\n",
            "pub struct Pair {\n    first: [u8; 1],\n    pub second: [u8; 1],\n}\n",
        )
        self.assertFails((code, output), "visibility", "struct:store::ladybug::Pair")

    # -- R5: `--visibility` is not optional -------------------------------
    def test_verify_mode_requires_the_visibility_file(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root("head", BASE_MAIN)
        code, output = self.gate(
            base, head, {}, {"additions": [], "changes": []}, omit_visibility=True
        )
        self.assertFails((code, output), "missing --visibility")

    # -- R6: `pub (u8, u8)` is a visibility on a tuple type ---------------
    def test_type_change_after_pub_is_not_a_visibility_change(self):
        code, output = self.pair(
            "pub struct Pair(pub (u8, u8));\n", "pub struct Pair(pub (u8, u16));\n"
        )
        self.assertFails((code, output), "differ", "visibility")

    # -- R3: a rustfmt-wrapped `use` group keeps its meaning --------------
    def test_rustfmt_wrapped_use_group_passes(self):
        base_main = "use crate::store::ladybug::{alpha_one};\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        head_main = (
            "use crate::store::ladybug::{\n    alpha_one,\n};\n\n"
            "pub fn alpha_one() -> u32 {\n    1\n}\n"
        )
        code, output = self.pair(base_main, head_main)
        self.assertEqual(code, 0, output)

    def test_single_line_use_trailing_comma_still_differs(self):
        base_main = "use crate::store::ladybug::{alpha_one};\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        head_main = "use crate::store::ladybug::{alpha_one,};\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        code, output = self.pair(base_main, head_main)
        self.assertFails((code, output), "differ", "visibility")

    # -- F1: the dropped `use` comma is the one inside a wrapped brace -----
    def test_use_group_comma_needs_the_brace_on_its_own_line(self):
        base_main = "use crate::store::ladybug::{alpha_one};\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        head_main = "use crate::store::ladybug::{alpha_one,}\n;\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        code, output = self.pair(base_main, head_main)
        self.assertFails((code, output), "differ", "visibility")

    def test_doc_commented_use_group_wraps_and_passes(self):
        base_main = "/// the one import\nuse crate::store::ladybug::{alpha_one};\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        head_main = "/// the one import\nuse crate::store::ladybug::{\n    alpha_one,\n};\n\npub fn alpha_one() -> u32 {\n    1\n}\n"
        code, output = self.pair(base_main, head_main)
        self.assertEqual(code, 0, output)

    def test_nested_use_groups_wrap_and_pass(self):
        base_main = (
            "use crate::store::{ladybug::{alpha_one}, other::alpha_two};\n\n"
            "pub fn alpha_one() -> u32 {\n    1\n}\n\n"
            "pub fn alpha_two() -> u32 {\n    2\n}\n"
        )
        head_main = (
            "use crate::store::{\n    ladybug::{\n        alpha_one,\n    },\n"
            "    other::alpha_two,\n};\n\n"
            "pub fn alpha_one() -> u32 {\n    1\n}\n\n"
            "pub fn alpha_two() -> u32 {\n    2\n}\n"
        )
        code, output = self.pair(base_main, head_main)
        self.assertEqual(code, 0, output)

    # -- F2: docs and attributes do not hide a field's position ------------
    DOC_PAIR_BASE = "pub struct Pair(\n    /// first field\n    u8,\n    /// second field\n    u8,\n);\n"
    DOC_PAIR_HEAD = (
        "pub struct Pair(\n    /// first field\n    pub(super) u8,\n"
        "    /// second field\n    pub(super) u8,\n);\n"
    )

    def test_doc_commented_fields_cannot_share_one_type_name(self):
        code, output = self.pair(
            self.DOC_PAIR_BASE,
            self.DOC_PAIR_HEAD,
            {"struct:store::ladybug::Pair": {"u8": "pub(super)"}},
        )
        self.assertFails((code, output), "visibility", "Pair")

    def test_doc_commented_fields_are_named_by_position(self):
        code, output = self.pair(
            self.DOC_PAIR_BASE,
            self.DOC_PAIR_HEAD,
            {"struct:store::ladybug::Pair": {".0": "pub(super)", ".1": "pub(super)"}},
        )
        self.assertEqual(code, 0, output)

    def test_attributed_field_is_named_by_position(self):
        code, output = self.pair(
            "pub struct Pair(\n    #[allow(dead_code)]\n    u8,\n    u8,\n);\n",
            "pub struct Pair(\n    #[allow(dead_code)]\n    pub(super) u8,\n    u8,\n);\n",
            {"struct:store::ladybug::Pair": {".0": "pub(super)"}},
        )
        self.assertEqual(code, 0, output)

    # -- N2: an unnamed tuple field has no name of its own -----------------
    def test_unnamed_tuple_field_is_keyed_by_position(self):
        code, output = self.pair(
            "pub struct Audit<'a>(&'a std::sync::atomic::AtomicBool);\n",
            "pub struct Audit<'a>(pub(super) &'a std::sync::atomic::AtomicBool);\n",
            {"struct:store::ladybug::Audit": {".0": "pub(super)"}},
        )
        self.assertEqual(code, 0, output)

    def test_second_tuple_field_is_keyed_by_its_position(self):
        code, output = self.pair(
            "pub struct Pair(u8, u8);\n",
            "pub struct Pair(u8, pub u8);\n",
            {"struct:store::ladybug::Pair": {".1": "pub"}},
        )
        self.assertEqual(code, 0, output)

    def test_widening_a_method_before_a_public_one_passes(self):
        base_main = (
            "pub struct Widget {\n    pub label: u32,\n}\n\n"
            "impl Widget {\n    fn new() -> Self {\n        Widget { label: 0 }\n    }\n\n"
            '    pub fn message(&self) -> &\'static str {\n        "message"\n    }\n}\n'
        )
        code, output = self.pair(
            base_main,
            base_main.replace("    fn new()", "    pub(super) fn new()"),
            {"impl:store::ladybug::Widget::new,message": {"new": "pub(super)"}},
        )
        self.assertEqual(code, 0, output)

    # -- P3: a raw identifier is a name, not a keyword --------------------
    def test_raw_identifier_names_a_record(self):
        code, output = self.pair(
            "fn r#async() -> u32 {\n    1\n}\n",
            "pub(super) fn r#async() -> u32 {\n    1\n}\n",
            {"fn:store::ladybug::r#async": {"r#async": "pub(super)"}},
        )
        self.assertEqual(code, 0, output)

    # -- N3: a new `mod` carries no visibility ----------------------------
    def test_visible_mod_declaration_with_a_single_item_fails(self):
        base = self.make_root("base", BASE_MAIN)
        head = self.make_root(
            "head",
            BASE_MAIN.replace("\npub fn alpha_one() -> u32 {\n    1\n}\n", "")
            + "\npub(super) mod child;\n",
            {"child.rs": "pub fn alpha_one() -> u32 {\n    1\n}\n"},
        )
        renames = {MOVED: MOVED_TO}
        code, output = self.gate(
            base,
            head,
            renames,
            {
                "additions": self.additions(base, head, moves=(MOVED_TO,)),
                "changes": self.changes(base, head, renames, "visibility only"),
            },
        )
        self.assertFails(
            (code, output), "must carry no visibility", "mod:store::ladybug::child"
        )


REMOVAL_MOD = "mod:store::ladybug::x"
REMOVAL_USE = "use:store::ladybug::x::import#1"

# A test-only module emptied by a `removals` entry: the base declares
# `#[cfg(test)] mod x;`, and head deletes the declaration and the file.
REMOVAL_BASE = """\
pub struct Alpha {
    pub count: u32,
}

#[cfg(test)]
mod x;
"""

REMOVAL_HEAD = """\
pub struct Alpha {
    pub count: u32,
}
"""

REMOVAL_MODULE = """\
use super::*;
"""

REMOVAL_TEST_MODULE = """\
use super::*;

#[test]
fn probe() {}
"""


def load_move_module():
    spec = importlib.util.spec_from_file_location("verify_store_move", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


MOVE = load_move_module()


class RemovalTest(GateCase):
    # -- R7: `removals` only empties a test-only module ---------------------
    def make_root(self, name, main, children=None):
        root = self.tmp / name
        (root / "src" / "store").mkdir(parents=True)
        (root / "src" / "store" / "ladybug.rs").write_text(main, encoding="utf-8")
        for rel, text in (children or {}).items():
            path = root / "src" / "store" / "ladybug" / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        return root

    def inventory(self, root):
        items, _ = SPLIT._scan_root_with_tokens(str(root))
        return {item["key"]: item for item in items}

    def removal(self, base, key, from_hash=None):
        return {
            "key": key,
            "from_hash": from_hash
            if from_hash is not None
            else self.inventory(base)[key]["hash"],
            "reason": "the module is emptied",
        }

    def emptied(self, base_module=REMOVAL_BASE, child=REMOVAL_MODULE):
        base = self.make_root("base", base_module, {"x.rs": child})
        head = self.make_root("head", REMOVAL_HEAD)
        return base, head

    def test_emptied_test_module_and_its_use_are_removed(self):
        base, head = self.emptied()
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [
                    self.removal(base, REMOVAL_MOD),
                    self.removal(base, REMOVAL_USE),
                ],
            },
        )
        self.assertEqual(code, 0, output)

    def test_emptied_nested_module_is_removed(self):
        base = self.make_root(
            "base",
            REMOVAL_BASE,
            {"x.rs": "mod y;\n", "x/y.rs": "use super::*;\n"},
        )
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": ""})
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [
                    self.removal(base, "mod:store::ladybug::x::y"),
                    self.removal(base, "use:store::ladybug::x::y::import#1"),
                ],
            },
        )
        self.assertEqual(code, 0, output)

    def test_removing_a_module_does_not_drop_the_items_in_it(self):
        base, head = self.emptied(child=REMOVAL_TEST_MODULE)
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [
                    self.removal(base, REMOVAL_MOD),
                    self.removal(base, REMOVAL_USE),
                ],
            },
        )
        self.assertFails((code, output), "missing item", "fn:store::ladybug::x::probe")

    def test_module_is_removed_after_its_test_moves_out(self):
        main = REMOVAL_BASE + "\n#[cfg(test)]\nmod tests;\n"
        base = self.make_root("base", main, {"x.rs": REMOVAL_TEST_MODULE, "tests.rs": ""})
        head = self.make_root(
            "head",
            main.replace("#[cfg(test)]\nmod x;\n\n", ""),
            {"tests.rs": "mod area;\n", "tests/area.rs": "#[test]\nfn probe() {}\n"},
        )
        added = "mod:store::ladybug::tests::area"
        code, output = self.gate(
            base,
            head,
            {"fn:store::ladybug::x::probe": "fn:store::ladybug::tests::area::probe"},
            {
                "additions": [{"key": added, "hash": self.inventory(head)[added]["hash"]}],
                "changes": [],
                "removals": [
                    self.removal(base, REMOVAL_MOD),
                    self.removal(base, REMOVAL_USE),
                ],
            },
        )
        self.assertEqual(code, 0, output)

    def test_deletion_without_a_removal_entry_still_fails(self):
        base, head = self.emptied()
        code, output = self.gate(
            base, head, {}, {"additions": [], "changes": []}
        )
        self.assertFails((code, output), "missing item", REMOVAL_MOD)

    def test_removal_of_a_non_test_module_fails(self):
        base = self.make_root(
            "base",
            REMOVAL_BASE.replace("#[cfg(test)]\nmod x;", "mod prod;"),
            {"prod.rs": "pub fn keep() -> u32 {\n    1\n}\n"},
        )
        head = self.make_root("head", REMOVAL_HEAD)
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [self.removal(base, "mod:store::ladybug::prod")],
            },
        )
        self.assertFails(
            (code, output), "test-only", "mod:store::ladybug::prod"
        )

    def test_removal_of_a_fn_item_fails(self):
        base = self.make_root(
            "base", REMOVAL_BASE, {"x.rs": "pub fn probe() -> u32 {\n    1\n}\n"}
        )
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": ""})
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [
                    self.removal(base, "fn:store::ladybug::x::probe")
                ],
            },
        )
        self.assertFails(
            (code, output), "only 'mod' and 'use'", "fn:store::ladybug::x::probe"
        )

    def test_removal_of_a_use_from_a_module_that_still_holds_items_fails(self):
        base = self.make_root(
            "base",
            REMOVAL_BASE,
            {"x.rs": "use super::*;\n\npub fn probe() -> u32 {\n    1\n}\n"},
        )
        head = self.make_root(
            "head", REMOVAL_BASE, {"x.rs": "pub fn probe() -> u32 {\n    1\n}\n"}
        )
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [self.removal(base, REMOVAL_USE)],
            },
        )
        self.assertFails((code, output), "populated", REMOVAL_USE)

    def test_removal_of_a_root_test_use_fails(self):
        main = "pub struct Alpha {\n    pub count: u32,\n}\n\n#[cfg(test)]\nuse std::fmt::Display;\n"
        base = self.make_root("base", main)
        head = self.make_root("head", main.replace("use std::fmt::Display;\n", ""))
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [self.removal(base, "use:store::ladybug::import#1")],
            },
        )
        self.assertFails(
            (code, output), "root", "use:store::ladybug::import#1"
        )

    def test_removal_of_a_key_still_present_at_head_fails(self):
        base = self.make_root("base", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [self.removal(base, REMOVAL_MOD)],
            },
        )
        self.assertFails((code, output), "still", REMOVAL_MOD)

    def test_removal_of_a_module_whose_gate_changes_fails(self):
        base = self.make_root(
            "base", REMOVAL_BASE, {"x.rs": "pub fn probe() -> u32 {\n    1\n}\n"}
        )
        head = self.make_root(
            "head", REMOVAL_BASE.replace("#[cfg(test)]\nmod x;", "mod x;"), {"x.rs": ""}
        )
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [self.removal(base, REMOVAL_MOD)],
            },
        )
        self.assertFails((code, output), "still present", REMOVAL_MOD)

    def test_removal_plus_same_key_addition_fails(self):
        base, head = self.emptied()
        entry = self.removal(base, REMOVAL_MOD)
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [{"key": REMOVAL_MOD, "hash": entry["from_hash"]}],
                "changes": [],
                "removals": [entry],
            },
        )
        self.assertFails((code, output), "removal", REMOVAL_MOD)

    def test_removal_key_in_the_move_map_fails(self):
        base, head = self.emptied()
        code, output = self.gate(
            base,
            head,
            {REMOVAL_MOD: REMOVAL_MOD},
            {
                "additions": [],
                "changes": [],
                "removals": [self.removal(base, REMOVAL_MOD)],
            },
        )
        self.assertFails((code, output), "removal", REMOVAL_MOD)

    def test_removal_key_in_the_changes_list_fails(self):
        base, head = self.emptied()
        change = {
            "from_key": REMOVAL_MOD,
            "to_key": REMOVAL_MOD,
            "from_hash": self.inventory(base)[REMOVAL_MOD]["hash"],
            "to_hash": self.inventory(base)[REMOVAL_MOD]["hash"],
            "reason": "overlaps the removal",
        }
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [change],
                "removals": [self.removal(base, REMOVAL_MOD)],
            },
        )
        self.assertFails((code, output), "removal", REMOVAL_MOD)

    def test_removal_from_hash_mismatch_fails(self):
        base, head = self.emptied()
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [self.removal(base, REMOVAL_MOD, from_hash="f" * 64)],
            },
        )
        self.assertFails((code, output), "from_hash", REMOVAL_MOD)

    def test_unused_removal_entry_fails(self):
        base, head = self.emptied()
        removals = [
            self.removal(base, REMOVAL_MOD),
            self.removal(base, REMOVAL_USE),
            self.removal(base, "mod:store::ladybug::ghost", from_hash="a" * 64),
        ]
        code, output = self.gate(
            base, head, {}, {"additions": [], "changes": [], "removals": removals}
        )
        self.assertFails(
            (code, output), "unused removal", "mod:store::ladybug::ghost"
        )

    def test_duplicate_removal_entries_fail(self):
        base = self.make_root("base", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        entry = self.removal(base, REMOVAL_MOD)
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [entry, dict(entry)],
            },
        )
        self.assertFails((code, output), "duplicate", REMOVAL_MOD)

    def test_malformed_removal_entry_fails(self):
        base = self.make_root("base", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        entry = self.removal(base, REMOVAL_MOD)
        del entry["reason"]
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": [], "removals": [entry]},
        )
        self.assertFails((code, output), "malformed", REMOVAL_MOD)

    def test_non_list_removals_section_fails(self):
        base = self.make_root("base", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": [], "removals": {"key": REMOVAL_MOD}},
        )
        self.assertFails((code, output), "removals")

    def test_misspelt_removals_section_fails(self):
        base = self.make_root("base", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        code, output = self.gate(
            base,
            head,
            {},
            {"additions": [], "changes": [], "removel": []},
        )
        self.assertFails((code, output), "unknown")

    def test_unknown_top_level_key_fails(self):
        base = self.make_root("base", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        code, output = self.gate(
            base,
            head,
            {},
            {
                "additions": [],
                "changes": [],
                "removals": [],
                "notes": "an unknown section",
            },
        )
        self.assertFails((code, output), "unknown", "notes")

    def test_delta_metadata_keys_still_pass(self):
        base = self.make_root("base", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        head = self.make_root("head", REMOVAL_BASE, {"x.rs": REMOVAL_MODULE})
        code, output = self.gate(
            base,
            head,
            {},
            {
                "schema_version": 1,
                "issue": "885",
                "milestone": "m5",
                "base_commit": BASE_COMMIT,
                "description": "the metadata a delta may carry",
                "upstream": "owner/repository",
                "additions": [],
                "changes": [],
                "removals": [],
            },
        )
        self.assertEqual(code, 0, output)

    def test_load_delta_refuses_an_unknown_section(self):
        path = self.tmp / "d.json"
        path.write_text(
            json.dumps({"additions": [], "changes": [], "removel": []}),
            encoding="utf-8",
        )
        with self.assertRaises(MOVE.MoveError) as caught:
            MOVE.load_delta(path)
        self.assertIn("unknown", str(caught.exception))


class RealTreeTest(GateCase):
    """Moves the three M2a spans of the real tree, cut at the base commit.

    The base tree is `git archive BASE_COMMIT`, not the working tree, so the
    test keeps a real base after the M2a move lands.
    """

    def setUp(self):
        super().setUp()
        self.base = self.archive_base()
        self.items, self.tokens = SPLIT._scan_root_with_tokens(str(self.base))
        self.base_items = {item["key"]: item for item in self.items}

    def archive_base(self):
        archive = self.tmp / "base.tar"
        subprocess.run(
            [
                "git",
                "-C",
                str(REPO_ROOT),
                "archive",
                "--format=tar",
                f"--output={archive}",
                BASE_COMMIT,
                "src/store/ladybug.rs",
                "src/store/ladybug",
            ],
            check=True,
            capture_output=True,
        )
        base = self.tmp / "base"
        base.mkdir()
        with tarfile.open(archive) as tar:
            tar.extractall(base, filter="data")
        return base

    def span_of(self, first, last):
        return (
            self.base_items[first]["line"],
            max(token.line for token in self.tokens[last]),
        )

    def build_head(self):
        spans = [self.span_of(*keys) for keys in SPANS]
        self.assertEqual(spans, sorted(spans), spans)
        head = self.tmp / "head"
        shutil.copytree(self.base, head)
        lines = (self.base / "src" / "store" / "ladybug.rs").read_text(
            encoding="utf-8"
        ).splitlines(keepends=True)
        chunks = []
        for start, end in spans:
            chunk = lines[start - 1 : end]
            while chunk and not chunk[-1].strip():
                chunk.pop()
            chunks.append("".join(chunk).rstrip("\n"))
        kept = list(lines)
        for start, end in reversed(spans):
            del kept[start - 1 : end]
        (head / "src" / "store" / "ladybug" / "turn.rs").write_text(
            "use super::*;\n\n" + "\n\n".join(chunks) + "\n", encoding="utf-8"
        )
        cut = spans[0][0] - 1
        (head / "src" / "store" / "ladybug.rs").write_text(
            "".join(kept[:cut])
            + "mod turn;\n\nuse self::turn::{" + ", ".join(self.moved_names(spans)) + "};\n"
            + "".join(kept[cut:]),
            encoding="utf-8",
        )
        return head, spans

    def moved_names(self, spans):
        """The names the moved spans bind, which the root has to bind again.

        The root's own `impl` blocks still call these, so the slice re-exports
        them: a move that left the names behind would not compile.
        """
        names = set()
        for item in self.items:
            if item["module"] != "store::ladybug":
                continue
            if not any(start <= item["line"] <= end for start, end in spans):
                continue
            if item["kind"] not in NAMED_KINDS:
                continue
            names.add(item["key"].rsplit("::", 1)[-1])
        return sorted(names)

    def test_real_m2a_spans_move_is_conserved(self):
        head, spans = self.build_head()
        moved = [
            item
            for item in self.items
            if item["module"] == "store::ladybug"
            and any(start <= item["line"] <= end for start, end in spans)
        ]
        self.assertEqual(len(moved), 43)
        moved_kinds = {item["key"]: item["kind"] for item in moved}
        self.assertIn("impl", moved_kinds.values())
        self.assertIn("macro_call", moved_kinds.values())

        head_items, _ = SPLIT._scan_root_with_tokens(str(head))
        head_by_key = {item["key"]: item for item in head_items}
        by_hash = {}
        for key, item in head_by_key.items():
            by_hash.setdefault(item["hash"], []).append(key)

        # A moved item keeps its kind, its tail and its hash; only its module
        # changes. Macro calls whose sibling left the root take a new
        # discriminator, so they are matched by hash instead.
        renames = {}
        for key, item in self.base_items.items():
            if key in head_by_key:
                continue
            candidates = [
                other
                for other in by_hash.get(item["hash"], [])
                if other not in self.base_items
            ]
            self.assertEqual(
                len(candidates), 1, f"ambiguous move target for {key}: {candidates}"
            )
            renames[key] = candidates[0]
        for item in moved:
            target = renames.get(item["key"])
            self.assertIsNotNone(target, item["key"])
            self.assertEqual(head_by_key[target]["kind"], item["kind"])

        additions = [
            {"key": key, "hash": item["hash"]}
            for key, item in sorted(head_by_key.items())
            if key not in self.base_items and key not in set(renames.values())
        ]
        self.assertEqual(
            sorted(
                (head_by_key[entry["key"]]["kind"], head_by_key[entry["key"]]["module"])
                for entry in additions
            ),
            [
                ("mod", "store::ladybug"),
                ("use", "store::ladybug"),
                ("use", "store::ladybug::turn"),
            ],
        )

        code, output = self.gate(
            self.base, head, renames, {"additions": additions, "changes": []}
        )
        self.assertEqual(code, 0, output)
        self.assertIn("added: mod:store::ladybug::turn", output)
        self.assertIn(f"{len(renames)} moved", output)


class CiModeTest(GateCase):
    def setUp(self):
        super().setUp()
        self.repo = self.tmp / "repo"
        (self.repo / "src" / "store").mkdir(parents=True)
        (self.repo / "docs" / "superpowers" / "plans").mkdir(parents=True)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            BASE_MAIN, encoding="utf-8"
        )
        git(["init", "."], self.repo)
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "base"], self.repo)

    def write_tree(self, name, main, children):
        root = self.tmp / name
        (root / "src" / "store" / "ladybug").mkdir(parents=True, exist_ok=True)
        (root / "src" / "store" / "ladybug.rs").write_text(main, encoding="utf-8")
        for rel, text in children.items():
            (root / "src" / "store" / "ladybug" / rel).write_text(text, encoding="utf-8")
        return root

    def commit_slice(
        self,
        main,
        children,
        marker=None,
        delta=None,
        move_map=None,
        visibility=None,
        write_visibility=True,
        branch="slice",
    ):
        git(["checkout", "-b", branch], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(main, encoding="utf-8")
        for rel, text in children.items():
            path = self.repo / "src" / "store" / "ladybug" / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        if marker is not None:
            plans = self.repo / "docs" / "superpowers" / "plans"
            (plans / marker).write_text(
                json.dumps({"renames": move_map if move_map is not None else {}}),
                encoding="utf-8",
            )
            (plans / delta[0]).write_text(json.dumps(delta[1]), encoding="utf-8")
            if write_visibility:
                sibling = marker[: -len("-move-map.json")] + "-move-visibility.json"
                (plans / sibling).write_text(
                    json.dumps({} if visibility is None else visibility), encoding="utf-8"
                )
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "slice"], self.repo)

    def move_slice(
        self,
        main,
        children,
        base_main,
        renames,
        marker="2026-12-22-ladybug-test-move-map.json",
        delta_name="2026-12-22-ladybug-test-move-delta.json",
        visibility=None,
        write_visibility=True,
        branch="slice",
    ):
        base = self.write_tree("slice-base", base_main, {})
        head = self.write_tree("slice-head", main, children)
        base_items = {
            item["key"]: item for item in SPLIT._scan_root_with_tokens(str(base))[0]
        }
        additions = [
            {"key": item["key"], "hash": item["hash"]}
            for item in sorted(
                SPLIT._scan_root_with_tokens(str(head))[0],
                key=lambda item: item["key"],
            )
            if item["key"] not in base_items and item["key"] not in set(renames.values())
        ]
        self.commit_slice(
            main,
            children,
            marker=marker,
            delta=(delta_name, {"additions": additions, "changes": []}),
            move_map=renames,
            visibility=visibility,
            write_visibility=write_visibility,
            branch=branch,
        )

    def stage_move(
        self,
        child=CHILD,
        marker="2026-12-22-ladybug-test-move-map.json",
        delta_name="2026-12-22-ladybug-test-move-delta.json",
        visibility=None,
        write_visibility=True,
    ):
        self.move_slice(
            HEAD_MAIN,
            {"child.rs": child},
            BASE_MAIN,
            {MOVED: MOVED_TO},
            marker=marker,
            delta_name=delta_name,
            visibility=visibility,
            write_visibility=write_visibility,
        )

    def gate_ci(self):
        return run(
            ["ci", "--base-ref", "main", "--root", str(self.repo)], cwd=self.repo
        )

    def test_unrelated_edit_without_marker_passes(self):
        self.commit_slice(BASE_MAIN.replace("    2", "    3"), {})
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    def test_marker_with_correct_move_passes(self):
        self.stage_move()
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("conserved", output)

    # -- R2: the mod.rs ban does not depend on a marker --------------------
    def test_nested_mod_rs_without_a_marker_fails(self):
        self.commit_slice(HEAD_MAIN, {"child/mod.rs": CHILD})
        code, output = self.gate_ci()
        self.assertFails((code, output), "mod.rs", "src/store/ladybug/child/mod.rs")

    def test_nested_mod_rs_is_rejected_before_the_marker_is_read(self):
        self.stage_move(child="pub fn alpha_one() -> u32 {\n    1\n}\n")
        nested = self.repo / "src" / "store" / "ladybug" / "child" / "mod.rs"
        nested.parent.mkdir(parents=True, exist_ok=True)
        nested.write_text(CHILD, encoding="utf-8")
        (self.repo / "src" / "store" / "ladybug" / "child.rs").unlink()
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "use a nested module root"], self.repo)
        code, output = self.gate_ci()
        self.assertFails((code, output), "mod.rs", "src/store/ladybug/child/mod.rs")

    def test_marker_with_changed_body_fails(self):
        self.stage_move(child=CHILD.replace("    1", "    11"))
        code, output = self.gate_ci()
        self.assertNotEqual(code, 0, output)
        self.assertIn(MOVED_TO, output)

    def test_marker_with_space_and_non_ascii_name_passes(self):
        self.stage_move(
            marker="my sl\u00edce-move-map.json",
            delta_name="my sl\u00edce-move-delta.json",
        )
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("conserved", output)

    def test_deleted_marker_fails(self):
        plans = self.repo / "docs" / "superpowers" / "plans"
        names = (
            "2026-12-22-ladybug-test-move-map.json",
            "2026-12-22-ladybug-test-move-delta.json",
        )
        for name in names:
            (plans / name).write_text(
                json.dumps({"renames": {}, "additions": [], "changes": []}),
                encoding="utf-8",
            )
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "marker"], self.repo)
        self.stage_move(child=CHILD)
        for name in names:
            (plans / name).unlink()
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "slice drops its map"], self.repo)
        code, output = self.gate_ci()
        self.assertFails((code, output), "marker was deleted", names[0])

    def test_dirty_working_tree_is_ignored(self):
        self.stage_move()
        (self.repo / "src" / "store" / "ladybug" / "child.rs").unlink()
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("conserved", output)

    def test_marker_visibility_file_is_checked(self):
        self.stage_move(
            visibility={"fn:store::ladybug::child::alpha_one": {"alpha_one": "pub(super)"}}
        )
        code, output = self.gate_ci()
        self.assertFails((code, output), "visibility", "alpha_one")

    def test_marker_without_sibling_visibility_file_fails(self):
        self.stage_move(write_visibility=False)
        code, output = self.gate_ci()
        self.assertFails(
            (code, output),
            "has no sibling",
            "2026-12-22-ladybug-test-move-visibility.json",
        )

    # -- P1: a re-land into a retained, still-declared file ----------------
    def landed_slice(self, **kwargs):
        """Land the test slice on main and merge it."""
        self.stage_move(**kwargs)
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "slice"], self.repo)

    def child_file(self, text):
        path = self.repo / "src" / "store" / "ladybug" / "child.rs"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def test_reland_into_a_retained_declared_file_fails(self):
        self.landed_slice()
        git(["checkout", "-b", "emptied"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            REVERT_MAIN, encoding="utf-8"
        )
        self.child_file("")
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "empty the destination and keep the declaration"], self.repo)
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "emptied"], self.repo)
        git(["checkout", "-b", "reland"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            HEAD_MAIN, encoding="utf-8"
        )
        self.child_file(CHILD)
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "re-land the source only"], self.repo)
        code, output = self.gate_ci()
        self.assertFails(
            (code, output),
            "re-land",
            "src/store/ladybug/child.rs",
            "2026-12-22-ladybug-test-move-map.json",
        )

    def test_edit_in_a_retained_module_passes(self):
        self.landed_slice()
        git(["checkout", "-b", "edit"], self.repo)
        self.child_file(CHILD.replace("    1", "    11"))
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "tune the moved body"], self.repo)
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    def test_new_function_in_a_retained_module_passes(self):
        self.landed_slice()
        git(["checkout", "-b", "extra"], self.repo)
        self.child_file(CHILD + "\npub fn extra() -> u32 {\n    3\n}\n")
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "add an unrelated function"], self.repo)
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    # -- F3/F4: git path listings stay unquoted ----------------------------
    def test_nested_mod_rs_under_a_non_ascii_directory_fails(self):
        self.commit_slice(HEAD_MAIN, {"caf\u00e9/mod.rs": CHILD})
        code, output = self.gate_ci()
        self.assertFails(
            (code, output), "mod.rs", "src/store/ladybug/caf\u00e9/mod.rs"
        )

    def test_reland_over_a_non_ascii_retained_marker_fails(self):
        self.landed_slice(
            marker="my sl\u00edce-move-map.json",
            delta_name="my sl\u00edce-move-delta.json",
        )
        git(["checkout", "-b", "revert"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            BASE_MAIN, encoding="utf-8"
        )
        (self.repo / "src" / "store" / "ladybug" / "child.rs").unlink()
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "revert the source and keep the markers"], self.repo)
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "revert"], self.repo)
        git(["checkout", "-b", "reland"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            HEAD_MAIN, encoding="utf-8"
        )
        self.child_file(CHILD)
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "re-land the source only"], self.repo)
        code, output = self.gate_ci()
        self.assertFails(
            (code, output), "re-land", "src/store/ladybug/child.rs", "my sl\u00edce-move-map.json"
        )

    # -- F5: an added empty destination is still a destination -------------
    def test_reland_with_an_added_empty_destination_fails(self):
        self.landed_slice()
        git(["checkout", "-b", "revert"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            BASE_MAIN, encoding="utf-8"
        )
        (self.repo / "src" / "store" / "ladybug" / "child.rs").unlink()
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "revert the source and keep the markers"], self.repo)
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "revert"], self.repo)
        git(["checkout", "-b", "reland"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            HEAD_MAIN, encoding="utf-8"
        )
        self.child_file("")
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "re-land with an empty destination"], self.repo)
        code, output = self.gate_ci()
        self.assertFails(
            (code, output), "re-land", "src/store/ladybug/child.rs"
        )

    # -- P2: a retained marker keeps its siblings --------------------------
    def test_retained_marker_delta_removed_fails(self):
        self.landed_slice()
        git(["checkout", "-b", "drop-delta"], self.repo)
        (
            self.repo
            / "docs"
            / "superpowers"
            / "plans"
            / "2026-12-22-ladybug-test-move-delta.json"
        ).unlink()
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "drop the delta"], self.repo)
        code, output = self.gate_ci()
        self.assertFails(
            (code, output), "sibling", "2026-12-22-ladybug-test-move-delta.json"
        )

    def test_retained_marker_visibility_edited_fails(self):
        self.landed_slice()
        git(["checkout", "-b", "edit-visibility"], self.repo)
        (
            self.repo
            / "docs"
            / "superpowers"
            / "plans"
            / "2026-12-22-ladybug-test-move-visibility.json"
        ).write_text('{"fn:store::ladybug::child::alpha_one": {"alpha_one": ""}}\n', encoding="utf-8")
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "widen the recorded visibility"], self.repo)
        code, output = self.gate_ci()
        self.assertFails(
            (code, output), "sibling", "2026-12-22-ladybug-test-move-visibility.json"
        )

    def test_added_visibility_sibling_for_a_retained_marker_passes(self):
        self.landed_slice(write_visibility=False)
        git(["checkout", "-b", "add-visibility"], self.repo)
        (
            self.repo
            / "docs"
            / "superpowers"
            / "plans"
            / "2026-12-22-ladybug-test-move-visibility.json"
        ).write_text("{}\n", encoding="utf-8")
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "record the visibility for the merged marker"], self.repo)
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    # -- G-8: a re-land over a retained marker ------------------------------
    def reverted_main(self):
        """Land the move, then revert the source only and merge the revert."""
        self.stage_move()
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "slice"], self.repo)
        git(["checkout", "-b", "revert"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(BASE_MAIN, encoding="utf-8")
        (self.repo / "src" / "store" / "ladybug" / "child.rs").unlink()
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "revert the source and keep the markers"], self.repo)
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "revert"], self.repo)

    def reland(self):
        git(["checkout", "-b", "reland"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(HEAD_MAIN, encoding="utf-8")
        child = self.repo / "src" / "store" / "ladybug" / "child.rs"
        child.parent.mkdir(parents=True, exist_ok=True)
        child.write_text(CHILD, encoding="utf-8")

    def test_reland_over_a_retained_marker_fails(self):
        self.reverted_main()
        self.reland()
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "re-land the source only"], self.repo)
        code, output = self.gate_ci()
        self.assertFails(
            (code, output),
            "re-land",
            "src/store/ladybug/child.rs",
            "2026-12-22-ladybug-test-move-map.json",
        )

    def test_cosmetic_marker_edit_is_not_a_new_slice(self):
        marker = (
            self.repo
            / "docs"
            / "superpowers"
            / "plans"
            / "2026-12-22-ladybug-test-move-map.json"
        )
        self.stage_move()
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "slice"], self.repo)
        git(["checkout", "-b", "reindent"], self.repo)
        renames = json.loads(marker.read_text(encoding="utf-8"))["renames"]
        marker.write_text(
            json.dumps({"renames": renames}, indent=2) + "\n", encoding="utf-8"
        )
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "reindent the marker"], self.repo)
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    def test_reland_is_checked_when_another_marker_is_added(self):
        self.reverted_main()
        child = self.repo / "src" / "store" / "ladybug" / "child.rs"
        child.parent.mkdir(parents=True, exist_ok=True)
        child.write_text(CHILD, encoding="utf-8")
        self.move_slice(
            SECOND_HEAD,
            {"other.rs": OTHER},
            BASE_MAIN,
            {MOVED_TWO: MOVED_TWO_TO},
            marker="2026-12-22-ladybug-test2-move-map.json",
            delta_name="2026-12-22-ladybug-test2-move-delta.json",
            branch="slice2",
        )
        code, output = self.gate_ci()
        self.assertFails(
            (code, output),
            "re-land",
            "src/store/ladybug/child.rs",
            "2026-12-22-ladybug-test-move-map.json",
        )

    def identity_file(self):
        return self.repo / "src" / "store" / "ladybug" / "identity.rs"

    def landed_impl_slice(self):
        """Land a move whose only item is an `impl` block; return its marker."""
        plans = self.repo / "docs" / "superpowers" / "plans"
        base = self.write_tree("impl-base", IMPL_BASE, {})
        head = self.write_tree("impl-head", IMPL_HEAD, {"identity.rs": IMPL_IN_IDENTITY})
        base_items = {
            item["key"]: item for item in SPLIT._scan_root_with_tokens(str(base))[0]
        }
        head_items = {
            item["key"]: item for item in SPLIT._scan_root_with_tokens(str(head))[0]
        }
        impl_from = next(key for key in base_items if key.startswith("impl:"))
        impl_to = next(key for key in head_items if key.startswith("impl:"))
        # The key embeds `::` in its header, so a module cannot be cut off its end.
        self.assertFalse(impl_to.rsplit("::", 1)[0].endswith("ladybug::identity"), impl_to)
        marker = "2026-12-22-ladybug-impl-move-map.json"
        git(["checkout", "-b", "implslice"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(IMPL_HEAD, encoding="utf-8")
        identity = self.identity_file()
        identity.parent.mkdir(parents=True, exist_ok=True)
        identity.write_text(IMPL_IN_IDENTITY, encoding="utf-8")
        for kind, doc in (
            ("map", {"renames": {impl_from: impl_to}}),
            ("delta", {"additions": [], "changes": []}),
            ("visibility", {}),
        ):
            (plans / f"2026-12-22-ladybug-impl-move-{kind}.json").write_text(
                json.dumps(doc), encoding="utf-8"
            )
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "move the display impl"], self.repo)
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "implslice"], self.repo)
        return marker

    def test_reland_with_an_impl_only_destination_fails(self):
        marker = self.landed_impl_slice()
        identity = self.identity_file()
        git(["checkout", "-b", "implrevert"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(IMPL_BASE, encoding="utf-8")
        identity.unlink()
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "revert the source and keep the markers"], self.repo)
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "implrevert"], self.repo)
        git(["checkout", "-b", "implreland"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(IMPL_HEAD, encoding="utf-8")
        identity.parent.mkdir(parents=True, exist_ok=True)
        identity.write_text(IMPL_IN_IDENTITY, encoding="utf-8")
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "re-land the source only"], self.repo)
        code, output = self.gate_ci()
        self.assertFails((code, output), "re-land", "src/store/ladybug/identity.rs", marker)

    # -- a destination that returns without its source is not a re-land ------
    def commit_on_main(self, path, text, message):
        git(["checkout", "-b", message], self.repo)
        path.write_text(text, encoding="utf-8")
        git(["add", "-A"], self.repo)
        git(["commit", "-m", message], self.repo)

    def test_restoring_a_removed_moved_item_passes(self):
        self.stage_move()
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "slice"], self.repo)
        child = self.repo / "src" / "store" / "ladybug" / "child.rs"
        self.commit_on_main(child, "", "remove")
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "remove"], self.repo)
        self.commit_on_main(child, CHILD, "restore")
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    def test_removing_a_method_added_to_a_moved_impl_passes(self):
        self.landed_impl_slice()
        identity = self.identity_file()
        head, brace, tail = IMPL_IN_IDENTITY.rpartition("}")
        grown = head + "    fn extra(&self) {}\n" + brace + tail
        self.commit_on_main(identity, grown, "grow")
        git(["checkout", "main"], self.repo)
        git(["merge", "--ff-only", "grow"], self.repo)
        self.commit_on_main(identity, IMPL_IN_IDENTITY, "shrink")
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    def test_reland_with_new_marker_filenames_passes(self):
        plans = self.repo / "docs" / "superpowers" / "plans"
        self.reverted_main()
        self.reland()
        for kind in ("map", "delta", "visibility"):
            old = plans / f"2026-12-22-ladybug-test-move-{kind}.json"
            (plans / f"2026-12-22-ladybug-test-r2-move-{kind}.json").write_text(
                old.read_text(encoding="utf-8"), encoding="utf-8"
            )
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "re-land with new marker files"], self.repo)
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("conserved", output)


    # -- R3: a move with no armed marker -----------------------------------
    def commit_base(self, main, children, marker=False):
        store = self.repo / "src" / "store"
        (store / "ladybug.rs").write_text(main, encoding="utf-8")
        for rel, text in children.items():
            path = store / "ladybug" / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        if marker:
            plans = self.repo / "docs" / "superpowers" / "plans"
            for kind, doc in (
                ("map", {"renames": {}}),
                ("delta", {"additions": [], "changes": []}),
                ("visibility", {}),
            ):
                (plans / f"2026-01-01-old-move-{kind}.json").write_text(
                    json.dumps(doc), encoding="utf-8"
                )
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "more base"], self.repo)

    def assertUnmarked(self, result, *keys):
        self.assertFails(result, "unmarked move", *keys)

    def test_unmarked_move_to_a_new_file_fails(self):
        self.commit_slice(HEAD_MAIN, {"child.rs": CHILD})
        self.assertUnmarked(self.gate_ci(), MOVED, MOVED_TO)

    def test_unmarked_move_with_an_edited_body_fails(self):
        self.commit_slice(HEAD_MAIN, {"child.rs": CHILD.replace("    1", "    11")})
        self.assertUnmarked(self.gate_ci(), MOVED, MOVED_TO)

    def test_unmarked_move_to_an_existing_file_fails(self):
        other = "use super::*;\n\npub fn other() -> u32 {\n    9\n}\n"
        self.commit_base(BASE_MAIN + "\nmod child;\n", {"child.rs": other})
        self.commit_slice(
            HEAD_MAIN, {"child.rs": other + "\npub fn alpha_one() -> u32 {\n    1\n}\n"}
        )
        self.assertUnmarked(self.gate_ci(), MOVED, MOVED_TO)

    def test_unmarked_move_with_a_cosmetic_marker_edit_fails(self):
        self.commit_base(BASE_MAIN, {}, marker=True)
        git(["checkout", "-b", "slice"], self.repo)
        plans = self.repo / "docs" / "superpowers" / "plans"
        with (plans / "2026-01-01-old-move-map.json").open("a", encoding="utf-8") as handle:
            handle.write("\n")
        (self.repo / "src" / "store" / "ladybug.rs").write_text(HEAD_MAIN, encoding="utf-8")
        (self.repo / "src" / "store" / "ladybug").mkdir(exist_ok=True)
        (self.repo / "src" / "store" / "ladybug" / "child.rs").write_text(
            CHILD, encoding="utf-8"
        )
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "move"], self.repo)
        self.assertUnmarked(self.gate_ci(), MOVED, MOVED_TO)

    def test_unmarked_move_found_by_tokens_when_the_key_changes(self):
        calls = "m!(A);\n\nm!(B);\n"
        self.commit_base(BASE_MAIN + "\n" + calls, {})
        self.commit_slice(
            BASE_MAIN + "\nm!(A);\n\nmod child;\n", {"child.rs": "m!(B);\n"}
        )
        self.assertUnmarked(self.gate_ci(), "macro_call:store::ladybug::child::m!")

    def test_unmarked_move_into_a_partly_test_gated_module_fails(self):
        main = HEAD_MAIN.replace("mod child;", "#[cfg(any(test, unix))]\nmod child;")
        self.commit_slice(main, {"child.rs": CHILD})
        self.assertUnmarked(self.gate_ci(), MOVED, MOVED_TO)

    def test_test_file_split_without_a_marker_passes(self):
        main = BASE_MAIN + "\n#[cfg(test)]\nmod tests;\n"
        first = "#[test]\nfn first() {}\n"
        second = "#[test]\nfn second() {}\n"
        self.commit_base(main, {"tests.rs": first + "\n" + second})
        self.commit_slice(
            main, {"tests.rs": "mod more;\n\n" + first, "tests/more.rs": second}
        )
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)

    def test_deletion_beside_an_unrelated_new_file_passes(self):
        self.commit_slice(
            HEAD_MAIN.replace("pub(crate) use child::alpha_one;\n", ""),
            {"child.rs": "pub fn unrelated() -> u32 {\n    5\n}\n"},
        )
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    # -- R4: added imports that can change name resolution -----------------
    def assertImportRejected(self, main=HEAD_MAIN, child=CHILD):
        self.move_slice(main, {"child.rs": child}, BASE_MAIN, {MOVED: MOVED_TO})
        self.assertFails(self.gate_ci(), "added import", "use:store::ladybug::")

    def test_added_glob_import_fails(self):
        self.assertImportRejected(child="use std::collections::*;\n" + CHILD)

    def test_added_glob_reexport_fails(self):
        self.assertImportRejected(
            main=HEAD_MAIN.replace("child::alpha_one", "child::*")
        )

    def test_added_public_super_glob_fails(self):
        self.assertImportRejected(child=CHILD.replace("use super::*", "pub use super::*"))

    def test_attribute_on_the_allowed_glob_passes(self):
        self.move_slice(
            HEAD_MAIN,
            {"child.rs": "#[allow(unused_imports)]\n" + CHILD},
            BASE_MAIN,
            {MOVED: MOVED_TO},
        )
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)

    def test_added_renaming_import_fails(self):
        self.assertImportRejected(child="use std::fmt::Write as Sink;\n" + CHILD)


def run(args, cwd=None):
    proc = subprocess.run(
        [sys.executable, "-I", str(SCRIPT), *args],
        capture_output=True,
        text=True,
        cwd=str(cwd) if cwd else None,
    )
    return proc.returncode, proc.stdout + proc.stderr


if __name__ == "__main__":
    unittest.main()
