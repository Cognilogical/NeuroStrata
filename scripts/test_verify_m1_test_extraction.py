#!/usr/bin/env python3
"""Unit and mutation tests for verify_m1_test_extraction.py.

Every check is exercised twice: once on an unmutated fixture tree, which must
pass, and once per mutant, which must fail that specific check. Fixtures are
synthetic temporary trees; the real source tree is never modified.
"""
from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import verify_m1_test_extraction as m1  # noqa: E402

BASE_LINES = 100


class FixtureTestCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="m1-eval-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def write(self, rel: str, text: str) -> Path:
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def write_tree(self, base: str, files: dict[str, str]) -> Path:
        root = self.root / base
        for rel, text in files.items():
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        return root


# ---------------------------------------------------------------------------
# S1 - test names and ignored state
# ---------------------------------------------------------------------------

S1_BASE = """\
alpha::one: test
alpha::two: test
beta::ignored_one: test, ignored
beta::bench: benchmark
"""


class TestListTests(FixtureTestCase):
    def _lists(self, base: str, head: str) -> tuple[Path, Path]:
        return self.write("base.txt", base), self.write("head.txt", head)

    def test_identical_lists_pass(self) -> None:
        base, head = self._lists(S1_BASE, S1_BASE)
        self.assertEqual(m1.check_s1(base, head), [])

    def test_approved_new_test_passes_only_when_really_new(self) -> None:
        base, head = self._lists(S1_BASE, S1_BASE + "alpha::three: test\n")
        self.assertEqual(m1.check_s1(base, head, ("alpha::three",)), [])
        self.assertTrue(m1.check_s1(base, head), "unapproved addition must fail")

    def test_approved_new_test_cannot_hide_a_rename_or_a_drop(self) -> None:
        base, head = self._lists(S1_BASE, S1_BASE.replace("alpha::one", "alpha::uno"))
        failures = m1.check_s1(base, head, ("alpha::uno",))
        self.assertTrue(any("dropped" in line and "alpha::one" in line for line in failures))

    def test_approved_new_test_that_exists_or_is_missing_fails(self) -> None:
        base, head = self._lists(S1_BASE, S1_BASE)
        failures = m1.check_s1(base, head, ("alpha::one",))
        self.assertTrue(any("already exists at base" in line for line in failures))
        failures = m1.check_s1(base, head, ("alpha::ghost",))
        self.assertTrue(any("missing at head" in line for line in failures))

    def test_dropped_test_fails(self) -> None:
        base, head = self._lists(S1_BASE, S1_BASE.replace("alpha::two: test\n", ""))
        failures = m1.check_s1(base, head)
        self.assertTrue(any("dropped" in line and "alpha::two" in line for line in failures))

    def test_renamed_test_fails(self) -> None:
        base, head = self._lists(S1_BASE, S1_BASE.replace("alpha::one", "alpha::uno"))
        failures = m1.check_s1(base, head)
        self.assertTrue(any("dropped" in line and "alpha::one" in line for line in failures))
        self.assertTrue(any("added or renamed" in line and "alpha::uno" in line for line in failures))

    def test_newly_ignored_test_fails(self) -> None:
        base, head = self._lists(S1_BASE, S1_BASE.replace("alpha::one: test", "alpha::one: test, ignored"))
        failures = m1.check_s1(base, head)
        self.assertTrue(any("ignored state changed for alpha::one" in line for line in failures))

    def test_unignored_test_fails(self) -> None:
        base, head = self._lists(S1_BASE, S1_BASE.replace("beta::ignored_one: test, ignored", "beta::ignored_one: test"))
        failures = m1.check_s1(base, head)
        self.assertTrue(any("ignored state changed for beta::ignored_one" in line for line in failures))

    def test_real_libtest_listing_newly_ignored_test_fails(self) -> None:
        plain = "alpha::one: test\nalpha::two: test\n"
        base, head = self._lists(plain, plain)
        empty = self.write("base-ign.txt", "\n0 tests, 0 benchmarks\n")
        ign = self.write("head-ign.txt", "alpha::one: test\n\n1 test, 0 benchmarks\n")
        self.assertEqual(m1.check_s1(base, head), [], "plain lists cannot see #[ignore]")
        failures = m1.check_s1(base, head, (), empty, ign)
        self.assertTrue(any("ignored state changed for alpha::one" in line for line in failures))

    def test_real_libtest_listing_unchanged_ignored_set_passes(self) -> None:
        plain = "alpha::one: test\nalpha::two: test\n"
        base, head = self._lists(plain, plain)
        ign = self.write("ign.txt", "alpha::two: test\n\n1 test, 0 benchmarks\n")
        self.assertEqual(m1.check_s1(base, head, (), ign, ign), [])

    def test_ignored_list_naming_unknown_test_fails(self) -> None:
        plain = "alpha::one: test\n"
        base, head = self._lists(plain, plain)
        ign = self.write("ign.txt", "ghost: test\n\n1 test, 0 benchmarks\n")
        failures = m1.check_s1(base, head, (), ign, ign)
        self.assertTrue(any("unknown test" in line for line in failures))

    def test_ignored_list_without_libtest_summary_fails_closed(self) -> None:
        plain = "alpha::one: test\n"
        base, head = self._lists(plain, plain)
        empty = self.write("empty.txt", "")
        failures = m1.check_s1(base, head, (), empty, empty)
        self.assertTrue(any("no libtest summary" in line for line in failures))

    def test_empty_check_selection_fails(self) -> None:
        self.assertNotEqual(m1.main(["--checks", ""]), 0)

    def test_only_one_ignored_list_fails(self) -> None:
        plain = "alpha::one: test\n"
        base, head = self._lists(plain, plain)
        ign = self.write("ign.txt", "\n0 tests, 0 benchmarks\n")
        failures = m1.check_s1(base, head, (), ign, None)
        self.assertTrue(any("both --base-ignored-list" in line for line in failures))

    def test_cli_requires_ignored_lists(self) -> None:
        base, head = self._lists("alpha::one: test\n", "alpha::one: test\n")
        argv = ["--checks", "S1", "--base-test-list", str(base), "--head-test-list", str(head)]
        self.assertNotEqual(m1.main(argv), 0)
        ign = self.write("ign.txt", "\n0 tests, 0 benchmarks\n")
        argv += ["--base-ignored-list", str(ign), "--head-ignored-list", str(ign)]
        self.assertEqual(m1.main(argv), 0)

    def test_missing_input_fails_closed(self) -> None:
        base, _head = self._lists(S1_BASE, S1_BASE)
        failures = m1.check_s1(base, None)
        self.assertTrue(any("missing --head-test-list" in line for line in failures))

    def test_missing_file_fails_closed(self) -> None:
        failures = m1.check_s1(self.root / "nope.txt", self.root / "nope2.txt")
        self.assertTrue(failures)
        self.assertTrue(all(line.startswith("S1:") for line in failures))

    def test_empty_list_fails_closed(self) -> None:
        base = self.write("base.txt", "0 tests, 0 benchmarks\n")
        head = self.write("head.txt", S1_BASE)
        failures = m1.check_s1(base, head)
        self.assertTrue(any("no test entries" in line for line in failures))


# ---------------------------------------------------------------------------
# S3 - root declarations, child files, visibility
# ---------------------------------------------------------------------------

S3_CLEAN_ROOT = """\
use std::collections::HashMap;

#[cfg(test)]
mod alpha;

/// Probe docs stay on the declaration.
#[cfg(test)]
pub(crate) mod managed_projection_probe;

fn production() -> usize {
    1
}
"""


class RootDeclarationTests(FixtureTestCase):
    BATCH = ["alpha", "managed_projection_probe"]

    def _fixture(self, root_text: str = S3_CLEAN_ROOT, files: tuple[str, ...] = ("alpha.rs", "managed_projection_probe.rs")) -> Path:
        tree = self.write_tree("repo", {"src/store/ladybug.rs": root_text})
        for name in files:
            (tree / "src/store/ladybug").mkdir(parents=True, exist_ok=True)
            (tree / "src/store/ladybug" / name).write_text("fn helper() {}\n", encoding="utf-8")
        return tree

    def test_fault_injection_must_stay_above_the_fault_injected_macro(self) -> None:
        batch = ["fault_injection"]
        macro = "macro_rules! fault_injected {\n    () => {};\n}\n"
        ok = "#[cfg(test)]\nmod fault_injection;\n\n" + macro
        bad = macro + "\n#[cfg(test)]\nmod fault_injection;\n"
        tree = self.write_tree("ok", {"src/store/ladybug.rs": ok})
        (tree / "src/store/ladybug").mkdir(parents=True)
        (tree / "src/store/ladybug/fault_injection.rs").write_text("fn x() {}\n", encoding="utf-8")
        self.assertEqual(m1.check_s3(tree, batch), [])
        tree = self.write_tree("bad", {"src/store/ladybug.rs": bad})
        (tree / "src/store/ladybug").mkdir(parents=True)
        (tree / "src/store/ladybug/fault_injection.rs").write_text("fn x() {}\n", encoding="utf-8")
        failures = m1.check_s3(tree, batch)
        self.assertTrue(any("after `macro_rules! fault_injected`" in line for line in failures))

    def test_clean_fixture_passes(self) -> None:
        self.assertEqual(m1.check_s3(self._fixture(), self.BATCH), [])

    def test_raw_string_module_text_is_not_a_declaration(self) -> None:
        text = S3_CLEAN_ROOT + '\nconst FIXTURE: &str = r#"mod alpha { fn fake() {} }"#;\n'
        self.assertEqual(m1.check_s3(self._fixture(text), self.BATCH), [])

    def test_module_left_inline_fails(self) -> None:
        text = S3_CLEAN_ROOT.replace(
            "#[cfg(test)]\nmod alpha;",
            "#[cfg(test)]\nmod alpha {\n    fn helper() {}\n}",
        )
        failures = m1.check_s3(self._fixture(text), self.BATCH)
        self.assertTrue(any("alpha" in line and "still inline" in line for line in failures))

    def test_missing_child_file_fails(self) -> None:
        tree = self._fixture(files=("managed_projection_probe.rs",))
        failures = m1.check_s3(tree, self.BATCH)
        self.assertTrue(any("alpha" in line and "missing direct child file" in line for line in failures))

    def test_narrowed_visibility_fails(self) -> None:
        text = S3_CLEAN_ROOT.replace("pub(crate) mod managed_projection_probe;", "mod managed_projection_probe;")
        failures = m1.check_s3(self._fixture(text), self.BATCH)
        self.assertTrue(any("managed_projection_probe" in line and "visibility" in line for line in failures))

    def test_widened_visibility_fails(self) -> None:
        text = S3_CLEAN_ROOT.replace("pub(crate) mod managed_projection_probe;", "pub mod managed_projection_probe;")
        failures = m1.check_s3(self._fixture(text), self.BATCH)
        self.assertTrue(any("managed_projection_probe" in line and "visibility" in line for line in failures))

    def test_missing_cfg_test_attribute_fails(self) -> None:
        text = S3_CLEAN_ROOT.replace("#[cfg(test)]\nmod alpha;", "mod alpha;")
        failures = m1.check_s3(self._fixture(text), self.BATCH)
        self.assertTrue(any("alpha" in line and "cfg(test)" in line for line in failures))

    def test_duplicate_declaration_fails(self) -> None:
        text = S3_CLEAN_ROOT + "\n#[cfg(test)]\nmod alpha;\n"
        failures = m1.check_s3(self._fixture(text), self.BATCH)
        self.assertTrue(any("alpha" in line and "exactly one" in line for line in failures))

    def test_missing_root_fails_closed(self) -> None:
        failures = m1.check_s3(self.root / "empty", self.BATCH)
        self.assertTrue(any("missing" in line for line in failures))


# ---------------------------------------------------------------------------
# S4 - root line-count shrink
# ---------------------------------------------------------------------------


class RootShrinkTests(FixtureTestCase):
    def _root(self, lines: int) -> Path:
        tree = self.write_tree("repo", {"src/store/ladybug.rs": "fn x() {}\n" * lines})
        return tree

    def test_shrunk_root_passes(self) -> None:
        self.assertEqual(m1.check_s4(self._root(45), BASE_LINES, 60, 5), [])

    def test_unshrunk_root_fails(self) -> None:
        failures = m1.check_s4(self._root(BASE_LINES), BASE_LINES, 60, 5)
        self.assertTrue(any("shrank 0" in line for line in failures))

    def test_partial_shrink_below_tolerance_fails(self) -> None:
        failures = m1.check_s4(self._root(50), BASE_LINES, 60, 5)
        self.assertTrue(any("expected at least 55" in line for line in failures))

    def test_missing_expected_numbers_fail_closed(self) -> None:
        tree = self._root(BASE_LINES)
        self.assertTrue(m1.check_s4(tree, None, 60, 5))
        self.assertTrue(m1.check_s4(tree, BASE_LINES, None, 5))

    def test_missing_root_fails_closed(self) -> None:
        self.assertTrue(m1.check_s4(self.root / "empty", BASE_LINES, 60, 5))


# ---------------------------------------------------------------------------
# S6 - production module-tree text identity
# ---------------------------------------------------------------------------

S6_BASE_ROOT = """\
use std::fmt;

pub fn alpha() -> usize {
    1
}

#[cfg(test)]
mod tests {
    #[test]
    fn one() {
        assert_eq!(super::alpha(), 1);
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    fn helper() {}
}
"""

S6_HEAD_ROOT = """\
use std::fmt;

pub fn alpha() -> usize {
    1
}

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod unix_tests;
"""

S6_TESTS_RS = """\
#[test]
fn one() {
    assert_eq!(super::alpha(), 1);
}
"""


class ProductionTextTests(FixtureTestCase):
    def _trees(self, head_root: str = S6_HEAD_ROOT, tests_body: str = S6_TESTS_RS) -> tuple[Path, Path]:
        base = self.write_tree(
            "base",
            {
                "src/store/ladybug.rs": S6_BASE_ROOT,
            },
        )
        head = self.write_tree(
            "head",
            {
                "src/store/ladybug.rs": head_root,
                "src/store/ladybug/tests.rs": tests_body,
                "src/store/ladybug/unix_tests.rs": "fn helper() {}\n",
            },
        )
        return base, head

    def test_extraction_with_changed_test_text_passes(self) -> None:
        base, head = self._trees(tests_body="#[test]\nfn one() {\n    assert_eq!(super::alpha(), 42);\n}\n")
        self.assertEqual(m1.check_s6(head, None, base, None), [])

    def test_production_text_change_fails(self) -> None:
        base, head = self._trees(head_root=S6_HEAD_ROOT.replace("    1\n", "    2\n"))
        failures = m1.check_s6(head, None, base, None)
        self.assertTrue(any("production module-tree text changed" in line for line in failures))

    def test_pinned_base_hash_passes_and_mutant_fails(self) -> None:
        base, head = self._trees()
        pinned = m1.production_tree_hash(m1._tree_contents_from_root(base))
        self.assertEqual(m1.check_s6(head, None, None, pinned), [])
        failures = m1.check_s6(head, None, None, "0" * 64)
        self.assertTrue(failures)

    def test_missing_base_input_fails_closed(self) -> None:
        _base, head = self._trees()
        failures = m1.check_s6(head, None, None, None)
        self.assertTrue(any("missing base input" in line for line in failures))

    def test_bad_pinned_hash_fails_closed(self) -> None:
        _base, head = self._trees()
        failures = m1.check_s6(head, None, None, "not-a-hash")
        self.assertTrue(any("invalid --base-production-hash" in line for line in failures))

    def test_unresolved_external_module_fails_closed(self) -> None:
        base, _head = self._trees()
        head = self.write_tree(
            "broken",
            {"src/store/ladybug.rs": "mod production_module;\n"},
        )
        failures = m1.check_s6(head, None, base, None)
        self.assertTrue(any("cannot hash head tree" in line for line in failures))


# ---------------------------------------------------------------------------
# S7 - location-dependent macros in moved files
# ---------------------------------------------------------------------------


class LocationMacroTests(FixtureTestCase):
    def _tree(self, body: str | None, name: str = "alpha") -> Path:
        tree = self.write_tree("repo", {"src/store/ladybug.rs": "#[cfg(test)]\nmod alpha;\n"})
        if body is not None:
            (tree / "src/store/ladybug").mkdir(parents=True, exist_ok=True)
            (tree / "src/store/ladybug" / f"{name}.rs").write_text(body, encoding="utf-8")
        return tree

    def test_clean_file_passes(self) -> None:
        self.assertEqual(m1.check_s7(self._tree("fn helper() -> usize { 1 }\n"), ["alpha"]), [])

    def test_line_macro_fails(self) -> None:
        failures = m1.check_s7(self._tree("fn helper() -> u32 { line!() }\n"), ["alpha"])
        self.assertTrue(any("line! at line 1" in line for line in failures))

    def test_include_str_macro_fails(self) -> None:
        failures = m1.check_s7(self._tree('const DATA: &str = include_str!("data.txt");\n'), ["alpha"])
        self.assertTrue(any("include_str!" in line for line in failures))

    def test_module_path_macro_fails(self) -> None:
        failures = m1.check_s7(self._tree("fn name() -> &'static str { module_path!() }\n"), ["alpha"])
        self.assertTrue(any("module_path!" in line for line in failures))

    def test_module_path_is_allowed_in_the_test_module(self) -> None:
        root = self._tree("fn name() -> &'static str { module_path!() }\n")
        child = root / m1.CHILD_DIR_REL
        (child / "alpha.rs").rename(child / "tests.rs")
        self.assertEqual(m1.check_s7(root, ["tests"]), [])
        (child / "tests.rs").write_text('const D: &str = include_str!("d");\n', encoding="utf-8")
        self.assertTrue(any("include_str!" in line for line in m1.check_s7(root, ["tests"])))

    def test_missing_moved_file_fails_closed(self) -> None:
        failures = m1.check_s7(self._tree(None), ["alpha"])
        self.assertTrue(any("missing moved file" in line for line in failures))


# ---------------------------------------------------------------------------
# S2 - mechanical verifier against the base manifest
# ---------------------------------------------------------------------------

S2_BASE_ROOT = """\
use std::collections::HashMap;

pub fn alpha() -> usize {
    1
}

#[cfg(test)]
mod tests {
    #[test]
    fn one() {
        assert_eq!(super::alpha(), 1);
    }
}
"""

S2_HEAD_ROOT = """\
use std::collections::HashMap;

pub fn alpha() -> usize {
    1
}

#[cfg(test)]
mod tests;
"""

S2_TESTS_RS = """\
#[test]
fn one() {
    assert_eq!(super::alpha(), 1);
}
"""


class VerifierTests(FixtureTestCase):
    def setUp(self) -> None:
        super().setUp()
        self.base = self.write_tree("base", {"src/store/ladybug.rs": S2_BASE_ROOT})
        self.head = self.write_tree(
            "head",
            {
                "src/store/ladybug.rs": S2_HEAD_ROOT,
                "src/store/ladybug/tests.rs": S2_TESTS_RS,
            },
        )
        self.manifest = self.root / "base-manifest.json"
        delta = self.root / "delta.json"
        delta.write_text('{"schema_version": 1, "additions": [], "changes": []}\n', encoding="utf-8")
        self.delta = delta
        verifier = m1.SCRIPT_DIR / "verify-store-split.py"
        subprocess.run(
            [
                sys.executable,
                str(verifier),
                "inventory",
                "--root",
                str(self.base),
                "--out",
                str(self.manifest),
            ],
            check=True,
            capture_output=True,
            text=True,
        )

    def test_clean_extraction_passes(self) -> None:
        self.assertEqual(m1.check_s2(self.head, self.manifest, self.delta), [])

    def test_changed_production_item_fails(self) -> None:
        (self.head / "src/store/ladybug.rs").write_text(
            S2_HEAD_ROOT.replace("    1\n", "    2\n"), encoding="utf-8"
        )
        failures = m1.check_s2(self.head, self.manifest, self.delta)
        self.assertTrue(any("verify failed" in line for line in failures))
        self.assertTrue(any("changed" in line for line in failures))

    def test_changed_moved_body_fails(self) -> None:
        (self.head / "src/store/ladybug/tests.rs").write_text(
            S2_TESTS_RS.replace("1", "2"), encoding="utf-8"
        )
        failures = m1.check_s2(self.head, self.manifest, self.delta)
        self.assertTrue(any("verify failed" in line for line in failures))

    def test_missing_inputs_fail_closed(self) -> None:
        self.assertTrue(m1.check_s2(self.head, None, self.delta))
        self.assertTrue(m1.check_s2(self.head, self.manifest, None))


if __name__ == "__main__":
    unittest.main()
