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
        self.repo = self.root / "repo"
        self.write(self.lbug / "Cargo.toml", '[package]\nname = "lbug"\nversion = "0.24.1"\n\n[dependencies]\nversion_check = "0.9"\n')
        self.cargo_config('{ value = "0.24.1", force = true }')
        self.workflow("ci.yml", "0.24.1")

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

    def workflow(self, name: str, version: str):
        self.write(
            self.repo / ".github/workflows" / name,
            f"jobs:\n  build:\n    env:\n      # LBUG_VERSION pins the engine archive\n      LBUG_VERSION: '{version}'\n",
        )

    def cargo_config(self, entry: str):
        self.write(self.repo / ".cargo/config.toml", f"[build]\njobs = 2\n\n[env]\nLBUG_VERSION = {entry}\n")

    def zstd_sys(self, major, minor, release):
        self.write(self.zsys / "zstd/lib/zstd.h", header(major, minor, release))

    def run_check(self):
        return subprocess.run(
            [sys.executable, "-I", str(CHECK), "--root", str(self.repo), "--lbug-dir", str(self.lbug), "--zstd-sys-dir", str(self.zsys)],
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

    def test_manifest_and_header_must_agree(self):
        self.lbug_versions("1.5.7")
        self.write(self.lbug / "lbug-src/third_party/zstd/include/zstd.h", header(1, 6, 0))
        self.zstd_sys(1, 5, 7)
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("versions.txt says zstd 1.5.7 but its zstd.h says 1.6.0", r.stdout)

    def test_engine_pin_must_match_the_locked_lbug(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.cargo_config('{ value = "0.25.0", force = true }')
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("pins the engine to lbug 0.25.0, but Cargo.lock has lbug 0.24.1", r.stdout)

    def test_engine_pin_must_be_forced(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        for entry in ['"0.24.1"', '{ value = "0.24.1" }']:
            self.cargo_config(entry)
            r = self.run_check()
            self.assertEqual(r.returncode, 1, entry)
            self.assertIn("force = true", r.stdout)

    def test_missing_cargo_config_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        (self.repo / ".cargo/config.toml").unlink()
        self.assertEqual(self.run_check().returncode, 1)

    def test_a_precompiled_run_id_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(self.repo / ".github/workflows/ci.yml", "env:\n  LBUG_VERSION: '0.24.1'\n  LBUG_PRECOMPILED_RUN_ID: '123'\n")
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("LBUG_PRECOMPILED_RUN_ID", r.stdout)

    def test_spaced_define_header_is_read(self):
        self.lbug_versions("1.5.7")
        self.write(
            self.lbug / "lbug-src/third_party/zstd/include/zstd.h",
            "#  define ZSTD_VERSION_MAJOR 1\n# define ZSTD_VERSION_MINOR 6\n#define ZSTD_VERSION_RELEASE 0\n",
        )
        self.zstd_sys(1, 5, 7)
        self.assertIn("its zstd.h says 1.6.0", self.run_check().stdout)

    def test_unparseable_present_header_fails(self):
        self.lbug_versions("1.5.7")
        self.write(self.lbug / "lbug-src/third_party/zstd/include/zstd.h", "/* no version defines */\n")
        self.zstd_sys(1, 5, 7)
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("no ZSTD_VERSION defines", r.stdout)

    def test_a_run_id_in_cargo_config_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(
            self.repo / ".cargo/config.toml",
            '[env]\nLBUG_VERSION = { value = "0.24.1", force = true }\nLBUG_PRECOMPILED_RUN_ID = "123"\n',
        )
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("config.toml sets LBUG_PRECOMPILED_RUN_ID", r.stdout)

    def test_a_second_engine_value_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        cases = {
            ".github/workflows/nightly.yml": "jobs:\n  w:\n    env: {LBUG_VERSION: '0.25.0'}\n",
            "scripts/build.sh": "#!/bin/sh\nexport LBUG_VERSION=0.25.0\ncargo build\n",
            "scripts/build.ps1": "$env:LBUG_VERSION = '0.25.0'\n& cargo build\n",
        }
        for rel, text in cases.items():
            self.write(self.repo / rel, text)
            r = self.run_check()
            self.assertEqual(r.returncode, 1, rel)
            self.assertIn(f"{pathlib.Path(rel).name} sets 0.25.0", r.stdout)
            (self.repo / rel).unlink()

    def test_a_matching_second_value_passes(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.assertEqual(self.run_check().returncode, 0)

    def test_a_library_dir_in_a_workflow_fails(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(self.repo / ".github/workflows/ci.yml", "env:\n  LBUG_LIBRARY_DIR: /opt/lbug\n")
        r = self.run_check()
        self.assertEqual(r.returncode, 1)
        self.assertIn("LBUG_LIBRARY_DIR in ci.yml", r.stdout)

    def test_powershell_and_other_source_overrides_fail(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        for line in [
            "      - run: $env:LBUG_PRECOMPILED_RUN_ID = '1'",
            "      LBUG_SOURCE_DIR: /src/lbug",
            "      LBUG_GITHUB_REPOSITORY: someone/fork",
        ]:
            self.write(self.repo / ".github/workflows/win.yml", "jobs:\n  w:\n    steps:\n" + line + "\n")
            r = self.run_check()
            self.assertEqual(r.returncode, 1, line)
            self.assertIn("win.yml", r.stdout)

    def test_more_override_forms(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        bad = {
            ".github/workflows/w.yml": "    steps:\n      - run: cargo build --config 'env.LBUG_VERSION={value=\"0.25.0\",force=true}'\n",
            ".github/workflows/x.yml": "    env:\n      lbug_version: '0.25.0'\n",
            ".github/workflows/y.yml": "      - run: echo 'a#b'; export LBUG_PRECOMPILED_RUN_ID=1\n",
            "scripts/build.sh": "export LBUG_LIBRARY_DIR=/opt/lbug\n",
            "scripts/build.ps1": "$env:LBUG_PRECOMPILED_RUN_ID = '1'\n",
        }
        for rel, text in bad.items():
            self.write(self.repo / rel, text)
            self.assertEqual(self.run_check().returncode, 1, rel)
            (self.repo / rel).unlink()
        self.write(self.repo / "scripts/build.sh", 'if [ "$LBUG_VERSION" == "x" ]; then :; fi\n')
        self.assertEqual(self.run_check().returncode, 0, "a comparison is not an assignment")

    def test_a_run_id_named_in_a_comment_passes(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 5, 7)
        self.write(
            self.repo / ".github/workflows/ci.yml",
            "jobs:\n  b:\n    steps:\n      - run: cargo build --locked # never set LBUG_PRECOMPILED_RUN_ID: here\n",
        )
        self.assertEqual(self.run_check().returncode, 0)

    def test_failure_names_the_full_repin_order(self):
        self.lbug_versions("1.5.7")
        self.zstd_sys(1, 6, 0)
        out = self.run_check().stdout
        self.assertIn("cargo update -p zstd --precise", out)
        self.assertIn("cargo update -p zstd-safe --precise", out)
        self.assertIn("cargo update -p zstd-sys --precise <v>+zstd.1.5.7", out)

    def test_unreadable_versions_fail(self):
        # lbug holds only its Cargo.toml: no versions.txt, no zstd.h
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
