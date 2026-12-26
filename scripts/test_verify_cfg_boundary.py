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
    "test_support",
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

    def test_a_precise_capture_bound_does_not_hide_the_body_after_it(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + "\npub fn capture<'a>(x: &'a u8) -> impl Sized + use<'a> {\n"
            + "    use super::tests::seed;\n"
            + "    x\n}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("test import in production file", result.stderr)

    def test_a_nested_test_mod_does_not_make_a_production_import_a_test_import(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug.rs",
            CFG_BOUNDARY_ROOT
            + "mod search;\n\nmod outer {\n    #[cfg(test)]\n    mod turn {\n"
            + "        pub fn seed() {}\n    }\n}\n",
        )
        write(self.tree, "src/store/ladybug/search.rs", "use super::turn::tick;\n")
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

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

    def mount_from_a_child_file(self) -> None:
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\n#[cfg(test)]\nmod link_tests;\n",
        )
        write(
            self.tree,
            "src/store/ladybug/turn/link_tests.rs",
            "#[test]\nfn probe() {\n    assert!(true);\n}\n",
        )

    def test_a_test_module_mounted_by_a_child_file_is_a_test_file(self) -> None:
        self.mount_from_a_child_file()
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_production_import_of_a_child_mounted_test_module_fails(self) -> None:
        self.mount_from_a_child_file()
        write(
            self.tree,
            "src/store/ladybug/files.rs",
            "use super::turn::link_tests::probe;\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("src/store/ladybug/files.rs", result.stderr)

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

    # Two gated members of one `impl` are two sites under the block's key.
    DUPLICATE_KEY_ITEMS = (
        "\npub struct Twin;\n\nimpl Twin {\n"
        "    #[cfg(test)]\n    pub fn probe() {}\n\n"
        "    #[cfg(not(test))]\n    pub fn live() {}\n}\n"
    )

    def test_a_site_file_accepts_the_tree_that_wrote_it_when_keys_repeat(self) -> None:
        self.write_tree()
        write(self.tree, "src/store/ladybug/turn.rs", CFG_BOUNDARY_TURN + self.DUPLICATE_KEY_ITEMS)
        doc = self.sites_doc(self.tree, "twins.json")
        expect = self.write_site_file(doc, "twins-expect.json")
        result = run_cfg_boundary(self.tree, "--expect", str(expect))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_losing_one_of_two_sites_with_the_same_key_fails(self) -> None:
        self.write_tree()
        turn = "src/store/ladybug/turn.rs"
        write(self.tree, turn, CFG_BOUNDARY_TURN + self.DUPLICATE_KEY_ITEMS)
        doc = self.sites_doc(self.tree, "twins.json")
        doc["changes"] = {"additions": [], "removals": []}
        expect = self.write_site_file(doc, "twins-expect.json")
        write(self.tree, turn, CFG_BOUNDARY_TURN + self.DUPLICATE_KEY_ITEMS.replace("    #[cfg(test)]\n    pub fn probe", "    pub fn probe"))
        for flag, needle in (("--expect", "unexpected site"), ("--base", "changes")):
            with self.subTest(flag=flag):
                result = run_cfg_boundary(self.tree, flag, str(expect))
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn(needle, result.stderr)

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


# ---------------------------------------------------------------------------
# Defect-family fixtures: shared attribute spellings (store_rust_attrs.py),
# root-scope-only test modules, include! refusal, block-level `use` imports,
# strict site-file JSON, `cfg changed:` under --expect.
# ---------------------------------------------------------------------------


class SharedAttrsModule(unittest.TestCase):
    """scripts/store_rust_attrs.py, loaded by path: one shared spelling module."""

    @classmethod
    def setUpClass(cls):
        import importlib.util

        path = Path(__file__).resolve().parent / "store_rust_attrs.py"
        spec = importlib.util.spec_from_file_location("store_rust_attrs", path)
        module = importlib.util.module_from_spec(spec)
        sys.modules["store_rust_attrs"] = module
        spec.loader.exec_module(module)
        cls.attrs = module
        cls.parser = module.load_parser()

    def bodies(self, text):
        return list(self.attrs.iter_attr_bodies(self.parser.tokenize(text)))

    def test_raw_identifiers_normalize(self):
        self.assertEqual(self.attrs.norm_ident("r#test"), "test")
        self.assertEqual(self.attrs.norm_ident("r#cfg"), "cfg")
        self.assertEqual(self.attrs.norm_ident("test"), "test")

    def test_cfg_test_spellings_are_exact(self):
        for attr in (
            "#[cfg(test)]",
            "#[cfg(test,)]",
            "#[cfg( test )]",
            "#[r#cfg(test)]",
            "#[cfg(r#test)]",
            "#[cfg(r#test,)]",
        ):
            with self.subTest(attr=attr):
                bodies = self.bodies(attr + "\nfn f() {}")
                self.assertEqual(len(bodies), 1, attr)
                self.assertTrue(self.attrs.is_exact_cfg_test(bodies[0]), attr)

    def test_wider_gates_are_not_exact(self):
        for attr in (
            '#[cfg(any(test, feature = "x"))]',
            "#[cfg(test, unix)]",
            "#[cfg(not(test))]",
            "#[cfg(test = 1)]",
        ):
            with self.subTest(attr=attr):
                bodies = self.bodies(attr + "\nfn f() {}")
                self.assertFalse(self.attrs.is_exact_cfg_test(bodies[0]), attr)

    def test_test_attribute_spellings(self):
        for attr in (
            "#[test]",
            "#[r#test]",
            "#[tokio::test]",
            "#[::tokio::test]",
            '#[tokio::test(flavor = "current_thread")]',
        ):
            with self.subTest(attr=attr):
                bodies = self.bodies(attr + "\nfn f() {}")
                self.assertTrue(self.attrs.is_test_attribute(bodies[0]), attr)
        for attr in ("#[cfg(test)]", "#[cfg_attr(test, test)]", "#[ignore]"):
            with self.subTest(attr=attr):
                bodies = self.bodies(attr + "\nfn f() {}")
                self.assertFalse(self.attrs.is_test_attribute(bodies[0]), attr)

    def test_include_macro_lines_skip_other_location_macros_and_strings(self):
        tokens = self.parser.tokenize(
            'include!("x.rs");\nmodule_path!();\nlet s = "include!(y)";\n'
        )
        self.assertEqual(self.attrs.find_include_macro_lines(tokens), [1])

    def test_strict_json_rejects_duplicate_keys_and_bad_encoding(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "a.json"
            path.write_text('{"a": 1, "a": 2}\n', encoding="utf-8")
            with self.assertRaises(self.attrs.StrictJsonError) as ctx:
                self.attrs.load_strict_json(path, "fixture")
            self.assertEqual(ctx.exception.kind, "duplicate", ctx.exception)
            path.write_bytes(b'{"a": "\xff\xfe"}')
            with self.assertRaises(self.attrs.StrictJsonError) as ctx:
                self.attrs.load_strict_json(path, "fixture")
            self.assertEqual(ctx.exception.kind, "encoding", ctx.exception)
            path.write_text('{"a": 1}\n', encoding="utf-8")
            doc = self.attrs.load_strict_json(path, "fixture")
            self.assertEqual(doc, {"a": 1})


class AttributeSpellingFixtures(unittest.TestCase):
    """cfg(test,) and r# spellings through the CLI."""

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

    def test_a_root_mod_gated_cfg_test_comma_is_exactly_one_gate(self):
        self.write_tree()
        write(self.tree, "src/store/ladybug.rs", "mod turn;\n\n#[cfg(test,)]\nmod tests;\n")
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_raw_spellings_of_cfg_and_test_are_recognized(self):
        for attr in ("#[r#cfg(test)]", "#[cfg(r#test)]", "#[cfg(r#test,)]"):
            with self.subTest(attr=attr):
                self.write_tree()
                write(
                    self.tree,
                    "src/store/ladybug.rs",
                    f"mod turn;\n\n{attr}\nmod tests;\n",
                )
                result = run_cfg_boundary(self.tree)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                out = self.artifacts / "sites.json"
                doc_result = run_cfg_boundary(self.tree, "--out", str(out))
                self.assertEqual(doc_result.returncode, 0, doc_result.stderr)
                doc = json.loads(out.read_text(encoding="utf-8"))
                self.assertIn(
                    "mod:store::ladybug::tests", {s["item"] for s in doc["sites"]}
                )

    def test_a_raw_test_attribute_in_a_production_file_fails(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\n#[r#test]\nfn stray() {}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("test attribute in production file", result.stderr)


class RootModuleScope(unittest.TestCase):
    """Only a mod declared at root scope of ladybug.rs is a root test module."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tree = Path(self._tmp.name) / "repo"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_a_nested_cfg_test_mod_does_not_exempt_the_same_leaf_production_file(self):
        write_cfg_boundary_tree(self.tree)
        write(
            self.tree,
            "src/store/ladybug.rs",
            "mod turn;\n\n#[cfg(test)]\nmod tests;\n\nmod outer {\n"
            "    #[cfg(test)]\n    mod turn;\n}\n",
        )
        write(self.tree, "src/store/ladybug/outer/turn.rs", "pub fn helper() {}\n")
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\n#[test]\nfn stray() {}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(
            "test attribute in production file: src/store/ladybug/turn.rs",
            result.stderr,
        )


class IncludeMacroRefusal(unittest.TestCase):
    """The scanners cannot see past include!: refuse it in the store tree."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tree = Path(self._tmp.name) / "repo"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_an_include_macro_at_module_level_is_refused(self):
        write_cfg_boundary_tree(self.tree)
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + '\ninclude!("generated.rs");\n',
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("include!", result.stderr)
        self.assertIn("src/store/ladybug/turn.rs", result.stderr)

    def test_an_include_macro_inside_a_fn_body_is_refused(self):
        write_cfg_boundary_tree(self.tree)
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            "pub fn tick() -> i32 {\n    include!(\"generated.rs\");\n    1\n}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("include!", result.stderr)

    def test_a_location_macro_that_is_not_include_is_allowed(self):
        write_cfg_boundary_tree(self.tree)
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\npub fn where_am_i() -> &'static str {\n    module_path!()\n}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


class BlockLevelUseImports(unittest.TestCase):
    """A `use` of a test module inside any block of a production file fails."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tree = Path(self._tmp.name) / "repo"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write_tree(self) -> None:
        write_cfg_boundary_tree(self.tree)

    def run_tree(self):
        return run_cfg_boundary(self.tree)

    def test_a_use_of_a_test_module_inside_a_fn_body_fails(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + "\npub fn uses_tests() -> i32 {\n    use super::tests::seed;\n    seed()\n}\n",
        )
        result = self.run_tree()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(
            "test import in production file: src/store/ladybug/turn.rs", result.stderr
        )
        self.assertIn("super::tests", result.stderr)

    def test_a_use_inside_a_const_block_fails(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + "\npub const SEED: i32 = {\n    use super::tests::seed;\n    seed()\n};\n",
        )
        result = self.run_tree()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("test import in production file", result.stderr)

    def test_use_self_super_tests_resolves_to_the_test_module(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + "\npub fn uses_tests() -> i32 {\n    use self::super::tests::seed;\n    seed()\n}\n",
        )
        result = self.run_tree()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("test import in production file", result.stderr)
        self.assertIn("self::super::tests", result.stderr)

    def test_the_error_does_not_print_a_trailing_self(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + "\npub fn uses_tests() -> i32 {\n    use super::tests::{self, seed};\n    seed()\n}\n",
        )
        result = self.run_tree()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        import_lines = [
            line for line in result.stderr.splitlines() if "test import" in line
        ]
        self.assertTrue(import_lines, result.stderr)
        self.assertIn("super::tests", import_lines[0])
        self.assertNotIn("::self", import_lines[0])

    def test_a_cfg_test_gated_fn_body_is_exempt(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + "\n#[cfg(test)]\npub fn helper() -> i32 {\n    use super::tests::seed;\n    seed()\n}\n",
        )
        result = self.run_tree()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_an_enclosing_cfg_test_module_is_exempt(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + "\n#[cfg(test)]\nmod inner {\n    use crate::store::ladybug::tests::seed;\n}\n",
        )
        result = self.run_tree()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_an_ungated_enclosing_module_is_not_exempt(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + "\nmod inner {\n    use crate::store::ladybug::tests::seed;\n}\n",
        )
        result = self.run_tree()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("test import in production file", result.stderr)

    def test_a_wider_gate_on_the_enclosing_module_is_not_exempt(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN
            + '\n#[cfg(any(test, feature = "probe"))]\nmod inner {\n    use crate::store::ladybug::tests::seed;\n}\n',
        )
        result = self.run_tree()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("test import in production file", result.stderr)


# ---------------------------------------------------------------------------
# Fail-open delimiter scope (Findings 1+2): a #[cfg(test)] attribute read
# inside a delimiter group must not gate the enclosing block. Each pending
# attribute is dropped at a `,` or `;` at its own delimiter depth, or when
# its enclosing delimiter closes. A `;` inside `[u8; 4]` at a deeper depth
# must never clear an item-level pending #[cfg(test)].
# ---------------------------------------------------------------------------


class FailOpenDelimiterScope(unittest.TestCase):
    """#[cfg(test)] on a parameter, generic, match arm, field or array
    element must not exempt a `use` in the enclosing block."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tree = Path(self._tmp.name) / "repo"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write_tree(self) -> None:
        write_cfg_boundary_tree(self.tree)

    def assert_use_fails(self, turn_body: str) -> None:
        self.write_tree()
        write(self.tree, "src/store/ladybug/turn.rs", turn_body)
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("test import in production file", result.stderr)

    def assert_use_passes(self, turn_body: str) -> None:
        self.write_tree()
        write(self.tree, "src/store/ladybug/turn.rs", turn_body)
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_cfg_test_on_fn_parameter_does_not_gate_the_body(self):
        self.assert_use_fails(
            "pub fn f(#[cfg(test)] probe: u8) {\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    def test_cfg_test_on_generic_parameter_does_not_gate_the_body(self):
        self.assert_use_fails(
            "pub fn f<#[cfg(test)] T>() {\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    def test_cfg_test_on_match_arm_does_not_gate_the_next_arm(self):
        self.assert_use_fails(
            "pub fn f(x: u8) {\n"
            "    match x {\n"
            "        #[cfg(test)]\n"
            "        1 => (),\n"
            "        _ => {\n"
            "            use super::tests::seed;\n"
            "        }\n"
            "    }\n"
            "}\n"
        )

    def test_cfg_test_on_struct_field_does_not_gate_the_next_field(self):
        self.assert_use_fails(
            "pub fn f() {\n"
            "    S {\n"
            "        #[cfg(test)]\n"
            "        probe: 1,\n"
            "        b: {\n"
            "            use super::tests::seed;\n"
            "            2\n"
            "        },\n"
            "    };\n"
            "}\n"
        )

    def test_cfg_test_on_array_element_does_not_gate_the_next_element(self):
        self.assert_use_fails(
            "pub fn f() {\n"
            "    [\n"
            "        #[cfg(test)]\n"
            "        1,\n"
            "        {\n"
            "            use super::tests::seed;\n"
            "            2\n"
            "        },\n"
            "    ];\n"
            "}\n"
        )

    def test_item_level_cfg_test_survives_array_semicolon_in_param(self):
        self.assert_use_passes(
            "#[cfg(test)]\n"
            "fn g(x: [u8; 4]) {\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    def test_item_level_cfg_test_survives_array_semicolon_in_return(self):
        self.assert_use_passes(
            "#[cfg(test)]\n"
            "fn helper() -> [u8; 1] {\n"
            "    use super::tests::seed;\n"
            "    [0]\n"
            "}\n"
        )

    def test_item_level_cfg_test_survives_nested_generics(self):
        self.assert_use_passes(
            "#[cfg(test)]\n"
            "fn h(x: Vec<Option<[u8; 2]>>) {\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    def test_item_level_cfg_test_survives_where_clause_array(self):
        self.assert_use_passes(
            "#[cfg(test)]\n"
            "fn w(x: u8) -> u8\n"
            "where\n"
            "    u8: Into<[u8; 1]>,\n"
            "{\n"
            "    use super::tests::seed;\n"
            "    x\n"
            "}\n"
        )


# ---------------------------------------------------------------------------
# Nested #[cfg(test)] mod (Finding 3): a #[cfg(test)] mod <name>; declared
# at any depth under src/store/ladybug/ marks its file as a test file.
# Non-cfg(test) mod declarations are NOT marked; stray test files still fail.
# ---------------------------------------------------------------------------


class NestedCfgTestMod(unittest.TestCase):
    """A #[cfg(test)] mod declared inside a non-root module file counts."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tree = Path(self._tmp.name) / "repo"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write_tree(self) -> None:
        write_cfg_boundary_tree(self.tree)

    def test_nested_cfg_test_mod_file_is_recognized_as_a_test_file(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\n#[cfg(test)]\nmod sub_tests;\n",
        )
        write(
            self.tree,
            "src/store/ladybug/turn/sub_tests.rs",
            "use super::super::tests::seed;\n\n#[test]\nfn nested_works() {\n    assert_eq!(seed(), 1);\n}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_nested_non_cfg_mod_with_test_attribute_still_fails(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\nmod prod_sub;\n",
        )
        write(
            self.tree,
            "src/store/ladybug/turn/prod_sub.rs",
            "#[test]\nfn stray() {}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(
            "test attribute in production file: src/store/ladybug/turn/prod_sub.rs",
            result.stderr,
        )

    def test_doubly_nested_cfg_test_mod_is_recognized(self):
        self.write_tree()
        write(
            self.tree,
            "src/store/ladybug/turn.rs",
            CFG_BOUNDARY_TURN + "\n#[cfg(test)]\nmod level1;\n",
        )
        write(
            self.tree,
            "src/store/ladybug/turn/level1.rs",
            "#[cfg(test)]\nmod level2;\n",
        )
        write(
            self.tree,
            "src/store/ladybug/turn/level1/level2.rs",
            "#[test]\nfn deep_works() {}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_stray_unmounted_test_file_still_fails(self):
        self.write_tree()
        # No mod declaration mounts this file; it must not be treated as a
        # test file even though its name ends in _tests.
        write(
            self.tree,
            "src/store/ladybug/turn/stray_tests.rs",
            "#[test]\nfn stray() {}\n",
        )
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(
            "test attribute in production file: src/store/ladybug/turn/stray_tests.rs",
            result.stderr,
        )


class StrictJsonSiteFiles(unittest.TestCase):
    """A repeated key or non-UTF-8 site file is exit 2, without a traceback."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.tree = self.root / "repo"
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()
        write_cfg_boundary_tree(self.tree)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_a_repeated_key_in_an_expect_file_is_exit_two(self):
        broken = self.artifacts / "dup.json"
        broken.write_text(
            '{"schema_version": 1, "sites": [{"path": "p", "path": "q", "item": "i"}]}\n',
            encoding="utf-8",
        )
        result = run_cfg_boundary(self.tree, "--expect", str(broken))
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertIn("repeated", result.stderr)

    def test_a_non_utf8_base_file_is_exit_two_without_a_traceback(self):
        broken = self.artifacts / "bad.json"
        broken.write_bytes(b'{"schema_version": 1, "sites": [], "x": "\xff"}')
        result = run_cfg_boundary(self.tree, "--base", str(broken))
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_malformed_json_stays_exit_one(self):
        broken = self.artifacts / "broken.json"
        broken.write_text('{"schema_version": 1, "sites": [\n', encoding="utf-8")
        result = run_cfg_boundary(self.tree, "--expect", str(broken))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("Traceback", result.stderr)


class ExpectCfgText(unittest.TestCase):
    """--expect also compares each site's cfg text."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.tree = self.root / "repo"
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_a_site_whose_cfg_text_differs_is_reported_as_cfg_changed(self):
        write_cfg_boundary_tree(self.tree)
        out = self.artifacts / "sites.json"
        result = run_cfg_boundary(self.tree, "--out", str(out))
        self.assertEqual(result.returncode, 0, result.stderr)
        doc = json.loads(out.read_text(encoding="utf-8"))
        changed = None
        for site in doc["sites"]:
            if site["item"] == "fn:store::ladybug::turn::read_attempts":
                changed = site
        self.assertIsNotNone(changed, doc)
        changed["cfg"] = 'any(test, feature = "probe")'
        expect = self.artifacts / "expect.json"
        expect.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
        result = run_cfg_boundary(self.tree, "--expect", str(expect))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"cfg changed: {changed['item']}", result.stderr)


class RootTestModCountAndExpect(unittest.TestCase):
    """Untested rules: two gates on the root mod; a new root mod under --expect."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.artifacts = self.root / "artifacts"
        self.artifacts.mkdir()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_two_cfg_test_attributes_on_the_root_test_mod_fail(self):
        tree = self.root / "repo"
        write_cfg_boundary_tree(tree)
        write(tree, "src/store/ladybug.rs", "mod turn;\n\n#[cfg(test)]\n#[cfg(test)]\nmod tests;\n")
        result = run_cfg_boundary(tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("mod tests", result.stderr)

    def test_a_new_root_test_mod_with_its_file_fails_under_expect(self):
        base_tree = self.root / "base"
        head_tree = self.root / "head"
        write_cfg_boundary_tree(base_tree)
        write_cfg_boundary_tree(head_tree)
        out = self.artifacts / "base-sites.json"
        result = run_cfg_boundary(base_tree, "--out", str(out))
        self.assertEqual(result.returncode, 0, result.stderr)
        expect = self.artifacts / "expect.json"
        expect.write_text(out.read_text(encoding="utf-8"), encoding="utf-8")
        write(
            head_tree,
            "src/store/ladybug.rs",
            CFG_BOUNDARY_ROOT + "\n#[cfg(test)]\nmod extra;\n",
        )
        write(head_tree, "src/store/ladybug/extra.rs", "#[test]\nfn extra_one() {}\n")
        # Without --expect the new root test module and its file pass.
        plain = run_cfg_boundary(head_tree)
        self.assertEqual(plain.returncode, 0, plain.stdout + plain.stderr)
        result = run_cfg_boundary(head_tree, "--expect", str(expect))
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("missing site: mod:store::ladybug::extra", result.stderr)


# ---------------------------------------------------------------------------
# Angle-depth skew fail-open (B1) + N2/N3/N5/N6: the global angle_depth
# counter let comparison operators (<, >, >=) in non-generic positions skew
# the depth at which pending attributes are dropped, so a #[cfg(test)] on an
# unrelated item could gate a later block. The fix scopes angle depth per
# delimiter frame and only counts < as a generic open when a lookahead
# confirms a matching closer before any statement terminator.
# ---------------------------------------------------------------------------


class AngleDepthSkewFailOpen(unittest.TestCase):
    """Comparison operators must not skew attribute scoping (B1, N2, N3, N6)."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tree = Path(self._tmp.name) / "repo"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write_tree(self) -> None:
        write_cfg_boundary_tree(self.tree)

    def assert_use_fails(self, turn_body: str) -> None:
        self.write_tree()
        write(self.tree, "src/store/ladybug/turn.rs", turn_body)
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("test import in production file", result.stderr)

    def assert_use_passes(self, turn_body: str) -> None:
        self.write_tree()
        write(self.tree, "src/store/ladybug/turn.rs", turn_body)
        result = run_cfg_boundary(self.tree)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    # B1a: exact Haiku repro — `<` in `1 < 2` skews angle_depth so the `;`
    # after the const fails to drop the pending #[cfg(test)], which then
    # gates the unrelated `prod` fn body.
    def test_b1a_cfg_test_on_const_with_lt_comparison_does_not_gate_next_fn(self):
        self.assert_use_fails(
            "#[cfg(test)]\n"
            "const K: bool = 1 < 2;\n"
            "pub fn prod() -> [u8; (3 > 2) as usize] {\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    # B1b: `>=` as a closer — the tokenizer emits >= as one token, which the
    # old code did not handle as an angle closer at all.
    def test_b1b_cfg_test_on_const_with_ge_comparison_does_not_gate_next_fn(self):
        self.assert_use_fails(
            "#[cfg(test)]\n"
            "const V: Vec<u8>= Vec::new();\n"
            "pub fn prod() -> [u8; (3 > 2) as usize] {\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    # B1c: comparison before `,` in an array element / match arm.
    def test_b1c_cfg_test_before_lt_comparison_in_array_does_not_gate_next_elem(self):
        self.assert_use_fails(
            "pub fn f() {\n"
            "    [#[cfg(test)] a < b, { use super::tests::seed; 0 }];\n"
            "}\n"
        )

    def test_b1c_cfg_test_before_lt_comparison_in_match_arm_does_not_gate_next_arm(self):
        self.assert_use_fails(
            "pub fn f(x: u8) {\n"
            "    match x {\n"
            "        #[cfg(test)] 0 => a < b,\n"
            "        1 => { use super::tests::seed; }\n"
            "        _ => {}\n"
            "    }\n"
            "}\n"
        )

    # B1d: no false positive — `if a < b` must not cause the directly-gated
    # `#[cfg(test)] use` to be flagged.
    def test_b1d_if_lt_comparison_does_not_break_directly_gated_use(self):
        self.assert_use_passes(
            "fn outer(a: i32, b: i32) {\n"
            "    if a < b { ok(); }\n"
            "    #[cfg(test)]\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    # N2: `where` clause commas inside an impl must not drop the pending
    # #[cfg(test)] on the fn.
    def test_n2_where_clause_comma_inside_impl_preserves_fn_gate(self):
        self.assert_use_passes(
            "impl X {\n"
            "    #[cfg(test)]\n"
            "    fn h<A, C>() where A: B, C: D {\n"
            "        use super::tests::seed;\n"
            "    }\n"
            "}\n"
        )

    # N6a: block-bodied match arm with no comma — the #[cfg(test)] on arm 0
    # must not gate arm 1.
    def test_n6a_block_bodied_match_arm_no_comma_does_not_gate_next_arm(self):
        self.assert_use_fails(
            "pub fn f(x: u8) {\n"
            "    match x {\n"
            "        #[cfg(test)] 0 => { ok(); }\n"
            "        1 => { use super::tests::seed; }\n"
            "        _ => {}\n"
            "    }\n"
            "}\n"
        )

    # N6b: non-exact cfg predicates must not exempt a use.
    def test_n6b_non_exact_cfg_predicates_do_not_exempt_use(self):
        for gate in (
            "#[cfg(not(test))]",
            '#[cfg(all(test, feature = "x"))]',
            '#[cfg(any(test, feature = "x"))]',
        ):
            with self.subTest(gate=gate):
                self.assert_use_fails(
                    "pub fn f() {\n"
                    f"    {gate}\n"
                    "    use super::tests::seed;\n"
                    "}\n"
                )

    # N3: an unparseable `use` in non-exempt production code must fail closed
    # with the exact "unparseable use in production file" diagnostic rather
    # than silently returning leaves = [].  Uses a stub verifier whose
    # _use_tree raises RuntimeError to exercise the fail-closed path directly.
    def test_n3_unparseable_use_in_production_fails_closed(self):
        import importlib.util

        script_path = Path(__file__).with_name("verify-cfg-boundary.py")
        spec = importlib.util.spec_from_file_location("vcb_n3", script_path)
        vcb = importlib.util.module_from_spec(spec)
        sys.modules["vcb_n3"] = vcb
        spec.loader.exec_module(vcb)

        real = vcb.load_verifier()

        class _StubVerifier:
            def __getattr__(self, name):
                return getattr(real, name)

            def _use_tree(self, *args, **kwargs):
                raise RuntimeError("stub: unparseable use tree")

        tokens = real.tokenize(
            "pub fn f() {\n    use super::tests::seed;\n}\n"
        )
        errors = vcb._walk_file_uses(
            _StubVerifier(),
            "src/store/ladybug/turn.rs",
            ["store", "ladybug", "turn"],
            tokens,
            ["store::ladybug::tests"],
        )
        self.assertTrue(errors, "expected at least one error")
        self.assertTrue(
            any("unparseable use in production file" in e for e in errors),
            errors,
        )

    # --- fix3: Haiku B-1 fail-open with for<'a> and && inside generics ---

    # B-1a (fix3): for<'a> HRTB inside a generic parameter list must not
    # terminate the angle scan — the #[cfg(test)] on the generic parameter
    # must not gate the fn body.
    def test_fix3_b1a_for_hrtb_in_generics_does_not_gate_body(self):
        self.assert_use_fails(
            "fn f<#[cfg(test)] T: for<'a> Tr<'a>>(x: T) {\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    # B-1b (fix3): && double-reference type inside a generic parameter list
    # must not terminate the angle scan.
    def test_fix3_b1b_double_ref_in_generics_does_not_gate_body(self):
        self.assert_use_fails(
            "fn f<#[cfg(test)] T: Tr<&&u8>>(x: T) {\n"
            "    use super::tests::seed;\n"
            "}\n"
        )

    # Iceman FP (fix3): for<'a> HRTB inside an impl fn return type must not
    # cause the directly-gated #[cfg(test)] fn to lose its exemption.
    def test_fix3_iceman_for_hrtb_in_impl_return_type_is_exempt(self):
        self.assert_use_passes(
            "impl X {\n"
            "    #[cfg(test)]\n"
            "    fn f() -> Result<Box<dyn for<'a> Fn(&'a str)>, E> {\n"
            "        use super::tests::seed;\n"
            "    }\n"
            "}\n"
        )

    # fix3: impl Trait inside a generic return type inside an impl must not
    # cause the directly-gated #[cfg(test)] fn to lose its exemption.
    def test_fix3_impl_trait_in_generic_return_type_is_exempt(self):
        self.assert_use_passes(
            "impl X {\n"
            "    #[cfg(test)]\n"
            "    fn f() -> Result<Option<impl Iterator<Item = u8>>, E> {\n"
            "        use super::tests::seed;\n"
            "    }\n"
            "}\n"
        )

    # N1 (fix3): a production `use` naming an item from an inline
    # #[cfg(test)] mod declared in the same file must fail.
    def test_fix3_n1_production_use_of_inline_cfg_test_mod_fails(self):
        self.assert_use_fails(
            "#[cfg(test)]\n"
            "mod inline_helpers {\n"
            "    pub fn seed() -> i32 { 1 }\n"
            "}\n"
            "\n"
            "pub fn prod() -> i32 {\n"
            "    use self::inline_helpers::seed;\n"
            "    seed()\n"
            "}\n"
        )

    # --- fix4: Haiku Finding 1 — `&&` boolean operator terminates the
    # angle lookahead outside type-prefix position ---

    # fix4 Finding 1 exact repro: `a < b && c` inside an array element —
    # the `&&` is a boolean operator, not a double-reference type, so the
    # `<` lookahead must terminate and the #[cfg(test)] must not gate the
    # next array element's block.
    def test_fix4_andand_boolean_operator_terminates_angle_lookahead(self):
        self.assert_use_fails(
            "pub fn prod(a: u8, b: u8, c: bool, d: u8) -> [bool; 2] {\n"
            "    [#[cfg(test)] a < b && c, d > { use super::tests::seed; 0 }]\n"
            "}\n"
        )

    # fix4: `&&` after `,` inside a generic parameter list is a
    # double-reference type (Result<u8, &&str>), so the angle scan must
    # continue and the directly-gated #[cfg(test)] fn keeps its exemption.
    def test_fix4_andand_after_comma_in_generics_is_double_ref_type(self):
        self.assert_use_passes(
            "impl X {\n"
            "    #[cfg(test)]\n"
            "    fn f() -> Result<u8, &&str> {\n"
            "        use super::tests::seed;\n"
            "        Ok(0)\n"
            "    }\n"
            "}\n"
        )

    # --- fix5: lifetime/mut/const/dyn/impl before `&&` false positive ---

    # fix5: `&&` after a lifetime (`&'static &&str`) inside a generic return
    # type is a double-reference type, so the angle scan must continue and
    # the directly-gated #[cfg(test)] fn keeps its exemption.
    def test_fix5_andand_after_lifetime_in_generics_is_double_ref_type(self):
        self.assert_use_passes(
            "impl X {\n"
            "    #[cfg(test)]\n"
            "    fn f() -> Result<&'static &&str, u8> {\n"
            "        use super::tests::seed;\n"
            "        Ok(0)\n"
            "    }\n"
            "}\n"
        )

    # fix5: `&&` after `mut` / `const` (`&mut &&u8`, `*const &&u8`) inside a
    # generic return type is a double-reference type, so the angle scan must
    # continue and the directly-gated #[cfg(test)] fn keeps its exemption.
    def test_fix5_andand_after_mut_const_in_generics_is_double_ref_type(self):
        self.assert_use_passes(
            "impl X {\n"
            "    #[cfg(test)]\n"
            "    fn f() -> Result<&mut &&u8, *const &&u8> {\n"
            "        use super::tests::seed;\n"
            "        Ok(&mut &&0)\n"
            "    }\n"
            "}\n"
        )


if __name__ == "__main__":
    unittest.main()
