#!/usr/bin/env python3
"""Tests for scripts/extract-test-modules.py and scripts/regen-m1-delta.py."""
from __future__ import annotations

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent


def load(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / filename)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


extract = load("extract_test_modules", "extract-test-modules.py")
regen = load("regen_m1_delta", "regen-m1-delta.py")

ROOT = '''use std::fmt;

/// Docs stay on the declaration.
#[cfg(test)]
pub(crate) mod probe {

    pub fn record() {}

}

fn production() {}

#[cfg(test)]
mod tests {
    const FIXTURE: &str = r#"
mod fake {
    fn nested() {}
}
"#;
    // mod commented {
    #[test]
    fn works() {}
}
'''


class Tree(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="m1-tools-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def write_root(self, text: str | bytes) -> None:
        path = self.root / "src/store/ladybug.rs"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text if isinstance(text, bytes) else text.encode())


class ExtractorTests(Tree):
    def test_dry_run_reports_spans_and_changes_nothing(self) -> None:
        self.write_root(ROOT)
        self.assertEqual(extract.main(["--root", str(self.root), "probe", "tests"]), 0)
        self.assertEqual((self.root / "src/store/ladybug.rs").read_text(), ROOT)
        self.assertFalse((self.root / "src/store/ladybug").exists())

    def test_apply_moves_bodies_verbatim_and_keeps_attrs_and_visibility(self) -> None:
        self.write_root(ROOT)
        self.assertEqual(extract.main(["--root", str(self.root), "--apply", "probe", "tests"]), 0)
        root = (self.root / "src/store/ladybug.rs").read_text()
        self.assertIn("/// Docs stay on the declaration.\n#[cfg(test)]\npub(crate) mod probe;", root)
        self.assertIn("#[cfg(test)]\nmod tests;", root)
        self.assertIn("fn production() {}", root)
        self.assertNotIn("record", root)
        child = (self.root / "src/store/ladybug/tests.rs").read_text()
        # The raw-string fixture and the comment survive byte for byte.
        self.assertIn('const FIXTURE: &str = r#"\nmod fake {\n    fn nested() {}\n}\n"#;', child)
        self.assertIn("    // mod commented {", child)
        probe = (self.root / "src/store/ladybug/probe.rs").read_text()
        self.assertFalse(probe.startswith("\n"), "no leading blank line")
        self.assertIn("pub fn record() {}", probe)

    def test_text_inside_a_raw_string_is_never_a_module(self) -> None:
        self.write_root(ROOT)
        with self.assertRaises(SystemExit) as raised:
            extract.main(["--root", str(self.root), "fake"])
        self.assertIn("not found at top level", str(raised.exception))

    def test_existing_child_file_is_refused_and_nothing_is_written(self) -> None:
        self.write_root(ROOT)
        child_dir = self.root / "src/store/ladybug"
        child_dir.mkdir(parents=True)
        (child_dir / "tests.rs").write_text("x\n")
        with self.assertRaises(SystemExit):
            extract.main(["--root", str(self.root), "--apply", "probe", "tests"])
        self.assertEqual((self.root / "src/store/ladybug.rs").read_text(), ROOT)
        self.assertFalse((child_dir / "probe.rs").exists())

    def test_a_module_named_twice_is_refused_and_nothing_is_written(self) -> None:
        self.write_root(ROOT)
        with self.assertRaises(SystemExit) as raised:
            extract.main(["--root", str(self.root), "--apply", "probe", "probe"])
        self.assertIn("more than once", str(raised.exception))
        self.assertEqual((self.root / "src/store/ladybug.rs").read_text(), ROOT)
        self.assertFalse((self.root / "src/store/ladybug").exists())

    def test_crlf_input_is_refused(self) -> None:
        self.write_root(ROOT.replace("\n", "\r\n").encode())
        with self.assertRaises(SystemExit) as raised:
            extract.main(["--root", str(self.root), "--apply", "probe"])
        self.assertIn("CRLF", str(raised.exception))
        self.assertFalse((self.root / "src/store/ladybug").exists())

    def test_unbalanced_module_exits_cleanly_and_writes_nothing(self) -> None:
        broken = "#[cfg(test)]\nmod probe {\n    fn a() {\n}\n"
        self.write_root(broken)
        with self.assertRaises(SystemExit):
            extract.main(["--root", str(self.root), "--apply", "probe"])
        self.assertEqual((self.root / "src/store/ladybug.rs").read_text(), broken)


def manifest(path: Path, items: dict[str, str]) -> Path:
    path.write_text(json.dumps({"schema_version": 1, "items": [{"key": k, "hash": h} for k, h in items.items()]}))
    return path


class RegenDeltaTests(Tree):
    def run_regen(self, base: dict, head: dict, *extra: str) -> tuple[int | None, dict | None]:
        b = manifest(self.root / "base.json", base)
        h = manifest(self.root / "head.json", head)
        out = self.root / "delta.json"
        try:
            code = regen.main(["--base-manifest", str(b), "--head-manifest", str(h), "--out", str(out),
                               "--base-commit", "a" * 40, *extra])
        except SystemExit as exc:
            return exc.code, None
        return code, json.loads(out.read_text())

    def test_only_hash_changes_become_changes(self) -> None:
        code, doc = self.run_regen({"fn:a": "1" * 64, "fn:b": "2" * 64}, {"fn:a": "1" * 64, "fn:b": "3" * 64})
        self.assertEqual(code, 0)
        self.assertEqual(doc["additions"], [])
        self.assertEqual(doc["changes"], [{"key": "fn:b", "base_hash": "2" * 64, "head_hash": "3" * 64}])

    def test_a_dropped_item_stops_generation(self) -> None:
        code, doc = self.run_regen({"fn:a": "1" * 64, "fn:b": "2" * 64}, {"fn:a": "1" * 64})
        self.assertIsInstance(code, str)
        self.assertIn("dropped", code)
        self.assertIsNone(doc)

    def test_an_unapproved_addition_stops_generation(self) -> None:
        code, doc = self.run_regen({"fn:a": "1" * 64}, {"fn:a": "1" * 64, "fn:new": "4" * 64})
        self.assertIn("added", code)
        self.assertIsNone(doc)

    def test_an_approved_addition_must_really_be_new(self) -> None:
        code, doc = self.run_regen({"fn:a": "1" * 64}, {"fn:a": "1" * 64}, "--approve-addition", "fn:a")
        self.assertIn("not new", code)
        code, doc = self.run_regen({"fn:a": "1" * 64}, {"fn:a": "1" * 64}, "--approve-addition", "fn:ghost")
        self.assertIn("not new", code)

    def test_an_approved_addition_is_recorded(self) -> None:
        code, doc = self.run_regen(
            {"fn:a": "1" * 64}, {"fn:a": "1" * 64, "fn:new": "4" * 64}, "--approve-addition", "fn:new"
        )
        self.assertEqual(code, 0)
        self.assertEqual(doc["additions"], [{"key": "fn:new", "hash": "4" * 64}])


if __name__ == "__main__":
    unittest.main()
