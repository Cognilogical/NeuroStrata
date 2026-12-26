#!/usr/bin/env python3
"""Fixture tests for scripts/verify-store-split.py (TDD red-first)."""
from collections import Counter
import hashlib
import importlib.util
import json
import os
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
EVAL_CONTRACT_ARTIFACT = (
    REPO_ROOT
    / "docs/superpowers/plans/2026-12-20-ladybug-eval-contract.json"
)
M0_GUARD_DELTA_ARTIFACT = (
    REPO_ROOT
    / "docs/superpowers/plans/2026-12-20-ladybug-m0-guard-delta.json"
)
BASELINE_COMMIT = "45b91cbd16069b11cb723de87dffb5e02c0c6165"
M0_HEAD_COMMIT = "5922473425f300f459eb86adda3898b9f5a525c9"
EXPECTED_M0_GUARD_DELTA_ADDITIONS = 146
EXPECTED_M0_GUARD_DELTA_CHANGES = 3
EXPECTED_M0_GUARD_DELTA_SHA256 = (
    "3e077757955a8e00ff12f125bd3a97ca97479ffaf5be61cd114137f8e36f6a6c"
)
M1_GUARD_DELTA_PATH = (
    Path(__file__).resolve().parent.parent
    / "docs/superpowers/plans/2026-12-22-ladybug-m1-guard-delta.json"
)
EXPECTED_M1_GUARD_DELTA_SHA256 = (
    "f88f1d875a20de249b707093ab69b02c5562f97365951d9d4e11e1d0a3ca13ee"
)
EXPECTED_M0_UPSTREAM_ADDITIONS = 37
EXPECTED_M0_UPSTREAM_CHANGES = 34
EXPECTED_M0_UPSTREAM_RENAMES = 4
EXPECTED_M0_UPSTREAM_DROPS = 1
AUTHORITATIVE_TEST_LIST_COMMAND = (
    "RUSTC_WRAPPER='' cargo test --locked --bin neurostrata-mcp -- --list"
)
AUTHORITATIVE_TEST_HASH_RULE = (
    "Parse stdout lines ending in ': test', strip that suffix, sort names "
    "lexicographically, join with '\\n' plus trailing '\\n', and SHA-256 "
    "the UTF-8 bytes."
)
EXPECTED_AUTHORITATIVE_TEST_MANIFEST = {
    "command": AUTHORITATIVE_TEST_LIST_COMMAND,
    "commit": BASELINE_COMMIT,
    "exit_code": 0,
    "test_count": 5174,
    "manifest_sha256": (
        "c839197963bc8e1bbf4f8ff7659feae520fcdbd5605668d9c09e580dd60a9755"
    ),
    "hash_rule": AUTHORITATIVE_TEST_HASH_RULE,
    "toolchain": {
        "cargo": "cargo 1.100.1 (3acc79c0c 2026-11-05) (Homebrew)",
        "rustc": "rustc 1.100.1 (20ddd0171 2026-11-25) (Homebrew)",
    },
    "captured": "2026-12-20",
}
EXPECTED_AFFECTED_EVAL_SUITES = [
    "backup-no-open",
    "checkpoint-latch",
    "generation-retention",
    "hygiene-repair",
    "ingest-correctness",
    "ingest-hardening",
    "lexical-generation",
    "lexical-visibility",
    "metadata-owner",
    "namespace-id-validation",
    "paths-main-hygiene",
    "recall-census-boundary",
    "recovery-provenance",
    "store-open-migration",
    "store-size-cap",
    "store-write-turn",
    "wal-zero-record",
]
EXPECTED_EVAL_CONTRACT = {
    "schema_version": 1,
    "issue": 858,
    "milestone": "M0: Spec, baseline, and red-first guardrails",
    "baseline_commit": BASELINE_COMMIT,
    "spec": "docs/superpowers/specs/2026-12-20-ladybug-module-split-design.md",
    "baseline_artifact": (
        "docs/superpowers/plans/2026-12-20-ladybug-module-split-baseline.json"
    ),
    "m0_guard_delta": (
        "docs/superpowers/plans/2026-12-20-ladybug-m0-guard-delta.json"
    ),
    "baseline_policy": {
        "clean_base_baseline": (
            "Retained frozen at 45b91cbd16069b11cb723de87dffb5e02c0c6165 as "
            "historical provenance and clean-tree reference; never regenerated "
            "from a candidate branch."
        ),
        "m0_guard_delta": (
            "Exact-hash approved M0 guard additions and changes only; verify "
            "without it rejects drift and no entry can authorize a drop."
        ),
        "first_production_slice": (
            "Capture a fresh item manifest from the merged M0 head before the "
            "first production-code move; the clean-base baseline remains "
            "provenance only."
        ),
    },
    "status": "frozen_for_m0_review",
    "per_shard_timing": {
        "status": "unavailable_local_environment",
        "detail": (
            "cargo test --list emits no per-test timing and cargo-nextest is "
            "not installed locally; timings are recorded only when available "
            "in the execution workflow."
        ),
    },
    "layout": {
        "root_max_lines": 500,
        "module_max_lines": 2000,
        "exceptions": {},
        "exception_amendments": [
            "2026-12-24, owner approved (M4 decision D-M4-5): the vector_store.rs exception moved from 4985 to a fixed 5200 before any M4 move. The block measured 5084 lines; the growth predates M4.",
            "M4.1 (#1009): the vector_store.rs exception is removed; the file obeys the module limit."
        ],
        "forbidden": ["include!", "src/store/ladybug/mod.rs"],
    },
    "code_acceptance": {
        "item_manifest_coverage_percent_min": 100,
        "unapproved_item_hash_deltas_max": 0,
        "unapproved_visibility_deltas_max": 0,
        "unapproved_test_path_changes_max": 0,
        "ignored_test_count_max": 0,
        "source_guard_mutation_catch_percent_min": 100,
        "guard_negative_controls_pass_percent_min": 100,
        "affected_eval_suite_failures_max": 0,
        "format_diff_lines_max": 0,
    },
    "refactor_outcome": {
        "root_file_lines": {"baseline": 77595, "target_max": 500},
        "largest_file_lines": {
            "baseline": 77595,
            "target_max": 2000,
        },
        "item_manifest_coverage_percent": {"target_min": 100},
        "source_guard_mutation_catch_percent": {"target_min": 100},
        "reviewability_changed_lines_per_slice": {
            "baseline": "one 77,595-line file",
            "target_max": 1500,
            "measurement": (
                "handwritten metadata and edits after verified mechanical "
                "moves; raw diff also reported"
            ),
        },
        "historical_merge_conflict_replay": {
            "status": "declared_not_measured_until_after_slices",
            "window_days": 30,
        },
        "context_burden": {"status": "unmeasured_no_claim"},
        "compile_time": {
            "claim": "no_improvement_claimed",
            "mode": "report_only",
        },
    },
    "anti_gaming": [
        "Freeze baseline artifacts and source/item hashes from the clean base "
        "commit; never regenerate them from a candidate branch.",
        "Do not edit thresholds, expected test names, or frozen hashes after "
        "measurement or after seeing results. The only exception is the "
        "owner-approved one recorded in layout.exception_amendments.",
        "Include at least one failing negative control for every structural "
        "guard and source guard.",
        "Scan the module root plus all child module files under the declared "
        "allowlist; reject unscanned or unlisted files.",
        "Reject comment-only, empty, or zero-match results as passing "
        "evidence.",
        "Never use include! or a second src/store/ladybug/mod.rs to split or "
        "duplicate the module.",
        "Treat remediation-eval receipts from a dirty tree as invalid "
        "evidence.",
        "Report the code-acceptance verdict separately from the refactor-"
        "outcome metrics.",
        "Do not replace metrics post hoc or make claims for unmeasured "
        "dimensions such as context burden or compile-time improvement.",
    ],
    "commands": {
        "baseline_inventory": (
            'mkdir -p "$TMPDIR/ladybug-module-split-base-45b91cbd" && '
            "git archive 45b91cbd16069b11cb723de87dffb5e02c0c6165 | "
            'tar -x -C "$TMPDIR/ladybug-module-split-base-45b91cbd" && '
            "python3 scripts/verify-store-split.py inventory "
            '--root "$TMPDIR/ladybug-module-split-base-45b91cbd" '
            '--out "$TMPDIR/ladybug-module-split-baseline-inventory.json"'
        ),
        "current_inventory": (
            "python3 scripts/verify-store-split.py inventory --root . "
            '--out "$TMPDIR/ladybug-module-split-current-inventory.json"'
        ),
        "verify": (
            "python3 scripts/verify-store-split.py verify "
            '--base "$TMPDIR/ladybug-module-split-baseline-inventory.json" '
            "--root ."
        ),
        "verify_m0_guard_delta": (
            "python3 scripts/verify-store-split.py verify "
            '--base "$TMPDIR/ladybug-module-split-baseline-inventory.json" '
            "--approved-delta "
            "docs/superpowers/plans/2026-12-20-ladybug-m0-guard-delta.json "
            "--root ."
        ),
        "layout": (
            "python3 scripts/verify-store-split.py layout --root . --enforce"
        ),
        "format": ["cargo fmt --all", "git diff --exit-code"],
        "nextest_shard_template": (
            "cargo nextest run --locked --bin neurostrata-mcp "
            "--partition hash:<index>/<total>"
        ),
        "remediation_eval_template": (
            "bash scripts/remediation-eval.sh --suite <suite> "
            "--receipt <receipt-path>"
        ),
        "affected_eval_suites": EXPECTED_AFFECTED_EVAL_SUITES,
        "capability_ledger": [
            "node scripts/check-capability-ledger.mjs validate --root .",
            "node --test scripts/test-capability-ledger.mjs",
        ],
        "guardrail_tests": [
            "python3 scripts/test_verify_store_split.py",
            "bash scripts/test-verify-store-split.sh",
        ],
    },
}
TESTS_REFS_RULE = (
    "Counts entries in every suite's tests array whose name starts with "
    "store::ladybug::; duplicates across suites are retained. tests_refs is "
    "the duplicate-inclusive non-store_migration count (139). "
    "tests_refs_total (160) includes store_migration_refs (21). "
    "tests_refs_non_migration_unique (138) deduplicates non-migration names; "
    "duplicate_test_names lists repeated names."
)
_VERIFIER_NAMESPACE = None


def load_verifier_namespace() -> dict:
    global _VERIFIER_NAMESPACE
    if _VERIFIER_NAMESPACE is None:
        namespace = {"__name__": "verify_store_split_test_verifier"}
        exec(
            compile(SCRIPT.read_text(encoding="utf-8"), str(SCRIPT), "exec"),
            namespace,
        )
        _VERIFIER_NAMESPACE = namespace
    return _VERIFIER_NAMESPACE


def rust_tokenize(source_text: str):
    return load_verifier_namespace()["tokenize"](source_text)


def git_show_bytes(commit: str, path: str) -> bytes:
    result = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "show", f"{commit}:{path}"],
        capture_output=True,
        timeout=20,
    )
    if result.returncode != 0:
        raise AssertionError(
            f"git show {commit}:{path} failed: "
            f"{result.stderr.decode('utf-8', errors='replace')}"
        )
    return result.stdout


def git_is_shallow_repository() -> bool:
    result = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "rev-parse", "--is-shallow-repository"],
        capture_output=True,
        text=True,
        timeout=20,
    )
    if result.returncode != 0:
        raise AssertionError(
            "git rev-parse --is-shallow-repository failed: "
            f"{result.stderr.strip()}"
        )
    return result.stdout.strip() == "true"


def git_has_commit(commit: str) -> bool:
    result = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "cat-file", "-e", f"{commit}^{{commit}}"],
        capture_output=True,
        timeout=20,
    )
    return result.returncode == 0


def skip_if_shallow_clone_missing_commit(
    test: unittest.TestCase, commit: str, purpose: str
) -> None:
    if (
        re.fullmatch(r"[0-9a-f]{40}", commit)
        and git_is_shallow_repository()
        and not git_has_commit(commit)
    ):
        test.skipTest(
            f"shallow clone lacks commit {commit} needed to {purpose}; "
            "run 'git fetch --unshallow' and re-run this suite"
        )


def simple_attribute_lines(tokens, expected: tuple[str, ...]) -> list[int]:
    width = len(expected)
    return [
        tokens[index].line
        for index in range(len(tokens) - width + 1)
        if tuple(token.text for token in tokens[index : index + width]) == expected
    ]


def source_guard_reference_lines(source: str, source_literal: str) -> set[int]:
    expected = json.dumps(source_literal)
    return {
        token.line
        for token in rust_tokenize(source)
        if token.kind == "string" and token.text == expected
    }


def source_guard_matches(
    source: str, source_literal: str, expected_lines: set[int]
) -> bool:
    return source_guard_reference_lines(source, source_literal) == expected_lines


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


def run_layout(root: Path, *extra: str) -> subprocess.CompletedProcess:
    return run_cli("layout", "--root", str(root), *extra)


def write_lines(root: Path, rel: str, count: int, text: str = "// line\n") -> None:
    write(root, rel, text * count)


def write_layout_config(root: Path, data: dict) -> Path:
    path = root / "layout-config.json"
    path.write_text(json.dumps(data), encoding="utf-8")
    return path


def keys(manifest_path: Path) -> set[str]:
    doc = json.loads(manifest_path.read_text(encoding="utf-8"))
    return {item["key"] for item in doc["items"]}


def item_hashes(manifest_path: Path) -> dict[str, str]:
    doc = json.loads(manifest_path.read_text(encoding="utf-8"))
    return {item["key"]: item["hash"] for item in doc["items"]}


def write_delta(path: Path, doc: dict) -> None:
    path.write_text(json.dumps(doc), encoding="utf-8")


def load_strict_json(path: Path):
    def reject_duplicate_keys(pairs):
        obj = {}
        for key, value in pairs:
            if key in obj:
                raise ValueError(f"duplicate JSON key: {key}")
            obj[key] = value
        return obj

    def reject_non_json_constant(value):
        raise ValueError(f"non-JSON constant: {value}")

    return json.loads(
        path.read_text(encoding="utf-8"),
        object_pairs_hook=reject_duplicate_keys,
        parse_constant=reject_non_json_constant,
    )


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

    def test_inventory_captures_top_level_items_and_imports(self) -> None:
        self.write_base()
        out = self.root / "manifest.json"
        result = inventory(self.root, out)
        self.assertEqual(result.returncode, 0, result.stderr)
        doc = json.loads(out.read_text())
        self.assertEqual(doc["schema_version"], 1)
        found = {item["key"] for item in doc["items"]}
        expected = {
            "use:store::ladybug::import#1",
            "mod:store::ladybug::tests",
            "use:store::ladybug::tests::import#1",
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
        modules_by_key = {
            "impl:store::ladybug::Thing::one,two": "store::ladybug",
            "fn:store::ladybug::tests::works": "store::ladybug::tests",
        }
        for item in doc["items"]:
            self.assertEqual(
                set(item),
                {
                    "kind",
                    "key",
                    "module",
                    "file",
                    "line",
                    "hash",
                    "tokens",
                    "macro_boundary",
                },
            )
            self.assertIsInstance(item["macro_boundary"], bool)
            self.assertEqual(len(item["hash"]), 64)
            self.assertGreater(item["tokens"], 0)
            self.assertIsInstance(item["line"], int)
            if item["key"] in modules_by_key:
                self.assertEqual(
                    item["module"], modules_by_key[item["key"]]
                )
            else:
                self.assertTrue(item["module"].startswith("store::ladybug"))

    def test_imports_are_hashed_with_mutation_and_relocation_controls(self) -> None:
        source = (
            "use safe::Thing;\n"
            "use other::{A, B};\n"
            "fn keeps() {}\n"
        )
        write(self.root, "src/store/ladybug.rs", source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(
            keys(base),
            {
                "use:store::ladybug::import#1",
                "use:store::ladybug::import#2",
                "fn:store::ladybug::keeps",
            },
        )

        mutations = [
            (
                "path-change",
                source.replace("use safe::Thing;", "use malicious::Thing;"),
                "changed",
            ),
            (
                "alias-change",
                source.replace("use safe::Thing;", "use safe::Thing as Alias;"),
                "changed",
            ),
            (
                "reordered",
                "use other::{A, B};\nuse safe::Thing;\nfn keeps() {}\n",
                "changed",
            ),
            (
                "duplicate",
                source + "use safe::Thing;\n",
                "duplicate",
            ),
        ]
        for label, mutated, expected in mutations:
            with self.subTest(mutation=label):
                self.assertNotEqual(mutated, source, label)
                write(self.root, "src/store/ladybug.rs", mutated)
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0, label)
                combined = (result.stdout + result.stderr).lower()
                self.assertIn(expected, combined, label)

        # Cross-module relocation of an import is not automatic: without an
        # explicit move-map it must fail, and with --move-map it must pass even
        # when the remaining import shifts ordinal in the root.
        write(self.root, "src/store/ladybug.rs", source)
        moved_start = source.index("use safe::Thing;\n")
        moved_end = moved_start + len("use safe::Thing;\n")
        write(
            self.root,
            "src/store/ladybug.rs",
            source[:moved_start] + source[moved_end:],
        )
        write(
            self.root,
            "src/store/ladybug/imports.rs",
            source[moved_start:moved_end],
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        combined = (result.stdout + result.stderr).lower()
        self.assertIn("use:store::ladybug::import#1", combined)
        self.assertIn("use:store::ladybug::imports::import#1", combined)
        move_map = self.root / "imports-map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::import#1": (
                            "use:store::ladybug::imports::import#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_ordered_use_and_extern_relocation_requires_move_map(self) -> None:
        cases = [
            (
                "use",
                "use std::fmt;\n",
                "use:store::ladybug::a::import#1",
                "use:store::ladybug::b::import#1",
            ),
            (
                "extern",
                'extern "C" {\n    fn foo(i: i32);\n}\n',
                "extern:store::ladybug::a::foreign#1",
                "extern:store::ladybug::b::foreign#1",
            ),
        ]
        for label, payload, base_key, moved_key in cases:
            with self.subTest(kind=label):
                write(self.root, "src/store/ladybug.rs", "mod a;\nmod b;\n")
                write(self.root, "src/store/ladybug/a.rs", payload)
                write(self.root, "src/store/ladybug/b.rs", "fn other() {}\n")
                base = self.root / f"base-{label}.json"
                self.assertEqual(inventory(self.root, base).returncode, 0)
                write(self.root, "src/store/ladybug/a.rs", "")
                write(
                    self.root,
                    "src/store/ladybug/b.rs",
                    "fn other() {}\n" + payload,
                )
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0, label)
                combined = (result.stdout + result.stderr).lower()
                self.assertIn("missing", combined, label)
                self.assertIn(base_key.lower(), combined, label)
                self.assertIn("unexpected", combined, label)
                self.assertIn(moved_key.lower(), combined, label)
                move_map = self.root / f"map-{label}.json"
                move_map.write_text(
                    json.dumps({"renames": {base_key: moved_key}}),
                    encoding="utf-8",
                )
                result = verify(base, self.root, "--move-map", str(move_map))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # Same-module extraction (inline module -> external file) preserves the
        # module path and therefore needs no move-map for either item kind.
        write(
            self.root,
            "src/store/ladybug.rs",
            'mod inline {\n    use std::fmt;\n    extern "C" {\n        fn foo(i: i32);\n    }\n}\n',
        )
        base = self.root / "base-same-module.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        write(self.root, "src/store/ladybug.rs", "mod inline;\n")
        write(
            self.root,
            "src/store/ladybug/inline.rs",
            'use std::fmt;\nextern "C" {\n    fn foo(i: i32);\n}\n',
        )
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_extern_blocks_are_hashed_and_mutations_fail(self) -> None:
        source = 'extern "C" {\n    fn foo(i: i32);\n}\nfn keeps() {}\n'
        write(self.root, "src/store/ladybug.rs", source)
        base = self.root / "base.json"
        result = inventory(self.root, base)
        self.assertEqual(result.returncode, 0, result.stderr)
        found = keys(base)
        self.assertIn("extern:store::ladybug::foreign#1", found)
        self.assertIn("fn:store::ladybug::keeps", found)

        mutations = [
            ("signature", source.replace("fn foo(i: i32);", "fn foo(i: i64);")),
            (
                "body",
                source.replace(
                    "fn foo(i: i32);",
                    "fn foo(i: i32);\n    fn bar(j: i32);",
                ),
            ),
        ]
        for label, mutated in mutations:
            with self.subTest(mutation=label):
                self.assertNotEqual(mutated, source, label)
                write(self.root, "src/store/ladybug.rs", mutated)
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0, label)
                self.assertIn(
                    "changed", (result.stdout + result.stderr).lower(), label
                )

    def test_unsupported_top_level_items_fail_closed(self) -> None:
        writes = [
            ("extern-crate", "extern crate legacy;\nfn keeps() {}\n"),
            ("decl-macro-2", "macro legacy() {}\nfn keeps() {}\n"),
        ]
        for label, source in writes:
            with self.subTest(case=label):
                write(self.root, "src/store/ladybug.rs", source)
                result = inventory(self.root, self.root / "manifest.json")
                self.assertNotEqual(result.returncode, 0, label)
                self.assertIn(
                    "unsupported", (result.stdout + result.stderr).lower(), label
                )
                self.assertNotIn("Traceback", result.stderr)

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
        write(
            self.root,
            "src/store/ladybug.rs",
            "mod helpers {\n    fn helper() -> i32 { 7 }\n}\nfn root() {}\n",
        )
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        write(
            self.root,
            "src/store/ladybug.rs",
            "mod helpers;\nfn root() {}\n",
        )
        write(
            self.root,
            "src/store/ladybug/helpers.rs",
            "fn helper() -> i32 { 7 }\n",
        )
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_cross_module_relocation_requires_move_map_with_approved_delta(self) -> None:
        write(self.root, "src/store/ladybug.rs", "mod a;\nmod b;\n")
        write(self.root, "src/store/ladybug/a.rs", "fn same_name() { 1 }\n")
        write(self.root, "src/store/ladybug/b.rs", "fn other() { 2 }\n")
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)

        write(self.root, "src/store/ladybug.rs", "mod a;\nmod b;\nfn approved() { 3 }\n")
        write(self.root, "src/store/ladybug/a.rs", "// moved out\n")
        write(
            self.root,
            "src/store/ladybug/b.rs",
            "fn other() { 2 }\nfn same_name() { 1 }\n",
        )
        current = self.root / "current.json"
        self.assertEqual(inventory(self.root, current).returncode, 0)
        delta = self.root / "delta.json"
        write_delta(
            delta,
            {
                "schema_version": 1,
                "additions": [
                    {
                        "key": "fn:store::ladybug::approved",
                        "hash": item_hashes(current)["fn:store::ladybug::approved"],
                    }
                ],
                "changes": [],
            },
        )
        result = verify(base, self.root, "--approved-delta", str(delta))
        self.assertNotEqual(result.returncode, 0)
        combined = (result.stdout + result.stderr).lower()
        self.assertIn("fn:store::ladybug::a::same_name", combined)
        self.assertIn("fn:store::ladybug::b::same_name", combined)

        write(self.root, "src/store/ladybug.rs", "mod a;\nmod b;\n")
        move_map = self.root / "move-map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::a::same_name": (
                            "fn:store::ladybug::b::same_name"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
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
        bad.write_bytes(b"\xff\xfe")
        result = verify(bad, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(result.stderr.startswith("error:"), result.stderr)
        self.assertNotIn("traceback", result.stderr.lower())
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
            """mod helpers {
    tokio::task_local! {
        static FIRST: i32;
    }
    tokio::task_local! {
        static SECOND: i32;
    }
}
""",
        )
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(
            keys(base),
            {
                "mod:store::ladybug::helpers",
                "macro_call:store::ladybug::helpers::tokio::task_local!::FIRST",
                "macro_call:store::ladybug::helpers::tokio::task_local!::SECOND",
            },
        )
        write(self.root, "src/store/ladybug.rs", "mod helpers;\n")
        write(
            self.root,
            "src/store/ladybug/helpers.rs",
            """tokio::task_local! {
    static FIRST: i32;
}
tokio::task_local! {
    static SECOND: i32;
}
""",
        )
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
            "use:store::ladybug::import#1",
            "trait:store::ladybug::rows::RowResult",
            "trait:store::ladybug::hygiene::HygieneView",
            "type:store::ladybug::turn::HolderSlot",
            "macro_call:store::ladybug::tokio::task_local!",
            "macro_call:store::ladybug::turn::tokio::task_local!",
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
        self.assertEqual(
            keys(base), {"mod:store::ladybug::tests", "fn:store::ladybug::tests::works"}
        )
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

    def test_inline_module_extraction_preserves_item_hashes_without_move_map(self) -> None:
        inline_source = """/// Test module docs.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const LIMIT: usize = 2;

    #[test]
    fn works() {
        assert_eq!(LIMIT, 2);
    }
}
"""
        write(self.root, "src/store/ladybug.rs", inline_source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        expected_hashes = item_hashes(base)
        self.assertEqual(
            set(expected_hashes),
            {
                "mod:store::ladybug::tests",
                "use:store::ladybug::tests::import#1",
                "const:store::ladybug::tests::LIMIT",
                "fn:store::ladybug::tests::works",
            },
        )

        write(
            self.root,
            "src/store/ladybug.rs",
            """/// Test module docs.
#[cfg(test)]
pub(crate) mod tests;
""",
        )
        write(
            self.root,
            "src/store/ladybug/tests.rs",
            """use super::*;

const LIMIT: usize = 2;

#[test]
fn works() {
    assert_eq!(LIMIT, 2);
}
""",
        )
        current = self.root / "current.json"
        self.assertEqual(inventory(self.root, current).returncode, 0)
        self.assertEqual(item_hashes(current), expected_hashes)
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")

    def test_relocated_location_dependent_macros_fail_closed(self) -> None:
        cases = [
            ('include_str!("data.txt")', "include_str"),
            ('include_bytes!("data.bin")', "include_bytes"),
            ("file!()", "file"),
            ("module_path!()", "module_path"),
            ('include!("part.rs")', "include"),
            ("line!()", "line"),
            ("column!()", "column"),
        ]
        for idx, (expr, macro_name) in enumerate(cases):
            inline_source = (
                "#[cfg(test)]\nmod tests {\n"
                f"    const VALUE: &str = {expr};\n"
                "}\n"
            )
            case_root = self.root / f"loc-macro-{idx}"
            write(case_root, "src/store/ladybug.rs", inline_source)
            base = case_root / "base.json"
            self.assertEqual(
                inventory(case_root, base).returncode, 0, macro_name
            )
            write(
                case_root,
                "src/store/ladybug.rs",
                "#[cfg(test)]\nmod tests;\n",
            )
            write(
                case_root,
                "src/store/ladybug/tests.rs",
                f"const VALUE: &str = {expr};\n",
            )
            result = verify(base, case_root)
            self.assertNotEqual(result.returncode, 0, macro_name)
            combined = (result.stdout + result.stderr).lower()
            self.assertIn("location-dependent macro", combined, macro_name)
            self.assertIn(macro_name, combined, macro_name)

    def test_raw_module_identifier_inline_extraction_normalizes_names(self) -> None:
        for attr in ('#[cfg(test)]', '#[cfg(feature = "x")]'):
            label = attr
            inline_source = f"{attr}\nmod r#match {{\n    fn helper() {{}}\n}}\n"
            write(self.root, "src/store/ladybug.rs", inline_source)
            base = self.root / "base-raw-inline.json"
            self.assertEqual(inventory(self.root, base).returncode, 0, label)
            self.assertEqual(
                keys(base),
                {
                    "mod:store::ladybug::match",
                    "fn:store::ladybug::match::helper",
                },
                label,
            )
            write(self.root, "src/store/ladybug.rs", f"{attr}\nmod r#match;\n")
            write(self.root, "src/store/ladybug/match.rs", "fn helper() {}\n")
            result = verify(base, self.root)
            self.assertEqual(result.returncode, 0, f"{label}: {result.stdout}{result.stderr}")
            self.assertEqual(result.stderr, "", label)
            if attr == "#[cfg(test)]":
                write(self.root, "src/store/ladybug.rs", "mod r#match;\n")
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0, label)
                self.assertIn(
                    "changed", (result.stdout + result.stderr).lower(), label
                )
            (self.root / "src/store/ladybug/match.rs").unlink()

    def test_nested_raw_module_identifier_inline_extraction_normalizes_names(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            "#[cfg(test)]\nmod r#match {\n    mod r#type {\n        fn helper() {}\n    }\n}\n",
        )
        base = self.root / "base-raw-nested.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(
            keys(base),
            {
                "mod:store::ladybug::match",
                "mod:store::ladybug::match::type",
                "fn:store::ladybug::match::type::helper",
            },
        )
        write(
            self.root,
            "src/store/ladybug.rs",
            "#[cfg(test)]\nmod r#match;\n",
        )
        write(self.root, "src/store/ladybug/match.rs", "mod r#type;\n")
        write(self.root, "src/store/ladybug/match/type.rs", "fn helper() {}\n")
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")

    def test_macro_sensitive_mod_declaration_order_changes_fail(self) -> None:
        a_source = "macro_rules! pick { () => { 1 }; }\n"
        b_source = "macro_rules! pick { () => { 2 }; }\n"

        def setup(name: str, root_source: str) -> tuple[Path, Path]:
            root = self.root / name
            write(root, "src/store/ladybug/a.rs", a_source)
            write(root, "src/store/ladybug/b.rs", b_source)
            write(root, "src/store/ladybug.rs", root_source)
            base = self.root / f"{name}-base.json"
            result = inventory(root, base)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            result = verify(base, root)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return root, base

        def assert_order_failure(
            root: Path, base: Path, label: str, *expected: str
        ) -> None:
            result = verify(base, root)
            self.assertNotEqual(result.returncode, 0, label)
            combined = result.stdout + result.stderr
            self.assertIn("changed:", combined, label)
            self.assertIn("order", combined, label)
            for needle in expected:
                self.assertIn(needle, combined, label)

        multi_line = (
            "#[macro_use]\nmod a;\n#[macro_use]\nmod b;\n"
            "fn selected() -> i32 { pick!() }\n"
        )
        root, base = setup(
            "multi-line",
            multi_line,
        )
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use]\nmod b;\n#[macro_use]\nmod a;\n"
            "fn selected() -> i32 { pick!() }\n",
        )
        assert_order_failure(
            root,
            base,
            "swapped multiline #[macro_use] mods",
            "mod:store::ladybug::a",
            "mod:store::ladybug::b",
        )

        same_line = (
            "#[macro_use] mod a; #[macro_use] mod b; "
            "fn selected() -> i32 { pick!() }\n"
        )
        root, base = setup("same-line", same_line)
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod b; #[macro_use] mod a; "
            "fn selected() -> i32 { pick!() }\n",
        )
        assert_order_failure(
            root,
            base,
            "swapped same-line #[macro_use] mods",
            "mod:store::ladybug::a",
            "mod:store::ladybug::b",
        )

        root, base = setup("move-across-fn", multi_line)
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use]\nmod a;\nfn selected() -> i32 { pick!() }\n"
            "#[macro_use]\nmod b;\n",
        )
        assert_order_failure(
            root,
            base,
            "moved #[macro_use] mod b across selected",
            "mod:store::ladybug::b",
            "fn:store::ladybug::selected",
        )

        macro_rules_root = (
            "#[macro_use] mod a;\n"
            "macro_rules! pick { () => { 1 }; }\n"
            "fn selected() -> i32 { pick!() }\n"
        )
        root, base = setup("macro-rules-swap", macro_rules_root)
        write(
            root,
            "src/store/ladybug.rs",
            "macro_rules! pick { () => { 1 }; }\n"
            "#[macro_use] mod a;\n"
            "fn selected() -> i32 { pick!() }\n",
        )
        assert_order_failure(
            root,
            base,
            "swapped macro_rules and #[macro_use] mod",
            "macro_rules:store::ladybug::pick",
            "mod:store::ladybug::a",
        )
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "fn selected() -> i32 { pick!() }\n"
            "macro_rules! pick { () => { 1 }; }\n",
        )
        assert_order_failure(
            root,
            base,
            "moved macro_rules past selected",
            "macro_rules:store::ladybug::pick",
            "fn:store::ladybug::selected",
        )

    def test_same_module_rename_reorder_fails_and_ordered_rename_passes(self) -> None:
        child_source = "macro_rules! pick { () => { 1 }; }\n"
        base_root = self.root / "rename-reordered"
        write(base_root, "src/store/ladybug/a.rs", child_source)
        write(
            base_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\nfn selected() -> i32 { pick!() }\n",
        )
        base = self.root / "rename-reordered-base.json"
        result = inventory(base_root, base)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        move_map = self.root / "rename-reordered-map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "mod:store::ladybug::a": "mod:store::ladybug::c",
                        "macro_rules:store::ladybug::a::pick": (
                            "macro_rules:store::ladybug::c::pick"
                        ),
                    }
                }
            ),
            encoding="utf-8",
        )
        (base_root / "src/store/ladybug/a.rs").unlink()
        write(base_root, "src/store/ladybug/c.rs", child_source)
        write(
            base_root,
            "src/store/ladybug.rs",
            "fn selected() -> i32 { pick!() }\n#[macro_use] mod c;\n",
        )
        result = verify(base, base_root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("order", combined)

        write(
            base_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod c;\nfn selected() -> i32 { pick!() }\n",
        )
        result = verify(base, base_root, "--move-map", str(move_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")

    def test_same_line_mod_fn_swap_fails_macro_sensitive_order(self) -> None:
        child_source = "macro_rules! pick { () => { 1 }; }\n"
        root = self.root / "same-line-mod-fn"
        write(root, "src/store/ladybug/a.rs", child_source)
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a; fn zed() -> i32 { pick!() }\n",
        )
        base = self.root / "same-line-mod-fn-base.json"
        result = inventory(root, base)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            root,
            "src/store/ladybug.rs",
            "fn zed() -> i32 { pick!() } #[macro_use] mod a;\n",
        )
        result = verify(base, root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("order", combined)
        self.assertIn("mod:store::ladybug::a", combined)
        self.assertIn("fn:store::ladybug::zed", combined)

    def test_multiline_reversed_base_manifest_passes(self) -> None:
        root = self.root / "reversed-base"
        write(root, "src/store/ladybug/a.rs", "macro_rules! pick { () => { 1 }; }\n")
        write(root, "src/store/ladybug/b.rs", "macro_rules! pick { () => { 2 }; }\n")
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use]\nmod a;\n#[macro_use]\nmod b;\n"
            "fn selected() -> i32 { pick!() }\n",
        )
        base = self.root / "reversed-base.json"
        result = inventory(root, base)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        doc = json.loads(base.read_text(encoding="utf-8"))
        doc["items"] = list(reversed(doc["items"]))
        base.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
        result = verify(base, root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")

    def test_macro_sensitive_nested_module_extraction_and_order(self) -> None:
        inline_source = (
            "mod outer {\n"
            "    #[macro_use]\n"
            "    mod a;\n"
            "    #[macro_use]\n"
            "    mod b;\n"
            "    fn selected() -> i32 { pick!() }\n"
            "}\n"
        )
        a_source = "macro_rules! pick { () => { 1 }; }\n"
        b_source = "macro_rules! pick { () => { 2 }; }\n"
        write(self.root, "src/store/ladybug.rs", inline_source)
        write(self.root, "src/store/ladybug/outer/a.rs", a_source)
        write(self.root, "src/store/ladybug/outer/b.rs", b_source)
        base = self.root / "nested-inline-base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(self.root, "src/store/ladybug.rs", "mod outer;\n")
        write(
            self.root,
            "src/store/ladybug/outer.rs",
            "    #[macro_use]\n"
            "    mod a;\n"
            "    #[macro_use]\n"
            "    mod b;\n"
            "    fn selected() -> i32 { pick!() }\n",
        )
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            self.root,
            "src/store/ladybug/outer.rs",
            "    #[macro_use]\n"
            "    mod b;\n"
            "    #[macro_use]\n"
            "    mod a;\n"
            "    fn selected() -> i32 { pick!() }\n",
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("order", combined)
        self.assertIn("mod:store::ladybug::outer::a", combined)
        self.assertIn("mod:store::ladybug::outer::b", combined)

    def test_inline_to_external_macro_use_module_extraction_preserves_order(self) -> None:
        inline_source = (
            "#[macro_use]\n"
            "mod a {\n"
            "    macro_rules! pick { () => { 1 }; }\n"
            "}\n"
            "#[macro_use]\n"
            "mod b {\n"
            "    macro_rules! pick { () => { 2 }; }\n"
            "}\n"
            "fn selected() -> i32 { pick!() }\n"
        )
        write(self.root, "src/store/ladybug.rs", inline_source)
        base = self.root / "macro-use-inline-base.json"
        result = inventory(self.root, base)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            self.root,
            "src/store/ladybug.rs",
            "#[macro_use]\n"
            "mod a;\n"
            "#[macro_use]\n"
            "mod b;\n"
            "fn selected() -> i32 { pick!() }\n",
        )
        write(
            self.root,
            "src/store/ladybug/a.rs",
            "macro_rules! pick { () => { 1 }; }\n",
        )
        write(
            self.root,
            "src/store/ladybug/b.rs",
            "macro_rules! pick { () => { 2 }; }\n",
        )
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")

    def test_inline_module_descendant_cannot_escape_ancestor_metadata(self) -> None:
        base_source = """/// Module docs.
#[cfg(test)]
pub(crate) mod tests {
    fn works() {
        1
    }
}
"""
        write(self.root, "src/store/ladybug.rs", base_source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        expected_hashes = item_hashes(base)
        self.assertEqual(
            set(expected_hashes),
            {"mod:store::ladybug::tests", "fn:store::ladybug::tests::works"},
        )

        candidates = [
            (
                "inline-empty-plus-root-fn",
                """/// Module docs.
#[cfg(test)]
pub(crate) mod tests {}

fn works() {
    1
}
""",
                None,
            ),
            (
                "external-empty-plus-root-fn",
                """/// Module docs.
#[cfg(test)]
pub(crate) mod tests;

fn works() {
    1
}
""",
                "",
            ),
            (
                "inline-empty-plus-unattributed-module-fn",
                """/// Module docs.
#[cfg(test)]
pub(crate) mod tests {}

mod other {
    fn works() {
        1
    }
}
""",
                None,
            ),
        ]
        for label, root_source, child_source in candidates:
            with self.subTest(candidate=label):
                write(self.root, "src/store/ladybug.rs", root_source)
                child_path = self.root / "src/store/ladybug/tests.rs"
                if child_source is None:
                    if child_path.exists():
                        child_path.unlink()
                else:
                    write(self.root, "src/store/ladybug/tests.rs", child_source)
                other_path = self.root / "src/store/ladybug/other.rs"
                if other_path.exists():
                    other_path.unlink()
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0)
                combined = (result.stdout + result.stderr).lower()
                self.assertIn("missing", combined)
                self.assertIn("unexpected", combined)

    def test_external_module_declaration_metadata_changes_detected(self) -> None:
        base_root_source = """/// Module docs.
#[cfg(test)]
pub(crate) mod tests;
"""
        child_source = """fn works() {
    1
}
"""
        write(self.root, "src/store/ladybug.rs", base_root_source)
        write(self.root, "src/store/ladybug/tests.rs", child_source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)

        root_variants = [
            base_root_source.replace("#[cfg(test)]\n", ""),
            base_root_source.replace(
                "#[cfg(test)]", '#[cfg(any(test, feature = "extra"))]'
            ),
            base_root_source.replace("/// Module docs.\n", ""),
            base_root_source.replace("pub(crate) mod tests", "mod tests"),
            base_root_source.replace(
                "#[cfg(test)]\n", "#[cfg(test)]\n#[allow(dead_code)]\n"
            ),
        ]
        for variant in root_variants:
            with self.subTest(variant=variant):
                write(self.root, "src/store/ladybug.rs", variant)
                write(self.root, "src/store/ladybug/tests.rs", child_source)
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0)
                combined = (result.stdout + result.stderr).lower()
                self.assertIn("changed", combined)

        write(self.root, "src/store/ladybug.rs", base_root_source)
        write(
            self.root,
            "src/store/ladybug/tests.rs",
            child_source.replace("    1", "    2"),
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())

        write(
            self.root,
            "src/store/ladybug.rs",
            base_root_source.replace("pub(crate) mod tests", "mod tests"),
        )
        write(
            self.root,
            "src/store/ladybug/tests.rs",
            child_source,
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())

    def test_inline_zero_descendant_module_extraction_and_metadata_mutation(self) -> None:
        inline_source = """/// Empty module docs.
#[cfg(test)]
mod empty {}
"""
        write(self.root, "src/store/ladybug.rs", inline_source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(keys(base), {"mod:store::ladybug::empty"})

        write(
            self.root,
            "src/store/ladybug.rs",
            """/// Empty module docs.
#[cfg(test)]
mod empty;
""",
        )
        write(self.root, "src/store/ladybug/empty.rs", "")
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        variants = [
            inline_source.replace("#[cfg(test)]\n", ""),
            inline_source.replace("#[cfg(test)]", '#[cfg(any(test, feature = "extra"))]'),
            inline_source.replace("/// Empty module docs.", "/// Changed docs."),
        ]
        for variant in variants:
            with self.subTest(variant=variant):
                write(self.root, "src/store/ladybug.rs", variant)
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("changed", (result.stdout + result.stderr).lower())

    def test_inline_module_cfg_attrs_visibility_and_body_mutations_detected(self) -> None:
        source = """/// Module docs.
#[cfg(test)]
pub(crate) mod tests {
    fn works() {
        1
    }
}
"""
        write(self.root, "src/store/ladybug.rs", source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        variants = [
            source.replace("#[cfg(test)]\n", ""),
            source.replace("#[cfg(test)]", '#[cfg(any(test, feature = "extra"))]'),
            source.replace("/// Module docs.\n", ""),
            source.replace("pub(crate) mod tests", "mod tests"),
            source.replace(
                "#[cfg(test)]\n", "#[cfg(test)]\n#[allow(dead_code)]\n"
            ),
            source.replace("fn works() {\n        1", "fn works() {\n        2"),
        ]
        for variant in variants:
            with self.subTest(variant=variant):
                write(self.root, "src/store/ladybug.rs", variant)
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("changed", (result.stdout + result.stderr).lower())

        write(
            self.root,
            "src/store/ladybug.rs",
            """/// Module docs.
#[cfg(test)]
pub(crate) mod tests;
""",
        )
        write(
            self.root,
            "src/store/ladybug/tests.rs",
            """    fn works() {
        1
    }
""",
        )
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        write(
            self.root,
            "src/store/ladybug/tests.rs",
            """    fn works() {
        2
    }
""",
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())

    def test_const_generic_function_and_type_headers_keep_body_boundaries(self) -> None:
        source = """struct Foo<const N: usize = { 1 }> {
    value: u8,
}

enum Choice<const N: usize = { 1 }> {
    One,
}

struct Wrap<const N: usize>;

fn make<const N: usize>() -> Foo<{ N }> {
    let x = 1;
    Foo { value: x }
}

fn nested<const N: usize>() -> Wrap<{ N }> {
    let y = 2;
    Wrap::<{ N }>
}
"""
        write(self.root, "src/store/ladybug.rs", source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        self.assertEqual(
            keys(base),
            {
                "struct:store::ladybug::Foo",
                "enum:store::ladybug::Choice",
                "struct:store::ladybug::Wrap",
                "fn:store::ladybug::make",
                "fn:store::ladybug::nested",
            },
        )
        variants = [
            source.replace("let x = 1;", "let x = 2;"),
            source.replace("Foo<{ N }>", "Foo<{ N + 1 }>"),
            source.replace("let y = 2;", "let y = 3;"),
            source.replace("value: u8,", "value: u16,"),
            source.replace("const N: usize = { 1 }> {\n    value", "const N: usize = { 2 }> {\n    value"),
            source.replace("const N: usize = { 1 }> {\n    One", "const N: usize = { 2 }> {\n    One"),
        ]
        for variant in variants:
            with self.subTest(variant=variant[:48]):
                write(self.root, "src/store/ladybug.rs", variant)
                result = verify(base, self.root)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("changed", (result.stdout + result.stderr).lower())

        write(self.root, "src/store/ladybug.rs", source)
        make_start = source.index("fn make")
        make_end = source.index("fn nested")
        write(
            self.root,
            "src/store/ladybug/helpers.rs",
            source[make_start:make_end],
        )
        write(
            self.root,
            "src/store/ladybug.rs",
            source[:make_start] + source[make_end:],
        )
        move_map = self.root / "move-map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::make": (
                            "fn:store::ladybug::helpers::make"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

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

    def test_semantic_inner_attr_blocks_descendant_move_to_production(self) -> None:
        base_source = (
            "struct S;\n"
            "trait T { fn choose() -> i32 { 1 } }\n"
            "impl T for S {}\n"
            "mod gated {\n"
            "    #![cfg(test)]\n"
            "    use super::S;\n"
            "    impl S { fn choose() -> i32 { 2 } }\n"
            "}\n"
        )
        write(self.root, "src/store/ladybug.rs", base_source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        head_source = (
            "struct S;\n"
            "trait T { fn choose() -> i32 { 1 } }\n"
            "impl T for S {}\n"
            "mod gated {\n"
            "    #![cfg(test)]\n"
            "    use super::S;\n"
            "}\n"
            "impl S { fn choose() -> i32 { 2 } }\n"
        )
        write(self.root, "src/store/ladybug.rs", head_source)
        move_map = self.root / "move-map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "impl:store::ladybug::gated::S::choose": (
                            "impl:store::ladybug::S::choose"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("impl:store::ladybug::gated::S::choose", combined)

    def test_semantic_inner_attr_blocks_external_child_move_to_production(self) -> None:
        shell = (
            "mod gated {\n"
            "    #![cfg(test)]\n"
            "    mod child;\n"
            "}\n"
        )
        write(self.root, "src/store/ladybug.rs", shell)
        write(
            self.root,
            "src/store/ladybug/gated/child.rs",
            "fn secret() -> i32 { 2 }\n",
        )
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        write(
            self.root,
            "src/store/ladybug.rs",
            shell + "fn secret() -> i32 { 2 }\n",
        )
        write(self.root, "src/store/ladybug/gated/child.rs", "")
        move_map = self.root / "move-map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::gated::child::secret": (
                            "fn:store::ladybug::secret"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, self.root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("fn:store::ladybug::gated::child::secret", combined)

    def test_semantic_inner_attr_variants_block_descendant_move(self) -> None:
        cases = [
            ("raw-cfg", "#![r#cfg(test)]"),
            ("cfg-attr", "#![cfg_attr(all(), cfg(test))]"),
            ("macro-use", "#![macro_use]"),
        ]
        for label, attr in cases:
            with self.subTest(attr=label):
                write(
                    self.root,
                    "src/store/ladybug.rs",
                    f"mod gated {{\n    {attr}\n    fn gated_only() -> i32 {{ 1 }}\n}}\n",
                )
                base = self.root / f"base-{label}.json"
                self.assertEqual(
                    inventory(self.root, base).returncode, 0, label
                )
                write(
                    self.root,
                    "src/store/ladybug.rs",
                    f"mod gated {{\n    {attr}\n}}\nfn gated_only() -> i32 {{ 1 }}\n",
                )
                move_map = self.root / f"map-{label}.json"
                move_map.write_text(
                    json.dumps(
                        {
                            "renames": {
                                "fn:store::ladybug::gated::gated_only": (
                                    "fn:store::ladybug::gated_only"
                                )
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                result = verify(base, self.root, "--move-map", str(move_map))
                self.assertNotEqual(
                    result.returncode, 0, result.stdout + result.stderr
                )
                combined = result.stdout + result.stderr
                self.assertIn("changed:", combined, label)
                self.assertIn("fn:store::ladybug::gated::gated_only", combined, label)

    def test_semantic_inner_attr_inline_to_external_extraction_passes(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            "mod gated {\n    #![cfg(test)]\n    fn helper() -> i32 { 1 }\n}\n",
        )
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        write(self.root, "src/store/ladybug.rs", "mod gated;\n")
        write(
            self.root,
            "src/store/ladybug/gated.rs",
            "#![cfg(test)]\nfn helper() -> i32 { 1 }\n",
        )
        result = verify(base, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_impl_macro_sensitive_order_uses_enclosing_module(self) -> None:
        root = self.root / "impl-order"
        write(
            root,
            "src/store/ladybug/a.rs",
            "macro_rules! pick { () => { 1 }; }\n",
        )
        write(
            root,
            "src/store/ladybug/b.rs",
            "macro_rules! pick { () => { 2 }; }\n",
        )
        base_source = (
            "#[macro_use] mod a;\n"
            "struct S;\n"
            "impl S { fn selected() -> i32 { pick!() } }\n"
            "#[macro_use] mod b;\n"
        )
        write(root, "src/store/ladybug.rs", base_source)
        base = self.root / "impl-order-base.json"
        self.assertEqual(
            inventory(root, base).returncode, 0, "inventory failed"
        )
        doc = json.loads(base.read_text(encoding="utf-8"))
        impl_item = next(
            item
            for item in doc["items"]
            if item["key"] == "impl:store::ladybug::S::selected"
        )
        self.assertEqual(impl_item.get("module"), "store::ladybug")
        result = verify(base, root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "struct S;\n"
            "#[macro_use] mod b;\n"
            "impl S { fn selected() -> i32 { pick!() } }\n",
        )
        result = verify(base, root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("order", combined)
        self.assertIn("impl:store::ladybug::S::selected", combined)
        self.assertIn("mod:store::ladybug::b", combined)

    def test_qualified_impl_ancestry_uses_enclosing_module(self) -> None:
        root = self.root / "qualified-impl-order"
        write(
            root,
            "src/store/ladybug/a.rs",
            "pub struct S;\nmacro_rules! pick { () => { 1 }; }\n",
        )
        write(
            root,
            "src/store/ladybug/b.rs",
            "macro_rules! pick { () => { 2 }; }\n",
        )
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "impl a::S { fn selected() -> i32 { pick!() } }\n"
            "#[macro_use] mod b;\n",
        )
        base = self.root / "qualified-impl-base.json"
        self.assertEqual(inventory(root, base).returncode, 0)
        doc = json.loads(base.read_text(encoding="utf-8"))
        impl_items = [
            item for item in doc["items"] if item["kind"] == "impl"
        ]
        self.assertEqual(len(impl_items), 1)
        self.assertEqual(impl_items[0].get("module"), "store::ladybug")
        self.assertIn("selected", impl_items[0]["key"])
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "impl a::S { fn selected() -> i32 { pick!() } }\n",
        )
        result = verify(base, root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("order", combined)
        self.assertIn("mod:store::ladybug::b", combined)

    def test_extern_block_macro_sensitive_order_changes_fail(self) -> None:
        root = self.root / "extern-order"
        write(
            root,
            "src/store/ladybug/a.rs",
            "macro_rules! pick { () => { fn sym_a(); }; }\n",
        )
        write(
            root,
            "src/store/ladybug/b.rs",
            "macro_rules! pick { () => { fn sym_b(); }; }\n",
        )
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            'extern "C" { pick!(); }\n'
            "#[macro_use] mod b;\n",
        )
        base = self.root / "extern-order-base.json"
        self.assertEqual(inventory(root, base).returncode, 0)
        result = verify(base, root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            'extern "C" { pick!(); }\n',
        )
        result = verify(base, root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("extern:store::ladybug::foreign#1", combined)
        self.assertIn("mod:store::ladybug::b", combined)

        macro_root = self.root / "extern-macro-rules-order"
        write(
            macro_root,
            "src/store/ladybug.rs",
            'extern "C" { pick!(); }\n'
            "macro_rules! pick { () => { fn sym_b(); }; }\n",
        )
        macro_base = self.root / "extern-macro-rules-base.json"
        self.assertEqual(inventory(macro_root, macro_base).returncode, 0)
        write(
            macro_root,
            "src/store/ladybug.rs",
            "macro_rules! pick { () => { fn sym_b(); }; }\n"
            'extern "C" { pick!(); }\n',
        )
        result = verify(macro_base, macro_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("extern:store::ladybug::foreign#1", combined)
        self.assertIn("macro_rules:store::ladybug::pick", combined)

        same_line_root = self.root / "extern-same-line-order"
        write(same_line_root, "src/store/ladybug/a.rs", "")
        write(same_line_root, "src/store/ladybug/b.rs", "")
        write(
            same_line_root,
            "src/store/ladybug.rs",
            '#[macro_use] mod a; extern "C" { pick!(); } #[macro_use] mod b;\n',
        )
        same_line_base = self.root / "extern-same-line-base.json"
        self.assertEqual(inventory(same_line_root, same_line_base).returncode, 0)
        write(
            same_line_root,
            "src/store/ladybug.rs",
            '#[macro_use] mod a; #[macro_use] mod b; extern "C" { pick!(); }\n',
        )
        result = verify(same_line_base, same_line_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("extern:store::ladybug::foreign#1", combined)
        self.assertIn("mod:store::ladybug::b", combined)

    def test_extern_block_macro_sensitive_order_with_delta_addition_and_renumbering(self) -> None:
        root = self.root / "extern-delta-order"
        write(
            root,
            "src/store/ladybug/a.rs",
            "macro_rules! pick { () => { fn sym_a(); }; }\n",
        )
        write(
            root,
            "src/store/ladybug/b.rs",
            "macro_rules! pick { () => { fn sym_b(); }; }\n",
        )
        write(root, "src/store/ladybug/ffi.rs", "fn keep() {}\n")
        base_source = (
            "mod ffi;\n"
            'extern "C" { fn f1(); }\n'
            "#[macro_use] mod a;\n"
            'extern "C" { pick!(); }\n'
            "#[macro_use] mod b;\n"
        )
        write(root, "src/store/ladybug.rs", base_source)
        base = self.root / "extern-delta-base.json"
        self.assertEqual(inventory(root, base).returncode, 0)

        move_map = self.root / "extern-move-map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "extern:store::ladybug::foreign#1": (
                            "extern:store::ladybug::ffi::foreign#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        write(
            root,
            "src/store/ladybug/ffi.rs",
            'fn keep() {}\nextern "C" { fn f1(); }\n',
        )
        write(
            root,
            "src/store/ladybug.rs",
            "mod ffi;\n"
            "#[macro_use] mod a;\n"
            'extern "C" { pick!(); }\n'
            "#[macro_use] mod b;\n",
        )
        result = verify(base, root, "--move-map", str(move_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            root,
            "src/store/ladybug.rs",
            "mod ffi;\n"
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            'extern "C" { pick!(); }\n',
        )
        result = verify(base, root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("extern:store::ladybug::foreign#2", combined)
        self.assertIn("mod:store::ladybug::b", combined)

        write(root, "src/store/ladybug/ffi.rs", "fn keep() {}\n")
        write(
            root,
            "src/store/ladybug.rs",
            base_source + 'extern "C" { fn f3(); }\n',
        )
        current = self.root / "extern-delta-current.json"
        self.assertEqual(inventory(root, current).returncode, 0)
        delta = self.root / "extern-delta.json"
        write_delta(
            delta,
            {
                "schema_version": 1,
                "additions": [
                    {
                        "key": "extern:store::ladybug::foreign#3",
                        "hash": item_hashes(current)["extern:store::ladybug::foreign#3"],
                    }
                ],
                "changes": [],
            },
        )
        result = verify(base, root, "--approved-delta", str(delta))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            root,
            "src/store/ladybug.rs",
            "mod ffi;\n"
            'extern "C" { fn f1(); }\n'
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            'extern "C" { pick!(); }\n'
            'extern "C" { fn f3(); }\n',
        )
        result = verify(base, root, "--approved-delta", str(delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("extern:store::ladybug::foreign#2", combined)
        self.assertIn("mod:store::ladybug::b", combined)

    def test_path_qualified_macro_call_ancestry_uses_enclosing_module(self) -> None:
        root = self.root / "macro-call-order"
        write(
            root,
            "src/store/ladybug/a.rs",
            "macro_rules! pick { () => { 1 }; }\n",
        )
        write(
            root,
            "src/store/ladybug/b.rs",
            "macro_rules! pick { () => { 2 }; }\n",
        )
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "tokio::task_local! { static T: i32; }\n"
            "#[macro_use] mod b;\n",
        )
        base = self.root / "macro-call-base.json"
        self.assertEqual(inventory(root, base).returncode, 0)
        doc = json.loads(base.read_text(encoding="utf-8"))
        macro_items = [
            item for item in doc["items"] if item["kind"] == "macro_call"
        ]
        self.assertEqual(len(macro_items), 1)
        self.assertEqual(macro_items[0].get("module"), "store::ladybug")
        macro_key = macro_items[0]["key"]
        write(
            root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "tokio::task_local! { static T: i32; }\n",
        )
        result = verify(base, root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("order", combined)
        self.assertIn(macro_key, combined)
        self.assertIn("mod:store::ladybug::b", combined)

    def test_byte_char_literal_suffix_and_lifetime_tokenization_prevent_hash_collisions(
        self,
    ) -> None:
        base_source = (
            "macro_rules! classify { (b $v:literal) => { 2 }; ($v:literal) => { 1 }; }\n"
            "fn selected() -> i32 { classify!(b'a') }\n"
        )
        root = self.root / "byte-char-literals"
        write(root, "src/store/ladybug.rs", base_source)
        base = self.root / "byte-char-base.json"
        self.assertEqual(inventory(root, base).returncode, 0)
        self.assertEqual(verify(base, root).returncode, 0)

        for label, before, after in [
            ("byte-char vs spaced b char", "classify!(b'a')", "classify!(b 'a')"),
            ("escaped quote", "classify!(b'\\'')", "classify!(b '\\'')"),
            ("escaped backslash", "classify!(b'\\\\')", "classify!(b '\\\\')"),
            ("escaped newline", "classify!(b'\\n')", "classify!(b '\\n')"),
            ("hex byte escape", "classify!(b'\\x41')", "classify!(b '\\x41')"),
            ("string suffix", 'classify!("a"suf)', 'classify!("a" suf)'),
            ("raw string suffix", 'classify!(r#"a"#suf)', 'classify!(r#"a"# suf)'),
            ("char suffix", "classify!('a'suf)", "classify!('a' suf)"),
            ("byte-char suffix", "classify!(b'a'suf)", "classify!(b'a' suf)"),
            ("lifetime spacing", "classify!('a)", "classify!(' a)"),
        ]:
            case_root = self.root / f"lit-{label.replace(' ', '-')}"
            write(
                case_root,
                "src/store/ladybug.rs",
                f"fn selected() -> i32 {{ {before} }}\n",
            )
            case_base = self.root / f"lit-{label.replace(' ', '-')}-base.json"
            self.assertEqual(inventory(case_root, case_base).returncode, 0, label)
            write(
                case_root,
                "src/store/ladybug.rs",
                f"fn selected() -> i32 {{ {after} }}\n",
            )
            result = verify(case_base, case_root)
            self.assertNotEqual(
                result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
            )
            combined = result.stdout + result.stderr
            self.assertIn("changed:", combined, label)
            self.assertIn("fn:store::ladybug::selected", combined, label)

        impl_root = self.root / "lifetime-ws-control"
        write(
            impl_root,
            "src/store/ladybug.rs",
            "struct Foo<'a>(&'a str);\nimpl<'a> Foo<'a> { fn f(&self) {} }\n",
        )
        impl_base = self.root / "lifetime-ws-base.json"
        self.assertEqual(inventory(impl_root, impl_base).returncode, 0)
        write(
            impl_root,
            "src/store/ladybug.rs",
            "struct Foo<'a>( &'a str );\nimpl<'a>  Foo<'a>  { fn f( &self ) {} }\n",
        )
        result = verify(impl_base, impl_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        for idx, (label, literal) in enumerate(
            [
                ("bare \\u", r"b'\u'"),
                ("invalid escape \\q", r"b'\q'"),
                ("escaped newline", "b'\\\n'"),
                ("physical tab", "b'\t'"),
                ("unicode escape in byte-char", r"b'\u{41}'"),
                ("non-ASCII byte-char", "b'é'"),
                ("empty byte-char", "b''"),
                ("unterminated byte-char", "b'a"),
            ]
        ):
            bad_root = self.root / f"malformed-byte-char-{idx}"
            write(bad_root, "src/store/ladybug.rs", f"fn f() {{ let _ = {literal}; }}\n")
            bad_out = self.root / f"malformed-byte-char-{idx}.json"
            result = inventory(bad_root, bad_out)
            self.assertNotEqual(
                result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
            )
            self.assertIn(
                "malformed byte literal",
                (result.stdout + result.stderr).lower(),
                label,
            )

    def test_macro_call_macro_sensitive_order_changes_fail(self) -> None:
        root = self.root / "macro-call-swap"
        write(
            root,
            "src/store/ladybug.rs",
            "macro_rules! items { ($($it:item)*) => { $($it)* }; }\n"
            "items! { macro_rules! selected { () => { 1 }; } }\n"
            "fn answer() -> i32 { selected!() }\n"
            "items! { macro_rules! selected { () => { 2 }; } }\n",
        )
        base = self.root / "macro-call-swap-base.json"
        self.assertEqual(inventory(root, base).returncode, 0)
        self.assertEqual(verify(base, root).returncode, 0)

        write(
            root,
            "src/store/ladybug.rs",
            "macro_rules! items { ($($it:item)*) => { $($it)* }; }\n"
            "items! { macro_rules! selected { () => { 2 }; } }\n"
            "fn answer() -> i32 { selected!() }\n"
            "items! { macro_rules! selected { () => { 1 }; } }\n",
        )
        result = verify(base, root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("fn:store::ladybug::answer", combined)

        single_root = self.root / "single-macro-call-order"
        write(
            single_root,
            "src/store/ladybug.rs",
            "some_crate::define_selected!();\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        single_base = self.root / "single-macro-call-base.json"
        self.assertEqual(inventory(single_root, single_base).returncode, 0)
        write(
            single_root,
            "src/store/ladybug.rs",
            "fn answer() -> i32 { selected!() }\n"
            "some_crate::define_selected!();\n",
        )
        result = verify(single_base, single_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)

        renum_root = self.root / "macro-call-renumber"
        write(renum_root, "src/store/ladybug/sub.rs", "fn keep() {}\n")
        write(
            renum_root,
            "src/store/ladybug.rs",
            "fn answer() -> i32 { selected!() }\n"
            "items! { macro_rules! selected { () => { 2 }; } }\n"
            "mod sub;\n"
            "items! { fn helper(); }\n",
        )
        renum_base = self.root / "macro-call-renum-base.json"
        self.assertEqual(inventory(renum_root, renum_base).returncode, 0)
        base_doc = json.loads(renum_base.read_text(encoding="utf-8"))
        helper_key = next(
            item["key"]
            for item in base_doc["items"]
            if item["kind"] == "macro_call" and "helper" in item["key"]
        )
        write(
            renum_root,
            "src/store/ladybug/sub.rs",
            "fn keep() {}\nitems! { fn helper(); }\n",
        )
        write(
            renum_root,
            "src/store/ladybug.rs",
            "fn answer() -> i32 { selected!() }\n"
            "items! { macro_rules! selected { () => { 2 }; } }\n"
            "mod sub;\n",
        )
        move_map = self.root / "macro-call-move-map.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        helper_key: "macro_call:store::ladybug::sub::items!"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(renum_base, renum_root, "--move-map", str(move_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            renum_root,
            "src/store/ladybug.rs",
            "items! { macro_rules! selected { () => { 2 }; } }\n"
            "fn answer() -> i32 { selected!() }\n"
            "mod sub;\n",
        )
        result = verify(renum_base, renum_root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)

    def test_trailing_dot_float_and_unicode_char_tokenization(self) -> None:
        for label, before, after in [
            ("trailing-dot float vs spaced dot", "pick!(1.)", "pick!(1 .)"),
            ("underscore trailing-dot float", "pick!(1_000.)", "pick!(1_000 .)"),
        ]:
            case_root = self.root / label.replace(" ", "-")
            write(
                case_root,
                "src/store/ladybug.rs",
                "macro_rules! pick { ($v:literal) => { 1 }; ($v:literal .) => { 2 }; }\n"
                f"fn selected() -> i32 {{ {before} }}\n",
            )
            case_base = self.root / f"{label.replace(' ', '-')}.json"
            self.assertEqual(inventory(case_root, case_base).returncode, 0, label)
            write(
                case_root,
                "src/store/ladybug.rs",
                "macro_rules! pick { ($v:literal) => { 1 }; ($v:literal .) => { 2 }; }\n"
                f"fn selected() -> i32 {{ {after} }}\n",
            )
            result = verify(case_base, case_root)
            self.assertNotEqual(
                result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
            )
            combined = result.stdout + result.stderr
            self.assertIn("changed:", combined, label)
            self.assertIn("fn:store::ladybug::selected", combined, label)

        import importlib.util

        spec = importlib.util.spec_from_file_location(
            "verify_store_split_mod", REPO_ROOT / "scripts/verify-store-split.py"
        )
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        for src, expected in [
            ("1.", ["1."]),
            ("1_.", ["1_."]),
            ("1..2", ["1", "..", "2"]),
            ("1..=2", ["1", "..=", "2"]),
            ("1.abs()", ["1", ".", "abs", "(", ")"]),
            ("1.f32", ["1", ".", "f32"]),
            ("1.e5", ["1", ".", "e5"]),
            ("1._0", ["1", ".", "_0"]),
            ("1.5", ["1.5"]),
            ("1.5e-3_f64", ["1.5e-3_f64"]),
            ("0x1.abs()", ["0x1", ".", "abs", "(", ")"]),
        ]:
            toks = [tok.text for tok in mod.tokenize(src)]
            self.assertEqual(toks, expected, src)

        for valid_char in (r"'\u{10FFFF}'", r"'\u{0_1}'"):
            toks = mod.tokenize(valid_char)
            self.assertEqual(len(toks), 1, valid_char)
            self.assertEqual(toks[0].kind, "char", valid_char)
        for invalid_char in (r"'\u{110000}'", r"'\u{D800}'", "'\t'"):
            toks = mod.tokenize(invalid_char)
            self.assertFalse(
                len(toks) == 1 and toks[0].kind == "char",
                f"{invalid_char!r} must not tokenize as char: {toks}",
            )

    def test_cross_module_move_preserves_inherited_macro_scope(self) -> None:
        a_src = "macro_rules! selected { () => { 1 }; }\n"
        b_src = "macro_rules! selected { () => { 2 }; }\n"

        # Codex 9.2 exact repro: moving fn answer into child declared between a and b.
        repro_root = self.root / "macro-scope-repro"
        write(repro_root, "src/store/ladybug/a.rs", a_src)
        write(repro_root, "src/store/ladybug/b.rs", b_src)
        write(repro_root, "src/store/ladybug/child.rs", "")
        write(
            repro_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "mod child;\n"
            "#[macro_use] mod b;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        repro_base = self.root / "macro-scope-repro.json"
        self.assertEqual(inventory(repro_root, repro_base).returncode, 0)
        write(
            repro_root,
            "src/store/ladybug/child.rs",
            "fn answer() -> i32 { selected!() }\n",
        )
        write(
            repro_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\nmod child;\n#[macro_use] mod b;\n",
        )
        move_map = self.root / "macro-scope-move.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::answer": "fn:store::ladybug::child::answer"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(repro_base, repro_root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("inherited macro scope", combined)
        self.assertIn("fn:store::ladybug::answer", combined)
        self.assertIn("mod:store::ladybug::b", combined)

        # Valid cross-module move control: child declared after both a and b.
        ok_root = self.root / "macro-scope-ok"
        write(ok_root, "src/store/ladybug/a.rs", a_src)
        write(ok_root, "src/store/ladybug/b.rs", b_src)
        write(ok_root, "src/store/ladybug/child.rs", "")
        write(
            ok_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "mod child;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        ok_base = self.root / "macro-scope-ok.json"
        self.assertEqual(inventory(ok_root, ok_base).returncode, 0)
        write(
            ok_root,
            "src/store/ladybug/child.rs",
            "fn answer() -> i32 { selected!() }\n",
        )
        write(
            ok_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n#[macro_use] mod b;\nmod child;\n",
        )
        result = verify(ok_base, ok_root, "--move-map", str(move_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # Child-local macro shadowing before moved fn must fail.
        shadow_root = self.root / "macro-scope-shadow"
        write(shadow_root, "src/store/ladybug/a.rs", a_src)
        write(shadow_root, "src/store/ladybug/b.rs", b_src)
        write(
            shadow_root,
            "src/store/ladybug/child.rs",
            "macro_rules! selected { () => { 3 }; }\n",
        )
        write(
            shadow_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "mod child;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        shadow_base = self.root / "macro-scope-shadow.json"
        self.assertEqual(inventory(shadow_root, shadow_base).returncode, 0)
        write(
            shadow_root,
            "src/store/ladybug/child.rs",
            "macro_rules! selected { () => { 3 }; }\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        write(
            shadow_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n#[macro_use] mod b;\nmod child;\n",
        )
        result = verify(shadow_base, shadow_root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # Reverse upward move from child (between a and b) to root below b must fail.
        up_root = self.root / "macro-scope-up"
        write(up_root, "src/store/ladybug/a.rs", a_src)
        write(up_root, "src/store/ladybug/b.rs", b_src)
        write(
            up_root,
            "src/store/ladybug/child.rs",
            "fn answer() -> i32 { selected!() }\n",
        )
        write(
            up_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\nmod child;\n#[macro_use] mod b;\n",
        )
        up_base = self.root / "macro-scope-up.json"
        self.assertEqual(inventory(up_root, up_base).returncode, 0)
        write(up_root, "src/store/ladybug/child.rs", "")
        write(
            up_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "mod child;\n"
            "#[macro_use] mod b;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        up_map = self.root / "macro-scope-up-map.json"
        up_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::child::answer": "fn:store::ladybug::answer"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(up_base, up_root, "--move-map", str(up_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # Nested parent::child move where parent is declared between a and b must fail.
        nest_root = self.root / "macro-scope-nested"
        write(nest_root, "src/store/ladybug/a.rs", a_src)
        write(nest_root, "src/store/ladybug/b.rs", b_src)
        write(nest_root, "src/store/ladybug/parent.rs", "mod child;\n")
        write(nest_root, "src/store/ladybug/parent/child.rs", "")
        write(
            nest_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "mod parent;\n"
            "#[macro_use] mod b;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        nest_base = self.root / "macro-scope-nested.json"
        self.assertEqual(inventory(nest_root, nest_base).returncode, 0)
        write(
            nest_root,
            "src/store/ladybug/parent/child.rs",
            "fn answer() -> i32 { selected!() }\n",
        )
        write(
            nest_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\nmod parent;\n#[macro_use] mod b;\n",
        )
        nest_map = self.root / "macro-scope-nested-map.json"
        nest_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::answer": (
                            "fn:store::ladybug::parent::child::answer"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(nest_base, nest_root, "--move-map", str(nest_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # Moving macro_rules! selected into child while leaving fn answer in root must fail.
        prod_root = self.root / "macro-scope-producer"
        write(prod_root, "src/store/ladybug/child.rs", "")
        write(
            prod_root,
            "src/store/ladybug.rs",
            "mod child;\n"
            "macro_rules! selected { () => { 1 }; }\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        prod_base = self.root / "macro-scope-producer.json"
        self.assertEqual(inventory(prod_root, prod_base).returncode, 0)
        write(
            prod_root,
            "src/store/ladybug/child.rs",
            "macro_rules! selected { () => { 1 }; }\n",
        )
        write(
            prod_root,
            "src/store/ladybug.rs",
            "mod child;\nfn answer() -> i32 { selected!() }\n",
        )
        prod_map = self.root / "macro-scope-producer-map.json"
        prod_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "macro_rules:store::ladybug::selected": (
                            "macro_rules:store::ladybug::child::selected"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(prod_base, prod_root, "--move-map", str(prod_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # Moving fn answer into an undeclared orphan file in a macro-bearing tree must fail closed.
        orphan_root = self.root / "macro-scope-orphan"
        write(orphan_root, "src/store/ladybug/a.rs", a_src)
        write(
            orphan_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\nfn answer() -> i32 { selected!() }\n",
        )
        orphan_base = self.root / "macro-scope-orphan.json"
        self.assertEqual(inventory(orphan_root, orphan_base).returncode, 0)
        write(
            orphan_root,
            "src/store/ladybug/orphan.rs",
            "fn answer() -> i32 { selected!() }\n",
        )
        write(orphan_root, "src/store/ladybug.rs", "#[macro_use] mod a;\n")
        orphan_map = self.root / "macro-scope-orphan-map.json"
        orphan_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::answer": "fn:store::ladybug::orphan::answer"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(orphan_base, orphan_root, "--move-map", str(orphan_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(
            "missing enclosing module declaration", result.stdout + result.stderr
        )

    def test_cross_module_move_enforces_imported_binding_scope(self) -> None:
        # 1. Exact Codex Review 14.1 repro: origin imports one::selected, dest imports two::selected.
        repro_root = self.root / "use-scope-repro"
        write(
            repro_root,
            "src/store/ladybug.rs",
            "mod one;\nmod two;\nmod origin;\nmod dest;\n",
        )
        write(
            repro_root,
            "src/store/ladybug/one.rs",
            "pub macro_rules! selected { () => { 1 }; }\n",
        )
        write(
            repro_root,
            "src/store/ladybug/two.rs",
            "pub macro_rules! selected { () => { 2 }; }\n",
        )
        write(
            repro_root,
            "src/store/ladybug/origin.rs",
            "use super::one::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        write(
            repro_root,
            "src/store/ladybug/dest.rs",
            "use super::two::selected;\n",
        )
        repro_base = self.root / "use-scope-repro.json"
        self.assertEqual(inventory(repro_root, repro_base).returncode, 0)
        write(
            repro_root,
            "src/store/ladybug/origin.rs",
            "use super::one::selected;\n",
        )
        write(
            repro_root,
            "src/store/ladybug/dest.rs",
            "use super::two::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        move_map = self.root / "use-scope-move.json"
        move_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::origin::answer": (
                            "fn:store::ladybug::dest::answer"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(repro_base, repro_root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("inherited macro scope", combined)
        self.assertIn("module use bindings differ", combined)

        # 2. Legacy manifest without module / macro_boundary still rejects Codex 14.1 repro.
        legacy_doc = json.loads(repro_base.read_text(encoding="utf-8"))
        for entry in legacy_doc["items"]:
            entry.pop("module", None)
            entry.pop("macro_boundary", None)
        legacy_base = self.root / "use-scope-repro-legacy.json"
        legacy_base.write_text(json.dumps(legacy_doc), encoding="utf-8")
        result = verify(legacy_base, repro_root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("inherited macro scope", combined)
        self.assertIn("module use bindings differ", combined)

        # 3. use placed AFTER answer() in destination still fails (module-wide binding).
        write(
            repro_root,
            "src/store/ladybug/dest.rs",
            "pub(crate) fn answer() -> i32 { selected!() }\nuse super::two::selected;\n",
        )
        result = verify(repro_base, repro_root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("module use bindings differ", result.stdout + result.stderr)

        # 4. origin has use, dest is empty.
        orig_use_root = self.root / "use-scope-origin-only"
        write(orig_use_root, "src/store/ladybug.rs", "mod one;\nmod origin;\nmod dest;\n")
        write(orig_use_root, "src/store/ladybug/one.rs", "pub macro_rules! selected { () => { 1 }; }\n")
        write(
            orig_use_root,
            "src/store/ladybug/origin.rs",
            "use super::one::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        write(orig_use_root, "src/store/ladybug/dest.rs", "")
        orig_use_base = self.root / "use-scope-origin-only.json"
        self.assertEqual(inventory(orig_use_root, orig_use_base).returncode, 0)
        write(orig_use_root, "src/store/ladybug/origin.rs", "use super::one::selected;\n")
        write(
            orig_use_root,
            "src/store/ladybug/dest.rs",
            "pub(crate) fn answer() -> i32 { selected!() }\n",
        )
        result = verify(orig_use_base, orig_use_root, "--move-map", str(move_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("module use bindings differ", result.stdout + result.stderr)

        # 5. origin is empty, dest has explicit use or glob use.
        for label, dest_use in [
            ("explicit", "use super::two::selected;\n"),
            ("glob", "use super::two::*;\n"),
        ]:
            with self.subTest(dest_use=label):
                dest_use_root = self.root / f"use-scope-dest-{label}"
                write(dest_use_root, "src/store/ladybug.rs", "mod two;\nmod origin;\nmod dest;\n")
                write(dest_use_root, "src/store/ladybug/two.rs", "pub macro_rules! selected { () => { 2 }; }\n")
                write(
                    dest_use_root,
                    "src/store/ladybug/origin.rs",
                    "pub(crate) fn answer() -> i32 { selected!() }\n",
                )
                write(dest_use_root, "src/store/ladybug/dest.rs", dest_use)
                dest_use_base = self.root / f"use-scope-dest-{label}.json"
                self.assertEqual(inventory(dest_use_root, dest_use_base).returncode, 0)
                write(dest_use_root, "src/store/ladybug/origin.rs", "")
                write(
                    dest_use_root,
                    "src/store/ladybug/dest.rs",
                    dest_use + "pub(crate) fn answer() -> i32 { selected!() }\n",
                )
                result = verify(dest_use_base, dest_use_root, "--move-map", str(move_map))
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("module use bindings differ", result.stdout + result.stderr)

        # 6. Identical `use super::selected;` under different parent modules fails
        #    both when moving fn alone and when moving use + fn together.
        parent_root = self.root / "use-scope-diff-parent"
        write(parent_root, "src/store/ladybug.rs", "mod sub_a;\nmod sub_b;\n")
        write(parent_root, "src/store/ladybug/sub_a.rs", "mod inner;\n")
        write(parent_root, "src/store/ladybug/sub_b.rs", "mod inner;\n")
        write(
            parent_root,
            "src/store/ladybug/sub_a/inner.rs",
            "use super::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        write(
            parent_root,
            "src/store/ladybug/sub_b/inner.rs",
            "use super::selected;\n",
        )
        parent_base = self.root / "use-scope-diff-parent.json"
        self.assertEqual(inventory(parent_root, parent_base).returncode, 0)
        write(
            parent_root,
            "src/store/ladybug/sub_a/inner.rs",
            "use super::selected;\n",
        )
        write(
            parent_root,
            "src/store/ladybug/sub_b/inner.rs",
            "use super::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        fn_only_map = self.root / "use-scope-diff-parent-fn.json"
        fn_only_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::sub_a::inner::answer": (
                            "fn:store::ladybug::sub_b::inner::answer"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(parent_base, parent_root, "--move-map", str(fn_only_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        write(parent_root, "src/store/ladybug/sub_a/inner.rs", "")
        both_map = self.root / "use-scope-diff-parent-both.json"
        both_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::sub_a::inner::import#1": (
                            "use:store::ladybug::sub_b::inner::import#1"
                        ),
                        "fn:store::ladybug::sub_a::inner::answer": (
                            "fn:store::ladybug::sub_b::inner::answer"
                        ),
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(parent_base, parent_root, "--move-map", str(both_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("changed parent module", result.stdout + result.stderr)

        # 7. Pure same-parent sibling rename moving BOTH use + fn passes.
        sib_root = self.root / "use-scope-sibling-ok"
        write(sib_root, "src/store/ladybug.rs", "mod one;\nmod origin;\nmod dest;\n")
        write(sib_root, "src/store/ladybug/one.rs", "pub macro_rules! selected { () => { 1 }; }\n")
        write(
            sib_root,
            "src/store/ladybug/origin.rs",
            "use super::one::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        write(sib_root, "src/store/ladybug/dest.rs", "")
        sib_base = self.root / "use-scope-sibling-ok.json"
        self.assertEqual(inventory(sib_root, sib_base).returncode, 0)
        write(sib_root, "src/store/ladybug/origin.rs", "")
        write(
            sib_root,
            "src/store/ladybug/dest.rs",
            "use super::one::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        sib_map = self.root / "use-scope-sibling-ok-map.json"
        sib_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::origin::import#1": (
                            "use:store::ladybug::dest::import#1"
                        ),
                        "fn:store::ladybug::origin::answer": (
                            "fn:store::ladybug::dest::answer"
                        ),
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(sib_base, sib_root, "--move-map", str(sib_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # 8. Sibling move of use sub::selected + fn answer while mod sub stays behind fails.
        sub_root = self.root / "use-scope-child-mod-left"
        write(sub_root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
        write(
            sub_root,
            "src/store/ladybug/origin.rs",
            "mod sub;\nuse sub::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        write(sub_root, "src/store/ladybug/origin/sub.rs", "pub macro_rules! selected { () => { 1 }; }\n")
        write(sub_root, "src/store/ladybug/dest.rs", "mod sub;\n")
        write(sub_root, "src/store/ladybug/dest/sub.rs", "pub macro_rules! selected { () => { 2 }; }\n")
        sub_base = self.root / "use-scope-child-mod-left.json"
        self.assertEqual(inventory(sub_root, sub_base).returncode, 0)
        write(sub_root, "src/store/ladybug/origin.rs", "mod sub;\n")
        write(
            sub_root,
            "src/store/ladybug/dest.rs",
            "mod sub;\nuse sub::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
        )
        result = verify(sub_base, sub_root, "--move-map", str(sib_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("module context changed", result.stdout + result.stderr)

        # 9. Moving a `use` reexport into a dest module with a different `use` fails.
        reexp_root = self.root / "use-scope-reexport-dest"
        write(reexp_root, "src/store/ladybug.rs", "mod one;\nmod two;\nmod origin;\nmod dest;\n")
        write(reexp_root, "src/store/ladybug/one.rs", "pub macro_rules! selected { () => { 1 }; }\n")
        write(reexp_root, "src/store/ladybug/two.rs", "pub macro_rules! selected { () => { 2 }; }\n")
        write(
            reexp_root,
            "src/store/ladybug/origin.rs",
            "use super::one::selected;\npub(crate) use selected as chosen;\n",
        )
        write(reexp_root, "src/store/ladybug/dest.rs", "use super::two::selected;\n")
        reexp_base = self.root / "use-scope-reexport-dest.json"
        self.assertEqual(inventory(reexp_root, reexp_base).returncode, 0)
        write(reexp_root, "src/store/ladybug/origin.rs", "use super::one::selected;\n")
        write(
            reexp_root,
            "src/store/ladybug/dest.rs",
            "use super::two::selected;\npub(crate) use selected as chosen;\n",
        )
        reexp_map = self.root / "use-scope-reexport-dest-map.json"
        reexp_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::origin::import#2": (
                            "use:store::ladybug::dest::import#2"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(reexp_base, reexp_root, "--move-map", str(reexp_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("module use bindings differ", result.stdout + result.stderr)

        # 10. Moving a `use` reexport out of a macro-bearing origin with unmapped `use` into empty dest fails.
        reexp_macro_root = self.root / "use-scope-reexport-macro-origin"
        write(
            reexp_macro_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod fallback;\nmod one;\nmod origin;\nmod dest;\n",
        )
        write(reexp_macro_root, "src/store/ladybug/fallback.rs", "macro_rules! selected { () => { 0 }; }\n")
        write(reexp_macro_root, "src/store/ladybug/one.rs", "pub macro_rules! selected { () => { 1 }; }\n")
        write(
            reexp_macro_root,
            "src/store/ladybug/origin.rs",
            "use super::one::selected;\npub(crate) use selected as chosen;\n",
        )
        write(reexp_macro_root, "src/store/ladybug/dest.rs", "")
        reexp_macro_base = self.root / "use-scope-reexport-macro-origin.json"
        self.assertEqual(inventory(reexp_macro_root, reexp_macro_base).returncode, 0)
        write(reexp_macro_root, "src/store/ladybug/origin.rs", "use super::one::selected;\n")
        write(reexp_macro_root, "src/store/ladybug/dest.rs", "pub(crate) use selected as chosen;\n")
        reexp_macro_map = self.root / "use-scope-reexport-macro-origin-map.json"
        reexp_macro_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::origin::import#2": (
                            "use:store::ladybug::dest::import#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(reexp_macro_base, reexp_macro_root, "--move-map", str(reexp_macro_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("module use bindings differ", result.stdout + result.stderr)

        # 11. Ancestor-module use bindings differ when moving fn with zero local uses (Mistral P1 #1).
        anc_root = self.root / "use-scope-ancestor-fn"
        write(
            anc_root,
            "src/store/ladybug.rs",
            "mod sub_a;\nmod sub_b;\nmod one;\nmod two;\n",
        )
        write(anc_root, "src/store/ladybug/one.rs", "pub macro_rules! selected { () => { 1 }; }\n")
        write(anc_root, "src/store/ladybug/two.rs", "pub macro_rules! selected { () => { 2 }; }\n")
        write(
            anc_root,
            "src/store/ladybug/sub_a.rs",
            "pub(crate) use super::one::selected;\nmod inner;\n",
        )
        write(
            anc_root,
            "src/store/ladybug/sub_b.rs",
            "pub(crate) use super::two::selected;\nmod inner;\n",
        )
        write(
            anc_root,
            "src/store/ladybug/sub_a/inner.rs",
            "pub(crate) fn answer() -> i32 { super::selected!() }\n",
        )
        write(anc_root, "src/store/ladybug/sub_b/inner.rs", "")
        anc_base = self.root / "use-scope-ancestor-fn.json"
        self.assertEqual(inventory(anc_root, anc_base).returncode, 0)
        write(anc_root, "src/store/ladybug/sub_a/inner.rs", "")
        write(
            anc_root,
            "src/store/ladybug/sub_b/inner.rs",
            "pub(crate) fn answer() -> i32 { super::selected!() }\n",
        )
        result = verify(anc_base, anc_root, "--move-map", str(fn_only_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("module use bindings differ", result.stdout + result.stderr)

        # 12. Moving a use reexport out of origin leaves its supporting import behind
        #     even when has_macro_scope is False (Mistral P1 #2).
        for label, reexp_stmt, support_stmt in [
            ("pub-reexport", "pub(crate) use selected as chosen;\n", "use super::one::selected;\n"),
            ("private-single-seg", "use selected as chosen;\n", "use super::one::selected;\n"),
            ("root-supported", "use one::selected;\n", "use super::one;\n"),
        ]:
            with self.subTest(supporting_import=label):
                sup_root = self.root / f"use-scope-sup-{label}"
                write(
                    sup_root,
                    "src/store/ladybug.rs",
                    "mod origin;\nmod dest;\nmod one;\n",
                )
                write(sup_root, "src/store/ladybug/one.rs", "pub macro_rules! selected { () => { 1 }; }\n")
                write(
                    sup_root,
                    "src/store/ladybug/origin.rs",
                    support_stmt + reexp_stmt,
                )
                write(sup_root, "src/store/ladybug/dest.rs", "")
                sup_base = self.root / f"use-scope-sup-{label}.json"
                self.assertEqual(inventory(sup_root, sup_base).returncode, 0, label)
                write(sup_root, "src/store/ladybug/origin.rs", support_stmt)
                write(sup_root, "src/store/ladybug/dest.rs", reexp_stmt)
                sup_map = self.root / f"use-scope-sup-{label}-map.json"
                sup_map.write_text(
                    json.dumps(
                        {
                            "renames": {
                                "use:store::ladybug::origin::import#2": (
                                    "use:store::ladybug::dest::import#1"
                                )
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                result = verify(sup_base, sup_root, "--move-map", str(sup_map))
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "module use bindings differ",
                    result.stdout + result.stderr,
                    label,
                )

        # 13. Moving a sole `use super::selected;` across parents fails whether
        #     sub_a::inner is left empty or holds a dependent fn (Mistral P1 #3, SubQ P3-2).
        for label, origin_extra in [
            ("empty-origin", ""),
            ("dependent-fn", "pub(crate) fn answer() -> i32 { selected!() }\n"),
        ]:
            with self.subTest(sole_super_use=label):
                sole_root = self.root / f"use-scope-sole-{label}"
                write(
                    sole_root,
                    "src/store/ladybug.rs",
                    "mod sub_a;\nmod sub_b;\nmod one;\nmod two;\n",
                )
                write(sole_root, "src/store/ladybug/one.rs", "pub macro_rules! selected { () => { 1 }; }\n")
                write(sole_root, "src/store/ladybug/two.rs", "pub macro_rules! selected { () => { 2 }; }\n")
                write(sole_root, "src/store/ladybug/sub_a.rs", "pub(crate) use super::one::selected;\nmod inner;\n")
                write(sole_root, "src/store/ladybug/sub_b.rs", "pub(crate) use super::two::selected;\nmod inner;\n")
                write(
                    sole_root,
                    "src/store/ladybug/sub_a/inner.rs",
                    "use super::selected;\n" + origin_extra,
                )
                write(sole_root, "src/store/ladybug/sub_b/inner.rs", "")
                sole_base = self.root / f"use-scope-sole-{label}.json"
                self.assertEqual(inventory(sole_root, sole_base).returncode, 0, label)
                write(sole_root, "src/store/ladybug/sub_a/inner.rs", origin_extra)
                write(sole_root, "src/store/ladybug/sub_b/inner.rs", "use super::selected;\n")
                sole_map = self.root / f"use-scope-sole-{label}-map.json"
                sole_map.write_text(
                    json.dumps(
                        {
                            "renames": {
                                "use:store::ladybug::sub_a::inner::import#1": (
                                    "use:store::ladybug::sub_b::inner::import#1"
                                )
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                result = verify(sole_base, sole_root, "--move-map", str(sole_map))
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "inherited macro scope",
                    result.stdout + result.stderr,
                    label,
                )

        # 14. Moving a non-relative `use` out of origin with dependent fn, into dest with
        #     referencing fn, or moving `as _` underscore alias fails.
        dep_cases = [
            (
                "removed-ref-in-origin",
                "use crate::one::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
                "",
                "pub(crate) fn answer() -> i32 { selected!() }\n",
                "use crate::one::selected;\n",
                "removed binding referenced",
            ),
            (
                "introduced-ref-in-dest",
                "use crate::two::selected;\n",
                "pub(crate) fn answer() -> i32 { selected!() }\n",
                "",
                "use crate::two::selected;\npub(crate) fn answer() -> i32 { selected!() }\n",
                "introduced binding referenced",
            ),
            (
                "underscore-alias",
                "use crate::one::MyTrait as _;\npub(crate) fn answer() {}\n",
                "",
                "pub(crate) fn answer() {}\n",
                "use crate::one::MyTrait as _;\n",
                "removed binding referenced",
            ),
        ]
        for label, o_before, d_before, o_after, d_after, expected_msg in dep_cases:
            with self.subTest(dep_use=label):
                dep_root = self.root / f"use-scope-dep-{label}"
                write(dep_root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
                write(dep_root, "src/store/ladybug/origin.rs", o_before)
                write(dep_root, "src/store/ladybug/dest.rs", d_before)
                dep_base = self.root / f"use-scope-dep-{label}.json"
                self.assertEqual(inventory(dep_root, dep_base).returncode, 0, label)
                write(dep_root, "src/store/ladybug/origin.rs", o_after)
                write(dep_root, "src/store/ladybug/dest.rs", d_after)
                dep_map = self.root / f"use-scope-dep-{label}-map.json"
                dep_map.write_text(
                    json.dumps(
                        {
                            "renames": {
                                "use:store::ladybug::origin::import#1": (
                                    "use:store::ladybug::dest::import#1"
                                )
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                result = verify(dep_base, dep_root, "--move-map", str(dep_map))
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(expected_msg, result.stdout + result.stderr, label)

        # 15. Renamed origin still catches left-behind supporting imports and
        #     dependent items remaining in the renamed origin (Mistral R2 P1 #1).
        for label, extra_fn, expected_msg in [
            ("support-only", "", "module use bindings differ"),
            (
                "support-and-dependent-fn",
                "pub(crate) fn answer() -> i32 { Selected!() }\n",
                "removed binding referenced in store::ladybug::origin_renamed",
            ),
        ]:
            with self.subTest(renamed_origin=label):
                ren_root = self.root / f"use-scope-ren-orig-{label}"
                write(ren_root, "src/store/ladybug.rs", "mod one;\nmod two;\nmod origin;\nmod dest;\n")
                write(ren_root, "src/store/ladybug/one.rs", "pub macro_rules! Selected { () => { 1 }; }\n")
                write(ren_root, "src/store/ladybug/two.rs", "pub macro_rules! Selected { () => { 2 }; }\n")
                write(
                    ren_root,
                    "src/store/ladybug/origin.rs",
                    "use super::two as one;\nuse one::Selected;\n" + extra_fn,
                )
                write(ren_root, "src/store/ladybug/dest.rs", "")
                ren_base = self.root / f"use-scope-ren-orig-{label}.json"
                self.assertEqual(inventory(ren_root, ren_base).returncode, 0, label)
                write(ren_root, "src/store/ladybug.rs", "mod one;\nmod two;\nmod origin_renamed;\nmod dest;\n")
                (ren_root / "src/store/ladybug/origin.rs").unlink()
                write(
                    ren_root,
                    "src/store/ladybug/origin_renamed.rs",
                    "use super::two as one;\n" + extra_fn,
                )
                write(ren_root, "src/store/ladybug/dest.rs", "use one::Selected;\n")
                ren_map_dict = {
                    "mod:store::ladybug::origin": "mod:store::ladybug::origin_renamed",
                    "use:store::ladybug::origin::import#1": (
                        "use:store::ladybug::origin_renamed::import#1"
                    ),
                    "use:store::ladybug::origin::import#2": (
                        "use:store::ladybug::dest::import#1"
                    ),
                }
                if extra_fn:
                    ren_map_dict["fn:store::ladybug::origin::answer"] = (
                        "fn:store::ladybug::origin_renamed::answer"
                    )
                ren_map = self.root / f"use-scope-ren-orig-{label}-map.json"
                ren_map.write_text(json.dumps({"renames": ren_map_dict}), encoding="utf-8")
                result = verify(ren_base, ren_root, "--move-map", str(ren_map))
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(expected_msg, result.stdout + result.stderr, label)

        # 16. Relative `pub(...)` visibility rejects cross-parent moves for
        #     `pub(super)` / `pub(in super)` and any cross-module move for
        #     `pub(self)` / `pub(in self)` (Mistral R2 P1 #2).
        for label, vis, expected_msg in [
            ("pub-super", "pub(super)", "changed parent module"),
            ("pub-in-super", "pub(in super)", "changed parent module"),
            ("pub-self", "pub(self)", "visibility depends on enclosing module"),
            ("pub-in-self", "pub(in self)", "visibility depends on enclosing module"),
            ("pub-in-rel", "pub(in child)", "visibility depends on enclosing module"),
        ]:
            with self.subTest(relative_vis=label):
                vis_root = self.root / f"use-scope-vis-{label}"
                write(vis_root, "src/store/ladybug.rs", "mod sub_a;\nmod sub_b;\n")
                write(vis_root, "src/store/ladybug/sub_a.rs", "mod inner;\n")
                write(vis_root, "src/store/ladybug/sub_b.rs", "mod inner;\n")
                write(
                    vis_root,
                    "src/store/ladybug/sub_a/inner.rs",
                    f"{vis} use crate::one::Selected;\n",
                )
                write(vis_root, "src/store/ladybug/sub_b/inner.rs", "")
                vis_base = self.root / f"use-scope-vis-{label}.json"
                self.assertEqual(inventory(vis_root, vis_base).returncode, 0, label)
                write(vis_root, "src/store/ladybug/sub_a/inner.rs", "")
                write(
                    vis_root,
                    "src/store/ladybug/sub_b/inner.rs",
                    f"{vis} use crate::one::Selected;\n",
                )
                vis_map = self.root / f"use-scope-vis-{label}-map.json"
                vis_map.write_text(
                    json.dumps(
                        {
                            "renames": {
                                "use:store::ladybug::sub_a::inner::import#1": (
                                    "use:store::ladybug::sub_b::inner::import#1"
                                )
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                result = verify(vis_base, vis_root, "--move-map", str(vis_map))
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(expected_msg, result.stdout + result.stderr, label)

        # 17. Malformed and raw-invalid `use` declarations fail closed at
        #     inventory time (Mistral R2 P2).
        for idx, bad_use in enumerate(
            [
                "use one::Selected extra;\n",
                "use one::{Selected,,Other};\n",
                "use one::Selected as;\n",
                "use one::Selected as r#_;\n",
                "use r#crate::Selected;\n",
                "use one::r#self;\n",
                "use one::_;\n",
                "use r#super::Selected;\n",
            ]
        ):
            with self.subTest(bad_use=bad_use.strip()):
                bad_root = self.root / f"use-malformed-{idx}"
                write(bad_root, "src/store/ladybug.rs", bad_use)
                bad_out = self.root / f"use-malformed-{idx}.json"
                result = inventory(bad_root, bad_out)
                self.assertNotEqual(
                    result.returncode, 0, f"{bad_use}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "malformed use declaration", result.stdout + result.stderr, bad_use
                )

        # 18. Descendant modules referencing a moved `use` directly or via
        #     `use super::*;` are caught in both origin and dest (SubQ R2 P2).
        desc_cases = [
            (
                "origin-super-glob",
                "use crate::one::selected;\nmod tests;\n",
                "use super::*;\npub fn t() -> i32 { selected!() }\n",
                "",
                None,
                "mod tests;\n",
                "use crate::one::selected;\n",
                "removed binding referenced",
            ),
            (
                "origin-direct-super-ref",
                "use crate::one::selected;\nmod tests;\n",
                "pub fn t() -> i32 { super::selected!() }\n",
                "",
                None,
                "mod tests;\n",
                "use crate::one::selected;\n",
                "removed binding referenced",
            ),
            (
                "origin-trait-super-glob",
                "use crate::one::MyTrait;\nmod tests;\n",
                "use super::*;\npub fn t() -> i32 { 1 }\n",
                "",
                None,
                "mod tests;\n",
                "use crate::one::MyTrait;\n",
                "removed binding referenced",
            ),
            (
                "dest-super-glob",
                "use crate::one::selected;\n",
                None,
                "mod tests;\n",
                "use super::*;\npub fn t() -> i32 { selected!() }\n",
                "",
                "use crate::one::selected;\nmod tests;\n",
                "introduced binding referenced",
            ),
            (
                "dest-direct-super-ref",
                "use crate::one::selected;\n",
                None,
                "mod tests;\n",
                "pub fn t() -> i32 { super::selected!() }\n",
                "",
                "use crate::one::selected;\nmod tests;\n",
                "introduced binding referenced",
            ),
            (
                "dest-trait-super-glob",
                "use crate::one::MyTrait;\n",
                None,
                "mod tests;\n",
                "use super::*;\npub fn t() -> i32 { 1 }\n",
                "",
                "use crate::one::MyTrait;\nmod tests;\n",
                "introduced binding referenced",
            ),
        ]
        for (
            label,
            o_before,
            o_tests,
            d_before,
            d_tests,
            o_after,
            d_after,
            expected_msg,
        ) in desc_cases:
            with self.subTest(desc_ref=label):
                d_root = self.root / f"use-scope-desc-{label}"
                write(d_root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
                write(d_root, "src/store/ladybug/origin.rs", o_before)
                if o_tests is not None:
                    write(d_root, "src/store/ladybug/origin/tests.rs", o_tests)
                write(d_root, "src/store/ladybug/dest.rs", d_before)
                if d_tests is not None:
                    write(d_root, "src/store/ladybug/dest/tests.rs", d_tests)
                d_base = self.root / f"use-scope-desc-{label}.json"
                self.assertEqual(inventory(d_root, d_base).returncode, 0, label)
                write(d_root, "src/store/ladybug/origin.rs", o_after)
                write(d_root, "src/store/ladybug/dest.rs", d_after)
                d_map = self.root / f"use-scope-desc-{label}-map.json"
                d_map.write_text(
                    json.dumps(
                        {
                            "renames": {
                                "use:store::ladybug::origin::import#1": (
                                    "use:store::ladybug::dest::import#1"
                                )
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                result = verify(d_base, d_root, "--move-map", str(d_map))
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(expected_msg, result.stdout + result.stderr, label)

        # 19. Restricted `pub(in ...)` visibility checks ancestry resolution
        #     (Mistral R3 P1 #1).
        vis_anc_cases = [
            (
                "crate-foo-inner-to-outside",
                "mod foo;\nmod outside;\n",
                {"src/store/ladybug/foo.rs": "mod inner;\n", "src/store/ladybug/foo/inner.rs": "pub(in crate::foo) use crate::one::Selected;\n", "src/store/ladybug/outside.rs": ""},
                {"src/store/ladybug/foo/inner.rs": "", "src/store/ladybug/outside.rs": "pub(in crate::foo) use crate::one::Selected;\n"},
                "use:store::ladybug::foo::inner::import#1",
                "use:store::ladybug::outside::import#1",
                "visibility restricted ancestor changed",
            ),
            (
                "crate-full-foo-to-bar",
                "mod foo;\nmod bar;\n",
                {"src/store/ladybug/foo.rs": "pub(in crate::store::ladybug::foo) use crate::one::Selected;\n", "src/store/ladybug/bar.rs": ""},
                {"src/store/ladybug/foo.rs": "", "src/store/ladybug/bar.rs": "pub(in crate::store::ladybug::foo) use crate::one::Selected;\n"},
                "use:store::ladybug::foo::import#1",
                "use:store::ladybug::bar::import#1",
                "visibility restricted ancestor changed",
            ),
            (
                "crate-full-foo-a-to-foo-b-ok",
                "mod foo;\n",
                {"src/store/ladybug/foo.rs": "mod a;\nmod b;\n", "src/store/ladybug/foo/a.rs": "pub(in crate::store::ladybug::foo) use crate::one::Selected;\n", "src/store/ladybug/foo/b.rs": ""},
                {"src/store/ladybug/foo/a.rs": "", "src/store/ladybug/foo/b.rs": "pub(in crate::store::ladybug::foo) use crate::one::Selected;\n"},
                "use:store::ladybug::foo::a::import#1",
                "use:store::ladybug::foo::b::import#1",
                None,
            ),
            (
                "super-foo-to-bar",
                "mod foo;\nmod bar;\n",
                {"src/store/ladybug/foo.rs": "pub(in super::foo) use crate::one::Selected;\n", "src/store/ladybug/bar.rs": ""},
                {"src/store/ladybug/foo.rs": "", "src/store/ladybug/bar.rs": "pub(in super::foo) use crate::one::Selected;\n"},
                "use:store::ladybug::foo::import#1",
                "use:store::ladybug::bar::import#1",
                "changed parent module",
            ),
        ]
        for (
            label,
            root_src,
            before_files,
            after_files,
            old_key,
            new_key,
            expected_msg,
        ) in vis_anc_cases:
            with self.subTest(vis_anc=label):
                va_root = self.root / f"use-scope-vis-anc-{label}"
                write(va_root, "src/store/ladybug.rs", root_src)
                for rel, text in before_files.items():
                    write(va_root, rel, text)
                va_base = self.root / f"use-scope-vis-anc-{label}.json"
                self.assertEqual(inventory(va_root, va_base).returncode, 0, label)
                for rel, text in after_files.items():
                    write(va_root, rel, text)
                va_map = self.root / f"use-scope-vis-anc-{label}-map.json"
                va_map.write_text(
                    json.dumps({"renames": {old_key: new_key}}), encoding="utf-8"
                )
                result = verify(va_base, va_root, "--move-map", str(va_map))
                if expected_msg is None:
                    self.assertEqual(
                        result.returncode,
                        0,
                        f"{label}: {result.stdout}{result.stderr}",
                    )
                else:
                    self.assertNotEqual(
                        result.returncode,
                        0,
                        f"{label}: {result.stdout}{result.stderr}",
                    )
                    self.assertIn(expected_msg, result.stdout + result.stderr, label)

        # 19b. A leading `::` in a visibility path is not legal Rust 2021, so the
        #      tree fails closed at inventory rather than passing as metadata.
        lc_root = self.root / "use-scope-vis-anc-leading-colons"
        write(lc_root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
        write(
            lc_root,
            "src/store/ladybug/origin.rs",
            "pub(in ::foo) use crate::one::Selected;\n",
        )
        write(lc_root, "src/store/ladybug/dest.rs", "")
        lc_base = self.root / "use-scope-vis-anc-leading-colons.json"
        result = inventory(lc_root, lc_base)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("malformed use declaration", result.stdout + result.stderr)

        # 20. Approved additions in dest or dest descendants are checked for
        #     introduced binding references (Mistral R3 P2 #2).
        for label, dest_tests_before, dest_after, dest_tests_after, add_key in [
            (
                "dest-direct-addition",
                None,
                "use crate::one::selected;\npub fn new_dep() -> i32 { selected!() }\n",
                None,
                "fn:store::ladybug::dest::new_dep",
            ),
            (
                "dest-descendant-super-glob-addition",
                "",
                "use crate::one::selected;\nmod tests;\n",
                "use super::*;\n",
                "use:store::ladybug::dest::tests::import#1",
            ),
            (
                "dest-descendant-ref-addition",
                "",
                "use crate::one::selected;\nmod tests;\n",
                "pub fn t() -> i32 { selected!() }\n",
                "fn:store::ladybug::dest::tests::t",
            ),
        ]:
            with self.subTest(approved_dest=label):
                ap_root = self.root / f"use-scope-approved-{label}"
                write(ap_root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
                write(ap_root, "src/store/ladybug/origin.rs", "use crate::one::selected;\n")
                if dest_tests_before is None:
                    write(ap_root, "src/store/ladybug/dest.rs", "")
                else:
                    write(ap_root, "src/store/ladybug/dest.rs", "mod tests;\n")
                    write(ap_root, "src/store/ladybug/dest/tests.rs", dest_tests_before)
                ap_base = self.root / f"use-scope-approved-{label}.json"
                self.assertEqual(inventory(ap_root, ap_base).returncode, 0, label)
                write(ap_root, "src/store/ladybug/origin.rs", "")
                write(ap_root, "src/store/ladybug/dest.rs", dest_after)
                if dest_tests_after is not None:
                    write(ap_root, "src/store/ladybug/dest/tests.rs", dest_tests_after)
                ap_cur = self.root / f"use-scope-approved-{label}-cur.json"
                self.assertEqual(inventory(ap_root, ap_cur).returncode, 0, label)
                ap_delta = self.root / f"use-scope-approved-{label}-delta.json"
                write_delta(
                    ap_delta,
                    {
                        "schema_version": 1,
                        "additions": [
                            {"key": add_key, "hash": item_hashes(ap_cur)[add_key]}
                        ],
                        "changes": [],
                    },
                )
                ap_map = self.root / f"use-scope-approved-{label}-map.json"
                ap_map.write_text(
                    json.dumps(
                        {
                            "renames": {
                                "use:store::ladybug::origin::import#1": (
                                    "use:store::ladybug::dest::import#1"
                                )
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                result = verify(
                    ap_base,
                    ap_root,
                    "--move-map",
                    str(ap_map),
                    "--approved-delta",
                    str(ap_delta),
                )
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "introduced binding referenced",
                    result.stdout + result.stderr,
                    label,
                )

        # 21. Descendant glob imports via `crate::` path are caught on both
        #     destination and renamed-origin sides (SubQ R3 P3-1).
        for label, is_origin_renamed in [
            ("dest-crate-glob", False),
            ("origin-renamed-crate-glob", True),
        ]:
            with self.subTest(desc_crate_glob=label):
                cg_root = self.root / f"use-scope-cglob-{label}"
                write(cg_root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
                if is_origin_renamed:
                    write(
                        cg_root,
                        "src/store/ladybug/origin.rs",
                        "use crate::one::MyTrait;\nmod tests;\n",
                    )
                    write(
                        cg_root,
                        "src/store/ladybug/origin/tests.rs",
                        "use crate::origin_renamed::*;\npub fn t() -> i32 { 1 }\n",
                    )
                    write(cg_root, "src/store/ladybug/dest.rs", "")
                else:
                    write(
                        cg_root,
                        "src/store/ladybug/origin.rs",
                        "use crate::one::MyTrait;\n",
                    )
                    write(cg_root, "src/store/ladybug/dest.rs", "mod tests;\n")
                    write(
                        cg_root,
                        "src/store/ladybug/dest/tests.rs",
                        "use crate::dest::*;\npub fn t() -> i32 { 1 }\n",
                    )
                cg_base = self.root / f"use-scope-cglob-{label}.json"
                self.assertEqual(inventory(cg_root, cg_base).returncode, 0, label)
                if is_origin_renamed:
                    write(
                        cg_root,
                        "src/store/ladybug.rs",
                        "mod origin_renamed;\nmod dest;\n",
                    )
                    (cg_root / "src/store/ladybug/origin/tests.rs").unlink()
                    (cg_root / "src/store/ladybug/origin.rs").unlink()
                    write(cg_root, "src/store/ladybug/origin_renamed.rs", "mod tests;\n")
                    write(
                        cg_root,
                        "src/store/ladybug/origin_renamed/tests.rs",
                        "use crate::origin_renamed::*;\npub fn t() -> i32 { 1 }\n",
                    )
                    write(cg_root, "src/store/ladybug/dest.rs", "use crate::one::MyTrait;\n")
                    cg_renames = {
                        "mod:store::ladybug::origin": "mod:store::ladybug::origin_renamed",
                        "mod:store::ladybug::origin::tests": (
                            "mod:store::ladybug::origin_renamed::tests"
                        ),
                        "use:store::ladybug::origin::import#1": (
                            "use:store::ladybug::dest::import#1"
                        ),
                        "use:store::ladybug::origin::tests::import#1": (
                            "use:store::ladybug::origin_renamed::tests::import#1"
                        ),
                        "fn:store::ladybug::origin::tests::t": (
                            "fn:store::ladybug::origin_renamed::tests::t"
                        ),
                    }
                    expected_msg = "removed binding referenced"
                else:
                    write(cg_root, "src/store/ladybug/origin.rs", "")
                    write(
                        cg_root,
                        "src/store/ladybug/dest.rs",
                        "use crate::one::MyTrait;\nmod tests;\n",
                    )
                    cg_renames = {
                        "use:store::ladybug::origin::import#1": (
                            "use:store::ladybug::dest::import#1"
                        )
                    }
                    expected_msg = "introduced binding referenced"
                cg_map = self.root / f"use-scope-cglob-{label}-map.json"
                cg_map.write_text(json.dumps({"renames": cg_renames}), encoding="utf-8")
                result = verify(cg_base, cg_root, "--move-map", str(cg_map))
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(expected_msg, result.stdout + result.stderr, label)

        # 22. Invalid vs valid Rust Reference `use` forms at `inventory` CLI
        #     (Mistral R3 P2 #3/#4, SubQ R3 P3-2).
        for idx, bad_use in enumerate(
            [
                "use self::*;\n",
                "use self::{*};\n",
                "use crate::self;\n",
                "use super::self;\n",
                "use self::self;\n",
                "use self::super;\n",
                "use super::super;\n",
                "use {self};\n",
                "use one::Self;\n",
                "use one::fn;\n",
                "use fn::x;\n",
                "use pub::x;\n",
                "use a::match;\n",
                "use one::Selected as match;\n",
                "use a::b as fn;\n",
                "use a::{b as if};\n",
            ]
        ):
            with self.subTest(bad_ref_use=bad_use.strip()):
                bad_root = self.root / f"use-ref-bad-{idx}"
                write(bad_root, "src/store/ladybug.rs", bad_use)
                bad_out = self.root / f"use-ref-bad-{idx}.json"
                result = inventory(bad_root, bad_out)
                self.assertNotEqual(
                    result.returncode, 0, f"{bad_use}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "malformed use declaration", result.stdout + result.stderr, bad_use
                )

        for idx, good_use in enumerate(
            [
                "use crate as root;\n",
                "use super as parent;\n",
                "use self::super as parent;\n",
                "use super::super as grandparent;\n",
                "use self as d;\n",
                "use {self as d};\n",
                "use crate::{self as root2};\n",
                "use super::{self as parent};\n",
                "use self::{self as this_mod};\n",
                "use self::super::*;\n",
                "use self::sub::*;\n",
            ]
        ):
            with self.subTest(good_ref_use=good_use.strip()):
                good_root = self.root / f"use-ref-good-{idx}"
                write(good_root, "src/store/ladybug.rs", good_use)
                good_out = self.root / f"use-ref-good-{idx}.json"
                result = inventory(good_root, good_out)
                self.assertEqual(
                    result.returncode, 0, f"{good_use}: {result.stdout}{result.stderr}"
                )

    def test_parse_use_item_metadata_grammar_and_fail_closed(self) -> None:
        import importlib.util

        spec = importlib.util.spec_from_file_location("verify_store_split", SCRIPT)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        sys.modules["verify_store_split"] = mod
        spec.loader.exec_module(mod)

        valid_cases = [
            (
                "use crate::foo::bar;",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"bar"},
                },
            ),
            (
                "pub(crate) use super::one::selected as chosen;",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": True,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"chosen"},
                },
            ),
            (
                "pub(super) use crate::one::Selected;",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": True,
                    "vis_uses_self": False,
                    "vis_path": ("super", ("super",)),
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"Selected"},
                },
            ),
            (
                "pub(in super::foo) use crate::one::Selected;",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": True,
                    "vis_uses_self": False,
                    "vis_path": ("super", ("super", "foo")),
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"Selected"},
                },
            ),
            (
                "pub(self) use crate::one::Selected;",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": False,
                    "vis_uses_self": True,
                    "vis_path": ("self", ("self",)),
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"Selected"},
                },
            ),
            (
                "pub(in self::foo) use crate::one::Selected;",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": False,
                    "vis_uses_self": True,
                    "vis_path": ("self", ("self", "foo")),
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"Selected"},
                },
            ),
            (
                "pub(in foo::bar) use ::ext::Trait as _;",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": False,
                    "vis_uses_self": True,
                    "vis_path": ("self", ("foo", "bar")),
                    "is_glob": False,
                    "has_underscore_alias": True,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": set(),
                },
            ),
            (
                "pub(in crate::foo) use self::sub::{self, r#type as r#match,};",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": ("crate", ("foo",)),
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": True,
                    "self_tails": {("sub",), ("sub", "r#type")},
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"sub", "match"},
                },
            ),
            (
                "use a::self as alias_a;",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": True,
                    "root_segments": {"a"},
                    "bound_names": {"alias_a"},
                },
            ),
            (
                "use crate as root;",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"root"},
                },
            ),
            (
                "use super as parent;",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": True,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"parent"},
                },
            ),
            (
                "use self::super as parent;",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": True,
                    "uses_self": True,
                    "self_tails": {("super",)},
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"parent"},
                },
            ),
            (
                "use super::super as grandparent;",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": True,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"grandparent"},
                },
            ),
            (
                "use self as d;",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": True,
                    "self_tails": {()},
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"d"},
                },
            ),
            (
                "use {self as d};",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": True,
                    "self_tails": {()},
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"d"},
                },
            ),
            (
                "use crate::{self as root2};",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"root2"},
                },
            ),
            (
                "use self::super::*;",
                {
                    "valid": True,
                    "is_pub": False,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": True,
                    "has_underscore_alias": False,
                    "uses_super": True,
                    "uses_self": True,
                    "self_tails": {("super",)},
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": set(),
                },
            ),
            (
                "pub(in crate) use crate::one::Selected;",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": False,
                    "vis_uses_self": False,
                    "vis_path": None,
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"Selected"},
                },
            ),
            (
                "pub(in self::super) use crate::one::Selected;",
                {
                    "valid": True,
                    "is_pub": True,
                    "vis_uses_super": True,
                    "vis_uses_self": False,
                    "vis_path": ("super", ("super",)),
                    "is_glob": False,
                    "has_underscore_alias": False,
                    "uses_super": False,
                    "uses_self": False,
                    "has_single_segment": False,
                    "root_segments": set(),
                    "bound_names": {"Selected"},
                },
            ),
            (
                "pub(in ::foo) use crate::one::Selected;",
                {
                    "valid": False,
                    "is_pub": True,
                    "vis_uses_super": True,
                    "vis_uses_self": True,
                    "vis_path": ("invalid", ()),
                    "is_glob": True,
                    "has_underscore_alias": True,
                    "uses_super": True,
                    "uses_self": True,
                    "has_single_segment": True,
                    "root_segments": set(),
                    "bound_names": set(),
                },
            ),
        ]
        for src, expected in valid_cases:
            with self.subTest(valid_use=src):
                actual = mod._parse_use_item_metadata(mod.tokenize(src))
                self.assertEqual(actual, expected)

        invalid_cases = [
            "use one::Selected extra;",
            "use one::{Selected,,Other};",
            "use one::Selected as;",
            "use one::Selected as r#_;",
            "use one::Selected as crate;",
            "use one::Selected as self;",
            "use one::Selected as super;",
            "use one::Selected as Self;",
            "use r#crate::Selected;",
            "use r#super::Selected;",
            "use r#self::Selected;",
            "use one::r#self;",
            "use one::r#_;",
            "use one::r#Self;",
            "use one::_;",
            "use ::crate::a;",
            "use ::super::a;",
            "use ::self::a;",
            "use a::crate::b;",
            "use a::super::b;",
            "use a::self::b;",
            "use a::self::*;",
            "use a::{self::b};",
            "use self;",
            "use {self};",
            "use self::*;",
            "use self::{*};",
            "use crate::self;",
            "use super::self;",
            "use self::self;",
            "use self::super;",
            "use super::super;",
            "use crate;",
            "use super;",
            "use *;",
            "use ::*;",
            "use one::Self;",
            "use one::fn;",
            "use fn::x;",
            "use pub::x;",
            "use a::match;",
            "use one::Selected as match;",
            "use a::b as fn;",
            "use a::{b as if};",
            "pub() use a::b;",
            "pub(foo) use a::b;",
            "pub(in) use a::b;",
            "pub(in ::) use a::b;",
            "pub(in r#crate::a) use a::b;",
            "pub(in a::self) use a::b;",
            "pub(in a::super) use a::b;",
            "pub(in fn::a) use a::b;",
            "pub(in a::match) use a::b;",
            "pub(in crate::self) use a::b;",
            "pub(in super::self) use a::b;",
            "pub(in a::*) use a::b;",
            "pub(in a::Self) use a::b;",
        ]
        for src in invalid_cases:
            with self.subTest(invalid_use=src):
                actual = mod._parse_use_item_metadata(mod.tokenize(src))
                self.assertFalse(actual["valid"], f"expected fail-closed for {src}")
                self.assertTrue(actual["vis_uses_super"])
                self.assertTrue(actual["vis_uses_self"])
                self.assertEqual(actual["vis_path"], ("invalid", ()))
                self.assertTrue(actual["is_glob"])
                self.assertTrue(actual["has_underscore_alias"])
                self.assertTrue(actual["uses_super"])
                self.assertTrue(actual["uses_self"])
                self.assertTrue(actual["has_single_segment"])

    def test_use_macro_reexport_order_and_inherited_macro_scope(self) -> None:
        a_src = "macro_rules! selected { () => { 1 }; }\n"
        b_src = "macro_rules! selected { () => { 2 }; }\n"

        # 1. Exact Codex Review 11 repro: moving use reexport across second #[macro_use] mod.
        repro_root = self.root / "use-reexport-repro"
        write(repro_root, "src/store/ladybug/a.rs", a_src)
        write(repro_root, "src/store/ladybug/b.rs", b_src)
        write(
            repro_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "#[macro_use] mod b;\n"
            "fn answer() -> i32 { chosen!() }\n",
        )
        repro_base = self.root / "use-reexport-repro.json"
        self.assertEqual(inventory(repro_root, repro_base).returncode, 0)
        result = verify(repro_base, repro_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            repro_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "pub(crate) use selected as chosen;\n"
            "fn answer() -> i32 { chosen!() }\n",
        )
        result = verify(repro_base, repro_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("use:store::ladybug::import#1", combined)
        self.assertIn("mod:store::ladybug::b", combined)
        self.assertIn("inherited macro scope", combined)

        # Same-line variant.
        same_line_root = self.root / "use-reexport-same-line"
        write(same_line_root, "src/store/ladybug/a.rs", a_src)
        write(same_line_root, "src/store/ladybug/b.rs", b_src)
        write(
            same_line_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a; pub(crate) use selected as chosen; #[macro_use] mod b;\n",
        )
        same_line_base = self.root / "use-reexport-same-line.json"
        self.assertEqual(inventory(same_line_root, same_line_base).returncode, 0)
        write(
            same_line_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a; #[macro_use] mod b; pub(crate) use selected as chosen;\n",
        )
        result = verify(same_line_base, same_line_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        # Inline-to-external extraction preserving order passes; moving use past b fails.
        extract_root = self.root / "use-reexport-extract"
        write(
            extract_root,
            "src/store/ladybug.rs",
            "#[macro_use]\n"
            "mod a {\n"
            f"    {a_src}"
            "}\n"
            "pub(crate) use selected as chosen;\n"
            "#[macro_use]\n"
            "mod b {\n"
            f"    {b_src}"
            "}\n",
        )
        extract_base = self.root / "use-reexport-extract.json"
        self.assertEqual(inventory(extract_root, extract_base).returncode, 0)
        write(extract_root, "src/store/ladybug/a.rs", a_src)
        write(extract_root, "src/store/ladybug/b.rs", b_src)
        write(
            extract_root,
            "src/store/ladybug.rs",
            "#[macro_use]\n"
            "mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "#[macro_use]\n"
            "mod b;\n",
        )
        result = verify(extract_base, extract_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            extract_root,
            "src/store/ladybug.rs",
            "#[macro_use]\n"
            "mod a;\n"
            "#[macro_use]\n"
            "mod b;\n"
            "pub(crate) use selected as chosen;\n",
        )
        result = verify(extract_base, extract_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        # 2. Same-module move across macro_rules! and across macro_call.
        mr_root = self.root / "use-reexport-macro-rules"
        write(
            mr_root,
            "src/store/ladybug.rs",
            "pub(crate) use selected as chosen;\n"
            "macro_rules! selected { () => { 2 }; }\n",
        )
        mr_base = self.root / "use-reexport-macro-rules.json"
        self.assertEqual(inventory(mr_root, mr_base).returncode, 0)
        write(
            mr_root,
            "src/store/ladybug.rs",
            "macro_rules! selected { () => { 2 }; }\n"
            "pub(crate) use selected as chosen;\n",
        )
        result = verify(mr_base, mr_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("use:store::ladybug::import#1", combined)
        self.assertIn("macro_rules:store::ladybug::selected", combined)

        mc_root = self.root / "use-reexport-macro-call"
        write(
            mc_root,
            "src/store/ladybug.rs",
            "pub(crate) use selected as chosen;\n"
            "items! { macro_rules! selected { () => { 2 }; } }\n",
        )
        mc_base = self.root / "use-reexport-macro-call.json"
        self.assertEqual(inventory(mc_root, mc_base).returncode, 0)
        write(
            mc_root,
            "src/store/ladybug.rs",
            "items! { macro_rules! selected { () => { 2 }; } }\n"
            "pub(crate) use selected as chosen;\n",
        )
        result = verify(mc_base, mc_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("use:store::ladybug::import#1", combined)

        # 3a. Outgoing --move-map removing earlier use and renumbering import#2 -> import#1.
        renum_root = self.root / "use-reexport-renumber"
        write(renum_root, "src/store/ladybug/a.rs", a_src)
        write(renum_root, "src/store/ladybug/b.rs", b_src)
        write(renum_root, "src/store/ladybug/other.rs", "fn keep() {}\n")
        renum_base_src = (
            "mod other;\n"
            "use std::fmt;\n"
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "#[macro_use] mod b;\n"
        )
        write(renum_root, "src/store/ladybug.rs", renum_base_src)
        renum_base = self.root / "use-reexport-renumber.json"
        self.assertEqual(inventory(renum_root, renum_base).returncode, 0)
        renum_map = self.root / "use-reexport-renumber-map.json"
        renum_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::import#1": (
                            "use:store::ladybug::other::import#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        write(renum_root, "src/store/ladybug/other.rs", "fn keep() {}\nuse std::fmt;\n")
        write(
            renum_root,
            "src/store/ladybug.rs",
            "mod other;\n"
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "#[macro_use] mod b;\n",
        )
        result = verify(renum_base, renum_root, "--move-map", str(renum_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            renum_root,
            "src/store/ladybug.rs",
            "mod other;\n"
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "pub(crate) use selected as chosen;\n",
        )
        result = verify(renum_base, renum_root, "--move-map", str(renum_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("use:store::ladybug::import#2", combined)
        self.assertIn("mod:store::ladybug::b", combined)

        # 3b. --approved-delta adding new use (import#2) without allowing import#1 reorder.
        add_root = self.root / "use-reexport-delta-add"
        write(add_root, "src/store/ladybug/a.rs", a_src)
        write(add_root, "src/store/ladybug/b.rs", b_src)
        add_base_src = (
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "#[macro_use] mod b;\n"
        )
        write(add_root, "src/store/ladybug.rs", add_base_src)
        add_base = self.root / "use-reexport-delta-add-base.json"
        self.assertEqual(inventory(add_root, add_base).returncode, 0)
        write(
            add_root,
            "src/store/ladybug.rs",
            add_base_src + "use std::fmt;\n",
        )
        add_cur = self.root / "use-reexport-delta-add-cur.json"
        self.assertEqual(inventory(add_root, add_cur).returncode, 0)
        add_delta = self.root / "use-reexport-delta-add.json"
        write_delta(
            add_delta,
            {
                "schema_version": 1,
                "additions": [
                    {
                        "key": "use:store::ladybug::import#2",
                        "hash": item_hashes(add_cur)["use:store::ladybug::import#2"],
                    }
                ],
                "changes": [],
            },
        )
        result = verify(add_base, add_root, "--approved-delta", str(add_delta))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            add_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "pub(crate) use selected as chosen;\n"
            "use std::fmt;\n",
        )
        result = verify(add_base, add_root, "--approved-delta", str(add_delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("use:store::ladybug::import#1", combined)
        self.assertIn("mod:store::ladybug::b", combined)

        # 3c. --approved-delta changing use reexport.
        chg_root = self.root / "use-reexport-delta-chg"
        write(chg_root, "src/store/ladybug/a.rs", a_src)
        write(chg_root, "src/store/ladybug/b.rs", b_src)
        write(
            chg_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "#[macro_use] mod b;\n",
        )
        chg_base = self.root / "use-reexport-delta-chg-base.json"
        self.assertEqual(inventory(chg_root, chg_base).returncode, 0)
        write(
            chg_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as renamed;\n"
            "#[macro_use] mod b;\n",
        )
        chg_cur = self.root / "use-reexport-delta-chg-cur.json"
        self.assertEqual(inventory(chg_root, chg_cur).returncode, 0)
        chg_delta = self.root / "use-reexport-delta-chg.json"
        write_delta(
            chg_delta,
            {
                "schema_version": 1,
                "additions": [],
                "changes": [
                    {
                        "key": "use:store::ladybug::import#1",
                        "base_hash": item_hashes(chg_base)["use:store::ladybug::import#1"],
                        "head_hash": item_hashes(chg_cur)["use:store::ladybug::import#1"],
                    }
                ],
            },
        )
        result = verify(chg_base, chg_root, "--approved-delta", str(chg_delta))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            chg_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "pub(crate) use selected as renamed;\n",
        )
        result = verify(chg_base, chg_root, "--approved-delta", str(chg_delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("use:store::ladybug::import#1", combined)
        self.assertIn("mod:store::ladybug::b", combined)

        # 3d. Incoming cross-module rename of identical use must not hide root reorder.
        inc_root = self.root / "use-reexport-incoming-rename"
        write(inc_root, "src/store/ladybug/a.rs", a_src)
        write(inc_root, "src/store/ladybug/b.rs", b_src)
        write(
            inc_root,
            "src/store/ladybug/child.rs",
            "pub(crate) use selected as chosen;\n",
        )
        write(
            inc_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "mod child;\n"
            "#[macro_use] mod b;\n",
        )
        inc_base = self.root / "use-reexport-incoming-rename.json"
        self.assertEqual(inventory(inc_root, inc_base).returncode, 0)
        write(inc_root, "src/store/ladybug/child.rs", "")
        write(
            inc_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "mod child;\n"
            "#[macro_use] mod b;\n"
            "pub(crate) use selected as chosen;\n",
        )
        inc_map = self.root / "use-reexport-incoming-map.json"
        inc_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::child::import#1": (
                            "use:store::ladybug::import#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(inc_base, inc_root, "--move-map", str(inc_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("use:store::ladybug::import#1", combined)
        self.assertIn("mod:store::ladybug::b", combined)

        # 4. Cross-module --move-map inherited macro scope for use reexports.
        xmod_root = self.root / "use-reexport-xmod"
        write(xmod_root, "src/store/ladybug/a.rs", a_src)
        write(xmod_root, "src/store/ladybug/b.rs", b_src)
        write(xmod_root, "src/store/ladybug/child.rs", "")
        write(
            xmod_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "mod child;\n"
            "#[macro_use] mod b;\n"
            "pub(crate) use selected as chosen;\n",
        )
        xmod_base = self.root / "use-reexport-xmod.json"
        self.assertEqual(inventory(xmod_root, xmod_base).returncode, 0)
        write(
            xmod_root,
            "src/store/ladybug/child.rs",
            "pub(crate) use selected as chosen;\n",
        )
        write(
            xmod_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\nmod child;\n#[macro_use] mod b;\n",
        )
        xmod_map = self.root / "use-reexport-xmod-map.json"
        xmod_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::import#1": (
                            "use:store::ladybug::child::import#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(xmod_base, xmod_root, "--move-map", str(xmod_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("inherited macro scope", combined)
        self.assertIn("use:store::ladybug::import#1", combined)
        self.assertIn("mod:store::ladybug::b", combined)

        # Valid control: child declared after both a and b.
        xmod_ok_root = self.root / "use-reexport-xmod-ok"
        write(xmod_ok_root, "src/store/ladybug/a.rs", a_src)
        write(xmod_ok_root, "src/store/ladybug/b.rs", b_src)
        write(xmod_ok_root, "src/store/ladybug/child.rs", "")
        write(
            xmod_ok_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "mod child;\n"
            "pub(crate) use selected as chosen;\n",
        )
        xmod_ok_base = self.root / "use-reexport-xmod-ok.json"
        self.assertEqual(inventory(xmod_ok_root, xmod_ok_base).returncode, 0)
        write(
            xmod_ok_root,
            "src/store/ladybug/child.rs",
            "pub(crate) use selected as chosen;\n",
        )
        write(
            xmod_ok_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n#[macro_use] mod b;\nmod child;\n",
        )
        result = verify(xmod_ok_base, xmod_ok_root, "--move-map", str(xmod_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # Child-local macro shadowing before moved use must fail.
        shadow_root = self.root / "use-reexport-xmod-shadow"
        write(shadow_root, "src/store/ladybug/a.rs", a_src)
        write(shadow_root, "src/store/ladybug/b.rs", b_src)
        write(
            shadow_root,
            "src/store/ladybug/child.rs",
            "macro_rules! selected { () => { 3 }; }\n",
        )
        write(
            shadow_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "mod child;\n"
            "pub(crate) use selected as chosen;\n",
        )
        shadow_base = self.root / "use-reexport-xmod-shadow.json"
        self.assertEqual(inventory(shadow_root, shadow_base).returncode, 0)
        write(
            shadow_root,
            "src/store/ladybug/child.rs",
            "macro_rules! selected { () => { 3 }; }\n"
            "pub(crate) use selected as chosen;\n",
        )
        write(
            shadow_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n#[macro_use] mod b;\nmod child;\n",
        )
        result = verify(shadow_base, shadow_root, "--move-map", str(xmod_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # Undeclared orphan file in macro-bearing tree must fail closed.
        orphan_root = self.root / "use-reexport-orphan"
        write(orphan_root, "src/store/ladybug/a.rs", a_src)
        write(
            orphan_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\npub(crate) use selected as chosen;\n",
        )
        orphan_base = self.root / "use-reexport-orphan.json"
        self.assertEqual(inventory(orphan_root, orphan_base).returncode, 0)
        write(
            orphan_root,
            "src/store/ladybug/orphan.rs",
            "pub(crate) use selected as chosen;\n",
        )
        write(orphan_root, "src/store/ladybug.rs", "#[macro_use] mod a;\n")
        orphan_map = self.root / "use-reexport-orphan-map.json"
        orphan_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::import#1": (
                            "use:store::ladybug::orphan::import#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(orphan_base, orphan_root, "--move-map", str(orphan_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(
            "missing enclosing module declaration", result.stdout + result.stderr
        )

        # 5. Duplicate identical use items + reversed base manifest + non-macro control.
        dup_root = self.root / "use-reexport-dup"
        write(dup_root, "src/store/ladybug/a.rs", a_src)
        write(dup_root, "src/store/ladybug/b.rs", b_src)
        write(
            dup_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "pub(crate) use selected as chosen;\n"
            "#[macro_use] mod b;\n"
            "pub(crate) use selected as chosen;\n",
        )
        dup_base = self.root / "use-reexport-dup.json"
        self.assertEqual(inventory(dup_root, dup_base).returncode, 0)
        dup_doc = json.loads(dup_base.read_text(encoding="utf-8"))
        dup_doc["items"] = list(reversed(dup_doc["items"]))
        dup_rev_base = self.root / "use-reexport-dup-rev.json"
        dup_rev_base.write_text(json.dumps(dup_doc), encoding="utf-8")
        result = verify(dup_rev_base, dup_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            dup_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "pub(crate) use selected as chosen;\n"
            "pub(crate) use selected as chosen;\n",
        )
        result = verify(dup_rev_base, dup_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        plain_root = self.root / "use-reexport-plain-fn"
        write(
            plain_root,
            "src/store/ladybug.rs",
            "use std::fmt;\nfn helper() {}\n",
        )
        plain_base = self.root / "use-reexport-plain-fn.json"
        self.assertEqual(inventory(plain_root, plain_base).returncode, 0)
        write(
            plain_root,
            "src/store/ladybug.rs",
            "fn helper() {}\nuse std::fmt;\n",
        )
        result = verify(plain_base, plain_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_procedural_attributes_enforce_macro_order_and_inherited_scope(self) -> None:
        # 1. Exact Codex Review 12 repro: swapping #[emit::selected(...)] fns around answer().
        repro_root = self.root / "proc-attr-repro"
        write(
            repro_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\n"
            "fn first() {}\n"
            "fn answer() -> i32 { selected!() }\n"
            "#[emit::selected(2)]\n"
            "fn second() {}\n",
        )
        repro_base = self.root / "proc-attr-repro.json"
        self.assertEqual(inventory(repro_root, repro_base).returncode, 0)
        result = verify(repro_base, repro_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            repro_root,
            "src/store/ladybug.rs",
            "#[emit::selected(2)]\n"
            "fn second() {}\n"
            "fn answer() -> i32 { selected!() }\n"
            "#[emit::selected(1)]\n"
            "fn first() {}\n",
        )
        result = verify(repro_base, repro_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("inherited macro scope", combined)

        # Legacy manifest without macro_boundary still catches swapped proc-attr items.
        legacy_doc = json.loads(repro_base.read_text(encoding="utf-8"))
        for entry in legacy_doc["items"]:
            entry.pop("macro_boundary", None)
        legacy_base = self.root / "proc-attr-repro-legacy.json"
        legacy_base.write_text(json.dumps(legacy_doc), encoding="utf-8")
        result = verify(legacy_base, repro_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("macro-sensitive declaration order", combined)
        self.assertIn("inherited macro scope", combined)

        # 2. Attribute syntax & wrapper variants (all must fail when swapped around answer()).
        variants = [
            ("single-segment", "#[my_attr(1)]\nfn first() {}\n", "#[my_attr(2)]\nfn second() {}\n"),
            ("leading-colons", "#[::emit::selected(1)]\nfn first() {}\n", "#[::allow(dead_code)]\nfn second() {}\n"),
            ("raw-ident", "#[r#emit::selected(1)]\nfn first() {}\n", "#[r#emit::selected(2)]\nfn second() {}\n"),
            ("cfg-attr", "#[cfg_attr(all(), emit::selected(1))]\nfn first() {}\n", "#[cfg_attr(all(), emit::selected(2))]\nfn second() {}\n"),
            ("nested-cfg-attr", "#[cfg_attr(all(), cfg_attr(unix, emit::selected(1)))]\nfn first() {}\n", "#[cfg_attr(all(), cfg_attr(unix, emit::selected(2)))]\nfn second() {}\n"),
            ("raw-cfg-attr", "#[r#cfg_attr(all(), emit::selected(1))]\nfn first() {}\n", "#[r#cfg_attr(all(), emit::selected(2))]\nfn second() {}\n"),
            ("unsafe-attr", "#[unsafe(emit::selected(1))]\nfn first() {}\n", "#[unsafe(emit::selected(2))]\nfn second() {}\n"),
            ("custom-derive", "#[derive(EmitSelected)]\nstruct First;\n", "#[derive(Debug, emit::Selected)]\nstruct Second;\n"),
            ("cfg-attr-derive", "#[cfg_attr(all(), derive(EmitSelected))]\nstruct First;\n", "#[cfg_attr(all(), derive(EmitSelected2))]\nstruct Second;\n"),
            ("fn-inner-attr", "fn first() {\n    #![emit::selected(1)]\n}\n", "fn second() {\n    #![emit::selected(2)]\n}\n"),
        ]
        for label, first_item, second_item in variants:
            with self.subTest(variant=label):
                vroot = self.root / f"proc-attr-{label}"
                write(
                    vroot,
                    "src/store/ladybug.rs",
                    first_item + "fn answer() -> i32 { selected!() }\n" + second_item,
                )
                vbase = self.root / f"proc-attr-{label}.json"
                self.assertEqual(inventory(vroot, vbase).returncode, 0, label)
                write(
                    vroot,
                    "src/store/ladybug.rs",
                    second_item + "fn answer() -> i32 { selected!() }\n" + first_item,
                )
                result = verify(vbase, vroot)
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "macro-sensitive declaration order",
                    result.stdout + result.stderr,
                    label,
                )

        # Inner module procedural attributes make mod a / mod b macro-bearing.
        inner_mod_root = self.root / "proc-attr-inner-mod"
        write(inner_mod_root, "src/store/ladybug/a.rs", "#![emit::selected(1)]\n")
        write(inner_mod_root, "src/store/ladybug/b.rs", "#![emit::selected(2)]\n")
        write(inner_mod_root, "src/store/ladybug/child.rs", "")
        write(
            inner_mod_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "mod child;\n"
            "#[macro_use] mod b;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        inner_mod_base = self.root / "proc-attr-inner-mod.json"
        self.assertEqual(inventory(inner_mod_root, inner_mod_base).returncode, 0)
        write(
            inner_mod_root,
            "src/store/ladybug/child.rs",
            "fn answer() -> i32 { selected!() }\n",
        )
        write(
            inner_mod_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\nmod child;\n#[macro_use] mod b;\n",
        )
        ans_map = self.root / "proc-attr-answer-map.json"
        ans_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::answer": "fn:store::ladybug::child::answer"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(inner_mod_base, inner_mod_root, "--move-map", str(ans_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # 3a. Cross-module move-map with proc-attr fns inside a.rs / b.rs.
        xmod_root = self.root / "proc-attr-xmod"
        write(xmod_root, "src/store/ladybug/a.rs", "#[emit::selected(1)]\nfn first() {}\n")
        write(xmod_root, "src/store/ladybug/b.rs", "#[emit::selected(2)]\nfn second() {}\n")
        write(xmod_root, "src/store/ladybug/child.rs", "")
        write(
            xmod_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "mod child;\n"
            "#[macro_use] mod b;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        xmod_base = self.root / "proc-attr-xmod.json"
        self.assertEqual(inventory(xmod_root, xmod_base).returncode, 0)
        write(
            xmod_root,
            "src/store/ladybug/child.rs",
            "fn answer() -> i32 { selected!() }\n",
        )
        write(
            xmod_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\nmod child;\n#[macro_use] mod b;\n",
        )
        result = verify(xmod_base, xmod_root, "--move-map", str(ans_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        xmod_legacy_doc = json.loads(xmod_base.read_text(encoding="utf-8"))
        for entry in xmod_legacy_doc["items"]:
            entry.pop("macro_boundary", None)
        xmod_legacy_base = self.root / "proc-attr-xmod-legacy.json"
        xmod_legacy_base.write_text(json.dumps(xmod_legacy_doc), encoding="utf-8")
        result = verify(xmod_legacy_base, xmod_root, "--move-map", str(ans_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # Valid control: mod child declared after both a and b.
        xmod_ok = self.root / "proc-attr-xmod-ok"
        write(xmod_ok, "src/store/ladybug/a.rs", "#[emit::selected(1)]\nfn first() {}\n")
        write(xmod_ok, "src/store/ladybug/b.rs", "#[emit::selected(2)]\nfn second() {}\n")
        write(xmod_ok, "src/store/ladybug/child.rs", "")
        write(
            xmod_ok,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n"
            "#[macro_use] mod b;\n"
            "mod child;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        xmod_ok_base = self.root / "proc-attr-xmod-ok.json"
        self.assertEqual(inventory(xmod_ok, xmod_ok_base).returncode, 0)
        write(xmod_ok, "src/store/ladybug/child.rs", "fn answer() -> i32 { selected!() }\n")
        write(xmod_ok, "src/store/ladybug.rs", "#[macro_use] mod a;\n#[macro_use] mod b;\nmod child;\n")
        result = verify(xmod_ok_base, xmod_ok, "--move-map", str(ans_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # 3b. Moving #[emit::selected(1)] fn first() into child while answer stays in root fails.
        prod_move = self.root / "proc-attr-prod-move"
        write(prod_move, "src/store/ladybug/child.rs", "")
        write(
            prod_move,
            "src/store/ladybug.rs",
            "mod child;\n"
            "#[emit::selected(1)]\n"
            "fn first() {}\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        prod_move_base = self.root / "proc-attr-prod-move.json"
        self.assertEqual(inventory(prod_move, prod_move_base).returncode, 0)
        write(prod_move, "src/store/ladybug/child.rs", "#[emit::selected(1)]\nfn first() {}\n")
        write(prod_move, "src/store/ladybug.rs", "mod child;\nfn answer() -> i32 { selected!() }\n")
        first_map = self.root / "proc-attr-first-map.json"
        first_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::first": "fn:store::ladybug::child::first"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(prod_move_base, prod_move, "--move-map", str(first_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # 3c. Procedural attribute directly on mod declarations.
        mod_attr_root = self.root / "proc-attr-on-mod"
        write(mod_attr_root, "src/store/ladybug/a.rs", "")
        write(mod_attr_root, "src/store/ladybug/b.rs", "")
        write(mod_attr_root, "src/store/ladybug/child.rs", "")
        write(
            mod_attr_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)] mod a;\n"
            "mod child;\n"
            "#[emit::selected(2)] mod b;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        mod_attr_base = self.root / "proc-attr-on-mod.json"
        self.assertEqual(inventory(mod_attr_root, mod_attr_base).returncode, 0)
        write(mod_attr_root, "src/store/ladybug/child.rs", "fn answer() -> i32 { selected!() }\n")
        write(
            mod_attr_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)] mod a;\nmod child;\n#[emit::selected(2)] mod b;\n",
        )
        result = verify(mod_attr_base, mod_attr_root, "--move-map", str(ans_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # 4. Built-in non-macro-producing attribute controls pass in macro-free module.
        builtin_root = self.root / "proc-attr-builtins"
        write(
            builtin_root,
            "src/store/ladybug.rs",
            "#[allow(dead_code)]\nfn first() {}\n"
            "#[inline]\nfn second() {}\n"
            '#[cfg(feature = "x")]\nfn third() {}\n'
            "#[cfg_attr(all(), allow(dead_code))]\nfn fourth() {}\n"
            "#[unsafe(no_mangle)]\nfn fifth() {}\n"
            "#[track_caller]\nfn sixth() {}\n"
            "#[repr(C)]\nstruct S { x: i32 }\n"
            '#[doc = "hi"]\nfn seventh() {}\n'
            "fn answer() {}\n",
        )
        builtin_base = self.root / "proc-attr-builtins.json"
        self.assertEqual(inventory(builtin_root, builtin_base).returncode, 0)
        write(
            builtin_root,
            "src/store/ladybug.rs",
            "fn answer() {}\n"
            '#[doc = "hi"]\nfn seventh() {}\n'
            "#[repr(C)]\nstruct S { x: i32 }\n"
            "#[track_caller]\nfn sixth() {}\n"
            "#[unsafe(no_mangle)]\nfn fifth() {}\n"
            "#[cfg_attr(all(), allow(dead_code))]\nfn fourth() {}\n"
            '#[cfg(feature = "x")]\nfn third() {}\n'
            "#[inline]\nfn second() {}\n"
            "#[allow(dead_code)]\nfn first() {}\n",
        )
        result = verify(builtin_base, builtin_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # 5. Manifest validation rejects non-boolean macro_boundary.
        for bad_val in ("yes", 1):
            with self.subTest(bad_macro_boundary=bad_val):
                bad_doc = json.loads(repro_base.read_text(encoding="utf-8"))
                bad_doc["items"][0]["macro_boundary"] = bad_val
                bad_manifest = self.root / f"proc-attr-bad-{bad_val}.json"
                bad_manifest.write_text(json.dumps(bad_doc), encoding="utf-8")
                result = verify(bad_manifest, repro_root)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("invalid macro_boundary", result.stderr.lower())

        # 6. Round 2 (Mistral P1 #1): mod-attached proc-macro controls child order & scope.
        mod_inline_root = self.root / "proc-attr-mod-inline"
        write(
            mod_inline_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\n"
            "mod a {\n"
            "    fn first() {}\n"
            "    fn answer() -> i32 { selected!() }\n"
            "    fn second() {}\n"
            "}\n",
        )
        mod_inline_base = self.root / "proc-attr-mod-inline.json"
        self.assertEqual(inventory(mod_inline_root, mod_inline_base).returncode, 0)
        write(
            mod_inline_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\n"
            "mod a {\n"
            "    fn second() {}\n"
            "    fn answer() -> i32 { selected!() }\n"
            "    fn first() {}\n"
            "}\n",
        )
        result = verify(mod_inline_base, mod_inline_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        mod_ext_root = self.root / "proc-attr-mod-ext"
        write(mod_ext_root, "src/store/ladybug.rs", "#[emit::selected(1)] mod a;\n")
        write(
            mod_ext_root,
            "src/store/ladybug/a.rs",
            "fn first() {}\nfn answer() -> i32 { selected!() }\nfn second() {}\n",
        )
        mod_ext_base = self.root / "proc-attr-mod-ext.json"
        self.assertEqual(inventory(mod_ext_root, mod_ext_base).returncode, 0)
        write(
            mod_ext_root,
            "src/store/ladybug/a.rs",
            "fn second() {}\nfn answer() -> i32 { selected!() }\nfn first() {}\n",
        )
        result = verify(mod_ext_base, mod_ext_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        mod_ext_legacy_doc = json.loads(mod_ext_base.read_text(encoding="utf-8"))
        for entry in mod_ext_legacy_doc["items"]:
            entry.pop("macro_boundary", None)
        mod_ext_legacy = self.root / "proc-attr-mod-ext-legacy.json"
        mod_ext_legacy.write_text(json.dumps(mod_ext_legacy_doc), encoding="utf-8")
        result = verify(mod_ext_legacy, mod_ext_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        mod_inner_root = self.root / "proc-attr-mod-inner"
        write(mod_inner_root, "src/store/ladybug.rs", "mod a;\n")
        write(
            mod_inner_root,
            "src/store/ladybug/a.rs",
            "#![emit::selected(1)]\n"
            "fn first() {}\n"
            "fn answer() -> i32 { selected!() }\n"
            "fn second() {}\n",
        )
        mod_inner_base = self.root / "proc-attr-mod-inner.json"
        self.assertEqual(inventory(mod_inner_root, mod_inner_base).returncode, 0)
        write(
            mod_inner_root,
            "src/store/ladybug/a.rs",
            "#![emit::selected(1)]\n"
            "fn second() {}\n"
            "fn answer() -> i32 { selected!() }\n"
            "fn first() {}\n",
        )
        result = verify(mod_inner_base, mod_inner_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        # Moving answer out of #[emit::selected(1)] mod a into root is rejected.
        mod_escape_root = self.root / "proc-attr-mod-escape"
        write(mod_escape_root, "src/store/ladybug.rs", "#[emit::selected(1)] mod a;\n")
        write(
            mod_escape_root,
            "src/store/ladybug/a.rs",
            "fn answer() -> i32 { selected!() }\n",
        )
        mod_escape_base = self.root / "proc-attr-mod-escape.json"
        self.assertEqual(inventory(mod_escape_root, mod_escape_base).returncode, 0)
        write(
            mod_escape_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)] mod a;\nfn answer() -> i32 { selected!() }\n",
        )
        write(mod_escape_root, "src/store/ladybug/a.rs", "")
        esc_map = self.root / "proc-attr-mod-escape-map.json"
        esc_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "fn:store::ladybug::a::answer": "fn:store::ladybug::answer"
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(mod_escape_base, mod_escape_root, "--move-map", str(esc_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("changed:", combined)
        self.assertIn("fn:store::ladybug::a::answer", combined)
        self.assertIn("fn:store::ladybug::answer", combined)

        # 7. Round 2 (Mistral P1 #2): legacy manifest + approved-delta removing proc-attr fails closed.
        rm_root = self.root / "proc-attr-legacy-remove"
        write(
            rm_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\nfn first() {}\nfn answer() -> i32 { selected!() }\n",
        )
        rm_base = self.root / "proc-attr-legacy-remove-base.json"
        self.assertEqual(inventory(rm_root, rm_base).returncode, 0)
        write(
            rm_root,
            "src/store/ladybug.rs",
            "#[allow(dead_code)]\nfn first() {}\nfn answer() -> i32 { selected!() }\n",
        )
        rm_cur = self.root / "proc-attr-legacy-remove-cur.json"
        self.assertEqual(inventory(rm_root, rm_cur).returncode, 0)
        rm_delta = self.root / "proc-attr-legacy-remove-delta.json"
        write_delta(
            rm_delta,
            {
                "schema_version": 1,
                "additions": [],
                "changes": [
                    {
                        "key": "fn:store::ladybug::first",
                        "base_hash": item_hashes(rm_base)["fn:store::ladybug::first"],
                        "head_hash": item_hashes(rm_cur)["fn:store::ladybug::first"],
                    }
                ],
            },
        )
        result = verify(rm_base, rm_root, "--approved-delta", str(rm_delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        rm_legacy_doc = json.loads(rm_base.read_text(encoding="utf-8"))
        for entry in rm_legacy_doc["items"]:
            entry.pop("macro_boundary", None)
        rm_legacy_base = self.root / "proc-attr-legacy-remove-legacy.json"
        rm_legacy_base.write_text(json.dumps(rm_legacy_doc), encoding="utf-8")
        result = verify(rm_legacy_base, rm_root, "--approved-delta", str(rm_delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("legacy manifest item", combined)
        self.assertIn("requires explicit macro_boundary", combined)

        # 8. Round 2 (Mistral P2 #3): malformed name-value trailing tokens & invalid cfg/cfg_attr predicates fail closed.
        for label, bad_attr in [
            ("nv-trailing-junk", '#[allow = "x" junk]'),
            ("cfg-attr-bad-pred", "#[cfg_attr(emit::selected(1), allow(dead_code))]"),
            ("cfg-bad-pred", "#[cfg(emit::selected(1))]"),
        ]:
            with self.subTest(malformed_attr=label):
                mroot = self.root / f"proc-attr-{label}"
                write(
                    mroot,
                    "src/store/ladybug.rs",
                    f"{bad_attr}\nfn first() {{}}\nfn answer() -> i32 {{ selected!() }}\nfn second() {{}}\n",
                )
                mbase = self.root / f"proc-attr-{label}.json"
                self.assertEqual(inventory(mroot, mbase).returncode, 0, label)
                write(
                    mroot,
                    "src/store/ladybug.rs",
                    f"fn second() {{}}\nfn answer() -> i32 {{ selected!() }}\n{bad_attr}\nfn first() {{}}\n",
                )
                result = verify(mbase, mroot)
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "macro-sensitive declaration order",
                    result.stdout + result.stderr,
                    label,
                )

        valid_cfg_root = self.root / "proc-attr-valid-cfg"
        write(
            valid_cfg_root,
            "src/store/ladybug.rs",
            '#[doc = "hi"]\nfn first() {}\n'
            '#[cfg(any(test, feature = "x"))]\nfn second() {}\n'
            "#[cfg_attr(not(test), allow(dead_code))]\nfn third() {}\n"
            "#[cfg_attr(all(),)]\nfn fourth() {}\n"
            "fn answer() {}\n",
        )
        valid_cfg_base = self.root / "proc-attr-valid-cfg.json"
        self.assertEqual(inventory(valid_cfg_root, valid_cfg_base).returncode, 0)
        write(
            valid_cfg_root,
            "src/store/ladybug.rs",
            "fn answer() {}\n"
            "#[cfg_attr(all(),)]\nfn fourth() {}\n"
            "#[cfg_attr(not(test), allow(dead_code))]\nfn third() {}\n"
            '#[cfg(any(test, feature = "x"))]\nfn second() {}\n'
            '#[doc = "hi"]\nfn first() {}\n',
        )
        result = verify(valid_cfg_base, valid_cfg_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # 9. All derive and shadowable prelude attribute forms fail closed as macro boundaries.
        for label, attr, decl in [
            ("core-derive-debug", "#[core::derive(Debug)]", "struct A;"),
            ("abs-core-derive-clone", "#[::core::derive(Clone)]", "struct A;"),
            ("std-derive-debug", "#[std::derive(Debug)]", "struct A;"),
            ("abs-std-derive-partialeq", "#[::std::derive(PartialEq)]", "struct A;"),
            (
                "core-prelude-derive-debug",
                "#[core::prelude::rust_2021::derive(Debug)]",
                "struct A;",
            ),
            ("core-derive-custom", "#[core::derive(EmitSelected)]", "struct A;"),
        ]:
            with self.subTest(shadowable_derive=label):
                droot = self.root / f"proc-attr-{label}"
                write(
                    droot,
                    "src/store/ladybug.rs",
                    f"{attr}\n{decl}\nfn answer() -> i32 {{ selected!() }}\nstruct B;\n",
                )
                dbase = self.root / f"proc-attr-{label}.json"
                self.assertEqual(inventory(droot, dbase).returncode, 0, label)
                manifest = json.loads(dbase.read_text(encoding="utf-8"))
                a_item = next(i for i in manifest["items"] if i["key"] == "struct:store::ladybug::A")
                self.assertTrue(a_item["macro_boundary"], label)
                write(
                    droot,
                    "src/store/ladybug.rs",
                    f"struct B;\nfn answer() -> i32 {{ selected!() }}\n{attr}\n{decl}\n",
                )
                result = verify(dbase, droot)
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "macro-sensitive declaration order",
                    result.stdout + result.stderr,
                    label,
                )

        # 10. Round 3 (Mistral R2 P1): move-map module rename + child reorder.
        ren_inline_root = self.root / "proc-attr-mod-rename-inline"
        write(
            ren_inline_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\n"
            "mod a {\n"
            "    fn first() {}\n"
            "    fn answer() -> i32 { selected!() }\n"
            "    fn second() {}\n"
            "}\n",
        )
        ren_inline_base = self.root / "proc-attr-mod-rename-inline.json"
        self.assertEqual(inventory(ren_inline_root, ren_inline_base).returncode, 0)
        ren_inline_map = self.root / "proc-attr-mod-rename-inline-map.json"
        ren_inline_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "mod:store::ladybug::a": "mod:store::ladybug::b",
                        "fn:store::ladybug::a::first": "fn:store::ladybug::b::first",
                        "fn:store::ladybug::a::answer": "fn:store::ladybug::b::answer",
                        "fn:store::ladybug::a::second": "fn:store::ladybug::b::second",
                    }
                }
            ),
            encoding="utf-8",
        )
        write(
            ren_inline_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\n"
            "mod b {\n"
            "    fn first() {}\n"
            "    fn answer() -> i32 { selected!() }\n"
            "    fn second() {}\n"
            "}\n",
        )
        result = verify(ren_inline_base, ren_inline_root, "--move-map", str(ren_inline_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            ren_inline_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\n"
            "mod b {\n"
            "    fn second() {}\n"
            "    fn answer() -> i32 { selected!() }\n"
            "    fn first() {}\n"
            "}\n",
        )
        result = verify(ren_inline_base, ren_inline_root, "--move-map", str(ren_inline_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        ren_inline_legacy_doc = json.loads(ren_inline_base.read_text(encoding="utf-8"))
        for entry in ren_inline_legacy_doc["items"]:
            entry.pop("macro_boundary", None)
        ren_inline_legacy = self.root / "proc-attr-mod-rename-inline-legacy.json"
        ren_inline_legacy.write_text(json.dumps(ren_inline_legacy_doc), encoding="utf-8")
        result = verify(ren_inline_legacy, ren_inline_root, "--move-map", str(ren_inline_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        ren_ext_root = self.root / "proc-attr-mod-rename-ext"
        write(ren_ext_root, "src/store/ladybug.rs", "#[emit::selected(1)] mod a;\n")
        write(
            ren_ext_root,
            "src/store/ladybug/a.rs",
            "fn first() {}\nfn answer() -> i32 { selected!() }\nfn second() {}\n",
        )
        ren_ext_base = self.root / "proc-attr-mod-rename-ext.json"
        self.assertEqual(inventory(ren_ext_root, ren_ext_base).returncode, 0)
        (ren_ext_root / "src/store/ladybug/a.rs").unlink()
        write(ren_ext_root, "src/store/ladybug.rs", "#[emit::selected(1)] mod b;\n")
        write(
            ren_ext_root,
            "src/store/ladybug/b.rs",
            "fn first() {}\nfn answer() -> i32 { selected!() }\nfn second() {}\n",
        )
        result = verify(ren_ext_base, ren_ext_root, "--move-map", str(ren_inline_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(
            ren_ext_root,
            "src/store/ladybug/b.rs",
            "fn second() {}\nfn answer() -> i32 { selected!() }\nfn first() {}\n",
        )
        result = verify(ren_ext_base, ren_ext_root, "--move-map", str(ren_inline_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        ren_gc_root = self.root / "proc-attr-mod-rename-gc"
        write(
            ren_gc_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\n"
            "mod a {\n"
            "    mod sub {\n"
            "        fn first() {}\n"
            "        fn answer() -> i32 { selected!() }\n"
            "        fn second() {}\n"
            "    }\n"
            "}\n",
        )
        ren_gc_base = self.root / "proc-attr-mod-rename-gc.json"
        self.assertEqual(inventory(ren_gc_root, ren_gc_base).returncode, 0)
        ren_gc_map = self.root / "proc-attr-mod-rename-gc-map.json"
        ren_gc_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "mod:store::ladybug::a": "mod:store::ladybug::b",
                        "mod:store::ladybug::a::sub": "mod:store::ladybug::b::sub2",
                        "fn:store::ladybug::a::sub::first": "fn:store::ladybug::b::sub2::first",
                        "fn:store::ladybug::a::sub::answer": "fn:store::ladybug::b::sub2::answer",
                        "fn:store::ladybug::a::sub::second": "fn:store::ladybug::b::sub2::second",
                    }
                }
            ),
            encoding="utf-8",
        )
        write(
            ren_gc_root,
            "src/store/ladybug.rs",
            "#[emit::selected(1)]\n"
            "mod b {\n"
            "    mod sub2 {\n"
            "        fn second() {}\n"
            "        fn answer() -> i32 { selected!() }\n"
            "        fn first() {}\n"
            "    }\n"
            "}\n",
        )
        result = verify(ren_gc_base, ren_gc_root, "--move-map", str(ren_gc_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        # 11. Round 3 (Mistral R2 P2): strict Rust cfg predicate grammar.
        for label, bad_attr in [
            ("cfg-num", "#[cfg(feature = 1)]"),
            ("cfg-char", "#[cfg(feature = 'a')]"),
            ("cfg-bool", "#[cfg(feature = true)]"),
            ("cfg-bstr", '#[cfg(feature = b"x")]'),
            ("cfg-not-trailing-comma", "#[cfg(not(a,))]"),
            ("cfg-attr-num", "#[cfg_attr(feature = 1, allow(dead_code))]"),
        ]:
            with self.subTest(bad_cfg=label):
                croot = self.root / f"proc-attr-{label}"
                write(
                    croot,
                    "src/store/ladybug.rs",
                    f"{bad_attr}\nfn first() {{}}\nfn answer() -> i32 {{ selected!() }}\nfn second() {{}}\n",
                )
                cbase = self.root / f"proc-attr-{label}.json"
                self.assertEqual(inventory(croot, cbase).returncode, 0, label)
                write(
                    croot,
                    "src/store/ladybug.rs",
                    f"fn second() {{}}\nfn answer() -> i32 {{ selected!() }}\n{bad_attr}\nfn first() {{}}\n",
                )
                result = verify(cbase, croot)
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "macro-sensitive declaration order",
                    result.stdout + result.stderr,
                    label,
                )

        # 12. Round 3 (Mistral R2 P2/P3): raw string cfg values and raw all/any/not pass.
        raw_cfg_root = self.root / "proc-attr-raw-cfg-ok"
        write(
            raw_cfg_root,
            "src/store/ladybug.rs",
            '#[cfg(feature = r#"x"#)]\nfn first() {}\n'
            "#[cfg(r#all(r#test))]\nfn second() {}\n"
            '#[cfg(r#any(r#unix, r#feature = "x"))]\nfn third() {}\n'
            "#[cfg(r#not(r#test))]\nfn fourth() {}\n"
            "fn answer() {}\n",
        )
        raw_cfg_base = self.root / "proc-attr-raw-cfg-ok.json"
        self.assertEqual(inventory(raw_cfg_root, raw_cfg_base).returncode, 0)
        write(
            raw_cfg_root,
            "src/store/ladybug.rs",
            "fn answer() {}\n"
            "#[cfg(r#not(r#test))]\nfn fourth() {}\n"
            '#[cfg(r#any(r#unix, r#feature = "x"))]\nfn third() {}\n'
            "#[cfg(r#all(r#test))]\nfn second() {}\n"
            '#[cfg(feature = r#"x"#)]\nfn first() {}\n',
        )
        result = verify(raw_cfg_base, raw_cfg_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_enclosing_module_order_controls_pass(self) -> None:
        a_source = "macro_rules! pick { () => { 1 }; }\n"
        b_source = "macro_rules! pick { () => { 2 }; }\n"
        external_source = (
            "#[macro_use] mod a;\n"
            "struct S;\n"
            "impl S { fn selected() -> i32 { pick!() } }\n"
            "#[macro_use] mod b;\n"
        )
        external_root = self.root / "order-external-control"
        write(external_root, "src/store/ladybug/a.rs", a_source)
        write(external_root, "src/store/ladybug/b.rs", b_source)
        write(external_root, "src/store/ladybug.rs", external_source)
        base = self.root / "order-external-base.json"
        self.assertEqual(inventory(external_root, base).returncode, 0)
        result = verify(base, external_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        inline_root = self.root / "order-inline-control"
        inline_source = (
            "#[macro_use]\n"
            "mod a {\n"
            "    macro_rules! pick { () => { 1 }; }\n"
            "}\n"
            "struct S;\n"
            "impl S { fn selected() -> i32 { pick!() } }\n"
            "#[macro_use]\n"
            "mod b {\n"
            "    macro_rules! pick { () => { 2 }; }\n"
            "}\n"
        )
        write(inline_root, "src/store/ladybug.rs", inline_source)
        base = self.root / "order-inline-base.json"
        self.assertEqual(inventory(inline_root, base).returncode, 0)
        result = verify(base, inline_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        write(inline_root, "src/store/ladybug.rs", external_source)
        write(inline_root, "src/store/ladybug/a.rs", a_source)
        write(inline_root, "src/store/ladybug/b.rs", b_source)
        result = verify(base, inline_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_manifest_module_field_validation_and_legacy_fallback(self) -> None:
        write(self.root, "src/store/ladybug.rs", "fn a() { 1 }\n")
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        doc = json.loads(base.read_text(encoding="utf-8"))
        for item in doc["items"]:
            self.assertEqual(item.get("module"), "store::ladybug")

        malformed = self.root / "malformed-module.json"
        bad_doc = json.loads(base.read_text(encoding="utf-8"))
        bad_doc["items"][0]["module"] = 7
        malformed.write_text(json.dumps(bad_doc), encoding="utf-8")
        result = verify(malformed, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("invalid module", result.stderr.lower())

        legacy = self.root / "legacy.json"
        legacy_doc = json.loads(base.read_text(encoding="utf-8"))
        for item in legacy_doc["items"]:
            item.pop("module", None)
        legacy.write_text(json.dumps(legacy_doc), encoding="utf-8")
        result = verify(legacy, self.root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        for label, source in [
            (
                "legacy qualified macro_call",
                "tokio::task_local! { static T: i32; }\nfn answer() -> i32 { 1 }\n",
            ),
            (
                "legacy impl",
                "struct S;\nimpl S { fn selected() -> i32 { 1 } }\n",
            ),
        ]:
            case_root = self.root / label.replace(" ", "-")
            write(case_root, "src/store/ladybug.rs", source)
            case_base = self.root / f"{label.replace(' ', '-')}.json"
            self.assertEqual(inventory(case_root, case_base).returncode, 0, label)
            case_doc = json.loads(case_base.read_text(encoding="utf-8"))
            for item in case_doc["items"]:
                item.pop("module", None)
            case_legacy = self.root / f"{label.replace(' ', '-')}-legacy.json"
            case_legacy.write_text(json.dumps(case_doc), encoding="utf-8")
            result = verify(case_legacy, case_root)
            self.assertNotEqual(
                result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
            )
            self.assertIn(
                "explicit module",
                (result.stdout + result.stderr).lower(),
                label,
            )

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

    def test_approved_delta_allows_exact_declared_changes_and_additions(self) -> None:
        write(self.root, "src/store/ladybug.rs", "fn a() { 1 }\nfn b() { 2 }\n")
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        base_hashes = item_hashes(base)

        write(
            self.root,
            "src/store/ladybug.rs",
            "fn a() { 1 }\nfn b() { 3 }\nfn c() { 4 }\n",
        )
        current = self.root / "current.json"
        self.assertEqual(inventory(self.root, current).returncode, 0)
        current_hashes = item_hashes(current)
        delta = self.root / "delta.json"
        write_delta(
            delta,
            {
                "schema_version": 1,
                "additions": [
                    {
                        "key": "fn:store::ladybug::c",
                        "hash": current_hashes["fn:store::ladybug::c"],
                    }
                ],
                "changes": [
                    {
                        "key": "fn:store::ladybug::b",
                        "base_hash": base_hashes["fn:store::ladybug::b"],
                        "head_hash": current_hashes["fn:store::ladybug::b"],
                    }
                ],
            },
        )
        result = verify(base, self.root, "--approved-delta", str(delta))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")

        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        combined = (result.stdout + result.stderr).lower()
        self.assertIn("changed", combined)
        self.assertIn("unexpected", combined)

    def test_approved_delta_rejects_undeclared_stale_and_mismatched_entries(
        self,
    ) -> None:
        base_source = "fn a() { 1 }\nfn b() { 2 }\n"
        write(self.root, "src/store/ladybug.rs", base_source)
        base = self.root / "base.json"
        self.assertEqual(inventory(self.root, base).returncode, 0)
        base_hashes = item_hashes(base)

        def write_current(text: str) -> dict[str, str]:
            write(self.root, "src/store/ladybug.rs", text)
            current = self.root / "current.json"
            self.assertEqual(inventory(self.root, current).returncode, 0)
            return item_hashes(current)

        delta = self.root / "delta.json"
        current_hashes = write_current(
            "fn a() { 1 }\nfn b() { 3 }\nfn c() { 4 }\nfn d() { 5 }\n"
        )
        change_b = {
            "key": "fn:store::ladybug::b",
            "base_hash": base_hashes["fn:store::ladybug::b"],
            "head_hash": current_hashes["fn:store::ladybug::b"],
        }
        addition_c = {
            "key": "fn:store::ladybug::c",
            "hash": current_hashes["fn:store::ladybug::c"],
        }
        write_delta(
            delta,
            {"schema_version": 1, "additions": [addition_c], "changes": [change_b]},
        )
        result = verify(base, self.root, "--approved-delta", str(delta))
        self.assertNotEqual(result.returncode, 0)
        combined = (result.stdout + result.stderr).lower()
        self.assertIn("unexpected", combined)
        self.assertIn("fn:store::ladybug::d", combined)

        current_hashes = write_current("fn a() { 1 }\nfn b() { 3 }\nfn c() { 4 }\n")
        cases = [
            (
                "addition-hash-mismatch",
                {
                    "schema_version": 1,
                    "additions": [
                        {"key": "fn:store::ladybug::c", "hash": "0" * 64}
                    ],
                    "changes": [change_b],
                },
                "hash mismatch",
            ),
            (
                "change-base-hash-mismatch",
                {
                    "schema_version": 1,
                    "additions": [addition_c],
                    "changes": [
                        {
                            "key": "fn:store::ladybug::b",
                            "base_hash": "0" * 64,
                            "head_hash": change_b["head_hash"],
                        }
                    ],
                },
                "base hash mismatch",
            ),
            (
                "change-head-hash-mismatch",
                {
                    "schema_version": 1,
                    "additions": [addition_c],
                    "changes": [
                        {
                            "key": "fn:store::ladybug::b",
                            "base_hash": change_b["base_hash"],
                            "head_hash": "0" * 64,
                        }
                    ],
                },
                "head hash mismatch",
            ),
            (
                "unmatched-addition",
                {
                    "schema_version": 1,
                    "additions": [
                        {"key": "fn:store::ladybug::missing", "hash": "0" * 64}
                    ],
                    "changes": [change_b],
                },
                "unmatched approved-delta addition",
            ),
            (
                "unmatched-change",
                {
                    "schema_version": 1,
                    "additions": [addition_c],
                    "changes": [
                        {
                            "key": "fn:store::ladybug::missing",
                            "base_hash": "0" * 64,
                            "head_hash": "0" * 64,
                        }
                    ],
                },
                "not in base manifest",
            ),
            (
                "addition-targets-base-item",
                {
                    "schema_version": 1,
                    "additions": [
                        {
                            "key": "fn:store::ladybug::a",
                            "hash": current_hashes["fn:store::ladybug::a"],
                        }
                    ],
                    "changes": [change_b],
                },
                "already in base",
            ),
            (
                "duplicate-addition",
                {
                    "schema_version": 1,
                    "additions": [addition_c, addition_c],
                    "changes": [change_b],
                },
                "duplicate approved-delta",
            ),
            (
                "duplicate-change",
                {
                    "schema_version": 1,
                    "additions": [addition_c],
                    "changes": [change_b, change_b],
                },
                "duplicate approved-delta",
            ),
            (
                "overlapping-addition-and-change",
                {
                    "schema_version": 1,
                    "additions": [
                        {
                            "key": "fn:store::ladybug::b",
                            "hash": change_b["head_hash"],
                        }
                    ],
                    "changes": [change_b],
                },
                "duplicate approved-delta",
            ),
            (
                "removals-field-rejected",
                {
                    "schema_version": 1,
                    "additions": [addition_c],
                    "changes": [change_b],
                    "removals": [{"key": "fn:store::ladybug::a"}],
                },
                "unknown fields",
            ),
            (
                "invalid-hash-format",
                {
                    "schema_version": 1,
                    "additions": [{"key": "fn:store::ladybug::c", "hash": "abc"}],
                    "changes": [change_b],
                },
                "invalid",
            ),
            (
                "missing-additions-field",
                {"schema_version": 1, "changes": [change_b]},
                "malformed approved-delta",
            ),
            (
                "schema-version-float",
                {
                    "schema_version": 1.0,
                    "additions": [addition_c],
                    "changes": [change_b],
                },
                "schema_version",
            ),
            (
                "schema-version-bool",
                {
                    "schema_version": True,
                    "additions": [addition_c],
                    "changes": [change_b],
                },
                "schema_version",
            ),
        ]
        for label, doc, expected in cases:
            with self.subTest(case=label):
                write_delta(delta, doc)
                result = verify(base, self.root, "--approved-delta", str(delta))
                self.assertNotEqual(result.returncode, 0)
                combined = (result.stdout + result.stderr).lower()
                self.assertIn(expected, combined)
                self.assertNotIn("traceback", combined)

        stale_hashes = write_current("fn a() { 1 }\nfn b() { 2 }\nfn c() { 4 }\n")
        write_delta(
            delta,
            {
                "schema_version": 1,
                "additions": [
                    {
                        "key": "fn:store::ladybug::c",
                        "hash": stale_hashes["fn:store::ladybug::c"],
                    }
                ],
                "changes": [change_b],
            },
        )
        result = verify(base, self.root, "--approved-delta", str(delta))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("stale", (result.stdout + result.stderr).lower())

        dropped_hashes = write_current("fn a() { 1 }\nfn c() { 4 }\n")
        write_delta(
            delta,
            {
                "schema_version": 1,
                "additions": [
                    {
                        "key": "fn:store::ladybug::c",
                        "hash": dropped_hashes["fn:store::ladybug::c"],
                    }
                ],
                "changes": [
                    {
                        "key": "fn:store::ladybug::b",
                        "base_hash": base_hashes["fn:store::ladybug::b"],
                        "head_hash": change_b["head_hash"],
                    }
                ],
            },
        )
        result = verify(base, self.root, "--approved-delta", str(delta))
        self.assertNotEqual(result.returncode, 0)
        combined = (result.stdout + result.stderr).lower()
        self.assertIn("missing", combined)
        self.assertIn("fn:store::ladybug::b", combined)

        delta.write_text("{not json", encoding="utf-8")
        result = verify(base, self.root, "--approved-delta", str(delta))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("error:", result.stderr)
        self.assertNotIn("traceback", result.stderr.lower())
        delta.write_bytes(b"\xff\xfe")
        result = verify(base, self.root, "--approved-delta", str(delta))
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(result.stderr.startswith("error:"), result.stderr)
        self.assertNotIn("traceback", result.stderr.lower())
        result = verify(
            base, self.root, "--approved-delta", str(self.root / "missing-delta.json")
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("error:", result.stderr)

    def test_m1_guard_delta_is_pinned(self) -> None:
        """A regenerated M1 delta must not approve itself: its bytes are pinned."""
        self.assertEqual(
            hashlib.sha256(M1_GUARD_DELTA_PATH.read_bytes()).hexdigest(),
            EXPECTED_M1_GUARD_DELTA_SHA256,
            "the M1 delta changed; review it, then update the pin",
        )

    def test_verify_clean_base_with_m0_guard_delta_passes_at_m0_head_tree(self) -> None:
        skip_if_shallow_clone_missing_commit(
            self,
            BASELINE_COMMIT,
            "compare the current tree against the clean M0 baseline",
        )
        delta_path = M0_GUARD_DELTA_ARTIFACT
        self.assertTrue(delta_path.is_file(), f"missing M0 guard delta: {delta_path}")
        delta = load_strict_json(delta_path)
        self.assertEqual(delta["schema_version"], 1)
        self.assertEqual(delta["issue"], 858)
        self.assertEqual(delta["base_commit"], BASELINE_COMMIT)
        self.assertIsInstance(delta["additions"], list)
        self.assertIsInstance(delta["changes"], list)
        self.assertTrue(delta["additions"])
        self.assertTrue(delta["changes"])
        self.assertEqual(
            len(delta["additions"]), EXPECTED_M0_GUARD_DELTA_ADDITIONS
        )
        self.assertEqual(len(delta["changes"]), EXPECTED_M0_GUARD_DELTA_CHANGES)
        if EXPECTED_M0_GUARD_DELTA_SHA256 is not None:
            self.assertEqual(
                hashlib.sha256(delta_path.read_bytes()).hexdigest(),
                EXPECTED_M0_GUARD_DELTA_SHA256,
            )
        self.assertEqual(
            set(delta) - {"issue", "milestone", "base_commit", "description"},
            {"schema_version", "additions", "changes", "upstream"},
        )
        for entry in delta["additions"]:
            self.assertEqual(set(entry), {"key", "hash"})
            self.assertRegex(entry["hash"], r"\A[0-9a-f]{64}\Z")
            self.assertIn(":store::ladybug::tests::", entry["key"])
        for entry in delta["changes"]:
            self.assertEqual(set(entry), {"key", "base_hash", "head_hash"})
            self.assertRegex(entry["base_hash"], r"\A[0-9a-f]{64}\Z")
            self.assertRegex(entry["head_hash"], r"\A[0-9a-f]{64}\Z")
            self.assertNotEqual(entry["base_hash"], entry["head_hash"])
            self.assertIn(":store::ladybug::tests::", entry["key"])
        self.assertEqual(
            [entry["key"] for entry in delta["additions"]],
            sorted(entry["key"] for entry in delta["additions"]),
        )
        self.assertEqual(
            [entry["key"] for entry in delta["changes"]],
            sorted(entry["key"] for entry in delta["changes"]),
        )

        upstream = delta["upstream"]
        self.assertEqual(
            set(upstream),
            {"commit", "additions", "changes", "renames", "drops"},
        )
        self.assertRegex(upstream["commit"], r"\A[0-9a-f]{40}\Z")
        self.assertEqual(
            len(upstream["additions"]), EXPECTED_M0_UPSTREAM_ADDITIONS
        )
        self.assertEqual(len(upstream["changes"]), EXPECTED_M0_UPSTREAM_CHANGES)
        self.assertEqual(len(upstream["renames"]), EXPECTED_M0_UPSTREAM_RENAMES)
        self.assertEqual(len(upstream["drops"]), EXPECTED_M0_UPSTREAM_DROPS)
        self.assertEqual(
            [entry["key"] for entry in upstream["additions"]],
            sorted(entry["key"] for entry in upstream["additions"]),
        )
        self.assertEqual(
            [entry["key"] for entry in upstream["changes"]],
            sorted(entry["key"] for entry in upstream["changes"]),
        )
        self.assertEqual(
            [entry["from"] for entry in upstream["renames"]],
            sorted(entry["from"] for entry in upstream["renames"]),
        )
        self.assertEqual(
            [entry["key"] for entry in upstream["drops"]],
            sorted(entry["key"] for entry in upstream["drops"]),
        )
        for entry in upstream["renames"]:
            self.assertEqual(set(entry), {"from", "to", "from_hash", "to_hash"})
            self.assertRegex(entry["from_hash"], r"\A[0-9a-f]{64}\Z")
            self.assertRegex(entry["to_hash"], r"\A[0-9a-f]{64}\Z")
            self.assertNotEqual(entry["from"], entry["to"])
        for entry in upstream["drops"]:
            self.assertEqual(set(entry), {"key", "hash"})
            self.assertRegex(entry["hash"], r"\A[0-9a-f]{64}\Z")

        with tempfile.TemporaryDirectory() as tmp:
            clean_root = Path(tmp)
            write(
                clean_root,
                "src/store/ladybug.rs",
                git_show_bytes(BASELINE_COMMIT, "src/store/ladybug.rs").decode(
                    "utf-8"
                ),
            )
            # M1 changes the live tree on purpose, so the M0 delta is proven
            # against the merged M0 head, the tree it was written for.
            m0_root = clean_root / "m0-head"
            write(
                m0_root,
                "src/store/ladybug.rs",
                git_show_bytes(M0_HEAD_COMMIT, "src/store/ladybug.rs").decode(
                    "utf-8"
                ),
            )
            base = clean_root / "base.json"
            self.assertEqual(inventory(clean_root, base).returncode, 0)
            result = verify(
                base, m0_root, "--approved-delta", str(delta_path)
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(result.stderr, "")

            result = verify(base, m0_root)
            self.assertNotEqual(result.returncode, 0)
            combined = (result.stdout + result.stderr).lower()
            self.assertIn("changed", combined)
            self.assertIn("unexpected", combined)

            tampered = json.loads(delta_path.read_text(encoding="utf-8"))
            tampered["additions"][0]["hash"] = "0" * 64
            bad_delta = clean_root / "tampered-delta.json"
            write_delta(bad_delta, tampered)
            result = verify(
                base, m0_root, "--approved-delta", str(bad_delta)
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("hash", (result.stdout + result.stderr).lower())

            mutated_root = clean_root / "mutated-root"
            current_source = (
                m0_root / "src/store/ladybug.rs"
            ).read_text(encoding="utf-8")
            write(
                mutated_root,
                "src/store/ladybug.rs",
                current_source + "\nfn unrelated_mutation() {}\n",
            )
            result = verify(
                base, mutated_root, "--approved-delta", str(delta_path)
            )
            self.assertNotEqual(result.returncode, 0)
            combined = (result.stdout + result.stderr).lower()
            self.assertIn("unexpected", combined)
            self.assertIn("unrelated_mutation", combined)

    def test_upstream_delta_authorizes_main_drift(self) -> None:
        base_root = self.root / "upstream-base"
        write(
            base_root,
            "src/store/ladybug.rs",
            "use std::fmt;\nuse std::io;\nfn old_name() -> i32 { 1 }\nfn gone() {}\n",
        )
        base = self.root / "upstream-base.json"
        self.assertEqual(inventory(base_root, base).returncode, 0)
        base_items = {
            item["key"]: item for item in load_strict_json(base)["items"]
        }
        cur = self.root / "upstream-cur.json"
        write(
            base_root,
            "src/store/ladybug.rs",
            "use std::fmt;\nuse std::io;\nfn new_name() -> i32 { 2 }\n",
        )
        self.assertEqual(inventory(base_root, cur).returncode, 0)
        cur_items = {
            item["key"]: item for item in load_strict_json(cur)["items"]
        }
        old_key = "fn:store::ladybug::old_name"
        new_key = "fn:store::ladybug::new_name"
        drop_key = "fn:store::ladybug::gone"
        rename = {
            "from": old_key,
            "to": new_key,
            "from_hash": base_items[old_key]["hash"],
            "to_hash": cur_items[new_key]["hash"],
        }

        def delta(**upstream: object) -> Path:
            path = self.root / f"upstream-delta-{len(list(self.root.iterdir()))}.json"
            path.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "additions": [],
                        "changes": [],
                        "upstream": {"commit": "a" * 40, **upstream},
                    }
                ),
                encoding="utf-8",
            )
            return path

        # 1. An upstream rename with content change is authorized.
        result = verify(base, base_root, "--approved-delta", str(delta(renames=[rename])))
        self.assertNotEqual(result.returncode, 0)  # drop still unauthorized
        drop = {"key": drop_key, "hash": base_items[drop_key]["hash"]}
        ok_delta = delta(renames=[rename], drops=[drop])
        result = verify(base, base_root, "--approved-delta", str(ok_delta))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # 2. Tampered rename hashes fail closed.
        bad = dict(rename, from_hash="0" * 64)
        result = verify(
            base, base_root, "--approved-delta", str(delta(renames=[bad], drops=[drop]))
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rename base hash mismatch", result.stdout + result.stderr)

        # 3. Ordered kinds cannot be authorized through the upstream section.
        use_key = "use:store::ladybug::import#1"
        use_rename = {
            "from": use_key,
            "to": "use:store::ladybug::import#2",
            "from_hash": base_items[use_key]["hash"],
            "to_hash": cur_items["use:store::ladybug::import#2"]["hash"],
        }
        result = verify(
            base,
            base_root,
            "--approved-delta",
            str(delta(renames=[use_rename], drops=[drop])),
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("ordered", result.stdout + result.stderr)

        # 4. A drop whose key is still present is stale.
        stale = {"key": use_key, "hash": base_items[use_key]["hash"]}
        result = verify(
            base, base_root, "--approved-delta", str(delta(renames=[rename], drops=[stale]))
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("stale approved-delta upstream drop", result.stdout + result.stderr)

        # 5. The upstream section requires a commit.
        no_commit = self.root / "upstream-no-commit.json"
        no_commit.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "additions": [],
                    "changes": [],
                    "upstream": {"renames": [rename], "drops": [drop]},
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, base_root, "--approved-delta", str(no_commit))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("requires a non-empty commit", result.stdout + result.stderr)

        # 6. Upstream additions may not overlap the M0 additions list.
        overlap = self.root / "upstream-overlap.json"
        overlap.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "additions": [
                        {"key": new_key, "hash": cur_items[new_key]["hash"]}
                    ],
                    "changes": [],
                    "upstream": {
                        "commit": "a" * 40,
                        "additions": [
                            {"key": new_key, "hash": cur_items[new_key]["hash"]}
                        ],
                        "drops": [drop],
                    },
                }
            ),
            encoding="utf-8",
        )
        result = verify(base, base_root, "--approved-delta", str(overlap))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("overlaps top-level additions", result.stdout + result.stderr)

    def test_upstream_delta_cannot_hide_macro_scope_changes(self) -> None:
        macro_a = "macro_rules! pick { () => { 1 }; }\n"
        base_src = "#[macro_use] mod a;\nfn selected() -> i32 { pick!() }\n"
        commit = "12f924937a629bee55f250d4aa48855320e6ccba"

        def make(name: str, body: str) -> Path:
            root = self.root / name
            write(root, "src/store/ladybug.rs", base_src)
            write(root, "src/store/ladybug/a.rs", macro_a)
            out = self.root / f"{name}-base.json"
            self.assertEqual(inventory(root, out).returncode, 0)
            write(root, "src/store/ladybug.rs", body)
            return root

        def items(path: Path) -> dict:
            return {i["key"]: i for i in load_strict_json(path)["items"]}

        def delta(name: str, **upstream: object) -> Path:
            doc = {
                "schema_version": 1,
                "additions": [],
                "changes": [],
                "upstream": {"commit": commit, **upstream},
            }
            path = self.root / f"{name}-delta.json"
            path.write_text(json.dumps(doc), encoding="utf-8")
            return path

        # 1. An approved #[macro_use] mod addition must not mask the scope change.
        add_root = make(
            "r6-add",
            "#[macro_use] mod a;\n#[macro_use] mod b;\nfn selected() -> i32 { pick!() }\n",
        )
        write(add_root, "src/store/ladybug/b.rs", "macro_rules! pick { () => { 2 }; }\n")
        add_base = self.root / "r6-add-base.json"
        add_cur = self.root / "r6-add-cur.json"
        self.assertEqual(inventory(add_root, add_cur).returncode, 0)
        add_items = items(add_cur)
        add_delta = delta(
            "r6-add",
            additions=[
                {
                    "key": "mod:store::ladybug::b",
                    "hash": add_items["mod:store::ladybug::b"]["hash"],
                }
            ],
        )
        result = verify(add_base, add_root, "--approved-delta", str(add_delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # 2. An approved drop of the only macro producer must still fail closed.
        drop_root = make("r6-drop", "fn selected() -> i32 { pick!() }\n")
        (drop_root / "src/store/ladybug/a.rs").unlink()
        drop_base = self.root / "r6-drop-base.json"
        drop_items = items(drop_base)
        drop_delta = delta(
            "r6-drop",
            drops=[
                {
                    "key": "mod:store::ladybug::a",
                    "hash": drop_items["mod:store::ladybug::a"]["hash"],
                }
            ],
        )
        result = verify(drop_base, drop_root, "--approved-delta", str(drop_delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # 3. An approved rename that reorders a macro import must fail closed.
        ren_root = make(
            "r6-ren", "fn selected() -> i32 { pick!() }\n#[macro_use] mod b;\n"
        )
        (ren_root / "src/store/ladybug/a.rs").unlink()
        write(ren_root, "src/store/ladybug/b.rs", macro_a)
        ren_base = self.root / "r6-ren-base.json"
        ren_cur = self.root / "r6-ren-cur.json"
        self.assertEqual(inventory(ren_root, ren_cur).returncode, 0)
        ren_base_items = items(ren_base)
        ren_cur_items = items(ren_cur)
        ren_delta = delta(
            "r6-ren",
            renames=[
                {
                    "from": "mod:store::ladybug::a",
                    "to": "mod:store::ladybug::b",
                    "from_hash": ren_base_items["mod:store::ladybug::a"]["hash"],
                    "to_hash": ren_cur_items["mod:store::ladybug::b"]["hash"],
                }
            ],
        )
        result = verify(ren_base, ren_root, "--approved-delta", str(ren_delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # 4. Non-list upstream collections produce a diagnostic, not a traceback.
        null_additions = self.root / "r6-null-additions.json"
        null_additions.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "additions": [],
                    "changes": [],
                    "upstream": {"commit": commit, "additions": None},
                }
            ),
            encoding="utf-8",
        )
        result = verify(drop_base, self.root, "--approved-delta", str(null_additions))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("upstream additions must be a list", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

        # 5. The upstream commit must be a lowercase 40-hex sha.
        short_commit = self.root / "r6-short-commit.json"
        short_commit.write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "additions": [],
                    "changes": [],
                    "upstream": {"commit": "12f92493"},
                }
            ),
            encoding="utf-8",
        )
        result = verify(drop_base, self.root, "--approved-delta", str(short_commit))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("lowercase 40-hex sha", result.stderr)

        # 6. Approved renames may not swap two macro producers past each other.
        swap_root = self.root / "r6-swap"
        write(
            swap_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod a;\n#[macro_use] mod b;\nfn tail() -> i32 { 0 }\n",
        )
        write(swap_root, "src/store/ladybug/a.rs", macro_a)
        write(swap_root, "src/store/ladybug/b.rs", "macro_rules! pick2 { () => { 2 }; }\n")
        swap_base = self.root / "r6-swap-base.json"
        self.assertEqual(inventory(swap_root, swap_base).returncode, 0)
        write(
            swap_root,
            "src/store/ladybug.rs",
            "#[macro_use] mod c;\n#[macro_use] mod d;\nfn tail() -> i32 { 0 }\n",
        )
        (swap_root / "src/store/ladybug/a.rs").rename(swap_root / "src/store/ladybug/d.rs")
        (swap_root / "src/store/ladybug/b.rs").rename(swap_root / "src/store/ladybug/c.rs")
        swap_cur = self.root / "r6-swap-cur.json"
        self.assertEqual(inventory(swap_root, swap_cur).returncode, 0)
        swap_base_items = items(swap_base)
        swap_cur_items = items(swap_cur)
        swap_delta = delta(
            "r6-swap",
            renames=[
                {
                    "from": "mod:store::ladybug::a",
                    "to": "mod:store::ladybug::d",
                    "from_hash": swap_base_items["mod:store::ladybug::a"]["hash"],
                    "to_hash": swap_cur_items["mod:store::ladybug::d"]["hash"],
                },
                {
                    "from": "mod:store::ladybug::b",
                    "to": "mod:store::ladybug::c",
                    "from_hash": swap_base_items["mod:store::ladybug::b"]["hash"],
                    "to_hash": swap_cur_items["mod:store::ladybug::c"]["hash"],
                },
            ],
        )
        result = verify(swap_base, swap_root, "--approved-delta", str(swap_delta))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("declaration order", result.stdout + result.stderr)

        # 7. Module attributes decide ignorability via the scanner's
        #    macro_boundary flag, not a literal `macro_use` token search.
        for slug, attr, expect_open in [
            ("plain-mod", "mod b;", True),
            ("cfg-macro-use", "#[cfg(macro_use)] mod b;", True),
            ("cfg-test", "#[cfg(test)] mod b;", True),
            ("raw-macro-use", "#[r#macro_use] mod b;", False),
            ("custom-attr", "#[unknown_attribute_macro] mod b;", False),
        ]:
            with self.subTest(mod_attr=slug):
                mod_root = self.root / f"r7-mod-{slug}"
                write(
                    mod_root,
                    "src/store/ladybug.rs",
                    "#[macro_use] mod a;\nfn selected() -> i32 { pick!() }\n",
                )
                write(mod_root, "src/store/ladybug/a.rs", macro_a)
                mod_base = self.root / f"r7-mod-{slug}-base.json"
                self.assertEqual(inventory(mod_root, mod_base).returncode, 0)
                write(
                    mod_root,
                    "src/store/ladybug.rs",
                    f"#[macro_use] mod a;\n{attr}\nfn selected() -> i32 {{ pick!() }}\n",
                )
                write(mod_root, "src/store/ladybug/b.rs", "pub fn helper() -> i32 { 7 }\n")
                mod_cur = self.root / f"r7-mod-{slug}-cur.json"
                self.assertEqual(inventory(mod_root, mod_cur).returncode, 0)
                mod_items = items(mod_cur)
                mod_adds = [
                    {"key": key, "hash": mod_items[key]["hash"]}
                    for key in sorted(mod_items)
                    if key.startswith(
                        ("mod:store::ladybug::b", "fn:store::ladybug::b")
                    )
                ]
                mod_delta = delta("r7-mod-" + slug, additions=mod_adds)
                result = verify(mod_base, mod_root, "--approved-delta", str(mod_delta))
                if expect_open:
                    self.assertEqual(
                        result.returncode, 0, f"{slug}: {result.stdout}{result.stderr}"
                    )
                else:
                    self.assertNotEqual(result.returncode, 0, slug)
                    self.assertIn(
                        "inherited macro scope", result.stdout + result.stderr, slug
                    )

        # 8. A child file's `#![macro_use]` inner attribute makes the module a
        #    boundary even when the mod item carries no attribute itself.
        for slug, child, expect_open in [
            ("inner-attr", "#![macro_use]\nmacro_rules! pick2 { () => { 2 }; }\n", False),
            ("plain-child", "pub fn helper() -> i32 { 7 }\n", True),
        ]:
            with self.subTest(child=slug):
                inner_root = self.root / f"r7-child-{slug}"
                write(
                    inner_root,
                    "src/store/ladybug.rs",
                    "#[macro_use] mod a;\nfn selected() -> i32 { pick!() }\n",
                )
                write(inner_root, "src/store/ladybug/a.rs", macro_a)
                inner_base = self.root / f"r7-child-{slug}-base.json"
                self.assertEqual(inventory(inner_root, inner_base).returncode, 0)
                write(
                    inner_root,
                    "src/store/ladybug.rs",
                    "#[macro_use] mod a;\nmod b;\nfn selected() -> i32 { pick!() }\n",
                )
                write(inner_root, "src/store/ladybug/b.rs", child)
                inner_cur = self.root / f"r7-child-{slug}-cur.json"
                self.assertEqual(inventory(inner_root, inner_cur).returncode, 0)
                inner_items = items(inner_cur)
                inner_adds = [
                    {"key": key, "hash": inner_items[key]["hash"]}
                    for key in sorted(inner_items)
                    if "::b::" in key or key == "mod:store::ladybug::b"
                ]
                inner_delta = delta("r7-child-" + slug, additions=inner_adds)
                result = verify(
                    inner_base, inner_root, "--approved-delta", str(inner_delta)
                )
                if expect_open:
                    self.assertEqual(
                        result.returncode, 0, f"{slug}: {result.stdout}{result.stderr}"
                    )
                else:
                    self.assertNotEqual(result.returncode, 0, slug)
                    self.assertIn(
                        "inherited macro scope", result.stdout + result.stderr, slug
                    )

    def test_upstream_delta_pin_resolves_to_a_commit(self) -> None:
        delta = load_strict_json(M0_GUARD_DELTA_ARTIFACT)
        pin = delta["upstream"]["commit"]
        self.assertNotEqual(pin, "0" * 40)
        skip_if_shallow_clone_missing_commit(
            self, pin, "verify the approved-delta upstream commit pin"
        )
        result = subprocess.run(
            ["git", "cat-file", "-t", pin],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, f"upstream pin {pin} does not resolve")
        self.assertEqual(
            result.stdout.strip(),
            "commit",
            f"upstream pin {pin} is a {result.stdout.strip()}, not a commit",
        )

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
        self.assertNotEqual(b_hash, reindented_hash)
        crlf_path = self.root / "src/store/ladybug.rs"
        crlf_path.write_bytes(
            source.replace("/**\n * Block doc.\n */", "/**\r\n * Block doc.\r\n */").encode(
                "utf-8"
            )
        )
        crlf_manifest = self.root / "crlf.json"
        self.assertEqual(inventory(self.root, crlf_manifest).returncode, 0)
        crlf_doc = json.loads(crlf_manifest.read_text(encoding="utf-8"))
        crlf_hash = next(
            i["hash"] for i in crlf_doc["items"] if i["key"] == "fn:store::ladybug::b"
        )
        self.assertEqual(b_hash, crlf_hash)
        triple_star = "/***/\n/*** not a doc */\n" + source
        write(self.root, "src/store/ladybug.rs", triple_star)
        triple_manifest = self.root / "triple.json"
        self.assertEqual(inventory(self.root, triple_manifest).returncode, 0)
        triple_doc = json.loads(triple_manifest.read_text(encoding="utf-8"))
        triple_match_hash = next(
            i["hash"] for i in triple_doc["items"] if i["key"] == "fn:store::ladybug::r#match"
        )
        orig_match_hash = next(
            i["hash"] for i in base_doc["items"] if i["key"] == "fn:store::ladybug::r#match"
        )
        self.assertEqual(orig_match_hash, triple_match_hash)
        write(
            self.root,
            "src/store/ladybug.rs",
            source.replace(r"'\x7f'", r"'\x7e'"),
        )
        result = verify(base, self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changed", (result.stdout + result.stderr).lower())

    def test_shadowable_derives_and_prelude_macros_enforce_macro_boundary(self) -> None:
        # Codex Review 13.1 exact repro: imported proc-derive named Debug.
        repro_root = self.root / "shadow-derive-repro"
        write(
            repro_root,
            "src/store/ladybug.rs",
            "use emit::Debug;\n"
            "#[derive(Debug)]\n"
            "struct First;\n"
            "fn answer() -> i32 { selected!() }\n"
            "#[derive(Debug)]\n"
            "struct Second;\n",
        )
        repro_base = self.root / "shadow-derive-repro.json"
        self.assertEqual(inventory(repro_root, repro_base).returncode, 0)
        repro_doc = json.loads(repro_base.read_text(encoding="utf-8"))
        by_key = {item["key"]: item for item in repro_doc["items"]}
        self.assertTrue(by_key["struct:store::ladybug::First"]["macro_boundary"])
        self.assertTrue(by_key["struct:store::ladybug::Second"]["macro_boundary"])

        # Swapping First and Second around answer() fails macro-sensitive order.
        write(
            repro_root,
            "src/store/ladybug.rs",
            "use emit::Debug;\n"
            "#[derive(Debug)]\n"
            "struct Second;\n"
            "fn answer() -> i32 { selected!() }\n"
            "#[derive(Debug)]\n"
            "struct First;\n",
        )
        result = verify(repro_base, repro_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        # Moving answer() past Second fails inherited macro scope.
        write(
            repro_root,
            "src/store/ladybug.rs",
            "use emit::Debug;\n"
            "#[derive(Debug)]\n"
            "struct First;\n"
            "#[derive(Debug)]\n"
            "struct Second;\n"
            "fn answer() -> i32 { selected!() }\n",
        )
        result = verify(repro_base, repro_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("inherited macro scope", result.stdout + result.stderr)

        # Subtests across all shadowable derives, prelude macros, tool attrs,
        # raw-ident attrs, macro_use, and macro-bearing built-in attr args.
        cases = [
            ("derive-debug", "#[derive(Debug)]\nstruct First;", "#[derive(Debug)]\nstruct Second;", "struct:store::ladybug::First"),
            ("derive-core-fmt-debug", "#[derive(core::fmt::Debug)]\nstruct First;", "#[derive(core::fmt::Debug)]\nstruct Second;", "struct:store::ladybug::First"),
            ("core-derive-debug", "#[core::derive(Debug)]\nstruct First;", "#[core::derive(Debug)]\nstruct Second;", "struct:store::ladybug::First"),
            ("abs-core-derive-clone", "#[::core::derive(Clone)]\nstruct First;", "#[::core::derive(Clone)]\nstruct Second;", "struct:store::ladybug::First"),
            ("std-derive-debug", "#[std::derive(Debug)]\nstruct First;", "#[std::derive(Debug)]\nstruct Second;", "struct:store::ladybug::First"),
            ("abs-std-derive-partialeq", "#[::std::derive(PartialEq)]\nstruct First;", "#[::std::derive(PartialEq)]\nstruct Second;", "struct:store::ladybug::First"),
            ("core-prelude-derive", "#[core::prelude::rust_2021::derive(Debug)]\nstruct First;", "#[core::prelude::rust_2021::derive(Debug)]\nstruct Second;", "struct:store::ladybug::First"),
            ("cfg-attr-derive", "#[cfg_attr(all(), derive(Debug))]\nstruct First;", "#[cfg_attr(all(), derive(Debug))]\nstruct Second;", "struct:store::ladybug::First"),
            ("attr-test", "#[test]\nfn first() {}", "#[test]\nfn second() {}", "fn:store::ladybug::first"),
            ("attr-bench", "#[bench]\nfn first() {}", "#[bench]\nfn second() {}", "fn:store::ladybug::first"),
            ("attr-global-allocator", "#[global_allocator]\nstatic FIRST: i32 = 1;", "#[global_allocator]\nstatic SECOND: i32 = 2;", "static:store::ladybug::FIRST"),
            ("attr-alloc-error-handler", "#[alloc_error_handler]\nfn first() {}", "#[alloc_error_handler]\nfn second() {}", "fn:store::ladybug::first"),
            ("tool-diagnostic", '#[diagnostic::on_unimplemented(message = "x")]\ntrait First {}', '#[diagnostic::on_unimplemented(message = "y")]\ntrait Second {}', "trait:store::ladybug::First"),
            ("raw-allow", "#[r#allow(dead_code)]\nfn first() {}", "#[r#allow(dead_code)]\nfn second() {}", "fn:store::ladybug::first"),
            ("raw-inline", "#[r#inline]\nfn first() {}", "#[r#inline]\nfn second() {}", "fn:store::ladybug::first"),
            ("raw-unsafe-no-mangle", "#[r#unsafe(no_mangle)]\nfn first() {}", "#[r#unsafe(no_mangle)]\nfn second() {}", "fn:store::ladybug::first"),
            ("allow-bang", "#[allow(emit!())]\nfn first() {}", "#[allow(emit!())]\nfn second() {}", "fn:store::ladybug::first"),
            ("doc-bang", "#[doc = emit!()]\nfn first() {}", "#[doc = emit!()]\nfn second() {}", "fn:store::ladybug::first"),
            ("removed-unwind-bare", "#[unwind]\nfn first() {}", "#[unwind]\nfn second() {}", "fn:store::ladybug::first"),
            ("removed-unwind-arg", "#[unwind(allowed)]\nfn first() {}", "#[unwind(allowed)]\nfn second() {}", "fn:store::ladybug::first"),
            ("unstable-sanitize", "#[sanitize(address)]\nfn first() {}", "#[sanitize(address)]\nfn second() {}", "fn:store::ladybug::first"),
        ]
        for label, first_decl, second_decl, first_key in cases:
            with self.subTest(case=label):
                croot = self.root / f"mb-{label}"
                write(
                    croot,
                    "src/store/ladybug.rs",
                    f"{first_decl}\nfn answer() -> i32 {{ selected!() }}\n{second_decl}\n",
                )
                cbase = self.root / f"mb-{label}.json"
                self.assertEqual(inventory(croot, cbase).returncode, 0, label)
                cdoc = json.loads(cbase.read_text(encoding="utf-8"))
                c_first = next(i for i in cdoc["items"] if i["key"] == first_key)
                self.assertTrue(c_first["macro_boundary"], label)
                write(
                    croot,
                    "src/store/ladybug.rs",
                    f"{second_decl}\nfn answer() -> i32 {{ selected!() }}\n{first_decl}\n",
                )
                result = verify(cbase, croot)
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                self.assertIn(
                    "macro-sensitive declaration order",
                    result.stdout + result.stderr,
                    label,
                )

        # Imported proc-macro attribute named unwind (removed from rustc in 1.56).
        unwind_root = self.root / "mb-use-emit-unwind"
        write(
            unwind_root,
            "src/store/ladybug.rs",
            "use emit::unwind;\n"
            "#[unwind]\n"
            "fn first() {}\n"
            "fn answer() -> i32 { selected!() }\n"
            "#[unwind]\n"
            "fn second() {}\n",
        )
        unwind_base = self.root / "mb-use-emit-unwind.json"
        self.assertEqual(inventory(unwind_root, unwind_base).returncode, 0)
        unwind_doc = json.loads(unwind_base.read_text(encoding="utf-8"))
        unwind_by_key = {item["key"]: item for item in unwind_doc["items"]}
        self.assertTrue(unwind_by_key["fn:store::ladybug::first"]["macro_boundary"])
        self.assertTrue(unwind_by_key["fn:store::ladybug::second"]["macro_boundary"])
        write(
            unwind_root,
            "src/store/ladybug.rs",
            "use emit::unwind;\n"
            "#[unwind]\n"
            "fn second() {}\n"
            "fn answer() -> i32 { selected!() }\n"
            "#[unwind]\n"
            "fn first() {}\n",
        )
        result = verify(unwind_base, unwind_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        # #[macro_use] mod swapped across answer() fails macro-sensitive order;
        # #[macro_use] extern crate fails closed at inventory.
        mu_root = self.root / "mb-macro-use-mod"
        write(
            mu_root,
            "src/store/ladybug.rs",
            "#[macro_use]\nmod a {}\nfn answer() -> i32 { selected!() }\n",
        )
        mu_base = self.root / "mb-macro-use-mod.json"
        self.assertEqual(inventory(mu_root, mu_base).returncode, 0)
        mu_doc = json.loads(mu_base.read_text(encoding="utf-8"))
        mu_mod = next(i for i in mu_doc["items"] if i["key"] == "mod:store::ladybug::a")
        self.assertTrue(mu_mod["macro_boundary"])
        write(
            mu_root,
            "src/store/ladybug.rs",
            "fn answer() -> i32 { selected!() }\n#[macro_use]\nmod a {}\n",
        )
        result = verify(mu_base, mu_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("macro-sensitive declaration order", result.stdout + result.stderr)

        mu_ext_root = self.root / "mb-macro-use-extern"
        write(
            mu_ext_root,
            "src/store/ladybug.rs",
            "#[macro_use]\nextern crate foo;\nfn answer() -> i32 { selected!() }\n",
        )
        mu_ext_base = self.root / "mb-macro-use-extern.json"
        mu_ext_res = inventory(mu_ext_root, mu_ext_base)
        self.assertNotEqual(mu_ext_res.returncode, 0)
        self.assertIn(
            "unsupported top-level item", mu_ext_res.stdout + mu_ext_res.stderr
        )

    def test_doc_comment_payloads_preserve_exact_whitespace_and_lexing(self) -> None:
        # Codex Review 13.2 exact repro.
        repro_root = self.root / "doc-exact-repro"
        write(
            repro_root,
            "src/store/ladybug.rs",
            "/// one  two\n#[derive(FromDoc)]\nstruct Thing;\n",
        )
        repro_base = self.root / "doc-exact-repro.json"
        self.assertEqual(inventory(repro_root, repro_base).returncode, 0)
        write(
            repro_root,
            "src/store/ladybug.rs",
            "/// one two\n#[derive(FromDoc)]\nstruct Thing;\n",
        )
        result = verify(repro_base, repro_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("changed:", result.stdout + result.stderr)

        # Whitespace sensitivity across all four doc-comment forms.
        cases = [
            ("outer-line-double-space", "/// one  two\nstruct Thing;\n", "/// one two\nstruct Thing;\n", False),
            ("outer-line-tab", "/// one\ttwo\nstruct Thing;\n", "/// one two\nstruct Thing;\n", False),
            ("outer-line-trailing-space", "/// one \nstruct Thing;\n", "/// one\nstruct Thing;\n", False),
            ("outer-line-empty-vs-space", "///\nstruct Thing;\n", "/// \nstruct Thing;\n", False),
            ("inner-line-double-space", "//! one  two\nstruct Thing;\n", "//! one two\nstruct Thing;\n", True),
            ("outer-block-double-space", "/** one  two */\nstruct Thing;\n", "/** one two */\nstruct Thing;\n", False),
            ("inner-block-double-space", "/*! one  two */\nstruct Thing;\n", "/*! one two */\nstruct Thing;\n", True),
        ]
        for label, before, after, is_inner in cases:
            with self.subTest(doc_case=label):
                croot = self.root / f"doc-{label}"
                write(croot, "src/store/ladybug.rs", before)
                cbase = self.root / f"doc-{label}.json"
                self.assertEqual(inventory(croot, cbase).returncode, 0, label)
                write(croot, "src/store/ladybug.rs", after)
                result = verify(cbase, croot)
                self.assertNotEqual(
                    result.returncode, 0, f"{label}: {result.stdout}{result.stderr}"
                )
                combined = result.stdout + result.stderr
                if is_inner:
                    self.assertIn("missing:", combined, label)
                    self.assertIn("unexpected:", combined, label)
                else:
                    self.assertIn("changed:", combined, label)

        # CRLF vs LF produces identical hashes and passes verify for all four forms.
        crlf_root = self.root / "doc-crlf"
        lf_src = (
            "//! inner line  doc\n"
            "/*! inner block  doc */\n"
            "/// outer line  doc\n"
            "/** outer block  doc */\n"
            "struct Thing;\n"
        )
        crlf_src = lf_src.replace("\n", "\r\n")
        (crlf_root / "src/store").mkdir(parents=True, exist_ok=True)
        (crlf_root / "src/store/ladybug.rs").write_bytes(lf_src.encode("utf-8"))
        crlf_base = self.root / "doc-crlf.json"
        self.assertEqual(inventory(crlf_root, crlf_base).returncode, 0)
        (crlf_root / "src/store/ladybug.rs").write_bytes(crlf_src.encode("utf-8"))
        result = verify(crlf_base, crlf_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # Bare CR at EOF in an inner line doc comment is NOT stripped (key changes).
        bare_cr_root = self.root / "doc-bare-cr"
        (bare_cr_root / "src/store").mkdir(parents=True, exist_ok=True)
        (bare_cr_root / "src/store/ladybug.rs").write_bytes(b"//! trailing cr\r")
        bare_cr_base = self.root / "doc-bare-cr.json"
        self.assertEqual(inventory(bare_cr_root, bare_cr_base).returncode, 0)
        (bare_cr_root / "src/store/ladybug.rs").write_bytes(b"//! trailing cr")
        result = verify(bare_cr_base, bare_cr_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        combined = result.stdout + result.stderr
        self.assertIn("missing:", combined)
        self.assertIn("unexpected:", combined)

        # Embedded bare CR inside an outer doc comment is preserved.
        emb_cr_root = self.root / "doc-embedded-cr"
        (emb_cr_root / "src/store").mkdir(parents=True, exist_ok=True)
        (emb_cr_root / "src/store/ladybug.rs").write_bytes(b"/// one\rtwo\nstruct Thing;\n")
        emb_cr_base = self.root / "doc-embedded-cr.json"
        self.assertEqual(inventory(emb_cr_root, emb_cr_base).returncode, 0)
        (emb_cr_root / "src/store/ladybug.rs").write_bytes(b"/// onetwo\nstruct Thing;\n")
        result = verify(emb_cr_base, emb_cr_root)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("changed:", result.stdout + result.stderr)

        # Inline-to-external extraction still ignores indentation outside ///.
        ext_root = self.root / "doc-inline-ext"
        write(
            ext_root,
            "src/store/ladybug.rs",
            "mod m {\n    /// Item  doc.\n    fn f() {}\n}\n",
        )
        ext_base = self.root / "doc-inline-ext.json"
        self.assertEqual(inventory(ext_root, ext_base).returncode, 0)
        write(ext_root, "src/store/ladybug.rs", "mod m;\n")
        write(ext_root, "src/store/ladybug/m.rs", "/// Item  doc.\nfn f() {}\n")
        result = verify(ext_base, ext_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # /***/ and /*** not a doc */ are regular comments; editing them does not alter item hash.
        reg_root = self.root / "doc-regular-stars"
        write(
            reg_root,
            "src/store/ladybug.rs",
            "/***/\n/*** not a doc */\nstruct Thing;\n",
        )
        reg_base = self.root / "doc-regular-stars.json"
        self.assertEqual(inventory(reg_root, reg_base).returncode, 0)
        write(
            reg_root,
            "src/store/ladybug.rs",
            "/***/\n/*** edited regular comment */\nstruct Thing;\n",
        )
        result = verify(reg_base, reg_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_scanner_rejects_unclosed_lexemes_and_stray_delimiters(self) -> None:
        cases = [
            ("unclosed block comment", "/* nope\n"),
            ("unclosed string", 'fn a() { let s = "oops; }\n'),
            ("unclosed byte string", 'fn a() { let s = b"oops; }\n'),
            ("unclosed c string", 'fn a() { let s = c"oops; }\n'),
            ("unclosed raw string", 'fn a() { let s = r#"oops; }\n'),
            ("unclosed raw byte string", 'fn a() { let s = br#"oops; }\n'),
            ("unclosed raw c string", 'fn a() { let s = cr#"oops; }\n'),
            ("stray closing delimiter", "fn a() {}\n}\n"),
            ("malformed use declaration", "fn a() {}\nuse foo::bar\n"),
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

    def test_scanner_rejects_malformed_impl_declarations_without_bodies(self) -> None:
        for label, body in [
            ("semicolon", "fn keeps() {}\nimpl Foo;\n"),
            ("no braces at EOF", "fn keeps() {}\nimpl Foo\n"),
        ]:
            with self.subTest(label=label):
                write(self.root, "src/store/ladybug.rs", body)
                result = inventory(self.root, self.root / "manifest.json")
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("malformed impl", result.stderr.lower())
                self.assertNotIn("Traceback", result.stderr)
        write(
            self.root,
            "src/store/ladybug.rs",
            "fn keeps() {}\nimpl Foo {\n    fn one(&self) -> usize { 1 }\n}\n",
        )
        out = self.root / "manifest.json"
        result = inventory(self.root, out)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            keys(out),
            {"fn:store::ladybug::keeps", "impl:store::ladybug::Foo::one"},
        )

    def test_self_rooted_use_relocation_is_rejected(self) -> None:
        for slug, statement in [
            ("alias", "pub use self as d;\n"),
            ("braced-alias", "pub use {self as d};\n"),
            ("nested-alias", "pub use self::{self as d};\n"),
            ("self-rooted", "use self::inner as d;\n"),
        ]:
            with self.subTest(form=slug):
                root = self.root / f"self-relocate-{slug}"
                write(root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
                write(
                    root,
                    "src/store/ladybug/origin.rs",
                    statement + "fn inner() -> i32 { 1 }\n",
                )
                write(root, "src/store/ladybug/dest.rs", "")
                base = self.root / f"self-relocate-{slug}.json"
                self.assertEqual(inventory(root, base).returncode, 0)
                write(root, "src/store/ladybug/origin.rs", "fn inner() -> i32 { 1 }\n")
                write(root, "src/store/ladybug/dest.rs", statement)
                move_map = self.root / f"self-relocate-{slug}-map.json"
                move_map.write_text(
                    json.dumps(
                        {
                            "renames": {
                                "use:store::ladybug::origin::import#1": (
                                    "use:store::ladybug::dest::import#1"
                                )
                            }
                        }
                    ),
                    encoding="utf-8",
                )
                result = verify(base, root, "--move-map", str(move_map))
                self.assertNotEqual(
                    result.returncode, 0, result.stdout + result.stderr
                )
                combined = result.stdout + result.stderr
                self.assertIn("resolves self in a different module", combined)
                self.assertIn(
                    "base=store::ladybug::origin, current=store::ladybug::dest",
                    combined,
                )

        # Siblings with identical child-module sets must not mask the move.
        twin_root = self.root / "self-relocate-twin-children"
        write(twin_root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
        write(twin_root, "src/store/ladybug/origin.rs", "mod kid;\n")
        write(twin_root, "src/store/ladybug/dest.rs", "mod kid;\n")
        write(twin_root, "src/store/ladybug/origin/kid.rs", "pub use self as d;\n")
        write(twin_root, "src/store/ladybug/dest/kid.rs", "")
        twin_base = self.root / "self-relocate-twin-children.json"
        self.assertEqual(inventory(twin_root, twin_base).returncode, 0)
        write(twin_root, "src/store/ladybug/origin/kid.rs", "")
        write(twin_root, "src/store/ladybug/dest/kid.rs", "pub use self as d;\n")
        twin_map = self.root / "self-relocate-twin-children-map.json"
        twin_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::origin::kid::import#1": (
                            "use:store::ladybug::dest::kid::import#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(twin_base, twin_root, "--move-map", str(twin_map))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(
            "resolves self in a different module", result.stdout + result.stderr
        )

        # Absolute-path reexports still relocate across siblings.
        abs_root = self.root / "self-relocate-absolute"
        write(abs_root, "src/store/ladybug.rs", "mod origin;\nmod dest;\n")
        write(
            abs_root,
            "src/store/ladybug/origin.rs",
            "pub(crate) use crate::store::thing as d;\n",
        )
        write(abs_root, "src/store/ladybug/dest.rs", "")
        abs_base = self.root / "self-relocate-absolute.json"
        self.assertEqual(inventory(abs_root, abs_base).returncode, 0)
        write(abs_root, "src/store/ladybug/origin.rs", "")
        write(
            abs_root,
            "src/store/ladybug/dest.rs",
            "pub(crate) use crate::store::thing as d;\n",
        )
        abs_map = self.root / "self-relocate-absolute-map.json"
        abs_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "use:store::ladybug::origin::import#1": (
                            "use:store::ladybug::dest::import#1"
                        )
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(abs_base, abs_root, "--move-map", str(abs_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # An approved enclosing-module rename keeps the same logical module, so an
        # in-place `self` alias must still pass (Mistral R5 P2).
        ren_root = self.root / "self-relocate-module-rename"
        write(
            ren_root,
            "src/store/ladybug.rs",
            "mod origin {\n"
            "    pub use self as d;\n"
            "    fn inner() -> i32 { 1 }\n"
            "}\n",
        )
        ren_base = self.root / "self-relocate-module-rename.json"
        self.assertEqual(inventory(ren_root, ren_base).returncode, 0)
        write(
            ren_root,
            "src/store/ladybug.rs",
            "mod renamed {\n"
            "    pub use self as d;\n"
            "    fn inner() -> i32 { 1 }\n"
            "}\n",
        )
        ren_map = self.root / "self-relocate-module-rename-map.json"
        ren_map.write_text(
            json.dumps(
                {
                    "renames": {
                        "mod:store::ladybug::origin": "mod:store::ladybug::renamed",
                        "use:store::ladybug::origin::import#1": (
                            "use:store::ladybug::renamed::import#1"
                        ),
                        "fn:store::ladybug::origin::inner": (
                            "fn:store::ladybug::renamed::inner"
                        ),
                    }
                }
            ),
            encoding="utf-8",
        )
        result = verify(ren_base, ren_root, "--move-map", str(ren_map))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        # An unchanged in-place self alias is not a relocation at all (SubQ R5 P3).
        same_root = self.root / "self-relocate-in-place"
        write(
            same_root,
            "src/store/ladybug.rs",
            "mod origin {\n"
            "    pub use self as d;\n"
            "    pub use {self as e};\n"
            "    pub use self::{self as f};\n"
            "    fn inner() -> i32 { 1 }\n"
            "}\n",
        )
        same_base = self.root / "self-relocate-in-place.json"
        self.assertEqual(inventory(same_root, same_base).returncode, 0)
        result = verify(same_base, same_root)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


class ModuleCycleTests(unittest.TestCase):
    """Trees the earlier name resolver was built on, kept as a corpus.

    Each one it rejected must still fail, whether as a cycle or as a refused
    form. ImportRuleTests states which.
    """

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.config = write_layout_config(
            self.root, {"root_max_lines": 500, "module_max_lines": 2000}
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def tree(self, root_text: str, **children: str) -> None:
        write(self.root, "src/store/ladybug.rs", root_text)
        for name, text in children.items():
            rel = name.replace("__", "/")
            write(self.root, f"src/store/ladybug/{rel}.rs", text)

    def cycles(self, expected_rc: int) -> list[str]:
        result = run_layout(
            self.root, "--config", str(self.config), "--enforce-cycles"
        )
        self.assertEqual(result.returncode, expected_rc, result.stdout + result.stderr)
        doc = json.loads(result.stdout)
        return [
            v["message"] for v in doc["violations"] if v["rule"] == "module_cycle"
        ]

    def rejected(self) -> None:
        self.assertTrue(self.cycles(1))

    def test_direct_cycle_between_two_children_fails(self) -> None:
        self.tree(
            "mod a;\nmod b;\n",
            a="use super::b::g;\npub fn f() { g() }\n",
            b="use super::a::f;\npub fn g() { f() }\n",
        )
        self.rejected()

    def test_cycle_through_root_reexports_fails(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::a::f;\nuse self::b::g;\n",
            a="use super::{g};\npub(super) fn f() { g() }\n",
            b="use crate::store::ladybug::f;\npub(super) fn g() { f() }\n",
        )
        self.rejected()

    def test_qualified_path_without_use_counts(self) -> None:
        self.tree(
            "mod a;\nmod b;\n",
            a="pub fn f() { super::b::g() }\n",
            b="pub fn g() { super::a::f() }\n",
        )
        self.rejected()

    def test_nested_children_and_parent_reexports_are_followed(self) -> None:
        self.tree(
            "mod identity;\nmod migration;\nuse self::migration::probe;\n"
            "use self::identity::Marker;\n",
            identity="use super::probe;\npub(super) struct Marker;\n"
            "pub(super) fn f() { probe() }\n",
            migration="mod catalog;\npub(super) use self::catalog::probe;\n",
            migration__catalog="use crate::store::ladybug::Marker;\n"
            "pub(super) fn probe() { let _ = Marker; }\n",
        )
        self.rejected()

    def test_acyclic_tree_and_root_items_pass(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::b::g;\nfn helper() {}\n",
            a="use super::{g, helper};\npub fn f() { g(); helper() }\n",
            b="use super::helper;\npub(super) fn g() { helper() }\n",
        )
        self.assertEqual(self.cycles(0), [])

    def test_cfg_test_modules_and_items_tree_is_refused(self) -> None:
        self.tree(
            "mod a;\nmod b;\n#[cfg(test)]\nmod t;\n",
            a="pub fn f() {}\n#[cfg(test)]\nuse super::b::g;\n",
            b="use super::a::f;\npub fn g() { f() }\n",
            t="use super::a::f;\n",
        )
        self.rejected()

    def test_cycle_through_glob_imported_module_names_fails(self) -> None:
        self.tree(
            "mod a;\nmod b;\n",
            a="use super::*;\npub fn f() { b::g() }\n",
            b="use super::*;\npub fn g() { a::f() }\n",
        )
        self.rejected()

    def test_local_named_like_a_sibling_under_a_glob_is_refused(self) -> None:
        self.tree(
            "mod a;\nmod b;\n",
            a="use super::*;\npub fn f() { let b = 1; drop(b) }\n",
            b="use super::*;\npub fn g() { a::f() }\n",
        )
        self.rejected()

    def test_cfg_that_also_compiles_production_code_is_not_test_only(self) -> None:
        for predicate in ("any(test, unix)", "any(unix, all(test, windows))"):
            with self.subTest(predicate=predicate):
                self.tree(
                    f"#[cfg({predicate})]\nmod a;\nmod b;\n",
                    a="pub fn f() { super::b::g() }\n",
                    b="pub fn g() { super::a::f() }\n",
                )
                self.rejected()

    def test_unparsed_tree_cannot_hide_behind_another_violation(self) -> None:
        self.tree(
            '#[path = "a.rs"]\nmod a;\nmod b;\n',
            a="use super::b::g;\npub fn f() { g() }\n",
            b="use super::a::f;\npub fn g() { f() }\n",
        )
        messages = self.cycles(1)
        self.assertEqual(len(messages), 1)
        self.assertIn("could not run", messages[0])

    def test_cycle_through_root_glob_reexport_fails(self) -> None:
        self.tree(
            "mod a;\nmod b;\npub use self::b::*;\n",
            a="use super::*;\npub fn f() { g(); }\n",
            b="use super::a::f;\npub fn g() { f() }\n",
        )
        self.rejected()

    def test_qualified_path_through_root_glob_reexport_fails(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::b::*;\n",
            a="pub fn f() { super::g(); }\n",
            b="pub fn g() { super::a::f() }\n",
        )
        self.rejected()

    def test_inner_cfg_test_modules_are_ignored(self) -> None:
        self.tree(
            "mod a;\nmod b;\n",
            a="#![cfg(test)]\nuse super::b::g;\npub fn f() { g() }\n",
            b="#![cfg(test)]\nuse super::a::f;\npub fn g() { f() }\n",
        )
        self.assertEqual(self.cycles(0), [])

    def test_shadowed_glob_import_is_refused(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::b::g;\n",
            a="use super::*;\npub fn g() {}\npub fn f() { g() }\n",
            b="use super::a::f;\npub fn g() { f() }\n",
        )
        self.rejected()

    def test_method_name_under_a_glob_is_refused(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::b::g;\n",
            a="use super::*;\npub struct S;\nimpl S { pub fn g(&self) {} }\npub fn f() {}\n",
            b="use super::a::f;\npub fn g() { f() }\n",
        )
        self.rejected()

    def test_test_gated_parts_of_a_production_item_is_refused(self) -> None:
        for part in (
            "#[cfg(test)]\n    fn probe(&self) { super::b::g() }",
            "pub fn run(&self) { #[cfg(test)]\n        { super::b::g(); } }",
            "pub fn run(&self) { #[cfg(test)]\n        super::b::g(); }",
        ):
            with self.subTest(part=part):
                self.tree(
                    "mod a;\nmod b;\n",
                    a=f"pub struct S;\nimpl S {{\n    {part}\n}}\npub fn f() {{}}\n",
                    b="pub fn g() { super::a::f() }\n",
                )
                self.rejected()

    def test_reference_after_a_test_gated_part_still_counts(self) -> None:
        self.tree(
            "mod a;\nmod b;\n",
            a="pub fn f() {\n    #[cfg(test)]\n    let x = 1;\n    super::b::g()\n}\n",
            b="pub fn g() { super::a::f() }\n",
        )
        self.rejected()

    def test_reexported_module_keeps_the_rest_of_the_path(self) -> None:
        for reexport, path in (
            ("use self::b as alias;\n", "super::alias::inner::g"),
            ("use self::b::*;\n", "super::inner::g"),
        ):
            with self.subTest(reexport=reexport):
                self.tree(
                    "mod a;\nmod b;\n" + reexport,
                    a=f"pub fn f() {{ {path}() }}\n",
                    b="pub mod inner;\n",
                    b__inner="pub fn g() { crate::store::ladybug::a::f() }\n",
                )
                self.rejected()

    def test_self_referring_reexport_is_refused(self) -> None:
        self.tree(
            "mod a;\nuse self::a::x;\n",
            a="use super::x::x;\npub fn f() { super::x::y::z() }\n",
        )
        self.rejected()

    def test_use_inside_a_function_counts(self) -> None:
        for body in (
            "use super::*; g()",
            "use super::{b}; b::g()",
            "{ use super::b::*; g() }",
        ):
            with self.subTest(body=body):
                self.tree(
                    "mod a;\nmod b;\nuse self::b::g;\n",
                    a=f"pub fn f() {{ {body} }}\n",
                    b="pub fn g() { super::a::f() }\n",
                )
                self.rejected()

    def test_paths_through_an_imported_alias_are_followed(self) -> None:
        for body in (
            "use super::b as facade;\npub fn f() { facade::c::g() }\n",
            "pub fn f() { use super::b as facade; facade::c::g() }\n",
            "use super::b as facade;\nuse facade::c as deeper;\npub fn f() { deeper::g() }\n",
            "use crate::store::ladybug as root;\npub fn f() { root::b::c::g() }\n",
        ):
            with self.subTest(body=body):
                self.tree(
                    "mod a;\nmod b;\n",
                    a=body,
                    b="pub mod c;\n",
                    b__c="pub fn g() { super::super::a::f() }\n",
                )
                self.rejected()

    def test_alias_name_used_twice_follows_every_target(self) -> None:
        # The deeper segment matters: each `use` alone only reaches `b` or `c`.
        for body in (
            "use super::c as facade;\n"
            "pub fn f() { use super::b as facade; facade::d::g() }\n",
            "pub fn f() { use super::b as facade; facade::d::g() }\n"
            "pub fn h() { use super::c as facade; facade::g() }\n",
        ):
            with self.subTest(body=body):
                self.tree(
                    "mod a;\nmod b;\nmod c;\n",
                    a=body,
                    b="pub mod d;\n",
                    b__d="pub fn g() { super::super::a::f() }\n",
                    c="pub fn g() {}\n",
                )
                self.rejected()

    def test_reexport_behind_an_attribute_still_counts(self) -> None:
        for reexport in (
            "pub use super::b::g;",
            "#[allow(unused_imports)]\npub use super::b::g;",
            "#[allow(unused_imports)]\npub(crate) use super::b::g;",
        ):
            with self.subTest(reexport=reexport):
                self.tree(
                    "mod a;\nmod b;\nmod m;\npub use self::m::*;\n",
                    a="use super::*;\npub fn f() { g(); }\n",
                    b="use super::a::f;\npub fn g() { f() }\n",
                    m=reexport + "\n",
                )
                self.rejected()

    def test_import_of_an_alias_is_an_alias_too(self) -> None:
        uses = "use super::b as facade;\nuse facade::c as deeper;\n"
        for body in (
            uses + "pub fn f() { deeper::inner::g(); }\n",
            "pub fn f() { " + uses + "deeper::inner::g(); }\n",
        ):
            with self.subTest(body=body):
                self.tree(
                    "mod a;\nmod b;\n",
                    a=body,
                    b="pub mod c;\n",
                    b__c="pub mod inner;\n",
                    b__c__inner="pub fn g() { super::super::super::a::f() }\n",
                )
                self.rejected()

    def test_module_name_carried_by_a_root_glob_counts(self) -> None:
        self.tree(
            "mod a;\nmod b;\npub use self::b::*;\n",
            a="use super::*;\npub fn f() { c::g() }\n",
            b="pub mod c;\n",
            b__c="pub fn g() { super::super::a::f() }\n",
        )
        self.rejected()

    def test_both_branches_of_a_test_gated_if_is_refused(self) -> None:
        for statement in (
            "if x { super::b::g(); } else { super::b::g(); }",
            "if x {} else if y { super::b::g(); } else { super::b::g(); }",
        ):
            with self.subTest(statement=statement):
                self.tree(
                    "mod a;\nmod b;\n",
                    a=f"pub fn f() {{ #[cfg(test)]\n    {statement} }}\n",
                    b="pub fn g() { super::a::f() }\n",
                )
                self.rejected()

    def test_public_use_through_an_alias_is_a_reexport(self) -> None:
        for m, call in (
            ("pub use super::b as facade;\npub use facade as re;\n", "re::x::g"),
            ("pub use super::b as facade;\npub use facade::x as other;\n", "other::g"),
        ):
            with self.subTest(m=m):
                self.tree(
                    "mod a;\nmod b;\nmod m;\npub use self::m::*;\n",
                    a=f"use super::*;\npub fn f() {{ {call}(); }}\n",
                    b="pub mod x;\n",
                    b__x="pub fn g() { super::super::a::f(); }\n",
                    m=m,
                )
                self.rejected()

    def test_glob_through_an_alias_is_followed(self) -> None:
        for a, leaf in (
            ("use super::b as facade;\nuse facade::*;\npub fn f() { c::g(); }\n", "c"),
            ("pub fn f() { use super::b as facade; use facade::*; c::g(); }\n", "c"),
            ("use super::b::c as c2;\nuse c2::*;\npub fn f() { inner::g(); }\n", "c/inner"),
        ):
            with self.subTest(a=a):
                children = {"a": a, "b": "pub mod c;\n"}
                call = "pub fn g() { crate::store::ladybug::a::f(); }\n"
                if leaf == "c":
                    children["b__c"] = call
                else:
                    children["b__c"] = "pub mod inner;\n"
                    children["b__c__inner"] = call
                self.tree("mod a;\nmod b;\n", **children)
                self.rejected()

    def test_public_use_of_a_glob_brought_module_is_a_reexport(self) -> None:
        self.tree(
            "mod a;\nmod b;\nmod m;\npub use self::m::*;\npub use self::b::*;\n",
            a="use super::*;\npub fn f() { other::g(); }\n",
            b="pub mod c;\n",
            b__c="pub fn g() { crate::store::ladybug::a::f(); }\n",
            m="use super::*;\npub use c as other;\n",
        )
        self.rejected()

    def test_body_import_does_not_hide_the_module_reexport(self) -> None:
        self.tree(
            "mod a;\nmod b;\nmod m;\npub use self::m::*;\n",
            a="use super::*;\npub fn f() { x::g(); }\n",
            b="pub mod x;\n",
            b__x="pub fn g() { super::super::a::f(); }\n",
            m="pub fn h() { use super::b::x; }\npub use super::b::x;\n",
        )
        # The path through `m` ends in `b::x`, so `m` is not in the cycle.
        self.rejected()

    def test_self_referring_alias_terminates(self) -> None:
        self.tree("mod a;\n", a="use x::y as x;\npub fn f() { x::z() }\n")
        self.assertEqual(self.cycles(0), [])

    def test_cfg_that_requires_test_inside_an_item_is_refused(self) -> None:
        for predicate in ("all(test, unix)", "any(test)", "any(all(unix, test), test)"):
            with self.subTest(predicate=predicate):
                self.tree(
                    f"#[cfg({predicate})]\nmod a;\nmod b;\n",
                    a="pub fn f() { super::b::g() }\n",
                    b="pub fn g() { super::a::f() }\n",
                )
                self.rejected()


class LayoutGuardTests(unittest.TestCase):
    clustered_rules = (
        "empty_root",
        "include_macro",
        "invalid_module_dir",
        "missing_root",
        "mod_rs",
        "module_cycle",
        "orphan_file",
        "oversize_module",
        "oversize_root",
        "path_attribute",
        "symlink",
    )

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def assert_layout_schema(self, doc: dict) -> None:
        self.assertEqual(
            set(doc),
            {"schema_version", "mode", "root", "files", "violations", "counts"},
        )
        self.assertEqual(doc["schema_version"], 1)
        self.assertIn(doc["mode"], ("report", "enforce"))
        self.assertIsInstance(doc["root"], str)
        self.assertEqual(
            doc["files"],
            sorted(doc["files"], key=lambda entry: entry["path"]),
        )
        for entry in doc["files"]:
            self.assertEqual(set(entry), {"path", "lines", "bytes"})
            self.assertIsInstance(entry["path"], str)
            self.assertIsInstance(entry["lines"], int)
            self.assertIsInstance(entry["bytes"], int)
        self.assertEqual(
            doc["violations"],
            sorted(
                doc["violations"],
                key=lambda item: (item["rule"], item["path"], item["message"]),
            ),
        )
        for violation in doc["violations"]:
            self.assertEqual(set(violation), {"rule", "path", "message"})
            self.assertIn(violation["rule"], self.clustered_rules)
            self.assertIsInstance(violation["path"], str)
            self.assertIsInstance(violation["message"], str)
        self.assertEqual(doc["counts"]["files"], len(doc["files"]))
        self.assertEqual(doc["counts"]["violations"], len(doc["violations"]))
        expected_by_rule = {rule: 0 for rule in self.clustered_rules}
        for violation in doc["violations"]:
            expected_by_rule[violation["rule"]] += 1
        self.assertEqual(doc["counts"]["by_rule"], expected_by_rule)

    def parse_layout(
        self, result: subprocess.CompletedProcess, expected_rc: int
    ) -> dict:
        self.assertEqual(result.returncode, expected_rc, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        doc = json.loads(result.stdout)
        self.assert_layout_schema(doc)
        return doc

    def test_layout_defaults_report_only_and_clean_baseline_tree_metrics(
        self,
    ) -> None:
        skip_if_shallow_clone_missing_commit(
            self,
            BASELINE_COMMIT,
            "measure the clean baseline tree",
        )
        baseline_root = self.root / "clean-base"
        baseline_source = baseline_root / "src/store/ladybug.rs"
        baseline_source.parent.mkdir(parents=True, exist_ok=True)
        baseline_source.write_bytes(
            git_show_bytes(BASELINE_COMMIT, "src/store/ladybug.rs")
        )
        doc = self.parse_layout(run_layout(baseline_root), 0)
        self.assertEqual(doc["mode"], "report")
        self.assertEqual(doc["root"], str(baseline_root))
        self.assertEqual(
            doc["files"],
            [
                {
                    "path": "src/store/ladybug.rs",
                    "lines": 77595,
                    "bytes": 3232918,
                }
            ],
        )
        rules = [violation["rule"] for violation in doc["violations"]]
        self.assertIn("oversize_root", rules)
        self.assertIn("include_macro", rules)
        self.assertNotIn("orphan_file", rules)
        self.assertNotIn("missing_root", rules)
        self.assertNotIn("symlink", rules)
        self.assertEqual(doc["counts"]["by_rule"]["oversize_root"], 1)
        self.assertEqual(doc["counts"]["by_rule"]["include_macro"], 1)
        self.assertEqual(
            [
                violation["message"]
                for violation in doc["violations"]
                if violation["rule"] == "include_macro"
            ],
            ["include_str! macro invocation at line 50714 is forbidden"],
        )

        write(self.root, "src/store/ladybug.rs", "fn root() {}\n" + "// line\n" * 500)
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual([v["rule"] for v in doc["violations"]], ["oversize_root"])
        self.assertEqual(doc["violations"][0]["path"], "src/store/ladybug.rs")
        write(self.root, "src/store/ladybug.rs", "fn root() {}\n" + "// line\n" * 499)
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 0)
        self.assertEqual(doc["violations"], [])
        self.assertEqual(doc["files"][0]["lines"], 500)

    def test_layout_current_repo_defaults_report_only(self) -> None:
        doc = self.parse_layout(run_layout(REPO_ROOT), 0)
        self.assertEqual(doc["mode"], "report")
        self.assertEqual(doc["root"], str(REPO_ROOT))
        self.assertIn(
            "src/store/ladybug.rs", [entry["path"] for entry in doc["files"]]
        )

    def test_layout_oversize_modules_include_vector_store(self) -> None:
        write(self.root, "src/store/ladybug.rs", "mod big;\nmod vector_store;\n")
        write_lines(self.root, "src/store/ladybug/big.rs", 2001)
        write_lines(self.root, "src/store/ladybug/vector_store.rs", 2001)
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        oversize = [v for v in doc["violations"] if v["rule"] == "oversize_module"]
        self.assertEqual(
            [v["path"] for v in oversize],
            ["src/store/ladybug/big.rs", "src/store/ladybug/vector_store.rs"],
        )

        (self.root / "src/store/ladybug/big.rs").unlink()
        write(self.root, "src/store/ladybug.rs", "mod vector_store;\n")
        write_lines(self.root, "src/store/ladybug/vector_store.rs", 2000)
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 0)
        self.assertEqual(doc["violations"], [])
        self.assertEqual(doc["counts"]["by_rule"]["oversize_module"], 0)

    def test_only_checks_named_files_and_nothing_else(self) -> None:
        write(self.root, "src/store/ladybug.rs", "mod big;\n")
        write_lines(self.root, "src/store/ladybug.rs", 600)
        write_lines(self.root, "src/store/ladybug/big.rs", 2001)
        write_lines(self.root, "src/store/ladybug/named.rs", 2000)
        doc = self.parse_layout(
            run_layout(self.root, "--only", "src/store/ladybug/named.rs"), 0
        )
        self.assertEqual(doc["violations"], [])
        self.assertEqual(
            [entry["path"] for entry in doc["files"]],
            ["src/store/ladybug/named.rs"],
        )
        write_lines(self.root, "src/store/ladybug/named.rs", 2001)
        doc = self.parse_layout(
            run_layout(self.root, "--only", "src/store/ladybug/named.rs"), 1
        )
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("oversize_module", "src/store/ladybug/named.rs")],
        )

    def test_only_holds_vector_store_to_the_module_limit(self) -> None:
        rel = "src/store/ladybug/vector_store.rs"
        write_lines(self.root, rel, 2000)
        self.parse_layout(run_layout(self.root, "--only", rel), 0)
        write_lines(self.root, rel, 2001)
        self.parse_layout(run_layout(self.root, "--only", rel), 1)

    def test_only_skips_missing_files_unless_all_are_required(self) -> None:
        rel = "src/store/ladybug/absent.rs"
        doc = self.parse_layout(run_layout(self.root, "--only", rel), 0)
        self.assertEqual(doc["files"], [])
        result = run_layout(self.root, "--only", rel, "--require-all")
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(f"missing required file: {rel}", result.stderr)

    def test_only_checks_every_named_file(self) -> None:
        good = "src/store/ladybug/good.rs"
        big = "src/store/ladybug/zz_big.rs"
        absent = "src/store/ladybug/absent.rs"
        write_lines(self.root, good, 1)
        write_lines(self.root, big, 2001)
        for name, args in {
            "after a present file": ("--only", good, big),
            "after a missing file": ("--only", absent, big),
            "repeated flag": ("--only", big, "--only", good),
        }.items():
            with self.subTest(name):
                doc = self.parse_layout(run_layout(self.root, *args), 1)
                self.assertEqual([v["path"] for v in doc["violations"]], [big])

    def test_only_require_all_passes_on_present_files_and_checks_each(self) -> None:
        first = "src/store/ladybug/first.rs"
        second = "src/store/ladybug/second.rs"
        write_lines(self.root, first, 1)
        write_lines(self.root, second, 1)
        doc = self.parse_layout(
            run_layout(self.root, "--only", first, second, "--require-all"), 0
        )
        self.assertEqual([f["path"] for f in doc["files"]], [first, second])
        absent = "src/store/ladybug/zz_absent.rs"
        result = run_layout(self.root, "--only", first, absent, "--require-all")
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn(f"missing required file: {absent}", result.stderr)

    def test_only_refuses_bad_paths_and_flag_combinations(self) -> None:
        rel = "src/store/ladybug/named.rs"
        write_lines(self.root, rel, 1)
        link = self.root / "src/store/ladybug/link.rs"
        link.symlink_to(self.root / rel)
        cases = {
            "outside": (("--only", "src/store/other.rs"), "outside"),
            "dotdot": (("--only", "src/store/ladybug/../ladybug/named.rs"), "invalid"),
            "backslash": (("--only", "src/store/ladybug/..\\x.rs"), "invalid"),
            "root file": (("--only", "src/store/ladybug.rs"), "outside"),
            "sibling prefix": (("--only", "src/store/ladybug_extra/x.rs"), "outside"),
            "dot": (("--only", "src/store/ladybug/./named.rs"), "invalid"),
            "duplicate": (("--only", rel, rel), "duplicate"),
            "symlink": (("--only", "src/store/ladybug/link.rs"), "symlink"),
            "require-all alone": (("--require-all",), "needs --only"),
            "with enforce": (("--only", rel, "--enforce"), "cannot be combined"),
            "with cycles": (("--only", rel, "--enforce-cycles"), "cannot be combined"),
        }
        for name, (args, needle) in cases.items():
            with self.subTest(name):
                result = run_layout(self.root, *args)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(needle, result.stderr)

    def test_layout_config_overrides_budgets_and_exceptions(self) -> None:
        write(self.root, "src/store/ladybug.rs", "mod thing;\n")
        write_lines(self.root, "src/store/ladybug/thing.rs", 11)
        cfg = write_layout_config(
            self.root, {"root_max_lines": 5, "module_max_lines": 10}
        )
        doc = self.parse_layout(
            run_layout(self.root, "--config", str(cfg), "--enforce"), 1
        )
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("oversize_module", "src/store/ladybug/thing.rs")],
        )

        cfg = write_layout_config(
            self.root,
            {
                "module_max_lines": 10,
                "exceptions": {"src/store/ladybug/thing.rs": 11},
            },
        )
        doc = self.parse_layout(
            run_layout(self.root, "--config", str(cfg), "--enforce"), 0
        )
        self.assertEqual(doc["violations"], [])

        write_lines(self.root, "src/store/ladybug/thing.rs", 12)
        doc = self.parse_layout(
            run_layout(self.root, "--config", str(cfg), "--enforce"), 1
        )
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("oversize_module", "src/store/ladybug/thing.rs")],
        )

        cfg = write_layout_config(
            self.root,
            {
                "module_max_lines": 10,
                "allowlist": {"src/store/ladybug/thing.rs": 12},
            },
        )
        doc = self.parse_layout(
            run_layout(self.root, "--config", str(cfg), "--enforce"), 0
        )
        self.assertEqual(doc["violations"], [])

        write(self.root, "src/store/ladybug.rs", "mod thing;\n// a\n// b\n")
        cfg = write_layout_config(
            self.root,
            {
                "root_max_lines": 2,
                "module_max_lines": 10,
                "exceptions": {"src/store/ladybug/thing.rs": 12},
            },
        )
        doc = self.parse_layout(
            run_layout(self.root, "--config", str(cfg), "--enforce"), 1
        )
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("oversize_root", "src/store/ladybug.rs")],
        )

    def test_layout_missing_root_violation_and_hard_errors(self) -> None:
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("missing_root", "src/store/ladybug.rs")],
        )
        doc = self.parse_layout(run_layout(self.root), 0)
        self.assertEqual(doc["mode"], "report")
        self.assertEqual([v["rule"] for v in doc["violations"]], ["missing_root"])

        result = run_layout(self.root / "missing-root")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("error:", result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertEqual(result.stdout, "")

        not_dir = self.root / "not-a-dir"
        not_dir.write_text("x", encoding="utf-8")
        result = run_layout(not_dir)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not a directory", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

        write(self.root, "src/store/ladybug.rs", "fn root() {}\n")
        bad_payloads = [
            ("missing", None),
            ("invalid-json", "{not json"),
            ("not-object", "[]"),
            ("unknown-key", json.dumps({"root_max_lines": 5, "bogus": 1})),
            ("zero-root-budget", json.dumps({"root_max_lines": 0})),
            ("bool-module-budget", json.dumps({"module_max_lines": True})),
            ("bad-exceptions-type", json.dumps({"exceptions": []})),
            (
                "bad-exception-limit",
                json.dumps({"exceptions": {"src/store/ladybug/a.rs": 0}}),
            ),
            (
                "traversal-exception-path",
                json.dumps({"exceptions": {"../a.rs": 5}}),
            ),
        ]
        cfg = self.root / "bad-config.json"
        for label, payload in bad_payloads:
            with self.subTest(config=label):
                if payload is None:
                    if cfg.exists():
                        cfg.unlink()
                else:
                    cfg.write_text(payload, encoding="utf-8")
                result = run_layout(
                    self.root, "--config", str(cfg), "--enforce"
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("error:", result.stderr)
                self.assertNotIn("Traceback", result.stderr)
                self.assertEqual(result.stdout, "")

        cfg.write_bytes(b"\xff\xfe")
        result = run_layout(self.root, "--config", str(cfg), "--enforce")
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(result.stderr.startswith("error:"), result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_layout_orphan_file_and_nested_rust_2018_resolution(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            """mod used;
#[cfg(test)]
mod tests;
mod migration;
mod legacy;
mod inline {
    mod child;
}
""",
        )
        declared = [
            "src/store/ladybug/used.rs",
            "src/store/ladybug/tests.rs",
            "src/store/ladybug/inline/child.rs",
            "src/store/ladybug/legacy/inner.rs",
            "src/store/ladybug/migration/schema.rs",
            "src/store/ladybug/migration/sub/deep.rs",
        ]
        for rel in declared:
            write(self.root, rel, "fn marker() {}\n")
        write(
            self.root,
            "src/store/ladybug/migration.rs",
            "mod schema;\nmod sub {\n    mod deep;\n}\n",
        )
        write(self.root, "src/store/ladybug/legacy/mod.rs", "mod inner;\n")
        orphans = [
            "src/store/ladybug/orphan.rs",
            "src/store/ladybug/migration/orphan_nested.rs",
            "src/store/ladybug/unused_dir/deep.rs",
        ]
        for rel in orphans:
            write(self.root, rel, "fn orphan() {}\n")

        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("orphan_file", rel) for rel in sorted(orphans)],
        )
        self.assertEqual(len(doc["files"]), 12)
        self.assertEqual(doc["counts"]["by_rule"]["orphan_file"], 3)

    def test_layout_raw_module_declarations_resolve_normalized_paths(self) -> None:
        external_root = self.root / "raw-external"
        write(external_root, "src/store/ladybug.rs", "mod r#match;\n")
        write(external_root, "src/store/ladybug/match.rs", "fn helper() {}\n")
        doc = self.parse_layout(run_layout(external_root, "--enforce"), 0)
        self.assertEqual(
            [v for v in doc["violations"] if v["rule"] == "orphan_file"], []
        )
        self.assertEqual(doc["counts"]["by_rule"]["orphan_file"], 0)

        nested_root = self.root / "raw-nested"
        write(
            nested_root,
            "src/store/ladybug.rs",
            "mod r#match {\n    mod r#type;\n}\n",
        )
        write(nested_root, "src/store/ladybug/match/type.rs", "fn helper() {}\n")
        doc = self.parse_layout(run_layout(nested_root, "--enforce"), 0)
        self.assertEqual(
            [v for v in doc["violations"] if v["rule"] == "orphan_file"], []
        )
        self.assertEqual(doc["counts"]["by_rule"]["orphan_file"], 0)

        negative_root = self.root / "raw-negative"
        write(negative_root, "src/store/ladybug.rs", "mod r#match;\n")
        write(negative_root, "src/store/ladybug/r#match.rs", "fn helper() {}\n")
        doc = self.parse_layout(run_layout(negative_root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("orphan_file", "src/store/ladybug/r#match.rs")],
        )
        self.assertEqual(doc["counts"]["by_rule"]["orphan_file"], 1)

    def test_layout_symlinks_reported_and_not_followed(self) -> None:
        write(self.root, "src/store/ladybug.rs", "mod real;\n")
        write(self.root, "src/store/ladybug/real.rs", "fn real() {}\n")
        write(self.root, "outside/secret.rs", "fn secret() {}\n")
        os.symlink(
            str(self.root / "outside/secret.rs"),
            self.root / "src/store/ladybug/link.rs",
        )
        os.symlink(
            str(self.root / "outside"),
            self.root / "src/store/ladybug/linked_dir",
        )
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [
                ("symlink", "src/store/ladybug/link.rs"),
                ("symlink", "src/store/ladybug/linked_dir"),
            ],
        )
        self.assertEqual(
            [entry["path"] for entry in doc["files"]],
            ["src/store/ladybug.rs", "src/store/ladybug/real.rs"],
        )
        self.assertEqual(doc["counts"]["by_rule"]["orphan_file"], 0)

        with tempfile.TemporaryDirectory() as tmp:
            other = Path(tmp)
            write(other, "real_root.rs", "fn root() {}\n")
            (other / "src/store").mkdir(parents=True, exist_ok=True)
            os.symlink(
                str(other / "real_root.rs"), other / "src/store/ladybug.rs"
            )
            doc = self.parse_layout(run_layout(other, "--enforce"), 1)
            self.assertEqual(
                [(v["rule"], v["path"]) for v in doc["violations"]],
                [("symlink", "src/store/ladybug.rs")],
            )
            self.assertEqual(doc["files"], [])

        with tempfile.TemporaryDirectory() as tmp:
            other = Path(tmp)
            write(other, "src/store/ladybug.rs", "fn root() {}\n")
            write(other, "outside/evil.rs", "fn evil() {}\n")
            os.symlink(
                str(other / "outside"), other / "src/store/ladybug"
            )
            doc = self.parse_layout(run_layout(other, "--enforce"), 1)
            self.assertEqual(
                [(v["rule"], v["path"]) for v in doc["violations"]],
                [("symlink", "src/store/ladybug")],
            )

    def test_layout_include_macro_is_comment_and_string_aware(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            r'''// include!("commented.rs");
/* include!("block.rs"); */
const TEXT: &str = "include!(\"string.rs\")";
mod child;
mod safe;
fn real() {
    include!("child_part.rs");
}
const _: &str = include_str!("data.txt");
const _: &[u8] = include_bytes!("data.bin");
''',
        )
        write(
            self.root,
            "src/store/ladybug/child.rs",
            r'''// include!("nope.rs");
const _: &str = include_str!("nope.txt");
fn nested() {
    include!("nested_part.rs");
}
''',
        )
        write(
            self.root,
            "src/store/ladybug/safe.rs",
            r'''// include!("nope.rs");
/* include!("nope2.rs"); */
const A: &str = include_str!("a.txt");
const B: &[u8] = include_bytes!("b.bin");
''',
        )
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"], v["message"]) for v in doc["violations"]],
            [
                (
                    "include_macro",
                    "src/store/ladybug.rs",
                    "include! macro invocation at line 7 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug.rs",
                    "include_bytes! macro invocation at line 10 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug.rs",
                    "include_str! macro invocation at line 9 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/child.rs",
                    "include! macro invocation at line 4 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/child.rs",
                    "include_str! macro invocation at line 2 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/safe.rs",
                    "include_bytes! macro invocation at line 4 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/safe.rs",
                    "include_str! macro invocation at line 3 is forbidden",
                ),
            ],
        )
        self.assertEqual(
            [entry["path"] for entry in doc["files"]],
            [
                "src/store/ladybug.rs",
                "src/store/ladybug/child.rs",
                "src/store/ladybug/safe.rs",
            ],
        )

    def test_layout_raw_identifier_include_macro_is_forbidden(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            r'''const _: () = r#include!("raw.rs");
fn raw_include() { r#include ! ("raw2.rs"); }
const A: &str = r#include_str!("allowed.txt");
const B: &[u8] = r#include_bytes!("allowed.bin");
const C: &str = include_str!("plain.txt");
const D: &[u8] = include_bytes!("plain.bin");
const r#include: usize = 1;
const E: &str = file!();
const F: &str = module_path!();
const G: u32 = line!();
const H: u32 = column!();
''',
        )
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        expected_messages = [
            "column! macro invocation at line 11 is forbidden",
            "file! macro invocation at line 8 is forbidden",
            "include! macro invocation at line 1 is forbidden",
            "include! macro invocation at line 2 is forbidden",
            "include_bytes! macro invocation at line 4 is forbidden",
            "include_bytes! macro invocation at line 6 is forbidden",
            "include_str! macro invocation at line 3 is forbidden",
            "include_str! macro invocation at line 5 is forbidden",
            "line! macro invocation at line 10 is forbidden",
            "module_path! macro invocation at line 9 is forbidden",
        ]
        self.assertEqual(
            [(v["rule"], v["path"], v["message"]) for v in doc["violations"]],
            [("include_macro", "src/store/ladybug.rs", message) for message in expected_messages],
        )
        report = run_layout(self.root)
        self.assertEqual(report.returncode, 0, report.stdout + report.stderr)
        report_doc = json.loads(report.stdout)
        self.assertEqual(
            [(v["rule"], v["path"], v["message"]) for v in report_doc["violations"]],
            [("include_macro", "src/store/ladybug.rs", message) for message in expected_messages],
        )

    def test_layout_empty_tree_and_output_file_determinism(self) -> None:
        write(self.root, "src/store/ladybug.rs", "")
        (self.root / "src/store/ladybug").mkdir(parents=True, exist_ok=True)
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(doc["mode"], "enforce")
        self.assertEqual(
            doc["files"],
            [{"path": "src/store/ladybug.rs", "lines": 0, "bytes": 0}],
        )
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("empty_root", "src/store/ladybug.rs")],
        )

        out = self.root / "reports" / "nested" / "layout.json"
        first = run_layout(self.root, "--out", str(out))
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(first.stderr, "")
        self.assertTrue(out.is_file())
        self.assertEqual(out.read_text(encoding="utf-8"), first.stdout)
        second = run_layout(self.root, "--out", str(out))
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(first.stdout, second.stdout)
        doc = json.loads(first.stdout)
        self.assert_layout_schema(doc)
        self.assertEqual(doc["mode"], "report")
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("empty_root", "src/store/ladybug.rs")],
        )

        for label, body in [
            ("whitespace-only", " \n\t\n"),
            ("line-comment-only", "// comment only\n"),
            ("block-comment-only", "/* block comment\n   still a comment */\n"),
            ("doc-comment-only", "//! module docs\n/// item docs\n/** block docs */\n"),
        ]:
            with self.subTest(comment_only=label):
                write(self.root, "src/store/ladybug.rs", body)
                doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
                self.assertEqual(
                    [(v["rule"], v["path"]) for v in doc["violations"]],
                    [("empty_root", "src/store/ladybug.rs")],
                    label,
                )
                report = self.parse_layout(run_layout(self.root), 0)
                self.assertEqual(
                    [(v["rule"], v["path"]) for v in report["violations"]],
                    [("empty_root", "src/store/ladybug.rs")],
                    label,
                )

        write(self.root, "src/store/ladybug.rs", "fn root() {}\n")
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 0)
        self.assertEqual(doc["violations"], [])
        self.assertEqual(
            doc["counts"]["by_rule"], {rule: 0 for rule in self.clustered_rules}
        )

    def test_layout_parent_symlink_is_rejected(self) -> None:
        write(self.root, "external/store/ladybug.rs", "fn root() {}\n")
        (self.root / "src").mkdir(parents=True, exist_ok=True)
        os.symlink(
            str(self.root / "external" / "store"),
            self.root / "src" / "store",
        )
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("symlink", "src/store")],
        )
        self.assertEqual(doc["files"], [])
        report = self.parse_layout(run_layout(self.root), 0)
        self.assertEqual(
            [(v["rule"], v["path"]) for v in report["violations"]],
            [("symlink", "src/store")],
        )
        self.assertEqual(report["files"], [])

        other = self.root / "external-src"
        write(other, "src/store/ladybug.rs", "fn root() {}\n")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            root_src = root / "src"
            os.symlink(str(other / "src"), str(root_src))
            doc = self.parse_layout(run_layout(root, "--enforce"), 1)
            self.assertEqual(
                [(v["rule"], v["path"]) for v in doc["violations"]],
                [("symlink", "src")],
            )
            self.assertEqual(doc["files"], [])

    def test_layout_invalid_module_dir_file_is_rejected(self) -> None:
        write(self.root, "src/store/ladybug.rs", "fn root() {}\n")
        write(self.root, "src/store/ladybug", "not a directory\n")
        result = run_layout(self.root, "--enforce")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        doc = json.loads(result.stdout)
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [("invalid_module_dir", "src/store/ladybug")],
        )
        report = run_layout(self.root)
        self.assertEqual(report.returncode, 0, report.stdout + report.stderr)
        report_doc = json.loads(report.stdout)
        self.assertEqual(
            [(v["rule"], v["path"]) for v in report_doc["violations"]],
            [("invalid_module_dir", "src/store/ladybug")],
        )

    def test_inventory_and_verify_reject_symlinked_ancestors(self) -> None:
        write(self.root, "external/store/ladybug.rs", "fn root() {}\n")
        (self.root / "src").mkdir(parents=True, exist_ok=True)
        os.symlink(
            str(self.root / "external" / "store"),
            self.root / "src" / "store",
        )
        result = inventory(self.root, self.root / "manifest.json")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("symlink", result.stderr.lower())
        self.assertNotIn("Traceback", result.stderr)

    def test_layout_top_level_mod_rs_is_forbidden(self) -> None:
        write(self.root, "src/store/ladybug.rs", "// root\n")
        write(self.root, "src/store/ladybug/mod.rs", "// forbidden dual root\n")
        doc = self.parse_layout(run_layout(self.root), 0)
        mod_violations = [
            violation
            for violation in doc["violations"]
            if violation["rule"] == "mod_rs"
        ]
        self.assertEqual(
            mod_violations,
            [
                {
                    "rule": "mod_rs",
                    "path": "src/store/ladybug/mod.rs",
                    "message": "src/store/ladybug/mod.rs is forbidden; the module root is src/store/ladybug.rs",
                }
            ],
        )
        self.assertEqual(doc["counts"]["by_rule"]["mod_rs"], 1)
        self.parse_layout(run_layout(self.root, "--enforce"), 1)

    def test_layout_multiple_violations_are_sorted_and_counted(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            "// a\n// b\ninclude!(\"part.rs\");\n// c\n// d\n",
        )
        write_lines(self.root, "src/store/ladybug/orphan.rs", 4)
        cfg = write_layout_config(
            self.root, {"root_max_lines": 3, "module_max_lines": 2}
        )
        doc = self.parse_layout(
            run_layout(self.root, "--config", str(cfg), "--enforce"), 1
        )
        self.assertEqual(
            [(v["rule"], v["path"]) for v in doc["violations"]],
            [
                ("include_macro", "src/store/ladybug.rs"),
                ("orphan_file", "src/store/ladybug/orphan.rs"),
                ("oversize_module", "src/store/ladybug/orphan.rs"),
                ("oversize_root", "src/store/ladybug.rs"),
            ],
        )
        self.assertEqual(doc["counts"]["violations"], 4)
        for rule in (
            "include_macro",
            "orphan_file",
            "oversize_module",
            "oversize_root",
        ):
            self.assertEqual(doc["counts"]["by_rule"][rule], 1)

    # -- module_path! is allowed in the test module files only -------------

    def test_layout_module_path_is_allowed_in_test_module_files(self) -> None:
        write(self.root, "src/store/ladybug.rs", "#[cfg(test)]\nmod tests;\nmod prod;\n")
        write(
            self.root,
            "src/store/ladybug/tests.rs",
            "mod inner;\n\nfn probe() -> &'static str {\n    module_path!()\n}\n",
        )
        write(
            self.root,
            "src/store/ladybug/tests/inner.rs",
            "mod deep;\n\nfn nested_probe() -> &'static str {\n    module_path!()\n}\n",
        )
        write(
            self.root,
            "src/store/ladybug/tests/inner/deep.rs",
            "fn deep_probe() -> &'static str {\n    module_path!()\n}\n",
        )
        write(
            self.root,
            "src/store/ladybug/prod.rs",
            "fn prod_probe() -> &'static str {\n    module_path!()\n}\n",
        )
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"], v["message"]) for v in doc["violations"]],
            [
                (
                    "include_macro",
                    "src/store/ladybug/prod.rs",
                    "module_path! macro invocation at line 2 is forbidden",
                ),
            ],
        )
        report = run_layout(self.root)
        self.assertEqual(report.returncode, 0, report.stdout + report.stderr)
        report_doc = json.loads(report.stdout)
        self.assertEqual(report_doc["violations"], doc["violations"])

    def test_layout_other_location_macros_stay_forbidden_in_test_files(self) -> None:
        write(self.root, "src/store/ladybug.rs", "#[cfg(test)]\nmod tests;\n")
        write(
            self.root,
            "src/store/ladybug/tests.rs",
            "const A: &str = include!(\"a.rs\");\n"
            "const B: &str = include_str!(\"b.txt\");\n"
            "const C: &[u8] = include_bytes!(\"c.bin\");\n"
            "const D: &str = file!();\n"
            "const E: u32 = line!();\n"
            "const F: u32 = column!();\n"
            "mod inner;\n",
        )
        write(
            self.root,
            "src/store/ladybug/tests/inner.rs",
            "const G: &str = include!(\"g.rs\");\n",
        )
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"], v["message"]) for v in doc["violations"]],
            [
                (
                    "include_macro",
                    "src/store/ladybug/tests.rs",
                    "column! macro invocation at line 6 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/tests.rs",
                    "file! macro invocation at line 4 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/tests.rs",
                    "include! macro invocation at line 1 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/tests.rs",
                    "include_bytes! macro invocation at line 3 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/tests.rs",
                    "include_str! macro invocation at line 2 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/tests.rs",
                    "line! macro invocation at line 5 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/tests/inner.rs",
                    "include! macro invocation at line 1 is forbidden",
                ),
            ],
        )

    def test_layout_module_path_stays_forbidden_outside_the_test_module(self) -> None:
        write(
            self.root,
            "src/store/ladybug.rs",
            "mod tests;\nmod turn;\nmod tests_extra;\n",
        )
        write(
            self.root,
            "src/store/ladybug/tests.rs",
            "fn probe() -> &'static str {\n    module_path!()\n}\n",
        )
        write(
            self.root,
            "src/store/ladybug/turn.rs",
            "mod tests;\n\nfn turn_probe() -> &'static str {\n    module_path!()\n}\n",
        )
        write(
            self.root,
            "src/store/ladybug/turn/tests.rs",
            "fn turn_test_probe() -> &'static str {\n    module_path!()\n}\n",
        )
        write(
            self.root,
            "src/store/ladybug/tests_extra.rs",
            "fn extra_probe() -> &'static str {\n    module_path!()\n}\n",
        )
        doc = self.parse_layout(run_layout(self.root, "--enforce"), 1)
        self.assertEqual(
            [(v["rule"], v["path"], v["message"]) for v in doc["violations"]],
            [
                (
                    "include_macro",
                    "src/store/ladybug/tests_extra.rs",
                    "module_path! macro invocation at line 2 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/turn.rs",
                    "module_path! macro invocation at line 4 is forbidden",
                ),
                (
                    "include_macro",
                    "src/store/ladybug/turn/tests.rs",
                    "module_path! macro invocation at line 2 is forbidden",
                ),
            ],
        )


class EvalContractArtifactTests(unittest.TestCase):
    def test_authoritative_test_manifest_metadata_is_frozen(self) -> None:
        self.assertTrue(
            BASELINE_ARTIFACT.is_file(),
            f"missing baseline artifact: {BASELINE_ARTIFACT}",
        )
        baseline = load_strict_json(BASELINE_ARTIFACT)
        metadata = baseline["authoritative_test_manifests"]
        # Frozen literal manifest metadata, plus independent shape/provenance checks.
        self.assertEqual(metadata, EXPECTED_AUTHORITATIVE_TEST_MANIFEST)
        self.assertEqual(metadata["commit"], baseline["commit"])
        self.assertIsInstance(metadata["test_count"], int)
        self.assertGreater(metadata["test_count"], 0)
        self.assertRegex(metadata["manifest_sha256"], r"\A[0-9a-f]{64}\Z")

    def test_eval_contract_artifact_is_frozen(self) -> None:
        self.assertTrue(
            EVAL_CONTRACT_ARTIFACT.is_file(),
            f"missing eval contract: {EVAL_CONTRACT_ARTIFACT}",
        )
        contract = load_strict_json(EVAL_CONTRACT_ARTIFACT)
        # Frozen literal contract: exact equality covers schema/required fields,
        # thresholds, anti-gaming rules, statuses, and command text.
        self.assertEqual(contract, EXPECTED_EVAL_CONTRACT)

        # Independent invariants beyond the frozen literal.
        for key in ("spec", "baseline_artifact", "m0_guard_delta"):
            rel_path = contract[key]
            self.assertIsInstance(rel_path, str)
            self.assertFalse(rel_path.startswith("/"))
            self.assertNotIn("..", Path(rel_path).parts)
            self.assertTrue((REPO_ROOT / rel_path).is_file(), rel_path)
        baseline = load_strict_json(REPO_ROOT / contract["baseline_artifact"])
        self.assertEqual(contract["baseline_commit"], baseline["commit"])
        self.assertEqual(contract["issue"], baseline["issue"])
        self.assertEqual(contract["milestone"], baseline["milestone"])
        self.assertEqual(
            contract["commands"]["baseline_inventory"], baseline["commands"][0]
        )
        guard_delta = load_strict_json(REPO_ROOT / contract["m0_guard_delta"])
        self.assertEqual(guard_delta["base_commit"], contract["baseline_commit"])
        self.assertEqual(guard_delta["issue"], contract["issue"])
        self.assertIn(
            "merged m0 head",
            contract["baseline_policy"]["first_production_slice"].lower(),
        )
        self.assertIn(
            "provenance",
            contract["baseline_policy"]["first_production_slice"].lower(),
        )
        skip_if_shallow_clone_missing_commit(
            self,
            contract["baseline_commit"],
            "compare the eval contract against baseline registry metadata",
        )

        eval_registry = json.loads(
            git_show_bytes(contract["baseline_commit"], "eval/registry.json")
        )
        affected_suites = sorted(
            name
            for name, suite in eval_registry["suites"].items()
            if "ladybug" in json.dumps(suite)
        )
        self.assertEqual(
            contract["commands"]["affected_eval_suites"], affected_suites
        )

        verifier_defaults = load_verifier_namespace()["DEFAULT_LAYOUT_CONFIG"]
        self.assertEqual(
            contract["layout"]["root_max_lines"],
            verifier_defaults["root_max_lines"],
        )
        self.assertEqual(
            contract["layout"]["module_max_lines"],
            verifier_defaults["module_max_lines"],
        )
        self.assertEqual(
            contract["layout"]["exceptions"], verifier_defaults["exceptions"]
        )

        commands = contract["commands"]
        base_root = "$TMPDIR/ladybug-module-split-base-45b91cbd"
        self.assertIn(f'mkdir -p "{base_root}"', commands["baseline_inventory"])
        self.assertIn(f"tar -x -C \"{base_root}\"", commands["baseline_inventory"])
        self.assertIn(f'--root "{base_root}"', commands["baseline_inventory"])
        self.assertIn(contract["baseline_commit"], commands["baseline_inventory"])
        baseline_out = re.search(
            r'--out "([^"]+)"', commands["baseline_inventory"]
        )
        current_out = re.search(
            r'--out "([^"]+)"', commands["current_inventory"]
        )
        verify_base = re.search(r'--base "([^"]+)"', commands["verify"])
        self.assertIsNotNone(baseline_out)
        self.assertIsNotNone(current_out)
        self.assertIsNotNone(verify_base)
        self.assertEqual(verify_base.group(1), baseline_out.group(1))
        self.assertNotEqual(baseline_out.group(1), current_out.group(1))
        self.assertIn("--root .", commands["current_inventory"])
        self.assertIn("--root .", commands["verify"])
        m0_verify = commands["verify_m0_guard_delta"]
        self.assertIn("verify-store-split.py verify", m0_verify)
        self.assertIn(f'--base "{baseline_out.group(1)}"', m0_verify)
        self.assertIn("--approved-delta", m0_verify)
        self.assertIn(contract["m0_guard_delta"], m0_verify)
        self.assertIn("--root .", m0_verify)


class ImportRuleTests(unittest.TestCase):
    """The one allowed import form between the store's modules, and what is refused."""

    setUp, tearDown, tree, cycles = (
        ModuleCycleTests.setUp,
        ModuleCycleTests.tearDown,
        ModuleCycleTests.tree,
        ModuleCycleTests.cycles,
    )

    def refused(self, where: str, reason: str) -> None:
        messages = self.cycles(1)
        self.assertEqual(len(messages), 1, messages)
        self.assertIn(f"import refused: src/store/{where}: {reason}", messages[0])

    def cycle(self, members: str) -> None:
        self.assertEqual(
            self.cycles(1), [f"import cycle between child modules: {members}"]
        )

    def accepted(self) -> None:
        self.assertEqual(self.cycles(0), [])

    # --- refused forms: each tree holds exactly one ---

    def test_super_path_outside_a_use(self) -> None:
        self.tree("mod a;\nfn h() {}\n", a="pub fn f() {\n    super::h()\n}\n")
        self.refused("ladybug/a.rs:2", "super:: outside a use")

    def test_self_path_outside_a_use(self) -> None:
        self.tree("mod a;\n", a="fn g() {}\npub fn f() { self::g() }\n")
        self.refused("ladybug/a.rs:2", "self:: outside a use")

    def test_ladybug_path_outside_a_use(self) -> None:
        self.tree(
            "mod a;\nfn h() {}\n", a="pub fn f() { crate::store::ladybug::h() }\n"
        )
        self.refused("ladybug/a.rs:1", "ladybug path outside a use")

    def test_ladybug_path_behind_the_crate_name(self) -> None:
        self.tree(
            "mod a;\nfn h() {}\n",
            a="pub fn f() { ::neurostrata_mcp::store::ladybug::h() }\n",
        )
        self.refused("ladybug/a.rs:1", "ladybug path outside a use")

    def test_child_path_in_a_parent(self) -> None:
        self.tree(
            "mod a;\n",
            a="mod x;\npub fn f() { x::g() }\n",
            a__x="pub fn g() {}\n",
        )
        self.refused("ladybug/a.rs:2", "x:: outside a use")

    def test_raw_identifier_reads_as_the_plain_name(self) -> None:
        self.tree(
            "mod a;\n",
            a="mod r#match;\npub fn f() { r#match::g() }\n",
            a__match="pub fn g() {}\n",
        )
        self.refused("ladybug/a.rs:2", "match:: outside a use")

    def test_use_of_a_child_without_self(self) -> None:
        self.tree(
            "mod a;\n",
            a="mod x;\nuse x::g;\n",
            a__x="pub fn g() {}\n",
        )
        self.refused("ladybug/a.rs:2", "write self:: before a child module")

    def test_super_below_depth_one(self) -> None:
        self.tree(
            "mod a;\n",
            a="mod x;\nfn h() {}\n",
            a__x="use super::h;\n",
        )
        self.refused("ladybug/a/x.rs:1", "super below depth one")

    def test_glob_and_as_are_refused(self) -> None:
        for statement in (
            "use super::*;",
            "use super::h as g;",
            "use crate::store::ladybug::*;",
        ):
            with self.subTest(statement=statement):
                self.tree("mod a;\nfn h() {}\n", a=f"{statement}\n")
                self.refused("ladybug/a.rs:1", "glob or as")

    def test_importing_a_module_or_going_through_one(self) -> None:
        for statement in (
            "use super::b;",
            "use super::b::g;",
            "use crate::store::ladybug::b;",
            "use crate::store::ladybug::{b};",
        ):
            with self.subTest(statement=statement):
                self.tree(
                    "mod a;\nmod b;\n",
                    a=f"{statement}\n",
                    b="pub fn g() {}\n",
                )
                self.refused("ladybug/a.rs:1", "imports a module or goes through one")

    def test_importing_an_ancestor_of_ladybug(self) -> None:
        for statement in (
            "use crate::store;",
            "use crate::store as s;",
            "use crate::store::*;",
            "use crate::store::{self};",
            "use crate as root;",
        ):
            with self.subTest(statement=statement):
                self.tree("mod a;\n", a=f"{statement}\n")
                self.refused("ladybug/a.rs:1", "imports an ancestor of ladybug")

    def test_other_use_route_to_ladybug(self) -> None:
        self.tree(
            "mod a;\nfn h() {}\n", a="use ::neurostrata_mcp::store::ladybug::h;\n"
        )
        self.refused("ladybug/a.rs:1", "other route to ladybug")

    def test_child_item_through_store(self) -> None:
        for text in ("use crate::store::g;\n", "fn f() { crate::store::g() }\n"):
            with self.subTest(text=text):
                self.tree(
                    "mod a;\nmod b;\nuse self::b::g;\n",
                    a=text,
                    b="pub(super) fn g() {}\n",
                )
                self.refused("ladybug/a.rs:1", "child item through store")

    def test_crate_wide_macro_and_crate_forms(self) -> None:
        for text, reason in (
            ("#[macro_use]\nmod x {}\n", "macro_use"),
            ("#[macro_export]\nmacro_rules! m { () => {} }\n", "macro_export"),
            ("fn f() { extern crate core; }\n", "extern crate"),
        ):
            with self.subTest(reason=reason):
                self.tree("mod a;\n", a=text)
                self.refused("ladybug/a.rs:1", reason)

    def test_super_use_inside_a_body(self) -> None:
        self.tree("mod a;\nfn h() {}\n", a="fn f() { use super::h; h() }\n")
        self.assertEqual(
            self.cycles(1),
            [
                "import refused: src/store/ladybug/a.rs:1: import inside a body: super::h",
                "import refused: src/store/ladybug/a.rs:1: super:: outside a use",
            ],
        )

    def test_root_use_must_write_self_before_a_child(self) -> None:
        for statement, reason in (
            ("use a::f;", "write self:: before a child module"),
            ("use crate::store::ladybug::a::f;", "write self:: in the root"),
            ("use self::a as facade;", "glob or as"),
            ("use self::a::f as g;", "glob or as"),
            ("use self::a::*;", "glob or as"),
        ):
            with self.subTest(statement=statement):
                self.tree(f"mod a;\n{statement}\n", a="pub fn f() {}\n")
                self.refused("ladybug.rs:2", reason)

    def test_root_macro_may_not_reach_a_child(self) -> None:
        for body, reason in (
            ("crate::store::ladybug::h()", "ladybug path outside a use"),
            ("self::h()", "self:: outside a use"),
            ("a::f()", "a:: outside a use"),
            ("f()", "root macro names a child item"),
        ):
            with self.subTest(body=body):
                self.tree(
                    f"macro_rules! m {{ () => {{ {body} }} }}\n"
                    "mod a;\nuse self::a::f;\nfn h() {}\n",
                    a="pub(super) fn f() {}\n",
                )
                self.refused("ladybug.rs:1", reason)

    def test_root_macro_over_a_test_module_is_accepted(self) -> None:
        self.tree(
            "macro_rules! m { () => { fault::armed() } }\n"
            "#[cfg(test)]\nmod fault;\nmod a;\n",
            a="pub fn f() { m!() }\n",
            fault="pub fn armed() {}\n",
        )
        self.accepted()

    # --- allowed forms and what is skipped ---

    def test_visibility_clauses_are_not_paths(self) -> None:
        self.tree(
            "mod a;\n",
            a="pub(in crate::store::ladybug) struct S {\n"
            "    pub(in crate::store::ladybug) x: u8,\n}\n"
            "impl S {\n    pub(in crate::store::ladybug) fn f(&self) {}\n}\n"
            "pub(in crate::store::ladybug) fn g() {}\n",
        )
        self.accepted()

    def test_comments_and_strings_are_not_paths(self) -> None:
        self.tree(
            "mod a;\n",
            a='// super::b::g()\n/// self::x\n/* super::y */\n'
            'pub fn f() { let _ = ("super::b", r#"self::c"#, b"super::d"); }\n',
        )
        self.accepted()

    def test_the_forms_the_move_tool_writes(self) -> None:
        self.tree(
            "mod migration;\nuse self::migration::probe;\nstruct Marker;\n",
            migration="mod catalog;\npub(super) use self::catalog::probe;\n",
            migration__catalog="use crate::store::ladybug::Marker;\n"
            "pub(super) fn probe() { let _ = Marker; }\n",
        )
        self.accepted()

    def test_variant_of_a_root_type_is_accepted(self) -> None:
        self.tree(
            "mod a;\nenum Kind { One }\n",
            a="use super::Kind::One;\npub fn f() { let _ = One; }\n",
        )
        self.accepted()

    def test_whole_test_items_are_skipped(self) -> None:
        self.tree(
            "mod a;\nfn h() {}\n",
            a="#[cfg(test)]\nuse super::*;\n"
            "#[cfg(test)]\nfn probe() { super::h() }\n"
            "#[cfg(test)]\nmod tests { use super::*; }\n"
            "fn f() { let super_b = 1; let _ = super_b; }\n",
        )
        self.accepted()

    def test_local_named_like_a_sibling_is_not_a_reference(self) -> None:
        self.tree(
            "mod a;\nmod b;\n",
            a="pub fn f() { let b = 1; let _ = b; self_b(b) }\nfn self_b(_: i32) {}\n",
            b="pub fn g() {}\n",
        )
        self.accepted()

    def test_test_gated_part_of_a_production_item_is_not_skipped(self) -> None:
        for item in (
            "impl S {\n    #[cfg(test)]\n    fn probe(&self) { super::h() }\n}\n",
            "pub fn run() {\n    #[cfg(test)]\n    super::h();\n}\n\n",
        ):
            with self.subTest(item=item):
                self.tree("mod a;\nfn h() {}\n", a="struct S;\n" + item)
                self.refused("ladybug/a.rs:4", "super:: outside a use")

    def test_raw_identifier_in_a_use(self) -> None:
        self.tree(
            "mod a;\nmod b;\n", a="use super::r#b::g;\n", b="pub fn g() {}\n"
        )
        self.refused("ladybug/a.rs:1", "imports a module or goes through one")
        self.tree(
            "mod a;\nmod r#match;\nuse self::a::fa;\nuse self::r#match::g;\n",
            a="use super::r#g;\npub(super) fn fa() {}\n",
            match="use super::fa;\npub(super) fn g() {}\n",
        )
        self.cycle("a, match")

    def test_variant_resolves_on_its_type(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::a::fa;\nuse self::b::Kind;\n",
            a="use super::Kind::One;\npub(super) fn fa() {}\n",
            b="use super::fa;\npub(super) enum Kind { One }\n",
        )
        self.cycle("a, b")

    def test_test_only_root_binding_and_module_are_skipped(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::a::fa;\n#[cfg(test)]\nuse self::b::g;\n"
            "#[cfg(test)]\nmod t;\n",
            a="use super::g;\npub(super) fn fa() {}\n",
            b="use super::fa;\npub(super) fn g() {}\n",
            t="pub fn f() { super::a::fa() }\n",
        )
        self.accepted()

    def test_every_re_export_hop_is_followed(self) -> None:
        self.tree(
            "mod a;\nmod m;\nuse self::a::fa;\nuse self::m::g;\n",
            a="use super::g;\npub(super) fn fa() {}\n",
            m="mod p;\npub(super) use self::p::g;\n",
            m__p="mod q;\npub(super) use self::q::g;\n",
            m__p__q="use crate::store::ladybug::fa;\npub(super) fn g() {}\n",
        )
        self.cycle("a, m::p::q")

    def test_nested_braces_and_prefix_variants_are_refused(self) -> None:
        for statement, reason in (
            ("use super::{b::g};", "imports a module or goes through one"),
            ("use super::{h as g};", "glob or as"),
            ("use crate::store::ladybug::{b};", "imports a module or goes through one"),
            ("use crate::store::ladybug::{h as g};", "glob or as"),
            ("use super::super::h;", "imports a module or goes through one"),
            ("use store::ladybug::h;", "other route to ladybug"),
            ("fn f() { store::ladybug::h() }", "ladybug path outside a use"),
            ("use crate::store::{g};", "child item through store"),
            ("use crate::store::g as x;", "child item through store"),
            ("fn f() { store::g() }", "child item through store"),
            ("use crate::*;", "imports an ancestor of ladybug"),
        ):
            with self.subTest(statement=statement):
                self.tree(
                    "mod a;\nmod b;\nuse self::b::g;\nfn h() {}\n",
                    a=f"{statement}\n",
                    b="pub(super) fn g() {}\n",
                )
                self.refused("ladybug/a.rs:1", reason)

    def test_parent_may_not_glob_or_import_its_child(self) -> None:
        for statement, reason in (
            ("use self::x::*;", "glob or as"),
            ("use self::{x};", "imports a module or goes through one"),
        ):
            with self.subTest(statement=statement):
                self.tree("mod a;\n", a=f"mod x;\n{statement}\n", a__x="\n")
                self.refused("ladybug/a.rs:2", reason)

    def test_root_may_not_import_a_child_module(self) -> None:
        self.tree("mod a;\nuse self::a;\n", a="\n")
        self.refused("ladybug.rs:2", "imports a module or goes through one")

    def test_root_macro_with_super_or_bare_store_is_refused(self) -> None:
        for body, reason in (
            ("super::h()", "super:: outside a use"),
            ("store::ladybug::h()", "ladybug path outside a use"),
        ):
            with self.subTest(body=body):
                self.tree(
                    f"macro_rules! m {{ () => {{ {body} }} }}\nmod a;\n",
                    a="\n",
                )
                self.refused("ladybug.rs:1", reason)

    def test_aliases_outside_ladybug_are_left_alone(self) -> None:
        self.tree(
            "mod a;\n",
            a="use crate::config as settings;\n"
            "use crate::store::wal_header as header;\n"
            "use crate::config::*;\n",
        )
        self.accepted()

    def test_root_crate_wide_macro_forms_are_refused(self) -> None:
        for root, reason in (
            ("#[macro_use]\nmod a;\n", "macro_use"),
            ("#[macro_export]\nmacro_rules! m { () => {} }\nmod a;\n", "macro_export"),
        ):
            with self.subTest(reason=reason):
                self.tree(root, a="\n")
                self.refused("ladybug.rs:1", reason)

    def test_root_may_not_reach_a_child_around_self(self) -> None:
        for statement in (
            "use super::ladybug::a::f;",
            "use crate::store::ladybug as me;",
        ):
            with self.subTest(statement=statement):
                self.tree(f"mod a;\n{statement}\n", a="pub fn f() {}\n")
                self.refused("ladybug.rs:2", "write self:: in the root")

    def test_super_past_the_root_back_into_ladybug(self) -> None:
        self.tree(
            "mod a;\nmod b;\n",
            a="use super::super::ladybug::b::g;\n",
            b="pub fn g() {}\n",
        )
        self.refused("ladybug/a.rs:1", "imports a module or goes through one")

    def test_tuple_field_type_is_not_a_visibility_clause(self) -> None:
        self.tree("mod a;\nstruct T;\n", a="struct S(pub (super::T, u8));\n")
        self.refused("ladybug/a.rs:1", "super:: outside a use")

    def test_longer_path_sharing_a_child_name_is_not_refused(self) -> None:
        self.tree(
            "mod m;\n",
            m="mod schema;\nfn f() { crate::rdf::schema::g() }\n",
            m__schema="\n",
        )
        self.accepted()

    def test_compound_test_only_predicates_are_skipped(self) -> None:
        for predicate in ("all(test, unix)", "any(test)", "any(all(unix, test), test)"):
            with self.subTest(predicate=predicate):
                self.tree(
                    "mod a;\nfn h() {}\n",
                    a=f"#[cfg({predicate})]\nfn probe() {{ super::h() }}\n",
                )
                self.accepted()

    def test_root_may_not_bind_a_child_name_by_another_route(self) -> None:
        head = "mod a;\nuse self::a::Kind;\n"
        for statement, reason in (
            ("use crate::store::ladybug::Kind as h;", "write self:: in the root"),
            ("use crate::store::ladybug::Kind::One;", "write self:: in the root"),
            ("use super::ladybug::Kind as h;", "write self:: in the root"),
            ("use super::super::store::ladybug::Kind;", "write self:: in the root"),
            ("use Kind::One;", "re-imports a child item"),
            ("use self::Kind::One;", "re-imports a child item"),
            ("use self::Kind as h;", "re-imports a child item"),
        ):
            with self.subTest(statement=statement):
                self.tree(f"{head}{statement}\n", a="pub enum Kind { One }\n")
                self.refused("ladybug.rs:3", reason)

    def test_a_re_export_names_one_item(self) -> None:
        self.tree("mod a;\nuse self::a::Kind::One;\n", a="pub enum Kind { One }\n")
        self.refused("ladybug.rs:2", "re-export one item name")
        self.tree(
            "mod m;\n",
            m="mod p;\npub(super) use self::p::Kind::One;\n",
            m__p="pub enum Kind { One }\n",
        )
        self.refused("ladybug/m.rs:2", "re-export one item name")

    def test_root_macro_use_behind_any_attribute_form(self) -> None:
        for root in (
            "#![macro_use]\nmod a;\n",
            "#[cfg_attr(all(), macro_use)]\nmod a;\n",
        ):
            with self.subTest(root=root):
                self.tree(root, a="\n")
                self.refused("ladybug.rs:1", "macro_use")

    def test_another_module_path_holding_store_and_ladybug(self) -> None:
        self.tree("mod a;\n", a="use crate::rdf::store::ladybug::X;\n")
        self.refused("ladybug/a.rs:1", "other route to ladybug")

    def test_self_in_braces_on_a_type_is_not_a_module_import(self) -> None:
        for prefix in ("super", "crate::store::ladybug"):
            with self.subTest(prefix=prefix):
                self.tree(
                    "mod a;\nenum Kind { One }\n",
                    a=f"use {prefix}::Kind::{{self, One}};\n",
                )
                self.accepted()

    def test_a_child_may_not_re_export_what_it_imports(self) -> None:
        for statement in (
            "pub(super) use super::Kind::One;",
            "pub use crate::store::ladybug::Kind::One;",
            "pub(crate) use super::{Kind};",
        ):
            with self.subTest(statement=statement):
                self.tree(
                    "mod a;\nenum Kind { One }\n", a=f"{statement}\n"
                )
                self.refused("ladybug/a.rs:1", "re-exports an import")

    def test_a_use_inside_a_body_is_parsed_like_any_other(self) -> None:
        for statement in (
            "use crate::store::{ladybug::g};",
            "use crate::{store::ladybug::g};",
            "use crate::{store::{ladybug}};",
            "use crate::store as s;",
            "use crate::{store as s};",
            "use crate as root;",
            "use ::neurostrata_mcp::store::{ladybug::g};",
            "use crate::store::{g as h};",
            "use super::{b::g};",
        ):
            with self.subTest(statement=statement):
                self.tree(
                    "mod a;\nmod b;\nuse self::b::g;\n",
                    a=f"fn f() {{ {statement} }}\n",
                    b="pub(super) fn g() {}\n",
                )
                messages = self.cycles(1)
                self.assertTrue(
                    messages and all("import refused" in m for m in messages),
                    messages,
                )

    def test_a_body_use_built_by_a_macro_is_refused(self) -> None:
        for statement in (
            "use $crate::store as s;",
            "use $crate::{store as s};",
            "use $crate as root;",
            "use crate::$name as s;",
            "use $path;",
            "use $($part)*;",
        ):
            with self.subTest(statement=statement):
                self.tree(
                    "mod a;\n",
                    a=f"macro_rules! m {{ () => {{ {statement} }}; }}\n",
                )
                self.refused("ladybug/a.rs:1", "import inside a body: ")

    def test_a_body_use_outside_ladybug_is_left_alone(self) -> None:
        self.tree(
            "mod a;\n",
            a="fn f() {\n    use crate::store::{wal_header::Probe, wal_accounting as w};\n"
            "    use crate::config as settings;\n    use std::fmt::*;\n}\n",
        )
        self.accepted()

    # --- owners and cycles ---

    def test_cycle_through_root_reexports(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::a::f;\nuse self::b::g;\n",
            a="use super::{g};\npub(super) fn f() { g() }\n",
            b="use crate::store::ladybug::f;\npub(super) fn g() { f() }\n",
        )
        self.cycle("a, b")

    def test_nested_and_top_level_cycle(self) -> None:
        self.tree(
            "mod identity;\nmod migration;\nuse self::migration::probe;\n"
            "use self::identity::Marker;\n",
            identity="use super::probe;\npub(super) struct Marker;\n",
            migration="mod catalog;\npub(super) use self::catalog::probe;\n",
            migration__catalog="use crate::store::ladybug::Marker;\n"
            "pub(super) fn probe() {}\n",
        )
        self.cycle("identity, migration::catalog")

    def test_parent_and_child_cycle(self) -> None:
        self.tree(
            "mod migration;\nuse self::migration::step;\n",
            migration="mod catalog;\nuse self::catalog::probe;\n"
            "pub(super) fn step() { probe() }\n",
            migration__catalog="use crate::store::ladybug::step;\n"
            "pub(super) fn probe() { step() }\n",
        )
        self.cycle("migration, migration::catalog")

    def test_name_bound_twice_in_the_root_has_every_owner(self) -> None:
        closing = "use super::fa;\npub(super) fn g() {}\n"
        plain = "pub(super) fn g() {}\n"
        for b, third, members in ((closing, plain, "a, b"), (plain, closing, "a, c")):
            with self.subTest(members=members):
                self.tree(
                    "mod a;\nmod b;\nmod c;\nuse self::a::fa;\n"
                    "#[cfg(unix)]\nuse self::b::g;\n"
                    "#[cfg(not(unix))]\nuse self::c::g;\n",
                    a="use super::g;\npub(super) fn fa() {}\n",
                    b=b,
                    c=third,
                )
                self.cycle(members)

    def test_name_bound_twice_below_has_every_owner(self) -> None:
        self.tree(
            "mod a;\nmod m;\nuse self::a::fa;\nuse self::m::g;\n",
            a="use super::g;\npub(super) fn fa() {}\n",
            m="mod p;\nmod q;\n#[cfg(unix)]\npub(super) use self::p::g;\n"
            "#[cfg(not(unix))]\npub(super) use self::q::g;\n",
            m__p="pub(super) fn g() {}\n",
            m__q="use crate::store::ladybug::fa;\npub(super) fn g() {}\n",
        )
        self.cycle("a, m::q")

    def test_every_refusal_and_cycle_is_reported(self) -> None:
        self.tree(
            "mod a;\nmod b;\nuse self::a::f;\nuse self::b::g;\n",
            a="use super::g;\nuse super::*;\npub(super) fn f() {}\n",
            b="use super::f;\npub(super) fn g() { super::f() }\n",
        )
        self.assertEqual(
            self.cycles(1),
            [
                "import cycle between child modules: a, b",
                "import refused: src/store/ladybug/a.rs:2: glob or as: super::*",
                "import refused: src/store/ladybug/b.rs:2: super:: outside a use",
            ],
        )

    def test_real_tree_passes_and_is_not_vacuous(self) -> None:
        spec = importlib.util.spec_from_file_location("split_under_test", SCRIPT)
        module = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = module
        spec.loader.exec_module(module)
        refusals, edges = module.find_import_edges(str(REPO_ROOT))
        self.assertEqual(refusals, [])
        self.assertEqual(module.find_cycles(edges), [])
        self.assertIn(
            "store::ladybug::wal_probe", edges["store::ladybug::wal_recovery"]
        )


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
                "commit_history",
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
            EXPECTED_AUTHORITATIVE_TEST_MANIFEST,
        )
        skip_if_shallow_clone_missing_commit(
            self,
            baseline["commit"],
            "validate the baseline artifact against the clean tree",
        )

        source_bytes = git_show_bytes(baseline["commit"], baseline["source_file"])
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
        source_tokens = rust_tokenize(source_text)
        track_caller_attr_lines = simple_attribute_lines(
            source_tokens, ("#", "[", "track_caller", "]")
        )
        self.assertEqual(len(track_caller_attr_lines), 8)
        self.assertEqual(
            track_caller_attr_lines,
            [8951, 8986, 9002, 9021, 9047, 9069, 9408, 9498],
        )
        self.assertNotIn(9059, track_caller_attr_lines)
        self.assertIn("#[track_caller]", lines[9059 - 1])
        self.assertTrue(lines[9059 - 1].lstrip().startswith("//"))
        cfg_test_attr_lines = simple_attribute_lines(
            source_tokens, ("#", "[", "cfg", "(", "test", ")", "]")
        )
        expected_commit_history = {
            "commit": "45b91cbd16069b11cb723de87dffb5e02c0c6165",
            "path": "src/store/ladybug.rs",
            "since": "2026-11-20T18:12:41-05:00",
            "until": "2026-12-20T18:12:41-05:00",
            "window_days": 30,
            "count": 70,
        }
        self.assertEqual(baseline["commit_history"], expected_commit_history)
        self.assertEqual(baseline["commit"], expected_commit_history["commit"])
        self.assertEqual(baseline["source_file"], expected_commit_history["path"])
        if git_is_shallow_repository():
            with self.subTest("commit_history_count_in_shallow_clone"):
                self.skipTest(
                    "repository is a shallow clone, so the pinned "
                    f"commit-history count ({expected_commit_history['count']}) "
                    "cannot be recomputed; run 'git fetch --unshallow' to check it"
                )
        else:
            commits_result = subprocess.run(
                [
                    "git",
                    "-C",
                    str(REPO_ROOT),
                    "rev-list",
                    "--count",
                    f"--since={expected_commit_history['since']}",
                    f"--until={expected_commit_history['until']}",
                    expected_commit_history["commit"],
                    "--",
                    expected_commit_history["path"],
                ],
                capture_output=True,
                text=True,
                timeout=20,
            )
            self.assertEqual(commits_result.returncode, 0, commits_result.stderr)
            self.assertEqual(
                int(commits_result.stdout.strip()),
                expected_commit_history["count"],
            )

        eval_registry_raw = git_show_bytes(
            baseline["commit"], "eval/registry.json"
        ).decode("utf-8")
        eval_registry = json.loads(eval_registry_raw)
        suites = eval_registry["suites"]
        ladybug_path_re = re.compile(
            r"store::ladybug(?:::[A-Za-z_][A-Za-z0-9_]*)+"
        )
        ladybug_test_refs = [
            test
            for suite in suites.values()
            for test in suite.get("tests", [])
            if test.startswith("store::ladybug::")
        ]
        store_migration_refs = [
            test
            for test in ladybug_test_refs
            if test.startswith("store::ladybug::store_migration::")
        ]
        non_migration_refs = [
            test
            for test in ladybug_test_refs
            if not test.startswith("store::ladybug::store_migration::")
        ]
        duplicate_test_names = {
            name: count
            for name, count in sorted(Counter(ladybug_test_refs).items())
            if count > 1
        }
        expected_eval_registry = {
            "suites_total": len(suites),
            "suites_referencing_ladybug": sum(
                1
                for suite in suites.values()
                if "ladybug" in json.dumps(suite)
            ),
            "unique_ladybug_paths": len(
                set(ladybug_path_re.findall(eval_registry_raw))
            ),
            "tests_refs": len(non_migration_refs),
            "tests_refs_total": len(ladybug_test_refs),
            "tests_refs_unique_total": len(set(ladybug_test_refs)),
            "tests_refs_non_migration_unique": len(set(non_migration_refs)),
            "store_migration_refs": len(store_migration_refs),
            "duplicate_test_names": duplicate_test_names,
            "tests_refs_rule": TESTS_REFS_RULE,
        }
        self.assertEqual(expected_eval_registry["tests_refs"], 139)
        self.assertEqual(expected_eval_registry["tests_refs_total"], 160)
        self.assertEqual(expected_eval_registry["tests_refs_unique_total"], 159)
        self.assertEqual(
            expected_eval_registry["tests_refs_non_migration_unique"], 138
        )
        self.assertEqual(expected_eval_registry["store_migration_refs"], 21)
        self.assertEqual(
            duplicate_test_names,
            {"store::ladybug::tests::lexical_owner_parity": 2},
        )
        self.assertEqual(
            baseline["static_counts"],
            {
                "test_declarations": test_attr + tokio_test_attr,
                "test_attr": test_attr,
                "tokio_test_attr": tokio_test_attr,
                "cfg_test_occurrences": len(cfg_test_attr_lines),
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
                "track_caller": len(track_caller_attr_lines),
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
                "commits_30d": expected_commit_history["count"],
                "eval_registry": expected_eval_registry,
                "vector_store_impl": block_range(
                    r"^impl VectorStore for LadybugStore \{$"
                ),
                "search_inner_with_prefilter": block_range(
                    r"^async fn search_inner_with_prefilter\("
                ),
            },
        )

        with tempfile.TemporaryDirectory() as tmp:
            clean_root = Path(tmp)
            write(clean_root, baseline["source_file"], source_text)
            out = clean_root / "baseline-inventory.json"
            result = inventory(clean_root, out)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stderr, "")
            manifest = json.loads(out.read_text(encoding="utf-8"))
        manifest_items = manifest["items"]
        canonical_items = sorted(manifest_items, key=lambda item: item["key"])
        for item in manifest_items:
            self.assertIn("module", item)
            self.assertIsInstance(item["module"], str)
            self.assertTrue(
                item["module"] == "store::ladybug"
                or item["module"].startswith("store::ladybug::")
            )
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
            {
                "kind": "source_guard_test",
                "path": "tests/raw_distance_contract.rs",
                "source_literal": "src/store/ladybug.rs",
                "anchors": [
                    {
                        "line": 16,
                        "symbol": "exact_identifier_source_paths_exist",
                    },
                    {
                        "line": 78,
                        "symbol": "ladybug_store_overrides_contract_methods",
                    },
                ],
            },
            {
                "kind": "source_guard_test",
                "path": "tests/recall_exact_identifier.rs",
                "source_literal": "src/store/ladybug.rs",
                "anchors": [
                    {
                        "line": 125,
                        "symbol": "raw_distance_lane_source_carries_the_semantic_contract",
                    },
                    {
                        "line": 213,
                        "symbol": "exact_match_predicates_match_exactly_and_nothing_else",
                    },
                    {
                        "line": 215,
                        "symbol": "exact_match_predicates_match_exactly_and_nothing_else",
                    },
                ],
            },
            {
                "kind": "source_guard_test",
                "path": "tests/vocabulary/v8_decision_test.rs",
                "source_literal": "src/store/ladybug.rs",
                "anchors": [
                    {
                        "line": 65,
                        "symbol": "vocabulary_version_and_tool_summaries_are_consistent",
                    }
                ],
            },
            {
                "kind": "source_anchor",
                "path": "src/store/ladybug.rs",
                "line": 50714,
                "symbol": "include_str!",
                "anchor": 'let src = include_str!("ladybug.rs");',
            },
            {
                "kind": "source_anchor",
                "path": "src/store/ladybug.rs",
                "line": 40284,
                "symbol": "for_testing_uses_small_max_db_size",
                "anchor": "fn for_testing_uses_small_max_db_size() {",
            },
            {
                "kind": "capability_anchor",
                "path": "docs/capabilities.json",
                "line": 66,
                "symbol": "ontology_catalog_project",
                "file": "src/store/ladybug.rs",
                "anchor": {
                    "kind": "rust_fn",
                    "file": "src/store/ladybug.rs",
                    "symbol": "ontology_catalog_project",
                },
            },
        ]
        self.assertEqual(baseline["guards"], expected_guards)
        for guard in expected_guards:
            guard_path = REPO_ROOT / guard["path"]
            self.assertTrue(guard_path.is_file(), guard["path"])
            if guard["kind"] == "source_guard_test":
                guard_text = git_show_bytes(
                    baseline["commit"], guard["path"]
                ).decode("utf-8")
                guard_tokens = rust_tokenize(guard_text)
                expected_lines = {anchor["line"] for anchor in guard["anchors"]}
                self.assertTrue(
                    source_guard_matches(
                        guard_text, guard["source_literal"], expected_lines
                    ),
                    guard["path"],
                )
                declared_symbols = {
                    guard_tokens[index + 1].text
                    for index, token in enumerate(guard_tokens[:-1])
                    if token.text == "fn"
                    and guard_tokens[index + 1].kind == "ident"
                }
                for anchor in guard["anchors"]:
                    self.assertIn(anchor["symbol"], declared_symbols, guard["path"])
            elif guard["kind"] == "source_anchor":
                anchor_line = lines[guard["line"] - 1]
                self.assertEqual(anchor_line.strip(), guard["anchor"])
                self.assertIn(guard["symbol"], anchor_line)
        capabilities_text = git_show_bytes(
            baseline["commit"], "docs/capabilities.json"
        ).decode("utf-8")
        capabilities = json.loads(capabilities_text)
        capability_lines = capabilities_text.splitlines()
        capability_anchor = expected_guards[-1]
        self.assertEqual(
            capability_lines[capability_anchor["line"] - 1].strip(),
            '"file": "src/store/ladybug.rs",',
        )
        self.assertEqual(
            capability_lines[capability_anchor["line"]].strip(),
            '"symbol": "ontology_catalog_project"',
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
        self.assertIn(capability_anchor["anchor"], capability_entries)

        expected_commands = [
            (
                'mkdir -p "$TMPDIR/ladybug-module-split-base-45b91cbd" && '
                "git archive 45b91cbd16069b11cb723de87dffb5e02c0c6165 | "
                'tar -x -C "$TMPDIR/ladybug-module-split-base-45b91cbd" && '
                "python3 scripts/verify-store-split.py inventory "
                '--root "$TMPDIR/ladybug-module-split-base-45b91cbd" '
                '--out "$TMPDIR/ladybug-module-split-baseline-inventory.json"'
            ),
            "wc -l -c src/store/ladybug.rs",
            "shasum -a 256 src/store/ladybug.rs",
            (
                "git rev-list --count "
                "--since=2026-11-20T18:12:41-05:00 "
                "--until=2026-12-20T18:12:41-05:00 "
                "45b91cbd16069b11cb723de87dffb5e02c0c6165 "
                "-- src/store/ladybug.rs"
            ),
            (
                "python3 scripts/test_verify_store_split.py "
                "BaselineArtifactTests.test_baseline_artifact_matches_clean_tree"
            ),
            "bash scripts/test-verify-store-split.sh",
        ]
        self.assertEqual(baseline["commands"], expected_commands)
        for command in expected_commands:
            self.assertNotIn(str(REPO_ROOT), command)
            self.assertFalse(command.startswith("/"))

    def test_ci_workflow_runs_store_split_verifier_and_move_gate(self) -> None:
        workflow = (
            REPO_ROOT / ".github/workflows/ci.yml"
        ).read_text(encoding="utf-8")
        job_match = re.search(
            r"(?ms)^  scripts:\n.*?(?=^  [A-Za-z0-9_-]+:\n|\Z)", workflow
        )
        self.assertIsNotNone(job_match)
        scripts_job = job_match.group(0)
        self.assertIn("fetch-depth: 0", scripts_job)
        self.assertIn("bash scripts/test-verify-store-split.sh", scripts_job)
        self.assertIn(
            "python3 scripts/verify-store-split.py layout --root . --enforce --enforce-cycles --config docs/features-api/store-layout.json\n",
            scripts_job,
        )
        self.assertIn(
            "python3 scripts/verify-store-split.py layout --root . --only "
            "src/store/ladybug/{intake,graph_read,files,search,lexical,"
            "vector_store,vector_store/export,vector_store/relink,"
            "vector_store/generation,vector_store/mutate,vector_store/init,"
            "vector_store/upsert}.rs --require-all\n",
            scripts_job,
        )
        # Production moves are proven by the conservation gate. The pinned M1
        # approved-delta step was retired in M2a: any production move failed it.
        self.assertIn("python3 -I scripts/verify-store-move.py ci", scripts_job)
        # M4.1: the extraction gate and its own tests run beside the move gate.
        self.assertIn("python3 -I scripts/test_verify_store_extraction.py\n", scripts_job)
        self.assertIn("python3 -I scripts/verify-store-extraction.py ci --base-ref", scripts_job)

    def test_source_guard_validation_rejects_comment_only_reference(self) -> None:
        comment_only = (
            '// "src/store/ladybug.rs"\n'
            '/// "src/store/ladybug.rs"\n'
            '/* "src/store/ladybug.rs" */\n'
            "fn fake_guard() {}\n"
        )
        self.assertEqual(
            source_guard_reference_lines(comment_only, "src/store/ladybug.rs"),
            set(),
        )
        self.assertFalse(
            source_guard_matches(comment_only, "src/store/ladybug.rs", {1})
        )
        unrelated = 'fn fake_guard() { let _ = "src/store/other.rs"; }\n'
        self.assertFalse(
            source_guard_matches(unrelated, "src/store/ladybug.rs", {1})
        )


class PunctuationJointnessTests(unittest.TestCase):
    def test_joint_vs_separated_shifts_produce_distinct_hashes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            base_root = tmp_path / "base"
            changed_root = tmp_path / "changed"
            extracted_root = tmp_path / "extracted"
            base_src = (
                "macro_rules! pick { (>>) => { 2 }; (> >) => { 1 }; }\n"
                "mod inner { fn value() -> i32 { pick!(>>) } }\n"
            )
            changed_src = (
                "macro_rules! pick { (>>) => { 2 }; (> >) => { 1 }; }\n"
                "mod inner { fn value() -> i32 { pick!(> >) } }\n"
            )
            write(base_root, "src/store/ladybug.rs", base_src)
            write(changed_root, "src/store/ladybug.rs", changed_src)
            write(
                extracted_root,
                "src/store/ladybug.rs",
                "macro_rules! pick { (>>) => { 2 }; (> >) => { 1 }; }\nmod inner;\n",
            )
            write(
                extracted_root,
                "src/store/ladybug/inner.rs",
                "fn value() -> i32 { pick!(>>) }\n",
            )
            base_inv = tmp_path / "base.json"
            self.assertEqual(inventory(base_root, base_inv).returncode, 0)

            changed = verify(base_inv, changed_root)
            self.assertEqual(changed.returncode, 1)
            self.assertIn("changed: fn:store::ladybug::inner::value", changed.stderr)

            extracted = verify(base_inv, extracted_root)
            self.assertEqual(extracted.returncode, 0, extracted.stderr)

    def test_shift_combinations_comments_and_nested_generics(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            case_idx = 0

            def inv_hash(src: str) -> str:
                nonlocal case_idx
                case_idx += 1
                root = tmp_path / f"case-{case_idx}"
                write(root, "src/store/ladybug.rs", src)
                out = root / "inv.json"
                res = inventory(root, out)
                self.assertEqual(res.returncode, 0, res.stderr)
                items = json.loads(out.read_text(encoding="utf-8"))["items"]
                return next(
                    i["hash"] for i in items if i["key"] == "fn:store::ladybug::f"
                )

            self.assertNotEqual(
                inv_hash("fn f() { m!(<<); }\n"),
                inv_hash("fn f() { m!(< <); }\n"),
            )
            self.assertNotEqual(
                inv_hash("fn f() { m!(>>); }\n"),
                inv_hash("fn f() { m!(>/**/>); }\n"),
            )
            triples = {
                inv_hash("fn f() { m!(>>>); }\n"),
                inv_hash("fn f() { m!(>> >); }\n"),
                inv_hash("fn f() { m!(> >>); }\n"),
                inv_hash("fn f() { m!(> > >); }\n"),
            }
            self.assertEqual(len(triples), 4)

            base_root = tmp_path / "gen_base"
            split_root = tmp_path / "gen_split"
            generic_src = (
                "struct Foo<T>(T);\n"
                "mod ops { impl<T> Foo<Option<T>> { fn get(&self) -> &Option<T> { &self.0 } } }\n"
            )
            write(base_root, "src/store/ladybug.rs", generic_src)
            write(split_root, "src/store/ladybug.rs", "struct Foo<T>(T);\nmod ops;\n")
            write(
                split_root,
                "src/store/ladybug/ops.rs",
                "impl<T> Foo<Option<T>> { fn get(&self) -> &Option<T> { &self.0 } }\n",
            )
            base_inv = tmp_path / "gen_base.json"
            self.assertEqual(inventory(base_root, base_inv).returncode, 0)
            res = verify(base_inv, split_root)
            self.assertEqual(res.returncode, 0, res.stderr)

    def test_terminal_semicolon_jointness_does_not_leak_across_items(self) -> None:
        cases = [
            (
                "use_before_attr",
                "use a::b;#[allow(dead_code)] fn f() {}\n",
                "use a::b;\n#[allow(dead_code)] fn f() {}\n",
            ),
            (
                "const_before_attr_reordered",
                "const A: i32 = 1;#[inline] fn b() {}\n",
                "#[inline] fn b() {}\nconst A: i32 = 1;\n",
            ),
        ]
        for label, base_src, current_src in cases:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                base_root = tmp_path / "base"
                current_root = tmp_path / "current"
                write(base_root, "src/store/ladybug.rs", base_src)
                write(current_root, "src/store/ladybug.rs", current_src)
                base_inv = tmp_path / "base.json"
                self.assertEqual(inventory(base_root, base_inv).returncode, 0)
                res = verify(base_inv, current_root)
                self.assertEqual(res.returncode, 0, f"{label}: {res.stderr}")


class PathAttributeGuardTests(unittest.TestCase):
    def test_path_attribute_variants_rejected_in_inventory_verify_and_layout(self) -> None:
        cases = [
            (
                "exact_repro",
                '#[path = "alternate.rs"]\nmod chosen;\n',
            ),
            (
                "raw_r_path",
                '#[r#path = "alternate.rs"]\nmod chosen;\n',
            ),
            (
                "inner_path",
                '#[allow(dead_code)]\nmod wrap { #![path = "alternate.rs"] }\n',
            ),
            (
                "cfg_attr_path",
                '#[cfg_attr(all(), path = "alternate.rs")]\nmod chosen;\n',
            ),
            (
                "cfg_attr_multi_path",
                '#[cfg_attr(all(), allow(dead_code), path = "alternate.rs")]\nmod chosen;\n',
            ),
            (
                "nested_cfg_attr_path",
                '#[cfg_attr(all(), cfg_attr(unix, path = "alternate.rs"))]\nmod chosen;\n',
            ),
            (
                "inside_inline_mod",
                'mod outer { #[path = "alternate.rs"] mod inner; }\n',
            ),
            (
                "inside_fn_body",
                'fn f() { #[path = "alternate.rs"] mod inner; }\n',
            ),
        ]
        for label, source in cases:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                root = tmp_path / "repo"
                write(root, "src/store/ladybug.rs", source)
                write(root, "src/store/alternate.rs", "pub fn val() -> i32 { 2 }\n")
                out = tmp_path / "inv.json"
                inv = inventory(root, out)
                self.assertEqual(inv.returncode, 1, f"{label}: inventory must fail")
                self.assertIn("#[path]", inv.stderr)

                base_root = tmp_path / "base"
                write(base_root, "src/store/ladybug.rs", "pub fn ok() {}\n")
                base_inv = tmp_path / "base.json"
                self.assertEqual(inventory(base_root, base_inv).returncode, 0)
                ver = verify(base_inv, root)
                self.assertEqual(ver.returncode, 1, f"{label}: verify must fail")
                self.assertIn("#[path]", ver.stderr)

                cfg = write_layout_config(root, {})
                lay = run_layout(root, "--config", str(cfg), "--enforce")
                self.assertEqual(lay.returncode, 1, f"{label}: layout must fail")
                doc = json.loads(lay.stdout)
                self.assertTrue(
                    any(v["rule"] == "path_attribute" for v in doc["violations"]),
                    f"{label}: expected path_attribute violation, got {doc['violations']}",
                )

    def test_namespaced_path_attr_and_predicate_only_path_pass(self) -> None:
        source = (
            "#[path::custom_attr]\n"
            "#[cfg_attr(not(path), allow(dead_code))]\n"
            'pub fn ok() -> &\'static str { "#[path = \\"ignored.rs\\"]" }\n'
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            root = tmp_path / "repo"
            write(root, "src/store/ladybug.rs", source)
            out = tmp_path / "inv.json"
            inv = inventory(root, out)
            self.assertEqual(inv.returncode, 0, inv.stderr)
            cfg = write_layout_config(root, {})
            lay = run_layout(root, "--config", str(cfg), "--enforce")
            self.assertEqual(lay.returncode, 0, lay.stdout + lay.stderr)
            doc = json.loads(lay.stdout)
            self.assertEqual(doc["counts"]["by_rule"]["path_attribute"], 0)


if __name__ == "__main__":
    unittest.main()
