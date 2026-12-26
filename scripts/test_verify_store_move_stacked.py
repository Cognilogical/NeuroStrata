#!/usr/bin/env python3
"""`ci` mode for a change that stacks several move slices, one per commit."""
import importlib.util
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


def _load(path, name):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


MOVE = _load(HERE / "test_verify_store_move.py", "store_move_tests")
git = MOVE.git

SECOND_MAIN = """\
pub struct Alpha {
    pub count: u32,
}

mod child;
mod other;

pub(crate) use child::alpha_one;
pub(crate) use other::alpha_two;
"""

OTHER = """\
use super::*;

pub fn alpha_two() -> u32 {
    2
}
"""

SECOND = "fn:store::ladybug::alpha_two"
SECOND_TO = "fn:store::ladybug::other::alpha_two"


class CiStackedSlicesTest(MOVE.GateCase):
    """Borrows `CiModeTest`'s repository helpers without re-running its tests."""

    def setUp(self):
        super().setUp()
        self.repo = self.tmp / "repo"
        (self.repo / "src" / "store").mkdir(parents=True)
        (self.repo / "docs" / "superpowers" / "plans").mkdir(parents=True)
        (self.repo / "src" / "store" / "ladybug.rs").write_text(
            MOVE.BASE_MAIN, encoding="utf-8"
        )
        git(["init", "."], self.repo)
        git(["add", "-A"], self.repo)
        git(["commit", "-m", "base"], self.repo)
        git(["branch", "-M", "main"], self.repo)

    write_tree = MOVE.CiModeTest.write_tree
    commit_slice = MOVE.CiModeTest.commit_slice
    move_slice = MOVE.CiModeTest.move_slice
    stage_move = MOVE.CiModeTest.stage_move
    gate_ci = MOVE.CiModeTest.gate_ci

    def stage_second(self, other=OTHER, branch="second"):
        """Move `alpha_two` out, on top of the slice that moved `alpha_one`."""
        children = {"child.rs": MOVE.CHILD}
        base = self.write_tree("second-base", MOVE.HEAD_MAIN, children)
        head = self.write_tree(
            "second-head", SECOND_MAIN, {**children, "other.rs": OTHER}
        )
        base_keys = set(self.inventory(base))
        additions = [
            {"key": key, "hash": item["hash"]}
            for key, item in sorted(self.inventory(head).items())
            if key not in base_keys and key != SECOND_TO
        ]
        self.commit_slice(
            SECOND_MAIN,
            {"other.rs": other},
            marker="2026-12-23-second-move-map.json",
            delta=(
                "2026-12-23-second-move-delta.json",
                {"additions": additions, "changes": []},
            ),
            move_map={SECOND: SECOND_TO},
            branch=branch,
        )

    def commit_text(self, path, text, message="edit"):
        target = self.repo / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
        git(["add", "-A"], self.repo)
        git(["commit", "-m", message], self.repo)

    def test_each_stacked_slice_is_verified_against_its_parent(self):
        self.stage_move()
        self.stage_second()
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertEqual(output.count("items conserved"), 2, output)

    def test_an_unrelated_commit_between_the_slices_passes(self):
        self.stage_move()
        self.commit_text("docs/note.md", "note\n")
        self.stage_second()
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertIn("no store slice in this change", output)

    def test_a_changed_body_in_the_later_slice_fails(self):
        self.stage_move()
        self.stage_second(other=OTHER.replace("    2", "    22"))
        code, output = self.gate_ci()
        self.assertFails((code, output), SECOND_TO)

    def test_a_changed_body_in_the_earlier_slice_fails(self):
        self.stage_move(child=MOVE.CHILD.replace("    1", "    11"))
        self.stage_second()
        code, output = self.gate_ci()
        self.assertFails((code, output), MOVE.MOVED_TO)

    def test_an_unmarked_move_between_the_slices_fails(self):
        self.stage_move()
        self.commit_text(
            "src/store/ladybug.rs",
            MOVE.HEAD_MAIN.replace(
                "pub struct Alpha {\n    pub count: u32,\n}\n\n", ""
            ),
        )
        self.commit_text(
            "src/store/ladybug/child.rs",
            MOVE.CHILD + "\npub struct Alpha {\n    pub count: u32,\n}\n",
        )
        # One commit that both drops and gains the item is what the rule reads.
        git(["reset", "--soft", "HEAD~2"], self.repo)
        git(["commit", "-m", "unmarked move"], self.repo)
        self.commit_text("docs/note.md", "note\n")
        self.commit_slice(
            MOVE.HEAD_MAIN,
            {"child.rs": MOVE.CHILD},
            marker="2026-12-23-second-move-map.json",
            delta=("2026-12-23-second-move-delta.json", {"additions": [], "changes": []}),
            branch="second",
        )
        code, output = self.gate_ci()
        self.assertFails((code, output), "Alpha")

    def test_two_markers_in_one_commit_are_still_refused(self):
        self.stage_move()
        plans = self.repo / "docs" / "superpowers" / "plans"
        (plans / "2026-12-23-second-move-map.json").write_text(
            '{"renames": {}}', encoding="utf-8"
        )
        git(["add", "-A"], self.repo)
        git(["commit", "--amend", "--no-edit"], self.repo)
        self.commit_text("docs/note.md", "note\n")
        code, output = self.gate_ci()
        self.assertFails((code, output), "more than one move-map marker")

    def test_a_merge_commit_among_the_slices_is_refused(self):
        self.stage_move()
        git(["checkout", "-b", "side"], self.repo)
        self.commit_text("docs/side.md", "side\n")
        git(["checkout", "slice"], self.repo)
        git(["merge", "--no-ff", "-m", "merge side", "side"], self.repo)
        self.stage_second()
        code, output = self.gate_ci()
        self.assertFails((code, output), "merge commit")

    def test_the_merge_ref_a_pull_request_run_checks_out_passes(self):
        self.stage_move()
        self.stage_second()
        git(["checkout", "--detach", "main"], self.repo)
        git(["merge", "--no-ff", "-m", "merge the pull request", "second"], self.repo)
        code, output = self.gate_ci()
        self.assertEqual(code, 0, output)
        self.assertEqual(output.count("items conserved"), 2, output)


if __name__ == "__main__":
    unittest.main()
