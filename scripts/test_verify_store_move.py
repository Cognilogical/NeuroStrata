#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-move.py (TDD red-first)."""
import importlib.util
import json
import shutil
import subprocess
import sys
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

MOVED = "fn:store::ladybug::alpha_one"
MOVED_TO = "fn:store::ladybug::child::alpha_one"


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


class GateTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="store-move-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)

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

    def gate(self, base, head, renames, delta, base_as="manifest"):
        map_path = self.tmp / "move-map.json"
        map_path.write_text(
            renames if isinstance(renames, str) else json.dumps({"renames": renames}),
            encoding="utf-8",
        )
        delta_path = self.tmp / "move-delta.json"
        delta_path.write_text(
            delta if isinstance(delta, str) else json.dumps(delta), encoding="utf-8"
        )
        base_arg = str(self.manifest(base)) if base_as == "manifest" else str(base)
        return run(
            [
                "--base",
                base_arg,
                "--root",
                str(head),
                "--move-map",
                str(map_path),
                "--delta",
                str(delta_path),
            ]
        )

    def assertFails(self, result, *needles):
        code, output = result
        self.assertNotEqual(code, 0, f"gate passed unexpectedly:\n{output}")
        for needle in needles:
            self.assertIn(needle, output)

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
            base_as="root",
        )
        self.assertFails((code, output), "differ", "visibility", MOVED_TO)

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
            base, head, {}, {"additions": [], "changes": [change]}, base_as="root"
        )
        self.assertEqual(code, 0, output)
        self.assertIn("change: struct:store::ladybug::Alpha", output)

    # -- rule 5: destination module ---------------------------------------
    def test_move_into_populated_module_fails(self):
        base = self.make_root(
            "base",
            BASE_MAIN.replace("mod child;", "")
            + "\nmod child;\n",
            {"child.rs": "pub fn child_item() -> u32 {\n    0\n}\n"},
        )
        head = self.make_root(
            "head",
            HEAD_MAIN,
            {"child.rs": CHILD + "\npub fn child_item() -> u32 {\n    0\n}\n"},
        )
        code, output = self.gate(
            base,
            head,
            {MOVED: MOVED_TO},
            {"additions": self.additions(base, head, moves=(MOVED_TO,)), "changes": []},
        )
        self.assertFails((code, output), "populated module", "store::ladybug::child")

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


class RealTreeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="store-move-real-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def copy_tree(self, name):
        root = self.tmp / name
        (root / "src" / "store").mkdir(parents=True)
        shutil.copy2(
            REPO_ROOT / "src" / "store" / "ladybug.rs",
            root / "src" / "store" / "ladybug.rs",
        )
        shutil.copytree(
            REPO_ROOT / "src" / "store" / "ladybug", root / "src" / "store" / "ladybug"
        )
        return root

    def test_real_store_caller_move_is_conserved(self):
        base = self.copy_tree("base")
        head = self.copy_tree("head")
        items, _ = SPLIT._scan_root_with_tokens(str(base))
        root_items = sorted(
            (item for item in items if item["module"] == "store::ladybug"),
            key=lambda item: item["line"],
        )
        start = next(
            item["line"]
            for item in root_items
            if item["key"] == "struct:store::ladybug::StoreCaller"
        )
        after = next(
            item["line"]
            for item in root_items
            if item["line"] > start and item["key"].endswith("::LONG_TURN_WARN")
        )
        group = [
            item
            for item in root_items
            if start <= item["line"] < after
        ]
        self.assertGreaterEqual(len(group), 8)

        lines = (base / "src" / "store" / "ladybug.rs").read_text(
            encoding="utf-8"
        ).splitlines(keepends=True)
        cut = lines[start - 1 : after - 1]
        while cut and not cut[-1].strip():
            cut.pop()
        (head / "src" / "store" / "ladybug" / "caller.rs").write_text(
            "use super::*;\n\n" + "".join(cut), encoding="utf-8"
        )
        tail = (
            "mod caller;\n"
            "\n"
            "pub(crate) use caller::{\n"
            "    StoreCaller, as_current_caller, current_store_caller, in_background, with_store_caller,\n"
            "};\n"
        )
        (head / "src" / "store" / "ladybug.rs").write_text(
            "".join(lines[: start - 1]) + tail + "".join(lines[start - 1 + len(cut) :]),
            encoding="utf-8",
        )

        base_items = {item["key"]: item for item in items}
        head_items, _ = SPLIT._scan_root_with_tokens(str(head))
        head_by_key = {item["key"]: item for item in head_items}
        by_hash = {}
        for key, item in head_by_key.items():
            by_hash.setdefault(item["hash"], []).append(key)
        renames = {}
        for item in group:
            matches = [
                key
                for key in by_hash.get(item["hash"], [])
                if key != item["key"] and key.startswith(("fn:", "struct:", "impl:", "const:", "macro_call:"))
            ]
            self.assertEqual(
                len(matches), 1, f"ambiguous move target for {item['key']}: {matches}"
            )
            renames[item["key"]] = matches[0]
        # The root's other `tokio::task_local!` loses its sibling, so its key
        # gains no discriminator suffix; the move-map carries that rename and
        # the gate proves the hash is untouched.
        sibling = [
            item
            for item in base_items.values()
            if item["kind"] == "macro_call"
            and item["module"] == "store::ladybug"
            and item["line"] < start
        ]
        self.assertEqual(len(sibling), 1, sibling)
        matches = [
            key
            for key, item in head_by_key.items()
            if item["module"] == "store::ladybug"
            and item["kind"] == "macro_call"
            and item["hash"] == sibling[0]["hash"]
        ]
        self.assertEqual(len(matches), 1, matches)
        renames[sibling[0]["key"]] = matches[0]

        additions = [
            {"key": key, "hash": item["hash"]}
            for key, item in sorted(head_by_key.items())
            if key not in base_items and key not in set(renames.values())
        ]
        self.assertEqual(
            sorted(
                (head_by_key[entry["key"]]["kind"], head_by_key[entry["key"]]["module"])
                for entry in additions
            ),
            [("mod", "store::ladybug"), ("use", "store::ladybug"), ("use", "store::ladybug::caller")],
        )

        manifest = self.tmp / "base-manifest.json"
        SPLIT.write_manifest(list(base_items.values()), str(manifest))
        map_path = self.tmp / "move-map.json"
        map_path.write_text(json.dumps({"renames": renames}), encoding="utf-8")
        delta_path = self.tmp / "move-delta.json"
        delta_path.write_text(
            json.dumps({"additions": additions, "changes": []}), encoding="utf-8"
        )
        code, output = run(
            [
                "--base",
                str(manifest),
                "--root",
                str(head),
                "--move-map",
                str(map_path),
                "--delta",
                str(delta_path),
            ]
        )
        self.assertEqual(code, 0, output)
        self.assertIn("added: mod:store::ladybug::caller", output)
        self.assertIn(f"{len(renames)} moved", output)


class CiModeTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="store-move-ci-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.repo = self.tmp / "repo"
        (self.repo / "src" / "store").mkdir(parents=True)
        (self.repo / "docs" / "superpowers" / "plans").mkdir(parents=True)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            BASE_MAIN, encoding="utf-8"
        )
        git(["init", "."], self.repo)
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "base"], self.repo)

    def commit_slice(self, main, children, marker=None, delta=None):
        git(["checkout", "-b", "slice"], self.repo)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(main, encoding="utf-8")
        for rel, text in children.items():
            path = self.repo / "src" / "store" / "ladybug" / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        if marker is not None:
            (self.repo / "docs" / "superpowers" / "plans" / marker).write_text(
                json.dumps({"renames": {}}), encoding="utf-8"
            )
            (self.repo / "docs" / "superpowers" / "plans" / delta[0]).write_text(
                json.dumps(delta[1]), encoding="utf-8"
            )
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "slice"], self.repo)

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
        base = self.tmp / "base-root"
        (base / "src" / "store").mkdir(parents=True)
        (base / "src" / "store" / "ladybug.rs").write_text(BASE_MAIN, encoding="utf-8")
        head = self.tmp / "head-root"
        (head / "src" / "store" / "ladybug").mkdir(parents=True)
        (head / "src" / "store" / "ladybug.rs").write_text(HEAD_MAIN, encoding="utf-8")
        (head / "src" / "store" / "ladybug" / "child.rs").write_text(
            CHILD, encoding="utf-8"
        )
        base_items, _ = SPLIT._scan_root_with_tokens(str(base))
        head_items, _ = SPLIT._scan_root_with_tokens(str(head))
        base_by_key = {item["key"]: item for item in base_items}
        additions = [
            {"key": item["key"], "hash": item["hash"]}
            for item in sorted(head_items, key=lambda item: item["key"])
            if item["key"] not in base_by_key and item["key"] != MOVED_TO
        ]
        self.commit_slice(
            HEAD_MAIN,
            {"child.rs": CHILD},
            marker="2026-12-22-ladybug-test-move-map.json",
            delta=(
                "2026-12-22-ladybug-test-move-delta.json",
                {"additions": additions, "changes": []},
            ),
        )
        # The marker's map must name the move; `commit_slice` writes an empty
        # one, so rewrite it from the two inventories and amend.
        (self.repo / "docs" / "superpowers" / "plans" / "2026-12-22-ladybug-test-move-map.json").write_text(
            json.dumps({"renames": {MOVED: MOVED_TO}}), encoding="utf-8"
        )
        git(["add", "-A"], self.repo)
        git(["commit", "--amend", "-m", "slice"], self.repo)
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("conserved", output)

    def test_marker_with_changed_body_fails(self):
        self.commit_slice(
            HEAD_MAIN,
            {"child.rs": CHILD.replace("    1", "    11")},
            marker="2026-12-22-ladybug-test-move-map.json",
            delta=(
                "2026-12-22-ladybug-test-move-delta.json",
                {"additions": [], "changes": []},
            ),
        )
        (self.repo / "docs" / "superpowers" / "plans" / "2026-12-22-ladybug-test-move-map.json").write_text(
            json.dumps({"renames": {MOVED: MOVED_TO}}), encoding="utf-8"
        )
        git(["add", "-A"], self.repo)
        git(["commit", "--amend", "-m", "slice"], self.repo)
        code, output = self.gate_ci()
        self.assertNotEqual(code, 0, output)
        self.assertIn(MOVED_TO, output)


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
