#!/usr/bin/env python3
"""Self-test for scripts/gen-store-test-split.py check-table (TDD red-first).

The generator ships in the same commit as this file, so loading it fails until it
exists: that is the red. What the checks below pin, from
docs/superpowers/specs/2026-12-25-ladybug-m51-tooling-design.md 4.5 - "check-table
is read-only and is this commit's proof that the table is complete" - is:

    python3 -I scripts/gen-store-test-split.py check-table --root ROOT \\
        --assignments TABLE --areas AREAS

    --root         the repository whose store sources are read; the two other
                   paths resolve inside it, as in the spec's own invocation.
    Exit 0         every test in the sources has exactly one row, every row names
                   a test that exists, every destination is an area of AREAS of
                   the right shape, no two sources share a full path, every area
                   receives a row, every helper pin names a helper. The run ends
                   with a line `table: <n> tests, <n> areas, <n> files`.
    Exit 1         one rule failed; the rule is named (unassigned, unknown test,
                   bad destination, duplicate test name, empty area in table,
                   unknown helper) together with the row it concerns.
    Exit 2         the table or the areas file cannot be read or parsed.

Fixture repo (one throwaway tree per test, 4.5's "temp fixture repo, two sources,
one table"):

    src/store/ladybug.rs                     module root, holds the `mod` lines
    src/store/ladybug/tests.rs               module_root: three tests, one nested
    src/store/ladybug/store_migration.rs     sibling source: one test
    docs/features-api/store-areas.json                    the 4.4 schema, two areas
    docs/superpowers/plans/2026-12-25-ladybug-m51-test-assignments.json

Naming assumptions, stated because 4.5 pins the rules but not the derivation:

    * a test inside `mod x {}` in tests.rs has the full path
      `store::ladybug::tests::x::<name>`, exactly as 4.5 spells it;
    * a test at the top level of a sibling source file has the file's module
      path first: `store::ladybug::store_migration::<name>`, which is how the
      three sources reach 795 distinct paths today;
    * a destination is `<area>/<topic>`, and a single-file area takes the bare
      area name, so `turn` (a folder area) and `checkpoint/legacy` (a topic
      under a single-file area) are both `bad destination`;
    * 4.5 lists no rule name for a destination naming an area that does not
      exist, and its rule reads "every destination is an area of
      docs/features-api/store-areas.json of the right shape", so an unknown area is asserted
      as `bad destination` too;
    * the duplicate fixture collides an inline `mod shared {}` in tests.rs with
      the file `tests/shared.rs` of the same name - two sources, one full path,
      which is the only way two real files can reach the same path once
      `tests.rs` is the module root;
    * `files` in the output line is not pinned to a number: it counts the
      generator's destination files, which the helper-ownership rule in 4.5
      decides from helper bodies; only `tests`, `areas` and their format are.

The exit codes, the rule names and the output line are the contract here; the
`error:` prefix in front of a rule is not asserted, because 4.5 names the rules
without it.
"""
import importlib.util
import json
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("gen-store-test-split.py")

ROOT_SOURCE = "src/store/ladybug.rs"
MODULE_ROOT = "src/store/ladybug/tests.rs"
SIBLING_SOURCE = "src/store/ladybug/store_migration.rs"
AREAS = "docs/features-api/store-areas.json"
TABLE = "docs/superpowers/plans/2026-12-25-ladybug-m51-test-assignments.json"
PINNED_BASE = "675ca3eb"

PLAIN_TEST = "store::ladybug::tests::a_plain_test"
NESTED_TEST = (
    "store::ladybug::tests::store_busy"
    "::a_read_behind_a_held_turn_reports_busy_not_empty"
)
SIBLING_TEST = "store::ladybug::store_migration::migrates_legacy_rows"
SHARED_TEST = "store::ladybug::tests::shared::a_test_declared_once"
HELPER = "fn:store::ladybug::tests::seed_form_scan_fixture"

ROOT_FILE = """\
pub struct LadybugStore {
    count: u32,
}

impl LadybugStore {
    pub fn count(&self) -> u32 {
        self.count
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod store_migration;
"""

MODULE_ROOT_FILE = """\
use super::*;

fn seed_form_scan_fixture() -> u32 {
    1
}

#[test]
fn a_plain_test() {
    assert_eq!(seed_form_scan_fixture(), 1);
}

#[cfg(test)]
mod store_busy {
    use super::*;

    #[tokio::test]
    async fn a_read_behind_a_held_turn_reports_busy_not_empty() {
        assert_eq!(seed_form_scan_fixture(), 1);
    }
}
"""

SHARED_MODULE_ROOT_FILE = MODULE_ROOT_FILE + """
#[cfg(test)]
mod shared {
    use super::*;

    #[test]
    fn a_test_declared_once() {}
}
"""

SHARED_FILE = """\
use super::*;

#[test]
fn a_test_declared_once() {}
"""

SIBLING_FILE = """\
use super::*;

#[test]
fn migrates_legacy_rows() {}
"""

AREAS_FILE = {
    "schema_version": 1,
    "module_root": MODULE_ROOT,
    "root_test_modules": ["tests", "store_migration"],
    "areas": {
        "turn": {
            "test": "src/store/ladybug/tests/turn",
            "production": ["src/store/ladybug/turn.rs"],
            "sibling_modules": [],
            "untested": [],
        },
        "checkpoint": {
            "test": "src/store/ladybug/tests/checkpoint.rs",
            "production": ["src/store/ladybug/checkpoint.rs"],
            "sibling_modules": [],
            "untested": [],
        },
    },
}

TABLE_FILE = {
    "schema_version": 1,
    "pinned_base": PINNED_BASE,
    "tests": {
        PLAIN_TEST: "turn/basics",
        NESTED_TEST: "turn/busy_reads",
        SIBLING_TEST: "checkpoint",
    },
    "helpers": {HELPER: "common"},
}

TREE = {
    ROOT_SOURCE: ROOT_FILE,
    MODULE_ROOT: MODULE_ROOT_FILE,
    SIBLING_SOURCE: SIBLING_FILE,
    "src/store/ladybug/turn.rs": "pub fn turn_marker() {}\n",
    "src/store/ladybug/checkpoint.rs": "pub fn checkpoint_marker() {}\n",
    AREAS: json.dumps(AREAS_FILE, indent=2) + "\n",
    TABLE: json.dumps(TABLE_FILE, indent=2) + "\n",
}

GENERATOR = None


def load_generator():
    if not SCRIPT.is_file():
        raise FileNotFoundError(
            f"{SCRIPT} is missing: item 4.5 ships the generator with this "
            "self-test, and this self-test ships first"
        )
    spec = importlib.util.spec_from_file_location("gen_store_test_split", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    # Before 3.15, a module is looked up in sys.modules while it executes.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def generator():
    """The generator, loaded once. Its absence is what every test reports."""
    global GENERATOR
    if GENERATOR is None:
        GENERATOR = load_generator()
    return GENERATOR


def write(root, files):
    for rel, text in files.items():
        path = root / rel
        if text is None:
            path.unlink()
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")


def run(root, *args):
    result = subprocess.run(
        [sys.executable, "-I", str(SCRIPT), *args],
        cwd=str(root),
        capture_output=True,
        text=True,
    )
    return result.returncode, result.stdout + result.stderr


def table_with(**overrides):
    table = json.loads(json.dumps(TABLE_FILE))
    table.update(overrides)
    return table


def areas_with(*names):
    areas = json.loads(json.dumps(AREAS_FILE))
    for name in names:
        areas["areas"][name] = {
            "test": f"src/store/ladybug/tests/{name}.rs",
            "production": [f"src/store/ladybug/{name}.rs"],
            "sibling_modules": [],
            "untested": [],
        }
    return areas


class ScriptShape(unittest.TestCase):
    def test_the_generator_loads_without_running_a_subcommand(self):
        # spec 4.5 has `write` import the guard's parser by path, so a script
        # that parsed argv or exited on import could not be reused that way.
        self.assertIs(sys.modules["gen_store_test_split"], generator())


class FixtureCase(unittest.TestCase):
    """A throwaway repository holding two store sources and one table."""

    def setUp(self):
        generator()
        self.root = Path(tempfile.mkdtemp(prefix="gen-store-test-split-"))
        self.addCleanup(shutil.rmtree, self.root, True)
        write(self.root, TREE)

    def write_table(self, table):
        write(self.root, {TABLE: json.dumps(table, indent=2) + "\n"})

    def write_areas(self, areas):
        write(self.root, {AREAS: json.dumps(areas, indent=2) + "\n"})

    def files(self):
        return {
            str(path.relative_to(self.root)): path.read_bytes()
            for path in sorted(self.root.rglob("*"))
            if path.is_file()
        }

    def check(self, assignments=TABLE, areas=AREAS):
        return run(
            self.root,
            "check-table",
            "--root",
            ".",
            "--assignments",
            assignments,
            "--areas",
            areas,
        )

    def assertPasses(self, result, tests=3, areas=2):
        code, output = result
        self.assertEqual(code, 0, output)
        self.assertNotIn("Traceback", output)
        match = re.search(
            r"(?m)^table: (\d+) tests, (\d+) areas, (\d+) files$", output
        )
        self.assertIsNotNone(match, f"no `table:` line:\n{output}")
        self.assertEqual(int(match.group(1)), tests, output)
        self.assertEqual(int(match.group(2)), areas, output)
        self.assertGreater(int(match.group(3)), 0, output)

    def assertFails(self, result, rule, *details, code=1):
        actual, output = result
        self.assertEqual(actual, code, output)
        self.assertNotIn("Traceback", output)
        self.assertIn(rule, output)
        for detail in details:
            self.assertIn(detail, output)

    def assertUnusable(self, result):
        code, output = result
        self.assertEqual(code, 2, output)
        self.assertNotIn("Traceback", output)
        self.assertIn("error", output)


class CompleteTable(FixtureCase):
    def test_a_complete_table_passes_and_counts_tests_and_areas(self):
        self.assertPasses(self.check(), tests=3, areas=2)

    def test_two_runs_of_one_tree_are_byte_identical(self):
        first = self.check()
        second = self.check()
        self.assertPasses(first)
        self.assertEqual(first, second)

    def test_check_table_writes_nothing(self):
        before = self.files()
        self.assertPasses(self.check())
        self.assertEqual(before, self.files())


class TableRules(FixtureCase):
    def test_a_nested_test_with_no_row_is_unassigned_under_its_full_path(self):
        table = table_with()
        del table["tests"][NESTED_TEST]
        self.write_table(table)
        self.assertFails(self.check(), "unassigned", NESTED_TEST)

    def test_a_sibling_test_with_no_row_is_unassigned_under_its_file_module(self):
        table = table_with()
        del table["tests"][SIBLING_TEST]
        self.write_table(table)
        self.assertFails(self.check(), "unassigned", SIBLING_TEST)

    def test_a_row_naming_a_test_that_does_not_exist_is_refused(self):
        table = table_with()
        table["tests"]["store::ladybug::tests::no_such_test"] = "turn/basics"
        self.write_table(table)
        self.assertFails(self.check(), "unknown test", "no_such_test")

    def test_two_sources_sharing_a_full_path_are_refused(self):
        write(
            self.root,
            {
                MODULE_ROOT: SHARED_MODULE_ROOT_FILE,
                "src/store/ladybug/tests/shared.rs": SHARED_FILE,
            },
        )
        table = table_with()
        table["tests"][SHARED_TEST] = "turn/basics"
        self.write_table(table)
        self.assertFails(self.check(), "duplicate test name", "shared")

    def test_an_area_that_receives_no_row_is_refused(self):
        self.write_areas(areas_with("intake"))
        write(
            self.root,
            {"src/store/ladybug/tests/intake.rs": "fn intake_helper() {}\n"},
        )
        self.assertFails(self.check(), "empty area in table", "intake")

    def test_a_helper_pin_naming_no_helper_is_refused(self):
        table = table_with()
        table["helpers"] = {"fn:store::ladybug::tests::no_such_helper": "common"}
        self.write_table(table)
        self.assertFails(self.check(), "unknown helper", "no_such_helper")


class UnplaceableTests(FixtureCase):
    def test_a_test_written_inside_a_macro_is_not_silently_left_behind(self):
        path = self.root / MODULE_ROOT
        path.write_text(
            path.read_text(encoding="utf-8")
            + "\nmacro_rules! generated {\n    () => {\n        #[test]\n"
            "        fn made_by_a_macro() {}\n    };\n}\ngenerated!();\n",
            encoding="utf-8",
        )
        self.assertFails(self.check(), "unplaceable test", "tests.rs")


class TestAttributeSpellings(FixtureCase):
    def test_a_test_under_any_spelling_needs_a_row(self):
        original = (self.root / MODULE_ROOT).read_text(encoding="utf-8")
        for attribute in ('#[tokio::test(flavor = "current_thread")]', "#[::tokio::test]"):
            with self.subTest(attribute=attribute):
                write(
                    self.root,
                    {MODULE_ROOT: f"{original}\n{attribute}\nasync fn spelled() {{}}\n"},
                )
                self.assertFails(self.check(), "unassigned", "spelled")


    def test_a_test_behind_another_attribute_is_counted_once(self):
        original = (self.root / MODULE_ROOT).read_text(encoding="utf-8")
        write(
            self.root,
            {MODULE_ROOT: f"{original}\n#[cfg(unix)]\n#[test]\nfn gated() {{}}\n"},
        )
        result = self.check()
        self.assertFails(result, "unassigned", "gated")
        self.assertNotIn("unplaceable test", result[1])


class DestinationRules(FixtureCase):
    def test_a_destination_in_an_area_the_areas_file_does_not_list_is_refused(self):
        table = table_with()
        table["tests"][PLAIN_TEST] = "tools/basics"
        self.write_table(table)
        self.assertFails(self.check(), "bad destination", "tools/basics")

    def test_a_topic_under_a_single_file_area_is_refused(self):
        table = table_with()
        table["tests"][SIBLING_TEST] = "checkpoint/legacy"
        self.write_table(table)
        self.assertFails(self.check(), "bad destination", "checkpoint/legacy")

    def test_a_bare_name_for_a_folder_area_is_refused(self):
        table = table_with()
        table["tests"][PLAIN_TEST] = "turn"
        self.write_table(table)
        self.assertFails(self.check(), "bad destination", PLAIN_TEST, "turn")


    def test_an_empty_topic_under_a_folder_area_is_refused(self):
        table = table_with()
        table["tests"][PLAIN_TEST] = "turn/"
        self.write_table(table)
        self.assertFails(self.check(), "bad destination", PLAIN_TEST)

    def test_a_second_row_for_the_same_test_is_refused(self):
        table = table_with()
        self.write_table(table)
        path = self.root / TABLE
        repeated = f'"tests": {{{json.dumps(PLAIN_TEST)}: "no-such-area", '
        written = path.read_text(encoding="utf-8")
        path.write_text(written.replace('"tests": {', repeated, 1), encoding="utf-8")
        self.assertFails(self.check(), "duplicate row", PLAIN_TEST)


class UnusableInput(FixtureCase):
    """Exit 2 for input that cannot be used; 4.5 pins the code, not the wording."""

    def test_a_missing_table_is_exit_two(self):
        self.assertUnusable(
            self.check(assignments="docs/superpowers/plans/absent-assignments.json")
        )

    def test_a_table_that_is_not_json_is_exit_two(self):
        write(self.root, {TABLE: '{"schema_version": 1, "tests":'})
        self.assertUnusable(self.check())

    def test_a_missing_areas_file_is_exit_two(self):
        self.assertUnusable(self.check(areas="docs/no-store-areas.json"))

    def test_an_areas_file_that_is_not_json_is_exit_two(self):
        write(self.root, {AREAS: "["})
        self.assertUnusable(self.check())


class RootModuleAndSiblingRules(FixtureCase):
    """sibling_modules must sit in root_test_modules; both keys are required."""

    def areas_doc(self):
        return json.loads(json.dumps(AREAS_FILE))

    def test_a_sibling_module_outside_root_test_modules_fails(self):
        areas = self.areas_doc()
        areas["areas"]["turn"]["sibling_modules"] = ["not_a_root_module"]
        self.write_areas(areas)
        self.assertFails(self.check(), "sibling", "not_a_root_module", code=1)

    def test_a_sibling_module_in_root_test_modules_passes(self):
        areas = self.areas_doc()
        areas["root_test_modules"].append("extra_sibling")
        areas["areas"]["turn"]["sibling_modules"] = ["extra_sibling"]
        self.write_areas(areas)
        self.assertPasses(self.check())

    def test_a_missing_root_test_modules_is_exit_two(self):
        areas = self.areas_doc()
        del areas["root_test_modules"]
        self.write_areas(areas)
        self.assertUnusable(self.check())

    def test_a_missing_module_root_is_exit_two(self):
        areas = self.areas_doc()
        del areas["module_root"]
        self.write_areas(areas)
        self.assertUnusable(self.check())


class UnscannableSources(FixtureCase):
    """include! hides source from the scan: exit 2."""

    def test_an_include_macro_in_a_source_is_exit_two(self):
        write(self.root, {SIBLING_SOURCE: SIBLING_FILE + '\ninclude!("gen.rs");\n'})
        self.assertUnusable(self.check())

    def test_an_include_macro_inside_a_fn_body_is_exit_two(self):
        write(
            self.root,
            {
                SIBLING_SOURCE: SIBLING_FILE
                + '\npub fn with_include() -> i32 {\n    include!("gen.rs");\n    1\n}\n'
            },
        )
        self.assertUnusable(self.check())


class StrictJsonInputs(FixtureCase):
    """Dup keys and non-UTF-8 are exit 2; the table keeps `duplicate row`."""

    def test_a_repeated_key_in_the_areas_file_is_exit_two(self):
        text = (self.root / AREAS).read_text(encoding="utf-8")
        write(
            self.root,
            {AREAS: text.replace('"schema_version": 1', '"schema_version": 1, "schema_version": 2', 1)},
        )
        self.assertUnusable(self.check())

    def test_a_non_utf8_areas_file_is_exit_two(self):
        (self.root / AREAS).write_bytes(b'{"schema_version": 1, "areas": {}, "m": "\xff"}')
        self.assertUnusable(self.check())

    def test_a_non_utf8_table_is_exit_two(self):
        (self.root / TABLE).write_bytes(b'{"schema_version": 1, "tests": {"a": "\xff"}}')
        self.assertUnusable(self.check())


class RawAttributeSpellings(FixtureCase):
    def test_a_raw_test_attribute_needs_a_row(self):
        original = (self.root / MODULE_ROOT).read_text(encoding="utf-8")
        write(self.root, {MODULE_ROOT: f"{original}\n#[r#test]\nfn raw_spelled() {{}}\n"})
        self.assertFails(self.check(), "unassigned", "raw_spelled")


if __name__ == "__main__":
    unittest.main()
