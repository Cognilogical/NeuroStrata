#!/usr/bin/env python3
"""Self-test for scripts/check-impl-spans.py (TDD red-first, spec item 4.7).

The script ships in the same commit as this file, so importing it fails until it
exists: that is the red. What the checks below pin, from
docs/superpowers/specs/2026-12-25-ladybug-m5-prep-design.md 4.7 - the script
"reports every top-level `impl` span in src/store/ladybug.rs and exits 1 above
2,000 lines" - is:

    python3 -I scripts/check-impl-spans.py [PATH]

    PATH       defaults to the repository's src/store/ladybug.rs, resolved from
               the script's own location, so the caller's working directory and
               the repository root need not agree.

    Exit 0     every top-level impl span is at most LIMIT lines.
    Exit 1     at least one span is longer; the span is named as
               `<path>:<start>-<end>`.
    Exit 2     the input cannot be measured: a path the run cannot read, a file
               with no top-level impl, an impl whose braces never balance, or a
               `}` with no opener. It fails closed on purpose: a lexer that
               breaks may not report a clean bill of health.

    The run ends with a line naming the largest span.

Library surface driven here:

    LIMIT              int, the default limit: 2000
    impl_spans(text)   -> list[Span], top-level impls in source order
    Span.start         1-based line of the `impl` keyword, never an attribute
    Span.end           1-based line of the block's closing `}`
    Span.lines         end - start + 1
    Span.header        the `impl` line, stripped of whitespace and of a
                       trailing `{` or `{}`

    impl_spans counts no brace inside a string, byte string, raw string, char
    literal, line comment or block comment, nor one inside an item nested in the
    block. An `impl` inside a `mod` or a function body is not top-level and is
    not reported. It raises ValueError naming the line when braces do not
    balance, because a span that never closes cannot be measured.
"""
import importlib.util
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check-impl-spans.py")
REPO_ROOT = Path(__file__).resolve().parents[1]
STORE_ROOT = REPO_ROOT / "src/store/ladybug.rs"

CHECKER = None


def load_checker():
    if not SCRIPT.is_file():
        raise FileNotFoundError(
            f"{SCRIPT} is missing: item 4.7 ships it with this self-test, and "
            "the self-test ships before the impl cut"
        )
    spec = importlib.util.spec_from_file_location("check_impl_spans", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    # Before 3.15, a dataclass with postponed annotations looks its module
    # up in sys.modules while the module is still executing.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def setUpModule():
    global CHECKER
    CHECKER = load_checker()


def lines(*text):
    """A fixture whose line numbers are the order of its arguments."""
    return "\n".join(text) + "\n"


def shape(spans):
    return [(span.start, span.end, span.header) for span in spans]


def run_checker(*args, cwd=None):
    return subprocess.run(
        [sys.executable, "-I", str(SCRIPT), *args],
        cwd=str(cwd if cwd is not None else REPO_ROOT),
        capture_output=True,
        text=True,
    )


def padded_impl(length, name):
    """One impl of exactly `length` lines, then a two-line file tail."""
    filler = ["    // padding"] * (length - 2)
    return "\n".join([f"impl {name} {{", *filler, "}", "", "impl Small {}"]) + "\n"


class SpanFinding(unittest.TestCase):
    def test_a_plain_impl_span_is_inclusive_and_starts_at_the_keyword(self):
        text = lines(
            "impl LadybugStore {",
            "    fn a(&self) {}",
            "",
            "    fn b(&self) {}",
            "}",
        )
        spans = CHECKER.impl_spans(text)
        self.assertEqual(shape(spans), [(1, 5, "impl LadybugStore")])
        self.assertEqual(spans[0].lines, 5)

    def test_a_brace_in_a_string_or_byte_string_does_not_end_the_block(self):
        text = lines(
            "impl Signs {",
            '    fn close(&self) -> String { "}".to_string() }',
            '    fn open(&self) -> String { "{".to_string() }',
            '    fn both(&self) -> String { "{{}}}}{{".to_string() }',
            '    fn byte(&self) -> usize { b"}".len() }',
            "}",
            "",
            "impl Tail {}",
        )
        self.assertEqual(
            shape(CHECKER.impl_spans(text)),
            [(1, 6, "impl Signs"), (8, 8, "impl Tail")],
        )

    def test_a_brace_in_a_raw_string_does_not_end_the_block(self):
        text = lines(
            "impl Raw {",
            '    fn one(&self) -> usize { r"}}".len() }',
            '    fn two(&self) -> usize { r#"a "} b"#.len() }',
            '    fn three(&self) -> usize { r##"}"# }"##.len() }',
            "}",
            "",
            "impl Tail {}",
        )
        self.assertEqual(
            shape(CHECKER.impl_spans(text)),
            [(1, 5, "impl Raw"), (7, 7, "impl Tail")],
        )

    def test_a_brace_in_a_char_literal_does_not_end_the_block(self):
        text = lines(
            "impl Chars {",
            "    fn a(&self) -> char { '}' }",
            "    fn b(&self) -> char { '{' }",
            "    fn c(&self) -> char { '\\'' }",
            "    fn d(&self) -> char { '\\u{7d}' }",
            "}",
            "",
            "impl Tail {}",
        )
        self.assertEqual(
            shape(CHECKER.impl_spans(text)),
            [(1, 6, "impl Chars"), (8, 8, "impl Tail")],
        )

    def test_a_brace_in_a_comment_does_not_end_the_block(self):
        text = lines(
            "impl Comments {",
            "    // }}} {",
            "    // don't let an apostrophe open a literal",
            '    // " and a quote opens nothing either',
            "    /* } { */",
            "    /*",
            "       }",
            "    */",
            "    /// }",
            "    fn a(&self) {}",
            "}",
            "",
            "impl Tail {}",
        )
        self.assertEqual(
            shape(CHECKER.impl_spans(text)),
            [(1, 11, "impl Comments"), (13, 13, "impl Tail")],
        )

    def test_braces_of_items_nested_in_the_block_do_not_end_it(self):
        text = lines(
            "impl Nested {",
            "    fn a(&self) -> u8 {",
            "        struct Inner { x: u8 }",
            "        match 1 {",
            "            1 => 0,",
            "            _ => 1,",
            "        }",
            "    }",
            "    fn b(&self) {}",
            "}",
            "",
            "impl Tail {}",
        )
        self.assertEqual(
            shape(CHECKER.impl_spans(text)),
            [(1, 10, "impl Nested"), (12, 12, "impl Tail")],
        )

    def test_generic_trait_and_where_clause_impls_are_all_reported(self):
        text = lines(
            "impl RowResult for Vec<Value> {",
            "    fn rows(&self) {}",
            "}",
            "impl<E> RowResult for Result<Vec<Value>, E>",
            "where",
            "    E: std::fmt::Debug,",
            "{",
            "    fn rows(&self) {}",
            "}",
            "impl<'a, 'db> LiveView<'a, 'db> {",
            "    fn view(&self) {}",
            "}",
            "unsafe impl Send for Bag {}",
            "impl<T: Clone> Bag<T> {}",
        )
        self.assertEqual(
            shape(CHECKER.impl_spans(text)),
            [
                (1, 3, "impl RowResult for Vec<Value>"),
                (4, 9, "impl<E> RowResult for Result<Vec<Value>, E>"),
                (10, 12, "impl<'a, 'db> LiveView<'a, 'db>"),
                (13, 13, "unsafe impl Send for Bag"),
                (14, 14, "impl<T: Clone> Bag<T>"),
            ],
        )

    def test_cfg_attributes_do_not_move_the_span_start_or_hide_the_impl(self):
        text = lines(
            "#[cfg(test)]",
            "impl Debug for FormScanCounts {",
            "    fn fmt(&self) {}",
            "}",
            "",
            "#[cfg(all(test, unix))]",
            "#[allow(dead_code)]",
            "impl Clone for FormScanCounts {}",
            "",
            "#[cfg(test)]",
            "mod nested_tests {",
            "    impl Hidden {}",
            "}",
        )
        self.assertEqual(
            shape(CHECKER.impl_spans(text)),
            [
                (2, 4, "impl Debug for FormScanCounts"),
                (8, 8, "impl Clone for FormScanCounts"),
            ],
        )

    def test_an_impl_inside_a_module_is_not_a_top_level_span(self):
        text = lines(
            "mod inner {",
            "    impl Hidden {",
            "        fn a(&self) {}",
            "    }",
            "}",
            "",
            "pub(crate) fn production() {}",
            "",
            "impl Shown {",
            "    fn b(&self) {}",
            "}",
        )
        self.assertEqual(shape(CHECKER.impl_spans(text)), [(9, 11, "impl Shown")])

    def test_an_impl_inside_a_function_body_is_not_a_top_level_span(self):
        text = lines(
            "fn make() {",
            "    impl Local {",
            "        fn a(&self) {}",
            "    }",
            "}",
        )
        self.assertEqual(CHECKER.impl_spans(text), [])


class HeaderBraces(unittest.TestCase):
    def test_a_brace_in_the_header_is_not_the_body(self):
        body = "    fn f() {}\n" * 2100
        for header in (
            "impl Foo for Bar<{ 0 }>",
            "impl Foo for Bar<{ 0 }, { 1 }>",
            "impl Foo for [u8; { 4 }]",
        ):
            with self.subTest(header=header):
                spans = CHECKER.impl_spans(f"{header} {{\n{body}}}\n")
                self.assertEqual([(s.start, s.end) for s in spans], [(1, 2102)])


class UnmeasurableInput(unittest.TestCase):
    def test_an_unclosed_impl_raises_and_names_its_line(self):
        text = lines(
            *[f"// padding {index}" for index in range(11)],
            "impl Open {",
            "    fn a(&self) {}",
        )
        with self.assertRaises(ValueError) as raised:
            CHECKER.impl_spans(text)
        self.assertIn("12", str(raised.exception))

    def test_a_closing_brace_with_no_opener_raises(self):
        text = lines("}", "impl Fine {}")
        with self.assertRaises(ValueError):
            CHECKER.impl_spans(text)


class TreeCase(unittest.TestCase):
    """A throwaway directory holding one synthetic store root."""

    def write_tree(self, text):
        directory = Path(tempfile.mkdtemp(prefix="check-impl-spans-"))
        self.addCleanup(shutil.rmtree, directory, ignore_errors=True)
        path = directory / "ladybug.rs"
        path.write_text(text, encoding="utf-8")
        return path


class LimitBoundary(TreeCase):
    def test_the_default_limit_is_two_thousand_lines(self):
        self.assertEqual(CHECKER.LIMIT, 2000)

    def test_a_two_thousand_line_span_passes_in_a_longer_file(self):
        path = self.write_tree(padded_impl(2000, "Big"))
        result = run_checker(str(path))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_a_two_thousand_and_one_line_span_fails_and_is_named(self):
        path = self.write_tree(padded_impl(2001, "Big"))
        result = run_checker(str(path))
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn(f"{path}:1-2001", output)
        self.assertIn("largest", output)


class FailClosed(TreeCase):
    def test_a_path_that_cannot_be_read_is_not_a_pass(self):
        directory = Path(tempfile.mkdtemp(prefix="check-impl-spans-"))
        self.addCleanup(shutil.rmtree, directory, ignore_errors=True)
        missing = directory / "absent.rs"
        result = run_checker(str(missing))
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertIn(str(missing), output)

    def test_an_unbalanced_impl_is_not_a_pass(self):
        path = self.write_tree(
            lines(
                "fn production() {}",
                "",
                "impl Open {",
                "    fn a(&self) {}",
            )
        )
        result = run_checker(str(path))
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)
        self.assertIn("unbalanced", output.lower())

    def test_a_closing_brace_with_no_opener_is_not_a_pass(self):
        path = self.write_tree(lines("fn a() {}", "}", "impl Fine {}"))
        result = run_checker(str(path))
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)

    def test_a_file_with_no_top_level_impl_is_not_a_pass(self):
        path = self.write_tree(
            lines(
                "#[cfg(test)]",
                "mod tests {",
                "    impl Nested {}",
                "}",
            )
        )
        result = run_checker(str(path))
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 2, output)


class RealStoreRoot(unittest.TestCase):
    def test_the_default_target_is_found_from_another_directory(self):
        with tempfile.TemporaryDirectory() as elsewhere:
            result = run_checker(cwd=elsewhere)
        output = result.stdout + result.stderr
        self.assertIn(result.returncode, (0, 1), output)
        self.assertIn("src/store/ladybug.rs", result.stdout)

    def test_the_default_run_measures_the_area_files_too(self):
        with tempfile.TemporaryDirectory() as tree:
            script = Path(tree) / "scripts" / SCRIPT.name
            store = Path(tree) / "src" / "store"
            (store / "ladybug").mkdir(parents=True)
            script.parent.mkdir()
            script.write_bytes(SCRIPT.read_bytes())
            (store / "ladybug.rs").write_text("impl Root {}\n", encoding="utf-8")
            (store / "ladybug" / "plain.rs").write_text("fn f() {}\n", encoding="utf-8")
            (store / "ladybug" / "area.rs").write_text(
                padded_impl(CHECKER.LIMIT + 1, "Big"), encoding="utf-8"
            )
            result = subprocess.run(
                [sys.executable, "-I", str(script)],
                capture_output=True,
                text=True,
            )
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 1, output)
        self.assertIn("area.rs:1-2001: 2001 lines: impl Big", output)

    def test_the_real_store_has_its_large_blocks_within_the_limit(self):
        children = sorted(STORE_ROOT.with_suffix("").rglob("*.rs"))
        spans = [
            span
            for path in (STORE_ROOT, *children)
            for span in CHECKER.impl_spans(path.read_text(encoding="utf-8"))
        ]
        self.assertGreaterEqual(len(spans), 8)
        self.assertGreater(max(span.lines for span in spans), 1000)
        self.assertLessEqual(max(span.lines for span in spans), CHECKER.LIMIT)

    def test_the_exit_code_follows_the_largest_span_of_the_real_root(self):
        text = STORE_ROOT.read_text(encoding="utf-8")
        spans = CHECKER.impl_spans(text)
        self.assertGreaterEqual(len(spans), 1)
        previous = 0
        for span in spans:
            self.assertGreater(span.start, previous, f"out of order: {span}")
            self.assertEqual(span.lines, span.end - span.start + 1)
            previous = span.end
        self.assertLessEqual(previous, len(text.splitlines()))
        over = [span for span in spans if span.lines > CHECKER.LIMIT]
        expected = 1 if over else 0
        result = run_checker()
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
