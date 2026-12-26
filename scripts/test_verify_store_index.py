#!/usr/bin/env python3
"""Self-test for scripts/verify-store-index.py (TDD red-first, spec item 4.4).

The script ships in the same commit as this file, so running this file fails
until the script exists: that is the red. What the assertions pin, from
docs/superpowers/specs/2026-12-25-ladybug-m51-tooling-design.md 4.4 - "the
index lists, per area sorted, the test path, production files, sibling modules,
untested entries with reasons and the run filter `store::ladybug::tests::<area>`
- no test names, no counts" - is:

    python3 -I scripts/verify-store-index.py index --root ROOT \\
        --areas AREAS [--check | --out FILE]

    ROOT       repository root that AREAS and the areas file's own paths are
               relative to.
    AREAS      the area table, `docs/features-api/store-areas.json` in the repository.
    Exit 0     every rule holds.
    Exit 1     a rule failed: one `error: <rule>: <detail>` line per problem,
               with <rule> one of `oversize`, `unmapped test file`,
               `unmapped production`, `two areas`, `missing path`,
               `empty area`, `refused untested`, `unknown root test module`,
               `hand-edited index`.
    Exit 2     unusable input: the areas file is missing or malformed.

    --out      writes the index; two runs on one tree are byte-identical.
    --check    regenerates the index and compares it byte for byte with
               ROOT/docs/features-api/store-index.md, naming the first differing line.

Both forms run the rules, so the red fixtures below drive `--out` to a path of
the test's own choosing and need no committed index.

Every fixture is a throwaway tree: one clean two-area tree - `module_root`
`src/store/ladybug/tests.rs`, areas `store` and `turn`, root test modules
`tests` and `store_identity` - then one mutation per rule. The tree mirrors the
repository shape the rules name: a store module root file that declares
`#[cfg(test)] mod tests;` and `#[cfg(test)] mod store_identity;`, the test
subtree under `tests/`, and production files beside it. No fixture reads the
repository's own store.
"""
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-store-index.py")

AREAS = "docs/features-api/store-areas.json"
INDEX = "docs/features-api/store-index.md"
STORE_ROOT = "src/store/ladybug.rs"
MODULE_ROOT = "src/store/ladybug/tests.rs"
LINE_LIMIT = 2000
BYTE_LIMIT = 120_000


def text(*lines):
    """A fixture whose line numbers are the order of its arguments."""
    return "\n".join(lines) + "\n"


def clean_areas():
    """The area table of the clean fixture tree."""
    return {
        "schema_version": 1,
        "module_root": MODULE_ROOT,
        "root_test_modules": ["tests", "store_identity"],
        "areas": {
            "store": {
                "test": "src/store/ladybug/tests/store",
                "production": [STORE_ROOT],
            },
            "turn": {
                "test": "src/store/ladybug/tests/turn",
                "production": ["src/store/ladybug/turn.rs"],
                "sibling_modules": ["store_identity"],
            },
        },
    }


def run_cli(*args, cwd=None, timeout=30):
    if not SCRIPT.is_file():
        raise FileNotFoundError(
            f"{SCRIPT} is missing: item 4.4 ships it with this self-test, and "
            "the self-test ships before the script"
        )
    return subprocess.run(
        [sys.executable, "-I", str(SCRIPT), *args],
        cwd=str(cwd) if cwd is not None else None,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


class FixtureTree(unittest.TestCase):
    """A throwaway repository root, plus a directory outside it to run from."""

    def setUp(self):
        self._tmp = tempfile.mkdtemp(prefix="verify-store-index-")
        self.addCleanup(shutil.rmtree, self._tmp, ignore_errors=True)
        base = Path(self._tmp)
        self.root = base / "tree"
        self.elsewhere = base / "elsewhere"
        self.root.mkdir()
        self.elsewhere.mkdir()

    @property
    def areas_path(self):
        return self.root / AREAS

    @property
    def index_path(self):
        return self.root / INDEX

    def write(self, rel, content):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    def remove(self, rel):
        (self.root / rel).unlink()

    def write_areas(self, doc):
        return self.write(AREAS, json.dumps(doc, indent=2) + "\n")

    def build_clean(self, doc=None):
        self.write(
            STORE_ROOT,
            text(
                "#[cfg(test)]",
                "mod tests;",
                "mod turn;",
                "",
                "#[cfg(test)]",
                "mod store_identity;",
            ),
        )
        self.write(MODULE_ROOT, text("mod store;", "mod turn;"))
        self.write(
            "src/store/ladybug/tests/store/one.rs",
            text("#[test]", "fn store_one_marks_the_area() {}"),
        )
        self.write(
            "src/store/ladybug/tests/turn/one.rs",
            text("#[test]", "fn turn_one_marks_the_area() {}"),
        )
        self.write(
            "src/store/ladybug/store_identity.rs",
            text("#[test]", "fn identity_one_marks_the_root_module() {}"),
        )
        self.write("src/store/ladybug/turn.rs", text("pub fn turn_open() {}"))
        return self.write_areas(clean_areas() if doc is None else doc)

    def index(self, *args):
        return run_cli(
            "index",
            "--root",
            str(self.root),
            "--areas",
            str(self.areas_path),
            *args,
            cwd=self.elsewhere,
        )

    def run_out(self, name="generated.md"):
        return self.index("--out", str(self.elsewhere / name))

    def run_check(self):
        return self.index("--check")

    def clean_out(self):
        """Generate the index beside the tree; asserts the tree is clean."""
        result = self.index("--out", str(self.index_path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return self.index_path

    def assert_rule(self, result, code, rule):
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, code, output)
        self.assertIn(f"error: {rule}: ", output, output)

    def assert_out_rule(self, rule):
        self.assert_rule(self.run_out(), 1, rule)

    def assert_out_clean(self):
        result = self.run_out()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


class CleanTree(FixtureTree):
    """The whole tree passes, through both command forms."""

    def mount_from_turn(self, claim=True):
        doc = clean_areas()
        if claim:
            doc["areas"]["turn"]["mounted_test_modules"] = [
                "src/store/ladybug/turn/link_tests.rs"
            ]
        self.build_clean(doc)
        path = self.root / "src/store/ladybug/turn.rs"
        path.write_text(
            path.read_text(encoding="utf-8") + "\n#[cfg(test)]\nmod link_tests;\n",
            encoding="utf-8",
        )
        self.write(
            "src/store/ladybug/turn/link_tests.rs",
            text("#[test]", "fn probe() {}"),
        )
        return run_cli("index", "--root", str(self.root), "--areas", str(self.areas_path),
                       "--out", str(self.index_path))

    def test_a_test_module_mounted_by_a_child_file_is_claimed_and_listed(self):
        result = self.mount_from_turn()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        index = self.index_path.read_text(encoding="utf-8")
        self.assertIn("src/store/ladybug/turn/link_tests.rs", index)

    def test_an_unclaimed_mounted_test_module_fails(self):
        result = self.mount_from_turn(claim=False)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("unmapped test file", result.stdout + result.stderr)

    def test_a_claim_that_nothing_mounts_fails(self):
        doc = clean_areas()
        doc["areas"]["turn"]["mounted_test_modules"] = ["src/store/ladybug/turn.rs"]
        self.build_clean(doc)
        result = run_cli("index", "--root", str(self.root), "--areas", str(self.areas_path),
                         "--out", str(self.index_path))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("unmapped test file", result.stdout + result.stderr)

    def index_again(self):
        return run_cli("index", "--root", str(self.root), "--areas", str(self.areas_path),
                       "--out", str(self.index_path))

    def test_a_mounted_test_module_listed_in_production_fails(self):
        self.mount_from_turn()
        doc = json.loads(self.areas_path.read_text(encoding="utf-8"))
        doc["areas"]["turn"]["production"].append("src/store/ladybug/turn/link_tests.rs")
        self.areas_path.write_text(json.dumps(doc), encoding="utf-8")
        result = self.index_again()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("mounted test module", result.stdout + result.stderr)

    def test_a_malformed_mounted_test_modules_entry_is_unusable_input(self):
        for bad in (["src/store/ladybug/turn.rs", 42], "src/store/ladybug/turn.rs"):
            doc = clean_areas()
            doc["areas"]["turn"]["mounted_test_modules"] = bad
            self.build_clean(doc)
            result = self.index_again()
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertNotIn("Traceback", result.stderr)

    def test_a_mount_inside_a_macro_body_is_not_a_mount(self):
        self.mount_from_turn()
        path = self.root / "src/store/ladybug/turn.rs"
        source = path.read_text(encoding="utf-8").replace(
            "#[cfg(test)]\nmod link_tests;\n",
            "macro_rules! m ( () => ( #[cfg(test)] mod link_tests; ); );\n",
        )
        path.write_text(source, encoding="utf-8")
        result = self.index_again()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("is not a mounted test module", result.stdout + result.stderr)

    def test_a_mounted_module_in_its_own_folder_is_a_test_file(self):
        doc = clean_areas()
        doc["areas"]["turn"]["mounted_test_modules"] = [
            "src/store/ladybug/turn/link_tests/mod.rs"
        ]
        self.build_clean(doc)
        path = self.root / "src/store/ladybug/turn.rs"
        path.write_text(
            path.read_text(encoding="utf-8") + "\n#[cfg(test)]\nmod link_tests;\n",
            encoding="utf-8",
        )
        self.write("src/store/ladybug/turn/link_tests/mod.rs", text("#[test]", "fn probe() {}"))
        result = self.index_again()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_the_out_form_writes_the_index_and_exits_zero(self):
        self.build_clean()
        target = self.elsewhere / "store-index.md"
        result = self.index("--out", str(target))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(target.is_file(), result.stdout + result.stderr)
        self.assertTrue(target.read_bytes().endswith(b"\n"))

    def test_the_check_form_passes_once_the_index_is_written(self):
        self.build_clean()
        written = self.clean_out()
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(written.is_file())

    def test_the_index_ends_with_one_newline(self):
        self.build_clean()
        result = run_cli("index", "--root", str(self.root), "--areas", str(self.areas_path),
                         "--out", str(self.index_path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        written = self.index_path.read_bytes()
        self.assertTrue(written.endswith(b"\n") and not written.endswith(b"\n\n"), written[-20:])

    def test_two_out_runs_are_byte_identical(self):
        self.build_clean()
        first = self.elsewhere / "one.md"
        second = self.elsewhere / "two.md"
        for target in (first, second):
            result = self.index("--out", str(target))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertGreater(len(first.read_bytes()), 0)
        self.assertEqual(first.read_bytes(), second.read_bytes())
        self.assertNotIn(b"\r", first.read_bytes())

    def test_the_index_names_each_area_filter_and_no_test(self):
        self.build_clean()
        content = self.clean_out().read_text(encoding="utf-8")
        self.assertIn("store::ladybug::tests::store", content)
        self.assertIn("store::ladybug::tests::turn", content)
        self.assertIn("src/store/ladybug/tests/turn", content)
        self.assertIn("src/store/ladybug/turn.rs", content)
        self.assertIn("store_identity", content)
        self.assertNotIn("turn_one_marks_the_area", content)
        self.assertNotIn("store_one_marks_the_area", content)
        self.assertLess(
            content.index("store::ladybug::tests::store"),
            content.index("store::ladybug::tests::turn"),
        )


class SizeLimits(FixtureTree):
    """2,000 lines and 120,000 bytes, on the module root and on a helper."""

    def padded_module_root(self, total_lines):
        return text(
            "mod store;",
            "mod turn;",
            *(["// padding"] * (total_lines - 2)),
        )

    def test_a_module_root_at_the_line_limit_passes(self):
        self.build_clean()
        self.write(MODULE_ROOT, self.padded_module_root(LINE_LIMIT))
        self.assert_out_clean()

    def test_a_module_root_one_line_over_the_limit_fails(self):
        self.build_clean()
        self.write(MODULE_ROOT, self.padded_module_root(LINE_LIMIT + 1))
        self.assert_out_rule("oversize")

    def test_a_helper_file_at_the_byte_limit_passes(self):
        self.build_clean()
        self.write(
            "src/store/ladybug/tests/turn/support.rs",
            "x" * (BYTE_LIMIT - 1) + "\n",
        )
        self.assert_out_clean()

    def test_a_helper_file_over_the_byte_limit_fails(self):
        self.build_clean()
        self.write(
            "src/store/ladybug/tests/turn/support.rs",
            "x" * BYTE_LIMIT + "\n",
        )
        self.assert_out_rule("oversize")


class SharedAndModuleFiles(FixtureTree):
    """The planned layout: `tests/common/` and one module file per area."""

    def build_layout(self):
        self.build_clean()
        self.write("src/store/ladybug/tests/common.rs", text("mod seed;"))
        self.write("src/store/ladybug/tests/common/seed.rs", text("pub fn seed() {}"))
        self.write("src/store/ladybug/tests/turn.rs", text("mod one;"))

    def test_shared_helpers_and_area_module_files_are_accepted(self):
        self.build_layout()
        self.assert_out_clean()

    def test_a_test_in_a_shared_helper_fails(self):
        self.build_layout()
        self.write(
            "src/store/ladybug/tests/common/seed.rs",
            text("#[test]", "fn hidden_in_common() {}"),
        )
        self.assert_out_rule("test in shared module")

    def test_an_oversize_shared_helper_fails(self):
        self.build_layout()
        self.write("src/store/ladybug/tests/common/seed.rs", "// x\n" * 2001)
        self.assert_out_rule("oversize")

    def test_a_module_file_for_no_area_still_fails(self):
        self.build_layout()
        self.write("src/store/ladybug/tests/orphan.rs", text("mod one;"))
        self.assert_out_rule("unmapped test file")


TEST_SPELLINGS = (
    '#[tokio::test(flavor = "current_thread")]',
    "#[::tokio::test]",
    "#[r#test]",
)


class TestAttributeSpellings(FixtureTree):
    def test_an_area_holding_only_such_a_test_is_not_empty(self):
        for attribute in TEST_SPELLINGS:
            with self.subTest(attribute=attribute):
                self.build_clean()
                self.write(
                    "src/store/ladybug/tests/turn/one.rs",
                    text(attribute, "async fn turn_one() {}"),
                )
                self.assert_out_clean()

    def test_such_a_test_in_a_shared_helper_fails(self):
        for attribute in TEST_SPELLINGS:
            with self.subTest(attribute=attribute):
                self.build_clean()
                self.write(
                    "src/store/ladybug/tests/common.rs",
                    text(attribute, "async fn hidden() {}"),
                )
                self.assert_out_rule("test in shared module")


class Mapping(FixtureTree):
    """Every file under the store belongs to exactly one area."""

    def test_an_unclaimed_test_file_fails(self):
        self.build_clean()
        self.write(
            "src/store/ladybug/tests/orphan/one.rs",
            text("#[test]", "fn orphan_one_marks_nothing() {}"),
        )
        self.assert_out_rule("unmapped test file")

    def test_an_unclaimed_production_file_fails(self):
        self.build_clean()
        self.write("src/store/ladybug/extra.rs", text("pub fn extra_reader() {}"))
        self.assert_out_rule("unmapped production")

    def test_a_test_subtree_in_two_areas_fails(self):
        self.build_clean()
        self.remove("src/store/ladybug/tests/store/one.rs")
        self.write(MODULE_ROOT, text("mod turn;"))
        doc = clean_areas()
        doc["areas"]["store"]["test"] = "src/store/ladybug/tests/turn"
        self.write_areas(doc)
        self.assert_out_rule("two areas")

    def test_a_listed_path_that_does_not_exist_fails(self):
        self.build_clean()
        doc = clean_areas()
        doc["areas"]["turn"]["production"].append("src/store/ladybug/absent.rs")
        self.write_areas(doc)
        self.assert_out_rule("missing path")

    def test_an_area_holding_no_test_fails(self):
        self.build_clean()
        self.write(
            "src/store/ladybug/tests/store/one.rs",
            text("pub fn store_one_is_not_a_test() {}"),
        )
        self.assert_out_rule("empty area")

    def test_a_new_root_test_module_fails(self):
        self.build_clean()
        self.write(
            STORE_ROOT,
            text(
                "#[cfg(test)]",
                "mod tests;",
                "mod turn;",
                "",
                "#[cfg(test)]",
                "mod store_identity;",
                "",
                "#[cfg(test)]",
                "mod extra_probe;",
            ),
        )
        self.write(
            "src/store/ladybug/extra_probe.rs",
            text("#[test]", "fn extra_probe_one() {}"),
        )
        self.assert_out_rule("unknown root test module")


class UntestedEntries(FixtureTree):
    """An `untested` reason is refused while a test still names the file."""

    def untested_tree(self, test_source):
        self.build_clean()
        self.write(
            "src/store/ladybug/legacy.rs", text("pub fn legacy_marker() {}")
        )
        self.write("src/store/ladybug/tests/turn/one.rs", test_source)
        doc = clean_areas()
        doc["areas"]["turn"]["untested"] = [
            {"path": "src/store/ladybug/legacy.rs", "reason": "no test names it"}
        ]
        self.write_areas(doc)

    def test_an_untested_entry_a_test_names_is_refused(self):
        self.untested_tree(
            text(
                "#[test]",
                "fn turn_one_marks_the_area() {",
                "    legacy_marker();",
                "}",
            )
        )
        self.assert_out_rule("refused untested")

    def test_an_untested_entry_no_test_names_is_accepted(self):
        self.untested_tree(
            text("#[test]", "fn turn_one_marks_the_area() {", "}")
        )
        self.assert_out_clean()


class IndexBytes(FixtureTree):
    """`--check` compares the committed index byte for byte."""

    def test_one_edited_byte_in_the_index_fails(self):
        self.build_clean()
        written = self.clean_out()
        content = written.read_text(encoding="utf-8")
        self.assertGreater(len(content), 0)
        written.write_text(content.replace("store", "st0re", 1), encoding="utf-8")
        self.assert_rule(self.run_check(), 1, "hand-edited index")


class UnusableInput(FixtureTree):
    """Exit 2 for an areas file the run cannot read."""

    def test_a_missing_areas_file_is_unusable_input(self):
        self.build_clean()
        self.areas_path.unlink()
        result = self.run_out()
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertIn(str(self.areas_path), output)

    def test_a_malformed_areas_file_is_unusable_input(self):
        self.write(AREAS, '{ "schema_version": 1, "areas": }\n')
        result = self.run_out()
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertTrue(output.strip(), "exit 2 must say why")


class RootModuleScope(FixtureTree):
    """Root test modules are root-scope `#[cfg(test)] mod name;` declarations."""

    def test_a_nested_cfg_test_mod_is_not_a_root_test_module(self):
        self.build_clean()
        self.write(
            STORE_ROOT,
            text(
                "#[cfg(test)]",
                "mod tests;",
                "mod turn;",
                "",
                "#[cfg(test)]",
                "mod store_identity;",
                "",
                "mod outer {",
                "    #[cfg(test)]",
                "    mod hidden;",
                "}",
            ),
        )
        self.write(
            "src/store/ladybug/outer/hidden.rs",
            text("#[test]", "fn hidden_one() {}"),
        )
        doc = clean_areas()
        doc["areas"]["store"]["production"].append("src/store/ladybug/outer/hidden.rs")
        self.write_areas(doc)
        self.assert_out_clean()

    def test_a_listed_root_test_module_that_is_not_declared_fails(self):
        self.build_clean()
        doc = clean_areas()
        doc["root_test_modules"].append("ghost")
        self.write_areas(doc)
        self.assert_out_rule("root test module not declared")

    def test_a_cfg_test_comma_root_mod_is_a_root_test_module(self):
        self.build_clean()
        self.write(
            STORE_ROOT,
            text(
                "#[cfg(test,)]",
                "mod tests;",
                "mod turn;",
                "",
                "#[cfg(test)]",
                "mod store_identity;",
            ),
        )
        self.assert_out_clean()

    def test_a_raw_cfg_root_mod_is_a_root_test_module(self):
        self.build_clean()
        self.write(
            STORE_ROOT,
            text(
                "#[r#cfg(test)]",
                "mod tests;",
                "mod turn;",
                "",
                "#[cfg(test)]",
                "mod store_identity;",
            ),
        )
        self.assert_out_clean()


class UnscannableSources(FixtureTree):
    """include! and #[path] hide source from the scanners: exit 2."""

    def test_an_include_macro_in_the_store_tree_is_unusable(self):
        self.build_clean()
        self.write(
            "src/store/ladybug/turn.rs",
            text("pub fn turn_open() {}", 'include!("gen.rs");'),
        )
        result = self.run_out()
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertIn("include!", output)
        self.assertNotIn("Traceback", output)

    def test_an_include_macro_inside_a_fn_body_is_unusable(self):
        self.build_clean()
        self.write(
            "src/store/ladybug/turn.rs",
            text("pub fn turn_open() -> i32 {", '    include!("gen.rs");', "    1", "}"),
        )
        result = self.run_out()
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertIn("include!", output)

    def test_a_path_attribute_in_the_store_tree_is_unusable(self):
        self.build_clean()
        self.write(
            STORE_ROOT,
            text(
                "#[cfg(test)]",
                '#[path = "tests.rs"]',
                "mod tests;",
                "mod turn;",
                "",
                "#[cfg(test)]",
                "mod store_identity;",
            ),
        )
        result = self.run_out()
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertIn("#[path]", output)
        self.assertNotIn("Traceback", output)


class StrictJsonAreas(FixtureTree):
    """A repeated key or non-UTF-8 areas file is exit 2 without a traceback."""

    def test_a_repeated_key_in_the_areas_file_is_unusable(self):
        self.build_clean()
        doc = json.dumps(clean_areas(), indent=2) + "\n"
        self.write(AREAS, doc.replace('"schema_version": 1', '"schema_version": 1, "schema_version": 2', 1))
        result = self.run_out()
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertIn("repeated", output)
        self.assertNotIn("Traceback", output)

    def test_a_non_utf8_areas_file_is_unusable(self):
        self.build_clean()
        self.areas_path.write_bytes(b'{"schema_version": 1, "areas": {}, "m": "\xff"}')
        result = self.run_out()
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertNotIn("Traceback", output)


class ModuleRootRuleNames(FixtureTree):
    """A test attribute in the module root is `test in module root`."""

    def test_a_test_attribute_in_the_module_root_fails_under_its_own_rule(self):
        self.build_clean()
        self.write(MODULE_ROOT, text("#[test]", "fn root_test() {}"))
        self.assert_rule(self.run_out(), 1, "test in module root")

    def test_a_module_root_over_the_byte_limit_fails(self):
        self.build_clean()
        self.write(MODULE_ROOT, "x" * (BYTE_LIMIT + 1) + "\n")
        self.assert_out_rule("oversize")


class UntestedNameKinds(FixtureTree):
    """`refused untested` also collects macro_rules! and union names."""

    def untested_tree(self, legacy_source, test_source):
        self.build_clean()
        self.write("src/store/ladybug/legacy.rs", legacy_source)
        self.write("src/store/ladybug/tests/turn/one.rs", test_source)
        doc = clean_areas()
        doc["areas"]["turn"]["untested"] = [
            {"path": "src/store/ladybug/legacy.rs", "reason": "no test names it"}
        ]
        self.write_areas(doc)

    def test_a_macro_rules_name_named_by_a_test_is_refused(self):
        self.untested_tree(
            text("macro_rules! legacy_marker {", "    () => {};", "}"),
            text("#[test]", "fn turn_one_marks_the_area() {", "    legacy_marker!();", "}"),
        )
        self.assert_out_rule("refused untested")

    def test_a_union_name_named_by_a_test_is_refused(self):
        self.untested_tree(
            text("pub union LegacyUnion {", "    a: u32,", "    b: f32,", "}"),
            text("#[test]", "fn turn_one_marks_the_area() {", "    let u: LegacyUnion;", "}"),
        )
        self.assert_out_rule("refused untested")


class RootTestModuleFileInProduction(FixtureTree):
    """A root test module's file may not be listed in production."""

    def test_a_root_test_module_file_listed_in_production_fails(self):
        self.build_clean()
        doc = clean_areas()
        doc["areas"]["store"]["production"].append("src/store/ladybug/store_identity.rs")
        self.write_areas(doc)
        result = self.run_out()
        output = result.stdout + result.stderr
        self.assert_rule(result, 1, "unmapped production")
        self.assertIn("store_identity", output)


if __name__ == "__main__":
    unittest.main()
