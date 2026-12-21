#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-split.py (TDD red-first)."""
import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-store-split.py")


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


def inventory(root: Path, out: Path) -> subprocess.CompletedProcess:
    return run_cli("inventory", "--root", str(root), "--out", str(out))


def verify(base: Path, root: Path, *extra: str) -> subprocess.CompletedProcess:
    return run_cli("verify", "--base", str(base), "--root", str(root), *extra)


def keys(manifest_path: Path) -> set[str]:
    doc = json.loads(manifest_path.read_text(encoding="utf-8"))
    return {item["key"] for item in doc["items"]}


class VerifierFixtureTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def write_base(self, body: str = "") -> None:
        source = body or """use std::collections::HashMap;

/// Doc-comment braces { } must not affect boundaries.
#[derive(Debug)]
pub struct Thing {
    pub value: i32,
}

impl Thing {
    pub fn one(&self) -> i32 { self.value }
    pub fn two(&self) -> i32 { 2 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        let brace = "}";
        assert_eq!(1, 1);
    }
}

fn helper() -> &'static str { r#"}"# }

const N: usize = 2;
static S: i32 = 3;
enum E { A, B }
macro_rules! sample_macro { () => { 1 }; }
tokio::task_local! { static T: i32; }
"""
        write(self.root, "src/store/ladybug.rs", source)

    def test_inventory_captures_top_level_items_and_ignores_use(self) -> None:
        self.write_base()
        out = self.root / "manifest.json"
        result = inventory(self.root, out)
        self.assertEqual(result.returncode, 0, result.stderr)
        doc = json.loads(out.read_text())
        self.assertEqual(doc["schema_version"], 1)
        found = {item["key"] for item in doc["items"]}
        expected = {
            "struct:store::ladybug::Thing",
            "impl:store::ladybug::Thing::one,two",
            "mod:store::ladybug::tests::works",
            "fn:store::ladybug::helper",
            "const:store::ladybug::N",
            "static:store::ladybug::S",
            "enum:store::ladybug::E",
            "macro_rules:store::ladybug::sample_macro",
            "macro_call:store::ladybug::tokio::task_local!",
        }
        # Module test items use full module path and function kind.
        expected.discard("mod:store::ladybug::tests::works")
        expected.add("fn:store::ladybug::tests::works")
        self.assertEqual(found, expected)
        for item in doc["items"]:
            self.assertEqual(
                set(item), {"kind", "key", "file", "line", "hash", "tokens"}
            )
            self.assertEqual(len(item["hash"]), 64)
            self.assertGreater(item["tokens"], 0)
            self.assertIsInstance(item["line"], int)

    def test_inventory_handles_strings_comments_and_chars(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            """/* outer /* nested { } */ still comment } */
fn first() -> &'static str {
    let c = '}';
    let s = "escaped } quote \\"";
    r#"raw } " string"#
}
fn second<'a>(x: &'a str) -> &'a str { x }
""",
        )
        out = self.root / "manifest.json"
        self.assertEqual(inventory(self.root, out).returncode, 0)
        self.assertEqual(
            keys(out),
            {"fn:store::ladybug::first", "fn:store::ladybug::second"},
        )

    def test_inventory_scans_child_modules_with_module_path(self) -> None:
        write(self.root, "src/store/ladybug.rs", "fn root() {}\n")
        write(self.root, "src/store/ladybug/turn.rs", "pub fn wait() {}\n")
        out = self.root / "manifest.json"
        self.assertEqual(inventory(self.root, out).returncode, 0)
        self.assertEqual(
            keys(out),
            {"fn:store::ladybug::root", "fn:store::ladybug::turn::wait"},
        )

    def test_verify_passes_pure_relocation(self) -> None:
        self.write_base()
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        source = (self.root / "src/store/ladybug.rs").read_text()
        start = source.index("fn helper(")
        end = source.index("const N:")
        moved = source[start:end]
        write(
            self.root,
            "src/store/ladybug.rs",
            source[:start] + source[end:],
        )
        write(self.root, "src/store/ladybug/helpers.rs", moved)
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_verify_fails_on_dropped_item(self) -> None:
        self.write_base()
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        source = (self.root / "src/store/ladybug.rs").read_text()
        source = source.replace("const N: usize = 2;\n", "")
        write(self.root, "src/store/ladybug.rs", source)
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing", (result.stdout + result.stderr).lower())

    def test_verify_fails_on_changed_body(self) -> None:
        self.write_base()
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        source = (self.root / "src/store/ladybug.rs").read_text().replace(
            "const N: usize = 2;", "const N: usize = 3;"
        )
        write(self.root, "src/store/ladybug.rs", source)
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())

    def test_verify_fails_on_unmapped_rename(self) -> None:
        self.write_base()
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        source = (self.root / "src/store/ladybug.rs").read_text().replace(
            "fn helper()", "fn helper_renamed()"
        )
        write(self.root, "src/store/ladybug.rs", source)
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unexpected", (result.stdout + result.stderr).lower())

    def test_verify_fails_on_duplicate_item(self) -> None:
        self.write_base()
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        source = (self.root / "src/store/ladybug.rs").read_text()
        source += "\nconst N: usize = 2;\n"
        write(self.root, "src/store/ladybug.rs", source)
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("duplicate", (result.stdout + result.stderr).lower())

    def test_verify_fails_on_malformed_and_missing_inputs(self) -> None:
        bad = self.root / "bad.json"
        bad.write_text("{not json", encoding="utf-8")
        result = verify(bad, self.root)
        self.assertNotEqual(result.returncode, 0)
        result = verify(self.root / "missing.json", self.root)
        self.assertNotEqual(result.returncode, 0)
        result = inventory(self.root / "missing-root", self.root / "out.json")
        self.assertNotEqual(result.returncode, 0)

    def test_inventory_fails_on_duplicate_keys(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            "fn same() {}\nfn same() {}\n",
        )
        result = inventory(self.root, self.root / "manifest.json")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("duplicate", (result.stdout + result.stderr).lower())

    def test_move_map_allows_one_declared_rename(self) -> None:
        self.write_base()
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        source = (self.root / "src/store/ladybug.rs").read_text().replace(
            "fn helper()", "fn helper_renamed()"
        )
        write(self.root, "src/store/ladybug.rs", source)
        move_map = self.root / "map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::helper": "fn:store::ladybug::helper_renamed"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::helper": "fn:store::ladybug::missing"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing", (result.stdout + result.stderr).lower())


if __name__ == "__main__":
    unittest.main()
