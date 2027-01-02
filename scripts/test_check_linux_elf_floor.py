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


def fixture(files):
    """Build GNU readelf-style needs output for [(file, [names]), ...]."""
    noun = "entry" if len(files) == 1 else "entries"
    lines = [
        f"Version needs section '.gnu.version_r' contains {len(files)} {noun}:",
        " Addr: 0x0000000000000000  Offset: 0x00000008  Link: 5 (.dynstr)",
    ]
    for f_index, (filename, names) in enumerate(files):
        offset = f"0x{f_index * 16:04x}" if f_index else "000000"
        lines.append(
            f"  {offset}: Version: 1  File: {filename}  Cnt: {len(names)}"
        )
        for n_index, name in enumerate(names):
            lines.append(
                f"  0x{0x10 + n_index * 16:04x}:   Name: {name}  Flags: none  Version: {n_index + 2}"
            )
    return "\n".join(lines) + "\n"


PASS_FIXTURE = fixture(
    [("libc.so.6", ["GLIBC_2.39", "GLIBCXX_3.4.31", "CXXABI_1.3.15"])]
)


class FixtureHelperTest(unittest.TestCase):
    def test_file_offsets_match_readelf(self):
        # readelf prints zero as 000000 and every later offset as 0x....
        text = fixture([("liba.so", ["GLIBC_2.2.5"]), ("libb.so", ["GLIBC_2.3"])])
        self.assertIn("\n  000000: Version: 1  File: liba.so", text)
        self.assertIn("\n  0x0010: Version: 1  File: libb.so", text)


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

    def make_readelf(self, fixture_text, exit_code=0, stderr="", raw=False):
        if raw:
            self.fixture.write_bytes(fixture_text)
        else:
            self.fixture.write_text(fixture_text)
        script = self.bindir / "readelf"
        script.write_text(
            "#!/bin/sh\n"
            'printf "%s" "${LC_ALL:-}" > "$ENV_LOG"\n'
            + (
                'cat "$FIXTURE"\n'
                if not raw
                else 'cat "$FIXTURE"; printf "\\377"\n'
            )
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
        self.make_readelf(fixture([("libm.so.6", ["GLIBC_2.43"])]))
        result = self.run_checker()
        self.assertFailText(result, "GLIBC_2.43 exceeds ceiling GLIBC 2.39", 1)

    def test_compares_minor_versions_numerically(self):
        self.make_readelf(
            fixture(
                [
                    (
                        "libc.so.6",
                        ["GLIBC_2.100", "GLIBCXX_3.4.31", "CXXABI_1.3.15"],
                    )
                ]
            )
        )
        result = self.run_checker()
        self.assertFailText(result, "GLIBC_2.100 exceeds ceiling GLIBC 2.39", 1)

    def test_fails_on_newer_glibcxx_and_cxxabi(self):
        self.make_readelf(
            fixture(
                [
                    (
                        "libstdc++.so.6",
                        ["GLIBC_2.39", "GLIBCXX_3.4.32", "CXXABI_1.3.16"],
                    )
                ]
            )
        )
        result = self.run_checker()
        self.assertFailText(result, "GLIBCXX_3.4.32 exceeds ceiling GLIBCXX 3.4.31", 1)
        self.assertIn("CXXABI_1.3.16 exceeds ceiling CXXABI 1.3.15", result.stderr)

    def test_ignores_version_definition_section(self):
        self.make_readelf(
            PASS_FIXTURE
            + "Version definition section '.gnu.version_d' contains 1 entries:\n"
            "  0x0010:   Name: GLIBC_2.43  Flags: none  Version: 2\n"
        )
        result = self.run_checker()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("linux ELF floor OK", result.stdout)

    def test_rejects_non_numeric_names_fail_closed(self):
        for name in (
            "GLIBC_PRIVATE",
            "GLIBC_ABI_DT_RELR",
            "GLIBC_ABI_GNU2_TLS",
            "GLIBCXX_PRIVATE",
            "CXXABI_TM_1",
        ):
            with self.subTest(name=name):
                self.make_readelf(
                    fixture([("libc.so.6", ["GLIBC_2.39", name])])
                )
                result = self.run_checker()
                self.assertFailText(
                    result, f"unrecognised non-numeric version name: {name}", 2
                )

    def test_custom_ceiling_and_invalid_ceiling(self):
        self.make_readelf(PASS_FIXTURE)
        result = self.run_checker("--max-glibc", "2.38")
        self.assertFailText(result, "GLIBC_2.39 exceeds ceiling GLIBC 2.38", 1)
        self.make_readelf(PASS_FIXTURE)
        result = self.run_checker("--max-glibc", "not-a-version")
        self.assertFailText(result, "invalid version ceiling", 2)

    def test_missing_glibc_requirement_fails_closed(self):
        self.make_readelf(
            fixture([("libstdc++.so.6", ["GLIBCXX_3.4.31", "CXXABI_1.3.15"])])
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

    def test_readelf_warning_fails_closed(self):
        self.make_readelf(PASS_FIXTURE, stderr="readelf: warning: corrupt")
        result = self.run_checker()
        self.assertFailText(result, "readelf warning", 2)

    def test_non_utf8_output_fails_closed(self):
        self.make_readelf(b"not-utf8", raw=True)
        result = self.run_checker()
        self.assertFailText(result, "readelf output is not UTF-8", 2)

    def test_no_version_needs_section_fails_closed(self):
        self.make_readelf(
            "Version definition section '.gnu.version_d' contains 1 entries:\n"
            "  0x0010:   Name: GLIBC_2.43  Flags: none  Version: 2\n"
        )
        result = self.run_checker()
        self.assertFailText(
            result, "no Version needs section '.gnu.version_r'", 2
        )

    def test_empty_version_needs_section_fails_closed(self):
        self.make_readelf(
            "Version needs section '.gnu.version_r' contains 0 entries:\n"
            " Addr: 0x0000000000000000  Offset: 0x00000008  Link: 5 (.dynstr)\n"
        )
        result = self.run_checker()
        self.assertFailText(
            result, "empty Version needs section '.gnu.version_r'", 2
        )

    def test_malformed_outputs_fail_closed(self):
        cases = {
            "unexpected line": (
                fixture([("libc.so.6", ["GLIBC_2.39"])]).replace(
                    " 0x0010:", " Name index: 9999\n 0x0010:"
                ),
                "unexpected line",
            ),
            "empty name": (
                fixture([("libc.so.6", ["GLIBC_2.39"])]).replace(
                    "Name: GLIBC_2.39  Flags: none",
                    "Name:  Flags: none",
                ),
                "unexpected line",
            ),
            "count mismatch": (
                fixture([("libc.so.6", ["GLIBC_2.39"])]).replace(
                    "Cnt: 1", "Cnt: 2"
                ),
                "declared Cnt: 2",
            ),
            "header mismatch": (
                fixture([("libc.so.6", ["GLIBC_2.39"])]).replace(
                    "contains 1 entry:", "contains 2 entries:"
                ),
                "declared 2 entries",
            ),
            "corrupt name": (
                fixture([("libc.so.6", ["GLIBC_2.39", "<corrupt>"])]),
                "unrecognised version name",
            ),
            "bad prefixed name": (
                fixture([("libc.so.6", ["GLIBC_2.39", "xGLIBC_9.9"])]),
                "unrecognised version name",
            ),
            "name with spaces": (
                fixture([("libc.so.6", ["GLIBC_2.39"])]).replace(
                    "Name: GLIBC_2.39", "Name: GLIBC_2.2 2.99"
                ),
                "unexpected line",
            ),
        }
        for label, (text, expected) in cases.items():
            with self.subTest(case=label):
                self.make_readelf(text)
                result = self.run_checker()
                self.assertFailText(result, expected, 2)

    def test_real_single_library_fixture(self):
        # GNU readelf writes "1 entry:" when only one library is needed.
        libc_only = FIXTURES / "readelf-libc-only-arm64.versions.txt"
        self.make_readelf(libc_only.read_text())
        result = self.run_checker()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("GLIBC=2.34", result.stdout)

    def test_other_library_non_numeric_names_are_ignored(self):
        self.make_readelf(
            fixture(
                [
                    ("libc.so.6", ["GLIBC_2.39"]),
                    ("libcrypto.so.1.1", ["OPENSSL_1_1_0", "OPENSSL_1_1_1d"]),
                ]
            )
        )
        result = self.run_checker()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_missing_addr_line_fails_closed(self):
        text = "".join(
            line
            for line in fixture([("libc.so.6", ["GLIBC_2.39"])]).splitlines(True)
            if not line.startswith(" Addr:")
        )
        self.make_readelf(text)
        self.assertFailText(self.run_checker(), "no Addr line", 2)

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
