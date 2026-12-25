#!/usr/bin/env python3
"""Self-test for scripts/gen-store-test-split.py (TDD red-first).

Two halves: `check-table`, the read-only proof that the assignment table is
complete, and `write`, the split itself. The `write` cases at the end pin the
order 4.5 fixes (emit, delete, rustfmt, then the artifacts), the refusal rules
(an existing destination, a failing table, rustfmt absent or failing), byte
identity between two runs, and the four artifacts: the rename map, the registry
rewrite with its supersets file, the areas-file edit and the generated index.
The move-gate marker triplet is explicitly *not* written here.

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
use serde_json::json;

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
            "production": ["src/store/ladybug.rs", "src/store/ladybug/turn.rs"],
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


# ---------------------------------------------------------------------------
# write
# ---------------------------------------------------------------------------

REGISTRY = "eval/registry.json"
RENAME_MAP = "docs/superpowers/plans/2026-12-20-ladybug-test-rename-map.json"
SUPERSETS = "docs/superpowers/plans/2026-12-25-ladybug-m51-suite-supersets.json"
INDEX = "docs/features-api/store-index.md"

PLAIN_NEW = "store::ladybug::tests::turn::basics::a_plain_test"
NESTED_NEW = (
    "store::ladybug::tests::turn::busy_reads"
    "::a_read_behind_a_held_turn_reports_busy_not_empty"
)
SIBLING_NEW = "store::ladybug::tests::checkpoint::migrates_legacy_rows"

BUSY_COMMAND = (
    "cargo test --locked --bin neurostrata-mcp store::ladybug::tests::store_busy"
    " -- --test-threads=1"
)
EXACT_COMMAND = (
    "cargo test --locked --bin neurostrata-mcp "
    "store::ladybug::store_migration::migrates_legacy_rows -- --exact --test-threads=1"
)
BROAD_COMMAND = (
    "cargo test --locked --bin neurostrata-mcp store::ladybug::tests -- --test-threads=1"
)

REGISTRY_FILE = {
    "version": 1,
    "suites": {
        "turn-suite": {
            "commands": [BUSY_COMMAND, EXACT_COMMAND, BROAD_COMMAND],
            "tests": [NESTED_TEST, "not::a::renamed_test"],
        },
        "broad-suite": {"commands": [BROAD_COMMAND]},
    },
}

WRITE_TREE = dict(TREE)
WRITE_TREE[REGISTRY] = json.dumps(REGISTRY_FILE, indent=2) + "\n"


class WriteCase(unittest.TestCase):
    """A throwaway repository that `write` can split."""

    def setUp(self):
        generator()
        self.root = Path(tempfile.mkdtemp(prefix="gen-store-write-"))
        self.addCleanup(shutil.rmtree, self.root, True)
        write(self.root, WRITE_TREE)
        lists = Path(tempfile.mkdtemp(prefix="gen-store-lists-"))
        self.addCleanup(shutil.rmtree, lists, True)
        self.old_list = lists / "old.txt"
        self.new_list = lists / "new.txt"
        self.empty_list = lists / "empty.txt"
        self.old_list.write_text(
            "".join(f"{name}: test\n" for name in (PLAIN_TEST, NESTED_TEST, SIBLING_TEST)),
            encoding="utf-8",
        )
        self.new_list.write_text(
            "".join(f"{name}: test\n" for name in (PLAIN_NEW, NESTED_NEW, SIBLING_NEW)),
            encoding="utf-8",
        )
        self.empty_list.write_text("", encoding="utf-8")
        self.base_registry = lists / "base-registry.json"
        self.base_registry.write_text(
            (self.root / REGISTRY).read_text(encoding="utf-8"), encoding="utf-8"
        )

    def files(self):
        return {
            str(path.relative_to(self.root)): path.read_bytes()
            for path in sorted(self.root.rglob("*"))
            if path.is_file()
        }

    def write_run(self, *extra):
        return run(
            self.root,
            "write",
            "--root",
            ".",
            "--assignments",
            TABLE,
            "--areas",
            AREAS,
            *extra,
        )

    def assertWrote(self, result):
        code, output = result
        self.assertEqual(code, 0, output)
        self.assertNotIn("Traceback", output)
        self.assertRegex(output, r"(?m)^write: \d+ test files")

    def text(self, rel):
        return (self.root / rel).read_text(encoding="utf-8")

    def json(self, rel):
        return json.loads(self.text(rel))


class WriteLayout(WriteCase):
    def test_write_emits_the_area_files_topics_and_common(self):
        self.assertWrote(self.write_run())
        for rel in (
            "src/store/ladybug/tests/turn.rs",
            "src/store/ladybug/tests/turn/basics.rs",
            "src/store/ladybug/tests/turn/busy_reads.rs",
            "src/store/ladybug/tests/checkpoint.rs",
            "src/store/ladybug/tests/common.rs",
        ):
            self.assertTrue((self.root / rel).is_file(), rel)

    def test_the_module_root_keeps_its_imports_and_holds_no_test(self):
        self.assertWrote(self.write_run())
        root = self.text(MODULE_ROOT)
        self.assertIn("use super::*;", root)
        self.assertIn("use serde_json::json;", root)
        for line in ("mod checkpoint;", "mod common;", "mod turn;"):
            self.assertIn(line, root)
        self.assertNotIn("#[test]", root)
        self.assertNotIn("#[tokio::test]", root)

    def test_write_deletes_the_two_sources_and_their_root_mod_lines(self):
        self.assertWrote(self.write_run())
        self.assertFalse((self.root / SIBLING_SOURCE).exists())
        self.assertFalse(
            (self.root / "src/store/ladybug/ontology_projection_tx_tests.rs").exists()
        )
        ladybug = self.text(ROOT_SOURCE)
        self.assertNotIn("mod store_migration;", ladybug)
        self.assertIn("mod tests;", ladybug)

    def test_a_test_leaving_an_inline_module_is_de_indented(self):
        self.assertWrote(self.write_run())
        busy = self.text("src/store/ladybug/tests/turn/busy_reads.rs")
        self.assertIn(
            "\nasync fn a_read_behind_a_held_turn_reports_busy_not_empty()", busy
        )
        self.assertNotIn("\n    async fn a_read_behind", busy)
        self.assertIn("use super::*;", busy)

    def test_a_common_helper_is_visible_to_every_area(self):
        self.assertWrote(self.write_run())
        common = self.text("src/store/ladybug/tests/common.rs")
        self.assertIn(
            "pub(in crate::store::ladybug::tests) fn seed_form_scan_fixture", common
        )

    def test_a_test_moves_with_the_item_text_it_had(self):
        self.assertWrote(self.write_run())
        basics = self.text("src/store/ladybug/tests/turn/basics.rs")
        self.assertIn("fn a_plain_test()", basics)
        self.assertIn("assert_eq!(seed_form_scan_fixture(), 1);", basics)

    def test_a_const_named_only_in_a_format_string_is_imported(self):
        tree_root = MODULE_ROOT_FILE.replace(
            "#[test]\nfn a_plain_test() {",
            "const CAPTURED: &str = \"x\";\n\n#[test]\nfn a_plain_test() {\n"
            "    let _ = format!(\"<{CAPTURED}> {{NOT_ONE}}\");",
        )
        write(self.root, {MODULE_ROOT: tree_root})
        self.assertWrote(self.write_run())
        basics = self.text("src/store/ladybug/tests/turn/basics.rs")
        self.assertRegex(basics, r"(?m)^use [^;]*\bCAPTURED\b")
        self.assertNotRegex(basics, r"(?m)^use [^;]*\bNOT_ONE\b")

    def test_a_file_never_imports_a_name_it_defines(self):
        writer = generator()._load_write(SCRIPT.parent)
        def item(key, name, target, refs):
            return writer.Item(
                key=key, kind="fn", name=name, file=key, target=target, refs=set(refs)
            )
        mine = item("a::twin", "twin", "common/a.rs", {"twin"})
        caller = item("a::caller", "caller", "common/a.rs", {"twin"})
        other = item("b::twin", "twin", "common/b.rs", {"twin"})
        imports = writer._resolve_imports(
            [mine, caller, other],
            {"common/a.rs": [mine, caller], "common/b.rs": [other]},
        )
        self.assertEqual(imports, {})

    def test_a_recorded_unused_import_is_dropped_and_no_other(self):
        writer = generator()._load_write(SCRIPT.parent)
        lines = ["use super::*;", "use a::b;", "use c::{d, e::{f, g}, h};", "use i::{j};"]
        self.assertEqual(
            writer._drop_imports("x.rs", lines, {"super::*", "d", "h", "i::j"}, set()),
            ["use a::b;", "use c::{e::{f, g}};"],
        )

    def test_a_one_name_group_matches_its_formatted_path(self):
        writer = generator()._load_write(SCRIPT.parent)
        self.assertEqual(writer._drop_imports("x.rs", ["use a::{b};"], {"a::b"}, set()), [])

    def test_an_unused_entry_that_matches_no_import_is_refused(self):
        writer = generator()._load_write(SCRIPT.parent)
        with self.assertRaises(writer.Refusal):
            writer._drop_imports("x.rs", ["use a::b;"], {"zzz"}, set())

    def test_a_referenced_name_in_a_platform_gated_file_is_kept(self):
        writer = generator()._load_write(SCRIPT.parent)
        self.assertEqual(
            writer._drop_imports("x.rs", ["use a::b;"], {"a::b"}, {"b"}), ["use a::b;"]
        )

    def test_the_area_module_file_declares_its_topics(self):
        self.assertWrote(self.write_run())
        area = self.text("src/store/ladybug/tests/turn.rs")
        self.assertIn("mod basics;", area)
        self.assertIn("mod busy_reads;", area)
        self.assertNotIn("#[test]", area)


class WriteArtifacts(WriteCase):
    def test_write_records_the_old_to_new_test_names(self):
        self.assertWrote(self.write_run())
        document = self.json(RENAME_MAP)
        self.assertEqual(document["schema_version"], 1)
        self.assertEqual(
            document["renames"],
            {
                PLAIN_TEST: PLAIN_NEW,
                NESTED_TEST: NESTED_NEW,
                SIBLING_TEST: SIBLING_NEW,
            },
        )

    def test_write_rewrites_every_suite_filter_and_declares_supersets(self):
        self.assertWrote(self.write_run())
        registry = self.json(REGISTRY)
        commands = registry["suites"]["turn-suite"]["commands"]
        self.assertIn(
            "cargo test --locked --bin neurostrata-mcp "
            "store::ladybug::tests::turn::busy_reads -- --test-threads=1",
            commands,
        )
        self.assertIn(
            "cargo test --locked --bin neurostrata-mcp "
            "store::ladybug::tests::checkpoint::migrates_legacy_rows -- --exact --test-threads=1",
            commands,
        )
        self.assertIn(BROAD_COMMAND, commands)
        # `turn-suite` selects the moved test through its exact command, so the
        # broad filter gains nothing there; `broad-suite` has only the broad
        # filter and must declare the test the split moved into its reach.
        supersets = self.json(SUPERSETS)
        self.assertEqual(supersets["schema_version"], 1)
        self.assertEqual(
            supersets["suites"],
            {"broad-suite": {"tests": [SIBLING_NEW], "ignored": []}},
        )

    def test_write_renames_the_tests_each_suite_expects(self):
        self.assertWrote(self.write_run())
        self.assertEqual(
            self.json(REGISTRY)["suites"]["turn-suite"]["tests"],
            [NESTED_NEW, "not::a::renamed_test"],
        )

    def test_the_rewritten_registry_keeps_every_mapped_selection(self):
        self.assertWrote(self.write_run())
        check = subprocess.run(
            [
                sys.executable,
                "-I",
                str(Path(__file__).with_name("verify-suite-coverage.py")),
                "--old-list",
                str(self.old_list),
                "--new-list",
                str(self.new_list),
                "--old-ignored",
                str(self.empty_list),
                "--new-ignored",
                str(self.empty_list),
                "--base-registry",
                str(self.base_registry),
                "--registry",
                str(self.root / REGISTRY),
                "--map",
                str(self.root / RENAME_MAP),
                "--supersets",
                str(self.root / SUPERSETS),
            ],
            cwd=str(self.root),
            capture_output=True,
            text=True,
        )
        self.assertEqual(check.returncode, 0, check.stdout + check.stderr)

    def test_write_drops_the_deleted_root_modules_from_the_areas_file(self):
        self.assertWrote(self.write_run())
        areas = self.json(AREAS)
        self.assertEqual(areas["root_test_modules"], ["tests"])

    def test_write_generates_the_index_the_check_accepts(self):
        self.assertWrote(self.write_run())
        self.assertTrue((self.root / INDEX).is_file())
        index = self.text(INDEX)
        self.assertIn("store::ladybug::tests::turn", index)
        result = subprocess.run(
            [
                sys.executable,
                "-I",
                str(Path(__file__).with_name("verify-store-index.py")),
                "index",
                "--root",
                ".",
                "--areas",
                AREAS,
                "--check",
            ],
            cwd=str(self.root),
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_write_leaves_no_move_gate_marker(self):
        self.assertWrote(self.write_run())
        markers = [
            rel
            for rel in self.files()
            if "move-map" in rel or "move-delta" in rel or "move-visibility" in rel
        ]
        self.assertEqual(markers, [])


class WriteDeterminism(WriteCase):
    def test_two_runs_on_the_same_base_are_byte_identical(self):
        first = Path(tempfile.mkdtemp(prefix="gen-store-write-a-"))
        second = Path(tempfile.mkdtemp(prefix="gen-store-write-b-"))
        self.addCleanup(shutil.rmtree, first, True)
        self.addCleanup(shutil.rmtree, second, True)
        write(first, WRITE_TREE)
        write(second, WRITE_TREE)
        for root in (first, second):
            code, output = run(
                root,
                "write",
                "--root",
                ".",
                "--assignments",
                TABLE,
                "--areas",
                AREAS,
            )
            self.assertEqual(code, 0, output)

        def snapshot(root):
            return {
                str(path.relative_to(root)): path.read_bytes()
                for path in sorted(root.rglob("*"))
                if path.is_file()
            }

        self.assertEqual(snapshot(first), snapshot(second))

    def test_a_second_run_on_the_written_tree_refuses(self):
        self.assertWrote(self.write_run())
        after_first = self.files()
        code, output = self.write_run()
        self.assertEqual(code, 1, output)
        self.assertIn("destination exists", output)
        self.assertEqual(after_first, self.files())


class WriteRefusals(WriteCase):
    def test_an_existing_destination_is_refused_before_anything_is_written(self):
        write(
            self.root,
            {"src/store/ladybug/tests/turn/busy_reads.rs": "// taken\n"},
        )
        before = self.files()
        code, output = self.write_run()
        self.assertEqual(code, 1, output)
        self.assertIn("destination exists", output)
        self.assertEqual(before, self.files())

    def test_a_table_that_fails_check_table_is_refused(self):
        table = json.loads((self.root / TABLE).read_text(encoding="utf-8"))
        del table["tests"][NESTED_TEST]
        write(self.root, {TABLE: json.dumps(table, indent=2) + "\n"})
        before = self.files()
        code, output = self.write_run()
        self.assertEqual(code, 1, output)
        self.assertIn("unassigned", output)
        self.assertEqual(before, self.files())

    def test_a_missing_rustfmt_is_unusable_input(self):
        before = self.files()
        code, output = self.write_run("--rustfmt", "no-such-rustfmt-binary")
        self.assertEqual(code, 2, output)
        self.assertIn("rustfmt", output)
        self.assertEqual(before, self.files())

    def test_a_rustfmt_that_fails_is_refused(self):
        before = self.files()
        code, output = self.write_run("--rustfmt", "false")
        self.assertEqual(code, 1, output)
        self.assertIn("rustfmt", output)
        self.assertEqual(before, self.files())


class WriteFormatting(WriteCase):
    def test_every_rust_file_is_left_rustfmt_clean(self):
        write(
            self.root,
            {
                MODULE_ROOT: MODULE_ROOT_FILE.replace(
                    "#[test]\nfn a_plain_test() {",
                    "#[test]\nfn   a_plain_test ( ) {",
                )
            },
        )
        self.assertWrote(self.write_run())
        basics = self.text("src/store/ladybug/tests/turn/basics.rs")
        self.assertIn("fn a_plain_test()", basics)
        self.assertNotIn("fn   a_plain_test", basics)
        for rel in self.files():
            if not rel.endswith(".rs"):
                continue
            check = subprocess.run(
                ["rustfmt", "--edition", "2021", "--check", rel],
                cwd=str(self.root),
                capture_output=True,
                text=True,
            )
            self.assertEqual(check.returncode, 0, f"{rel}: {check.stdout}{check.stderr}")


if __name__ == "__main__":
    unittest.main()
