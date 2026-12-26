#!/usr/bin/env python3
"""The layout guard measures a Rust file however its extension is cased.

A case-insensitive file system lets `mod area;` load `area.RS`, so skipping
that spelling would leave a compiled module outside the size budget.
"""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-store-split.py")


class SuffixTest(unittest.TestCase):
    def test_an_upper_case_extension_is_still_measured(self):
        with tempfile.TemporaryDirectory() as tree:
            store = Path(tree) / "src" / "store"
            (store / "ladybug").mkdir(parents=True)
            (store / "ladybug.rs").write_text("mod area;\n", encoding="utf-8")
            (store / "ladybug" / "area.RS").write_text("// line\n" * 2001, encoding="utf-8")
            result = subprocess.run(
                [sys.executable, "-I", str(SCRIPT), "layout", "--root", tree, "--enforce"],
                capture_output=True,
                text=True,
            )
        output = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, output)
        self.assertIn("area.RS", output)


if __name__ == "__main__":
    unittest.main()
