#!/usr/bin/env python3
"""Fixture tests for scripts/verify-cfg-boundary.py (TDD red-first)."""
import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-cfg-boundary.py")
REPO_ROOT = Path(__file__).resolve().parents[1]


def write(root: Path, rel: str, text: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def run_cli(*args: str, timeout: int = 20) -> subprocess.CompletedProcess:
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        capture_output=True,
        text=True,
        timeout=timeout,
    )


# ---------------------------------------------------------------------------
# cfg-boundary: spec 2026-12-25-ladybug-m51-tooling-design.md, section 4.3.
#
# The spec names three `--expect` rules verbatim (`missing site`, `unexpected
# site`, `unsorted`), so those fixtures pin the exact message prefix. It names
# no rule for the cfg / test-attribute / test-import / changes rules, so those
# fixtures pin the exit code, the `error: <rule>: <detail>` shape and the path
# or item the detail must name, and not a rule name this file invents.
# ---------------------------------------------------------------------------

CFG_BOUNDARY_ROOT = """mod turn;

#[cfg(test)]
mod tests;
"""

CFG_BOUNDARY_TURN = """pub fn tick() -> i32 {
    1
}

#[cfg(test)]
pub fn read_attempts() -> u64 {
    0
}
"""

CFG_BOUNDARY_TESTS = """use super::turn;

pub(crate) fn seed() -> i32 {
    1
}

#[test]
fn works() {
    assert_eq!(seed(), turn::tick());
}
"""

CFG_BOUNDARY_SIBLING_MODULE = "turn_holder_tests"

CFG_BOUNDARY_SIBLING = """use super::tests::seed;

#[test]
fn sibling_reads_the_module_root_helper() {
    assert_eq!(seed(), 1);
}
"""

EXPECTED_ROOT_TEST_MODULES = (
    "tests",
    "store_identity",
    "identity_properties",
    "store_limits_tests",
    "checkpoint_latch_tests",
    "valid_to_tests",
    "turn_holder_tests",
    "wal_zero_record",
    "wal_semantic_loss",
    "wal_preservation",
    "fault_injection",
    "alias_race_hook",
    "managed_projection_probe",
    "store_migration",
    "ontology_projection_tx_tests",
)


def write_cfg_boundary_tree(root: Path) -> None:
    """A store tree whose only test module is the root `mod tests;`."""
    write(root, "src/store/ladybug.rs", CFG_BOUNDARY_ROOT)
    write(root, "src/store/ladybug/turn.rs", CFG_BOUNDARY_TURN)
    write(root, "src/store/ladybug/tests.rs", CFG_BOUNDARY_TESTS)


def run_cfg_boundary(root: Path, *extra: str) -> subprocess.CompletedProcess:
    return run_cli("--root", str(root), *extra)


def cfg_boundary_errors(stderr: str) -> list[str]:
    return [line for line in stderr.splitlines() if line.startswith("error: ")]


def cfg_boundary_pair(site: dict) -> tuple[str, str]:
    return (site["path"], site["item"])


class CfgBoundaryTests(unittest.TestCase):
    """Fixtures for the verify-cfg-boundary.py script (spec section 4.3)."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.tree = self.root / "repo"
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write_tree(self) -> None:
        write_cfg_boundary_tree(self.tree)

    def test_a_test_in_a_production_file_fails_under_any_spelling(self):
        for attribute in (
            "#[test]",
            "#[::tokio::test]",
            "#[::core::prelude::v1::test]",
            '#[tokio::test(flavor = "current_thread")]',
        ):
            with self.subTest(attribute=attribute):
                self.write_tree()
                write(
                    self.tree,
                    "src/store/ladybug/turn.rs",
                    f"{CFG_BOUNDARY_TURN}\n{attribute}\nasync fn stray() {{}}\n",
                )
                result = run_cfg_boundary(self.tree)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("test attribute in production file", result.stderr)

    def assert_stray_test_fails(self, rel: str) -> None:
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"test attribute in production file: {rel}", result.stderr)

    def test_a_root_module_that_also_builds_outside_tests_is_not_a_test_file(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug.rs",
            CFG_BOUNDARY_ROOT
            + '\n#[cfg(any(test, feature = "probe"))]\nmod probe;\n',
        )
        write(self.tree, "src/store/ladybug/probe.rs", "#[test]\nfn stray() {}\n")
        self.assert_stray_test_fails("src/store/ladybug/probe.rs")

    def test_an_inline_test_module_does_not_exempt_the_file_around_it(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug.rs",
            CFG_BOUNDARY_ROOT
            + "\n#[cfg(test)]\nmod helpers {\n    pub fn seed() {}\n}\n"
            + "\n#[test]\nfn stray() {}\n",
        )
        self.assert_stray_test_fails("src/store/ladybug.rs")

    def sites_doc(self, root: Path, name: str) -> dict:
        path = self.artifacts / name
        result = run_cfg_boundary(root, "--out", str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(path.is_file(), result.stdout + result.stderr)
        return json.loads(path.read_text(encoding="utf-8"))

    def write_site_file(self, doc: dict, name: str) -> Path:
        path = self.artifacts / name
        path.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
        return path

    def two_site_doc(self) -> dict:
        """The fixture tree's sites: the root test mod and one turn.rs item."""
        doc = self.sites_doc(self.tree, "sites.json")
        self.assertEqual(doc["schema_version"], 1, doc)
        items = {site["item"] for site in doc["sites"]}
        self.assertIn("mod:store::ladybug::tests", items, doc)
        self.assertIn("fn:store::ladybug::turn::read_attempts", items, doc)
        self.assertEqual(len(doc["sites"]), 2, doc)
        return doc

    def test_passes_on_todays_tree_and_records_root_test_mods(self) -> None:
        doc = self.sites_doc(REPO_ROOT, "today-sites.json")
        pairs = [cfg_boundary_pair(site) for site in doc["sites"]]
        self.assertEqual(pairs, sorted(pairs), "sites must be in order")
        root_mods = set()
        for path_name, item in pairs:
            if path_name != "src/store/ladybug.rs":
                continue
            match = re.fullmatch(r"mod:store::ladybug::([A-Za-z0-9_]+)", item)
            if match:
                root_mods.add(match.group(1))
        self.assertEqual(root_mods, set(EXPECTED_ROOT_TEST_MODULES))

    def test_passes_on_a_clean_fixture_tree(self) -> None:
        self.write_tree()
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        self.two_site_doc()

    def test_root_test_mod_without_cfg_test_fails(self) -> None:
        self.write_tree()
        write(self.tree, "src/store/ladybug.rs", "mod turn;\n\nmod tests;\n")
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        errors = cfg_boundary_errors(result.stderr)
        self.assertTrue(errors, result.stderr)
        self.assertTrue(
            any(
                "src/store/ladybug.rs" in line and "mod tests" in line
                for line in errors
            ),
            result.stderr,
        )

    def test_test_attribute_in_a_production_file_fails(self) -> None:
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\n#[test]\nfn probe() {\n    assert!(true);\n}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        errors = cfg_boundary_errors(result.stderr)
        self.assertTrue(errors, result.stderr)
        self.assertTrue(
            any("src/store/ladybug/turn.rs" in line for line in errors), result.stderr
        )

    def test_production_import_of_the_test_module_fails(self) -> None:
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            "use super::tests::seed;\n\n" + CFG_BOUNDARY_TURN,
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        errors = cfg_boundary_errors(result.stderr)
        self.assertTrue(errors, result.stderr)
        self.assertTrue(
            any(
                "src/store/ladybug/turn.rs" in line and "super::tests" in line
                for line in errors
            ),
            result.stderr,
        )

    def test_expect_missing_one_site_fails(self) -> None:
        self.write_tree()
        doc = self.two_site_doc()
        dropped = doc["sites"].pop(0)
        expect = self.write_site_file(doc, "expect-missing.json")
        result = run_cfg_boundary(self.tree, "--expect", str(expect))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertTrue(
            result.stderr.startswith("error: missing site: "), result.stderr
        )
        self.assertIn(dropped["item"], result.stderr)

    def test_expect_with_one_extra_site_fails(self) -> None:
        self.write_tree()
        doc = self.two_site_doc()
        ghost = {
            "path": "src/store/ladybug/turn.rs",
            "item": "fn:store::ladybug::turn::ghost",
            "cfg": "test",
        }
        doc["sites"] = sorted(doc["sites"] + [ghost], key=cfg_boundary_pair)
        expect = self.write_site_file(doc, "expect-extra.json")
        result = run_cfg_boundary(self.tree, "--expect", str(expect))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertTrue(
            result.stderr.startswith("error: unexpected site: "), result.stderr
        )
        self.assertIn(ghost["item"], result.stderr)

    def test_expect_with_unsorted_sites_fails(self) -> None:
        self.write_tree()
        doc = self.two_site_doc()
        doc["sites"] = list(reversed(doc["sites"]))
        expect = self.write_site_file(doc, "expect-unsorted.json")
        result = run_cfg_boundary(self.tree, "--expect", str(expect))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertTrue(result.stderr.startswith("error: unsorted"), result.stderr)

    def test_base_changes_must_describe_the_difference(self) -> None:
        base_tree = self.root / "base"
        head_tree = self.root / "head"
        write_cfg_boundary_tree(base_tree)
        write_cfg_boundary_tree(head_tree)
        write(
            head_tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\n#[cfg(test)]\npub fn extra_hook() -> u64 {\n    0\n}\n",
        )
        base_doc = self.sites_doc(base_tree, "base.json")
        head_doc = self.sites_doc(head_tree, "head.json")
        base_pairs = {cfg_boundary_pair(site) for site in base_doc["sites"]}
        head_pairs = {cfg_boundary_pair(site) for site in head_doc["sites"]}
        additions = [
            {"path": path, "item": item}
            for path, item in sorted(head_pairs - base_pairs)
        ]
        removals = [
            {"path": path, "item": item}
            for path, item in sorted(base_pairs - head_pairs)
        ]
        self.assertEqual(len(additions), 1, additions)
        self.assertEqual(removals, [], removals)

        base_doc["changes"] = {"additions": additions, "removals": removals}
        matched = self.write_site_file(base_doc, "base-matched.json")
        result = run_cfg_boundary(head_tree, "--base", str(matched))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        base_doc["changes"] = {"additions": [], "removals": removals}
        mismatched = self.write_site_file(base_doc, "base-mismatched.json")
        result = run_cfg_boundary(head_tree, "--base", str(mismatched))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        errors = cfg_boundary_errors(result.stderr)
        self.assertTrue(errors, result.stderr)
        self.assertTrue(any("changes" in line for line in errors), result.stderr)

    def test_new_root_test_mod_fails(self) -> None:
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug.rs",
            CFG_BOUNDARY_ROOT + "\n#[cfg(test)]\nmod extra;\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        errors = cfg_boundary_errors(result.stderr)
        self.assertTrue(errors, result.stderr)
        self.assertTrue(any("extra" in line for line in errors), result.stderr)

    def test_malformed_expect_and_base_json_fail(self) -> None:
        self.write_tree()
        for flag in ("--expect", "--base"):
            with self.subTest(flag=flag):
                broken = self.artifacts / f"broken{flag}.json"
                broken.write_text('{"schema_version": 1, "sites": [\n', encoding="utf-8")
                result = run_cfg_boundary(self.tree, flag, str(broken))
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertTrue(
                    result.stderr.startswith("error: "), result.stderr
                )

    def test_a_use_gated_on_more_than_test_is_still_production(self) -> None:
        for gate in ("cfg(not(test))", 'cfg(any(test, feature = "probe"))'):
            with self.subTest(gate=gate):
                self.write_tree()
                path = self.tree / "src/store/ladybug/turn.rs"
                path.write_text(
                    path.read_text(encoding="utf-8")
                    + f"\n#[{gate}]\nuse super::tests::seed;\n",
                    encoding="utf-8",
                )
                result = run_cfg_boundary(self.tree)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)

    def test_sibling_test_module_may_hold_tests_and_use_tests(self) -> None:
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug.rs",
            CFG_BOUNDARY_ROOT
            + f"\n#[cfg(test)]\nmod {CFG_BOUNDARY_SIBLING_MODULE};\n",
        )
        write(
            self.tree,
            f"src/store/ladybug/{CFG_BOUNDARY_SIBLING_MODULE}.rs",
            CFG_BOUNDARY_SIBLING,
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        doc = self.sites_doc(self.tree, "sibling-sites.json")
        pairs = [cfg_boundary_pair(site) for site in doc["sites"]]
        self.assertEqual(pairs, sorted(pairs), "sites must be in order")
        self.assertIn(
            ("src/store/ladybug.rs", f"mod:store::ladybug::{CFG_BOUNDARY_SIBLING_MODULE}"),
            pairs,
        )


if __name__ == "__main__":
    unittest.main()
