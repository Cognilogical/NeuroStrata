#!/usr/bin/env python3
"""Self-test for scripts/verify-test-rename.py (TDD red-first, spec item 4.1).

The script lands in a later commit of the M5.1 tooling series, so running it
fails today: that is the red. What the checks below pin, from
docs/superpowers/specs/2026-12-25-ladybug-m51-tooling-design.md 4.1 and the
conventions in 3:

    python3 -I scripts/verify-test-rename.py \\
      --old-list OLD --new-list NEW \\
      --old-ignored OLD_IGNORED --new-ignored NEW_IGNORED \\
      --map MAP

    OLD, NEW, OLD_IGNORED, NEW_IGNORED
               cargo `-- --list` captures, one `<full path>: test` line per
               test; the `: test` suffix is stripped before comparing.
    MAP        {"schema_version": 1, "base_commit": "<sha>",
                "renames": {"<old full path>": "<new full path>"}}.

    Exit 0     every rule holds; the run prints
               `names: <n> mapped, <m> ignored`.
    Exit 1     a rule failed; one `error: <rule>: <detail>` line per problem.
    Exit 2     unusable input: a missing or empty list, a name repeated
               inside one list, or a malformed map.

Rules and the message prefix this file asserts for each: `unmapped:` an old
name with no map entry; `dropped: <old> -> <target>` a target absent from the
new list; `added: <new>` a new name no entry targets; `duplicate: <target>
from <a> and <b>` two olds sharing one target; `newly ignored:` and `no
longer ignored:` the mapped old-ignored set differing from the new-ignored
set; `stale map entry:` a map key absent from the old list.

Nothing is written: the tool reads five files and reports. No check here runs
cargo; a fixture is a temporary directory holding the four lists and the map,
driven once through the CLI.
"""
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-test-rename.py")
REPO_ROOT = Path(__file__).resolve().parents[1]

# The unrenamed tree holds 575 + 158 + 62 tests (spec 1, section 4.1 fixture 13).
REAL_TEST_COUNT = 795

A_OLD = "store::ladybug::tests::store_busy::a_read_behind_a_held_turn_is_busy"
A_NEW = "store::ladybug::tests::turn::busy_reads::a_read_behind_a_held_turn_is_busy"
B_OLD = "store::ladybug::tests::store_busy::a_write_past_the_deadline_fails"
B_NEW = "store::ladybug::tests::turn::write_deadline::a_write_past_the_deadline_fails"
C_OLD = "store::ladybug::tests::migration::a_failed_ddl_rolls_back"
C_NEW = "store::ladybug::tests::migration::journal::a_failed_ddl_rolls_back"
STALE_OLD = "store::ladybug::tests::store_busy::a_test_the_map_imagines"
STALE_NEW = "store::ladybug::tests::turn::busy_reads::a_test_the_map_imagines"

THREE_RENAMES = {A_OLD: A_NEW, B_OLD: B_NEW, C_OLD: C_NEW}


def require_script():
    """Every rule below is the CLI's, so a missing script must fail each test.

    Checked here rather than once per module so the report names every rule
    that is red, not one setup error: an interpreter that cannot open the
    script exits 2, which would otherwise read as a passing "unusable input".
    """
    if not SCRIPT.is_file():
        raise FileNotFoundError(
            f"{SCRIPT} is missing: item 4.1 ships it after this self-test, and "
            "every rule below needs the CLI"
        )


def run_cli(*args, cwd=None):
    require_script()
    return subprocess.run(
        [sys.executable, "-I", str(SCRIPT), *args],
        cwd=str(cwd if cwd is not None else REPO_ROOT),
        capture_output=True,
        text=True,
    )


class FixtureCase(unittest.TestCase):
    """A temporary directory holding the four lists and the map."""

    def setUp(self):
        directory = Path(tempfile.mkdtemp(prefix="verify-test-rename-"))
        self.addCleanup(shutil.rmtree, directory, ignore_errors=True)
        self.dir = directory
        self.old = directory / "old.txt"
        self.new = directory / "new.txt"
        self.old_ignored = directory / "old-ignored.txt"
        self.new_ignored = directory / "new-ignored.txt"
        self.map = directory / "map.json"

    def write_list(self, path, names):
        path.write_text(
            "".join(f"{name}: test\n" for name in names),
            encoding="utf-8",
        )

    def write_map(self, renames, schema_version=1):
        document = {
            "schema_version": schema_version,
            "base_commit": "675ca3eb",
            "renames": renames,
        }
        self.map.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")

    def install(
        self,
        old=(),
        new=(),
        old_ignored=(),
        new_ignored=(),
        renames=None,
    ):
        self.write_list(self.old, old)
        self.write_list(self.new, new)
        self.write_list(self.old_ignored, old_ignored)
        self.write_list(self.new_ignored, new_ignored)
        self.write_map(THREE_RENAMES if renames is None else renames)

    def verify(self):
        """The spec's command line, in the order 4.1 prints it."""
        return run_cli(
            "--old-list",
            str(self.old),
            "--new-list",
            str(self.new),
            "--old-ignored",
            str(self.old_ignored),
            "--new-ignored",
            str(self.new_ignored),
            "--map",
            str(self.map),
        )

    def output(self, result):
        return result.stdout + result.stderr

    def lines_starting(self, result, prefix):
        return [
            line
            for line in self.output(result).splitlines()
            if line.startswith(prefix)
        ]

    def assert_one_message(self, result, prefix):
        found = self.lines_starting(result, prefix)
        self.assertEqual(len(found), 1, msg=self.output(result))
        return found[0]

    def assert_rule_failed(self, result, prefix):
        self.assertEqual(result.returncode, 1, self.output(result))
        message = self.assert_one_message(result, prefix)
        self.assertTrue(message.startswith(prefix), message)
        return message

    def assert_unusable(self, result):
        self.assertEqual(result.returncode, 2, self.output(result))
        self.assertNotIn("Traceback", result.stderr)
        self.assertTrue(self.output(result).strip(), "exit 2 must say what is unusable")


class Clean(FixtureCase):
    def test_three_renames_pass(self):
        self.install(
            old=[A_OLD, B_OLD, C_OLD],
            new=[A_NEW, B_NEW, C_NEW],
            renames=THREE_RENAMES,
        )
        result = self.verify()
        output = self.output(result)
        self.assertEqual(result.returncode, 0, output)
        self.assertIn("names: 3 mapped, 0 ignored", result.stdout)

    def test_a_clean_run_prints_the_summary_and_no_error(self):
        self.install(
            old=[A_OLD, B_OLD, C_OLD],
            new=[A_NEW, B_NEW, C_NEW],
            renames=THREE_RENAMES,
        )
        result = self.verify()
        self.assertEqual(result.returncode, 0, self.output(result))
        self.assertEqual(self.lines_starting(result, "error:"), [])
        printed = [line for line in result.stdout.splitlines() if line.strip()]
        self.assertEqual(len(printed), 1, result.stdout)
        self.assertTrue(printed[0].startswith("names: "), printed[0])

    def test_a_mapped_ignored_test_is_counted_and_passes(self):
        self.install(
            old=[A_OLD],
            new=[A_NEW],
            old_ignored=[A_OLD],
            new_ignored=[A_NEW],
            renames={A_OLD: A_NEW},
        )
        result = self.verify()
        output = self.output(result)
        self.assertEqual(result.returncode, 0, output)
        self.assertIn("names: 1 mapped", result.stdout)
        self.assertIn("1 ignored", result.stdout)

    def test_a_clean_run_writes_nothing(self):
        self.install(
            old=[A_OLD, B_OLD, C_OLD],
            new=[A_NEW, B_NEW, C_NEW],
            renames=THREE_RENAMES,
        )
        before = {path.name: path.read_bytes() for path in self.dir.iterdir()}
        result = self.verify()
        self.assertEqual(result.returncode, 0, self.output(result))
        after = {path.name: path.read_bytes() for path in self.dir.iterdir()}
        self.assertEqual(before, after)


class Rules(FixtureCase):
    def test_a_target_missing_from_the_new_list_is_a_dropped_test(self):
        self.install(
            old=[A_OLD, B_OLD],
            new=[A_NEW],
            renames={A_OLD: A_NEW, B_OLD: B_NEW},
        )
        result = self.verify()
        self.assert_rule_failed(result, f"error: dropped: {B_OLD} -> {B_NEW}")

    def test_a_new_name_that_no_entry_targets_is_added(self):
        self.install(old=[A_OLD], new=[A_NEW, C_NEW], renames={A_OLD: A_NEW})
        result = self.verify()
        self.assert_rule_failed(result, f"error: added: {C_NEW}")

    def test_two_olds_sharing_one_target_are_a_duplicate(self):
        self.install(
            old=[A_OLD, B_OLD],
            new=[A_NEW],
            renames={A_OLD: A_NEW, B_OLD: A_NEW},
        )
        result = self.verify()
        message = self.assert_rule_failed(result, f"error: duplicate: {A_NEW} from ")
        self.assertIn(A_OLD, message)
        self.assertIn(B_OLD, message)

    def test_an_old_name_with_no_entry_is_unmapped(self):
        self.install(
            old=[A_OLD, B_OLD],
            new=[A_NEW, B_NEW],
            renames={A_OLD: A_NEW},
        )
        result = self.verify()
        self.assert_rule_failed(result, f"error: unmapped: {B_OLD}")

    def test_a_mapped_target_ignored_only_at_head_is_newly_ignored(self):
        self.install(
            old=[A_OLD],
            new=[A_NEW],
            old_ignored=[],
            new_ignored=[A_NEW],
            renames={A_OLD: A_NEW},
        )
        result = self.verify()
        self.assert_rule_failed(result, "error: newly ignored: ")

    def test_a_mapped_test_that_stops_being_ignored_is_no_longer_ignored(self):
        self.install(
            old=[A_OLD],
            new=[A_NEW],
            old_ignored=[A_OLD],
            new_ignored=[],
            renames={A_OLD: A_NEW},
        )
        result = self.verify()
        self.assert_rule_failed(result, "error: no longer ignored: ")

    def test_a_map_key_absent_from_the_old_list_is_a_stale_map_entry(self):
        self.install(
            old=[A_OLD],
            new=[A_NEW],
            renames={A_OLD: A_NEW, STALE_OLD: STALE_NEW},
        )
        result = self.verify()
        self.assert_rule_failed(result, f"error: stale map entry: {STALE_OLD}")


class UnusableInput(FixtureCase):
    """Exit 2 for input that cannot be used."""

    def test_a_name_repeated_inside_one_list_is_unusable(self):
        self.install(
            old=[A_OLD, A_OLD],
            new=[A_NEW],
            renames={A_OLD: A_NEW},
        )
        self.assert_unusable(self.verify())

    def test_an_empty_list_is_unusable(self):
        self.install(old=[], new=[A_NEW], renames={})
        self.assert_unusable(self.verify())

    def test_a_missing_list_is_unusable(self):
        self.install(old=[A_OLD], new=[A_NEW], renames={A_OLD: A_NEW})
        self.old.unlink()
        self.assert_unusable(self.verify())

    def test_a_map_without_renames_is_unusable(self):
        self.install(old=[A_OLD], new=[A_NEW], renames={A_OLD: A_NEW})
        self.map.write_text(
            json.dumps({"schema_version": 1, "base_commit": "675ca3eb"}) + "\n",
            encoding="utf-8",
        )
        self.assert_unusable(self.verify())


class RealTree(FixtureCase):
    """Fixture 13: the pair that proves the check fires on an unrenamed tree.

    The captures from `675ca3eb` are not in the tree and no check here runs
    cargo, so the pair carries the spec's own count instead of cargo output.
    """

    def test_an_unrenamed_tree_leaves_every_old_name_unmapped(self):
        names = [
            f"store::ladybug::tests::case_{index:04d}"
            for index in range(1, REAL_TEST_COUNT + 1)
        ]
        self.install(old=names, new=names, renames={})
        result = self.verify()
        self.assertEqual(result.returncode, 1, self.output(result))
        self.assertEqual(
            len(self.lines_starting(result, "error: unmapped: ")),
            REAL_TEST_COUNT,
        )

    def test_the_identity_map_passes_the_same_tree(self):
        names = [
            f"store::ladybug::tests::case_{index:04d}"
            for index in range(1, REAL_TEST_COUNT + 1)
        ]
        self.install(old=names, new=names, renames={name: name for name in names})
        result = self.verify()
        output = self.output(result)
        self.assertEqual(result.returncode, 0, output)
        self.assertIn("names: 795 mapped, 0 ignored", result.stdout)


class Cli(FixtureCase):
    def test_a_map_path_relative_to_the_working_directory_is_accepted(self):
        self.install(old=[A_OLD], new=[A_NEW], renames={A_OLD: A_NEW})
        result = run_cli(
            "--old-list",
            "old.txt",
            "--new-list",
            "new.txt",
            "--old-ignored",
            "old-ignored.txt",
            "--new-ignored",
            "new-ignored.txt",
            "--map",
            "map.json",
            cwd=self.dir,
        )
        self.assertEqual(result.returncode, 0, self.output(result))
        self.assertIn("names: 1 mapped, 0 ignored", result.stdout)

    def test_no_arguments_is_unusable_input(self):
        result = run_cli()
        self.assertEqual(result.returncode, 2, self.output(result))
        self.assertNotIn("Traceback", result.stderr)
        self.assertTrue(self.output(result).strip())


class IgnoredListRules(FixtureCase):
    """unmapped/added also cover the ignored lists."""

    def test_an_old_ignored_name_with_no_map_entry_is_unmapped(self):
        ignored = "store::ladybug::tests::ignored_with_no_map_entry"
        self.install(
            old=[A_OLD],
            new=[A_NEW],
            old_ignored=[ignored],
            renames={A_OLD: A_NEW},
        )
        result = self.verify()
        self.assert_rule_failed(result, f"error: unmapped: {ignored}")

    def test_a_new_ignored_name_no_entry_targets_is_added_even_off_the_runnable_list(self):
        added = "store::ladybug::tests::new_ignored_never_ran"
        self.install(
            old=[A_OLD],
            new=[A_NEW],
            new_ignored=[added],
            renames={A_OLD: A_NEW},
        )
        result = self.verify()
        self.assert_rule_failed(result, f"error: added: {added}")


class StrictJsonInputs(FixtureCase):
    """A repeated key in the map, or non-UTF-8 input, is exit 2."""

    def test_a_repeated_key_in_the_map_is_unusable(self):
        self.install(old=[A_OLD], new=[A_NEW], renames={A_OLD: A_NEW})
        self.map.write_text(
            '{"schema_version": 1, "renames": {"a": "b", "a": "c"}}\n',
            encoding="utf-8",
        )
        self.assert_unusable(self.verify())

    def test_a_non_utf8_map_is_unusable_without_a_traceback(self):
        self.install(old=[A_OLD], new=[A_NEW], renames={A_OLD: A_NEW})
        self.map.write_bytes(b'{"schema_version": 1, "renames": {"a": "\xff"}}')
        self.assert_unusable(self.verify())

    def test_a_non_utf8_list_is_unusable_without_a_traceback(self):
        self.install(old=[A_OLD], new=[A_NEW], renames={A_OLD: A_NEW})
        self.old.write_bytes(b"store::ladybug::tests::a: test\n\xff\n")
        self.assert_unusable(self.verify())


if __name__ == "__main__":
    unittest.main()
