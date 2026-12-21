#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-split.py (TDD red-first)."""
import hashlib
import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-store-split.py")
REPO_ROOT = Path(__file__).resolve().parents[1]
BASELINE_ARTIFACT = (
    REPO_ROOT
    / "docs/superpowers/plans/2026-12-20-ladybug-module-split-baseline.json"
)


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
            "fn:store::ladybug::tests::works",
            "fn:store::ladybug::helper",
            "const:store::ladybug::N",
            "static:store::ladybug::S",
            "enum:store::ladybug::E",
            "macro_rules:store::ladybug::sample_macro",
            "macro_call:store::ladybug::tokio::task_local!",
        }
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

    def test_inventory_disambiguates_repeated_macro_calls_and_relocates(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            """tokio::task_local! {
    static FIRST: i32;
}
tokio::task_local! {
    static SECOND: i32;
}
""",
        )
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(
            keys(base),
            {
                "macro_call:store::ladybug::tokio::task_local!::FIRST",
                "macro_call:store::ladybug::tokio::task_local!::SECOND",
            },
        )
        source = (self.root / "src/store/ladybug.rs").read_text()
        start = source.index("tokio::task_local!", source.index("FIRST"))
        moved = source[start:]
        write(self.root, "src/store/ladybug.rs", source[:start])
        write(self.root, "src/store/ladybug/helpers.rs", moved)
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_inventory_succeeds_on_real_baseline_file(self) -> None:
        out = self.root / "baseline.json"
        result = inventory(REPO_ROOT, out)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        doc = json.loads(out.read_text(encoding="utf-8"))
        self.assertEqual(doc["schema_version"], 1)
        items = doc["items"]
        item_keys = [item["key"] for item in items]
        self.assertEqual(len(item_keys), len(set(item_keys)))
        self.assertGreaterEqual(len(items), 1600)
        found = set(item_keys)
        for expected in (
            "trait:store::ladybug::RowResult",
            "trait:store::ladybug::HygieneView",
            "type:store::ladybug::HolderSlot",
            "macro_call:store::ladybug::tokio::task_local!::SEARCH_PAUSE,TURN_WAIT",
            "macro_call:store::ladybug::tokio::task_local!::STORE_CALLER",
            "macro_call:store::ladybug::thread_local!::LAST_RECOVERY_ARM",
            "macro_call:store::ladybug::thread_local!::LEXICAL_PUBLISH_AFTER_HYDRATION",
        ):
            self.assertIn(expected, found)
        result = verify(out, REPO_ROOT)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_inline_module_metadata_changes_are_detected(self) -> None:
        base_source = """/// Module docs.
#[cfg(test)]
pub(crate) mod tests {
    fn works() { 1 }
}
"""
        write(self.root, "src/store/ladybug.rs", base_source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(keys(base), {"fn:store::ladybug::tests::works"})
        variants = [
            base_source.replace("#[cfg(test)]\n", ""),
            base_source.replace("pub(crate) mod tests", "mod tests"),
            base_source.replace("/// Module docs.", "/// Changed module docs."),
        ]
        for variant in variants:
            write(self.root, "src/store/ladybug.rs", variant)
            result = verify(base, self.root)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("changed", (result.stdout + result.stderr).lower())
        write(self.root, "src/store/ladybug.rs", "fn works() { 1 }\n")
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)

    def test_inventory_captures_traits_and_type_aliases(self) -> None:
        source = """pub trait RowResult {
    fn row_result(self);
}
trait HygieneView {
    fn is_known(&self, id: &str) -> bool;
}
type HolderSlot = Arc<TurnSlot>;
pub(crate) type Alias<T> = Vec<T>;
"""
        write(self.root, "src/store/ladybug.rs", source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(
            keys(base),
            {
                "trait:store::ladybug::RowResult",
                "trait:store::ladybug::HygieneView",
                "type:store::ladybug::HolderSlot",
                "type:store::ladybug::Alias",
            },
        )
        write(
            self.root,
            "src/store/ladybug.rs",
            source.replace("Arc<TurnSlot>", "Arc<OtherSlot>"),
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())

    def test_missing_target_and_empty_manifest_are_rejected(self) -> None:
        out = self.root / "out.json"
        result = inventory(self.root, out)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(out.exists())
        write(self.root, "src/store/ladybug/turn.rs", "fn wait() {}\n")
        result = inventory(self.root, out)
        self.assertNotEqual(result.returncode, 0)
        (self.root / "src/store/ladybug/turn.rs").unlink()
        write(self.root, "src/store/ladybug.rs", "// only a comment\n")
        result = inventory(self.root, out)
        self.assertNotEqual(result.returncode, 0)
        write(self.root, "src/store/ladybug.rs", "fn a() {}\n")
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        empty = self.root / "empty.json"
        empty.write_text(
            json.dumps({"schema_version": 1, "items": []}), encoding="utf-8"
        )
        result = verify(empty, self.root)
        self.assertNotEqual(result.returncode, 0)
        (self.root / "src/store/ladybug.rs").unlink()
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)

    def test_inner_attributes_and_module_docs_are_tracked_separately(self) -> None:
        attr_source = "#![allow(dead_code)]\nuse std::fmt;\nfn a() {}\n"
        write(self.root, "src/store/ladybug.rs", attr_source)
        attr_manifest = self.root / "attr.json"
        self.assertEqual(inventory(self.root, attr_manifest).returncode, 0)
        attr_keys = keys(attr_manifest)
        self.assertIn("fn:store::ladybug::a", attr_keys)
        inner_attr_keys = [k for k in attr_keys if k.startswith("inner_attr:")]
        self.assertEqual(len(inner_attr_keys), 1)
        attr_doc = json.loads(attr_manifest.read_text())
        fn_hash_attr = next(
            item["hash"] for item in attr_doc["items"] if item["key"] == "fn:store::ladybug::a"
        )
        write(
            self.root,
            "src/store/ladybug.rs",
            attr_source.replace("#![allow(dead_code)]\n", ""),
        )
        result = verify(attr_manifest, self.root)
        self.assertNotEqual(result.returncode, 0)

        doc_source = "//! Module docs.\nfn a() {}\n"
        write(self.root, "src/store/ladybug.rs", doc_source)
        doc_manifest = self.root / "doc.json"
        self.assertEqual(inventory(self.root, doc_manifest).returncode, 0)
        doc_keys = keys(doc_manifest)
        self.assertIn("fn:store::ladybug::a", doc_keys)
        self.assertTrue(any(k.startswith("inner_doc:") for k in doc_keys))
        doc_doc = json.loads(doc_manifest.read_text())
        fn_hash_doc = next(
            item["hash"] for item in doc_doc["items"] if item["key"] == "fn:store::ladybug::a"
        )
        self.assertEqual(fn_hash_attr, fn_hash_doc)

        write(self.root, "src/store/ladybug.rs", "fn a() {}\n")
        plain = self.root / "plain.json"
        self.assertEqual(inventory(self.root, plain).returncode, 0)
        write(self.root, "src/store/ladybug.rs", doc_source)
        result = verify(plain, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unexpected", (result.stdout + result.stderr).lower())

        write(self.root, "src/store/ladybug.rs", "fn a() {}\nfn b() {}\n")
        plain_two = self.root / "plain-two.json"
        self.assertEqual(inventory(self.root, plain_two).returncode, 0)
        write(
            self.root,
            "src/store/ladybug.rs",
            "#![allow(dead_code)]\nfn a() {}\nfn b() {}\n",
        )
        attr_two = self.root / "attr-two.json"
        self.assertEqual(inventory(self.root, attr_two).returncode, 0)
        plain_doc = json.loads(plain_two.read_text())
        attr_doc_two = json.loads(attr_two.read_text())
        for key in ("fn:store::ladybug::a", "fn:store::ladybug::b"):
            plain_hash = next(i["hash"] for i in plain_doc["items"] if i["key"] == key)
            attr_hash = next(i["hash"] for i in attr_doc_two["items"] if i["key"] == key)
            self.assertEqual(plain_hash, attr_hash)

    def test_move_map_stale_and_duplicate_targets_rejected(self) -> None:
        write(self.root, "src/store/ladybug.rs", "fn a() { 1 }\nfn b() { 2 }\n")
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        move_map = self.root / "map.json"
        move_map.write_text(
            json.dumps(
                {"renames": {"fn:store::ladybug::a": "fn:store::ladybug::nonexistent"}}
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("stale", (result.stdout + result.stderr).lower())
        write(self.root, "src/store/ladybug.rs", "fn c() { 1 }\n")
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::a": "fn:store::ladybug::c",
                        "fn:store::ladybug::b": "fn:store::ladybug::c",
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("duplicate", (result.stdout + result.stderr).lower())

    def test_move_map_allows_declared_impl_method_rename(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            """struct Thing;
impl Thing {
    pub fn one(&self) -> i32 { 1 }
    pub fn two(&self) -> i32 { 2 }
}
""",
        )
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        source = (self.root / "src/store/ladybug.rs").read_text().replace(
            "fn one", "fn uno"
        )
        write(self.root, "src/store/ladybug.rs", source)
        move_map = self.root / "map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "impl:store::ladybug::Thing::one,two": "impl:store::ladybug::Thing::uno,two"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_scanner_item_boundaries_external_mod_and_multiple_impls(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            """// line comment with braces } { and // more
mod turn;
fn outer() {
    // nested braces comment }
    fn inner() { 1 }
}
struct Thing;
impl Thing {
    fn first(&self) -> i32 { 1 }
}
impl Thing {
    fn second(&self) -> i32 { 2 }
}
""",
        )
        out = self.root / "manifest.json"
        self.assertEqual(inventory(self.root, out).returncode, 0)
        self.assertEqual(
            keys(out),
            {
                "mod:store::ladybug::turn",
                "fn:store::ladybug::outer",
                "struct:store::ladybug::Thing",
                "impl:store::ladybug::Thing::first",
                "impl:store::ladybug::Thing::second",
            },
        )

    def test_attribute_and_doc_changes_alter_item_hash(self) -> None:
        source = """#[derive(Debug)]
/// Original doc.
struct Thing;
"""
        write(self.root, "src/store/ladybug.rs", source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        write(
            self.root,
            "src/store/ladybug.rs",
            source.replace("#[derive(Debug)]", "#[derive(Clone)]"),
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())
        write(
            self.root,
            "src/store/ladybug.rs",
            source.replace("Original doc.", "Changed doc."),
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())

    def test_tokenizer_raw_ident_hex_char_numbers_and_block_doc(self) -> None:
        source = r"""fn r#match() {
    let _hex = '\x7f';
    let _range = 1..2;
    let _float = 1.0;
    let _raw = r#"}"#;
}
/**
 * Block doc.
 */
fn b() {}
"""
        write(self.root, "src/store/ladybug.rs", source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(keys(base), {"fn:store::ladybug::r#match", "fn:store::ladybug::b"})
        base_doc = json.loads(base.read_text())
        b_hash = next(i["hash"] for i in base_doc["items"] if i["key"] == "fn:store::ladybug::b")
        reindented = source.replace(
            "/**\n * Block doc.\n */", "/**\n     * Block doc.\n     */"
        )
        write(self.root, "src/store/ladybug.rs", reindented)
        reindented_manifest = self.root / "reindented.json"
        self.assertEqual(inventory(self.root, reindented_manifest).returncode, 0)
        reindented_doc = json.loads(reindented_manifest.read_text())
        reindented_hash = next(
            i["hash"] for i in reindented_doc["items"] if i["key"] == "fn:store::ladybug::b"
        )
        self.assertEqual(b_hash, reindented_hash)
        write(
            self.root,
            "src/store/ladybug.rs",
            source.replace(r"'\x7f'", r"'\x7e'"),
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())

    def test_scanner_rejects_unclosed_lexemes_and_stray_delimiters(self) -> None:
        cases = [
            ("unclosed block comment", "/* nope\n"),
            ("unclosed string", 'fn a() { let s = "oops; }\n'),
            ("unclosed raw string", 'fn a() { let s = r#"oops; }\n'),
            ("stray closing delimiter", "fn a() {}\n}\n"),
        ]
        for label, body in cases:
            with self.subTest(label=label):
                write(self.root, "src/store/ladybug.rs", body)
                result = inventory(self.root, self.root / "manifest.json")
                self.assertNotEqual(result.returncode, 0)
                self.assertNotIn("Traceback", result.stderr)
        (self.root / "src/store/ladybug.rs").write_bytes(b"fn a() {}\n\xff")
        result = inventory(self.root, self.root / "manifest.json")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("Traceback", result.stderr)


class BaselineArtifactTests(unittest.TestCase):
    def test_baseline_artifact_matches_clean_tree(self) -> None:
        self.assertTrue(
            BASELINE_ARTIFACT.is_file(),
            f"missing baseline artifact: {BASELINE_ARTIFACT}",
        )
        baseline = json.loads(BASELINE_ARTIFACT.read_text(encoding="utf-8"))

        self.assertEqual(
            set(baseline),
            {
                "schema_version",
                "issue",
                "milestone",
                "commit",
                "source_file",
                "source",
                "static_counts",
                "inventory",
                "guards",
                "commands",
                "status",
                "authoritative_test_manifests",
            },
        )
        self.assertEqual(baseline["schema_version"], 1)
        self.assertEqual(baseline["issue"], 858)
        self.assertEqual(
            baseline["milestone"], "M0: Spec, baseline, and red-first guardrails"
        )
        self.assertEqual(
            baseline["commit"], "45b91cbd16069b11cb723de87dffb5e02c0c6165"
        )
        self.assertEqual(baseline["source_file"], "src/store/ladybug.rs")
        self.assertEqual(baseline["status"], "frozen")
        self.assertEqual(
            baseline["authoritative_test_manifests"],
            "captured in approved execution workflow (Task 4)",
        )

        source_path = REPO_ROOT / baseline["source_file"]
        source_bytes = source_path.read_bytes()
        source_text = source_bytes.decode("utf-8")
        lines = source_text.splitlines()
        self.assertEqual(
            baseline["source"],
            {
                "lines": len(lines),
                "bytes": len(source_bytes),
                "sha256": hashlib.sha256(source_bytes).hexdigest(),
            },
        )

        def block_range(start_pattern: str) -> dict[str, int]:
            start_line = next(
                idx
                for idx, line in enumerate(lines, 1)
                if re.match(start_pattern, line)
            )
            end_line = next(
                idx
                for idx in range(start_line + 1, len(lines) + 1)
                if lines[idx - 1] == "}"
            )
            return {
                "start_line": start_line,
                "end_line": end_line,
                "lines": end_line - start_line + 1,
            }

        mod_tests_start = next(
            idx for idx, line in enumerate(lines, 1) if line == "mod tests {"
        )
        mod_tests_end = next(
            idx
            for idx in range(mod_tests_start + 1, len(lines) + 1)
            if lines[idx - 1] == "}"
        )
        mod_tests_lines = lines[mod_tests_start - 1 : mod_tests_end]

        test_attr = sum(1 for line in lines if re.match(r"^\s*#\[test\]", line))
        tokio_test_attr = sum(
            1 for line in lines if re.match(r"^\s*#\[tokio::test", line)
        )
        test_declaration_re = re.compile(
            r"^\s*#\[(?:test|tokio::test)(?:\(|\])"
        )
        commits_result = subprocess.run(
            [
                "git",
                "-C",
                str(REPO_ROOT),
                "rev-list",
                "--count",
                "--since=2026-11-20T18:12:41-05:00",
                "--until=2026-12-20T18:12:41-05:00",
                "45b91cbd16069b11cb723de87dffb5e02c0c6165",
                "--",
                baseline["source_file"],
            ],
            capture_output=True,
            text=True,
            timeout=20,
        )
        self.assertEqual(commits_result.returncode, 0, commits_result.stderr)

        eval_registry_raw = (REPO_ROOT / "eval" / "registry.json").read_text(
            encoding="utf-8"
        )
        eval_registry = json.loads(eval_registry_raw)
        suites = eval_registry["suites"]
        ladybug_path_re = re.compile(
            r"store::ladybug(?:::[A-Za-z_][A-Za-z0-9_]*)+"
        )
        self.assertEqual(
            baseline["static_counts"],
            {
                "test_declarations": test_attr + tokio_test_attr,
                "test_attr": test_attr,
                "tokio_test_attr": tokio_test_attr,
                "cfg_test_occurrences": len(
                    re.findall(r"#\[cfg\(test\)\]", source_text)
                ),
                "mod_tests": {
                    "start_line": mod_tests_start,
                    "end_line": mod_tests_end,
                    "lines": len(mod_tests_lines),
                    "test_declarations": sum(
                        1
                        for line in mod_tests_lines
                        if test_declaration_re.match(line)
                    ),
                },
                "track_caller": len(
                    re.findall(r"#\[track_caller\]", source_text)
                ),
                "location_caller": len(
                    re.findall(r"Location::caller\(\)", source_text)
                ),
                "use_super_star": sum(
                    1
                    for line in lines
                    if re.match(r"^\s*use super::\*;", line)
                ),
                "impl_ladybug_store_blocks": sum(
                    1
                    for line in lines
                    if re.match(r"^\s*impl\s+LadybugStore\s*\{", line)
                ),
                "commits_30d": int(commits_result.stdout.strip()),
                "eval_registry": {
                    "suites_total": len(suites),
                    "suites_referencing_ladybug": sum(
                        1
                        for suite in suites.values()
                        if "ladybug" in json.dumps(suite)
                    ),
                    "unique_ladybug_paths": len(
                        set(ladybug_path_re.findall(eval_registry_raw))
                    ),
                    "tests_refs": sum(
                        1
                        for suite in suites.values()
                        for test in suite.get("tests", [])
                        if test.startswith("store::ladybug::")
                        and not test.startswith(
                            "store::ladybug::store_migration::"
                        )
                    ),
                },
                "vector_store_impl": block_range(
                    r"^impl VectorStore for LadybugStore \{$"
                ),
                "search_inner_with_prefilter": block_range(
                    r"^async fn search_inner_with_prefilter\("
                ),
            },
        )

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "baseline-inventory.json"
            result = inventory(REPO_ROOT, out)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stderr, "")
            manifest = json.loads(out.read_text(encoding="utf-8"))
        manifest_items = manifest["items"]
        canonical_items = sorted(manifest_items, key=lambda item: item["key"])
        canonical_json = json.dumps(
            canonical_items, sort_keys=True, separators=(",", ":")
        ).encode("utf-8")
        self.assertEqual(manifest["schema_version"], 1)
        self.assertEqual(
            baseline["inventory"],
            {
                "schema_version": 1,
                "item_count": len(manifest_items),
                "inventory_sha256": hashlib.sha256(canonical_json).hexdigest(),
                "files": sorted({item["file"] for item in manifest_items}),
            },
        )

        expected_guards = [
            {"kind": "source_guard_test", "path": "tests/raw_distance_contract.rs"},
            {
                "kind": "source_guard_test",
                "path": "tests/recall_exact_identifier.rs",
            },
            {
                "kind": "source_guard_test",
                "path": "tests/vocabulary/v8_decision_test.rs",
            },
            {
                "kind": "source_anchor",
                "path": "src/store/ladybug.rs",
                "line": 50714,
                "anchor": 'include_str!("ladybug.rs")',
            },
            {
                "kind": "source_anchor",
                "path": "src/store/ladybug.rs",
                "line": 40284,
                "anchor": "for_testing_uses_small_max_db_size",
            },
            {
                "kind": "capability_anchor",
                "path": "docs/capabilities.json",
                "anchor": "ontology_catalog_project",
            },
        ]
        self.assertEqual(baseline["guards"], expected_guards)
        for guard in expected_guards:
            guard_path = REPO_ROOT / guard["path"]
            self.assertTrue(guard_path.is_file(), guard["path"])
            if guard["kind"] == "source_guard_test":
                self.assertIn(
                    "ladybug.rs", guard_path.read_text(encoding="utf-8")
                )
            elif guard["kind"] == "source_anchor":
                anchor_line = lines[guard["line"] - 1]
                self.assertIn(guard["anchor"], anchor_line)
        capabilities = json.loads(
            (REPO_ROOT / "docs/capabilities.json").read_text(encoding="utf-8")
        )
        capability_entries: list[dict] = []

        def collect_entries(node) -> None:
            if isinstance(node, dict):
                if "symbol" in node:
                    capability_entries.append(node)
                for value in node.values():
                    collect_entries(value)
            elif isinstance(node, list):
                for value in node:
                    collect_entries(value)

        collect_entries(capabilities)
        self.assertIn(
            {
                "kind": "rust_fn",
                "file": "src/store/ladybug.rs",
                "symbol": "ontology_catalog_project",
            },
            capability_entries,
        )

        self.assertIsInstance(baseline["commands"], list)
        self.assertTrue(baseline["commands"])
        self.assertTrue(all(isinstance(command, str) for command in baseline["commands"]))
        self.assertTrue(
            any(
                "verify-store-split.py inventory" in command
                for command in baseline["commands"]
            )
        )


if __name__ == "__main__":
    unittest.main()
