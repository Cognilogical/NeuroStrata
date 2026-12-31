#!/usr/bin/env python3
"""Fixture tests for scripts/check-linux-elf-floor.py."""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check-linux-elf-floor.py")
FIXTURES = Path(__file__).with_name("fixtures")

PASS_FIXTURE = """Version needs section '.gnu.version_r' contains 3 entries:
 Addr: 0x0000000000000000  Offset: 0x0008  Link: 5 (.dynstr)
  0x0010:   Name: GLIBC_2.39 (5)
  0x0020:   Name: GLIBCXX_3.4.31 (6)
  0x0030:   Name: CXXABI_1.3.15 (7)
"""


class FloorCheckerTestCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.binary = self.root / "binary"
        self.binary.write_bytes(b"fake elf")
        self.bindir = self.root / "bin"
        self.bindir.mkdir()
        self.fixture = self.root / "fixture.txt"
        self.env_log = self.root / "lc_all.txt"

    def make_readelf(self, fixture_text, exit_code=0, stderr=""):
        self.fixture.write_text(fixture_text)
        script = self.bindir / "readelf"
        script.write_text(
            "#!/bin/sh\n"
            'printf "%s" "${LC_ALL:-}" > "$ENV_LOG"\n'
            'cat "$FIXTURE"\n'
            + (f'printf "%s\\n" "{stderr}" >&2\n' if stderr else "")
            + f"exit {exit_code}\n"
        )
        script.chmod(0o755)

    def run_checker(self, *extra, path=None):
        env = os.environ.copy()
        env["PATH"] = str(path) if path is not None else f"{self.bindir}:/usr/bin:/bin"
        env["FIXTURE"] = str(self.fixture)
        env["ENV_LOG"] = str(self.env_log)
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--binary", str(self.binary), *extra],
            capture_output=True,
            text=True,
            env=env,
        )

    def assertFailText(self, result, text, code):
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)
        self.assertIn("FAIL:", result.stderr)
        self.assertIn(text, result.stderr)

    def test_passes_at_ceiling(self):
        self.make_readelf(PASS_FIXTURE)
        result = self.run_checker()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("linux ELF floor OK", result.stdout)
        self.assertIn("GLIBC=2.39", result.stdout)
        self.assertEqual(self.env_log.read_text(), "C")

    def test_fails_on_glibc_2_43(self):
        self.make_readelf(
            "Version needs section '.gnu.version_r' contains 1 entries:\n"
            "  0x0010:   Name: GLIBC_2.43 (1)\n"
        )
        result = self.run_checker()
        self.assertFailText(result, "GLIBC_2.43 exceeds ceiling GLIBC 2.39", 1)

    def test_compares_minor_versions_numerically(self):
        self.make_readelf(
            "Version needs section '.gnu.version_r' contains 3 entries:\n"
            "  0x0010:   Name: GLIBC_2.100 (1)\n"
            "  0x0020:   Name: GLIBCXX_3.4.31 (2)\n"
            "  0x0030:   Name: CXXABI_1.3.15 (3)\n"
        )
        result = self.run_checker()
        self.assertFailText(result, "GLIBC_2.100 exceeds ceiling GLIBC 2.39", 1)

    def test_fails_on_newer_glibcxx_and_cxxabi(self):
        self.make_readelf(
            "Version needs section '.gnu.version_r' contains 3 entries:\n"
            "  0x0010:   Name: GLIBC_2.39 (1)\n"
            "  0x0020:   Name: GLIBCXX_3.4.32 (2)\n"
            "  0x0030:   Name: CXXABI_1.3.16 (3)\n"
        )
        result = self.run_checker()
        self.assertFailText(result, "GLIBCXX_3.4.32 exceeds ceiling GLIBCXX 3.4.31", 1)
        self.assertIn("CXXABI_1.3.16 exceeds ceiling CXXABI 1.3.15", result.stderr)

    def test_ignores_version_definition_section(self):
        self.make_readelf(
            PASS_FIXTURE
            + "Version definition section '.gnu.version_d' contains 1 entries:\n"
            "  0x0010:   Name: GLIBC_2.43 (1)\n"
        )
        result = self.run_checker()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("linux ELF floor OK", result.stdout)

    def test_rejects_non_numeric_names_fail_closed(self):
        for name in ("GLIBC_PRIVATE", "GLIBC_ABI_DT_RELR", "GLIBC_ABI_GNU2_TLS"):
            with self.subTest(name=name):
                self.make_readelf(
                    "Version needs section '.gnu.version_r' contains 2 entries:\n"
                    "  0x0010:   Name: GLIBC_2.39 (1)\n"
                    f"  0x0020:   Name: {name} (2)\n"
                )
                result = self.run_checker()
                self.assertFailText(
                    result, f"unrecognised non-numeric version name: {name}", 2
                )

    def test_missing_glibc_requirement_fails_closed(self):
        self.make_readelf(
            "Version needs section '.gnu.version_r' contains 2 entries:\n"
            "  0x0010:   Name: GLIBCXX_3.4.31 (1)\n"
            "  0x0020:   Name: CXXABI_1.3.15 (2)\n"
        )
        result = self.run_checker()
        self.assertFailText(result, "no numeric GLIBC_ requirement", 2)

    def test_missing_binary_fails_closed(self):
        self.make_readelf(PASS_FIXTURE)
        env = os.environ.copy()
        env["PATH"] = str(self.bindir)
        result = subprocess.run(
            [
                sys.executable,
                "-I",
                str(SCRIPT),
                "--binary",
                str(self.root / "missing"),
            ],
            capture_output=True,
            text=True,
            env=env,
        )
        self.assertFailText(result, "binary not found", 2)

    def test_missing_readelf_fails_closed(self):
        empty = self.root / "empty-bin"
        empty.mkdir()
        result = self.run_checker(path=empty)
        self.assertFailText(result, "readelf not found", 2)

    def test_readelf_nonzero_fails_closed(self):
        self.make_readelf("", exit_code=3, stderr="readelf boom")
        result = self.run_checker()
        self.assertFailText(result, "readelf failed", 2)

    def test_no_version_needs_section_fails_closed(self):
        self.make_readelf(
            "Version definition section '.gnu.version_d' contains 1 entries:\n"
            "  0x0010:   Name: GLIBC_2.43 (1)\n"
        )
        result = self.run_checker()
        self.assertFailText(
            result, "no Version needs section '.gnu.version_r'", 2
        )

    def test_empty_version_needs_section_fails_closed(self):
        self.make_readelf(
            "Version needs section '.gnu.version_r' contains 0 entries:\n"
        )
        result = self.run_checker()
        self.assertFailText(
            result, "empty Version needs section '.gnu.version_r'", 2
        )

    def test_real_v1_19_1_fixtures(self):
        amd64 = FIXTURES / "readelf-v1.19.1-amd64.versions.txt"
        arm64 = FIXTURES / "readelf-v1.19.1-arm64.versions.txt"
        self.make_readelf(amd64.read_text())
        result = self.run_checker()
        self.assertFailText(result, "GLIBC_2.43 exceeds ceiling GLIBC 2.39", 1)

        self.make_readelf(arm64.read_text())
        result = self.run_checker()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("GLIBC=2.39", result.stdout)
        self.assertIn("GLIBCXX=3.4.31", result.stdout)
        self.assertIn("CXXABI=1.3.15", result.stdout)


if __name__ == "__main__":
    unittest.main()
