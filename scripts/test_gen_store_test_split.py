#!/usr/bin/env python3
"""Self-test for scripts/gen-store-test-split.py (TDD red-first).

Two halves: `check-table`, the read-only proof that the assignment table is
complete, and `write`, the split itself. The `write` cases at the end pin the
order 4.5 fixes (emit, delete, rustfmt, then the artifacts), the refusal rules
(an existing destination, a failing table, rustfmt absent or failing), byte
identity between two runs, and the artifacts: the rename map, the registry
rewrite with its supersets file, the areas-file edit, the generated index and
the move-gate marker triplet.

Five defects the move gate and the coverage check caught are pinned here, each
one red before it was fixed: a `mod` line carries no visibility, and a path
through a private module is refused or handed up instead; a moved body keeps
every token it had, so a `super::NAME` path is bound in the parent module; a
tuple struct's positional field gets `pub(crate)` so rustfmt keeps the list on
one line; the module root is never pruned; and a suite command whose filter also
reaches a test outside the store tree keeps that command.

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

mod store_busy {
    use super::*;

    #[tokio::test]
    async fn a_read_behind_a_held_turn_reports_busy_not_empty() {
        assert_eq!(seed_form_scan_fixture(), 1);
    }
}
"""

SHARED_MODULE_ROOT_FILE = MODULE_ROOT_FILE + """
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
MARKER_STEM = "docs/superpowers/plans/2026-12-25-ladybug-m51-test-split"
MOVE_MAP = f"{MARKER_STEM}-move-map.json"
MOVE_DELTA = f"{MARKER_STEM}-move-delta.json"
MOVE_VISIBILITY = f"{MARKER_STEM}-move-visibility.json"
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

    def test_every_mod_line_is_plain(self):
        """A `pub` on a `mod` line is hashed into every item it declares."""
        self.assertWrote(self.write_run())
        declaration = re.compile(
            r"(?P<vis>pub(?:\([^)]*\))?\s+)?mod (?P<name>[A-Za-z_][A-Za-z0-9_]*);"
        )
        seen = 0
        for rel in sorted(self.files()):
            if not rel.endswith(".rs") or "tests" not in rel:
                continue
            for number, line in enumerate(self.text(rel).split("\n"), start=1):
                match = declaration.fullmatch(line.strip())
                if match is None:
                    continue
                seen += 1
                self.assertIsNone(
                    match.group("vis"), f"{rel}:{number}: {line.strip()}"
                )
        self.assertGreater(seen, 1)

    def test_every_generated_import_is_written_from_inside_the_module_it_crosses(self):
        """Every `mod` line is private, so a path may only cross its own branch."""
        self.assertWrote(self.write_run())
        writer = generator()._load_write(SCRIPT.parent)
        module_of = {
            rel: writer._module_parts(rel)
            for rel in self.files()
            if rel.endswith(".rs") and "tests" in rel
        }
        module_of[MODULE_ROOT] = writer._module_parts(MODULE_ROOT)
        pattern = re.compile(r"^use (crate::store::ladybug::tests(?:::\w+)+)::", re.M)
        for rel, module in sorted(module_of.items()):
            for target in pattern.findall(self.text(rel)):
                crossed = tuple(target.split("::")[3:-1])
                self.assertTrue(
                    writer._reaches(module, ("store", "ladybug", "tests", *crossed)),
                    f"{rel} crosses a private module to reach {target}",
                )

    def test_a_private_link_is_not_nameable_from_another_branch(self):
        writer = generator()._load_write(SCRIPT.parent)
        tests = ("store", "ladybug", "tests")
        self.assertTrue(writer._reaches(tests + ("common",), tests + ("common",)))
        self.assertTrue(
            writer._reaches(tests + ("turn", "basics"), tests + ("turn",))
        )
        self.assertFalse(
            writer._reaches(
                tests + ("files", "support"), tests + ("common", "store_migration")
            )
        )
        self.assertFalse(
            writer._reaches(
                tests + ("source_guards", "attributes"),
                tests + ("source_guards", "support", "part2"),
            )
        )

    def test_a_path_through_a_private_module_is_refused(self):
        writer = generator()._load_write(SCRIPT.parent)
        files = {
            "src/store/ladybug/tests/common.rs": [],
            "src/store/ladybug/tests/common/store_migration.rs": [],
            "src/store/ladybug/tests/files/support.rs": [],
        }
        deps = {
            "src/store/ladybug/tests/files/support.rs": {
                "src/store/ladybug/tests/common/store_migration.rs": ["open"]
            }
        }
        with self.assertRaises(writer.Refusal) as refusal:
            writer._check_reach(files, deps, {}, {})
        self.assertIn("private path", str(refusal.exception))

    def test_a_cross_branch_name_is_handed_up_to_the_top_of_the_tree(self):
        writer = generator()._load_write(SCRIPT.parent)
        files = {
            "src/store/ladybug/tests/common.rs": [],
            "src/store/ladybug/tests/common/store_migration.rs": [],
            "src/store/ladybug/tests/files/support.rs": [],
        }
        deps = {
            "src/store/ladybug/tests/files/support.rs": {
                "src/store/ladybug/tests/common/store_migration.rs": ["open"]
            }
        }
        routed_deps, routed = writer._route_imports(files, deps)
        # `open` is handed one level up, out of the bucket into `common`, and the
        # importer is pointed at `common` instead of at the bucket.
        self.assertEqual(
            routed,
            {"src/store/ladybug/tests/common.rs": {"store_migration": ["open"]}},
        )
        self.assertEqual(
            routed_deps,
            {
                "src/store/ladybug/tests/files/support.rs": {
                    "src/store/ladybug/tests/common.rs": ["open"]
                }
            },
        )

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

    def test_two_definitions_of_one_name_are_told_apart_by_placement(self):
        """A name two declarations share cannot both be handed up to one module."""
        writer = generator()._load_write(SCRIPT.parent)

        def item(key, kind, name, target, refs):
            return writer.Item(
                key=key,
                kind=kind,
                name=name,
                file=key.split("::")[0],
                target=target,
                refs=set(refs),
            )

        def in_area(prefix, ends):
            return [
                f"src/store/ladybug/tests/{prefix}/{end}.rs" for end in ends
            ]

        rels = (
            ["src/store/ladybug/tests/ontology.rs", "src/store/ladybug/tests/common.rs"]
            + in_area("ontology", ["batch_projection", "upsert_projection"])
            + in_area("migration", ["legacy_alias_cache"])
            + in_area("generations", ["staging"])
            + [
                "src/store/ladybug/tests/common/ontology_projection.rs",
                "src/store/ladybug/tests/common/store_migration.rs",
            ]
        )
        guard = item(
            "oa::FaultGuard", "struct", "FaultGuard",
            "src/store/ladybug/tests/common/ontology_projection.rs", [],
        )
        twin = item(
            "sm::FaultGuard", "struct", "FaultGuard",
            "src/store/ladybug/tests/common/store_migration.rs", [],
        )
        callers = [
            item("oa::one", "fn", "one", in_area("ontology", ["batch_projection"])[0], ["FaultGuard"]),
            item("oa::two", "fn", "two", in_area("ontology", ["upsert_projection"])[0], ["FaultGuard"]),
            item("sm::one", "fn", "one", in_area("migration", ["legacy_alias_cache"])[0], ["FaultGuard"]),
            item("sm::two", "fn", "two", in_area("generations", ["staging"])[0], ["FaultGuard"]),
        ]
        files = {rel: [] for rel in rels}
        for entry in [guard, twin, *callers]:
            files[entry.target].append(entry)
        writer._settle_imports([guard, twin, *callers], files)
        # The ontology declarations' importers all sit under `ontology`, so that
        # one moves there; the twin is left where it is and handed up through
        # `common`, which is what keeps the two of them nameable.
        self.assertIn(guard, files["src/store/ladybug/tests/ontology.rs"])
        self.assertIn(twin, files["src/store/ladybug/tests/common/store_migration.rs"])
        holders = [
            rel
            for rel, body in files.items()
            if sum(1 for entry in body if entry.name == "FaultGuard") > 1
        ]
        self.assertEqual(holders, [])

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

    def test_a_moved_body_keeps_its_super_path_and_the_parent_binds_it(self):
        """A body is copied token for token; the parent module gains the `use`."""
        write(
            self.root,
            {
                SIBLING_SOURCE: (
                    "use super::*;\n\n"
                    "#[test]\n"
                    "fn migrates_legacy_rows() {\n"
                    "    let _ = super::LadybugStore::count(&super::LadybugStore { count: 1 });\n"
                    "}\n"
                )
            },
        )
        self.assertWrote(self.write_run())
        moved = self.text("src/store/ladybug/tests/checkpoint.rs")
        self.assertIn("super::LadybugStore::count(&super::LadybugStore", moved)
        root = self.text(MODULE_ROOT)
        self.assertIn("use crate::store::ladybug::LadybugStore;", root)

    def test_the_parent_binding_lands_in_its_own_group_after_the_residents(self):
        """An import appended ahead of a resident renumbers it, and the gate refuses that.

        The root keeps the two `use` lines it had, so a binding the split adds
        after them has to survive rustfmt's sort: its own group, with the
        residents' text and therefore their ordinals untouched.
        """
        write(
            self.root,
            {
                SIBLING_SOURCE: (
                    "use super::*;\n\n"
                    "#[test]\n"
                    "fn migrates_legacy_rows() {\n"
                    "    let _ = super::LadybugStore::count(&super::LadybugStore { count: 1 });\n"
                    "}\n"
                )
            },
        )
        self.assertWrote(self.write_run())
        root = self.text(MODULE_ROOT)
        self.assertIn(
            "use super::*;\n"
            "use serde_json::json;\n"
            "\n"
            "use crate::store::ladybug::LadybugStore;\n",
            root,
        )

    def test_a_tuple_struct_field_gets_crate_visibility_on_one_line(self):
        """The longer visibility makes rustfmt wrap the list and add a comma."""
        write(
            self.root,
            {
                MODULE_ROOT: MODULE_ROOT_FILE.replace(
                    "#[test]\nfn a_plain_test() {",
                    "struct PlainGuard(usize);\n\n"
                    "#[test]\nfn a_plain_test() {\n"
                    "    let _ = PlainGuard(1);",
                )
            },
        )
        self.assertWrote(self.write_run())
        support = self.text("src/store/ladybug/tests/turn/support.rs")
        self.assertIn(
            "pub(in crate::store::ladybug::tests) struct PlainGuard(pub(crate) usize);",
            support,
        )
        self.assertNotIn("pub(in crate::store::ladybug::tests) usize", support)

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

    def test_a_command_that_also_selects_a_test_outside_the_store_is_kept(self):
        """A `tests::` filter reaches the binary's own tests, which never move."""
        outside = "tests::store_busy_probe"
        registry = json.loads(json.dumps(REGISTRY_FILE))
        registry["suites"]["probe-suite"] = {
            "commands": [
                "cargo test --locked --bin neurostrata-mcp tests::store_busy"
                " -- --test-threads=1"
            ]
        }
        document = json.dumps(registry, indent=2) + "\n"
        write(self.root, {REGISTRY: document})
        self.base_registry.write_text(document, encoding="utf-8")
        listed = Path(tempfile.mkdtemp(prefix="gen-store-lists-"))
        self.addCleanup(shutil.rmtree, listed, True)
        old_list = listed / "old.txt"
        new_list = listed / "new.txt"
        old_list.write_text(
            "".join(
                f"{name}: test\n"
                for name in (PLAIN_TEST, NESTED_TEST, SIBLING_TEST, outside)
            ),
            encoding="utf-8",
        )
        new_list.write_text(
            "".join(
                f"{name}: test\n"
                for name in (PLAIN_NEW, NESTED_NEW, SIBLING_NEW, outside)
            ),
            encoding="utf-8",
        )
        self.assertWrote(self.write_run())
        commands = self.json(REGISTRY)["suites"]["probe-suite"]["commands"]
        self.assertEqual(
            commands[0],
            "cargo test --locked --bin neurostrata-mcp tests::store_busy"
            " -- --test-threads=1",
        )
        self.assertIn(
            "cargo test --locked --bin neurostrata-mcp "
            "store::ladybug::tests::turn::busy_reads -- --test-threads=1",
            commands,
        )
        check = subprocess.run(
            [
                sys.executable,
                "-I",
                str(Path(__file__).with_name("verify-suite-coverage.py")),
                "--old-list",
                str(old_list),
                "--new-list",
                str(new_list),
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
        self.assertNotIn("drop:", check.stdout + check.stderr)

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

    def test_write_writes_the_move_gate_marker_triplet(self):
        base = Path(tempfile.mkdtemp(prefix="gen-store-base-"))
        self.addCleanup(shutil.rmtree, base, True)
        write(base, WRITE_TREE)
        self.assertWrote(self.write_run())
        for rel in (MOVE_MAP, MOVE_DELTA, MOVE_VISIBILITY):
            self.assertTrue((self.root / rel).is_file(), rel)
        renames = self.json(MOVE_MAP)["renames"]
        for old_name, new_name in (
            (PLAIN_TEST, PLAIN_NEW),
            (NESTED_TEST, NESTED_NEW),
            (SIBLING_TEST, SIBLING_NEW),
        ):
            self.assertEqual(renames[f"fn:{old_name}"], f"fn:{new_name}")
        delta = self.json(MOVE_DELTA)
        self.assertEqual(sorted(delta), ["additions", "changes", "removals"])
        removed = {entry["key"] for entry in delta["removals"]}
        self.assertIn("mod:store::ladybug::tests::store_busy", removed)
        self.assertIn("mod:store::ladybug::store_migration", removed)
        self.assertEqual(
            self.json(MOVE_VISIBILITY)[
                "fn:store::ladybug::tests::common::seed_form_scan_fixture"
            ],
            {"seed_form_scan_fixture": "pub(incrate::store::ladybug::tests)"},
        )

    def test_the_marker_triplet_conserves_the_move(self):
        """The gate reads the triplet off the two trees; it must accept it."""
        base = Path(tempfile.mkdtemp(prefix="gen-store-base-"))
        self.addCleanup(shutil.rmtree, base, True)
        write(base, WRITE_TREE)
        self.assertWrote(self.write_run())
        result = subprocess.run(
            [
                sys.executable,
                "-I",
                str(Path(__file__).with_name("verify-store-move.py")),
                "verify",
                "--base",
                str(base),
                "--root",
                ".",
                "--move-map",
                MOVE_MAP,
                "--delta",
                MOVE_DELTA,
                "--visibility",
                MOVE_VISIBILITY,
            ],
            cwd=str(self.root),
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("verify-store-move: OK", result.stdout)

    def test_a_changed_assertion_makes_the_triplet_fail(self):
        """A moved body is conserved token for token, so an edit is refused."""
        base = Path(tempfile.mkdtemp(prefix="gen-store-base-"))
        self.addCleanup(shutil.rmtree, base, True)
        write(base, WRITE_TREE)
        self.assertWrote(self.write_run())
        moved = self.root / "src/store/ladybug/tests/turn/busy_reads.rs"
        original = moved.read_text(encoding="utf-8")
        moved.write_text(
            original.replace(
                "assert_eq!(seed_form_scan_fixture(), 1);",
                "assert_eq!(seed_form_scan_fixture(), 2);",
            ),
            encoding="utf-8",
        )
        result = subprocess.run(
            [
                sys.executable,
                "-I",
                str(Path(__file__).with_name("verify-store-move.py")),
                "verify",
                "--base",
                str(base),
                "--root",
                ".",
                "--move-map",
                MOVE_MAP,
                "--delta",
                MOVE_DELTA,
                "--visibility",
                MOVE_VISIBILITY,
            ],
            cwd=str(self.root),
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("FAIL", result.stderr)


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

    def test_an_unused_import_record_for_the_module_root_is_refused(self):
        """The root keeps its imports: the gate cannot conserve a pruned one."""
        record = "docs/superpowers/plans/2026-12-25-ladybug-m51-unused-imports.json"
        write(
            self.root,
            {
                record: json.dumps(
                    {"schema_version": 1, "unused": {MODULE_ROOT: ["serde_json::json"]}},
                    indent=2,
                )
                + "\n"
            },
        )
        before = self.files()
        code, output = self.write_run("--unused-imports", record)
        self.assertEqual(code, 1, output)
        self.assertIn("never pruned", output)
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

    def test_an_unreadable_registry_is_refused_before_anything_is_written(self):
        for text in (None, "not json\n"):
            with self.subTest(registry=text):
                if text is None:
                    (self.root / REGISTRY).unlink()
                else:
                    write(self.root, {REGISTRY: text})
                before = self.files()
                code, output = self.write_run()
                self.assertNotEqual(code, 0, output)
                self.assertNotIn("Traceback", output)
                self.assertIn("registry", output)
                self.assertEqual(before, self.files())

    def test_write_drops_the_modules_from_a_single_line_areas_file(self):
        document = self.json(AREAS)
        write(self.root, {AREAS: json.dumps(document) + "\n"})
        self.assertWrote(self.write_run())
        document["root_test_modules"] = ["tests"]
        self.assertEqual(self.json(AREAS), document)


class WriteLineBudget(WriteCase):
    def write_oversized_root(self, statements: int, pin: str) -> None:
        """Write the module root with one helper of *statements* body lines."""
        body = "".join(f"    let _v{index} = {index};\n" for index in range(statements))
        write(
            self.root,
            {
                MODULE_ROOT: MODULE_ROOT_FILE.replace(
                    "fn seed_form_scan_fixture() -> u32 {\n    1\n}\n",
                    f"fn seed_form_scan_fixture() -> u32 {{\n{body}    1\n}}\n",
                )
            },
        )
        table = json.loads((self.root / TABLE).read_text(encoding="utf-8"))
        table["helpers"] = {HELPER: pin}
        write(self.root, {TABLE: json.dumps(table, indent=2) + "\n"})

    def test_a_generated_file_over_the_line_budget_is_refused_by_name(self):
        """A size-only split into `partN.rs` is not a way out of the budget."""
        self.write_oversized_root(1300, "turn")
        before = self.files()
        code, output = self.write_run()
        self.assertEqual(code, 1, output)
        self.assertIn("src/store/ladybug/tests/turn/support.rs", output)
        self.assertIn("1200", output)
        self.assertNotIn("part2", output)
        self.assertEqual(before, self.files())

    def test_a_topic_pin_does_not_lift_the_line_budget(self):
        """A topic file is one file: the budget still applies to it."""
        self.write_oversized_root(1300, "turn/seed_fixtures")
        before = self.files()
        code, output = self.write_run()
        self.assertEqual(code, 1, output)
        self.assertIn("src/store/ladybug/tests/turn/seed_fixtures.rs", output)
        self.assertEqual(before, self.files())

    def test_topic_pins_split_helpers_too_big_for_one_file(self):
        """Two helpers, each under the budget, in two topics of one area."""
        self.write_oversized_root(700, "turn/seed_fixtures")
        path = self.root / MODULE_ROOT
        other = "".join(f"    let _w{index} = {index};\n" for index in range(700))
        path.write_text(
            path.read_text(encoding="utf-8")
            + f"\nfn seed_other_fixture() -> u32 {{\n{other}    2\n}}\n",
            encoding="utf-8",
        )
        table = json.loads((self.root / TABLE).read_text(encoding="utf-8"))
        table["helpers"] = {
            HELPER: "turn/seed_fixtures",
            "fn:store::ladybug::tests::seed_other_fixture": "turn/scan_fixtures",
        }
        write(self.root, {TABLE: json.dumps(table, indent=2) + "\n"})
        self.assertWrote(self.write_run())
        self.assertIn(
            "fn seed_form_scan_fixture() -> u32 {",
            self.text("src/store/ladybug/tests/turn/seed_fixtures.rs"),
        )
        self.assertIn(
            "fn seed_other_fixture() -> u32 {",
            self.text("src/store/ladybug/tests/turn/scan_fixtures.rs"),
        )
        turn = self.text("src/store/ladybug/tests/turn.rs")
        for line in ("mod scan_fixtures;", "mod seed_fixtures;"):
            self.assertIn(line, turn)

    def test_a_file_at_the_line_budget_is_written(self):
        self.write_oversized_root(1000, "turn")
        self.assertWrote(self.write_run())
        self.assertIn(
            "fn seed_form_scan_fixture()",
            self.text("src/store/ladybug/tests/turn/support.rs"),
        )

    def test_a_small_helper_of_a_folder_area_goes_to_its_support_file(self):
        """A folder area's own file holds only `mod` and `use` lines."""
        self.write_oversized_root(2, "turn")
        self.assertWrote(self.write_run())
        self.assertIn(
            "fn seed_form_scan_fixture()",
            self.text("src/store/ladybug/tests/turn/support.rs"),
        )
        turn = self.text("src/store/ladybug/tests/turn.rs")
        self.assertNotIn("fn seed_form_scan_fixture", turn)
        self.assertIn("mod support;", turn)


class HelperPinTopics(WriteCase):
    def pin(self, destination: str) -> None:
        table = json.loads((self.root / TABLE).read_text(encoding="utf-8"))
        table["helpers"] = {HELPER: destination}
        write(self.root, {TABLE: json.dumps(table, indent=2) + "\n"})

    def test_a_helper_pin_can_name_a_topic_file(self):
        """A set of helpers too big for one file is named for its concern."""
        self.pin("turn/seed_fixtures")
        self.assertWrote(self.write_run())
        rel = "src/store/ladybug/tests/turn/seed_fixtures.rs"
        self.assertIn("fn seed_form_scan_fixture() -> u32 {", self.text(rel))
        self.assertIn("mod seed_fixtures;", self.text("src/store/ladybug/tests/turn.rs"))
        self.assertNotIn("mod seed_fixtures;", self.text(MODULE_ROOT))
        basics = self.text("src/store/ladybug/tests/turn/basics.rs")
        self.assertNotIn("fn seed_form_scan_fixture", basics)
        self.assertIn(
            "use crate::store::ladybug::tests::turn::seed_fixtures::seed_form_scan_fixture;",
            basics,
        )

    def test_a_helper_pin_naming_a_topic_of_a_one_file_area_is_refused(self):
        self.pin("checkpoint/rules")
        before = self.files()
        code, output = self.write_run()
        self.assertEqual(code, 1, output)
        self.assertIn("bad helper pin", output)
        self.assertIn("checkpoint/rules", output)
        self.assertEqual(before, self.files())

    def test_a_helper_pin_naming_a_numbered_topic_is_refused(self):
        for destination in ("turn/part2", "turn/helpers_2", "turn/Mod"):
            with self.subTest(destination=destination):
                self.pin(destination)
                before = self.files()
                code, output = self.write_run()
                self.assertEqual(code, 1, output)
                self.assertIn("bad helper pin", output)
                self.assertEqual(before, self.files())

    def test_a_helper_pin_naming_an_unknown_area_is_refused(self):
        self.pin("nowhere/rules")
        before = self.files()
        code, output = self.write_run()
        self.assertEqual(code, 1, output)
        self.assertIn("bad helper pin", output)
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
