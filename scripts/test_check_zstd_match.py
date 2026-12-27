#!/usr/bin/env python3
"""Self-test for scripts/check-zstd-match.py on fixture crate trees."""

import pathlib
import subprocess
import sys
import tempfile
import unittest

CHECK = pathlib.Path(__file__).resolve().parent / "check-zstd-match.py"


def header(major: int, minor: int, release: int) -> str:
    return (
        f"#define ZSTD_VERSION_MAJOR    {major}\n"
        f"#define ZSTD_VERSION_MINOR    {minor}\n"
        f"#define ZSTD_VERSION_RELEASE  {release}\n"
    )


class CheckZstdMatchTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.tmp.name)
        self.lbug = self.root / "lbug"
        self.zsys = self.root / "zstd-sys"

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, path: pathlib.Path, text: str):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def lbug_versions(self, zstd: str):
        self.write(
            self.lbug / "lbug-src/third_party/versions.txt",
            f"lz4=1.10.0\nzstd={zstd}\nre2=2024\n",
        )

    def zstd_sys(self, major, minor, release):
        self.write(self.zsys / "zstd/lib/zstd.h", header(major, minor, release))

    def run_check(self):
        return subprocess.run(
            [sys.executable, "-I", str(CHECK), "--lbug-dir", str(self.lbug), "--zstd-sys-dir", str(self.zsys)],
            capture_output=True,
            text=True,
        )

    def test_matching_versions_pass(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        r = self.run_check()
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("1.5.7", r.stdout)

    def test_newer_zstd_sys_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 6, 0)
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("lbug bundles zstd 1.5.7 but zstd-sys builds zstd 1.6.0", r.stdout)

    def test_newer_lbug_bundle_fails(self):
        self.lbug_versions("1.6.0")
        self.zstd_sys(1, 5, 7)
        self.assertEqual(self.run_check().returncode, 1)

    def test_lbug_header_is_the_fallback(self):
        self.write(self.lbug / "lbug-src/third_party/zstd/include/zstd.h", header(1, 5, 7))
        self.zstd_sys(1, 5, 7)
        self.assertEqual(self.run_check().returncode, 0)

    def test_unreadable_versions_fail(self):
        self.lbug.mkdir()
        self.zstd_sys(1, 5, 7)
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("cannot read the zstd version lbug bundles", r.stdout)

        self.lbug_versions("1.5.7")
        (self.zsys / "zstd/lib/zstd.h").unlink()
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("cannot read the zstd version zstd-sys builds", r.stdout)


if __name__ == "__main__":
    unittest.main()
